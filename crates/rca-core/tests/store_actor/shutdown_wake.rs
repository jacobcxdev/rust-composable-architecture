//! Checks the first failure when a wake also panics.
use super::support::ManualRuntime;
use rca_core::{Effect, Reduce, Store};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Wake, Waker};

/// Panic only once. A second waiter must still receive the closure notification.
#[derive(Default)]
struct FirstFails(AtomicUsize);

impl Wake for FirstFails {
    fn wake(self: Arc<Self>) {
        assert!(self.0.fetch_add(1, Ordering::SeqCst) > 0, "wake");
    }
}

/// Exercise both a failed command and a successful reply whose wake fails.
fn queued<const N: usize>(caller: bool, read: bool) {
    for fail in [false, true] {
        let runtime = ManualRuntime::new();
        let reducer = Reduce::new(move |(): &mut (), _: &u8, _| {
            assert!(!fail, "reduction");
            Effect::none()
        });
        let builder = Store::builder((), reducer, runtime.runtime());
        let (owner, handle) = if caller {
            let owner = builder.build_for_caller().unwrap();
            let handle = owner.handle().clone();
            (Some(owner), handle)
        } else {
            (None, builder.build().unwrap())
        };
        let mut actor = runtime.take_only_queued_task();
        let select = move |(): &()| {
            assert!(!fail, "read");
            [9_u8; N]
        };
        let mut reply = std::pin::pin!(async {
            match (&owner, read) {
                (Some(store), false) => store.send(1).await.map(drop),
                (Some(store), true) => store.read(select).await.map(|v| assert_eq!(v, [9; N])),
                (None, false) => handle.send(1).await.map(drop),
                (None, true) => handle.read(select).await.map(|v| assert_eq!(v, [9; N])),
            }
        });
        let attempts = Arc::new(FirstFails::default());
        let waker = Waker::from(Arc::clone(&attempts));
        assert!(
            reply
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        let mut cx = Context::from_waker(Waker::noop());
        let error = catch_unwind(AssertUnwindSafe(|| actor.as_mut().poll(&mut cx))).unwrap_err();
        let expected = if !fail {
            "wake"
        } else if read {
            "read"
        } else {
            "reduction"
        };
        assert_eq!(error.downcast_ref::<&str>(), Some(&expected));
        drop(actor);
        assert!(handle.is_closed());
        assert_eq!(attempts.0.load(Ordering::SeqCst), 1);
        let Poll::Ready(result) = reply.as_mut().poll(&mut cx) else {
            panic!("caller stayed parked");
        };
        assert_eq!(result.is_err(), fail);
    }
}

#[test]
fn ordinary_action() {
    queued::<1>(false, false);
}
#[test]
fn ordinary_read() {
    queued::<1>(false, true);
}
#[test]
fn caller_action() {
    queued::<1>(true, false);
}
#[test]
fn caller_read() {
    queued::<1>(true, true);
}

#[test]
fn large_ordinary_read() {
    queued::<1024>(false, true);
}

#[test]
fn large_caller_read() {
    queued::<1024>(true, true);
}

/// A failed action must close both receipts before the Store handle drops.
#[test]
fn failed_action_closes_receipts() {
    let runtime = ManualRuntime::new();
    let feature = Reduce::new(|(): &mut (), _: &u8, _| -> Effect<u8> { panic!("reduction") });
    let store = Store::builder((), feature, runtime.runtime())
        .build()
        .unwrap();
    let mut actor = runtime.take_only_queued_task();
    let mut first = std::pin::pin!(store.try_send(1).unwrap().finish());
    let mut second = std::pin::pin!(store.try_send(2).unwrap().finish());
    let attempts = Arc::new(FirstFails::default());
    let waker = Waker::from(Arc::clone(&attempts));
    let mut waiting = Context::from_waker(&waker);
    assert!(first.as_mut().poll(&mut waiting).is_pending());
    assert!(second.as_mut().poll(&mut waiting).is_pending());
    let mut cx = Context::from_waker(Waker::noop());
    let error = catch_unwind(AssertUnwindSafe(|| actor.as_mut().poll(&mut cx))).unwrap_err();
    assert_eq!(error.downcast_ref::<&str>(), Some(&"reduction"));
    drop(actor);
    assert!(store.is_closed());
    assert_eq!(attempts.0.load(Ordering::SeqCst), 2);
    assert!(matches!(first.as_mut().poll(&mut cx), Poll::Ready(Err(_))));
    assert!(matches!(second.as_mut().poll(&mut cx), Poll::Ready(Err(_))));
}

/// The secondary panic can own a value whose destructor also fails.
#[test]
fn panicking_payload_preserves_original_failure() {
    // This last payload has no allocation. Dropping it would start a fourth panic.
    struct LastFailure;
    impl Drop for LastFailure {
        fn drop(&mut self) {
            panic!("the guard must not drop an unknown nested payload");
        }
    }

    let failures: [fn() -> !; 3] = [
        || panic!("payload"),
        || std::panic::panic_any(String::from("owned payload")),
        || std::panic::panic_any(LastFailure),
    ];
    for fail in failures {
        check_payload_failure(fail);
    }
}

/// Unwind through a failed wake and check both the actor and the waiting caller.
fn check_payload_failure(fail: fn() -> !) {
    struct Payload(Arc<AtomicUsize>, fn() -> !);
    impl Drop for Payload {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
            (self.1)();
        }
    }
    struct Fails(Arc<AtomicUsize>, fn() -> !);
    impl Wake for Fails {
        fn wake(self: Arc<Self>) {
            std::panic::panic_any(Payload(Arc::clone(&self.0), self.1));
        }
    }

    let runtime = ManualRuntime::new();
    let feature = Reduce::new(|(): &mut (), _: &u8, _| Effect::none());
    let store = Store::builder((), feature, runtime.runtime())
        .build()
        .unwrap();
    let mut actor = runtime.take_only_queued_task();
    let drops = Arc::new(AtomicUsize::new(0));
    let waker = Waker::from(Arc::new(Fails(Arc::clone(&drops), fail)));
    let mut read = std::pin::pin!(store.read(|()| -> [u8; 1024] { panic!("read") }));
    assert!(
        read.as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    let mut cx = Context::from_waker(Waker::noop());
    let error = catch_unwind(AssertUnwindSafe(|| actor.as_mut().poll(&mut cx))).unwrap_err();
    assert_eq!(error.downcast_ref::<&str>(), Some(&"read"));
    drop(actor);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert!(matches!(read.as_mut().poll(&mut cx), Poll::Ready(Err(_))));
}

/// During owner teardown the same failure must not strand the other sender.
#[test]
fn full_mailbox() {
    for fail in [false, true] {
        let runtime = ManualRuntime::new();
        let feature = Reduce::new(|(): &mut (), _: &u8, _| Effect::none());
        let store = Store::builder((), feature, runtime.runtime())
            .mailbox_capacity(1)
            .build()
            .unwrap();
        let actor = runtime.take_only_queued_task();
        let mut admitted = std::pin::pin!(store.send(1));
        let mut blocked = std::pin::pin!(store.send(2));
        let mut later = std::pin::pin!(store.send(3));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(admitted.as_mut().poll(&mut cx).is_pending());
        let attempts = Arc::new(FirstFails::default());
        let wake = Waker::from(Arc::clone(&attempts));
        let mut waiting = Context::from_waker(&wake);
        assert!(blocked.as_mut().poll(&mut waiting).is_pending());
        assert!(later.as_mut().poll(&mut waiting).is_pending());
        let error = catch_unwind(AssertUnwindSafe(move || {
            let _owner = actor;
            assert!(!fail, "owner");
        }))
        .unwrap_err();
        let expected = if fail { "owner" } else { "wake" };
        assert_eq!(error.downcast_ref::<&str>(), Some(&expected));
        assert!(store.is_closed());
        assert_eq!(attempts.0.load(Ordering::SeqCst), 2);
        for mut request in [admitted, blocked, later] {
            assert!(matches!(
                request.as_mut().poll(&mut cx),
                Poll::Ready(Err(_))
            ));
        }
    }
}
