//! Allocation-free receipt polling and reuse across caller handoffs.

#![cfg(feature = "allocation-measurement")]

#[path = "../src/allocation_test/child.rs"]
mod allocation_test;

#[expect(dead_code, reason = "this allocation test manually polls the actor")]
mod support;

use std::cell::Cell;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

use rca_core::{Effect, ReduceContext, Reducer, Store};

/// Counts allocations in the isolated receipt-conversion assay.
#[global_allocator]
static ALLOCATOR: dhat::Alloc = dhat::Alloc;

/// Encodes committed action order in the final decimal state.
struct Append;

impl Reducer for Append {
    type State = u64;
    type Action = Cell<u64>;

    fn reduce(
        &mut self,
        state: &mut u64,
        action: &Cell<u64>,
        _: &mut ReduceContext<'_>,
    ) -> Effect<Cell<u64>> {
        *state = *state * 10 + action.get();
        Effect::none()
    }
}

/// Checks that receipt conversion and polling reuse existing allocation storage.
fn receipt_conversion_and_polling_need_no_extra_allocation() {
    if allocation_test::run_in_child("receipt_conversion_and_polling_need_no_extra_allocation") {
        return;
    }

    let runtime = support::ManualRuntime::new();
    let store = Store::new(0, Append, runtime.runtime());
    let mut actor = runtime.take_only_queued_task();
    let mut context = Context::from_waker(Waker::noop());
    assert!(actor.as_mut().poll(&mut context).is_pending());
    let warm = store.try_send(Cell::new(1)).expect("warm admission");
    assert!(actor.as_mut().poll(&mut context).is_pending());
    assert!(
        futures_executor::block_on(async { warm.await })
            .expect("warm commit")
            .is_finished()
    );

    let profiler = dhat::Profiler::builder().testing().build();
    let mut blocks = [0; 2];
    let mut bytes = [0; 2];
    let mut future_bytes = [0; 2];
    let mut completed_retained_bytes = [0; 2];
    let mut pending_completion_cost = None;
    for (index, value) in [2, 3].into_iter().enumerate() {
        let receipt = store.try_send(Cell::new(value)).expect("admission");
        if index == 1 {
            assert!(actor.as_mut().poll(&mut context).is_pending());
        }
        // Admission and actor processing are deliberately outside this window:
        // converting an existing receipt must not introduce a second allocation.
        let before = dhat::HeapStats::get();
        let mut future = receipt.into_future();
        let poll = Pin::new(&mut future).poll(&mut context);
        let after = dhat::HeapStats::get();
        blocks[index] = after.total_blocks - before.total_blocks;
        bytes[index] = after.total_bytes - before.total_bytes;
        future_bytes[index] = std::mem::size_of_val(&future);
        let task = if index == 0 {
            assert!(poll.is_pending());
            assert!(actor.as_mut().poll(&mut context).is_pending());
            // Keep actor work outside this separate completion-poll window too.
            let before = dhat::HeapStats::get();
            let completion = Pin::new(&mut future).poll(&mut context);
            let after = dhat::HeapStats::get();
            pending_completion_cost = Some((
                after.total_blocks - before.total_blocks,
                after.total_bytes - before.total_bytes,
            ));
            match completion {
                Poll::Ready(Ok(task)) => task,
                other => panic!("expected committed task, got {other:?}"),
            }
        } else {
            match poll {
                Poll::Ready(Ok(task)) => task,
                other => panic!("expected buffered task, got {other:?}"),
            }
        };
        assert!(task.is_finished());
        let completed = dhat::HeapStats::get();
        drop(future);
        completed_retained_bytes[index] = completed.curr_bytes - dhat::HeapStats::get().curr_bytes;
    }
    drop(profiler);

    let shutdown = store.shutdown_into_state();
    let mut shutdown = std::pin::pin!(shutdown);
    assert!(shutdown.as_mut().poll(&mut context).is_pending());
    assert!(actor.as_mut().poll(&mut context).is_ready());
    assert!(matches!(
        shutdown.as_mut().poll(&mut context),
        Poll::Ready(Ok(123))
    ));
    for (index, name) in ["pending", "buffered"].into_iter().enumerate() {
        eprintln!(
            "receipt {name}: blocks={} bytes={} future_bytes={} completed_retained_bytes={}",
            blocks[index], bytes[index], future_bytes[index], completed_retained_bytes[index],
        );
    }
    assert_eq!(blocks, [0, 0], "receipt conversion allocated");
    assert_eq!(bytes, [0, 0], "receipt conversion requested heap bytes");
    assert_eq!(
        pending_completion_cost,
        Some((0, 0)),
        "pending receipt completion allocated"
    );
    assert_eq!(
        completed_retained_bytes,
        [0, 0],
        "completed receipt retained heap storage"
    );
}

/// Measures the whole edit and ordered read, including the runtime's turns.
fn repeated_caller_edits_reuse_both_replies() {
    if allocation_test::run_in_child("repeated_caller_edits_reuse_both_replies") {
        return;
    }

    let runtime = support::ManualRuntime::new();
    let rows: rca_core::KeyedState<usize, usize> = (0..16).map(|id| (id, 0)).collect();
    let feature = rca_core::Reduce::new(
        |rows: &mut rca_core::KeyedState<usize, usize>, value: &usize, _| {
            *rows.get_mut(&7).unwrap() = *value;
            Effect::none()
        },
    );
    let store = Store::builder(rows, feature, runtime.runtime())
        .build_for_caller()
        .unwrap();
    let mut actor = runtime.take_only_queued_task();
    let mut context = Context::from_waker(Waker::noop());
    assert!(actor.as_mut().poll(&mut context).is_pending());

    // The two handoffs fall on different commands. Run the same closure twice
    // so both reply slots are warm before measurement.
    let mut edit = |start| {
        let mut handoffs = [0, 0];
        for value in start..start + 65 {
            let mut send = std::pin::pin!(store.send(value));
            let mut committed = send.as_mut().poll(&mut context);
            if committed.is_pending() {
                handoffs[0] += 1;
                assert!(actor.as_mut().poll(&mut context).is_pending());
                committed = send.poll(&mut context);
            }
            assert!(matches!(committed, Poll::Ready(Ok(task)) if task.is_finished()));
            let mut read = std::pin::pin!(store.read(|rows| *rows.get(&7).unwrap()));
            let mut result = read.as_mut().poll(&mut context);
            if result.is_pending() {
                handoffs[1] += 1;
                assert!(actor.as_mut().poll(&mut context).is_pending());
                result = read.poll(&mut context);
            }
            assert!(matches!(result, Poll::Ready(Ok(current)) if current == value));
        }
        assert_eq!(handoffs, [1, 1]);
    };
    edit(1);
    let profiler = dhat::Profiler::builder().testing().build();
    let before = dhat::HeapStats::get();
    edit(66);
    let after = dhat::HeapStats::get();
    drop(profiler);
    assert_eq!(after.total_blocks, before.total_blocks);
    assert_eq!(after.total_bytes, before.total_bytes);
}

/// A zero-sized output can still force a large allocation for its optional slot.
fn aligned_query_output_does_not_stay_in_the_cache() {
    #[repr(align(4096))]
    struct Aligned;

    if allocation_test::run_in_child("aligned_query_output_does_not_stay_in_the_cache") {
        return;
    }

    let runtime = support::ManualRuntime::new();
    let store = Store::builder(0, Append, runtime.runtime())
        .build_for_caller()
        .unwrap();
    let mut actor = runtime.take_only_queued_task();
    let mut context = Context::from_waker(Waker::noop());
    assert!(actor.as_mut().poll(&mut context).is_pending());
    for _ in 0..64 {
        let mut read = std::pin::pin!(store.read(|_| ()));
        assert!(matches!(
            read.as_mut().poll(&mut context),
            Poll::Ready(Ok(()))
        ));
    }

    let profiler = dhat::Profiler::builder().testing().build();
    let before = dhat::HeapStats::get();
    let output = {
        let mut read = std::pin::pin!(store.read(|_| Aligned));
        assert!(read.as_mut().poll(&mut context).is_pending());
        assert!(actor.as_mut().poll(&mut context).is_pending());
        read.poll(&mut context)
    };
    assert!(matches!(output, Poll::Ready(Ok(Aligned))));
    let after = dhat::HeapStats::get();
    drop(profiler);
    assert!(after.curr_bytes < before.curr_bytes + align_of::<Aligned>());
}

/// Preserves the exact names of the isolated allocation cases.
const CASES: &[(&str, fn())] = &[
    (
        "receipt_conversion_and_polling_need_no_extra_allocation",
        receipt_conversion_and_polling_need_no_extra_allocation,
    ),
    (
        "repeated_caller_edits_reuse_both_replies",
        repeated_caller_edits_reuse_both_replies,
    ),
    (
        "aligned_query_output_does_not_stay_in_the_cache",
        aligned_query_output_does_not_stay_in_the_cache,
    ),
];

include!("support/allocation_main.rs");
