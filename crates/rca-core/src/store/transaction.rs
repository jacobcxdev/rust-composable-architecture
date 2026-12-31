//! Commits serial mutations and returns registered, unpolled launches.
//!
//! A commit validates entry, runs the mutation, reconciles child lifetimes,
//! prepares reactions, stamps the revision, registers work, publishes observations
//! and then acknowledges the caller. The actor starts returned work afterwards.
//! This ordering is not rollback: callbacks and destructors can panic or close the
//! Store, and reply guards retain the last phase actually reached.
//!
//! Shared and Local execution use the same borrowed state machine. Carrier-specific
//! callbacks and futures retain their original ownership and thread bounds.

use super::actor::{
    Launches, Sequence, SequenceId, TimerContext, TimerKind, TimerPayload, WorkGroup,
};
use super::carriers::{Carriers, EffectLeaf, EffectOf, Execution, Shared};
use super::command::{ActionCommand, Command, CommitError, CommitSender, Provenance};
use super::ingress::CommandIngress;
use super::mount::MountDeclaration;
use super::mounted::{
    DeferredEffect, DeferredProgram, DeferredQueue, DeferredTimer, Delivery, InstalledNode,
    MountedApply, MountedCall, MountedWork, RootDelivery, SequenceStart, WorkOrigin,
};
use super::observation::ObservationRegistryCore;
use super::output::OutputCall;
use super::scope::{HandleRegistryCore, ScopeRegistry, ScopeToken, ScopeTransitionBatch};
use super::task_context::{
    CommitReply, EnteredSend, ReadCall, TaskAccessError, TaskAccessReason, TaskDeclarations,
    TaskProgress, TaskRequest, TypedSend, UpdateCall,
};
use super::{ActionTask, Ingress};
use crate::effect::leaves::{EffectLeaves, EffectValue};
use crate::effect::lineage::{ControlWake, LineageState, LineageWork};
use crate::effect::operation::{
    OperationAncestry, OperationDeclaration, OperationRegistration, OperationStart,
    StartedOperation,
};
use crate::effect::registry::{
    CancelledTimers, GenerationToken, PreparedTask, TaskGenerations, TaskId, TaskRegistry,
    TaskStatus,
};
use crate::effect::timer::TimerQueue;
use crate::effect::{EffectSendFuture, OneShotDeadline, Program, RuntimeLeaf};
use crate::feature::{ReduceDriver, RootWork, WorkItem};
use crate::id_map::IdMap;
use crate::store::mailbox;
use crate::{DependencyValues, EffectSendError, MonotonicInstant, ReduceContext};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

/// A sequence can take over a new cancellation key or borrow an outer set.
#[derive(Clone, Copy)]
enum SequenceKeys<'a> {
    /// The enclosing program still needs its own holds.
    Borrowed(&'a [GenerationToken]),
    /// This sequence is the entire body of the new cancellation bracket.
    Fresh(&'a GenerationToken),
}

/// What to resume once the actor harvests a terminal task.
pub(super) enum Continuation<A, E: EffectLeaves<A>> {
    /// This segment can have several members or a parent that needs its result.
    Group(Arc<WorkGroup>),
    /// A single runtime leaf cannot start until the wait's entire batch ends.
    Delay(Delay<A, E>),
}

/// Keeps the wait's immutable generation capture and causal work across harvest.
pub(super) struct Delay<A, E: EffectLeaves<A>> {
    /// Present until transfer. Keep the keys and work until the leaf is harvested.
    leaf: Option<RuntimeLeaf<A, E>>,
    /// The wait and its unscoped successor share this lifetime.
    scope: ScopeToken,
    /// The registry retains each generation between the two task memberships.
    generations: TaskGenerations,
    /// Prevents completion between the wait and the successor.
    work: LineageWork,
}

/// Transfers registered work and continuation state back to the actor.
pub(super) struct Turn<F = crate::RuntimeFuture> {
    /// Whether the actor should continue after this result is handled.
    pub(super) flow: bool,
    /// Whether the actor must mark installation ready before handing launches to the runtime.
    pub(super) installation: bool,
    /// Registered futures that have not yet been polled or transferred to a runtime.
    pub(super) launches: Launches<F>,
    /// Actual mutation outcome retained for assertion-frontier inspection.
    #[cfg(feature = "test-util")]
    pub(super) receipt: Option<Result<ActionTask, TaskAccessError>>,
}

impl<F> Turn<F> {
    /// Records rejection without launches; dispatch decides whether to continue.
    pub(super) fn rejected(error: TaskAccessError) -> Self {
        #[cfg(not(feature = "test-util"))]
        let _ = error;
        Self {
            flow: false,
            installation: false,
            launches: Launches::default(),
            #[cfg(feature = "test-util")]
            receipt: Some(Err(error)),
        }
    }

    /// Returns a non-mutating actor decision without an assertion receipt.
    pub(super) fn empty(flow: bool) -> Self {
        Self {
            flow,
            installation: false,
            launches: Launches::default(),
            #[cfg(feature = "test-util")]
            receipt: None,
        }
    }
}

/// Borrows the actor resources needed for one synchronous transaction phase.
///
/// No part owns the actor or executor. Callbacks may enqueue later commands or
/// close admission, but cannot re-enter these exclusive state/map borrows.
/// Timed phases receive a clock sample. Metadata-only requests use `()`.
pub(crate) struct TransactionParts<
    'a,
    State,
    Action,
    C: Carriers<State, Action> = Shared,
    Stamp = MonotonicInstant,
> {
    /// Root value accessed only within the current serial phase.
    pub(super) state: &'a mut State,
    /// Feature driver that owns reducer and hook state.
    pub(super) reducer: &'a mut C::Driver,
    /// Dependency environment used by mutation and hook contexts.
    pub(super) dependencies: &'a mut DependencyValues,
    /// Issue endpoint captured into contexts without changing its lifetime policy.
    pub(super) issues: &'a crate::IssueReporter,
    /// Optional synchronous diagnostics callback, which may panic or close the Store.
    #[cfg(feature = "diagnostics")]
    pub(super) lifecycle_sink: Option<&'a mut C::LifecycleSink>,
    /// Weak command endpoint captured by effect senders and typed task contexts.
    pub(super) ingress: &'a Weak<CommandIngress<Command<State, Action, C>>>,
    /// Optional route for the private final reply of a caller Store's future.
    pub(super) caller: Option<&'a Weak<super::actor::caller::Handoff<State, Action>>>,
    /// Owns task identities, cancellation membership and causal completion leases.
    pub(super) registry: &'a mut TaskRegistry,
    /// Current incarnation authority and the child-lifetime reconciliation state.
    pub(super) scopes: &'a mut ScopeRegistry,
    /// Installed child reducers retained until their scopes retire.
    pub(super) mounted: &'a mut Vec<Box<C::Node>>,
    /// Ordered declarations used to reconcile children and freeze reaction rosters.
    pub(super) mounts: &'a mut Vec<Box<C::Mount>>,
    /// Whether roster traversal needs nested recipe depth ordering.
    pub(super) has_mount_recipes: bool,
    /// State selectors whose handles must refresh after each mutation.
    pub(super) handles: &'a mut HandleRegistryCore<C::HandleSelector>,
    /// Actor wake signal captured weakly by newly created causal lineages.
    pub(super) control: &'a Arc<ControlWake>,
    /// Monotone revision stamped before work registration and observation publication.
    pub(super) commit_version: &'a mut u64,
    /// Reverse task-to-group index consumed when terminal work is harvested.
    pub(super) task_groups: &'a mut IdMap<Continuation<Action, C::Effects>>,
    /// Deferred suffixes and their retained authority/work leases.
    pub(super) sequences: &'a mut IdMap<Sequence<DeferredQueue<State, Action, C>>>,
    /// Never-reused identity source for deferred sequences.
    pub(super) next_sequence_id: &'a mut SequenceId,
    /// Actor-owned delayed payloads, ordered by deadline and insertion.
    pub(super) timers: &'a mut TimerQueue<TimerPayload<State, Action, C>, TimerContext>,
    /// Live observers closed on retirement and published after registration.
    pub(super) observations: &'a mut ObservationRegistryCore<State, C::ObservationEntry>,
    /// Clock sample for timed work, or unit for metadata-only requests.
    pub(super) now: Stamp,
    /// Optional assertion boundary that receives the committed resource snapshot.
    #[cfg(feature = "test-util")]
    pub(super) assertion_gate: &'a Option<crate::testing::AssertionGateBinding<Action>>,
    /// Installation failure guard consumed by structural commit, when present.
    #[cfg(feature = "test-util")]
    pub(super) structural_terminal: Option<super::task_context::TerminalGuard>,
}

/// Owns one mutation request until validation rejects it or user code enters it.
pub(super) enum Mutation<'a, S, A, C: Carriers<S, A> = Shared> {
    /// Reconciles installation and initial hooks without an action payload.
    Structural,
    /// Root action with optional cancellation of its eventual receipt wait.
    Action(
        ActionCommand<A>,
        Option<&'a crate::observation::wait::WaitCancellation>,
    ),
    /// Typed action whose rejection can recover the original unentered input.
    Send(TypedSend<A>, Provenance, super::scope::ScopeAuthority),
    /// Owned state callback with causal provenance and frozen authority.
    Update(Box<C::Update>, Provenance, super::scope::ScopeAuthority),
    /// Child action whose route and child input remain owned until entry.
    Mounted(Box<C::Mounted>, Provenance, super::scope::ScopeAuthority),
    /// Child output whose handler chain must freeze before user callbacks run.
    Output(Box<C::Output>, Provenance, super::scope::ScopeAuthority),
}

/// Borrows independent transaction resources for one owned root task.
type RootRegistration<S, A, C> = fn(
    <C as Carriers<S, A>>::Task,
    &mut TransactionParts<'_, S, A, C>,
    &mut WorkOrigin<'_>,
    &mut Launches<<C as Carriers<S, A>>::Future>,
);

/// Selects typed root registration without linking it into effect-only drivers.
///
/// The nominal wrapper keeps the recursive driver relationship behind one pointer.
/// Its input borrows are independent of the transaction's inner state lifetime.
pub(crate) struct RootRegistrar<S, A, C: Carriers<S, A>> {
    /// Registers one owned typed task at the caller's current commit boundary.
    pub(super) invoke: RootRegistration<S, A, C>,
}

impl<S, A, C: Carriers<S, A>> Copy for RootRegistrar<S, A, C> {}

impl<S, A, C: Carriers<S, A>> Clone for RootRegistrar<S, A, C> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S, A, C: Carriers<S, A>> RootRegistrar<S, A, C> {
    /// Transfers one task to its selected interpreter without polling user code.
    fn register(
        self,
        task: C::Task,
        parts: &mut TransactionParts<'_, S, A, C>,
        origin: &mut WorkOrigin<'_>,
        launches: &mut Launches<C::Future>,
    ) {
        (self.invoke)(task, parts, origin, launches);
    }
}

/// Carries root declarations and their selected typed-task interpreter together.
pub(crate) type RootBatch<S, A, C> =
    RootWork<EffectOf<S, A, C>, <C as Carriers<S, A>>::Task, RootRegistrar<S, A, C>>;

/// Retains returned work before reconciliation permits registration.
pub(crate) enum Batch<S, A, C: Carriers<S, A>> {
    /// Root effects and typed tasks in their declared order.
    Root(RootBatch<S, A, C>),
    /// Child-typed work with the scope needed to register its routed leaves.
    Mounted {
        /// Optional erased child work; an empty return needs no allocation.
        work: Option<Box<C::MountedWork>>,
        /// Incarnation that owns the returned child work.
        scope: ScopeToken,
    },
}

impl<S, A, C: Carriers<S, A>> Batch<S, A, C> {
    /// Checks whether this batch can add any work to the causal lineage.
    pub(super) fn is_empty(&self) -> bool {
        match self {
            Self::Root(work) => work.is_empty(),
            Self::Mounted { work, .. } => work.as_ref().is_none_or(|work| work.is_empty()),
        }
    }

    /// Drops effects whose tagged scope retired before this batch was registered.
    fn prune_scopes(&mut self, current: &dyn Fn(ScopeToken) -> bool) {
        match self {
            Self::Root(work) => work.for_each_effect(|effect| {
                effect.prune_scopes(&|scope| current(scope));
            }),
            Self::Mounted { work, .. } => {
                if let Some(work) = work {
                    work.prune_scopes(current);
                }
            }
        }
    }
}

/// Caller stores can acknowledge through a borrowed or a queued slot.
enum CallerReply<'a> {
    /// A borrowed actor must check for host loss before stamping the revision.
    Direct(&'a super::Lifecycle, &'a mut Option<ActionTask>),
    /// The runtime owns this turn, so it follows ordinary mailbox commit rules.
    Queued(&'a mut super::actor::caller::reply::Sender<ActionTask>),
}

/// Keeps the entered request's terminal owner through stamping and publication.
enum Reply<A, R> {
    /// Structural installation has no action reply channel.
    Structural,
    /// Action acknowledgement with a separate optional assertion result.
    Action {
        /// Commit outcome sent only after registered work and publication finish.
        reply: CommitSender,
        /// Assertion result that shares the committed causal task when enabled.
        #[cfg(feature = "test-util")]
        assertion_reply: Option<async_channel::Sender<Result<ActionTask, crate::StoreStopped>>>,
    },
    /// Entered action guard; the original input is no longer recoverable.
    Send(EnteredSend<A>),
    /// Entered callback guard that owns its eventual result.
    Update(R),
}

impl<A, R: CommitReply> Reply<A, R> {
    /// Records committed progress before later registration/publication may panic.
    fn stamp(&mut self, revision: u64) {
        match self {
            Self::Structural => {}
            Self::Action { reply, .. } => {
                #[cfg(feature = "test-util")]
                reply.mark_committed(revision);
                #[cfg(not(feature = "test-util"))]
                let _ = reply;
            }
            Self::Send(reply) => reply.mark_committed(revision),
            Self::Update(reply) => reply.mark_committed(revision),
        }
    }

    /// Transfers the final receipt once, after the commit's owned work is registered.
    fn complete(self, task: ActionTask, caller: Option<CallerReply<'_>>) {
        match self {
            Self::Structural => {}
            Self::Action {
                reply,
                #[cfg(feature = "test-util")]
                assertion_reply,
            } => {
                #[cfg(feature = "test-util")]
                if let Some(assertion_reply) = assertion_reply {
                    let _ = assertion_reply.try_send(Ok(task.clone()));
                }
                match caller {
                    Some(CallerReply::Direct(_, slot)) => *slot = Some(task),
                    Some(CallerReply::Queued(sender)) => sender.send(task),
                    None => {
                        let _ = reply.send(Ok(task));
                    }
                }
            }
            Self::Send(reply) => reply.complete(task),
            Self::Update(reply) => reply.complete(task),
        }
    }
}

/// Runs one mutation through reconciliation, registration, publication and reply.
///
/// Returned futures remain unpolled. Callback panic unwinds the actor, with reply
/// guards retaining entry or stamped-commit progress; state is not rolled back.
pub(super) fn commit<S: 'static, A: 'static, C: Execution<S, A>>(
    parts: TransactionParts<'_, S, A, C>,
    mutation: Mutation<'_, S, A, C>,
) -> Turn<C::Future> {
    commit_inner(parts, mutation, None)
}

/// Uses the caller's stack instead of a channel for an immediate root reply.
pub(super) fn commit_direct<S: Send + 'static, A: Send + 'static>(
    parts: TransactionParts<'_, S, A, Shared>,
    command: ActionCommand<A>,
    lifecycle: &super::Lifecycle,
    reply: &mut Option<ActionTask>,
) -> Turn {
    commit_inner(
        parts,
        Mutation::Action(command, None),
        Some(CallerReply::Direct(lifecycle, reply)),
    )
}

/// Uses a reusable reply for an ordinary, mailbox-ordered external action.
pub(super) fn commit_queued<S: 'static, A: 'static, C: Execution<S, A>>(
    parts: TransactionParts<'_, S, A, C>,
    action: A,
    mut reply: super::actor::caller::reply::Sender<ActionTask>,
) -> Turn<C::Future> {
    let command = ActionCommand::external(action, CommitSender::disconnected());
    commit_inner(
        parts,
        Mutation::Action(command, None),
        Some(CallerReply::Queued(&mut reply)),
    )
}

/// Runs the post-reconciliation roster only when this Store has mounts.
fn run_reactions<S: 'static, A: 'static, C: Execution<S, A>>(
    parts: &mut TransactionParts<'_, S, A, C>,
    transitions: &mut ScopeTransitionBatch,
    captures: &mut super::reaction::Frame<S, Batch<S, A, C>>,
    initial_work: &mut Vec<Batch<S, A, C>>,
) {
    let initial_roster = super::reaction::freeze::<S, A, C>(
        parts.mounts,
        parts.scopes.root(),
        parts.has_mount_recipes,
    );
    for (scope, runner) in initial_roster {
        // The frozen roster cannot change through dependency-only factories
        // while this turn owns State/scopes. Root closure can still happen in a
        // callback (or on another thread), and must prevent the next entry.
        if !parts.scopes.installation_is_live() {
            break;
        }
        let context = ReduceContext::new(parts.dependencies, parts.now, parts.scopes, transitions)
            .with_issue_reporter(parts.issues)
            .in_scope(scope);
        #[cfg(feature = "diagnostics")]
        let context =
            context.with_lifecycle_diagnostics(parts.lifecycle_sink.as_deref_mut().map(|sink| {
                crate::diagnostics::LifecycleCall::new(
                    C::lifecycle_sink(sink),
                    *parts.commit_version,
                )
            }));
        runner.run(parts.state, scope, context, captures, initial_work);
    }
}

/// Both reply paths share every check and publish at the same commit boundary.
#[expect(
    clippy::too_many_lines,
    reason = "one commit sequence keeps reduction, invalidation, publication and acknowledgement ordering visible"
)]
fn commit_inner<S: 'static, A: 'static, C: Execution<S, A>>(
    mut parts: TransactionParts<'_, S, A, C>,
    mutation: Mutation<'_, S, A, C>,
    caller: Option<CallerReply<'_>>,
) -> Turn<C::Future> {
    let installation = matches!(mutation, Mutation::Structural);
    #[cfg(feature = "test-util")]
    let mut structural_terminal = parts
        .structural_terminal
        .take()
        .unwrap_or_else(|| super::task_context::TerminalGuard::new(None));
    #[cfg(feature = "diagnostics")]
    if installation
        && parts.scopes.installation_is_live()
        && let Some(sink) = parts.lifecycle_sink.as_deref_mut()
    {
        #[cfg(feature = "test-util")]
        structural_terminal.mark_entered();
        crate::diagnostics::LifecycleCall::new(C::lifecycle_sink(sink), *parts.commit_version)
            .emit(crate::diagnostics::LifecycleKind::Installed {
                lifetime: parts.scopes.root().diagnostic_id(),
                parent: None,
                configuration: Some(parts.scopes.configuration(parts.scopes.root())),
            });
    }
    // Retain causal command ownership until all successor work is registered.
    let mut operation_work = crate::effect::operation::OperationWork::default();
    let mut transitions = ScopeTransitionBatch::default();
    let mut output_work = Vec::new();
    let has_reactions = !parts.mounts.is_empty()
        && super::reaction::roster::<S, A, C>(parts.mounts).any(|(_, mount)| mount.has_reactions());
    let mut captures = None;
    let (mut work, provenance, mut reply, cancellation): (Batch<S, A, C>, _, _, _) = match mutation
    {
        Mutation::Structural => (
            Batch::Root(RootWork::Empty),
            Provenance::External { handle: None },
            Reply::Structural,
            None,
        ),
        Mutation::Action(command, cancellation) => {
            let ActionCommand {
                input,
                reply,
                #[cfg(feature = "test-util")]
                assertion_reply,
                operation_work: command_work,
            } = command;
            #[cfg(feature = "test-util")]
            let mut reply = reply;
            operation_work = command_work;
            let (action, provenance) = input.into_parts();
            let mut progress = TaskProgress::NotStarted;
            let rejection = if !provenance.is_live()
                || provenance
                    .scope()
                    .is_some_and(|scope| !parts.scopes.is_current(scope))
            {
                Some((CommitError::Cancelled, TaskAccessReason::Cancelled))
            } else if provenance.handle().is_some_and(|handle| {
                !parts.handles.is_current(parts.state, handle, || {
                    progress = TaskProgress::MayHaveRun;
                    #[cfg(feature = "test-util")]
                    reply.mark_entered();
                })
            }) {
                Some((CommitError::ScopeEnded, TaskAccessReason::ScopeEnded))
            } else {
                None
            };
            if let Some((error, reason)) = rejection {
                let access_error = TaskAccessError::new(reason, progress);
                #[cfg(feature = "test-util")]
                reply.record_terminal(Err(access_error));
                #[cfg(feature = "test-util")]
                if let Some(assertion_reply) = assertion_reply {
                    let _ = assertion_reply.try_send(Err(crate::StoreStopped::new()));
                }
                let _ = reply.send(Err(error));
                drop(action);
                return Turn::rejected(access_error);
            }
            #[cfg(feature = "test-util")]
            reply.mark_entered();
            let action = action.into_action();
            if has_reactions
                && !super::reaction::capture::<S, A, C>(
                    parts.mounts,
                    parts.state,
                    parts.scopes,
                    captures.get_or_insert_default(),
                )
            {
                let error =
                    TaskAccessError::new(TaskAccessReason::StoreClosed, TaskProgress::MayHaveRun);
                #[cfg(feature = "test-util")]
                reply.record_terminal(Err(error));
                #[cfg(feature = "test-util")]
                if let Some(assertion_reply) = assertion_reply {
                    let _ = assertion_reply.try_send(Err(crate::StoreStopped::new()));
                }
                drop(reply);
                return Turn::rejected(error);
            }
            let context = ReduceContext::new(
                parts.dependencies,
                parts.now,
                parts.scopes,
                &mut transitions,
            )
            .with_issue_reporter(parts.issues);
            #[cfg(feature = "diagnostics")]
            let context = context.with_lifecycle_diagnostics(
                parts.lifecycle_sink.as_deref_mut().map(|sink| {
                    crate::diagnostics::LifecycleCall::new(
                        C::lifecycle_sink(sink),
                        *parts.commit_version,
                    )
                }),
            );
            let work = parts.reducer.reduce(parts.state, &action, context);
            (
                Batch::Root(work),
                provenance,
                Reply::Action {
                    reply,
                    #[cfg(feature = "test-util")]
                    assertion_reply,
                },
                cancellation,
            )
        }
        Mutation::Send(request, provenance, authority) => {
            if let Some(error) = parts.rejection(&provenance, &authority) {
                request.reject(error);
                return Turn::rejected(error);
            }
            let (action, reply) = request.enter();
            if has_reactions
                && !super::reaction::capture::<S, A, C>(
                    parts.mounts,
                    parts.state,
                    parts.scopes,
                    captures.get_or_insert_default(),
                )
            {
                let error =
                    TaskAccessError::new(TaskAccessReason::StoreClosed, TaskProgress::MayHaveRun);
                reply.fail(error);
                return Turn::rejected(error);
            }
            let context = ReduceContext::new(
                parts.dependencies,
                parts.now,
                parts.scopes,
                &mut transitions,
            )
            .with_issue_reporter(parts.issues);
            #[cfg(feature = "diagnostics")]
            let context = context.with_lifecycle_diagnostics(
                parts.lifecycle_sink.as_deref_mut().map(|sink| {
                    crate::diagnostics::LifecycleCall::new(
                        C::lifecycle_sink(sink),
                        *parts.commit_version,
                    )
                }),
            );
            let work = parts.reducer.reduce(parts.state, &action, context);
            (Batch::Root(work), provenance, Reply::Send(reply), None)
        }
        Mutation::Output(mut call, provenance, authority) => {
            if let Some(error) = parts.rejection(&provenance, &authority) {
                call.reject(error);
                return Turn::rejected(error);
            }
            if let Err(error) = call.freeze(parts.scopes) {
                call.reject(error);
                return Turn::rejected(error);
            }
            let context = ReduceContext::new(
                parts.dependencies,
                parts.now,
                parts.scopes,
                &mut transitions,
            )
            .with_issue_reporter(parts.issues);
            #[cfg(feature = "diagnostics")]
            let context = context.with_lifecycle_diagnostics(
                parts.lifecycle_sink.as_deref_mut().map(|sink| {
                    crate::diagnostics::LifecycleCall::new(
                        C::lifecycle_sink(sink),
                        *parts.commit_version,
                    )
                }),
            );
            let mut capture = |state: &S, scopes: &ScopeRegistry| {
                super::reaction::capture::<S, A, C>(
                    parts.mounts,
                    state,
                    scopes,
                    captures.get_or_insert_default(),
                )
            };
            let before = has_reactions
                .then_some(&mut capture as &mut super::reaction::BeforeMutation<'_, S>);
            let (reply, work) = match call.apply(parts.state, context, before) {
                Ok(applied) => applied,
                Err(error) => return Turn::rejected(error),
            };
            output_work = work;
            (
                Batch::Root(RootWork::Empty),
                provenance,
                Reply::Update(reply),
                None,
            )
        }
        Mutation::Mounted(call, provenance, authority) => {
            if let Some(error) = parts
                .rejection(&provenance, &authority)
                .or_else(|| call.input_rejection(parts.scopes))
            {
                call.reject(error);
                return Turn::rejected(error);
            }
            let context = ReduceContext::new(
                parts.dependencies,
                parts.now,
                parts.scopes,
                &mut transitions,
            )
            .with_issue_reporter(parts.issues);
            #[cfg(feature = "diagnostics")]
            let context = context.with_lifecycle_diagnostics(
                parts.lifecycle_sink.as_deref_mut().map(|sink| {
                    crate::diagnostics::LifecycleCall::new(
                        C::lifecycle_sink(sink),
                        *parts.commit_version,
                    )
                }),
            );
            let mut capture = |state: &S, scopes: &ScopeRegistry| {
                super::reaction::capture::<S, A, C>(
                    parts.mounts,
                    state,
                    scopes,
                    captures.get_or_insert_default(),
                )
            };
            let before = has_reactions
                .then_some(&mut capture as &mut super::reaction::BeforeMutation<'_, S>);
            let (reply, work, scope) = match call.apply(parts.state, context, before) {
                MountedApply::Applied { reply, work, scope } => (reply, work, scope),
                MountedApply::Rejected(error) => return Turn::rejected(error),
            };
            (
                Batch::Mounted { work, scope },
                provenance,
                Reply::Update(reply),
                None,
            )
        }
        Mutation::Update(mut request, provenance, authority) => {
            if let Some(error) = parts.rejection(&provenance, &authority) {
                request.reject(error);
                return Turn::rejected(error);
            }
            if has_reactions {
                request.mark_entered();
                if !super::reaction::capture::<S, A, C>(
                    parts.mounts,
                    parts.state,
                    parts.scopes,
                    captures.get_or_insert_default(),
                ) {
                    let error = TaskAccessError::new(
                        TaskAccessReason::StoreClosed,
                        TaskProgress::MayHaveRun,
                    );
                    request.reject(error);
                    return Turn::rejected(error);
                }
            }
            let reply = match request.apply(parts.state) {
                super::task_context::Apply::Applied(reply) => reply,
                super::task_context::Apply::Rejected(error) => return Turn::rejected(error),
            };
            (
                Batch::Root(RootWork::Empty),
                provenance,
                Reply::Update(reply),
                None,
            )
        }
    };

    #[cfg(feature = "test-util")]
    structural_terminal.mark_entered();
    // Construction-time owners survive reconciliation even when they select no child.
    // An empty actor roster therefore has no declarations that could discover work.
    if let Some(reconcile) = parts.mounts.first().map(|mount| mount.roster_reconciler()) {
        reconcile(
            parts.mounts,
            parts.has_mount_recipes,
            parts.state,
            parts.scopes,
            &mut transitions,
            parts.mounted,
            #[cfg(feature = "diagnostics")]
            parts.lifecycle_sink.as_deref_mut().map(|sink| {
                crate::diagnostics::LifecycleCall::new(
                    C::lifecycle_sink(sink),
                    *parts.commit_version,
                )
            }),
        );
    }
    parts.scopes.invalidate_outputs(&transitions);
    parts.handles.refresh(parts.state);
    if !transitions.is_empty() {
        let timers = parts
            .registry
            .cancel_scopes(&transitions, !parts.timers.is_empty());
        #[cfg(feature = "diagnostics")]
        if let Some(sink) = parts.lifecycle_sink.as_deref_mut() {
            let mut call = crate::diagnostics::LifecycleCall::new(
                C::lifecycle_sink(sink),
                *parts.commit_version,
            );
            for token in transitions.iter() {
                call.emit(crate::diagnostics::LifecycleKind::CancellationRequested {
                    cause: crate::diagnostics::CancellationCause::ScopeRetirement,
                    scope: Some(token.diagnostic_id()),
                });
            }
        }
        parts.timers.remove_retired(timers);
        parts.prune_deferred_scopes();
        work.prune_scopes(&|scope| parts.scopes.is_current(scope));
        for work in &mut output_work {
            work.prune_scopes(&|scope| parts.scopes.is_current(scope));
        }
        parts
            .mounted
            .retain(|node| parts.scopes.is_current(node.scope()));
        parts.observations.close_scopes(&transitions);
    }
    let mut initial_work = Vec::new();
    if !parts.mounts.is_empty() {
        run_reactions(
            &mut parts,
            &mut transitions,
            captures.get_or_insert_default(),
            &mut initial_work,
        );
    }
    // Unmatched old values can themselves close the root during destruction.
    // Drain them outside guards BEFORE deciding whether returned work is live.
    drop(captures);
    // Discard only not-yet-registered reaction batches, never ordinary work.
    if !initial_work.is_empty() && !parts.scopes.installation_is_live() {
        initial_work.clear();
    }
    let mut lineage = provenance.lineage().cloned();
    let had_lineage = lineage.is_some();
    let mut generations =
        if work.is_empty() && output_work.iter().all(Batch::is_empty) && initial_work.is_empty() {
            Vec::new()
        } else {
            provenance.generations().to_vec()
        };
    let inherited_generations = generations.len();
    let operations = provenance.operations();
    // The host can disappear during reduction. Once it revokes the turn,
    // neither a revision nor the work from this action can escape.
    if let Some(CallerReply::Direct(lifecycle, _)) = &caller
        && !lifecycle.claim_commit()
    {
        return Turn::rejected(TaskAccessError::new(
            TaskAccessReason::StoreClosed,
            TaskProgress::MayHaveRun,
        ));
    }
    *parts.commit_version = parts
        .commit_version
        .checked_add(1)
        .expect("Store commit version space exhausted");
    reply.stamp(*parts.commit_version);
    #[cfg(feature = "test-util")]
    structural_terminal.mark_committed(*parts.commit_version);
    let mut launches = Launches::default();
    // Delay only allocator work. All values, keys, and registration
    // holds leave their wrappers before observers see the new state.
    let mut empty_boxes = Vec::new();
    let mut register = |work: Batch<S, A, C>| match work {
        Batch::Mounted { work, scope } => {
            if let Some(work) = work {
                work.register(
                    &mut parts,
                    WorkOrigin {
                        scope,
                        lineage: &mut lineage,
                        generations: &mut generations,
                        operations: &operations,
                        inherited_generations,
                        group: None,
                    },
                    &mut launches,
                );
            }
        }
        Batch::Root(mut work) => {
            let scope = parts.scopes.root();
            let mut origin = WorkOrigin {
                scope,
                lineage: &mut lineage,
                generations: &mut generations,
                operations: &operations,
                inherited_generations,
                group: None,
            };
            // For a large, flat merge, release empty allocations while
            // the sender resumes. Smaller batches cost less to free in place.
            if let RootWork::Effect(effect) = &mut work
                && let (Program::Merge(children), None) = effect.parts_mut()
                && children.len() >= 512
                && children
                    .iter_mut()
                    .all(|child| matches!(child.parts_mut().0, Program::Cancellable { .. }))
            {
                empty_boxes.reserve_exact(children.len());
                for child in std::mem::take(children) {
                    parts.compile_program::<A, C::Effects, _>(
                        child,
                        RootDelivery,
                        origin.reborrow(),
                        &mut launches,
                        Some(&mut empty_boxes),
                    );
                }
            } else {
                register_root_work(work, &mut parts, origin, &mut launches);
            }
        }
    };
    if output_work.is_empty() && initial_work.is_empty() {
        // Keep empty backing buffers' destruction at the original loop boundary,
        // including before queued launches if primary registration unwinds.
        let empty_secondary = (output_work, initial_work);
        // A bare empty root owns nothing. Do not pass the whole batch through
        // registration on a state-only edit. Wrapped effects can still cancel.
        if !matches!(work, Batch::Root(RootWork::Empty)) {
            register(work);
        }
        drop(empty_secondary);
    } else {
        for work in std::iter::once(work).chain(output_work).chain(initial_work) {
            register(work);
        }
    }
    if !had_lineage && let Some(lineage) = &lineage {
        lineage.finish_registration();
    }
    let task = lineage.map_or_else(ActionTask::completed, ActionTask::live);
    if !parts.observations.is_empty() {
        parts
            .observations
            .publish(parts.state, *parts.commit_version, parts.handles);
    }
    if let Some(cancellation) = cancellation {
        cancellation.install(task.clone());
    }
    #[cfg(feature = "test-util")]
    if let Some(gate) = parts.assertion_gate {
        gate.gate()
            .update_snapshot(crate::testing::ActorDiagnostics::new(
                crate::testing::RuntimeSnapshot {
                    commit_version: *parts.commit_version,
                    live_task_ids: parts.registry.live_task_ids(),
                    cancellation_count: parts.registry.cancellation_count(),
                    timer_deadlines: parts.timers.deadlines(),
                    observation_count: parts.observations.len(),
                },
                parts.registry.cancellation_identities(),
                parts.handles.len(),
            ));
    }
    #[cfg(feature = "test-util")]
    let receipt = Some(Ok(task.clone()));
    drop(operation_work);
    #[cfg(feature = "test-util")]
    structural_terminal.record(Ok(()));
    reply.complete(task, caller);
    drop(empty_boxes);
    Turn {
        flow: true,
        installation,
        launches,
        #[cfg(feature = "test-util")]
        receipt,
    }
}

/// Registers root effects/tasks in order without invoking their runtime factories.
pub(super) fn register_root_work<S: 'static, A: 'static, C: Execution<S, A>>(
    work: RootBatch<S, A, C>,
    parts: &mut TransactionParts<'_, S, A, C>,
    mut origin: WorkOrigin<'_>,
    launches: &mut Launches<C::Future>,
) {
    match work {
        RootWork::Empty => {}
        RootWork::Effect(effect) => {
            parts.compile_effect(
                effect,
                WorkOrigin {
                    scope: parts.scopes.root(),
                    group: None,
                    ..origin.reborrow()
                },
                launches,
            );
        }
        RootWork::Full { work, registrar } => {
            for item in work {
                match item {
                    WorkItem::Effect(effect) => parts.compile_effect(
                        effect,
                        WorkOrigin {
                            scope: parts.scopes.root(),
                            group: None,
                            ..origin.reborrow()
                        },
                        launches,
                    ),
                    WorkItem::Task(task) => {
                        registrar.register(task, parts, &mut origin, launches);
                    }
                }
            }
        }
    }
}

/// Registers one typed root task without polling its factory.
///
/// Only producers that can return full work retain this interpreter's address.
/// The caller preserves declaration order, shared lineage and operation brackets.
///
/// # Panics
/// Propagates named-key and registration panics. The caller retains earlier launches.
pub(super) fn register_root_task<S: 'static, A: 'static, C: Execution<S, A>>(
    task: C::Task,
    parts: &mut TransactionParts<'_, S, A, C>,
    origin: &mut WorkOrigin<'_>,
    launches: &mut Launches<C::Future>,
) {
    let (task, declarations) = C::task_parts(task);
    let origin = WorkOrigin {
        scope: parts.scopes.root(),
        ..origin.reborrow()
    };
    parts.with_task_operations(declarations, origin, {
        // Keep the common registration path in the caller, not a second frame.
        #[inline(always)]
        move |parts, origin| {
            let lineage = Arc::clone(
                origin
                    .lineage
                    .get_or_insert_with(|| LineageState::new(Arc::downgrade(parts.control))),
            );
            let scope = origin.scope;
            let prepared = parts.registry.prepare_with_operations(
                scope,
                Arc::clone(&lineage),
                origin.generations,
                origin.operations,
            );
            let provenance = Provenance::Effect {
                scope,
                lineage,
                task: prepared.sender_token(),
                generations: prepared.generation_tokens(),
                operations: prepared.operation_ancestry(),
            };
            let context = C::context(
                Weak::clone(parts.ingress),
                scope,
                provenance,
                parts.scopes.authority(scope),
            );
            launches.push(C::register_task(parts.registry, prepared, task, context));
        }
    });
}

/// Dispatches typed task access; reads validate authority without making a commit.
pub(super) fn request<S: 'static, A: 'static, C: Execution<S, A>>(
    parts: TransactionParts<'_, S, A, C>,
    request: TaskRequest<S, A, C>,
    provenance: Provenance,
    authority: super::scope::ScopeAuthority,
) -> Turn<C::Future> {
    match request {
        TaskRequest::Read(call) => {
            if let Some(error) = parts.rejection(&provenance, &authority) {
                call.reject(error);
            } else {
                call.execute(parts.state);
            }
            Turn::empty(true)
        }
        TaskRequest::Update(call) => commit(parts, Mutation::Update(call, provenance, authority)),
        TaskRequest::Send(call) => commit(parts, Mutation::Send(call, provenance, authority)),
    }
}

#[cfg(test)]
#[allow(
    dead_code,
    reason = "the allocation host shares ownership fixtures but uses only their retirement controls"
)]
pub(super) mod test_support;

#[cfg(all(test, feature = "allocation-measurement"))]
pub(crate) mod allocation_tests;

#[cfg(test)]
ordinary_test_items! { mod tests; }

impl<State: 'static, Action: 'static, C: Execution<State, Action>, Stamp>
    TransactionParts<'_, State, Action, C, Stamp>
{
    /// Rejects closed, foreign/stale or cancelled access before user code enters.
    pub(super) fn rejection(
        &self,
        provenance: &Provenance,
        authority: &super::scope::ScopeAuthority,
    ) -> Option<TaskAccessError> {
        if let Err(error) = authority.admission() {
            return Some(error);
        }
        let reason = if !self.scopes.accepts(authority)
            || provenance
                .scope()
                .is_some_and(|scope| !self.scopes.is_current(scope))
        {
            TaskAccessReason::ScopeEnded
        } else if !provenance.is_live() {
            TaskAccessReason::Cancelled
        } else {
            return None;
        };
        Some(TaskAccessError::new(reason, TaskProgress::NotStarted))
    }
}

impl<State: 'static, Action: 'static, C: Execution<State, Action>>
    TransactionParts<'_, State, Action, C>
{
    /// Registers a task inside its names, opening outer groups first.
    ///
    /// Zero and one name keep the nonrecursive registration path. Only nested
    /// names enter the list interpreter and its additional stack frames.
    #[inline]
    pub(super) fn with_task_operations(
        &mut self,
        declarations: TaskDeclarations,
        mut origin: WorkOrigin<'_>,
        register: impl FnOnce(&mut Self, WorkOrigin<'_>),
    ) {
        let declaration = match declarations {
            TaskDeclarations::List(None) => None,
            TaskDeclarations::One(declaration) => Some(declaration),
            TaskDeclarations::List(Some(declarations)) => {
                self.with_task_operation_list(declarations, origin, register);
                return;
            }
        };

        // The callback owns the body. Drop it before the registration guard
        // if registration unwinds.
        let named;
        let register = register;
        named = declaration.map(|declaration| {
            self.begin_operation(
                declaration,
                origin.scope,
                origin.generations,
                origin.operations,
            )
        });
        let operations = named
            .as_ref()
            .map_or(origin.operations, |(_, operations, _)| operations);
        register(
            self,
            WorkOrigin {
                operations,
                ..origin.reborrow()
            },
        );
        self.end_operation(named, origin.generations);
    }

    /// Opens nested names without adding recursion to zero or one name.
    fn with_task_operation_list(
        &mut self,
        mut declarations: Vec<OperationDeclaration>,
        mut origin: WorkOrigin<'_>,
        register: impl FnOnce(&mut Self, WorkOrigin<'_>),
    ) {
        let Some(declaration) = declarations.pop() else {
            register(self, origin);
            return;
        };

        // Keep the deferred body ahead of this guard in unwind destruction.
        let named;
        let register = register;
        named = self.begin_operation(
            declaration,
            origin.scope,
            origin.generations,
            origin.operations,
        );
        let inner_origin = WorkOrigin {
            operations: &named.1,
            ..origin.reborrow()
        };
        self.with_task_operation_list(declarations, inner_origin, register);
        self.end_operation(Some(named), origin.generations);
    }

    /// Compiles one root-typed description using the common routed interpreter.
    pub(super) fn compile_effect(
        &mut self,
        effect: EffectOf<State, Action, C>,
        origin: WorkOrigin<'_>,
        launches: &mut Launches<C::Future>,
    ) {
        self.compile_routed::<Action, C::Effects, _>(effect, RootDelivery, origin, launches);
    }

    /// Registers one effect program in source order, retaining its delivery route.
    ///
    /// Cancellation and named-work brackets apply during compilation. Concrete
    /// futures are returned unpolled; concatenation retains unstarted suffixes.
    pub(super) fn compile_routed<X, E, D>(
        &mut self,
        effect: E::Effect,
        delivery: D,
        origin: WorkOrigin<'_>,
        launches: &mut Launches<C::Future>,
    ) where
        E: EffectLeaves<X>,
        D: Delivery<X, E, State, Action, C>,
    {
        self.compile_program::<X, E, D>(effect, delivery, origin, launches, None);
    }

    /// Only a root merge can pass its emptied boxes back to the commit.
    /// A nested effect keeps its usual destruction point.
    #[expect(
        clippy::too_many_lines,
        reason = "one exhaustive effect interpreter keeps generation and operation lifetime brackets and registration order visible"
    )]
    fn compile_program<X, E, D>(
        &mut self,
        effect: E::Effect,
        delivery: D,
        origin: WorkOrigin<'_>,
        launches: &mut Launches<C::Future>,
        retired: Option<&mut Vec<Box<E::Effect>>>,
    ) where
        E: EffectLeaves<X>,
        D: Delivery<X, E, State, Action, C>,
    {
        let WorkOrigin {
            scope,
            lineage,
            generations,
            operations,
            inherited_generations,
            group,
        } = origin;
        let (program, effect_scope) = effect.into_parts();
        let scope = match effect_scope {
            Some(token) if !self.scopes.is_current(token) => return,
            Some(token) => token,
            None => scope,
        };
        match program {
            Program::None => {}
            Program::Dismiss(_) => crate::composition::report_unavailable_dismiss(self.issues),
            Program::Send(action) => self.register_leaf::<X, E, D>(
                &delivery,
                EffectLeaf::Send(action),
                scope,
                lineage,
                generations,
                operations,
                group,
                launches,
            ),
            Program::Runtime(leaf) => self.register_leaf::<X, E, D>(
                &delivery,
                EffectLeaf::from(leaf),
                scope,
                lineage,
                generations,
                operations,
                group,
                launches,
            ),
            Program::Merge(mut effects) => {
                let mut runtime_only = true;
                let dense = launches.reserve_dense(effects.len(), || {
                    effects.iter_mut().all(|effect| {
                        let (program, scope) = effect.parts_mut();
                        let runtime = matches!(program, Program::Runtime(_));
                        runtime_only &= runtime;
                        scope.is_none() && (runtime || matches!(program, Program::Send(_)))
                    })
                });
                // Only flat Runtime siblings share this immutable capture. The
                // enclosing generation vector still owns every captured key.
                let captured =
                    (dense && runtime_only).then(|| TaskGenerations::capture(generations));
                // These siblings share one lineage. None can release a sequence,
                // key, or named operation by itself. Only combine their first
                // completion wakes; all tasks still launch independently.
                let initial = (captured.is_some()
                    && generations.is_empty()
                    && operations.is_empty()
                    && group.is_none())
                .then(|| Arc::new(AtomicBool::new(false)));

                for effect in effects {
                    let delivery = delivery.clone();
                    let (program, effect_scope) = effect.into_parts();
                    match (program, effect_scope, captured.as_ref()) {
                        (Program::Runtime(leaf), None, Some(captured)) => {
                            let task_lineage = Arc::clone(lineage.get_or_insert_with(|| {
                                LineageState::new(Arc::downgrade(self.control))
                            }));
                            let mut prepared = self.registry.prepare_captured(
                                scope,
                                Arc::clone(&task_lineage),
                                captured.clone(),
                                operations,
                            );
                            prepared.initial.clone_from(&initial);
                            self.register_prepared_leaf::<X, E, D>(
                                &delivery,
                                EffectLeaf::from(leaf),
                                scope,
                                task_lineage,
                                prepared,
                                group,
                                launches,
                            );
                        }
                        (program, effect_scope, _) => self.compile_routed::<X, E, D>(
                            E::Effect::from_parts(program, effect_scope),
                            delivery,
                            WorkOrigin {
                                scope,
                                lineage,
                                generations,
                                operations,
                                inherited_generations,
                                group,
                            },
                            launches,
                        ),
                    }
                }
            }
            Program::Concatenate(effects) => self.register_sequence(
                SequenceStart::Queue(delivery.sequence(effects)),
                scope,
                lineage,
                SequenceKeys::Borrowed(generations),
                operations,
                inherited_generations,
                group,
                launches,
            ),
            Program::Delayed(duration, leaf) => self.register_sequence(
                delivery.delay(duration, leaf),
                scope,
                lineage,
                SequenceKeys::Borrowed(generations),
                operations,
                inherited_generations,
                group,
                launches,
            ),
            Program::WithoutInheritedCancellation(effect) => {
                let mut explicit = generations[inherited_generations..].to_vec();
                self.compile_routed::<X, E, D>(
                    *effect,
                    delivery,
                    WorkOrigin {
                        scope,
                        lineage,
                        generations: &mut explicit,
                        operations,
                        inherited_generations: 0,
                        group,
                    },
                    launches,
                );
            }
            Program::Cancel(identity) => self.cancel_identity(&identity.in_scope(scope), scope),
            Program::Wait(duration) => {
                let deadline = self.now.saturating_add(duration);
                self.register_timer(
                    deadline,
                    delivery.timer(TimerKind::Wait),
                    scope,
                    lineage,
                    generations,
                    operations,
                    group,
                );
            }
            Program::ScheduledSend { deadline, action } => {
                let deadline = match deadline {
                    OneShotDeadline::After(duration) => self.now.saturating_add(duration),
                    OneShotDeadline::At(deadline) => deadline,
                };
                self.register_timer(
                    deadline,
                    delivery.timer(TimerKind::OneShot(action)),
                    scope,
                    lineage,
                    generations,
                    operations,
                    group,
                );
            }
            Program::Interval {
                period,
                make_action,
            } => {
                let deadline = self.now.saturating_add(period);
                self.register_timer(
                    deadline,
                    delivery.timer(TimerKind::Interval {
                        period,
                        make_action,
                    }),
                    scope,
                    lineage,
                    generations,
                    operations,
                    group,
                );
            }
            Program::Cancellable {
                effect,
                identity,
                cancel_in_flight,
            } => {
                let identity = identity.in_scope(scope);
                let cancelled_tasks = if cancel_in_flight {
                    self.request_cancellation(
                        &identity,
                        scope,
                        #[cfg(feature = "diagnostics")]
                        crate::diagnostics::CancellationCause::Replacement,
                    )
                } else {
                    CancelledTimers::Inline(None)
                };
                let token = self.registry.register_generation(identity);
                self.remove_cancelled_timers(cancelled_tasks);
                // A direct child needs only this key. A sequence can keep the
                // new hold; a leaf records membership before we release it.
                let mut register = |leaf: EffectLeaf<X, E>| {
                    self.register_leaf::<X, E, D>(
                        &delivery,
                        leaf,
                        scope,
                        lineage,
                        std::slice::from_ref(&token),
                        operations,
                        group,
                        launches,
                    );
                };
                // Move the entire program and its original scope. No user
                // data, cancellation key, or ownership remains in the box.
                let child = if let Some(batch) = retired {
                    let mut inner = effect;
                    let value =
                        std::mem::replace(&mut *inner, E::Effect::from_parts(Program::None, None));
                    batch.push(inner);
                    value
                } else {
                    *effect
                };
                let sequence = match child.into_parts() {
                    (Program::Send(action), None) if generations.is_empty() => {
                        register(EffectLeaf::Send(action));
                        None
                    }
                    (Program::Runtime(leaf), None) if generations.is_empty() => {
                        register(leaf.into());
                        None
                    }
                    (Program::Delayed(duration, leaf), None) if generations.is_empty() => {
                        Some(delivery.delay(duration, leaf))
                    }
                    (Program::Concatenate(effects), None) if generations.is_empty() => {
                        Some(SequenceStart::Queue(delivery.sequence(effects)))
                    }
                    (program, child_scope) => {
                        generations.push(token.clone());
                        self.compile_routed::<X, E, D>(
                            E::Effect::from_parts(program, child_scope),
                            delivery,
                            WorkOrigin {
                                scope,
                                lineage,
                                generations,
                                operations,
                                inherited_generations,
                                group,
                            },
                            launches,
                        );
                        generations.pop();
                        None
                    }
                };
                if let Some(start) = sequence {
                    self.register_sequence(
                        start,
                        scope,
                        lineage,
                        SequenceKeys::Fresh(&token),
                        operations,
                        inherited_generations,
                        group,
                        launches,
                    );
                } else {
                    self.registry.release_generation(&token);
                }
            }
            Program::Named {
                effect,
                declaration,
            } => {
                let named = self.begin_operation(declaration, scope, generations, operations);
                self.compile_routed::<X, E, D>(
                    *effect,
                    delivery,
                    WorkOrigin {
                        scope,
                        lineage,
                        generations,
                        operations: &named.1,
                        inherited_generations,
                        group,
                    },
                    launches,
                );
                self.end_operation(Some(named), generations);
            }
        }
    }

    /// Opens a named generation and retains registration through its owned work.
    ///
    /// Replacement cancels prior generations before publishing this generation.
    pub(super) fn begin_operation(
        &mut self,
        declaration: OperationDeclaration,
        scope: ScopeToken,
        generations: &mut Vec<GenerationToken>,
        operations: &OperationAncestry,
    ) -> (GenerationToken, OperationAncestry, OperationRegistration) {
        let StartedOperation {
            token,
            ancestry,
            registration,
            cancelled_timers,
        } = declaration.start(&mut OperationStart {
            registry: self.registry,
            control: self.control,
            ancestry: operations,
            scope,
            #[cfg(feature = "diagnostics")]
            diagnostics: self.lifecycle_sink.as_deref_mut().map(|sink| {
                crate::diagnostics::LifecycleCall::new(
                    C::lifecycle_sink(sink),
                    *self.commit_version,
                )
            }),
        });
        self.remove_cancelled_timers(cancelled_timers);
        generations.push(token.clone());
        (token, ancestry, registration)
    }

    /// Closes the matching named bracket after all enclosed work is registered.
    pub(super) fn end_operation(
        &mut self,
        named: Option<(GenerationToken, OperationAncestry, OperationRegistration)>,
        generations: &mut Vec<GenerationToken>,
    ) {
        if let Some((token, _, registration)) = named {
            generations.pop();
            self.registry.release_generation(&token);
            drop(registration);
            self.registry.prune_operations();
        }
    }

    /// Registers timer ownership before publishing a live delayed payload.
    ///
    /// A cancelled prepared timer receives a terminal signal without entering
    /// the timer queue. Group membership is established in either case.
    #[expect(
        clippy::too_many_arguments,
        reason = "explicit timer provenance and group ownership retain prepare, register and publish ordering"
    )]
    fn register_timer(
        &mut self,
        deadline: crate::MonotonicInstant,
        kind: DeferredTimer<State, Action, C>,
        scope: ScopeToken,
        lineage: &mut Option<Arc<LineageState>>,
        generations: &[GenerationToken],
        operations: &OperationAncestry,
        group: Option<&Arc<WorkGroup>>,
    ) {
        let lineage = Arc::clone(
            lineage.get_or_insert_with(|| LineageState::new(Arc::downgrade(self.control))),
        );
        let prepared = self.registry.prepare_with_operations(
            scope,
            Arc::clone(&lineage),
            generations,
            operations,
        );
        let task = prepared.id();
        if let Some(group) = group {
            if kind.is_wait() {
                let sequence = self
                    .sequences
                    .get_mut(&group.sequence)
                    .expect("a delay has a live sequence");
                let previous = sequence.wait.replace(task);
                debug_assert!(previous.is_none(), "delay group has one wait");
            }
            self.record_task_group(task, Some(group));
        }
        self.schedule_timer(deadline, kind, lineage, prepared);
    }

    /// Publishes the timer only after its continuation has a registered owner.
    fn schedule_timer(
        &mut self,
        deadline: MonotonicInstant,
        kind: DeferredTimer<State, Action, C>,
        lineage: Arc<LineageState>,
        mut prepared: PreparedTask,
    ) {
        let task = prepared.id();
        let context = TimerContext {
            lineage,
            generations: prepared.generation_tokens(),
            operations: prepared.operation_ancestry(),
        };
        let operation_work = prepared.take_operation_work();
        self.registry.register_actor(prepared);
        if context.authority_is_live() {
            self.timers.schedule(
                task,
                deadline,
                TimerPayload {
                    context,
                    kind,
                    operation_work,
                },
            );
        } else {
            self.registry.complete_actor(task, TaskStatus::Cancelled);
        }
    }
}

impl<State: 'static, Action: 'static, C: Execution<State, Action>, Stamp>
    TransactionParts<'_, State, Action, C, Stamp>
{
    /// Cancels matching generations and releases their actor-owned timer payloads.
    fn cancel_identity(
        &mut self,
        identity: &crate::effect::CancellationIdentity,
        scope: ScopeToken,
    ) {
        let cancelled = self.request_cancellation(
            identity,
            scope,
            #[cfg(feature = "diagnostics")]
            crate::diagnostics::CancellationCause::Explicit,
        );
        self.remove_cancelled_timers(cancelled);
    }

    /// Publishes cancellation, emits diagnostics, and returns actor timers to remove.
    fn request_cancellation(
        &mut self,
        identity: &crate::effect::CancellationIdentity,
        scope: ScopeToken,
        #[cfg(feature = "diagnostics")] cause: crate::diagnostics::CancellationCause,
    ) -> CancelledTimers {
        #[cfg(not(feature = "diagnostics"))]
        let _ = scope;
        let cancelled = self.registry.cancel_identity(identity);
        #[cfg(feature = "diagnostics")]
        if let Some(sink) = self.lifecycle_sink.as_deref_mut() {
            crate::diagnostics::LifecycleCall::new(C::lifecycle_sink(sink), *self.commit_version)
                .emit(crate::diagnostics::LifecycleKind::CancellationRequested {
                    cause,
                    scope: Some(scope.diagnostic_id()),
                });
        }
        cancelled
    }

    /// Drops the timer payloads selected by a completed registry cancellation pass.
    fn remove_cancelled_timers(&mut self, tasks: CancelledTimers) {
        for task in tasks {
            self.remove_task_timer(task);
        }
    }

    /// Removes the timer before its payload drops.
    pub(super) fn remove_task_timer(&mut self, task: TaskId) {
        drop(self.timers.remove(task));
    }
}

impl<State: 'static, Action: 'static, C: Execution<State, Action>>
    TransactionParts<'_, State, Action, C>
{
    /// Drops retired suffixes and completes waits that no longer guard any work.
    fn prune_deferred_scopes(&mut self) {
        for sequence in self.sequences.values_mut() {
            sequence
                .remaining
                .prune_scopes(&|scope| self.scopes.is_current(scope));
        }
        let orphaned_waits = self
            .sequences
            .values()
            .filter(|sequence| sequence.remaining.is_empty())
            .filter_map(|sequence| sequence.wait);
        for task in orphaned_waits {
            // Only timer and registry fields change while we borrow sequences.
            drop(self.timers.remove(task));
            if self.registry.task_is_running(task) {
                self.registry.complete_actor(task, TaskStatus::Cancelled);
            }
        }
    }

    /// Registers one concrete leaf and its group membership before returning a launch.
    #[expect(
        clippy::too_many_arguments,
        reason = "explicit leaf provenance, group accounting and launch sink expose prepared-task ownership transfer"
    )]
    fn register_leaf<X, E, D>(
        &mut self,
        delivery: &D,
        leaf: EffectLeaf<X, E>,
        scope: ScopeToken,
        lineage: &mut Option<Arc<LineageState>>,
        generations: &[GenerationToken],
        operations: &OperationAncestry,
        group: Option<&Arc<WorkGroup>>,
        launches: &mut Launches<C::Future>,
    ) where
        E: EffectLeaves<X>,
        D: Delivery<X, E, State, Action, C>,
    {
        let lineage = Arc::clone(
            lineage.get_or_insert_with(|| LineageState::new(Arc::downgrade(self.control))),
        );
        let prepared = self.registry.prepare_with_operations(
            scope,
            Arc::clone(&lineage),
            generations,
            operations,
        );
        self.register_prepared_leaf::<X, E, D>(
            delivery, leaf, scope, lineage, prepared, group, launches,
        );
    }
}

impl<State: 'static, Action: 'static, C: Execution<State, Action>, Stamp>
    TransactionParts<'_, State, Action, C, Stamp>
{
    /// Installs provenance and group ownership before returning an unpolled launch.
    #[expect(
        clippy::too_many_arguments,
        reason = "explicit prepared ownership and launch ordering are shared by ordinary and dense registration"
    )]
    fn register_prepared_leaf<X, E, D>(
        &mut self,
        delivery: &D,
        leaf: EffectLeaf<X, E>,
        scope: ScopeToken,
        lineage: Arc<LineageState>,
        prepared: PreparedTask,
        group: Option<&Arc<WorkGroup>>,
        launches: &mut Launches<C::Future>,
    ) where
        E: EffectLeaves<X>,
        D: Delivery<X, E, State, Action, C>,
    {
        let provenance = Provenance::Effect {
            scope,
            lineage,
            task: prepared.sender_token(),
            generations: prepared.generation_tokens(),
            operations: prepared.operation_ancestry(),
        };
        self.record_task_group(prepared.id(), group);
        launches.push(delivery.register_leaf(
            self.registry,
            prepared,
            leaf,
            self.ingress,
            provenance,
            // A reply can queue cancellation of its own sequence. Keep the
            // host's turn between that reply and the next segment.
            if group.is_none() { self.caller } else { None },
        ));
    }

    /// Gives a registered task one owner of its sequence's current segment.
    fn record_task_group(&mut self, task: TaskId, group: Option<&Arc<WorkGroup>>) {
        if let Some(group) = group {
            self.task_groups
                .insert(task, Continuation::Group(Arc::clone(group)));
        }
    }

    /// Advances a delayed leaf without sampling another clock. Other sequences
    /// return their group to the actor, which samples time for the next step.
    pub(super) fn resume_continuation(
        &mut self,
        task: crate::effect::registry::TerminalTask,
        launches: &mut Launches<C::Future>,
    ) -> Option<Arc<WorkGroup>> {
        let std::collections::hash_map::Entry::Occupied(mut slot) = self.task_groups.entry(task.id)
        else {
            return None;
        };

        // Equality on cancellation keys can panic. Keep the work in the actor
        // until the registry no longer needs to call application code.
        if let Continuation::Delay(delay) = slot.get_mut() {
            let tokens = delay.generations.as_slice();
            if task.status == TaskStatus::Completed
                && !delay.work.lineage().is_cancelled()
                && self.scopes.is_current(delay.scope)
                && tokens.iter().all(GenerationToken::is_live)
                && let Some(leaf) = delay.leaf.take()
            {
                let prepared = self.registry.prepare_captured(
                    delay.scope,
                    delay.work.share_lineage(),
                    delay.generations.clone(),
                    &OperationAncestry::default(),
                );
                let scope = delay.scope;
                let lineage = delay.work.share_lineage();
                // Retain the same lease through the final harvest, including
                // unwind or a lost runtime before the first poll.
                let successor = slot.remove();
                self.task_groups.insert(prepared.id(), successor);
                self.register_prepared_leaf::<Action, C::Effects, RootDelivery>(
                    &RootDelivery,
                    leaf.into(),
                    scope,
                    lineage,
                    prepared,
                    None,
                    launches,
                );
                return None;
            }
            // Retire the registry holds before dropping an unpolled leaf.
            // Its destructor may panic; keys still drop before the work.
            for token in tokens {
                self.registry.release_generation(token);
            }
        }

        match slot.remove() {
            Continuation::Group(group) => Some(group),
            Continuation::Delay(_) => None,
        }
    }
}

impl<State: 'static, Action: 'static, C: Execution<State, Action>>
    TransactionParts<'_, State, Action, C>
{
    /// Retains a nonempty sequence's authority and suffix, then compiles its first segment.
    #[expect(
        clippy::too_many_arguments,
        reason = "deferred compilation retains the same inherited generation boundary"
    )]
    fn register_sequence(
        &mut self,
        start: SequenceStart<State, Action, C>,
        scope: ScopeToken,
        lineage: &mut Option<Arc<LineageState>>,
        keys: SequenceKeys<'_>,
        operations: &OperationAncestry,
        inherited_generations: usize,
        parent_group: Option<&Arc<WorkGroup>>,
        launches: &mut Launches<C::Future>,
    ) {
        let generations = match keys {
            SequenceKeys::Borrowed(tokens) => tokens,
            SequenceKeys::Fresh(token) => std::slice::from_ref(token),
        };
        if matches!(&start, SequenceStart::Queue(effects) if effects.is_empty()) {
            if let SequenceKeys::Fresh(token) = keys {
                self.registry.release_generation(token);
            }
            return;
        }
        let lineage = Arc::clone(
            lineage.get_or_insert_with(|| LineageState::new(Arc::downgrade(self.control))),
        );
        let effects = match start {
            SequenceStart::Queue(effects) => effects,
            SequenceStart::Delay(duration, leaf)
                if parent_group.is_none() && operations.is_empty() =>
            {
                if !lineage.is_cancelled()
                    && self.scopes.is_current(scope)
                    && generations.iter().all(GenerationToken::is_live)
                {
                    let prepared = self.registry.prepare_with_operations(
                        scope,
                        Arc::clone(&lineage),
                        generations,
                        operations,
                    );
                    if let SequenceKeys::Borrowed(tokens) = keys {
                        for token in tokens {
                            self.registry.retain_generation(token);
                        }
                    }
                    self.task_groups.insert(
                        prepared.id(),
                        Continuation::Delay(Delay {
                            leaf: Some(leaf),
                            scope,
                            generations: prepared.generation_tokens(),
                            work: Arc::clone(&lineage).into_work(),
                        }),
                    );
                    let context = TimerContext {
                        lineage,
                        generations: prepared.generation_tokens(),
                        operations: OperationAncestry::default(),
                    };
                    let task = self.registry.register_actor(prepared);
                    if context.authority_is_live() {
                        self.timers
                            .schedule_wait(task, self.now.saturating_add(duration), context);
                    } else {
                        self.registry.complete_actor(task, TaskStatus::Cancelled);
                    }
                } else if let SequenceKeys::Fresh(token) = keys {
                    // Retiring the key calls user equality. Destroy the rejected
                    // input first, as for a child of a borrowed bracket.
                    drop(leaf);
                    self.registry.release_generation(token);
                }

                return;
            }
            SequenceStart::Delay(duration, leaf) => {
                let effect = EffectOf::<State, Action, C>::from_parts(Program::Runtime(leaf), None);
                DeferredQueue::Root(crate::effect::leaves::delayed_pair::<Action, C::Effects>(
                    duration, effect,
                ))
            }
        };
        if let SequenceKeys::Borrowed(tokens) = keys {
            for token in tokens {
                self.registry.retain_generation(token);
            }
        }
        let sequence_id = *self.next_sequence_id;
        *self.next_sequence_id = self
            .next_sequence_id
            .checked_add(1)
            .expect("effect sequence ID space exhausted");
        let work = lineage.into_work();
        self.sequences.insert(
            sequence_id,
            Sequence {
                remaining: effects,
                scope,
                wait: None,
                generations: generations.into(),
                inherited_generations,
                parent_group: parent_group.cloned(),
                work,
                operations: operations.clone(),
                _operation_work: operations.retain_work(),
            },
        );
        self.advance_sequence(
            Arc::new(WorkGroup {
                sequence: sequence_id,
                cancelled: AtomicBool::new(false),
            }),
            launches,
        );
    }

    /// Compiles empty segments synchronously until one owns work or the sequence ends.
    ///
    /// Liveness is checked before popping a suffix. The registration owner keeps
    /// nested synchronous completion from advancing this sequence during compilation.
    fn advance_sequence(&mut self, mut group: Arc<WorkGroup>, launches: &mut Launches<C::Future>) {
        let sequence_id = group.sequence;
        loop {
            let (effect, scope, lineage, mut generations, operations, inherited_generations) = {
                let sequence = self
                    .sequences
                    .get_mut(&sequence_id)
                    .expect("active sequence must exist");
                sequence.wait = None;
                if sequence.work.lineage().is_cancelled()
                    || !self.scopes.is_current(sequence.scope)
                    || sequence.generations.iter().any(|token| !token.is_live())
                {
                    self.finish_sequence(sequence_id, true, launches);
                    return;
                }
                let Some(effect) = sequence.remaining.pop_front() else {
                    self.finish_sequence(sequence_id, false, launches);
                    return;
                };
                (
                    effect,
                    sequence.scope,
                    sequence.work.share_lineage(),
                    std::mem::take(&mut sequence.generations).into_vec(),
                    sequence.operations.clone(),
                    sequence.inherited_generations,
                )
            };

            let mut active_lineage = Some(lineage);
            match effect {
                DeferredEffect::Root(effect) => self.compile_effect(
                    effect,
                    WorkOrigin {
                        scope,
                        lineage: &mut active_lineage,
                        generations: &mut generations,
                        operations: &operations,
                        inherited_generations,
                        group: Some(&group),
                    },
                    launches,
                ),
                DeferredEffect::Routed(effect) => effect.resume(
                    self,
                    WorkOrigin {
                        scope,
                        lineage: &mut active_lineage,
                        generations: &mut generations,
                        operations: &operations,
                        inherited_generations,
                        group: Some(&group),
                    },
                    launches,
                ),
            }

            // Each segment pops the tokens it pushes. The registration owner
            // keeps the sequence alive until we return its original tokens.
            if !generations.is_empty() {
                self.sequences
                    .get_mut(&sequence_id)
                    .expect("registration retains its sequence")
                    .generations = generations.into_boxed_slice();
            }
            if Arc::get_mut(&mut group).is_none() {
                return;
            }
            if group.cancelled.load(Ordering::Relaxed) {
                self.finish_sequence(sequence_id, true, launches);
                return;
            }
        }
    }

    /// Advances or cancels a segment when explicit completion owns its final token.
    pub(super) fn complete_group_member(
        &mut self,
        mut group: Arc<WorkGroup>,
        cancelled: bool,
        launches: &mut Launches<C::Future>,
    ) {
        if cancelled {
            group.cancelled.store(true, Ordering::Relaxed);
        }
        if Arc::get_mut(&mut group).is_none() {
            return;
        }

        if group.cancelled.load(Ordering::Relaxed) {
            self.finish_sequence(group.sequence, true, launches);
        } else {
            self.advance_sequence(group, launches);
        }
    }

    /// Drops a sequence's remaining captures and leases before completing its parent.
    fn finish_sequence(
        &mut self,
        sequence_id: SequenceId,
        cancelled: bool,
        launches: &mut Launches<C::Future>,
    ) {
        let mut sequence = self
            .sequences
            .remove(&sequence_id)
            .expect("terminal sequence must exist");
        for token in &sequence.generations {
            self.registry.release_generation(token);
        }
        let parent_group = sequence.parent_group.take();
        drop(sequence);
        if let Some(group) = parent_group {
            self.complete_group_member(group, cancelled, launches);
        }
    }
}

/// Handles ordered named-work access without mutating state or advancing revision.
pub(super) fn operation<S: 'static, A: 'static, C: Execution<S, A>>(
    mut parts: TransactionParts<'_, S, A, C, ()>,
    request: super::operation::OperationRequest,
    metadata: &(impl super::operation::OperationMetadata + ?Sized),
) -> Turn<C::Future> {
    use super::operation::{OperationRequest, OperationTarget};
    let target = metadata.target();
    if let Err(error) = target.admission() {
        request.reject(error);
        return Turn::empty(true);
    }
    let scope = match target {
        // Root endpoints privately pair ingress and lifecycle from one Store.
        // They cannot be retargeted to another actor by public code.
        OperationTarget::Root { .. } => parts.scopes.root(),
        OperationTarget::Frozen { scope, authority } => {
            if let Some(error) = parts.rejection(metadata.provenance(), authority) {
                request.reject(error);
                return Turn::empty(true);
            }
            *scope
        }
    };
    let identity = metadata.identity().clone().in_scope(scope);
    match request {
        OperationRequest::Status(reply) => {
            reply.complete(Ok(parts.registry.operation_status(&identity)));
        }
        OperationRequest::Capture(reply) => {
            reply.complete(Ok(parts.registry.capture_operation(&identity)));
        }
        OperationRequest::Cancel(reply) => {
            parts.cancel_identity(&identity, scope);
            parts.registry.prune_operations();
            reply.complete(Ok(()));
        }
    }
    Turn::empty(true)
}

/// Attempts Shared effect admission now, boxing only the full-mailbox wait path.
pub(super) fn send_effect_action<State: Send + 'static, Action: Send + 'static>(
    ingress: &Weak<Ingress<State, Action>>,
    provenance: &Provenance,
    action: Action,
) -> EffectSendFuture {
    match admit_effect_action::<State, Action, Shared>(ingress, provenance, action) {
        EffectAdmission::Receiving(receive) => EffectSendFuture::Receiving(receive),
        EffectAdmission::Cancelled => EffectSendFuture::Cancelled,
        EffectAdmission::Stopped => EffectSendFuture::StoreStopped,
        EffectAdmission::Full {
            ingress,
            command,
            receive,
        } => EffectSendFuture::Admitting(Box::pin(async move {
            ingress
                .send(command)
                .await
                .map_err(|_closed| EffectSendError::store_stopped())?;
            drop(ingress);
            Ok(receive)
        })),
    }
}

/// Separates eager effect admission from later capacity and commit waits.
pub(super) enum EffectAdmission<S, A, C: Carriers<S, A>> {
    /// The mailbox owns the action; only its commit acknowledgement remains.
    Receiving(super::command::CommitReceiver),
    /// Capacity is unavailable, so the caller still owns the unadmitted command.
    Full {
        /// Keeps admission alive only until the queued send resolves.
        ingress: Arc<CommandIngress<Command<S, A, C>>>,
        /// Owns the original action and named-work leases until transfer or drop.
        command: Command<S, A, C>,
        /// Cannot contain the original action; it carries only commit completion.
        receive: super::command::CommitReceiver,
    },
    /// Causal or named-work authority expired before admission.
    Cancelled,
    /// Ingress ownership or mailbox admission has closed.
    Stopped,
}

/// Validates, retains causal work, rechecks cancellation, then tries typed admission.
///
/// Both liveness checks are needed: cancellation can race lease retention. On
/// failure the original action is destroyed before its retained operation work.
pub(super) fn admit_effect_action<S, A, C: Carriers<S, A>>(
    ingress: &Weak<CommandIngress<Command<S, A, C>>>,
    provenance: &Provenance,
    action: A,
) -> EffectAdmission<S, A, C> {
    if !provenance.is_live() {
        return EffectAdmission::Cancelled;
    }
    let Some(ingress) = ingress.upgrade() else {
        return EffectAdmission::Stopped;
    };
    let operation_work = match provenance.operations().try_retain_work() {
        Ok(work) => work,
        Err((_, partial)) => {
            drop(action);
            drop(partial);
            return EffectAdmission::Cancelled;
        }
    };
    #[cfg(all(test, feature = "test-util"))]
    ordinary_test_items! {
        super::mounted::mounted_admission_test_hook::after_retain();
    }
    if !provenance.is_live() {
        drop(action);
        drop(operation_work);
        return EffectAdmission::Cancelled;
    }
    let (reply, receive) = crate::store::command::commit_channel();
    let command = Command::Action(ActionCommand {
        input: super::command::ActionInput::Ready {
            action,
            provenance: provenance.clone(),
        },
        reply,
        #[cfg(feature = "test-util")]
        assertion_reply: None,
        operation_work,
    });
    match ingress.try_send(command) {
        Ok(()) => EffectAdmission::Receiving(receive),
        Err(mailbox::TrySendError::Disconnected(_command)) => EffectAdmission::Stopped,
        Err(mailbox::TrySendError::Full(command)) => EffectAdmission::Full {
            ingress,
            command,
            receive,
        },
    }
}
