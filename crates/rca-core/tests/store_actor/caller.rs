//! Checks the handoff between one Store actor and callers, without timing races.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Wake, Waker};
use std::time::Duration;

use super::support::ManualRuntime;
use futures_util::FutureExt as _;
use rca_core::{CallerStore, Effect, Reduce, RuntimeFuture, Store};

#[path = "caller_handoff.rs"]
mod handoff;

/// Records the wake that a real executor needs to resume the owner.
#[derive(Default)]
struct Notified(AtomicBool);

impl Wake for Notified {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }
}

/// Drives the owner to its first idle point and keeps its wake visible.
fn idle() -> (CallerStore<u64, u64>, RuntimeFuture, Arc<Notified>) {
    let runtime = ManualRuntime::new();
    let feature = Reduce::new(|state: &mut u64, action: &u64, _| {
        *state = *state * 10 + action;
        Effect::none()
    });
    let store = Store::builder(0, feature, runtime.runtime())
        .build_for_caller()
        .unwrap();
    let mut host = runtime.take_only_queued_task();
    let notified = Arc::new(Notified::default());
    poll_host(&mut host, &notified);
    (store, host, notified)
}

/// Polls one owner without a background executor.
fn poll_host(host: &mut RuntimeFuture, notified: &Arc<Notified>) {
    let waker = Waker::from(Arc::clone(notified));
    assert!(
        host.as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
}

/// An idle actor may accept a completed future's reply, never an earlier
/// command's place in line. The wrapper still has to retire before finish.
#[test]
fn delayed_reply_can_borrow_only_an_idle_caller_turn() {
    for queued_cancel in [false, true] {
        let runtime = ManualRuntime::new();
        let replied = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&replied);
        let feature = Reduce::new(move |state: &mut u64, action: &u64, _| match action {
            0 => Effect::future(async { Some(7) })
                .delay(Duration::from_secs(1))
                .cancellable_in_flight("search"),
            1 => Effect::cancel("search"),
            value => {
                observed.store(true, Ordering::Release);
                *state = *value;
                Effect::none()
            }
        });
        let caller = Store::builder(0, feature, runtime.runtime())
            .build_for_caller()
            .unwrap();
        let mut host = runtime.take_only_queued_task();
        let notified = Arc::new(Notified::default());
        poll_host(&mut host, &notified);
        let first = caller.send(0).now_or_never().unwrap().unwrap();
        poll_host(&mut host, &notified);
        poll_host(&mut host, &notified);
        let mut effect = runtime.take_only_queued_task();
        let cancel = queued_cancel.then(|| caller.handle().try_send(1).unwrap());
        assert_eq!(effect.as_mut().now_or_never().is_some(), !queued_cancel);
        assert_eq!(replied.load(Ordering::Acquire), !queued_cancel);
        assert!(!first.is_finished());

        poll_host(&mut host, &notified);
        if let Some(cancel) = cancel {
            let _ = cancel.finish().now_or_never().unwrap().unwrap();
            effect.now_or_never().unwrap();
            poll_host(&mut host, &notified);
        }
        first.finish().now_or_never().unwrap();
        assert_eq!(replied.load(Ordering::Acquire), !queued_cancel);
        assert_eq!(
            caller.read(|s| *s).now_or_never().unwrap().unwrap(),
            if queued_cancel { 0 } else { 7 }
        );
    }
}

/// A sender can keep the old delay's capture alive beyond its final poll.
#[test]
fn a_replacement_does_not_reauthorise_an_escaped_sender() {
    let runtime = ManualRuntime::new();
    let (export, receive) = std::sync::mpsc::channel();
    let key = rca_core::CancellationKey::new("search");
    let feature = Reduce::new(move |state: &mut u64, action: &u64, _| match action {
        0 => {
            let export = export.clone();
            Effect::run(move |sender| async move {
                export.send(sender).unwrap();
            })
            .delay(Duration::from_millis(300))
            .cancellable_in_flight_with(&key)
        }
        1 => Effect::future(async { Some(7) })
            .delay(Duration::from_millis(300))
            .cancellable_in_flight_with(&key),
        value => {
            *state = *value;
            Effect::none()
        }
    });
    let caller = Store::builder(0, feature, runtime.runtime())
        .build_for_caller()
        .unwrap();
    let mut host = runtime.take_only_queued_task();
    let notified = Arc::new(Notified::default());
    poll_host(&mut host, &notified);

    let first = caller.send(0).now_or_never().unwrap().unwrap();
    poll_host(&mut host, &notified);
    poll_host(&mut host, &notified);
    runtime.take_only_queued_task().now_or_never().unwrap();
    let retired = receive.try_recv().unwrap();
    poll_host(&mut host, &notified);
    first.finish().now_or_never().unwrap();

    let next = caller.send(1).now_or_never().unwrap().unwrap();
    assert!(retired.send(99).now_or_never().unwrap().is_err());
    poll_host(&mut host, &notified);
    poll_host(&mut host, &notified);
    runtime.take_only_queued_task().now_or_never().unwrap();
    poll_host(&mut host, &notified);
    next.finish().now_or_never().unwrap();
    assert!(retired.send(100).now_or_never().unwrap().is_err());
    assert_eq!(caller.read(|s| *s).now_or_never().unwrap().unwrap(), 7);
}

#[test]
fn named_reply_waits_for_the_owner_and_keeps_its_operation_live() {
    let runtime = ManualRuntime::new();
    let feature = Reduce::new(|state: &mut u8, action: &u8, _| match action {
        0 => Effect::future(async { Some(7) }).named("lookup", rca_core::OperationPolicy::Coexist),
        value => {
            *state = *value;
            Effect::none()
        }
    });
    let caller = Store::builder(0, feature, runtime.runtime())
        .build_for_caller()
        .unwrap();
    let mut host = runtime.take_only_queued_task();
    let notified = Arc::new(Notified::default());
    poll_host(&mut host, &notified);
    let task = caller.send(0).now_or_never().unwrap().unwrap();
    let mut effect = runtime.take_only_queued_task();
    let operation = caller.handle().operation("lookup");
    let mut capture = std::pin::pin!(operation.capture());
    assert!(capture.as_mut().now_or_never().is_none());
    poll_host(&mut host, &notified);
    let mut wait = std::pin::pin!(capture.now_or_never().unwrap().unwrap());

    // Even with the actor idle, the operation must retain its queued reply.
    assert!(effect.as_mut().now_or_never().is_none());
    assert!(wait.as_mut().now_or_never().is_none());
    poll_host(&mut host, &notified);
    assert_eq!(caller.read(|s| *s).now_or_never().unwrap().unwrap(), 7);
    assert!(wait.as_mut().now_or_never().is_none());
    effect.now_or_never().unwrap();
    wait.now_or_never().unwrap().unwrap();
    poll_host(&mut host, &notified);
    assert!(task.is_finished());
}

#[test]
fn a_future_without_a_reply_wakes_the_owner_to_finish_without_another_turn() {
    let runtime = ManualRuntime::new();
    let feature = Reduce::new(|count: &mut usize, (): &(), _| {
        *count += 1;
        Effect::future(async { None })
    });
    let caller = Store::builder(0, feature, runtime.runtime())
        .build_for_caller()
        .unwrap();
    let mut host = runtime.take_only_queued_task();
    let notified = Arc::new(Notified::default());
    poll_host(&mut host, &notified);
    let task = caller.send(()).now_or_never().unwrap().unwrap();
    assert!(!notified.0.load(Ordering::Acquire));
    runtime.take_only_queued_task().now_or_never().unwrap();
    assert!(notified.0.load(Ordering::Acquire));
    assert!(!task.is_finished());
    poll_host(&mut host, &notified);
    assert!(task.is_finished());
    assert_eq!(caller.read(|s| *s).now_or_never().unwrap().unwrap(), 1);
}

#[test]
fn stopped_owner_drops_the_reply_before_its_last_key() {
    for keep_caller in [false, true] {
        assert_stopped_reply_order(keep_caller);
    }
}

/// Losing the owner inside a poll can leave either a closed caller or no
/// handoff at all. The reply must still drop before its cancellation key.
fn assert_stopped_reply_order(keep_caller: bool) {
    use std::sync::{Mutex, Weak};

    #[derive(Hash, Eq, PartialEq)]
    struct Key;

    struct Reply(Weak<Key>, Arc<AtomicBool>);
    impl Drop for Reply {
        fn drop(&mut self) {
            self.1.store(self.0.upgrade().is_some(), Ordering::Release);
        }
    }

    let runtime = ManualRuntime::new();
    let host = Arc::new(Mutex::new(None::<RuntimeFuture>));
    let saved = Arc::clone(&host);
    let released = Arc::new(AtomicBool::new(false));
    let witness = Arc::clone(&released);
    let feature = Reduce::new(move |(): &mut (), action: &Option<Reply>, _| {
        assert!(action.is_none(), "stale reply reached the reducer");
        let key = Arc::new(Key);
        let reply = Reply(Arc::downgrade(&key), Arc::clone(&witness));
        let saved = Arc::clone(&saved);
        Effect::future(async move {
            drop(saved.lock().unwrap().take());
            Some(Some(reply))
        })
        .cancellable(key)
    });
    let store = Store::builder((), feature, runtime.runtime())
        .build_for_caller()
        .unwrap();
    let mut owner = runtime.take_only_queued_task();
    poll_host(&mut owner, &Arc::new(Notified::default()));
    *host.lock().unwrap() = Some(owner);

    let task = store.send(None).now_or_never().unwrap().unwrap();
    let retained = keep_caller.then_some(store);
    runtime.take_only_queued_task().now_or_never().unwrap();
    assert!(released.load(Ordering::Acquire));
    assert!(task.is_finished());
    drop(retained);
}

/// A reply can queue a cancellation before its sequence moves on. Keep the
/// reply on the host so the next control pass cannot start the suffix early.
#[test]
fn cancellation_from_a_reply_can_stop_its_sequence() {
    use std::sync::Mutex;

    let runtime = ManualRuntime::new();
    let handle = Arc::new(Mutex::new(None::<Store<u64, u64>>));
    let saved = Arc::clone(&handle);
    let feature = Reduce::new(move |state: &mut u64, action: &u64, _| match action {
        0 => Effect::concatenate([
            Effect::future(async { Some(1) }).cancellable("first"),
            Effect::send(3),
        ]),
        1 => {
            *state = 1;
            let store = saved.lock().unwrap().take().unwrap();
            drop(store.try_send(2).unwrap());
            Effect::none()
        }
        2 => {
            *state = 2;
            Effect::cancel("first")
        }
        _ => panic!("cancelled suffix ran"),
    });
    let caller = Store::builder(0, feature, runtime.runtime())
        .build_for_caller()
        .unwrap();
    *handle.lock().unwrap() = Some(caller.handle().clone());
    let mut host = runtime.take_only_queued_task();
    let notified = Arc::new(Notified::default());
    poll_host(&mut host, &notified);
    let first = caller.send(0).now_or_never().unwrap().unwrap();
    let mut effect = runtime.take_only_queued_task();
    let done = effect.as_mut().now_or_never().is_some();
    poll_host(&mut host, &notified);
    if !done {
        effect.now_or_never().unwrap();
        poll_host(&mut host, &notified);
    }
    assert!(
        runtime.take_queued_tasks().is_empty(),
        "suffix was launched"
    );
    assert!(first.is_finished());
    assert_eq!(caller.read(|s| *s).now_or_never().unwrap().unwrap(), 2);
}

#[test]
fn a_caller_cannot_overtake_an_admitted_write_or_shutdown() {
    let (caller, mut host, notified) = idle();
    assert_eq!(
        format!("{caller:?}"),
        "CallerStore { store: Store { closed: false, .. }, .. }"
    );
    drop(caller.send(9));
    caller
        .send(1)
        .now_or_never()
        .unwrap()
        .unwrap()
        .finish()
        .now_or_never()
        .unwrap();
    assert_eq!(caller.read(|s| *s).now_or_never().unwrap().unwrap(), 1);
    assert!(!notified.0.load(Ordering::Acquire));

    let second = caller.handle().try_send(2).unwrap();
    let mut read = Box::pin(caller.read(|state| *state));
    let mut third = Box::pin(caller.send(3));
    assert!(read.as_mut().now_or_never().is_none());
    assert!(third.as_mut().now_or_never().is_none());
    poll_host(&mut host, &notified);
    let _ = second.finish().now_or_never().unwrap().unwrap();
    assert_eq!(read.now_or_never().unwrap().unwrap(), 12);
    let _ = third.now_or_never().unwrap().unwrap();
    assert_eq!(caller.read(|s| *s).now_or_never().unwrap().unwrap(), 123);

    let mut stop = Box::pin(caller.handle().shutdown());
    assert!(stop.as_mut().now_or_never().is_none());
    let mut after = Box::pin(caller.send(4));
    assert!(after.as_mut().now_or_never().is_none());
    host.now_or_never().unwrap();
    stop.now_or_never().unwrap().unwrap();
    after.now_or_never().unwrap().unwrap_err();
}

#[test]
fn consecutive_reads_return_control_to_the_runtime() {
    let (caller, mut host, notified) = idle();
    for _ in 0..64 {
        assert_eq!(caller.read(|s| *s).now_or_never().unwrap().unwrap(), 0);
    }
    assert!(!notified.0.load(Ordering::Acquire));

    let mut next = Box::pin(caller.send(3));
    assert!(next.as_mut().now_or_never().is_none());
    assert!(notified.0.load(Ordering::Acquire));
    poll_host(&mut host, &notified);
    let _ = next.now_or_never().unwrap().unwrap();
    assert_eq!(caller.read(|s| *s).now_or_never().unwrap().unwrap(), 3);
}

#[test]
fn a_query_panic_closes_both_paths() {
    let (caller, host, notified) = idle();
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        caller
            .read(|_| -> () { panic!("failed query") })
            .now_or_never()
    }))
    .unwrap_err();
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"failed query"));
    assert!(notified.0.load(Ordering::Acquire));
    host.now_or_never().unwrap();
    assert!(caller.handle().is_closed());
    assert_eq!(caller.handle().try_send(2).unwrap_err().into_action(), 2);
    caller.read(|s| *s).now_or_never().unwrap().unwrap_err();
}

#[test]
fn an_observer_sees_direct_and_queued_commits_in_the_same_order() {
    let (caller, mut host, notified) = idle();
    let mut subscribe = Box::pin(caller.handle().observe(|state| *state));
    assert!(subscribe.as_mut().now_or_never().is_none());
    poll_host(&mut host, &notified);
    let mut values = subscribe.now_or_never().unwrap().unwrap();
    assert_eq!(values.next().now_or_never().unwrap(), Some(0));

    let _ = caller.send(1).now_or_never().unwrap().unwrap();
    assert!(values.next().now_or_never().is_none());
    poll_host(&mut host, &notified);
    assert_eq!(values.next().now_or_never().unwrap(), Some(1));
    let accepted = caller.handle().try_send(2).unwrap();
    poll_host(&mut host, &notified);
    let _ = accepted.finish().now_or_never().unwrap().unwrap();
    assert!(values.next().now_or_never().is_none());
    poll_host(&mut host, &notified);
    assert_eq!(values.next().now_or_never().unwrap(), Some(12));
    drop(host);
    assert!(values.next().now_or_never().unwrap().is_none());
    caller.send(3).now_or_never().unwrap().unwrap_err();
}

#[test]
fn admission_while_the_caller_has_the_actor_wakes_the_waiting_host() {
    let (caller, mut host, notified) = idle();
    let handle = caller.handle().clone();
    let woken = Arc::clone(&notified);
    let (value, mut host, receipt) = caller
        .read(move |state| {
            let receipt = handle.try_send(7).unwrap();
            assert!(woken.0.swap(false, Ordering::AcqRel));
            poll_host(&mut host, &woken);
            assert!(!woken.0.load(Ordering::Acquire));
            (*state, host, receipt)
        })
        .now_or_never()
        .unwrap()
        .unwrap();

    assert_eq!(value, 0);
    assert!(notified.0.load(Ordering::Acquire));
    poll_host(&mut host, &notified);
    let _ = receipt.finish().now_or_never().unwrap().unwrap();
    assert_eq!(caller.read(|s| *s).now_or_never().unwrap().unwrap(), 7);
}

#[test]
fn runtime_loss_during_a_turn_closes_the_store_and_discards_the_backlog() {
    let (caller, host, _) = idle();
    let handle = caller.handle().clone();
    let result = caller
        .read(move |_| {
            let receipt = handle.try_send(7).unwrap();
            drop(host);
            assert!(handle.is_closed());
            receipt.finish().now_or_never().unwrap().unwrap_err();
        })
        .now_or_never()
        .unwrap();

    assert!(result.is_err());
    assert!(caller.handle().is_closed());
    caller.send(1).now_or_never().unwrap().unwrap_err();
}

#[test]
fn host_unwind_while_on_loan_fails_the_queued_typed_request() {
    use rca_core::{Feature, FeatureContext, Task, TaskAccessReason, TaskContext, TaskProgress};

    struct Root(async_channel::Sender<TaskContext<(), ()>>);
    impl Feature for Root {
        type State = ();
        type Action = ();

        fn update(&mut self, (): &mut (), (): &(), context: &mut FeatureContext<'_, (), ()>) {
            let supply = self.0.clone();
            context.task(Task::run(move |context| async move {
                supply.try_send(context).unwrap();
                std::future::pending::<()>().await;
            }));
        }
    }

    let runtime = ManualRuntime::new();
    let (supply, supplied) = async_channel::bounded(1);
    let caller = Store::builder((), Root(supply), runtime.runtime())
        .build_for_caller()
        .unwrap();
    let mut host = runtime.take_only_queued_task();
    let notified = Arc::new(Notified::default());
    poll_host(&mut host, &notified);
    let _task = caller.send(()).now_or_never().unwrap().unwrap();
    let mut body = runtime.take_only_queued_task();
    assert!(body.as_mut().now_or_never().is_none());
    let context = supplied.try_recv().unwrap();
    let result = caller
        .read(move |()| {
            let mut pending = std::pin::pin!(context.read(|()| ()));
            assert!(pending.as_mut().now_or_never().is_none());
            let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let _worker = host;
                panic!("runtime lost");
            }));
            assert!(failure.is_err());
            let error = pending.now_or_never().unwrap().unwrap_err();
            assert_eq!(error.reason(), TaskAccessReason::ActorFailed);
            assert_eq!(error.progress(), TaskProgress::NotStarted);
        })
        .now_or_never()
        .unwrap();
    assert!(result.is_err());
}

#[test]
fn direct_registration_hands_timer_cancellation_back_to_the_owner() {
    let runtime = ManualRuntime::new();
    let feature = Reduce::new(|state: &mut usize, action: &u8, _| match action {
        1 => Effect::send_after(Duration::from_secs(1), 3).cancellable("delayed"),
        2 => Effect::cancel("delayed"),
        _ => {
            *state += 1;
            Effect::none()
        }
    });
    let caller = Store::builder(0, feature, runtime.runtime())
        .build_for_caller()
        .unwrap();
    let mut host = runtime.take_only_queued_task();
    let notified = Arc::new(Notified::default());
    poll_host(&mut host, &notified);

    let first = caller.send(1).now_or_never().unwrap().unwrap();
    assert!(notified.0.load(Ordering::Acquire));
    let mut cancel = Box::pin(caller.send(2));
    assert!(cancel.as_mut().now_or_never().is_none());
    poll_host(&mut host, &notified);
    let _ = cancel.now_or_never().unwrap().unwrap();
    first.finish().now_or_never().unwrap();
    assert_eq!(caller.read(|s| *s).now_or_never().unwrap().unwrap(), 0);
}

#[test]
fn owner_loss_while_sampling_the_reply_clock_skips_the_reducer() {
    use super::support::ManualDriver;
    use rca_core::{MonotonicInstant, Runtime, RuntimeDriver};

    /// The reply samples time after borrowing the idle actor, before reduction.
    #[derive(Debug)]
    struct StopOnClock(ManualDriver, async_channel::Receiver<RuntimeFuture>);

    impl RuntimeDriver for StopOnClock {
        fn spawn(&self, task: RuntimeFuture) {
            self.0.spawn(task);
        }

        fn now(&self) -> MonotonicInstant {
            drop(self.1.try_recv());
            self.0.now()
        }

        fn sleep_until(&self, deadline: MonotonicInstant) -> RuntimeFuture {
            self.0.sleep_until(deadline)
        }

        fn yield_now(&self) -> RuntimeFuture {
            self.0.yield_now()
        }
    }

    let runtime = ManualRuntime::new();
    let driver = ManualDriver {
        shared: Arc::clone(&runtime.shared),
    };
    let (stop, owner) = async_channel::bounded(1);
    let feature = Reduce::new(|(): &mut (), reply: &bool, _| {
        assert!(!reply, "reply reduced after loss of the owner");
        Effect::future(async { Some(true) })
    });
    let caller = Store::builder((), feature, Runtime::new(StopOnClock(driver, owner)))
        .build_for_caller()
        .unwrap();
    let mut host = runtime.take_only_queued_task();
    poll_host(&mut host, &Arc::new(Notified::default()));
    let task = caller.send(false).now_or_never().unwrap().unwrap();
    stop.try_send(host).unwrap();
    runtime.take_only_queued_task().now_or_never().unwrap();
    assert!(caller.handle().is_closed());
    assert!(task.is_cancelled());
    assert!(task.is_finished());
}

#[test]
fn owner_loss_before_commit_rejects_queued_commands_and_skips_effects() {
    for waiting in [false, true] {
        let runtime = ManualRuntime::new();
        let interrupt = Arc::new(std::sync::Mutex::new(None::<Box<dyn FnOnce() + Send>>));
        let stop = Arc::clone(&interrupt);
        let feature = Reduce::new(move |state: &mut u64, action: &u64, _| {
            *state += action;
            let callback = stop.lock().unwrap().take().unwrap();
            callback();
            Effect::future(async { Some(99) })
        });
        let caller = Store::builder(0, feature, runtime.runtime())
            .build_for_caller()
            .unwrap();
        let mut host = runtime.take_only_queued_task();
        let notified = Arc::new(Notified::default());
        poll_host(&mut host, &notified);
        let handle = caller.handle().clone();
        *interrupt.lock().unwrap() = Some(Box::new(move || {
            let receipt = handle.try_send(7).unwrap();
            let mut read = Box::pin(handle.read(|s| *s));
            assert!(read.as_mut().now_or_never().is_none());
            if waiting {
                poll_host(&mut host, &notified);
            }
            drop(host);
            assert!(handle.is_closed());
            handle.try_send(9).unwrap_err();
            receipt.finish().now_or_never().unwrap().unwrap_err();
            read.now_or_never().unwrap().unwrap_err();
        }));
        caller.send(1).now_or_never().unwrap().unwrap_err();
        assert_eq!(runtime.spawn_count(), 1);
    }
}

#[cfg(feature = "test-util")]
#[test]
fn an_assertion_gate_keeps_caller_reads_on_the_runtime() {
    let runtime = ManualRuntime::new();
    let caller = Store::builder(
        7,
        Reduce::new(|_: &mut u64, (): &(), _| Effect::none()),
        runtime.runtime(),
    )
    .assertion_gate(rca_core::testing::AssertionGate::new())
    .build_for_caller()
    .unwrap();
    let mut host = runtime.take_only_queued_task();
    let notified = Arc::new(Notified::default());
    poll_host(&mut host, &notified);

    let mut read = std::pin::pin!(caller.read(|count| *count));
    assert!(read.as_mut().now_or_never().is_none());
    poll_host(&mut host, &notified);
    assert_eq!(read.now_or_never().unwrap().unwrap(), 7);
}

#[cfg(feature = "test-util")]
#[test]
fn a_caller_does_not_bypass_a_transaction_gate() {
    let runtime = ManualRuntime::new();
    let gate = rca_core::testing::TransactionGate::new();
    let feature = Reduce::new(|count: &mut u64, by: &u64, _| {
        *count += by;
        Effect::none()
    });
    let caller = Store::builder(0, feature, runtime.runtime())
        .transaction_gate(gate.clone())
        .build_for_caller()
        .unwrap();
    let mut host = runtime.take_only_queued_task();
    let notified = Arc::new(Notified::default());
    poll_host(&mut host, &notified);

    assert!(gate.reserve_root());
    let mut send = std::pin::pin!(caller.send(2));
    assert!(send.as_mut().now_or_never().is_none());
    poll_host(&mut host, &notified);
    let task = send.now_or_never().unwrap().unwrap();
    assert!(gate.acknowledge(gate.boundary().unwrap()));
    poll_host(&mut host, &notified);
    task.finish().now_or_never().unwrap();

    let mut read = std::pin::pin!(caller.read(|count| *count));
    assert!(read.as_mut().now_or_never().is_none());
    poll_host(&mut host, &notified);
    assert_eq!(read.now_or_never().unwrap().unwrap(), 2);
}

#[test]
fn other_producers_keep_their_independent_owner() {
    let runtime = ManualRuntime::new();
    let feature = Reduce::new(|state: &mut u64, action: &u64, _| {
        *state += action;
        Effect::none()
    });
    let caller = Store::builder(0, feature, runtime.runtime())
        .mailbox_capacity(1)
        .build_for_caller()
        .unwrap();
    runtime.start_all();
    std::thread::scope(|scope| {
        for step in 1..=4 {
            let caller = &caller;
            scope.spawn(move || {
                futures_executor::block_on(async {
                    for _ in 0..256 {
                        let _ = if step % 2 == 0 {
                            caller.send(step).await.unwrap()
                        } else {
                            caller.handle().send(step).await.unwrap()
                        };
                    }
                });
            });
        }
    });

    futures_executor::block_on(async {
        assert_eq!(caller.read(|s| *s).await.unwrap(), 2560);
        caller.handle().shutdown().await.unwrap();
    });
    for result in runtime.join_all() {
        result.unwrap();
    }
}

#[test]
fn owner_loss_in_a_selector_does_not_retract_the_stamped_action() {
    let runtime = ManualRuntime::new();
    let feature = Reduce::new(|state: &mut u64, action: &u64, _| {
        *state += action;
        Effect::future(async { Some(99) })
    });
    let caller = Store::builder(0, feature, runtime.runtime())
        .build_for_caller()
        .unwrap();
    let mut host = runtime.take_only_queued_task();
    let notified = Arc::new(Notified::default());
    poll_host(&mut host, &notified);
    let stop = Arc::new(std::sync::Mutex::new(None));
    let trigger = Arc::clone(&stop);
    let mut subscribe = Box::pin(caller.handle().observe(move |state| {
        if *state == 1 {
            let worker = trigger.lock().unwrap().take().unwrap();
            drop(worker);
        }
        *state
    }));
    assert!(subscribe.as_mut().now_or_never().is_none());
    poll_host(&mut host, &notified);
    let _values = subscribe.now_or_never().unwrap().unwrap();
    *stop.lock().unwrap() = Some(host);
    let receipt = caller.send(1).now_or_never().unwrap().unwrap();
    assert_eq!(runtime.spawn_count(), 1);
    receipt.finish().now_or_never().unwrap();
    assert!(caller.handle().is_closed());
    caller.send(2).now_or_never().unwrap().unwrap_err();
}
