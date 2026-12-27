//! Private bounded command admission; the actor uses its existing control wake.
//!
//! The queue lock orders admission, dequeue and closure. Each transition
//! publishes whether an open queue is empty before releasing the lock.
//! Capacity notifications grant a retry, not a reserved slot or producer
//! fairness. Accepted messages remain FIFO. All waker callbacks run after
//! releasing the queue lock.
//! Standard channel errors describe rejection without supplying queue storage.

use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::num::NonZeroUsize;
use std::pin::Pin;
#[cfg(not(all(test, loom)))]
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::Poll;

use event_listener::Event;
#[cfg(all(test, loom))]
use loom::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicU8},
};
#[cfg(not(all(test, loom)))]
use parking_lot::{Mutex, MutexGuard};
#[cfg(not(all(test, loom)))]
use std::sync::atomic::{AtomicBool, AtomicU8};

pub(super) use std::sync::mpsc::{RecvError, SendError, TryRecvError, TrySendError};

/// Open and empty. Only this state allows the caller to borrow the next turn.
const IDLE: u8 = 0;
/// Open with at least one admitted command.
const QUEUED: u8 = 1;
/// Closed, whether or not the receiver has drained the remaining commands.
const CLOSED: u8 = 2;

/// Shared queue storage retained until both transport endpoints are dropped.
struct Channel<T> {
    /// Preallocated admitted payloads; the lock also serialises the close transition.
    queue: Mutex<VecDeque<T>>,
    /// Logical bound, independent of any spare capacity reserved by `VecDeque`.
    capacity: usize,
    /// Only the queue lock holder writes this state. Closure is permanent.
    status: AtomicU8,
    /// Remains true after the first capacity waiter, including after cancellation.
    capacity_interest: AtomicBool,
    /// Wakes blocked producers after capacity is released or admission closes.
    send_ops: Event,
}

// Like the previous ConcurrentQueue, the transport never lends payload access.
// Private mapping only moves fields; notifications and payload destruction
// happen after releasing the queue guard, leaving no partial queue mutation.
impl<T> std::panic::UnwindSafe for Channel<T> {}
impl<T> std::panic::RefUnwindSafe for Channel<T> {}

/// The ingress-owned endpoint; producers share ingress rather than clone senders.
pub(super) struct Sender<T>(
    /// Keeps queued payloads alive even after the receiver closes or is dropped.
    Arc<Channel<T>>,
);
/// The actor-owned endpoint; dropping it closes admission without draining payloads.
pub(super) struct Receiver<T>(
    /// Shares queue ownership until actor teardown releases the receiver.
    Arc<Channel<T>>,
);

/// Lets the runtime revoke a borrowed actor without taking that actor back.
pub(super) struct Retirement<T>(Arc<Channel<T>>);

impl<T> Retirement<T> {
    /// Closes admission before publishing failure. Detach all commands before
    /// the first wake so an unwind also releases the rest of the backlog.
    pub(super) fn reject(&self, on_closed: impl FnOnce(), reject: impl FnMut(T)) {
        let mut waiting = VecDeque::new();
        self.0.close(|| {
            waiting = std::mem::take(&mut *self.0.lock());
            on_closed();
        });
        waiting.into_iter().for_each(reject);
    }
}

/// Preallocates a nonempty bounded queue with one ingress and one actor endpoint.
pub(super) fn bounded<T>(capacity: NonZeroUsize) -> (Sender<T>, Receiver<T>) {
    let channel = Arc::new(Channel {
        queue: Mutex::new(VecDeque::with_capacity(capacity.get())),
        capacity: capacity.get(),
        status: AtomicU8::new(IDLE),
        capacity_interest: AtomicBool::new(false),
        send_ops: Event::new(),
    });
    (Sender(Arc::clone(&channel)), Receiver(channel))
}

impl<T> Sender<T> {
    /// Admits one input, converting it only after the closed and capacity checks.
    ///
    /// `make` runs under the queue lock. Only private, total command-envelope
    /// constructors belong here. A bounded library-owned erased-call allocation
    /// is permitted; state selection, user callbacks and payload destruction are
    /// not. A function pointer excludes captures but does not enforce this rule:
    /// audit every caller. Rejection returns the original input without conversion.
    pub(super) fn try_send_map<U>(
        &self,
        input: U,
        make: fn(U) -> T,
    ) -> Result<(), TrySendError<U>> {
        let mut queue = self.0.lock();
        if self.0.status.load(Ordering::Relaxed) == CLOSED {
            return Err(TrySendError::Disconnected(input));
        }
        if queue.len() == self.0.capacity {
            return Err(TrySendError::Full(input));
        }
        // Queue storage is preallocated. Only an admitted envelope is made;
        // Full/Closed leave the typed input untouched and do not call make.
        queue.push_back(make(input));
        if queue.len() == 1 {
            self.0.status.store(QUEUED, Ordering::Release);
        }
        Ok(())
    }

    /// Admits an existing envelope or returns it unchanged without waiting.
    pub(super) fn try_send(&self, value: T) -> Result<(), TrySendError<T>> {
        self.try_send_map(value, std::convert::identity)
    }

    /// Waits for capacity, then notifies admission outside the queue lock.
    ///
    /// Dropping the future before admission drops its input; dropping it after
    /// admission cannot retract the queued value.
    pub(super) fn send(
        &self,
        value: T,
        on_admitted: impl Fn(),
    ) -> impl Future<Output = Result<(), SendError<T>>> {
        self.send_map(value, std::convert::identity, on_admitted)
    }

    /// Keeps input typed while awaiting capacity and converts only on admission.
    ///
    /// `make` has the same locked-construction contract as [`Self::try_send_map`].
    /// `on_admitted` runs after unlocking and before retiring the capacity listener,
    /// which may wake another producer. Its panic does not undo queue admission.
    /// Completed futures retain no capacity notification; repolling them is not
    /// part of this private protocol.
    pub(super) fn send_map<U>(
        &self,
        value: U,
        make: fn(U) -> T,
        on_admitted: impl Fn(),
    ) -> impl Future<Output = Result<(), SendError<U>>> {
        let mut message = Some(value);
        let mut listener: Option<event_listener::EventListener> = None;
        poll_fn(move |context| {
            while let Some(value) = message.take() {
                match self.try_send_map(value, make) {
                    Ok(()) => {
                        // Publish the actor wake after unlocking, before listener
                        // cleanup can run another producer's panicking waker.
                        on_admitted();
                        // Retaining a completed future must not retain a listener
                        // that can consume another sender's capacity notification.
                        drop(listener.take());
                        return Poll::Ready(Ok(()));
                    }
                    Err(TrySendError::Disconnected(value)) => {
                        drop(listener.take());
                        return Poll::Ready(Err(SendError(value)));
                    }
                    Err(TrySendError::Full(value)) => message = Some(value),
                }
                if let Some(waiting) = listener.as_mut() {
                    if Pin::new(waiting).poll(context).is_pending() {
                        return Poll::Pending;
                    }
                    listener = None;
                } else {
                    // Register then retry, including a concurrent close.
                    // A dequeue before the retry is visible to that retry.
                    // Otherwise its queue lock observes this interest publication.
                    self.0.capacity_interest.store(true, Ordering::Release);
                    listener = Some(self.0.send_ops.listen());
                }
            }
            Poll::Pending
        })
    }

    /// Closes once, running the callback and waking senders outside the queue lock.
    ///
    /// Returns whether this call changed admission state; it does not drain payloads.
    pub(super) fn close(&self, on_closed: impl FnOnce()) -> bool {
        self.0.close(on_closed)
    }
}

impl<T> Receiver<T> {
    /// Shares terminal authority without adding a producer or a second consumer.
    pub(super) fn retirement(&self) -> Retirement<T> {
        Retirement(Arc::clone(&self.0))
    }

    /// Reserves the next turn for the sole consumer if no earlier command exists.
    ///
    /// The consumer must retain exclusive access until it completes the turn.
    /// The acquire pairs with publication under the queue lock. A sender
    /// that publishes after this check queues behind the reserved turn.
    pub(super) fn is_idle(&self) -> bool {
        self.0.status.load(Ordering::Acquire) == IDLE
    }

    /// Removes the oldest payload and notifies capacity interest outside the lock.
    ///
    /// Queued values remain readable after closure. A panicking producer waker
    /// unwinds after removal; the removed payload is dropped, not put back.
    pub(super) fn try_recv(&self) -> Result<T, TryRecvError> {
        if self.is_idle() {
            return Err(TryRecvError::Empty);
        }

        let result = {
            let mut queue = self.0.lock();
            match queue.pop_front() {
                Some(value) => {
                    if queue.is_empty() && self.0.status.load(Ordering::Relaxed) != CLOSED {
                        self.0.status.store(IDLE, Ordering::Release);
                    }
                    Ok(value)
                }
                // This is the sole consumer. After the idle check, only
                // closure can leave us without a command to take.
                None => Err(TryRecvError::Disconnected),
            }
        };
        if result.is_ok() && self.0.capacity_interest.load(Ordering::Acquire) {
            // No queue guard is held across waker notification.
            self.0.send_ops.notify_additional(1);
        }
        result
    }

    /// Closes producer admission without draining already queued values.
    pub(super) fn close(&self) -> bool {
        self.0.close(|| {})
    }

    /// Observes the published close transition without acquiring the queue lock.
    pub(super) fn is_closed(&self) -> bool {
        self.0.status.load(Ordering::Acquire) == CLOSED
    }
}

impl<T> Channel<T> {
    /// Uses the same queue critical sections in ordinary code and Loom models.
    fn lock(&self) -> MutexGuard<'_, VecDeque<T>> {
        #[cfg(all(test, loom))]
        {
            self.queue.lock().expect("mailbox model lock was poisoned")
        }
        #[cfg(not(all(test, loom)))]
        {
            self.queue.lock()
        }
    }

    /// Linearises closure with admission, then notifies both actor and producers.
    fn close(&self, on_closed: impl FnOnce()) -> bool {
        /// Wakes capacity waiters even if the actor's closure callback unwinds.
        struct NotifySenders<'a>(
            /// Present only when a sender could have suspended before closure.
            Option<&'a Event>,
        );

        impl Drop for NotifySenders<'_> {
            fn drop(&mut self) {
                if let Some(event) = self.0 {
                    event.notify(usize::MAX);
                }
            }
        }

        let was_closed = {
            let _queue = self.lock();
            self.status.swap(CLOSED, Ordering::Release) == CLOSED
        };
        if !was_closed {
            // Both notifications happen after unlocking. If the actor waker
            // panics, unwinding still releases blocked producers; if a producer
            // waker panics, the actor's closure wake is already published.
            // Pending senders published interest before their locked retry.
            // Later registrants must observe closure in that retry.
            let event = self
                .capacity_interest
                .load(Ordering::Acquire)
                .then_some(&self.send_ops);
            let _notify_senders = NotifySenders(event);
            on_closed();
        }
        !was_closed
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        self.close(|| {});
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        self.close();
    }
}

/// Checks that unsaturated round trips and closure need no notification allocation.
#[cfg(all(test, not(loom), feature = "allocation-measurement"))]
pub(crate) fn unsaturated_round_trips_do_not_allocate() {
    const NAME: &str = "store::mailbox::tests::unsaturated_round_trips_do_not_allocate";
    if crate::allocation_test::run_in_child(NAME) {
        return;
    }

    let (sender, receiver) = bounded(NonZeroUsize::new(1).unwrap());
    let profiler = dhat::Profiler::builder().testing().build();
    let before = dhat::HeapStats::get();
    for value in 0..16 {
        sender.try_send(value).unwrap();
        assert_eq!(receiver.try_recv(), Ok(value));
    }
    drop(sender);
    drop(receiver);
    let after = dhat::HeapStats::get();
    drop(profiler);

    assert_eq!(
        (
            after.total_blocks - before.total_blocks,
            after.total_bytes - before.total_bytes
        ),
        (0, 0),
        "an unsaturated mailbox must not allocate capacity-notification storage"
    );
}

#[cfg(test)]
ordinary_test_items! {
mod tests;
}
