//! Exercises caller requests that must yield to the runtime after a full batch.

use super::{CallerStore, Context, Wake, Waker, idle, poll_host};
use futures_util::FutureExt as _;
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Spends exactly one caller batch without waking or running the host.
fn exhaust<A: Send + 'static>(caller: &CallerStore<u64, A>) {
    for _ in 0..64 {
        caller.read(|_| ()).now_or_never().unwrap().unwrap();
    }
}

#[test]
fn dropping_requests_before_admission_leaves_only_the_accepted_action() {
    let runtime = super::ManualRuntime::new();
    let feature = super::Reduce::new(|state: &mut u64, action: &u64, _| {
        *state = *state * 10 + action;
        super::Effect::none()
    });
    let caller = super::Store::builder(0, feature, runtime.runtime())
        .mailbox_capacity(1)
        .build_for_caller()
        .unwrap();
    let mut host = runtime.take_only_queued_task();
    let notified = Arc::new(super::Notified::default());
    poll_host(&mut host, &notified);
    exhaust(&caller);

    // With no host poll in between, only the first action can enter the queue.
    assert!(caller.send(1).now_or_never().is_none());
    assert!(caller.send(2).now_or_never().is_none());
    let input = Arc::new(());
    let witness = Arc::downgrade(&input);
    let read = caller.read(move |_| -> () {
        drop(input);
        panic!("an unadmitted read ran");
    });
    assert!(read.now_or_never().is_none());
    assert!(witness.upgrade().is_none());

    poll_host(&mut host, &notified);
    assert_eq!(
        caller.read(|state| *state).now_or_never().unwrap().unwrap(),
        1
    );
}

#[test]
fn abandoned_queued_requests_still_execute_in_order_without_retaining_their_results() {
    let (caller, mut host, notified) = idle();
    exhaust(&caller);
    assert!(caller.send(1).now_or_never().is_none());
    let mut read = Box::pin(caller.read(|state| *state));
    assert!(read.as_mut().now_or_never().is_none());
    poll_host(&mut host, &notified);
    assert_eq!(read.now_or_never().unwrap().unwrap(), 1);

    exhaust(&caller);
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let output = Arc::new(());
    let witness = Arc::downgrade(&output);
    let lost = caller.read(move |state| {
        assert_eq!(*state, 1);
        observed.fetch_add(1, Ordering::Relaxed);
        output
    });
    assert!(lost.now_or_never().is_none());
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let mut send = Box::pin(caller.send(2));
    assert!(send.as_mut().now_or_never().is_none());
    poll_host(&mut host, &notified);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert!(witness.upgrade().is_none());
    let _ = send.now_or_never().unwrap().unwrap();
    assert_eq!(caller.read(|s| *s).now_or_never().unwrap().unwrap(), 12);
}

#[test]
fn dropping_a_published_but_unread_query_releases_its_output() {
    let (caller, mut host, notified) = idle();
    exhaust(&caller);
    let output = Arc::new(());
    let witness = Arc::downgrade(&output);
    let mut read = Box::pin(caller.read(move |_| output));
    assert!(read.as_mut().now_or_never().is_none());
    poll_host(&mut host, &notified);
    assert!(witness.upgrade().is_some());
    drop(read);
    assert!(witness.upgrade().is_none());
}

#[test]
fn later_queries_do_not_reuse_captures_or_steal_an_unread_reply() {
    let (caller, mut host, notified) = idle();
    let query = |value| caller.read(move |_| Cell::new(value));
    exhaust(&caller);
    let mut earlier = Box::pin(query(1));
    assert!(earlier.as_mut().now_or_never().is_none());
    poll_host(&mut host, &notified);
    for value in [2, 3, 4] {
        exhaust(&caller);
        let mut current = Box::pin(query(value));
        assert!(current.as_mut().now_or_never().is_none());
        poll_host(&mut host, &notified);
        assert_eq!(current.now_or_never().unwrap().unwrap().get(), value);
    }
    assert_eq!(earlier.now_or_never().unwrap().unwrap().get(), 1);
    exhaust(&caller);
    let input = Cell::new(7);
    let mut different = Box::pin(caller.read(move |_| Cell::new(input.get() * 2)));
    assert!(different.as_mut().now_or_never().is_none());
    poll_host(&mut host, &notified);
    assert_eq!(different.now_or_never().unwrap().unwrap().get(), 14);
}

#[test]
fn losing_the_host_closes_each_kind_of_waiter_and_drops_the_unentered_input() {
    let (caller, host, _) = idle();
    exhaust(&caller);
    let mut send = Box::pin(caller.send(9));
    assert!(send.as_mut().now_or_never().is_none());
    drop(host);
    send.now_or_never().unwrap().unwrap_err();

    let (caller, host, _) = idle();
    exhaust(&caller);
    let capture = Arc::new(());
    let weak = Arc::downgrade(&capture);
    let mut read = Box::pin(caller.read(move |_| -> () {
        drop(capture);
        panic!("unentered request");
    }));
    assert!(read.as_mut().now_or_never().is_none());
    drop(host);
    assert!(weak.upgrade().is_none());
    read.now_or_never().unwrap().unwrap_err();
}

#[test]
fn a_queued_reducer_panic_releases_the_action_and_closes_the_waiter() {
    let runtime = super::ManualRuntime::new();
    let feature = super::Reduce::new(|_: &mut u64, _: &Arc<()>, _| panic!("queued action"));
    let caller = super::Store::builder(0, feature, runtime.runtime())
        .build_for_caller()
        .unwrap();
    let mut host = runtime.take_only_queued_task();
    let notified = Arc::new(super::Notified::default());
    poll_host(&mut host, &notified);
    exhaust(&caller);

    let action = Arc::new(());
    let witness = Arc::downgrade(&action);
    let mut send = Box::pin(caller.send(action));
    assert!(send.as_mut().now_or_never().is_none());
    assert!(witness.upgrade().is_some());

    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        poll_host(&mut host, &notified);
    }));
    assert!(interrupted.is_err());
    assert!(witness.upgrade().is_none());
    send.now_or_never().unwrap().unwrap_err();
    assert!(caller.handle().is_closed());
}

#[test]
fn a_queued_query_panic_closes_the_waiter_and_actor() {
    let (caller, mut host, notified) = idle();
    exhaust(&caller);
    let mut read = Box::pin(caller.read(|_| -> () { panic!("queued query") }));
    assert!(read.as_mut().now_or_never().is_none());
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        poll_host(&mut host, &notified);
    }));
    assert!(interrupted.is_err());
    read.now_or_never().unwrap().unwrap_err();
    assert!(caller.handle().is_closed());
}

/// Panics when notified so tests can distinguish the wake from an earlier failure.
struct FailingWake;

impl Wake for FailingWake {
    fn wake(self: Arc<Self>) {
        panic!("injected reply wake panic");
    }
}

#[test]
fn a_failed_host_wake_preserves_the_direct_query_panic() {
    let (caller, mut host, _) = idle();
    let waker = Waker::from(Arc::new(FailingWake));
    assert!(
        host.as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        caller
            .read(|_| -> () { panic!("failed query") })
            .now_or_never()
    }))
    .unwrap_err();
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"failed query"));
    host.now_or_never().unwrap();
    assert!(caller.handle().is_closed());
}

#[test]
fn replacing_a_waiter_wakes_only_the_latest_task() {
    let (caller, mut host, notified) = idle();
    exhaust(&caller);
    let mut read = Box::pin(caller.read(|_| 42));
    let first = Waker::from(Arc::new(FailingWake));
    assert!(
        read.as_mut()
            .poll(&mut Context::from_waker(&first))
            .is_pending()
    );
    let replacement = Arc::new(super::Notified::default());
    let latest = Waker::from(Arc::clone(&replacement));
    for _ in 0..2 {
        assert!(
            read.as_mut()
                .poll(&mut Context::from_waker(&latest))
                .is_pending()
        );
    }
    poll_host(&mut host, &notified);
    assert!(replacement.0.load(Ordering::Acquire));
    assert_eq!(read.now_or_never().unwrap().unwrap(), 42);
}

#[test]
fn panicking_reply_wake_cannot_revoke_a_queued_commit() {
    let (caller, mut host, notified) = idle();
    exhaust(&caller);
    let mut send = Box::pin(caller.send(1));
    let waker = Waker::from(Arc::new(FailingWake));
    assert!(
        send.as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        poll_host(&mut host, &notified);
    }));
    assert!(interrupted.is_err());
    let task = send.now_or_never().unwrap().unwrap();
    assert!(task.is_finished());
    assert!(caller.handle().is_closed());
}

/// Records the actor's publication and spawn count inside the reply wake.
struct CheckCommit {
    runtime: Arc<super::ManualRuntime>,
    selected: AtomicUsize,
    ready: std::sync::atomic::AtomicBool,
}

impl Wake for CheckCommit {
    fn wake(self: Arc<Self>) {
        assert_eq!(self.selected.load(Ordering::Acquire), 7);
        assert_eq!(
            self.runtime.spawn_count(),
            1,
            "effect launched before reply"
        );
        self.ready.store(true, Ordering::Release);
    }
}

#[test]
fn queued_action_wakes_after_selection_but_before_effect_launch() {
    let runtime = Arc::new(super::ManualRuntime::new());
    let feature = super::Reduce::new(|state: &mut u64, action: &u64, _| {
        *state = *action;
        super::Effect::future(async { None })
    });
    let caller = super::Store::builder(0, feature, runtime.runtime())
        .build_for_caller()
        .unwrap();
    let mut host = runtime.take_only_queued_task();
    let notified = Arc::new(super::Notified::default());
    poll_host(&mut host, &notified);
    let check = Arc::new(CheckCommit {
        runtime: Arc::clone(&runtime),
        selected: AtomicUsize::default(),
        ready: std::sync::atomic::AtomicBool::default(),
    });
    let selector = Arc::clone(&check);
    let mut register = Box::pin(caller.handle().observe_distinct(move |state| {
        selector
            .selected
            .store(usize::try_from(*state).unwrap(), Ordering::Release);
        *state
    }));
    assert!(register.as_mut().now_or_never().is_none());
    poll_host(&mut host, &notified);
    let _values = register.now_or_never().unwrap().unwrap();

    exhaust(&caller);
    let mut send = std::pin::pin!(caller.send(7));
    let waker = Waker::from(Arc::clone(&check));
    assert!(
        send.as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    poll_host(&mut host, &notified);
    assert!(check.ready.load(Ordering::Acquire));
    assert_eq!(runtime.spawn_count(), 2);
    let task = send.now_or_never().unwrap().unwrap();
    assert!(!task.is_finished());
    runtime.take_only_queued_task().now_or_never().unwrap();
    poll_host(&mut host, &notified);
    assert!(task.is_finished());
}
