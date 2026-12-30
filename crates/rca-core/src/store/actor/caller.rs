//! Lets a caller run one turn when the runtime has no earlier work.
//!
//! The slot protects ownership, not state. No callback, wake, or destructor
//! runs with the slot locked. The queue lock orders a successful claim with
//! admission. A command that arrives later waits for the borrower to return.

pub(in crate::store) mod reply;

use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use futures_util::future::{Either, select};
use parking_lot::Mutex;

use super::{ActiveTimerWake, Actor, COMMAND_BATCH_LIMIT, ControlWake, Drive};
use crate::effect::operation::OperationWork;
use crate::issue::IssueCloseGuard;
use crate::store::command::{ActionCommand, ActionInput, CommitSender, Provenance};
use crate::store::transaction::commit_direct;
use crate::store::{CloseState, Lifecycle, command::Command, mailbox::Retirement};
use crate::{ActionTask, Runtime, RuntimeFuture, Store, StoreStopped};

/// A Store that lets the caller process a short action or read.
///
/// Use [`crate::StoreBuilder::build_for_caller`] for a loop that alternates
/// short actions and reads. The runtime still owns installation, timers,
/// effects, and queued commands. An earlier command always runs first.
///
/// The caller can run the reducer, observation selectors, and other callbacks.
/// An [`Effect::future`](crate::Effect::future) task can process its own reply
/// if the actor is idle. Replies in named operations or sequence groups stay
/// queued. Do not rely on a synchronous response.
///
/// Use [`Self::handle`] for queued access to the same state. Selectors installed
/// through that handle can still run on a caller or effect task. If callbacks
/// need the actor task's local values, use [`crate::StoreBuilder::build`] instead.
pub struct CallerStore<S, A> {
    /// The ordinary handle retains ownership and provides queued access.
    store: Store<S, A>,
    /// The runtime and callers exchange the same actor through this slot.
    shared: Arc<Handoff<S, A>>,
}

/// These fields move together. The actor drops before the issue endpoint closes.
struct Owner<S, A> {
    /// A box keeps the actor at a stable address between turns.
    actor: Box<Actor<S, A>>,
    /// A host can disappear while the caller still owns the actor.
    _close: Arc<IssueCloseGuard>,
}

/// Only the actor owner can run a transaction.
enum Slot<S, A> {
    /// The runtime offers the next turn, subject to the cooperative budget.
    Idle(Owner<S, A>, usize),
    /// The runtime has the actor, or the Store stopped.
    Unavailable,
    /// A caller has the actor for one turn.
    Lent,
    /// The runtime needs a wake when a caller returns the actor.
    Waiting,
}

/// The actor and the runtime share a wake source with all command producers.
pub(crate) struct Handoff<S, A> {
    /// Serialises actor transfers without holding a lock across user code.
    slot: Mutex<Slot<S, A>>,
    /// Admission and control use this same event.
    control: Arc<ControlWake>,
    /// Orders runtime loss against a caller's commit.
    lifecycle: Arc<Lifecycle>,
    /// Recycles empty request storage across queued caller turns.
    cache: reply::Cache,
    /// Test gates intercept ordinary action commands on the runtime task.
    #[cfg(feature = "test-util")]
    gated: bool,
}

/// Closes the slot even if the runtime drops its future before the first poll.
struct Host<S, A> {
    /// Exchanges turns with active callers.
    shared: Arc<Handoff<S, A>>,
    /// Closes admission while another task has the actor.
    retirement: Retirement<Command<S, A>>,
    /// A caller can unwind while the host still owns an armed sleep.
    _close: Arc<IssueCloseGuard>,
}

impl<S, A> Drop for Host<S, A> {
    fn drop(&mut self) {
        let old = std::mem::replace(&mut *self.shared.slot.lock(), Slot::Unavailable);
        if matches!(old, Slot::Lent | Slot::Waiting) {
            // Match Actor::drop: during unwind, typed commands must publish
            // failure through their drop guards, not ordinary closure.
            if std::thread::panicking() {
                self.retirement.reject(
                    || {
                        self.shared.lifecycle.close(CloseState::Failed);
                    },
                    drop,
                );
            } else {
                self.retirement.reject(
                    || {
                        self.shared.lifecycle.close(CloseState::Abortive);
                    },
                    Command::close,
                );
            }
        }
    }
}

impl<S: Send + 'static, A: Send + 'static> Handoff<S, A> {
    /// Checks admission before the control epoch, like the untimed wait loop.
    fn idle(&self, owner: &Owner<S, A>) -> bool {
        owner.actor.receiver.is_idle() && self.control.epoch() == owner.actor.control_epoch
    }

    /// Reserves one turn, or asks the caller to use normal admission.
    fn claim(&self) -> Option<(Owner<S, A>, usize)> {
        let mut slot = self.slot.lock();
        // A clock is user code. Sample it outside both locks, then check the
        // current deadline and admission again before borrowing the actor.
        if let Slot::Idle(owner, turns) = &*slot
            && *turns < COMMAND_BATCH_LIMIT
            && !owner.actor.timers.is_empty()
        {
            let runtime = owner.actor.runtime.clone();
            drop(slot);
            let now = runtime.now();
            drop(runtime);
            slot = self.slot.lock();
            if let Slot::Idle(owner, _) = &*slot
                && owner.actor.timers.has_due(now)
            {
                return None;
            }
        }
        match std::mem::replace(&mut *slot, Slot::Lent) {
            Slot::Idle(owner, turns) if turns < COMMAND_BATCH_LIMIT && self.idle(&owner) => {
                Some((owner, turns + 1))
            }
            previous => {
                *slot = previous;
                None
            }
        }
    }

    /// Tries the final output of an unnamed runtime future. A missed loan
    /// returns the untouched action to ordinary mailbox admission.
    pub(in crate::store) fn try_reply(
        &self,
        provenance: Provenance,
        // Drop the reply before its last cancellation key on rejection or unwind.
        action: A,
    ) -> Option<(A, Provenance)> {
        if !provenance.is_live() {
            return None;
        }
        let Some(claim) = self.claim() else {
            return Some((action, provenance));
        };
        // Only unnamed futures enter here, so there is no operation lease
        // to retain. Commit rechecks task, scope and generation after the loan.
        let command = ActionCommand {
            input: ActionInput::Ready { action, provenance },
            reply: CommitSender::disconnected(),
            #[cfg(feature = "test-util")]
            assertion_reply: None,
            operation_work: OperationWork::default(),
        };
        self.commit(claim, command);
        None
    }

    /// Commits before launch and returns the actor even when the input is stale.
    fn commit(&self, claim: (Owner<S, A>, usize), command: ActionCommand<A>) -> Option<ActionTask> {
        let mut reply = None;
        self.run(claim, |actor| {
            let before = actor.timers.armed_generation();
            let parts = actor.transaction_parts();
            if self.lifecycle.is_closed() {
                return ((), false);
            }
            let turn = commit_direct(parts, command, &self.lifecycle, &mut reply);
            // A selector or a preceding spawn can dispose of the host after
            // commit. Drop any work we have not yet given to the runtime.
            for launch in turn.launches {
                if self.lifecycle.is_closed() {
                    break;
                }
                actor.runtime.spawn(launch);
            }
            ((), before != actor.timers.armed_generation())
        });
        reply
    }

    /// A turn reports whether the runtime needs to replace its sleep.
    /// Never returns an actor to service after an unwind.
    fn run<T>(
        &self,
        (mut owner, turns): (Owner<S, A>, usize),
        turn: impl FnOnce(&mut Actor<S, A>) -> (T, bool),
    ) -> T {
        let result = catch_unwind(AssertUnwindSafe(move || {
            let (value, changed) = turn(&mut owner.actor);
            (owner, value, changed)
        }));
        match result {
            Ok((owner, value, changed)) => {
                // The runtime replaces its sleep before lending another turn.
                let turns = if changed { COMMAND_BATCH_LIMIT } else { turns };
                self.offer(owner, turns, changed);
                value
            }
            Err(payload) => {
                *self.slot.lock() = Slot::Unavailable;
                // The callback panic is caught for teardown, so panicking()
                // is false here. Keep that failure if the host wake also fails.
                crate::store::command::notify_on_shutdown(true, || {
                    self.control.notify_admission();
                });
                std::panic::resume_unwind(payload)
            }
        }
    }

    /// If the runtime stopped during the turn, destroy the actor outside the lock.
    fn offer(&self, owner: Owner<S, A>, turns: usize, wake: bool) {
        let waiting = {
            let mut slot = self.slot.lock();
            if matches!(*slot, Slot::Unavailable) {
                return;
            }
            matches!(
                std::mem::replace(&mut *slot, Slot::Idle(owner, turns)),
                Slot::Waiting
            )
        };
        if wake || waiting {
            self.control.notify_admission();
        }
    }
}

impl<S: Send + 'static, A: Send + 'static> Host<S, A> {
    /// Registers before the slot check so an admission or a return cannot get lost.
    async fn take(
        &self,
        active: &mut Option<ActiveTimerWake<RuntimeFuture>>,
    ) -> Option<(Owner<S, A>, bool)> {
        use std::ops::ControlFlow::{Break, Continue};

        let armed = active.as_ref().map(ActiveTimerWake::key);
        let check = |expired: bool| {
            let mut slot = self.shared.slot.lock();
            match std::mem::replace(&mut *slot, Slot::Unavailable) {
                Slot::Unavailable => Break(None),
                Slot::Idle(owner, turns) => {
                    let same_sleep = owner.actor.timers.next_wake() == armed;
                    if expired || !same_sleep || !self.shared.idle(&owner) {
                        return Break(Some((owner, expired && same_sleep)));
                    }
                    *slot = Slot::Idle(owner, turns);
                    Continue(false)
                }
                Slot::Lent | Slot::Waiting => {
                    *slot = Slot::Waiting;
                    Continue(true)
                }
            }
        };
        let mut expired = false;
        loop {
            let listener = self.shared.control.host_wait();
            let borrowed = match check(expired) {
                Break(result) => return result,
                Continue(borrowed) => borrowed,
            };
            // Once a command or control wake wins, wait for the borrower.
            // Polling the timer again could let it overtake that wake.
            if let Some(wake) = active.as_mut()
                && !borrowed
            {
                futures_util::pin_mut!(listener);
                expired = matches!(select(listener, &mut wake.sleep).await, Either::Right(_));
            } else {
                listener.await;
            }

            // A wake normally makes the actor available. Only register a
            // second listener if we still have to wait, then check again.
            if let Break(result) = check(expired) {
                return result;
            }
        }
    }

    /// Handles the startup sequence once and retains all timer arbitration.
    async fn run(self, mut owner: Owner<S, A>) {
        let mut initial = true;
        let mut active = None;
        loop {
            let Drive::Idle(sleep) = owner.actor.drive::<true>(initial, active).await else {
                owner.actor.finish_normal();
                return;
            };
            initial = false;
            active = sleep;
            *self.shared.slot.lock() = Slot::Idle(owner, 0);
            let Some((next, expired)) = self.take(&mut active).await else {
                return;
            };
            owner = next;
            if expired {
                // Keep the completed sleep through delivery, just like the
                // ordinary runtime. The borrowed wait is already gone.
                let _wake = active.take();
                if !owner.actor.process_timer_batch().await {
                    owner.actor.finish_normal();
                    return;
                }
            }
        }
    }
}

impl<S: Send + 'static, A: Send + 'static> CallerStore<S, A> {
    /// Gives the runtime the first turn, including any structural installation.
    pub(in crate::store) fn start(
        runtime: &Runtime,
        mut actor: Actor<S, A>,
        store: Store<S, A>,
    ) -> Self {
        let shared = Arc::new(Handoff {
            slot: Mutex::new(Slot::Unavailable),
            control: Arc::clone(&actor.control),
            lifecycle: Arc::clone(&store.lifecycle),
            cache: reply::Cache::default(),
            #[cfg(feature = "test-util")]
            gated: actor.transaction_gate.is_some() || actor.assertion_gate.is_some(),
        });
        // A gate can suspend a transaction. All gated turns stay on the runtime.
        #[cfg(feature = "test-util")]
        if shared.gated {
            runtime.spawn(Box::pin(actor.run()));
            return Self { store, shared };
        }
        actor.caller = Some(Arc::downgrade(&shared));
        let close = Arc::new(IssueCloseGuard(actor.issues.clone()));
        let host = Host {
            shared: Arc::clone(&shared),
            retirement: actor.receiver.retirement(),
            _close: Arc::clone(&close),
        };
        let owner = Owner {
            _close: close,
            actor: Box::new(actor),
        };
        runtime.spawn(Box::pin(host.run(owner)));
        Self { store, shared }
    }

    /// Returns the ordinary handle for observation, child handles, and shutdown.
    #[must_use]
    pub fn handle(&self) -> &Store<S, A> {
        &self.store
    }

    /// Commits an action and returns the task that tracks its effects.
    ///
    /// The first poll tries to claim the idle actor. If the actor has other work
    /// or the caller must yield, the action joins the same queue as [`Store::send`].
    /// A direct turn commits first, then hands prepared work to the runtime
    /// before returning. Dropping a wait after admission does not undo the action.
    /// Use [`ActionTask::finish`] to wait for the work the action started.
    ///
    /// # Errors
    ///
    /// Returns [`StoreStopped`] if the Store stops before commit.
    ///
    /// # Panics
    ///
    /// A callback that panics during a caller turn stops the Store and unwinds
    /// on the calling task. Queued turns run on the runtime task.
    pub async fn send(&self, action: A) -> Result<ActionTask, StoreStopped> {
        let Some(claim) = self.shared.claim() else {
            #[cfg(feature = "test-util")]
            if self.shared.gated {
                return self.store.send(action).await;
            }
            return self.queue_action(action).await;
        };
        // Commit precedes launch. A failure in the runtime after acknowledgement
        // stops the Store but cannot turn a successful commit into a rejection.
        let command = ActionCommand::external(action, CommitSender::disconnected());
        self.shared
            .commit(claim, command)
            .ok_or_else(StoreStopped::new)
    }

    /// Reads the state after all earlier commands.
    ///
    /// # Errors
    ///
    /// Returns [`StoreStopped`] if the Store stops before the reply.
    ///
    /// # Panics
    ///
    /// If the query panics during a caller turn, the Store stops and the panic
    /// propagates on the calling task.
    pub async fn read<F, T>(&self, query: F) -> Result<T, StoreStopped>
    where
        F: FnOnce(&S) -> T + Send + 'static,
        T: Send + 'static,
    {
        let Some(claim) = self.shared.claim() else {
            if reply::fits::<S, A, F, T>() {
                return self.queue_read(query).await;
            }
            return self.store.read(query).await;
        };
        self.shared.run(claim, |actor| {
            let value = query(actor.state.as_ref().expect("live actor has state"));
            let result = self
                .store
                .lifecycle
                .claim_commit()
                .then_some(value)
                .ok_or_else(StoreStopped::new);
            // A read only borrows the state. It cannot reschedule the actor's timers.
            (result, false)
        })
    }
}

impl<S, A> fmt::Debug for CallerStore<S, A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallerStore")
            .field("store", &self.store)
            .finish_non_exhaustive()
    }
}
