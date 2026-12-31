//! Checks deferred factory execution, pinned future storage and exact capture release.

#[expect(dead_code, reason = "run lifetime tests manually poll runtime tasks")]
mod support;

use std::cell::Cell;
use std::marker::PhantomPinned;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};

use futures_util::FutureExt as _;
use rca_core::{ActionTask, Effect, Reduce, ReduceContext, Reducer, RuntimeFuture, Store};

/// Counts requests to poll the actor separately from the effect tasks.
#[derive(Default)]
struct ActorWakes(AtomicUsize);

impl std::task::Wake for ActorWakes {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// The first action launches the supplied merge. Further admissions do no work.
struct Merge {
    /// Accepts unrelated actions while the merge is still running.
    store: Store<(), ()>,
    /// Runs only when the test polls it.
    actor: RuntimeFuture,
    /// Tracks all work started by the first action.
    task: ActionTask,
    /// Lets the test choose the order of sibling polls and drops.
    runs: Vec<RuntimeFuture>,
    /// Counts requests to poll the actor since the last check.
    wakes: Arc<ActorWakes>,
}

impl Merge {
    /// Commits the first action without polling any effect.
    fn start(mut effect: Effect<()>) -> Self {
        let runtime = support::ManualRuntime::new();
        let reducer = Reduce::new(move |(): &mut (), (): &(), _| std::mem::take(&mut effect));
        let store = Store::new((), reducer, runtime.runtime());
        let mut actor = runtime.take_only_queued_task();
        let receipt = store.try_send(()).unwrap();
        let wakes = Arc::new(ActorWakes::default());
        let actor_waker = Waker::from(Arc::clone(&wakes));
        assert!(
            actor
                .as_mut()
                .poll(&mut Context::from_waker(&actor_waker))
                .is_pending()
        );
        let task = receipt.finish().now_or_never().unwrap().unwrap();
        Self {
            store,
            actor,
            task,
            runs: runtime.take_queued_tasks(),
            wakes,
        }
    }

    /// Returns the count and starts a fresh observation window.
    fn take_wakes(&self) -> usize {
        self.wakes.0.swap(0, Ordering::SeqCst)
    }

    /// Only poll the actor when the host received a wake.
    fn poll_actor(&mut self) -> Poll<()> {
        assert_eq!(self.take_wakes(), 1);
        let waker = Waker::from(Arc::clone(&self.wakes));
        self.actor.as_mut().poll(&mut Context::from_waker(&waker))
    }
}

/// Polls one effect without running any other work.
fn poll_run(run: &mut RuntimeFuture) -> Poll<()> {
    run.as_mut().poll(&mut Context::from_waker(Waker::noop()))
}

/// Waking on every ready sibling repeatedly schedules an actor with a partial batch.
#[test]
fn merged_runs_share_one_first_poll_wake_even_if_the_last_stays_pending() {
    for pending in [false, true] {
        let mut batch = Merge::start(Effect::merge((0..16).map(|index| {
            Effect::run(move |_| async move {
                if pending && index == 15 {
                    std::future::pending::<()>().await;
                }
            })
        })));
        assert_eq!(
            batch.runs.len(),
            16,
            "every sibling needs an independent launch"
        );
        for run in &mut batch.runs[..15] {
            assert!(poll_run(run).is_ready());
        }
        assert_eq!(batch.take_wakes(), 0);
        assert!(!batch.task.is_finished());
        assert_eq!(poll_run(&mut batch.runs[15]).is_pending(), pending);
        assert!(batch.poll_actor().is_pending());
        if pending {
            assert!(!batch.task.is_finished());
            batch.task.cancel();
            assert!(batch.poll_actor().is_pending());
            assert!(poll_run(&mut batch.runs[15]).is_ready());
            assert!(batch.poll_actor().is_pending());
        }
        // The executor still retains every completed wrapper.
        assert!(batch.task.is_finished());
        assert_eq!(batch.task.is_cancelled(), pending);
    }
}

/// No first-poll completion means no actor wake. Later completion is independent
/// of whether the last sibling has had its first poll.
#[test]
fn pending_runs_wake_only_when_they_later_finish() {
    for early in [false, true] {
        let mut batch = Merge::start(Effect::merge((0..16).map(|_| {
            Effect::run(|_| {
                let mut first = true;
                std::future::poll_fn(move |cx| {
                    if std::mem::take(&mut first) {
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    } else {
                        Poll::Ready(())
                    }
                })
            })
        })));
        let started = if early { 15 } else { 16 };
        for run in &mut batch.runs[..started] {
            assert!(poll_run(run).is_pending());
        }
        assert_eq!(batch.take_wakes(), 0);
        assert!(poll_run(&mut batch.runs[0]).is_ready());
        assert!(batch.poll_actor().is_pending());
        assert!(!batch.task.is_finished());
        if early {
            assert!(poll_run(&mut batch.runs[15]).is_pending());
            assert_eq!(batch.take_wakes(), 0);
        }
        for run in &mut batch.runs[1..] {
            assert!(poll_run(run).is_ready());
        }
        assert!(batch.poll_actor().is_pending());
        assert!(batch.task.is_finished());
        assert!(!batch.task.is_cancelled());
    }
}

/// Cancellation must not wait for every sibling to take a turn.
#[test]
fn cancellation_before_first_poll_wakes_without_starting_factories() {
    let mut batch = Merge::start(Effect::merge((0..16).map(|_| {
        Effect::run(|_| -> std::future::Ready<()> { panic!("cancelled factory started") })
    })));
    batch.task.cancel();
    assert!(batch.poll_actor().is_pending());
    assert!(poll_run(&mut batch.runs[0]).is_ready());
    assert!(batch.poll_actor().is_pending());
    assert!(!batch.task.is_finished());
    for run in &mut batch.runs[1..] {
        assert!(poll_run(run).is_ready());
    }
    assert!(batch.poll_actor().is_pending());
    assert!(batch.task.is_finished());
    assert!(batch.task.is_cancelled());
}

/// Unrelated admissions can harvest a partial batch without losing its last wake.
#[test]
fn admission_during_a_merge_does_not_strand_racing_completions() {
    let mut batch = Merge::start(Effect::merge((0..16).map(|_| Effect::run(|_| async {}))));
    for run in &mut batch.runs[..14] {
        assert!(poll_run(run).is_ready());
    }
    assert_eq!(batch.take_wakes(), 0);
    let unrelated = batch.store.try_send(()).unwrap();
    assert!(batch.poll_actor().is_pending());
    assert!(
        unrelated
            .finish()
            .now_or_never()
            .unwrap()
            .unwrap()
            .is_finished()
    );
    assert!(!batch.task.is_finished());

    let last = &mut batch.runs[14..];
    let barrier = std::sync::Barrier::new(last.len());
    std::thread::scope(|scope| {
        for run in last {
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                assert!(poll_run(run).is_ready());
            });
        }
    });
    assert!(batch.poll_actor().is_pending());
    assert!(batch.task.is_finished());
}

/// Runtime failures must not wait for a sibling that has never been polled.
#[test]
fn abandoned_and_panicking_runs_stop_the_actor_with_unpolled_siblings() {
    for panic in [false, true] {
        let mut batch = Merge::start(Effect::merge((0..16).map(|index| {
            Effect::run(move |_| async move {
                assert_ne!(index, 1, "intentional run panic");
            })
        })));
        assert!(poll_run(&mut batch.runs[0]).is_ready());
        assert_eq!(batch.take_wakes(), 0);
        let mut failed = batch.runs.remove(1);
        if panic {
            catch_unwind(AssertUnwindSafe(move || poll_run(&mut failed)))
                .expect_err("the runtime poll must propagate the panic");
            let failure = catch_unwind(AssertUnwindSafe(|| batch.poll_actor()))
                .expect_err("the actor must propagate the task failure");
            assert!(
                failure
                    .downcast_ref::<String>()
                    .is_some_and(|message| message.contains("effect task panicked"))
            );
        } else {
            drop(failed);
            assert!(batch.poll_actor().is_ready());
        }
        assert!(batch.store.is_closed());
        assert!(batch.task.is_cancelled());
        assert!(batch.task.is_finished());
    }
}

/// Keys, operations, and sequence segments keep their ordinary completion path.
#[test]
fn owned_merges_still_wake_on_the_first_completed_run() {
    for kind in ["key", "name", "sequence", "small"] {
        let count = if kind == "small" { 2 } else { 16 };
        let merge = Effect::merge((0..count).map(|_| Effect::run(|_| async {})));
        let mut batch = Merge::start(match kind {
            "key" => merge.cancellable("key"),
            "name" => merge.named("name", rca_core::OperationPolicy::Coexist),
            "sequence" => Effect::concatenate([merge, Effect::send(())]),
            _ => merge,
        });
        assert!(poll_run(&mut batch.runs[0]).is_ready());
        assert_eq!(batch.take_wakes(), 1, "{kind}");
        assert!(!batch.task.is_finished());
    }
}

/// A handoff drops the inherited key, not the named operation's completion lease.
#[test]
fn handed_off_runs_still_wake_the_actor_individually() {
    let runtime = support::ManualRuntime::new();
    let reducer = Reduce::new(|(): &mut (), start: &bool, _| {
        if *start {
            Effect::send(false).named("work", rca_core::OperationPolicy::Coexist)
        } else {
            Effect::merge((0..16).map(|_| Effect::run(|_| async {})))
                .without_inherited_cancellation()
        }
    });
    let store = Store::new((), reducer, runtime.runtime());
    let mut actor = runtime.take_only_queued_task();
    let receipt = store.try_send(true).unwrap();
    let wakes = Arc::new(ActorWakes::default());
    let actor_waker = Waker::from(Arc::clone(&wakes));
    let mut cx = Context::from_waker(&actor_waker);
    assert!(actor.as_mut().poll(&mut cx).is_pending());
    let task = receipt.finish().now_or_never().unwrap().unwrap();
    let mut send = runtime.take_only_queued_task();
    assert!(poll_run(&mut send).is_pending());
    assert!(actor.as_mut().poll(&mut cx).is_pending());
    assert!(poll_run(&mut send).is_ready());
    let operation = store.operation("work");
    let mut capture = std::pin::pin!(operation.capture());
    assert!(capture.as_mut().poll(&mut cx).is_pending());
    assert!(actor.as_mut().poll(&mut cx).is_pending());
    let mut wait = std::pin::pin!(capture.now_or_never().unwrap().unwrap());
    let mut runs = runtime.take_queued_tasks();
    assert_eq!(runs.len(), 16);
    wakes.0.store(0, Ordering::SeqCst);
    assert!(poll_run(&mut runs[0]).is_ready());
    assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
    assert!(!task.is_finished());
    assert!(wait.as_mut().poll(&mut cx).is_pending());
    for run in &mut runs[1..] {
        assert!(poll_run(run).is_ready());
    }
    assert!(actor.as_mut().poll(&mut cx).is_pending());
    assert_eq!(wait.now_or_never(), Some(Ok(())));
    assert!(task.is_finished());
}

/// Counts destruction whether the factory runs or its stored capture is discarded.
struct Capture(Arc<AtomicUsize>);

impl Drop for Capture {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// A non-`Sync`, non-`Unpin` future records its address on every poll.
struct PendingRun {
    _capture: Capture,
    address: Cell<Option<usize>>,
    polls: Arc<AtomicUsize>,
    _pinned: PhantomPinned,
}

impl Future for PendingRun {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
        let this = self.as_ref().get_ref();
        let address = std::ptr::from_ref(this).addr();
        if let Some(previous) = this.address.replace(Some(address)) {
            assert_eq!(previous, address, "pinned user future moved between polls");
        }
        this.polls.fetch_add(1, Ordering::SeqCst);
        Poll::Pending
    }
}

/// Selects direct or twice-mapped work, with an optional deferred factory panic.
struct Feature {
    factories: Arc<AtomicUsize>,
    drops: Arc<AtomicUsize>,
    polls: Arc<AtomicUsize>,
    mapped: bool,
    panic_in_factory: bool,
}

impl Reducer for Feature {
    type State = ();
    type Action = ();

    fn reduce(&mut self, (): &mut (), (): &(), _: &mut ReduceContext<'_>) -> Effect<()> {
        let factories = Arc::clone(&self.factories);
        let polls = Arc::clone(&self.polls);
        let capture = Capture(Arc::clone(&self.drops));
        let panic_in_factory = self.panic_in_factory;
        let effect = Effect::run(move |_sender| {
            factories.fetch_add(1, Ordering::SeqCst);
            assert!(!panic_in_factory, "intentional run factory panic");
            PendingRun {
                _capture: capture,
                address: Cell::new(None),
                polls,
                _pinned: PhantomPinned,
            }
        });
        if self.mapped {
            effect.map(|()| ()).map(|()| ())
        } else {
            effect
        }
    }
}

#[test]
fn unpolled_run_releases_capture_without_invoking_factory() {
    for (cancel, mapped) in [(false, false), (false, true), (true, false), (true, true)] {
        let runtime = support::ManualRuntime::new();
        let factories = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let store = Store::new(
            (),
            Feature {
                factories: Arc::clone(&factories),
                drops: Arc::clone(&drops),
                polls: Arc::new(AtomicUsize::new(0)),
                mapped,
                panic_in_factory: false,
            },
            runtime.runtime(),
        );
        let mut actor = runtime.take_only_queued_task();
        let receipt = store.try_send(()).unwrap();
        let mut cx = Context::from_waker(Waker::noop());
        assert!(actor.as_mut().poll(&mut cx).is_pending());
        let task = futures_executor::block_on(receipt.finish()).unwrap();
        let mut run = runtime.take_only_queued_task();
        assert_eq!(factories.load(Ordering::SeqCst), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        if cancel {
            task.cancel();
            assert!(actor.as_mut().poll(&mut cx).is_pending());
            assert!(run.as_mut().poll(&mut cx).is_ready());
        }
        drop(run);
        assert_eq!(factories.load(Ordering::SeqCst), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn pending_non_unpin_run_survives_handle_move_and_drops_once_on_cancellation() {
    for mapped in [false, true] {
        let runtime = support::ManualRuntime::new();
        let factories = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let polls = Arc::new(AtomicUsize::new(0));
        let store = Store::new(
            (),
            Feature {
                factories: Arc::clone(&factories),
                drops: Arc::clone(&drops),
                polls: Arc::clone(&polls),
                mapped,
                panic_in_factory: false,
            },
            runtime.runtime(),
        );
        let mut actor = runtime.take_only_queued_task();
        let receipt = store.try_send(()).unwrap();
        let mut cx = Context::from_waker(Waker::noop());
        assert!(actor.as_mut().poll(&mut cx).is_pending());
        let task = futures_executor::block_on(receipt.finish()).unwrap();
        let mut run = runtime.take_only_queued_task();
        assert_eq!(factories.load(Ordering::SeqCst), 0);
        assert!(run.as_mut().poll(&mut cx).is_pending());
        let mut moved = Box::new(run);
        assert!(moved.as_mut().as_mut().poll(&mut cx).is_pending());
        assert_eq!(factories.load(Ordering::SeqCst), 1);
        assert_eq!(polls.load(Ordering::SeqCst), 2);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        task.cancel();
        assert!(actor.as_mut().poll(&mut cx).is_pending());
        assert!(moved.as_mut().as_mut().poll(&mut cx).is_ready());
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        drop(moved);
        assert_eq!(polls.load(Ordering::SeqCst), 2);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn factory_panic_is_deferred_to_runtime_poll_and_releases_capture_once() {
    for mapped in [false, true] {
        let runtime = support::ManualRuntime::new();
        let factories = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let polls = Arc::new(AtomicUsize::new(0));
        let store = Store::new(
            (),
            Feature {
                factories: Arc::clone(&factories),
                drops: Arc::clone(&drops),
                polls: Arc::clone(&polls),
                mapped,
                panic_in_factory: true,
            },
            runtime.runtime(),
        );
        let mut actor = runtime.take_only_queued_task();
        let receipt = store.try_send(()).unwrap();
        let mut cx = Context::from_waker(Waker::noop());
        assert!(actor.as_mut().poll(&mut cx).is_pending());
        let task = futures_executor::block_on(receipt.finish()).unwrap();
        assert_eq!(factories.load(Ordering::SeqCst), 0);
        let mut run = runtime.take_only_queued_task();
        let panic = catch_unwind(AssertUnwindSafe(move || {
            run.as_mut().poll(&mut Context::from_waker(Waker::noop()))
        }));
        let panic = panic.expect_err("factory panic must propagate from the runtime poll");
        assert_eq!(
            panic.downcast_ref::<&str>(),
            Some(&"intentional run factory panic")
        );
        assert_eq!(factories.load(Ordering::SeqCst), 1);
        assert_eq!(polls.load(Ordering::SeqCst), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        drop(actor);
        assert!(task.is_finished());
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }
}
