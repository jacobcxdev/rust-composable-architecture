//! Reuses empty reply storage when a caller gives the runtime its next turn.
//!
//! A command and its waiter own one allocation together. Only the waiter can
//! return it to the cache, after taking the result and regaining sole ownership.
//! Abandoning a wait never withdraws a command from the mailbox.

use super::{ActionTask, Arc, CallerStore, Command, Mutex, StoreStopped};
use crate::store::read::ReadCommand;
use std::any::Any;
use std::task::{Poll, Waker};

/// One idle slot for actions and one for the last small query type.
#[derive(Default)]
pub(super) struct Cache {
    /// Does not retain an action or an acknowledged task.
    action: Mutex<Option<Slot<ActionTask>>>,
    /// Stores an empty typed command, not a closure or its result.
    read: Mutex<Option<Packet>>,
}

/// The sender and the single waiter exchange ownership under one short lock.
type Slot<T> = Arc<Mutex<Reply<T>>>;

/// A reply has exactly one terminal transition: delivery or sender loss.
struct Reply<T> {
    /// An absent result is pending. A failed result means the owner stopped.
    result: Option<Result<T, ()>>,
    /// Taken before waking, or removed if the waiter is abandoned.
    waiter: Option<Waker>,
}

/// Closes an unanswered request even if actor execution unwinds.
pub(crate) struct Sender<T>(
    /// Disarmed before the waiter can run.
    Option<Slot<T>>,
);

/// An uninterested caller must not keep its executor task alive.
struct Receiver<T>(
    /// Taken on success when no other reference remains.
    Option<Slot<T>>,
);

/// Reuses only a previously drained channel; simultaneous calls get independent slots.
fn channel<T>(idle: Option<Slot<T>>) -> (Sender<T>, Receiver<T>) {
    let slot = idle.unwrap_or_else(|| {
        Arc::new(Mutex::new(Reply {
            result: None,
            waiter: None,
        }))
    });
    (Sender(Some(Arc::clone(&slot))), Receiver(Some(slot)))
}

impl<T> Sender<T> {
    /// Disarms the drop guard before calling a potentially panicking waker.
    pub(in crate::store) fn send(&mut self, value: T) {
        self.finish(Ok(value));
    }

    /// Publishes before releasing the sender. No wake or destructor runs under the lock.
    fn finish(&mut self, result: Result<T, ()>) {
        let Some(slot) = self.0.take() else { return };
        let wake = {
            let mut reply = slot.lock();
            reply.result = Some(result);
            reply.waiter.take()
        };
        drop(slot);
        if let Some(waker) = wake {
            waker.wake();
        }
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        if self.0.is_some() {
            crate::store::command::notify_on_shutdown(std::thread::panicking(), || {
                self.finish(Err(()));
            });
        }
    }
}

impl<T> Receiver<T> {
    /// Rechecks publication after cloning the waker outside the lock.
    async fn receive(mut self) -> Result<(T, Option<Slot<T>>), StoreStopped> {
        let slot = self.0.as_ref().expect("active waiter owns its reply");
        let value = std::future::poll_fn(|cx| {
            {
                let mut reply = slot.lock();
                if let Some(result) = reply.result.take() {
                    return Poll::Ready(result);
                }
                if reply
                    .waiter
                    .as_ref()
                    .is_some_and(|old| old.will_wake(cx.waker()))
                {
                    return Poll::Pending;
                }
            }
            let next = cx.waker().clone();
            let mut reply = slot.lock();
            if let Some(result) = reply.result.take() {
                return Poll::Ready(result);
            }
            let previous = reply.waiter.replace(next);
            drop(reply);
            drop(previous);
            Poll::Pending
        })
        .await
        .map_err(|()| StoreStopped::new())?;
        let reusable = self.0.take_if(|slot| Arc::get_mut(slot).is_some());
        Ok((value, reusable))
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        if let Some(slot) = self.0.take() {
            let waiter = slot.lock().waiter.take();
            drop(waiter);
        }
    }
}

/// All queued reads return the same envelope, without boxing the result again.
type Packet = Box<dyn Any + Send>;

/// The input drops before its reply closes if admission fails or the actor stops.
struct Query<F, T> {
    /// Populated only until execution starts.
    select: Option<F>,
    /// Removed before returning this box to avoid a reference cycle.
    reply: Option<Sender<Packet>>,
    /// Written on the actor and emptied before the packet can be reused.
    output: Option<T>,
    /// Present only in the idle cache.
    idle: Option<Slot<Packet>>,
}

/// Bound the entire cached packet, including padding for highly aligned types.
pub(super) const fn fits<S, A, F, T>() -> bool {
    size_of::<Query<F, T>>() <= size_of::<Command<S, A>>()
}

impl<S, F: FnOnce(&S) -> T + Send + 'static, T: Send + 'static> ReadCommand<S> for Query<F, T> {
    fn execute(mut self: Box<Self>, state: &S) {
        self.output = Some(self.select.take().expect("admitted query")(state));
        self.reply
            .take()
            .expect("admitted query has a sender")
            .send(self);
    }
}

impl<S: Send + 'static, A: Send + 'static> CallerStore<S, A> {
    /// Keeps the normal admission point and the actor's commit-before-launch reply.
    #[inline(never)]
    pub(super) async fn queue_action(&self, action: A) -> Result<ActionTask, StoreStopped> {
        let cache = &self.shared.cache.action;
        let previous = cache.lock().take();
        let (reply, waiter) = channel(previous);
        self.store
            .ingress
            .send_map((action, reply), |(action, reply)| {
                Command::CallerAction(action, reply)
            })
            .await
            .map_err(|_closed| StoreStopped::new())?;
        let (task, idle) = waiter.receive().await?;
        if let Some(slot) = idle {
            let previous = cache.lock().replace(slot);
            drop(previous);
        }
        Ok(task)
    }

    /// Reuses only the exact same query and output types, never a previous value.
    #[inline(never)]
    pub(super) async fn queue_read<F, T>(&self, query: F) -> Result<T, StoreStopped>
    where
        F: FnOnce(&S) -> T + Send + 'static,
        T: Send + 'static,
    {
        let cache = &self.shared.cache.read;
        let previous = cache.lock().take();
        let mut command = previous
            .and_then(|old| old.downcast::<Query<F, T>>().ok())
            .unwrap_or_else(|| {
                Box::new(Query {
                    select: None,
                    output: None,
                    reply: None,
                    idle: None,
                })
            });
        let (reply, waiter) = channel(command.idle.take());
        command.select = Some(query);
        command.reply = Some(reply);
        let command: Box<dyn ReadCommand<S> + Send> = command;
        self.store
            .ingress
            .send_map(command, Command::Read)
            .await
            .map_err(|_closed| StoreStopped::new())?;
        let (packet, idle) = waiter.receive().await?;
        let mut command = packet
            .downcast::<Query<F, T>>()
            .expect("the actor returned the submitted query");
        let output = command
            .output
            .take()
            .expect("the actor evaluated the query");
        if idle.is_some() {
            command.idle = idle;
            let previous = cache.lock().replace(command);
            drop(previous);
        }
        Ok(output)
    }
}
