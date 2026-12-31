//! Tracks an action and the work it starts through RCA.
//!
//! A lineage starts with one registration hold. Each tracked descendant adds a work lease.
//! Shared references alone do not hold work. A registry entry can release its lease
//! before the host finishes tearing down a cancelled future during shutdown.
//! Completion becomes permanent when the last hold ends. Cancellation requests
//! revoke authority separately and do not release those holds.
//!
//! The first wait owns a waker slot. Later waits share an event. Paired fences prevent the
//! last release from missing a concurrent listener. Actor control notifications
//! use a lifecycle epoch so the actor can detect changes before it sleeps.

use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll, Waker};

#[cfg(all(test, loom))]
use loom::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, fence};
#[cfg(not(all(test, loom)))]
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, fence};

use event_listener::Event;
use event_listener::EventListener;

/// Holds one waker. Clone, drop, and wake all run outside the lock.
#[derive(Debug, Default)]
pub(super) struct WakerSlot {
    /// Publication and removal exchange owned wakers under this lock.
    #[cfg(not(all(test, loom)))]
    waker: parking_lot::Mutex<Option<Waker>>,
    /// Model the same exchanges in the registration race tests.
    #[cfg(all(test, loom))]
    waker: loom::sync::Mutex<Option<Waker>>,
}

// Moving an Option cannot unwind. Clone, drop, and wake all run outside the lock.
impl std::panic::RefUnwindSafe for WakerSlot {}

impl WakerSlot {
    /// Exposes the same critical section to the runtime and Loom.
    fn lock(&self) -> impl std::ops::DerefMut<Target = Option<Waker>> + '_ {
        #[cfg(not(all(test, loom)))]
        let slot = self.waker.lock();
        #[cfg(all(test, loom))]
        let slot = self.waker.lock().unwrap();
        slot
    }

    /// Takes the registered waker for use after unlocking.
    pub(super) fn take(&self) -> Option<Waker> {
        self.lock().take()
    }

    /// Returns true if this poll installed a waker. The first registration
    /// needs no lookup; a repeated poll usually needs no clone or drop.
    pub(super) fn register(&self, next: &Waker, registered: &mut bool) -> bool {
        if *registered && self.lock().as_ref().is_some_and(|old| old.will_wake(next)) {
            return false;
        }

        let next = next.clone();
        let previous = self.lock().replace(next);
        *registered = true;
        drop(previous);
        true
    }
}

/// Wakes the single waiter even if a broadcast waker panics.
struct WakeOnDrop(
    /// Take the waker before calling any other waiter.
    Option<Waker>,
);
impl Drop for WakeOnDrop {
    fn drop(&mut self) {
        if let Some(waker) = self.0.take() {
            waker.wake();
        }
    }
}

/// Wakes the actor for admitted commands and lifecycle work.
#[derive(Debug)]
pub(crate) struct ControlWake {
    /// Wrapping lifecycle sequence, published before the wake.
    epoch: AtomicU64,
    /// Separates test probes from the actor that owns the host wait.
    #[cfg(test)]
    changed: Event,
    /// Only the actor or its lending host can be waiting here.
    host: WakerSlot,
    /// Coalesces changes until the host arms another wait.
    notified: AtomicBool,
}

/// Exactly one runtime drives the actor. Application completion listeners still
/// use their own broadcast and never compete for this waker.
struct HostWait<'a> {
    /// The actor's control signal outlives this borrow.
    control: &'a ControlWake,
    /// Avoid a second lock on the first poll.
    registered: bool,
}

impl Future for HostWait<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.control.notified.load(Ordering::Acquire) {
            return Poll::Ready(());
        }
        self.control.host.register(cx.waker(), &mut self.registered);
        if self.control.notified.load(Ordering::Acquire) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl Drop for HostWait<'_> {
    fn drop(&mut self) {
        if self.registered {
            drop(self.control.host.take());
        }
    }
}

impl ControlWake {
    /// Arms the single driver before it rechecks the queue and lifecycle epoch.
    ///
    /// A lending driver drops its wait before returning to the actor loop.
    pub(crate) fn host_wait(&self) -> impl Future<Output = ()> + Unpin + '_ {
        self.notified.swap(false, Ordering::AcqRel);
        HostWait {
            control: self,
            registered: false,
        }
    }

    /// Briefly let a woken reader submit its next ordered read before parking.
    ///
    /// The relaxed load is only a hint. It neither clears the notification nor
    /// replaces the actor's usual epoch, queue, and waker checks.
    pub(crate) fn await_handoff(&self) {
        /// Bound the work even if the reader never asks for another value.
        const MAX_SPINS: usize = 32;
        for _ in 0..MAX_SPINS {
            if self.notified.load(Ordering::Relaxed) {
                break;
            }
            std::hint::spin_loop();
        }
    }

    /// Earlier signals precede arming and the driver's rechecks. Later signals
    /// either take the registered waker or leave the flag set for the next poll.
    fn signal_host(&self) -> WakeOnDrop {
        WakeOnDrop(if self.notified.swap(true, Ordering::AcqRel) {
            None
        } else {
            self.host.take()
        })
    }

    /// Creates an actor signal with no recorded lifecycle changes.
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            epoch: AtomicU64::new(0),
            #[cfg(test)]
            changed: Event::new(),
            host: WakerSlot::default(),
            notified: AtomicBool::new(true),
        })
    }

    /// Publishes a new control epoch, then wakes every registered actor listener.
    ///
    /// This requests another control pass. It does not acknowledge task destruction.
    pub(crate) fn notify(&self) {
        self.record_change();
        self.wake_after_change();
    }

    /// Wakes the actor after the caller has already recorded a lifecycle change.
    pub(crate) fn wake_after_change(&self) {
        let _host = self.signal_host();
        #[cfg(test)]
        self.changed.notify_relaxed(usize::MAX);
    }

    /// Marks a change for the next pass without running a waker. The caller
    /// must arrange a wake, even if a consumer callback panics.
    pub(crate) fn record_change(&self) {
        self.epoch.fetch_add(1, Ordering::Release);
    }

    /// Wakes the actor for admission without requesting lifecycle maintenance.
    ///
    /// The queue lock publishes the command. The host arms its wait before
    /// checking the queue again. Admission leaves the lifecycle epoch alone.
    pub(crate) fn notify_admission(&self) {
        let _host = self.signal_host();
        #[cfg(test)]
        self.changed.notify(usize::MAX);
    }

    /// Reads the lifecycle sequence for comparison with the actor's last processed epoch.
    ///
    /// Equality cannot distinguish a complete wrap between observations. The actor
    /// protocol assumes fewer than 2^64 lifecycle notifications between checks.
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    #[cfg(test)]
    ordinary_test_items! {
        /// Exposes the independent broadcast for control tests.
        pub(crate) fn event(&self) -> &Event {
            &self.changed
        }
    }
}

#[cfg(all(test, loom))]
ordinary_test_items! {
mod control_wake_tests {
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Wake, Waker};

    use loom::sync::atomic::{AtomicBool, Ordering};

    use super::ControlWake;

    struct WakeProbe(AtomicBool);

    impl Wake for WakeProbe {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }

    /// A timer can beat an armed listener while a lifecycle wake is in flight.
    #[test]
    fn a_retired_wait_cannot_steal_the_next_wake() {
        loom::model(|| {
            let control = ControlWake::new();
            let mut old = control.host_wait();
            assert!(Pin::new(&mut old).poll(&mut Context::from_waker(Waker::noop())).is_pending());
            let signal = Arc::clone(&control);
            let producer = loom::thread::spawn(move || {
                signal.notify_admission();
                signal.notify();
            });
            drop(old);
            let mut current = control.host_wait();
            let probe = Arc::new(WakeProbe(AtomicBool::new(false)));
            let waker = Waker::from(Arc::clone(&probe));
            let pending = control.epoch() == 0
                && Pin::new(&mut current).poll(&mut Context::from_waker(&waker)).is_pending();
            producer.join().expect("notification completes");
            if pending {
                assert!(probe.0.load(Ordering::Acquire));
                assert!(Pin::new(&mut current).poll(&mut Context::from_waker(&waker)).is_ready());
            }
            assert_eq!(control.epoch(), 1);
        });
    }

    #[test]
    fn completion_notification_cannot_leave_registered_actor_asleep() {
        loom::model(|| {
            let control = ControlWake::new();
            let producer_control = Arc::clone(&control);
            let producer = loom::thread::spawn(move || {
                producer_control.notify();
                producer_control.notify();
            });

            let consumer_control = Arc::clone(&control);
            let consumer = loom::thread::spawn(move || {
                // Match the actor: register before comparing with its last processed epoch.
                let mut listener = consumer_control.host_wait();
                if consumer_control.epoch() != 0 {
                    producer.join().expect("notifications complete");
                    return;
                }
                let probe = Arc::new(WakeProbe(AtomicBool::new(false)));
                let waker = Waker::from(Arc::clone(&probe));
                let pending = Pin::new(&mut listener)
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending();
                producer.join().expect("notifications complete");
                if pending {
                    assert!(
                        probe.0.load(Ordering::Acquire),
                        "pending actor was not woken"
                    );
                    assert!(
                        Pin::new(&mut listener)
                            .poll(&mut Context::from_waker(&waker))
                            .is_ready(),
                        "woken actor lost its notification",
                    );
                }
            });

            consumer.join().expect("actor registers");
            assert_eq!(control.epoch(), 2);
        });
    }
}
}

/// Separates causal completion ownership from cooperative cancellation authority.
///
/// An `Arc` keeps this metadata alive, but only registration and work leases keep
/// completion pending. These leases track work, not every captured value.
pub(crate) struct LineageState {
    /// One initial registration hold plus one count for each live work lease.
    pending: AtomicUsize,
    /// Records the first cancellation request accepted before observed completion.
    cancelled: AtomicBool,
    /// Publishes the final release before any completion listener can wake.
    terminal: AtomicBool,
    /// Remains true after any event listener registers, even if that waiter leaves.
    finish_interest: AtomicBool,
    /// The first ordinary wait owns this slot. No later wait can reuse it.
    first: WakerSlot,
    /// Only the first ordinary waiter takes this slot. Never reset.
    first_claimed: AtomicBool,
    /// Notifies additional and named waiters after terminal completion.
    changed: Event,
    /// Requests actor control without keeping the actor's signal alive.
    control: Weak<ControlWake>,
}

impl LineageState {
    /// Creates a lineage with one registration hold and no cancellation request.
    ///
    /// The registering owner must call [`Self::finish_registration`] exactly once.
    pub(crate) fn new(control: Weak<ControlWake>) -> Arc<Self> {
        Arc::new(Self {
            pending: AtomicUsize::new(1),
            cancelled: AtomicBool::new(false),
            terminal: AtomicBool::new(false),
            finish_interest: AtomicBool::new(false),
            first: WakerSlot::default(),
            first_claimed: AtomicBool::new(false),
            changed: Event::new(),
            control,
        })
    }

    #[cfg(all(test, not(loom)))]
    ordinary_test_items! {
        /// Acquires a work lease while the caller already owns unfinished work.
        ///
        /// Keep that ownership through this call. Metadata references alone do not
        /// prevent completion. Late admissions must use [`Self::try_add_work`] instead.
        pub(crate) fn add_work(self: &Arc<Self>) -> LineageWork {
            Arc::clone(self).into_work()
        }
    }

    /// Acquires a work lease with an owned lineage reference.
    ///
    /// The caller must own unfinished work. A metadata reference alone cannot
    /// keep a lineage live. Late admissions must use [`Self::try_add_work`].
    pub(crate) fn into_work(self: Arc<Self>) -> LineageWork {
        self.add_work_hold();
        LineageWork { lineage: self }
    }

    /// Acquires a named lease while an existing hold keeps the lineage live.
    pub(crate) fn add_named_work(self: &Arc<Self>) -> NamedWork {
        self.add_work_hold();
        NamedWork(Arc::clone(self))
    }

    /// Increments the pending count when the caller owns a live hold.
    fn add_work_hold(&self) {
        let previous = self.pending.fetch_add(1, Ordering::AcqRel);
        debug_assert!(previous > 0, "terminal lineage cannot accept work");
    }

    /// Acquires a named lease only if the lineage still has live work.
    ///
    /// A cancelled lineage can still own work. This method tracks that ownership;
    /// callers check cancellation authority separately. A zero count never revives.
    pub(crate) fn try_add_work(self: &Arc<Self>) -> Option<NamedWork> {
        let mut pending = self.pending.load(Ordering::Acquire);
        while pending != 0 {
            match self.pending.compare_exchange_weak(
                pending,
                pending + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(NamedWork(Arc::clone(self))),
                Err(current) => pending = current,
            }
        }
        None
    }

    /// Releases the initial registration hold after descendant ownership is installed.
    ///
    /// The registering owner calls this exactly once before completion can occur.
    pub(crate) fn finish_registration(&self) {
        self.complete_work();
    }

    /// Releases a named hold and requests retirement after terminal completion.
    pub(crate) fn finish_named_work(&self) {
        /// Notifies actor control even if a completion listener panics.
        struct NotifyControl<'a>(
            /// Borrows the lineage that the releasing owner still holds.
            &'a LineageState,
        );

        impl Drop for NotifyControl<'_> {
            fn drop(&mut self) {
                if self.0.is_finished()
                    && let Some(control) = self.0.control.upgrade()
                {
                    control.notify();
                }
            }
        }

        let _notify = NotifyControl(self);
        self.complete_work();
    }

    /// Releases one hold and publishes completion when no owner remains.
    ///
    /// Callers own the released count. Completion is published before notification,
    /// so a panicking waker cannot leave the lineage nonterminal.
    fn complete_work(&self) {
        if self.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.terminal.store(true, Ordering::Release);
            // Pair with finish's fence: either completion sees interest or the
            // registered waiter sees terminal, so skipping notify cannot strand it.
            fence(Ordering::SeqCst);
            let _notify = WakeOnDrop(if self.first_claimed.load(Ordering::Acquire) {
                self.first.take()
            } else {
                None
            });
            if self.finish_interest.load(Ordering::Acquire) {
                self.changed.notify_relaxed(usize::MAX);
            }
        }
    }

    /// Records cancellation once and requests actor control if completion was not observed.
    ///
    /// This does not release work. A request concurrent with completion can win;
    /// a request that observes terminal completion has no effect.
    pub(crate) fn cancel(&self) {
        if !self.terminal.load(Ordering::Acquire)
            && !self.cancelled.swap(true, Ordering::AcqRel)
            && let Some(control) = self.control.upgrade()
        {
            control.notify();
        }
    }

    /// Reads whether a cancellation request was accepted, independently of work completion.
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Reads permanent completion after the final registration or work hold ended.
    pub(crate) fn is_finished(&self) -> bool {
        self.terminal.load(Ordering::Acquire)
    }

    /// Polls completion with caller-owned listener storage for this lineage alone.
    ///
    /// Do not reuse another lineage's listener here. The caller retains the listener
    /// on `Ready` and can disarm cancellation before listener destruction invokes
    /// another waker. Notifications never represent partial progress: only the
    /// final release notifies this event.
    pub(crate) fn poll_finish(
        &self,
        listener: &mut Option<EventListener>,
        cx: &mut Context<'_>,
    ) -> Poll<()> {
        if self.is_finished() {
            return Poll::Ready(());
        }
        if listener.is_none() {
            // Interest is permanent: dropping one waiter must not hide another.
            self.finish_interest.store(true, Ordering::Release);
            *listener = Some(self.changed.listen());
            // Register before the paired fence and terminal recheck. Do not rely
            // on the event implementation to supply this cross-atomic ordering.
            fence(Ordering::SeqCst);
            if self.is_finished() {
                return Poll::Ready(());
            }
        }
        // Only terminal completion notifies this event. The notification publishes
        // that monotone state, so Ready needs neither another check nor a retry.
        // The caller owns removal, allowing cancelling observers to disarm before
        // listener drop can invoke another waker.
        Pin::new(
            listener
                .as_mut()
                .expect("completion listener is registered"),
        )
        .poll(cx)
    }

    /// Waits for all holds to end without requesting cancellation on drop.
    pub(crate) async fn finish(&self) {
        /// Releases the waker on drop without transferring the slot to another wait.
        struct First<'a>(
            /// This future is the only writer until it completes or is dropped.
            &'a WakerSlot,
        );
        impl Drop for First<'_> {
            fn drop(&mut self) {
                drop(self.0.take());
            }
        }

        if self.is_finished() {
            return;
        }
        if self.first_claimed.swap(true, Ordering::AcqRel) {
            let mut listener = None;
            std::future::poll_fn(|cx| self.poll_finish(&mut listener, cx)).await;
            return;
        }
        let _first = First(&self.first);
        let mut registered = false;
        std::future::poll_fn(move |cx| {
            if self.is_finished() {
                return Poll::Ready(());
            }
            if !self.first.register(cx.waker(), &mut registered) {
                return Poll::Pending;
            }
            fence(Ordering::SeqCst);
            if self.is_finished() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
}

impl fmt::Debug for LineageState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LineageState")
            .field("pending", &self.pending)
            .field("cancelled", &self.cancelled)
            .field("terminal", &self.terminal)
            .finish_non_exhaustive()
    }
}

/// Owns one unfinished-work count, released once when the lease is dropped.
///
/// When a carrier owns both the payload and the lease, it drops the payload first.
pub(crate) struct LineageWork {
    /// Keeps metadata alive while this lease accounts for unfinished causal work.
    lineage: Arc<LineageState>,
}

impl LineageWork {
    /// Shares the lineage with the next segment without adding a work lease.
    pub(crate) fn share_lineage(&self) -> Arc<LineageState> {
        Arc::clone(&self.lineage)
    }

    /// Borrows the cancellation state without acquiring another lease.
    pub(crate) fn lineage(&self) -> &LineageState {
        &self.lineage
    }
}

impl Drop for LineageWork {
    fn drop(&mut self) {
        self.lineage.complete_work();
    }
}

/// Owns one named hold and requests retirement after terminal completion.
pub(crate) struct NamedWork(
    /// Keeps the lineage alive until release and notification finish.
    Arc<LineageState>,
);

impl Drop for NamedWork {
    fn drop(&mut self) {
        self.0.finish_named_work();
    }
}

#[cfg(all(test, loom))]
ordinary_test_items! {
mod finish_loom_tests {
    use std::sync::{Arc, Weak};
    use std::task::{Context, Wake, Waker};

    use loom::sync::atomic::{AtomicBool, Ordering};

    use super::LineageState;

    struct WakeProbe(AtomicBool);

    impl Wake for WakeProbe {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[test]
    fn completion_cannot_skip_notification_and_strand_finish() {
        check_finish_registration(false);
    }

    #[test]
    fn completion_after_first_waiter_left_still_wakes_a_broadcast_waiter() {
        check_finish_registration(true);
    }

    fn check_finish_registration(after_first: bool) {
        loom::model(move || {
            let lineage = LineageState::new(Weak::new());
            if after_first {
                let mut first = Box::pin(lineage.finish());
                assert!(first.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
            }
            let producer_lineage = Arc::clone(&lineage);
            let producer = loom::thread::spawn(move || {
                producer_lineage.finish_registration();
            });
            let probe = Arc::new(WakeProbe(AtomicBool::new(false)));
            let waker = Waker::from(Arc::clone(&probe));
            let mut finish = std::pin::pin!(lineage.finish());
            let pending = finish
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending();
            if !pending {
                assert!(lineage.is_finished(), "Ready must publish completion");
            }
            producer.join().expect("lineage completes");
            if pending {
                assert!(
                    probe.0.load(Ordering::Acquire),
                    "pending finish was not woken"
                );
                assert!(
                    finish
                        .as_mut()
                        .poll(&mut Context::from_waker(&waker))
                        .is_ready(),
                    "woken finish did not observe completion",
                );
            }
            assert!(lineage.is_finished());
        });
    }

    #[test]
    fn try_add_work_racing_last_release_never_resurrects_completion() {
        loom::model(|| {
            let lineage = LineageState::new(Weak::new());
            let owner = Arc::clone(&lineage);
            let release = loom::thread::spawn(move || owner.finish_registration());
            let work = lineage.try_add_work();
            release.join().expect("registration released");
            let mut finish = std::pin::pin!(lineage.finish());
            let mut context = Context::from_waker(Waker::noop());
            if let Some(work) = work {
                assert!(!lineage.is_finished());
                assert!(finish.as_mut().poll(&mut context).is_pending());
                drop(work);
            }
            assert!(lineage.is_finished());
            assert!(finish.as_mut().poll(&mut context).is_ready());
            assert!(lineage.try_add_work().is_none());
        });
    }
}
}

#[cfg(all(test, not(loom)))]
ordinary_test_items! {
mod finish_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Weak};
    use std::task::{Context, Wake, Waker};

    use super::{ControlWake, LineageState};

    #[derive(Default)]
    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// An abandoned host leaves no callback behind. Replacing a waker or
    /// coalescing a host notification must not suppress the other listeners.
    #[test]
    fn host_rearms_independently_of_control_listeners() {
        let control = ControlWake::new();
        let retired = Arc::new(WakeCount::default());
        let current = Arc::new(WakeCount::default());
        let old = Waker::from(Arc::clone(&retired));
        let next = Waker::from(Arc::clone(&current));

        let mut abandoned = control.host_wait();
        control.await_handoff();
        assert!(std::pin::Pin::new(&mut abandoned).poll(&mut Context::from_waker(&old)).is_pending());
        drop(abandoned);
        assert_eq!(Arc::strong_count(&retired), 2);

        let mut listener = control.event().listen();
        let mut wait = control.host_wait();
        assert!(std::pin::Pin::new(&mut wait).poll(&mut Context::from_waker(&old)).is_pending());
        assert!(std::pin::Pin::new(&mut wait).poll(&mut Context::from_waker(&next)).is_pending());
        control.notify_admission();
        control.await_handoff();
        control.notify();
        assert_eq!(retired.0.load(Ordering::Relaxed), 0);
        assert_eq!(current.0.load(Ordering::Relaxed), 1);
        assert_eq!(control.epoch(), 1);
        assert!(std::pin::Pin::new(&mut listener).poll(&mut Context::from_waker(&next)).is_ready());
        assert!(std::pin::Pin::new(&mut wait).poll(&mut Context::from_waker(&next)).is_ready());
    }

    #[test]
    fn cancellation_notifies_once_and_ignores_observed_completion() {
        let control = ControlWake::new();
        let lineage = LineageState::new(Arc::downgrade(&control));
        lineage.cancel();
        assert!(lineage.is_cancelled());
        assert!(!lineage.is_finished());
        assert_eq!(control.epoch(), 1);
        lineage.cancel();
        assert_eq!(control.epoch(), 1);
        lineage.finish_registration();
        lineage.cancel();
        assert_eq!(control.epoch(), 1);

        let completed = LineageState::new(Arc::downgrade(&control));
        completed.finish_registration();
        completed.cancel();
        assert!(completed.is_finished());
        assert!(!completed.is_cancelled());
        assert_eq!(control.epoch(), 1);
    }

    #[test]
    fn first_waiter_moves_and_disarms_without_stealing_a_broadcast() {
        fn unwind_safe<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
        unwind_safe::<crate::ActionTask>();

        for abandon_first in [false, true] {
            let lineage = LineageState::new(Weak::new());
            let probes = [(); 3].map(|()| Arc::new(WakeCount::default()));
            let wakers = probes.each_ref().map(|probe| Waker::from(Arc::clone(probe)));
            let mut first = Box::pin(lineage.finish());
            let mut second = Box::pin(lineage.finish());

            for waker in &wakers[..2] {
                assert!(first.as_mut().poll(&mut Context::from_waker(waker)).is_pending());
            }
            assert!(second.as_mut().poll(&mut Context::from_waker(&wakers[2])).is_pending());
            if abandon_first {
                drop(first);
                assert_eq!(Arc::strong_count(&probes[1]), 2, "drop releases the waker");
            }

            lineage.finish_registration();
            let calls = probes.map(|probe| probe.0.load(Ordering::Relaxed));
            assert_eq!(calls, [0, usize::from(!abandon_first), 1]);
            assert!(second.as_mut().poll(&mut Context::from_waker(&wakers[2])).is_ready());
        }
    }

    #[test]
    fn dropping_the_previous_waker_can_finish_registration_during_a_repoll() {
        struct LastHold(Arc<LineageState>);

        impl Wake for LastHold {
            fn wake(self: Arc<Self>) {
                panic!("a replaced waker must not be notified");
            }
        }

        impl Drop for LastHold {
            fn drop(&mut self) {
                self.0.finish_registration();
            }
        }

        let lineage = LineageState::new(Weak::new());
        let mut wait = std::pin::pin!(lineage.finish());
        let old = Waker::from(Arc::new(LastHold(Arc::clone(&lineage))));
        assert!(wait.as_mut().poll(&mut Context::from_waker(&old)).is_pending());
        drop(old);
        assert!(!lineage.is_finished());

        // Replacing the stored waker drops its final reference. Completion
        // re-enters the slot and must see the new waker without deadlocking.
        let probe = Arc::new(WakeCount::default());
        let new = Waker::from(Arc::clone(&probe));
        assert!(wait.as_mut().poll(&mut Context::from_waker(&new)).is_ready());
        assert_eq!(probe.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn broadcast_can_drop_the_first_wait_after_its_wake_is_committed() {
        struct DropWait(std::sync::Mutex<Option<crate::RuntimeFuture>>);

        impl Wake for DropWait {
            fn wake(self: Arc<Self>) {
                drop(self.0.lock().unwrap().take());
            }
        }

        let lineage = LineageState::new(Weak::new());
        let probe = Arc::new(WakeCount::default());
        let waiter = Arc::clone(&lineage);
        let mut first = Box::pin(async move { waiter.finish().await });
        let waker = Waker::from(Arc::clone(&probe));
        assert!(first.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());

        let release = Arc::new(DropWait(std::sync::Mutex::new(Some(first))));
        let reentrant = Waker::from(Arc::clone(&release));
        let mut second = std::pin::pin!(lineage.finish());
        assert!(second.as_mut().poll(&mut Context::from_waker(&reentrant)).is_pending());

        lineage.finish_registration();
        assert!(release.0.lock().unwrap().is_none());
        assert_eq!(probe.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_panicking_broadcast_waker_cannot_strand_the_first_waiter() {
        struct Panics;

        impl Wake for Panics {
            fn wake(self: Arc<Self>) {
                panic!("broadcast wake");
            }
        }

        let lineage = LineageState::new(Weak::new());
        let probe = Arc::new(WakeCount::default());
        let mut first = std::pin::pin!(lineage.finish());
        let mut other = std::pin::pin!(lineage.finish());
        let waker = Waker::from(Arc::clone(&probe));
        let panics = Waker::from(Arc::new(Panics));
        assert!(first.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
        assert!(other.as_mut().poll(&mut Context::from_waker(&panics)).is_pending());

        assert!(std::panic::catch_unwind(|| lineage.finish_registration()).is_err());
        assert_eq!(probe.0.load(Ordering::Relaxed), 1);
        assert!(first.as_mut().poll(&mut Context::from_waker(&waker)).is_ready());
    }

    #[test]
    fn completion_wakes_all_remaining_finish_waiters() {
        let lineage = LineageState::new(Weak::new());
        let work = lineage.add_work();
        lineage.finish_registration();
        let first_probe = Arc::new(WakeCount::default());
        let second_probe = Arc::new(WakeCount::default());
        let first_waker = Waker::from(Arc::clone(&first_probe));
        let second_waker = Waker::from(Arc::clone(&second_probe));
        let mut first = Box::pin(lineage.finish());
        let mut second = Box::pin(lineage.finish());
        let mut abandoned = Box::pin(lineage.finish());
        assert!(
            first
                .as_mut()
                .poll(&mut Context::from_waker(&first_waker))
                .is_pending()
        );
        assert!(
            second
                .as_mut()
                .poll(&mut Context::from_waker(&second_waker))
                .is_pending()
        );
        assert!(
            abandoned
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        drop(abandoned);
        assert!(!lineage.is_finished());

        drop(work);

        assert!(lineage.is_finished());
        assert!(first_probe.0.load(Ordering::Relaxed) > 0);
        assert!(second_probe.0.load(Ordering::Relaxed) > 0);
        assert!(
            first
                .as_mut()
                .poll(&mut Context::from_waker(&first_waker))
                .is_ready()
        );
        assert!(
            second
                .as_mut()
                .poll(&mut Context::from_waker(&second_waker))
                .is_ready()
        );
    }

    #[test]
    fn try_add_work_before_last_release_keeps_finish_pending() {
        let lineage = LineageState::new(Weak::new());
        let owner = Arc::clone(&lineage);
        let (release, released) = std::sync::mpsc::sync_channel(0);
        let thread = std::thread::spawn(move || {
            released.recv().expect("release registration");
            owner.finish_registration();
        });
        let work = lineage.try_add_work().expect("registration is still held");
        release.send(()).expect("release owner");
        thread.join().expect("registration released");
        let mut finish = std::pin::pin!(lineage.finish());
        let mut context = Context::from_waker(Waker::noop());
        assert!(finish.as_mut().poll(&mut context).is_pending());
        drop(work);
        assert!(finish.as_mut().poll(&mut context).is_ready());
        assert!(lineage.try_add_work().is_none());
    }

    #[test]
    fn try_add_work_after_last_release_cannot_resurrect_completion() {
        let lineage = LineageState::new(Weak::new());
        let owner = Arc::clone(&lineage);
        std::thread::spawn(move || owner.finish_registration())
            .join()
            .expect("registration released");
        assert!(lineage.try_add_work().is_none());
        assert!(lineage.is_finished());
        let mut finish = std::pin::pin!(lineage.finish());
        assert!(finish.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_ready());
    }

    #[test]
    fn try_add_work_tracks_completion_not_cancellation_authority() {
        let lineage = LineageState::new(Weak::new());
        lineage.cancel();
        let work = lineage.try_add_work().expect("cancelled work is still owned");
        lineage.finish_registration();
        assert!(lineage.is_cancelled());
        assert!(!lineage.is_finished());
        drop(work);
        assert!(lineage.is_finished());
        assert!(lineage.try_add_work().is_none());
    }

    #[test]
    fn contended_work_admission_preserves_last_completion_owner() {
        let lineage = LineageState::new(Weak::new());
        let last_owner = lineage.add_work();
        lineage.finish_registration();
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|threads| {
            for _ in 0..4 {
                threads.spawn(|| {
                    start.wait();
                    for _ in 0..4096 {
                        let work = lineage
                            .try_add_work()
                            .expect("last owner keeps admission open");
                        assert!(!lineage.is_finished());
                        drop(work);
                    }
                });
            }
        });
        assert!(!lineage.is_finished());
        drop(last_owner);
        assert!(lineage.is_finished());
        assert!(lineage.try_add_work().is_none());
    }

    #[test]
    fn diagnostics_lineage_distinguishes_cancellation_from_completion() {
        let lineage = LineageState::new(Weak::new());
        let work = lineage.add_work();
        lineage.finish_registration();
        let task = crate::ActionTask::live(Arc::clone(&lineage));
        assert_eq!(
            format!("{lineage:?}"),
            "LineageState { pending: 1, cancelled: false, terminal: false, .. }",
        );
        assert_eq!(format!("{task:?}"), "ActionTask::Live");
        assert!(!task.is_finished());
        assert!(!task.is_cancelled());

        task.cancel();
        assert_eq!(
            format!("{lineage:?}"),
            "LineageState { pending: 1, cancelled: true, terminal: false, .. }",
        );
        assert!(!task.is_finished());
        drop(work);
        assert_eq!(
            format!("{lineage:?}"),
            "LineageState { pending: 0, cancelled: true, terminal: true, .. }",
        );
        assert_eq!(format!("{task:?}"), "ActionTask::Live");
        assert!(task.is_finished());
        assert!(task.is_cancelled());
    }

    #[test]
    fn finish_after_completion_is_ready_on_first_poll() {
        let lineage = LineageState::new(Weak::new());
        lineage.finish_registration();
        let mut finish = std::pin::pin!(lineage.finish());
        assert!(
            finish
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_ready()
        );
    }
}
}
