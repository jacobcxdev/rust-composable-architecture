//! Owns effect task registration, cancellation and terminal harvesting.
//!
//! The actor alone mutates registry membership. Runtime futures share only the
//! cancellation and completion signals. Preparing and registering a task form
//! one actor phase: control processing cannot run between them. Runtime exit
//! publishes a terminal status; harvesting then releases the task's causal work.
//! Named operation leases also cover queued commands and deferred work, so a
//! terminal task does not by itself prove that its named operation has finished.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(all(test, loom))]
use loom::sync::atomic::AtomicBool as AbortFlag;
#[cfg(not(all(test, loom)))]
use std::sync::atomic::AtomicBool as AbortFlag;
use std::task::{Context, Poll};

use crossbeam_utils::atomic::AtomicCell;
use triomphe::ThinArc;

use super::CancellationIdentity;
use super::lineage::{ControlWake, LineageState, LineageWork, WakerSlot};
use super::operation::{
    ManagedPoll, OperationAncestry, OperationStatus, OperationWait, OperationWork,
};
use crate::RuntimeFuture;
use crate::store::scope::{ScopeToken, ScopeTransitionBatch};

#[cfg(test)]
thread_local! {
    // Counts record visits, not hash-table bucket probes or elapsed time.
    pub(crate) static OPERATION_RECORD_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Identifies one cancellation generation without retaining a registry holder.
///
/// Clones retain the shared liveness signal. Deferred compiler frames separately
/// balance [`TaskRegistry::retain_generation`] and [`TaskRegistry::release_generation`].
#[derive(Clone, Debug)]
pub(crate) struct GenerationToken {
    /// User key and structural scope that select the cancellation entry.
    identity: CancellationIdentity,
    /// Monotone identifier within the issuing registry.
    generation: u64,
    /// Shared revocation flag; pointer identity also rejects foreign tokens.
    live: Arc<AtomicBool>,
    /// Named operation completion, absent for ordinary cancellation generations.
    completion: Option<Arc<LineageState>>,
}

impl GenerationToken {
    /// Checks registry revocation and cancellation requested through a named wait.
    pub(crate) fn is_live(&self) -> bool {
        self.live.load(Ordering::Acquire)
            && self
                .completion
                .as_ref()
                .is_none_or(|completion| !completion.is_cancelled())
    }
}

/// Shares a task's captured generations with its senders without copying tokens.
#[derive(Clone, Default)]
pub(crate) struct TaskGenerations(Option<ThinArc<(), GenerationToken>>);

impl TaskGenerations {
    /// Captures generation authority once, without allocating for empty input.
    pub(crate) fn capture(generations: &[GenerationToken]) -> Self {
        // Token cloning shares library-owned references without calling user code.
        // The slice iterator supplies the thin allocation's exact element count.
        Self(
            (!generations.is_empty())
                .then(|| ThinArc::from_header_and_iter((), generations.iter().cloned())),
        )
    }

    /// Borrows the captured tokens in their original order.
    pub(crate) fn as_slice(&self) -> &[GenerationToken] {
        self.0
            .as_ref()
            .map_or(&[], |generations| &generations.slice)
    }
}

/// Stores a generation's first task inline and retains a table after spilling.
enum TaskMembership {
    /// Avoids allocating for empty and singleton generations.
    Inline(Option<TaskId>),
    /// Keeps allocated capacity when harvested tasks leave the table empty.
    Table(HashSet<TaskId>),
}

impl TaskMembership {
    /// Inserts a task once, spilling only for a distinct second task.
    fn insert(&mut self, task: TaskId) -> bool {
        match self {
            Self::Inline(slot @ None) => {
                *slot = Some(task);
                true
            }
            Self::Inline(Some(existing)) if *existing == task => false,
            Self::Inline(Some(existing)) => {
                let mut tasks = HashSet::with_capacity(2);
                tasks.insert(*existing);
                tasks.insert(task);
                *self = Self::Table(tasks);
                true
            }
            Self::Table(tasks) => tasks.insert(task),
        }
    }

    /// Removes one matching task without discarding spilled capacity.
    fn remove(&mut self, task: TaskId) -> bool {
        match self {
            Self::Inline(slot) if *slot == Some(task) => {
                *slot = None;
                true
            }
            Self::Inline(_) => false,
            Self::Table(tasks) => tasks.remove(&task),
        }
    }

    /// Reports whether any reserved or registered task remains.
    fn is_empty(&self) -> bool {
        match self {
            Self::Inline(task) => task.is_none(),
            Self::Table(tasks) => tasks.is_empty(),
        }
    }

    /// Visits membership without imposing an order on spilled tasks.
    fn iter(&self) -> impl Iterator<Item = &TaskId> {
        let (inline, table) = match self {
            Self::Inline(task) => (task.as_ref(), std::collections::hash_set::Iter::default()),
            Self::Table(tasks) => (None, tasks.iter()),
        };
        inline.into_iter().chain(table)
    }
}

#[cfg(test)]
ordinary_test_items! {
impl TaskMembership {
    /// Counts memberships for ordinary registry assertions.
    fn len(&self) -> usize {
        self.iter().count()
    }

    /// Checks membership for ordinary registry assertions.
    fn contains(&self, task: TaskId) -> bool {
        match self {
            Self::Inline(existing) => *existing == Some(task),
            Self::Table(tasks) => tasks.contains(&task),
        }
    }
}
}

/// Keeps a generation reachable while its compiler holders or work remain.
struct GenerationRecord {
    /// Revocation signal shared with every token for this exact generation.
    live: Arc<AtomicBool>,
    /// Reserved and registered task IDs, detached during terminal harvesting.
    tasks: TaskMembership,
    /// Explicit compiler-frame holds, independent of token clone counts.
    holders: usize,
    /// Named completion keeps the record alive beyond its registered tasks.
    completion: Option<Arc<LineageState>>,
}

/// User keys keep randomised hashing when more than one is active.
type CancellationKeys = Active<CancellationIdentity, CancellationEntry, std::hash::RandomState>;

/// Task and generation IDs are assigned by the actor, never by the caller.
type Assigned<T> = Active<u64, T, std::hash::BuildHasherDefault<crate::id_map::IdHasher>>;

/// Keeps one live record in place. Simultaneous records use the table,
/// so out-of-order completion never requires a linear search.
struct Active<K, V, S> {
    /// A slot for the common case of a single task or replaceable key.
    first: Option<(K, V)>,
    /// Fills only when two records overlap.
    others: HashMap<K, V, S>,
}

impl<K, V, S: Default> Default for Active<K, V, S> {
    fn default() -> Self {
        Self {
            first: None,
            others: HashMap::default(),
        }
    }
}

impl<V> Assigned<V> {
    /// The actor allocates each ID once, so a new ID cannot be in either slot.
    fn insert(&mut self, id: u64, value: V) {
        if self.first.is_none() {
            self.first = Some((id, value));
        } else {
            self.others.insert(id, value);
        }
    }
}

impl CancellationKeys {
    /// A generation's last holder can retire its key in the same lookup.
    fn remove_if(
        &mut self,
        key: &CancellationIdentity,
        retire: impl FnOnce(&mut CancellationEntry) -> bool,
    ) {
        if let Some((id, entry)) = &mut self.first
            && key == id
        {
            if retire(entry) {
                self.first = None;
            }
        } else if !self.others.is_empty()
            && let std::collections::hash_map::Entry::Occupied(mut entry) =
                self.others.entry(key.clone())
            && retire(entry.get_mut())
        {
            entry.remove();
        }
    }

    /// A free first slot is safe to fill only when the key is absent elsewhere.
    fn get_or_insert_with(
        &mut self,
        key: &CancellationIdentity,
        create: impl FnOnce() -> CancellationEntry,
    ) -> &mut CancellationEntry {
        if self.is_empty() {
            return &mut self.first.insert((key.clone(), create())).1;
        }
        if let Some((id, entry)) = &mut self.first
            && key == id
        {
            return entry;
        }
        self.others.entry(key.clone()).or_insert_with(create)
    }
}

impl<K: Eq + std::hash::Hash, V, S: std::hash::BuildHasher> Active<K, V, S> {
    /// Finds the record without assuming it still exists.
    fn get(&self, key: &K) -> Option<&V> {
        match &self.first {
            Some((id, value)) if key == id => Some(value),
            _ => self.others.get(key),
        }
    }

    /// Checks the full key, even if its cached hash matches.
    fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        match &mut self.first {
            Some((id, value)) if id == key => Some(value),
            _ => self.others.get_mut(key),
        }
    }

    /// Retires a record without moving its siblings.
    fn remove(&mut self, key: &K) -> Option<V> {
        if let Some((_, value)) = self.first.take_if(|(id, _)| key == id) {
            Some(value)
        } else {
            self.others.remove(key)
        }
    }

    /// Runs named operation maintenance once per record.
    fn retain(&mut self, mut keep: impl FnMut(&mut V) -> bool) {
        self.first.take_if(|(_, value)| !keep(value));
        self.others.retain(|_, value| keep(value));
    }

    /// Counts both storage locations.
    fn len(&self) -> usize {
        usize::from(self.first.is_some()) + self.others.len()
    }

    /// Checks if every record has retired.
    fn is_empty(&self) -> bool {
        self.first.is_none() && self.others.is_empty()
    }

    /// Visits each record and its key without promising an order.
    fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.first
            .iter()
            .map(|(id, value)| (id, value))
            .chain(&self.others)
    }

    /// Visits each record once.
    fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, value)| value)
    }
}

#[cfg(test)]
impl<K: Eq + std::hash::Hash, V, S: std::hash::BuildHasher> std::ops::Index<&K>
    for Active<K, V, S>
{
    type Output = V;

    fn index(&self, index: &K) -> &Self::Output {
        self.get(index).expect("registered key")
    }
}

/// Groups concurrent generations of one cancellation identity.
struct CancellationEntry {
    /// Stable identity for test snapshots without formatting the user's key.
    #[cfg(feature = "test-util")]
    diagnostic_id: u64,
    /// Generation IDs are unique within this registry, including replacements.
    active: Assigned<GenerationRecord>,
}

/// Records the first terminal signal published for a registered task.
///
/// Harvesting can still promote `Completed` to `Cancelled` when an abort races
/// with the final poll. Store teardown can publish cancellation before runtime exit.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TaskStatus {
    /// No terminal signal has won the completion transition.
    Running = 0,
    /// The actor or runtime finished the task normally.
    Completed = 1,
    /// Cancellation ended the task or invalidated its owner during teardown.
    Cancelled = 2,
    /// The runtime wrapper was destroyed while its thread was unwinding.
    Panicked = 3,
    /// The runtime dropped an unfinished wrapper outside an unwind.
    RuntimeDropped = 4,
}

/// Shares a monotone task status and wakes the actor on its first transition.
#[derive(Debug)]
pub(crate) struct TaskCompletion {
    /// Only the first transition away from `Running` succeeds.
    status: AtomicCell<TaskStatus>,
    /// Requests cancellation. A running actor still waits for the runtime to report exit.
    aborted: AbortFlag,
    /// Only the runtime poller waits here, never an `ActionTask` listener.
    poller: WakerSlot,
    /// Actor notification is separate from causal completion notification.
    control: Arc<ControlWake>,
}

impl TaskCompletion {
    /// Creates the running signal before registration transfers work ownership.
    fn new(control: Arc<ControlWake>) -> Arc<Self> {
        Arc::new(Self {
            status: AtomicCell::new(TaskStatus::Running),
            aborted: AbortFlag::new(false),
            poller: WakerSlot::default(),
            control,
        })
    }

    /// Wakes the runtime poller without publishing a terminal status.
    fn abort(&self) {
        self.aborted.store(true, Ordering::Release);
        if let Some(poller) = self.poller.take() {
            poller.wake();
        }
    }

    /// Checks for cancellation within the last user poll, including scope removal.
    pub(crate) fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Acquire)
    }

    /// Checks the task-status part of effect-action authority.
    pub(crate) fn is_running(&self) -> bool {
        self.status.load() == TaskStatus::Running
    }

    /// Reads the runtime signal before the actor applies harvest-time cancellation.
    fn status(&self) -> TaskStatus {
        self.status.load()
    }

    /// Publishes the terminal status before an individual or shared wake.
    fn publish(&self, status: TaskStatus) -> bool {
        self.status
            .compare_exchange(TaskStatus::Running, status)
            .is_ok()
    }

    /// A lost transition never wakes the actor.
    fn finish(&self, status: TaskStatus) -> bool {
        if !self.publish(status) {
            return false;
        }
        self.control.notify();
        true
    }
}

/// Publishes runtime completion even if its factory or future unwinds.
///
/// The wrapper drops the concrete future before this guard. Normal completion
/// releases named work before publishing status; on unwind, field drop glue
/// releases the work after the guard has published the unwind status.
struct CompletionGuard<W = OperationWork> {
    /// Signal retained independently of the actor's task node.
    completion: Arc<TaskCompletion>,
    /// Prevents normal completion from being replaced by a drop status.
    terminal: bool,
    /// Whether this runtime task has already registered an abort waker.
    registered: bool,
    /// One vote per sibling until its first poll ends, not until its wrapper drops.
    initial: Option<Arc<AtomicBool>>,
    /// Named work is owned here, not by an already-completed runtime future.
    operations: Option<W>,
}

impl<W> CompletionGuard<W> {
    /// Takes the work released after the concrete input is destroyed.
    fn new(completion: Arc<TaskCompletion>, operations: W) -> Self {
        Self {
            completion,
            terminal: false,
            registered: false,
            initial: None,
            operations: Some(operations),
        }
    }

    /// Releases named work before publishing normal or aborted runtime completion.
    fn finish(&mut self, status: TaskStatus) {
        drop(self.operations.take());
        if status == TaskStatus::Completed
            && let Some(batch) = &self.initial
        {
            if self.completion.publish(status) {
                self.completion.control.record_change();
                batch.store(true, Ordering::Relaxed);
            }
            self.end_initial_poll();
        } else {
            // A cancellation always wakes directly, after relinquishing this vote.
            drop(self.initial.take());
            self.completion.finish(status);
        }
        self.terminal = true;
    }

    /// The last sibling wakes the actor if any sibling finished on its first poll.
    ///
    /// Every first poll releases its share, including `Pending`. `Arc::into_inner`
    /// elects exactly one last owner and acquires earlier status publications.
    fn end_initial_poll(&mut self) {
        if let Some(batch) = self.initial.take()
            && Arc::into_inner(batch).is_some_and(AtomicBool::into_inner)
        {
            self.completion.control.notify();
        }
    }
}

impl<W> Drop for CompletionGuard<W> {
    fn drop(&mut self) {
        if !self.terminal {
            // Leave the batch before notifying, so no sibling can publish into
            // a batch that has already sent its last wake.
            drop(self.initial.take());
            let status = if std::thread::panicking() {
                TaskStatus::Panicked
            } else {
                TaskStatus::RuntimeDropped
            };
            self.completion.finish(status);
        }
    }
}

pin_project_lite::pin_project! {
    /// Drops the pinned input before the guard, even if the runtime never polls it.
    struct Tracked<F, W> {
        // A terminal poll must destroy the input before signalling completion.
        #[pin]
        future: Option<F>,
        // A completed wrapper no longer owns a signal or named work.
        guard: Option<CompletionGuard<W>>,
    }
}

impl<F: Future<Output = ()>, W> Future for Tracked<F, W> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut this = self.project();
        let guard = this.guard.as_mut().expect("cannot poll a completed task");
        let signal = &guard.completion;
        let status = if signal.is_aborted() {
            TaskStatus::Cancelled
        } else if this
            .future
            .as_mut()
            .as_pin_mut()
            .expect("a running task owns its input")
            .poll(cx)
            .is_ready()
        {
            TaskStatus::Completed
        } else {
            // Abort may race with the poll or registration. A later request
            // wakes this poller; the recheck covers an earlier request.
            signal.poller.register(cx.waker(), &mut guard.registered);
            if !signal.is_aborted() {
                guard.end_initial_poll();
                return Poll::Pending;
            }
            TaskStatus::Cancelled
        };

        // If the input's destructor unwinds, publish the panic now, even
        // when the runtime retains the wrapper after catching that panic.
        let mut guard = this.guard.take().expect("a running task owns its guard");
        this.future.set(None);
        guard.finish(status);
        Poll::Ready(())
    }
}

/// Wraps a concrete future without boxing it separately from its completion guard.
fn track_completion<W>(
    future: impl Future<Output = ()>,
    guard: CompletionGuard<W>,
) -> impl Future<Output = ()> {
    Tracked {
        future: Some(future),
        guard: Some(guard),
    }
}

/// Retains actor bookkeeping and causal work until terminal harvesting.
struct TaskNode {
    /// Exact structural incarnation used by descendant cancellation.
    scope: ScopeToken,
    /// Runtime or actor terminal signal; observing it does not remove the node.
    completion: Arc<TaskCompletion>,
    /// Selects who can finish the task and how cancellation reaches it.
    authority: TaskAuthority,
    /// Immutable memberships removed before this node releases causal work.
    generations: TaskGenerations,
    /// Last field: harvesting records the outcome before dropping this work lease.
    work: LineageWork,
}

/// Distinguishes runtime cancellation from synchronously owned actor timers.
enum TaskAuthority {
    /// Requests abort; the runtime wrapper normally acknowledges actual exit.
    Runtime,
    /// The actor owns the timer. Cancellation can precede removal of the payload.
    Actor,
}

/// Monotone task identity local to one registry.
pub(crate) type TaskId = u64;

/// Reports a task outcome to the actor.
///
/// The registry reports final outcomes. A test gate can also hold a tentative
/// timer outcome until the actor checks whether cancellation took precedence.
#[derive(Clone, Copy)]
pub(crate) struct TerminalTask {
    /// Identifies the task in the registry.
    pub(crate) id: TaskId,
    /// Outcome at the point of collection.
    pub(crate) status: TaskStatus,
}

/// Holds registry outcomes in task-ID order or gated timer outcomes in due order.
///
/// Larger batches retain a preallocated result vector, including insertion before
/// node destruction.
pub(crate) type TerminalTasks = TaskBatch<TerminalTask>;

/// Actor-owned timers to remove after the cancellation pass has finished.
pub(crate) type CancelledTimers = TaskBatch<TaskId>;

/// Keeps the common case of a single task or no tasks on the stack.
pub(crate) enum TaskBatch<T> {
    /// Stores at most one item without allocating.
    Inline(Option<T>),
    /// Holds two or more items, or reserved space for a known batch.
    Batch(Vec<T>),
}

/// Returns one control pass's terminal work and optional diagnostic transition.
pub(crate) struct ControlResult {
    /// Harvested tasks for removing timers and advancing deferred work groups.
    pub(crate) terminal: TerminalTasks,
    /// At least one new causal or named cancellation was applied in this pass.
    #[cfg(feature = "diagnostics")]
    pub(crate) cancellation_applied: bool,
}

impl<T> TaskBatch<T> {
    /// Appends an outcome, allocating only if a single inline result becomes a pair.
    pub(crate) fn push(&mut self, task: T) {
        match self {
            Self::Inline(slot) => {
                if let Some(first) = slot.take() {
                    *self = Self::Batch(vec![first, task]);
                } else {
                    *slot = Some(task);
                }
            }
            Self::Batch(tasks) => tasks.push(task),
        }
    }
}

impl<T> std::ops::Deref for TaskBatch<T> {
    type Target = [T];

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Inline(task) => task.as_slice(),
            Self::Batch(tasks) => tasks,
        }
    }
}

impl<T> IntoIterator for TaskBatch<T> {
    type Item = T;
    type IntoIter = std::iter::Chain<std::option::IntoIter<T>, std::vec::IntoIter<T>>;

    fn into_iter(self) -> Self::IntoIter {
        let (single, batch) = match self {
            Self::Inline(task) => (task, Vec::new()),
            Self::Batch(tasks) => (None, tasks),
        };
        single.into_iter().chain(batch)
    }
}

/// Reserves task identity and work before the actor constructs its execution carrier.
///
/// Preparation and registration are one synchronous actor phase. Abandoning a
/// reservation releases its leases, but does not undo generation membership;
/// callers must not resume ordinary control processing after an aborted phase.
pub(crate) struct PreparedTask {
    /// Shared only by independent runtime siblings with no cancellation keys.
    pub(crate) initial: Option<Arc<AtomicBool>>,
    /// Reserved identity used to construct provenance before node insertion.
    id: u64,
    /// Exact structural incarnation inherited by the eventual task node.
    scope: ScopeToken,
    /// Signal used by weak sender authority before runtime registration.
    completion: Arc<TaskCompletion>,
    /// Generation liveness captured during this uninterrupted actor phase.
    cancelled: bool,
    /// Immutable memberships already reserved in matching cancellation records.
    generations: TaskGenerations,
    /// Causal lease transferred to the task node when registration succeeds.
    work: LineageWork,
    /// Named polling ancestry transferred to the runtime wrapper or actor timer.
    ancestry: OperationAncestry,
    /// Named leases transferred separately so destruction precedes completion.
    operations: OperationWork,
}

impl PreparedTask {
    /// Returns the reserved ID for timer and deferred-group bookkeeping.
    pub(crate) fn id(&self) -> TaskId {
        self.id
    }

    /// Creates weak send authority without retaining the task's causal work.
    pub(crate) fn sender_token(&self) -> std::sync::Weak<TaskCompletion> {
        Arc::downgrade(&self.completion)
    }

    /// Shares immutable generation authority with sender provenance.
    pub(crate) fn generation_tokens(&self) -> TaskGenerations {
        self.generations.clone()
    }

    /// Shares polling ancestry without acquiring another named-work lease.
    pub(crate) fn operation_ancestry(&self) -> OperationAncestry {
        self.ancestry.clone()
    }

    /// Transfers named leases to the runtime guard or actor-owned timer payload.
    pub(crate) fn take_operation_work(&mut self) -> OperationWork {
        std::mem::take(&mut self.operations)
    }
}

/// Runs named cleanup and records any cancellation it applies.
#[cfg(feature = "diagnostics")]
type MaintainNamedOperations = fn(&mut TaskRegistry, bool, &mut bool);

/// Runs named cleanup without a diagnostic result.
#[cfg(not(feature = "diagnostics"))]
type MaintainNamedOperations = fn(&mut TaskRegistry, bool);

/// Owns actor-local task membership and cancellation-generation bookkeeping.
///
/// Shared atomics let runtime workers report completion without borrowing this
/// registry. Its methods run on the actor and do not hold locks across user code.
pub(crate) struct TaskRegistry {
    /// Registered tasks remain present until the actor harvests their outcome.
    nodes: Assigned<TaskNode>,
    /// At most one reusable status cell. No ID, user data, or authority survives.
    spare: Option<Arc<TaskCompletion>>,
    /// User cancellation keys map to concurrent ordinary or named generations.
    cancellations: CancellationKeys,
    /// Starts with no named cleanup and clears after the last named record retires.
    maintain_named_operations: Option<MaintainNamedOperations>,
    /// Next never-reused task ID; overflow is a terminal exhaustion error.
    next_id: u64,
    /// Next never-reused generation ID, independent of cancellation key reuse.
    next_generation: u64,
    /// Next opaque cancellation identity used only by diagnostic snapshots.
    #[cfg(feature = "test-util")]
    next_cancellation_diagnostic_id: u64,
    /// Runtime and named-work release notifications wake this actor.
    control: Arc<ControlWake>,
}

impl TaskRegistry {
    /// Starts empty and allocates membership storage only when work arrives.
    pub(crate) fn new(control: Arc<ControlWake>) -> Self {
        Self {
            nodes: Assigned::default(),
            spare: None,
            cancellations: CancellationKeys::default(),
            maintain_named_operations: None,
            next_id: 0,
            next_generation: 0,
            #[cfg(feature = "test-util")]
            next_cancellation_diagnostic_id: 0,
            control,
        }
    }

    /// Starts an ordinary generation with one compiler holder.
    pub(crate) fn register_generation(
        &mut self,
        identity: CancellationIdentity,
    ) -> GenerationToken {
        self.register_generation_with_completion(identity, None)
    }

    /// Starts a named generation whose lifetime includes all captured causal work.
    pub(crate) fn register_named_generation(
        &mut self,
        identity: CancellationIdentity,
        completion: Arc<LineageState>,
    ) -> GenerationToken {
        self.maintain_named_operations = Some(Self::maintain_named);
        self.register_generation_with_completion(identity, Some(completion))
    }

    /// Registers one generation, retaining named completion only when supplied.
    ///
    /// # Panics
    ///
    /// Panics if the registry exhausts its monotone generation or diagnostic IDs.
    fn register_generation_with_completion(
        &mut self,
        identity: CancellationIdentity,
        completion: Option<Arc<LineageState>>,
    ) -> GenerationToken {
        let generation = self.next_generation;
        self.next_generation = self
            .next_generation
            .checked_add(1)
            .expect("cancellation generation space exhausted");
        let live = Arc::new(AtomicBool::new(true));
        let entry = self.cancellations.get_or_insert_with(&identity, || {
            #[cfg(feature = "test-util")]
            let diagnostic_id = {
                let diagnostic_id = self.next_cancellation_diagnostic_id;
                self.next_cancellation_diagnostic_id = self
                    .next_cancellation_diagnostic_id
                    .checked_add(1)
                    .expect("cancellation diagnostic ID space exhausted");
                diagnostic_id
            };
            CancellationEntry {
                #[cfg(feature = "test-util")]
                diagnostic_id,
                active: Assigned::default(),
            }
        });
        entry.active.insert(
            generation,
            GenerationRecord {
                live: Arc::clone(&live),
                tasks: TaskMembership::Inline(None),
                holders: 1,
                completion: completion.clone(),
            },
        );
        GenerationToken {
            identity,
            generation,
            live,
            completion,
        }
    }

    /// Revokes all current generations and returns newly cancelled actor task IDs.
    ///
    /// Runtime tasks must still exit before normal harvesting. Named records stay
    /// reachable until their work finishes; ordinary generations retire immediately.
    /// Returned actor IDs have no ordering guarantee.
    pub(crate) fn cancel_identity(&mut self, identity: &CancellationIdentity) -> CancelledTimers {
        let Some(mut entry) = self.cancellations.remove(identity) else {
            return CancelledTimers::Inline(None);
        };
        let mut actor_tasks = CancelledTimers::Inline(None);
        for record in entry.active.values() {
            record.live.store(false, Ordering::Release);
            if let Some(completion) = &record.completion {
                completion.cancel();
            }
            for task in record.tasks.iter() {
                if let Some(node) = self.nodes.get(task) {
                    match &node.authority {
                        TaskAuthority::Runtime => node.completion.abort(),
                        TaskAuthority::Actor => {
                            if node.completion.finish(TaskStatus::Cancelled) {
                                actor_tasks.push(*task);
                            }
                        }
                    }
                }
            }
        }
        entry.active.retain(|record| {
            record
                .completion
                .as_ref()
                .is_some_and(|completion| !completion.is_finished())
        });
        if !entry.active.is_empty() {
            self.cancellations.get_or_insert_with(identity, || entry);
        }
        actor_tasks
    }

    /// Counts unfinished generations for an identity produced by a named declaration.
    pub(crate) fn operation_status(&mut self, identity: &CancellationIdentity) -> OperationStatus {
        self.prune_operations();
        let active = self
            .cancellations
            .get(identity)
            .map_or(0, |entry| entry.active.len());
        OperationStatus::new(active)
    }

    /// Captures current named completions without retaining their work or later generations.
    pub(crate) fn capture_operation(&mut self, identity: &CancellationIdentity) -> OperationWait {
        self.prune_operations();
        let captured = self
            .cancellations
            .get(identity)
            .map_or_else(Vec::new, |entry| {
                entry
                    .active
                    .values()
                    .filter_map(|record| record.completion.clone())
                    .collect()
            });
        OperationWait::new(captured)
    }

    /// Removes finished named records without applying pending cancellation requests.
    pub(crate) fn prune_operations(&mut self) {
        self.maintain_operations(
            false,
            #[cfg(feature = "diagnostics")]
            &mut false,
        );
    }

    /// Runs named cleanup only if a named declaration has started work.
    fn maintain_operations(
        &mut self,
        cancel: bool,
        #[cfg(feature = "diagnostics")] cancellation_applied: &mut bool,
    ) {
        if let Some(maintain) = self.maintain_named_operations {
            maintain(
                self,
                cancel,
                #[cfg(feature = "diagnostics")]
                cancellation_applied,
            );
        }
    }

    /// Retires completed named records and applies pending cancellation.
    ///
    /// The actor calls this method after it registers all current reservations.
    fn maintain_named(
        &mut self,
        cancel: bool,
        #[cfg(feature = "diagnostics")] cancellation_applied: &mut bool,
    ) {
        let mut retained_named = false;
        let nodes = &self.nodes;
        self.cancellations.retain(|entry| {
            entry.active.retain(|record| {
                #[cfg(test)]
                OPERATION_RECORD_VISITS.with(|visits| visits.set(visits.get() + 1));
                let Some(completion) = &record.completion else {
                    return true;
                };
                if completion.is_finished() {
                    return false;
                }
                retained_named = true;
                if cancel && completion.is_cancelled() && record.live.swap(false, Ordering::AcqRel)
                {
                    // A retained causal command can keep this operation alive
                    // without any task nodes; the live transition is the fact.
                    #[cfg(feature = "diagnostics")]
                    {
                        *cancellation_applied = true;
                    };
                    for id in record.tasks.iter() {
                        // Control runs after task registration; harvesting detaches
                        // task IDs before control can run again.
                        let node = nodes.get(id).expect("control processes registered tasks");
                        match &node.authority {
                            TaskAuthority::Runtime => node.completion.abort(),
                            TaskAuthority::Actor => {
                                node.completion.finish(TaskStatus::Cancelled);
                            }
                        }
                    }
                }
                true
            });
            !entry.active.is_empty()
        });
        if !retained_named {
            self.maintain_named_operations = None;
        }
    }

    /// Looks up a key before checking its exact generation.
    fn generation_entry(&mut self, token: &GenerationToken) -> Option<&mut CancellationEntry> {
        self.cancellations.get_mut(&token.identity)
    }

    /// Adds a compiler-frame hold only if this exact generation remains registered.
    pub(crate) fn retain_generation(&mut self, token: &GenerationToken) {
        if let Some(record) = self
            .generation_entry(token)
            .and_then(|entry| entry.active.get_mut(&token.generation))
            .filter(|record| Arc::ptr_eq(&record.live, &token.live))
        {
            record.holders += 1;
        }
    }

    /// Releases a matching compiler hold and retires work-free ordinary generations.
    ///
    /// Revoked or foreign tokens are ignored. Matching holds must be balanced.
    pub(crate) fn release_generation(&mut self, token: &GenerationToken) {
        self.update_generation(token, |record| {
            debug_assert!(record.holders > 0, "generation hold must be balanced");
            record.holders -= 1;
            record.holders == 0 && record.tasks.is_empty()
        });
    }

    #[cfg(test)]
    pub(crate) fn prepare(
        &mut self,
        scope: ScopeToken,
        lineage: Arc<LineageState>,
        generations: &[GenerationToken],
    ) -> PreparedTask {
        self.prepare_with_operations(scope, lineage, generations, &OperationAncestry::default())
    }

    /// Reserves identity, memberships and leases before constructing task provenance.
    ///
    /// Registration must finish in the same actor phase, before processing control.
    ///
    /// # Panics
    ///
    /// Panics if the registry exhausts its monotone task IDs.
    pub(crate) fn prepare_with_operations(
        &mut self,
        scope: ScopeToken,
        lineage: Arc<LineageState>,
        generations: &[GenerationToken],
        ancestry: &OperationAncestry,
    ) -> PreparedTask {
        self.prepare_captured(
            scope,
            lineage,
            TaskGenerations::capture(generations),
            ancestry,
        )
    }

    /// Reserves one task from an already captured immutable generation list.
    ///
    /// Membership and liveness are sampled for each task, not for the batch.
    /// Registration must finish in the same actor phase, before processing control.
    ///
    /// # Panics
    ///
    /// Panics if the registry exhausts its monotone task IDs.
    pub(crate) fn prepare_captured(
        &mut self,
        scope: ScopeToken,
        lineage: Arc<LineageState>,
        generations: TaskGenerations,
        ancestry: &OperationAncestry,
    ) -> PreparedTask {
        let id = self.next_id;
        self.next_id = self
            .next_id
            .checked_add(1)
            .expect("task ID space exhausted");
        let completion = self
            .spare
            .take()
            .unwrap_or_else(|| TaskCompletion::new(Arc::clone(&self.control)));
        let work = lineage.into_work();
        for token in generations.as_slice() {
            if let Some(record) = self
                .generation_entry(token)
                .and_then(|entry| entry.active.get_mut(&token.generation))
                .filter(|record| Arc::ptr_eq(&record.live, &token.live))
            {
                record.tasks.insert(id);
            }
        }
        let cancelled = generations.as_slice().iter().any(|token| !token.is_live());
        PreparedTask {
            initial: None,
            id,
            scope,
            completion,
            cancelled,
            generations,
            work,
            ancestry: ancestry.clone(),
            operations: ancestry.retain_work(),
        }
    }

    /// Registers a shared future, omitting named metadata when ancestry is empty.
    pub(crate) fn register(
        &mut self,
        mut prepared: PreparedTask,
        future: impl Future<Output = ()> + Send + 'static,
    ) -> RuntimeFuture {
        let ancestry = prepared.operation_ancestry();
        if ancestry.is_empty() {
            let guard = self.register_runtime(prepared, ());
            Box::pin(track_completion(ManagedPoll::new(future, ()), guard))
        } else {
            let operations = prepared.take_operation_work();
            let guard = self.register_runtime(prepared, operations);
            Box::pin(track_completion(ManagedPoll::new(future, ancestry), guard))
        }
    }

    /// Constructs shared fallible routing after installing its node and unwind guard.
    ///
    /// The extra handle lets routing observe structural aborts within the final
    /// user poll, before the wrapper records completion. Ordinary shared effects
    /// use [`Self::register`] and do not acquire this additional handle.
    pub(crate) fn register_with_cancellation<Fut: Future<Output = ()> + Send + 'static>(
        &mut self,
        mut prepared: PreparedTask,
        make_future: impl FnOnce(Arc<TaskCompletion>) -> Fut,
    ) -> RuntimeFuture {
        let ancestry = prepared.operation_ancestry();
        if ancestry.is_empty() {
            let guard = self.register_runtime(prepared, ());
            let future = make_future(Arc::clone(&guard.completion));
            Box::pin(track_completion(ManagedPoll::new(future, ()), guard))
        } else {
            let operations = prepared.take_operation_work();
            let guard = self.register_runtime(prepared, operations);
            let future = make_future(Arc::clone(&guard.completion));
            Box::pin(track_completion(ManagedPoll::new(future, ancestry), guard))
        }
    }

    /// Constructs an owner-local future after installing its node and unwind guard.
    ///
    /// The borrowed signal lets fallible routing obtain an owned abort
    /// handle. Ordinary work ignores it and pays no extra reference-count pair.
    /// The factory runs now, not on first poll; its returned future cannot retain
    /// the signal borrow because it must be `'static`.
    #[cfg(feature = "local")]
    #[expect(
        clippy::inline_always,
        reason = "measured local task registration adds stack copies through an outlined wrapper"
    )]
    #[inline(always)]
    pub(crate) fn register_local<Fut: Future<Output = ()> + 'static>(
        &mut self,
        mut prepared: PreparedTask,
        make_future: impl FnOnce(&Arc<TaskCompletion>) -> Fut,
    ) -> std::pin::Pin<Box<dyn Future<Output = ()>>> {
        let ancestry = prepared.operation_ancestry();
        if ancestry.is_empty() {
            let guard = self.register_runtime(prepared, ());
            let future = make_future(&guard.completion);
            Box::pin(track_completion(ManagedPoll::new(future, ()), guard))
        } else {
            let operations = prepared.take_operation_work();
            let guard = self.register_runtime(prepared, operations);
            let future = make_future(&guard.completion);
            Box::pin(track_completion(ManagedPoll::new(future, ancestry), guard))
        }
    }

    /// Installs runtime authority and transfers prepared ownership into its node.
    ///
    /// Bookkeeping is shared across concrete future types. The returned guard
    /// covers factory unwinding before a runtime wrapper can take ownership.
    fn register_runtime<W>(&mut self, prepared: PreparedTask, operations: W) -> CompletionGuard<W> {
        let PreparedTask {
            id,
            scope,
            completion,
            cancelled,
            generations,
            work,
            ..
        } = prepared;
        // Preserve the generation decision made during preparation.
        if cancelled {
            completion.abort();
        }
        let mut guard = CompletionGuard::new(Arc::clone(&completion), operations);
        guard.initial = prepared.initial;
        self.nodes.insert(
            id,
            TaskNode {
                scope,
                completion,
                authority: TaskAuthority::Runtime,
                generations,
                work,
            },
        );
        guard
    }

    /// Registers actor-owned work without a runtime poller.
    ///
    /// The caller first transfers named leases to its timer payload, then checks
    /// provenance liveness before installing that payload or completing cancellation.
    pub(crate) fn register_actor(&mut self, prepared: PreparedTask) -> TaskId {
        let PreparedTask {
            id,
            scope,
            completion,
            generations,
            work,
            ..
        } = prepared;
        self.nodes.insert(
            id,
            TaskNode {
                scope,
                completion,
                authority: TaskAuthority::Actor,
                generations,
                work,
            },
        );
        id
    }

    /// Publishes the terminal state of a registered actor-owned task once.
    ///
    /// # Panics
    ///
    /// Panics if the task is absent. Debug builds also reject running status or
    /// runtime-owned authority: those indicate an invalid actor phase transition.
    pub(crate) fn complete_actor(&self, task: TaskId, status: TaskStatus) {
        debug_assert!(status != TaskStatus::Running, "terminal status required");
        let node = self.nodes.get(&task).expect("actor task must exist");
        debug_assert!(
            matches!(node.authority, TaskAuthority::Actor),
            "only actor tasks complete synchronously"
        );
        node.completion.finish(status);
    }

    /// Borrows the task's scope and status only when its timer fires.
    ///
    /// The actor never reuses an ID. A timer detached before a scope change
    /// therefore cannot acquire authority from a replacement task.
    pub(crate) fn timer_authority(
        &self,
        task: TaskId,
    ) -> Option<(ScopeToken, &Arc<TaskCompletion>)> {
        let node = self.nodes.get(&task)?;
        node.completion
            .is_running()
            .then_some((node.scope, &node.completion))
    }

    /// Checks both registry membership and the still-running completion signal.
    pub(crate) fn task_is_running(&self, task: TaskId) -> bool {
        self.nodes
            .get(&task)
            .is_some_and(|node| node.completion.is_running())
    }

    /// Named operations can still need cleanup after their last task exits.
    pub(crate) fn needs_control(&self) -> bool {
        !self.nodes.is_empty() || self.maintain_named_operations.is_some()
    }

    /// Applies causal cancellation and harvests acknowledged terminal tasks.
    ///
    /// # Panics
    ///
    /// A runtime panic aborts actor processing rather than continuing with
    /// potentially inconsistent user state.
    pub(crate) fn process_control(&mut self) -> ControlResult {
        #[cfg(feature = "diagnostics")]
        let mut cancellation_applied = false;
        self.maintain_operations(
            true,
            #[cfg(feature = "diagnostics")]
            &mut cancellation_applied,
        );
        let mut finished = None;
        let single = self.nodes.len() == 1;
        for (id, node) in self.nodes.iter() {
            if node.work.lineage().is_cancelled() {
                match &node.authority {
                    TaskAuthority::Runtime => {
                        #[cfg(feature = "diagnostics")]
                        {
                            cancellation_applied |= !node.completion.is_aborted();
                        };
                        node.completion.abort();
                    }
                    TaskAuthority::Actor => {
                        let applied = node.completion.finish(TaskStatus::Cancelled);
                        #[cfg(feature = "diagnostics")]
                        {
                            cancellation_applied |= applied;
                        }
                        #[cfg(not(feature = "diagnostics"))]
                        let _ = applied;
                    }
                }
            }
            // With no siblings, cancellation has reached the whole roster.
            // Inspect this task now instead of walking the table a second time.
            if single && node.completion.status() != TaskStatus::Running {
                finished = Some(*id);
            }
        }

        let terminal = if single {
            let mut tasks = TerminalTasks::Inline(None);
            if let Some(id) = finished {
                drop(self.harvest_terminal(id, &mut tasks));
            }
            tasks
        } else {
            self.harvest_terminals()
        };
        ControlResult {
            terminal,
            #[cfg(feature = "diagnostics")]
            cancellation_applied,
        }
    }

    /// Removes terminal nodes in ID order, keeping the empty and singleton paths inline.
    fn harvest_terminals(&mut self) -> TerminalTasks {
        let mut terminal = self.nodes.iter().filter_map(|(id, node)| {
            (node.completion.status() != TaskStatus::Running).then_some(*id)
        });
        let Some(first) = terminal.next() else {
            return TerminalTasks::Inline(None);
        };
        let Some(second) = terminal.next() else {
            drop(terminal);
            // The iterator has scanned the whole map; keep its only result inline.
            let mut completed = TerminalTasks::Inline(None);
            drop(self.harvest_terminal(first, &mut completed));
            return completed;
        };
        let Some(third) = terminal.next() else {
            drop(terminal);
            // Keep a pair on the stack; only the returned records need a buffer.
            let mut ids = [first, second];
            ids.sort_unstable();
            let mut completed = TerminalTasks::Batch(Vec::with_capacity(2));
            for id in ids {
                drop(self.harvest_terminal(id, &mut completed));
            }
            return completed;
        };
        let mut terminal: Vec<_> = [first, second, third].into_iter().chain(terminal).collect();
        terminal.sort_unstable();
        let mut completed = TerminalTasks::Batch(Vec::with_capacity(terminal.len()));
        // Release causal work in task order. Free the actor's private status
        // cells together afterwards, so the last waiter need not wait for
        // every deallocation. Collecting can reuse the sorted ID buffer.
        let retired: Vec<_> = terminal
            .into_iter()
            .filter_map(|id| self.harvest_terminal(id, &mut completed))
            .collect();
        drop(retired);
        completed
    }

    /// Resolves final cancellation and records the outcome before releasing causal work.
    ///
    /// The ID must come from this actor's terminal scan. A panicked runtime cancels
    /// its lineage and propagates a fatal actor panic instead of returning an outcome.
    fn harvest_terminal(
        &mut self,
        id: TaskId,
        completed: &mut TerminalTasks,
    ) -> Option<Arc<TaskCompletion>> {
        let node = self.nodes.remove(&id).expect("terminal task must exist");
        // Abort can race with an inner future returning Ready. Cancellation
        // wins until the actor harvests completion, but still waits for exit.
        let status = match (&node.authority, node.completion.status()) {
            (TaskAuthority::Runtime, TaskStatus::Completed) if node.completion.is_aborted() => {
                TaskStatus::Cancelled
            }
            (_, status) => status,
        };
        if matches!(status, TaskStatus::Panicked | TaskStatus::RuntimeDropped) {
            node.work.lineage().cancel();
        }
        assert_ne!(status, TaskStatus::Panicked, "effect task panicked");
        for token in node.generations.as_slice() {
            self.detach_task(token, id);
        }
        completed.push(TerminalTask { id, status });

        if self.spare.is_none() {
            let mut completion = node.completion;
            // A stale command holds a weak reference. Even one such reference
            // must prevent reuse: its next upgrade must never see a new task.
            if let Some(cell) = Arc::get_mut(&mut completion) {
                cell.status = AtomicCell::new(TaskStatus::Running);
                if let TaskAuthority::Runtime = node.authority {
                    // Never let a later cancellation wake a previous poller.
                    cell.poller = WakerSlot::default();
                    cell.aborted = AbortFlag::new(false);
                }
                self.spare = Some(completion);
            }
        } else if matches!(node.authority, TaskAuthority::Actor) {
            // Runtime cells can own a user waker. A weak reference to an
            // actor cell must still expire before we release its work.
            let mut completion = node.completion;
            Arc::get_mut(&mut completion)?;
            return Some(completion);
        }
        None
    }

    /// Cancels work in departed scopes and identifies any timer payloads to remove.
    ///
    /// A terminal task can remain registered until the actor harvests it.
    /// Its completion is final, but the queue can still own its payload.
    pub(crate) fn cancel_scopes(
        &mut self,
        transitions: &ScopeTransitionBatch,
        has_timers: bool,
    ) -> Vec<TaskId> {
        let mut actor_tasks = Vec::new();
        for (id, node) in self.nodes.iter() {
            if !transitions.contains(node.scope) {
                continue;
            }
            match &node.authority {
                TaskAuthority::Runtime => node.completion.abort(),
                TaskAuthority::Actor => {
                    node.completion.finish(TaskStatus::Cancelled);
                    if has_timers {
                        actor_tasks.push(*id);
                    }
                }
            }
        }
        actor_tasks.sort_unstable();
        actor_tasks
    }

    /// Revokes all authority during actor teardown without waiting for runtime exit.
    ///
    /// Runtime guards and timer payloads retain their named operation leases.
    /// Dropping a registry node ends its lineage lease, not necessarily the payload's lifetime.
    pub(crate) fn invalidate_all(&mut self) {
        for (_, node) in self.nodes.iter() {
            node.work.lineage().cancel();
            node.completion.finish(TaskStatus::Cancelled);
            if let TaskAuthority::Runtime = &node.authority {
                node.completion.abort();
            }
        }
        for entry in self.cancellations.values() {
            for record in entry.active.values() {
                record.live.store(false, Ordering::Release);
            }
        }
    }

    /// Reports retained task IDs and nonempty generation backing identities.
    #[cfg(all(test, feature = "allocation-measurement"))]
    pub(crate) fn generation_snapshot_backings(&self) -> Vec<(TaskId, Option<usize>)> {
        let mut backings: Vec<_> = self
            .nodes
            .iter()
            .map(|(id, node)| {
                let backing = node
                    .generations
                    .0
                    .as_ref()
                    .map(|generations| generations.slice.as_ptr().addr());
                (*id, backing)
            })
            .collect();
        backings.sort_unstable_by_key(|(id, _)| *id);
        backings
    }

    /// Lists actual generation memberships independently of retained task nodes.
    #[cfg(all(test, feature = "allocation-measurement"))]
    pub(crate) fn generation_membership_task_ids(&self) -> Vec<TaskId> {
        let mut ids: Vec<_> = self
            .cancellations
            .values()
            .flat_map(|entry| entry.active.values())
            .flat_map(|record| record.tasks.iter().copied())
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Lists still-running tasks deterministically without exposing node storage.
    #[cfg(feature = "test-util")]
    pub(crate) fn live_task_ids(&self) -> Vec<TaskId> {
        let mut ids: Vec<_> = self
            .nodes
            .iter()
            .filter_map(|(id, node)| node.completion.is_running().then_some(*id))
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Counts identities, including named records retained until their work finishes.
    #[cfg(feature = "test-util")]
    pub(crate) fn cancellation_count(&self) -> usize {
        self.cancellations.len()
    }

    /// Returns opaque identity metadata without invoking user key formatting.
    #[cfg(feature = "test-util")]
    pub(crate) fn cancellation_identities(
        &self,
    ) -> Vec<crate::testing::CancellationIdentitySnapshot> {
        let mut identities: Vec<_> = self
            .cancellations
            .iter()
            .map(
                |(identity, entry)| crate::testing::CancellationIdentitySnapshot {
                    diagnostic_id: entry.diagnostic_id,
                    scope_id: identity.scope_id(),
                    type_name: identity.type_name(),
                },
            )
            .collect();
        identities.sort_unstable_by_key(|identity| identity.diagnostic_id);
        identities
    }

    /// Removes a harvested membership and retires an unheld ordinary generation.
    fn detach_task(&mut self, token: &GenerationToken, task: u64) {
        self.update_generation(token, |record| {
            record.tasks.remove(task);
            record.tasks.is_empty() && record.holders == 0
        });
    }

    /// Mutates one exact generation and removes its entry only when lifetime rules permit.
    ///
    /// Keeping the outer entry borrowed avoids a second user-key equality check
    /// during generation retirement. Named completion overrides ordinary holder counts.
    fn update_generation(
        &mut self,
        token: &GenerationToken,
        update: impl FnOnce(&mut GenerationRecord) -> bool,
    ) {
        self.cancellations.remove_if(&token.identity, |entry| {
            let Some(record) = entry
                .active
                .get_mut(&token.generation)
                .filter(|record| Arc::ptr_eq(&record.live, &token.live))
            else {
                return false;
            };
            let removable = update(record);
            if !record
                .completion
                .as_ref()
                .map_or(removable, |completion| completion.is_finished())
            {
                return false;
            }
            // Keep the matched outer entry borrowed through generation retirement.
            record.live.store(false, Ordering::Release);
            entry.active.remove(&token.generation);
            entry.active.is_empty()
        });
    }
}

impl fmt::Debug for TaskRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskRegistry")
            .field("tasks", &self.nodes.len())
            .field("cancellation_identities", &self.cancellations.len())
            .finish_non_exhaustive()
    }
}

impl Drop for TaskRegistry {
    fn drop(&mut self) {
        self.invalidate_all();
    }
}

#[cfg(all(test, loom))]
ordinary_test_items! {
mod control_wake_tests {
    use super::{AbortFlag, Arc, CompletionGuard, ControlWake, Ordering, TaskCompletion, TaskStatus};
    use std::task::{Context, Wake, Waker};

    struct Probe(AbortFlag);

    impl Wake for Probe {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }

    /// A pending future supplies no wake of its own. Abort must make progress
    /// even when it races the first poll and the runtime's waker registration.
    #[test]
    fn abort_cannot_strand_a_pending_runtime_task() {
        loom::model(|| {
            let signal = TaskCompletion::new(ControlWake::new());
            let abort = Arc::clone(&signal);
            let guard = CompletionGuard::new(Arc::clone(&signal), ());
            let mut task = std::pin::pin!(super::track_completion(std::future::pending(), guard));
            let probe = Arc::new(Probe(AbortFlag::new(false)));
            let waker = Waker::from(Arc::clone(&probe));
            let mut cx = Context::from_waker(&waker);
            let producer = loom::thread::spawn(move || abort.abort());
            let pending = task.as_mut().poll(&mut cx).is_pending();
            producer.join().expect("abort completes");
            if pending {
                assert!(probe.0.load(Ordering::Acquire));
                assert!(task.as_mut().poll(&mut cx).is_ready());
            }
            assert_eq!(signal.status(), TaskStatus::Cancelled);
        });
    }
}
}

#[cfg(test)]
ordinary_test_items! {
mod tests {
    use std::marker::PhantomPinned;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::task::{Context, Poll, Waker};

    use super::{TaskGenerations, TaskRegistry, TaskStatus};
    use crate::effect::{CancellationIdentity, UnscopedCancellationIdentity};
    use crate::effect::lineage::{ControlWake, LineageState};
    use crate::effect::operation::OperationAncestry;
    use crate::store::scope::{ScopeIdentity, ScopeRegistry, ScopeSlot, ScopeTransitionBatch};

    /// Preserves set semantics and table capacity through spill, removal and refill.
    #[test]
    fn task_membership_spills_only_for_distinct_tasks_and_keeps_capacity() {
        let mut tasks = super::TaskMembership::Inline(None);
        assert!(tasks.is_empty());
        assert!(!tasks.remove(0));
        assert!(tasks.insert(0));
        assert!(!tasks.insert(0));
        assert!(!tasks.remove(1));
        assert_eq!(tasks.iter().copied().collect::<Vec<_>>(), [0]);
        assert!(matches!(tasks, super::TaskMembership::Inline(Some(0))));
        assert!(tasks.remove(0));
        assert!(tasks.is_empty());
        assert!(tasks.insert(7));
        assert!(tasks.insert(9));
        assert!(!tasks.insert(7));
        let super::TaskMembership::Table(table) = &tasks else {
            panic!("distinct second task must spill");
        };
        let capacity = table.capacity();
        let mut actual: Vec<_> = tasks.iter().copied().collect();
        actual.sort_unstable();
        assert_eq!(actual, [7, 9]);
        assert!(!tasks.remove(11));
        assert!(tasks.remove(7));
        assert!(tasks.remove(9));
        assert!(tasks.is_empty());
        let super::TaskMembership::Table(table) = &tasks else {
            panic!("empty membership must retain the spilled table");
        };
        assert_eq!(table.capacity(), capacity);
        assert!(tasks.insert(11));
        let super::TaskMembership::Table(table) = &tasks else {
            panic!("refilling must retain the spilled table");
        };
        assert_eq!(table.capacity(), capacity);
        assert_eq!(tasks.iter().copied().collect::<Vec<_>>(), [11]);
    }

    /// Prevents singleton savings from enlarging generation buckets or task nodes.
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn task_membership_preserves_standard_table_record_and_node_sizes() {
        assert_eq!(
            std::mem::size_of::<super::TaskMembership>(),
            std::mem::size_of::<std::collections::HashSet<super::TaskId>>()
        );
        assert_eq!(std::mem::align_of::<super::TaskMembership>(), 8);
        // Measured standard-table baseline before the singleton representation.
        assert_eq!(std::mem::size_of::<super::GenerationRecord>(), 72);
        assert_eq!(std::mem::size_of::<super::TaskNode>(), 40);
    }

    /// Keeps shared metadata compact without merging it with task authority.
    #[test]
    fn shared_metadata_snapshots_fit_one_word() {
        let word = std::mem::size_of::<usize>();
        assert_eq!(std::mem::size_of::<TaskGenerations>(), word);
        assert_eq!(std::mem::size_of::<OperationAncestry>(), word);
    }

    /// Drops every retained key in order when the final shared owner unwinds.
    #[test]
    fn shared_generation_final_owner_unwind_drops_remaining_keys() {
        /// Gives the first key one observable destructor panic.
        struct Key {
            id: usize,
            drops: Arc<std::sync::Mutex<Vec<usize>>>,
        }

        impl std::hash::Hash for Key {
            fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                self.id.hash(state);
            }
        }

        impl PartialEq for Key {
            fn eq(&self, other: &Self) -> bool {
                self.id == other.id
            }
        }

        impl Eq for Key {}

        impl Drop for Key {
            fn drop(&mut self) {
                self.drops.lock().unwrap().push(self.id);
                assert_ne!(self.id, 0, "intentional generation-key drop panic");
            }
        }

        let drops = Arc::new(std::sync::Mutex::new(Vec::with_capacity(3)));
        let (_lifecycle, scopes) = ScopeRegistry::for_test();
        let generations: Vec<_> = (0..3)
            .map(|id| super::GenerationToken {
                identity: UnscopedCancellationIdentity::new(Key {
                    id,
                    drops: Arc::clone(&drops),
                })
                .in_scope(scopes.root()),
                generation: id as u64,
                live: Arc::new(AtomicBool::new(true)),
                completion: None,
            })
            .collect();
        let snapshot = TaskGenerations::capture(&generations);
        let retained = snapshot.clone();
        drop(generations);
        drop(snapshot);
        assert!(drops.lock().unwrap().is_empty());

        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(retained)));
        assert!(panic.is_err());
        assert_eq!(*drops.lock().unwrap(), [0, 1, 2]);
    }

    #[test]
    fn completion_preserves_each_terminal_status_and_notifies_once() {
        let terminal = [
            TaskStatus::Completed,
            TaskStatus::Cancelled,
            TaskStatus::Panicked,
            TaskStatus::RuntimeDropped,
        ];
        for first in terminal {
            let control = ControlWake::new();
            let completion = super::TaskCompletion::new(Arc::clone(&control));
            assert!(completion.is_running());
            assert_eq!(completion.status(), TaskStatus::Running);
            let epoch = control.epoch();

            assert!(completion.finish(first));
            assert!(!completion.is_running());
            assert_eq!(completion.status(), first);
            assert_eq!(control.epoch(), epoch + 1);
            for later in terminal {
                assert!(!completion.finish(later));
                assert_eq!(completion.status(), first);
                assert_eq!(control.epoch(), epoch + 1);
            }
        }
    }

    #[test]
    fn concurrent_terminal_signals_keep_one_winner_and_one_notification() {
        let control = ControlWake::new();
        let completion = super::TaskCompletion::new(Arc::clone(&control));
        let terminal = [
            TaskStatus::Completed,
            TaskStatus::Cancelled,
            TaskStatus::Panicked,
            TaskStatus::RuntimeDropped,
        ];
        let barrier = Barrier::new(terminal.len());
        let epoch = control.epoch();
        let winners = std::thread::scope(|threads| {
            let workers: Vec<_> = terminal.into_iter().map(|status| {
                let completion = &completion;
                let barrier = &barrier;
                threads.spawn(move || {
                    barrier.wait();
                    completion.finish(status).then_some(status)
                })
            }).collect();
            workers.into_iter()
                .filter_map(|worker| worker.join().expect("terminal publisher"))
                .collect::<Vec<_>>()
        });
        assert_eq!(winners.len(), 1);
        assert_eq!(completion.status(), winners[0]);
        assert!(!completion.is_running());
        assert_eq!(control.epoch(), epoch + 1);
    }

    /// Teardown can win while the runtime is polling the last sibling.
    #[test]
    fn teardown_during_the_first_poll_cannot_publish_a_second_outcome() {
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let scope = ScopeRegistry::for_test().1.root();
        let lineage = LineageState::new(Arc::downgrade(&control));
        let mut prepared = registry.prepare(scope, Arc::clone(&lineage), &[]);
        prepared.initial = Some(Arc::new(AtomicBool::new(false)));
        let guard = registry.register_runtime(prepared, ());
        lineage.finish_registration();
        let mut cancelled_at = None;
        let result = {
            let mut task = std::pin::pin!(super::track_completion(async {
                registry.invalidate_all();
                cancelled_at = Some(control.epoch());
            }, guard));
            task.as_mut().poll(&mut Context::from_waker(Waker::noop()))
        };
        assert_eq!(result, Poll::Ready(()));
        assert_eq!(cancelled_at, Some(control.epoch()), "completion sent another wake");
        assert_eq!(registry.process_control().terminal[0].status, TaskStatus::Cancelled);
        assert!(lineage.is_cancelled());
        assert!(lineage.is_finished());
    }

    /// No one can wake a newly parked future if abort ran inside its first poll.
    #[test]
    fn abort_during_pending_poll_does_not_require_another_wake() {
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let scope = ScopeRegistry::for_test().1.root();
        let lineage = LineageState::new(Arc::downgrade(&control));
        let prepared = registry.prepare(scope, Arc::clone(&lineage), &[]);
        let mut task = registry.register_with_cancellation(prepared, |signal| {
            std::future::poll_fn(move |_| {
                signal.abort();
                Poll::Pending
            })
        });
        lineage.finish_registration();
        assert_eq!(task.as_mut().poll(&mut Context::from_waker(Waker::noop())), Poll::Ready(()));
        assert!(!lineage.is_finished());
        assert_eq!(registry.process_control().terminal[0].status, TaskStatus::Cancelled);
        assert!(lineage.is_finished());
    }

    /// A reused signal cannot cancel a new task or wake the previous runtime.
    #[test]
    fn runtime_reuse_clears_abort_and_releases_the_old_waker() {
        struct WakeCount(AtomicUsize);

        impl std::task::Wake for WakeCount {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        for cancel in [false, true] {
            let control = ControlWake::new();
            let mut registry = TaskRegistry::new(Arc::clone(&control));
            let scope = ScopeRegistry::for_test().1.root();
            let lineage = LineageState::new(Arc::downgrade(&control));
            let prepared = registry.prepare(scope, Arc::clone(&lineage), &[]);
            let address = Arc::as_ptr(&prepared.completion);
            let first_id = prepared.id();
            let mut ready = false;
            let mut first = registry.register(prepared, std::future::poll_fn(move |_| {
                if std::mem::replace(&mut ready, true) {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }));

            let probe = Arc::new(WakeCount(AtomicUsize::new(0)));
            let waker = Waker::from(Arc::clone(&probe));
            let mut cx = Context::from_waker(&waker);
            assert!(first.as_mut().poll(&mut cx).is_pending());
            if cancel {
                registry.nodes[&first_id].completion.abort();
            }
            assert!(first.as_mut().poll(&mut cx).is_ready());
            let expected = if cancel { TaskStatus::Cancelled } else { TaskStatus::Completed };
            assert_eq!(registry.process_control().terminal[0].status, expected);
            drop(waker);
            assert_eq!(Arc::strong_count(&probe), 1);

            let next = registry.prepare(scope, Arc::clone(&lineage), &[]);
            assert_eq!(Arc::as_ptr(&next.completion), address);
            let next_id = next.id();
            let mut second = registry.register(next, std::future::pending());
            lineage.finish_registration();
            let mut cx = Context::from_waker(Waker::noop());
            assert!(second.as_mut().poll(&mut cx).is_pending());
            registry.nodes[&next_id].completion.abort();
            assert_eq!(probe.0.load(Ordering::Relaxed), usize::from(cancel));
            assert!(second.as_mut().poll(&mut cx).is_ready());
            assert_eq!(registry.process_control().terminal[0].status, TaskStatus::Cancelled);
            assert!(lineage.is_finished());
        }
    }

    /// A completion callback must not recover a retired task during a batch.
    #[test]
    fn timer_authority_expires_before_the_last_completion_callback() {
        /// Checks a stale sender at the exact point a waiter can resume.
        struct CheckOnWake {
            /// The second timer has no remaining work.
            retired: std::sync::Weak<super::TaskCompletion>,
            /// Distinguishes a valid wake from a missing callback.
            observed: AtomicBool,
        }

        impl std::task::Wake for CheckOnWake {
            fn wake(self: Arc<Self>) {
                assert!(self.retired.upgrade().is_none(), "retired timer still reachable");
                self.observed.store(true, Ordering::Release);
            }
        }

        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let lineage = LineageState::new(Arc::downgrade(&control));
        let scope = ScopeRegistry::for_test().1.root();
        let [first, second, last] = std::array::from_fn(|_| {
            registry.prepare(scope, Arc::clone(&lineage), &[])
        });
        let probe = Arc::new(CheckOnWake {
            retired: second.sender_token(),
            observed: AtomicBool::new(false),
        });
        for prepared in [first, second, last] {
            registry.register_actor(prepared);
        }
        lineage.finish_registration();
        let waker = Waker::from(Arc::clone(&probe));
        let mut finish = std::pin::pin!(lineage.finish());
        assert!(finish.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());

        lineage.cancel();
        assert_eq!(registry.process_control().terminal.len(), 3);
        assert!(probe.observed.load(Ordering::Acquire));
        assert!(lineage.is_finished());
    }

    #[test]
    fn only_an_unshared_cell_can_track_a_different_task() {
        for (keep_sender, keep_reader) in [(false, false), (true, false), (false, true), (true, true)] {
            let control = ControlWake::new();
            let mut registry = TaskRegistry::new(Arc::clone(&control));
            let lineage = LineageState::new(Arc::downgrade(&control));
            let scope = ScopeRegistry::for_test().1.root();
            let first = registry.prepare(scope, Arc::clone(&lineage), &[]);
            let address = Arc::as_ptr(&first.completion);
            let sender = keep_sender.then(|| first.sender_token());
            let reader = keep_reader.then(|| Arc::clone(&first.completion));

            let id = registry.register_actor(first);
            registry.complete_actor(id, TaskStatus::Completed);
            assert_eq!(registry.process_control().terminal.len(), 1);
            let unique = !keep_sender && !keep_reader;
            assert_eq!(registry.spare.is_some(), unique);
            let next = registry.prepare(scope, Arc::clone(&lineage), &[]);
            assert!(registry.spare.is_none());
            assert_ne!(next.id(), id);
            assert!(next.completion.is_running());
            assert_eq!(Arc::as_ptr(&next.completion) == address, unique);
            if let Some(sender) = sender {
                assert_eq!(sender.upgrade().is_some(), keep_reader);
                assert!(!sender.upgrade().is_some_and(|old| old.is_running()));
            }
            if let Some(reader) = reader {
                assert_eq!(reader.status(), TaskStatus::Completed);
            }

            let id = registry.register_actor(next);
            lineage.finish_registration();
            registry.complete_actor(id, TaskStatus::Cancelled);
            assert_eq!(registry.process_control().terminal[0].status, TaskStatus::Cancelled);
            assert!(lineage.is_finished());
        }
    }

    #[test]
    fn actor_task_keeps_one_lineage_owner_until_harvest() {
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let lineage = LineageState::new(Arc::downgrade(&control));
        let scope = ScopeRegistry::for_test().1.root();
        let prepared = registry.prepare(scope, Arc::clone(&lineage), &[]);
        assert_eq!(Arc::strong_count(&lineage), 2, "prepared lineage owners");

        let id = registry.register_actor(prepared);
        assert_eq!(Arc::strong_count(&lineage), 2, "registered lineage owners");
        lineage.finish_registration();
        assert!(!lineage.is_finished());

        lineage.cancel();
        let terminal = registry.process_control().terminal;
        assert_eq!(terminal.len(), 1);
        assert_eq!(terminal[0].id, id);
        assert_eq!(terminal[0].status, TaskStatus::Cancelled);
        assert!(lineage.is_finished());
        assert_eq!(Arc::strong_count(&lineage), 1);
    }

    #[test]
    fn unnamed_ready_registration_does_not_store_named_operation_metadata() {
        for route in [
            0,
            1,
            #[cfg(feature = "local")]
            2,
        ] {
            let control = ControlWake::new();
            let mut registry = TaskRegistry::new(Arc::clone(&control));
            let lineage = LineageState::new(Arc::downgrade(&control));
            let prepared = registry.prepare(ScopeRegistry::for_test().1.root(), Arc::clone(&lineage), &[]);
            let completion = prepared.sender_token().upgrade().unwrap();
            let mut future: Pin<Box<dyn Future<Output = ()>>> = match route {
                0 => registry.register(prepared, std::future::ready(())),
                #[cfg(feature = "local")]
                2 => registry.register_local(prepared, |_| std::future::ready(())),
                _ => registry.register_with_cancellation(prepared, |_| std::future::ready(())),
            };
            // The four-word budget covers abort/completion ownership and
            // terminal state. Empty named-operation metadata must not add storage.
            let bytes = std::mem::size_of_val(future.as_ref().get_ref());
            assert!(bytes <= 4 * std::mem::size_of::<usize>(), "route {route} stores {bytes} bytes");
            lineage.finish_registration();
            assert_eq!(future.as_mut().poll(&mut Context::from_waker(Waker::noop())), Poll::Ready(()));
            assert_eq!(completion.status(), TaskStatus::Completed);
            assert_eq!(registry.process_control().terminal.len(), 1);
            assert!(lineage.is_finished());
        }
    }

    #[test]
    fn unnamed_registration_masks_named_outer_and_restores_self_wait() {
        use crate::effect::operation::{ManagedPoll, OperationAncestry, OperationWait, SelfWait};

        for route in [
            0,
            1,
            #[cfg(feature = "local")]
            2,
        ] {
            let control = ControlWake::new();
            let mut registry = TaskRegistry::new(Arc::clone(&control));
            let lineage = LineageState::new(Arc::downgrade(&control));
            let operation = LineageState::new(Arc::downgrade(&control));
            let prepared = registry.prepare(ScopeRegistry::for_test().1.root(), Arc::clone(&lineage), &[]);
            let inner_operation = Arc::clone(&operation);
            let future = std::future::poll_fn(move |cx| {
                let mut wait = OperationWait::new(vec![Arc::clone(&inner_operation)]);
                assert!(Pin::new(&mut wait).poll(cx).is_pending());
                Poll::Ready(())
            });
            let local_polls = std::rc::Rc::new(std::cell::Cell::new(0));
            let mut inner: Pin<Box<dyn Future<Output = ()>>> = match route {
                0 => registry.register(prepared, future),
                #[cfg(feature = "local")]
                2 => {
                    let local_polls = std::rc::Rc::clone(&local_polls);
                    registry.register_local(prepared, |_| async move {
                        local_polls.set(local_polls.get() + 1);
                        future.await;
                    })
                }
                _ => registry.register_with_cancellation(prepared, |_| future),
            };
            let ancestry = OperationAncestry::default().with_generation(Arc::clone(&operation));
            let outer_operation = Arc::clone(&operation);
            let mut outer = Box::pin(ManagedPoll::new(std::future::poll_fn(move |cx| {
                assert_eq!(inner.as_mut().poll(cx), Poll::Ready(()));
                let mut wait = OperationWait::new(vec![Arc::clone(&outer_operation)]);
                assert_eq!(Pin::new(&mut wait).poll(cx), Poll::Ready(Err(SelfWait)));
                Poll::Ready(())
            }), ancestry));
            lineage.finish_registration();
            assert_eq!(outer.as_mut().poll(&mut Context::from_waker(Waker::noop())), Poll::Ready(()));
            assert_eq!(local_polls.get(), usize::from(route == 2));
            let mut external = OperationWait::new(vec![Arc::clone(&operation)]);
            assert!(Pin::new(&mut external).poll(&mut Context::from_waker(Waker::noop())).is_pending());
            operation.finish_registration();
            assert_eq!(registry.process_control().terminal.len(), 1);
            assert!(lineage.is_finished());
        }
    }

    #[test]
    #[cfg_attr(
        not(feature = "local"),
        expect(
            clippy::single_element_loop,
            reason = "The feature-gated scenario table retains only shared registration without Local"
        )
    )]
    fn unnamed_registration_factory_unwind_releases_payload_before_completion() {
        struct Payload {
            completion: Arc<super::TaskCompletion>,
            observed_running: Arc<AtomicBool>,
            drops: Arc<AtomicUsize>,
        }

        impl Drop for Payload {
            fn drop(&mut self) {
                self.observed_running.store(self.completion.is_running(), Ordering::Relaxed);
                self.drops.fetch_add(1, Ordering::Relaxed);
            }
        }

        for local in [
            false,
            #[cfg(feature = "local")]
            true,
        ] {
            let control = ControlWake::new();
            let mut registry = TaskRegistry::new(Arc::clone(&control));
            let lineage = LineageState::new(Arc::downgrade(&control));
            let prepared = registry.prepare(ScopeRegistry::for_test().1.root(), Arc::clone(&lineage), &[]);
            let completion = prepared.sender_token().upgrade().unwrap();
            let drops = Arc::new(AtomicUsize::new(0));
            let observed_running = Arc::new(AtomicBool::new(false));
            let payload = Payload {
                completion: Arc::clone(&completion),
                observed_running: Arc::clone(&observed_running),
                drops: Arc::clone(&drops),
            };
            lineage.finish_registration();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let factory = move || -> std::future::Ready<()> {
                    let _payload = payload;
                    panic!("intentional unnamed factory panic");
                };
                match local {
                    #[cfg(feature = "local")]
                    true => drop(registry.register_local(prepared, |_| factory())),
                    _ => drop(registry.register_with_cancellation(prepared, |_| factory())),
                }
            }));
            assert!(result.is_err());
            assert!(observed_running.load(Ordering::Relaxed));
            assert_eq!(drops.load(Ordering::Relaxed), 1);
            assert_eq!(completion.status(), TaskStatus::Panicked);
            assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                registry.process_control();
            })).is_err());
            assert!(lineage.is_cancelled());
            assert!(lineage.is_finished());
        }
    }

    #[test]
    fn unnamed_control_does_not_visit_cancellation_records_for_named_maintenance() {
        let mut registry = TaskRegistry::new(ControlWake::new());
        let (_scope_lifecycle, scopes) = ScopeRegistry::for_test();
        let scope = scopes.root();
        for key in 0..16 {
            registry.register_generation(UnscopedCancellationIdentity::new(key).in_scope(scope));
        }
        super::OPERATION_RECORD_VISITS.with(|visits| visits.set(0));
        assert!(registry.process_control().terminal.is_empty());
        let visits = super::OPERATION_RECORD_VISITS.with(std::cell::Cell::get);
        eprintln!("ordinary cancellation records=16, named-maintenance record visits={visits}, registry_bytes={}, task_node_bytes={}, prepared_task_bytes={}",
            std::mem::size_of::<TaskRegistry>(),
            std::mem::size_of::<super::TaskNode>(),
            std::mem::size_of::<super::PreparedTask>());
        eprintln!("layout: command={} action_command={} provenance={} operation_work={} identity={} authority={} task_request={}",
            std::mem::size_of::<crate::store::command::Command<(), ()>>(),
            std::mem::size_of::<crate::store::command::ActionCommand<()>>(),
            std::mem::size_of::<crate::store::command::Provenance>(),
            std::mem::size_of::<crate::effect::operation::OperationWork>(),
            std::mem::size_of::<CancellationIdentity>(),
            std::mem::size_of::<crate::store::scope::ScopeAuthority>(),
            std::mem::size_of::<crate::store::task_context::TaskRequest<(), ()>>());
        assert_eq!(visits, 0, "never-named work must not scan cancellation records for named maintenance");
        assert_eq!(registry.cancellations.len(), 16);
    }

    #[test]
    fn named_maintenance_fuses_visits_and_returns_to_zero_after_real_retirement() {
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let (_scope_lifecycle, scopes) = ScopeRegistry::for_test();
        let scope = scopes.root();
        let ordinary: Vec<_> = (0..16).map(|key| {
            registry.register_generation(UnscopedCancellationIdentity::new(key).in_scope(scope))
        }).collect();
        let identity = crate::effect::operation::OperationDeclaration::identity("work").in_scope(scope);
        let first = LineageState::new(Arc::downgrade(&control));
        let second = LineageState::new(Arc::downgrade(&control));
        let one = registry.register_named_generation(identity.clone(), Arc::clone(&first));
        assert!(registry.cancel_identity(&identity).is_empty());
        let two = registry.register_named_generation(identity.clone(), Arc::clone(&second));
        assert!(first.is_cancelled());
        assert!(!first.is_finished(), "replacement keeps actual registration ownership");
        assert!(registry.nodes.is_empty());
        assert!(registry.needs_control(), "named work still needs maintenance without a task");
        super::OPERATION_RECORD_VISITS.with(|visits| visits.set(0));
        assert!(registry.process_control().terminal.is_empty());
        assert_eq!(super::OPERATION_RECORD_VISITS.with(std::cell::Cell::get), 18,
            "one fused pass visits each of sixteen ordinary and two named records once");
        assert!(registry.maintain_named_operations.is_some());
        registry.invalidate_all();
        registry.prune_operations();
        assert!(registry.maintain_named_operations.is_some(), "invalidation does not destroy retained payload ownership");
        first.finish_registration();
        second.finish_registration();
        registry.release_generation(&one);
        registry.release_generation(&two);
        registry.prune_operations();
        assert!(registry.maintain_named_operations.is_none());
        assert_eq!(registry.cancellations.len(), 16);
        assert!(!registry.needs_control(), "ordinary generations alone need no task scan");
        super::OPERATION_RECORD_VISITS.with(|visits| visits.set(0));
        assert!(registry.process_control().terminal.is_empty());
        assert_eq!(super::OPERATION_RECORD_VISITS.with(std::cell::Cell::get), 0);

        let later = LineageState::new(Arc::downgrade(&control));
        let later_token = registry.register_named_generation(identity, Arc::clone(&later));
        assert!(registry.maintain_named_operations.is_some());
        later.finish_registration();
        registry.release_generation(&later_token);
        registry.prune_operations();
        assert!(registry.maintain_named_operations.is_none(), "later registration can retire back to the empty fast path");
        for token in ordinary { registry.release_generation(&token); }
        assert!(registry.cancellations.is_empty(), "ordinary retirement remains unchanged");
    }

    struct NamedDropProbe {
        operation: Arc<LineageState>,
        observed_pending: Arc<AtomicBool>,
        drops: Arc<AtomicUsize>,
        panic: bool,
    }

    impl Future for NamedDropProbe {
        type Output = ();

        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
            Poll::Ready(())
        }
    }

    impl Drop for NamedDropProbe {
        fn drop(&mut self) {
            self.observed_pending.store(!self.operation.is_finished(), Ordering::Relaxed);
            self.drops.fetch_add(1, Ordering::Relaxed);
            assert!(!self.panic, "intentional named payload destructor panic");
        }
    }

    #[test]
    fn named_concrete_destructor_panic_releases_after_payload_and_wakes_control() {
        use crate::effect::operation::{OperationAncestry, OperationDeclaration, OperationRegistration};

        for (local, poll_ready) in [
            (false, false),
            (false, true),
            #[cfg(feature = "local")]
            (true, false),
            #[cfg(feature = "local")]
            (true, true),
        ] {
            let control = ControlWake::new();
            let mut registry = TaskRegistry::new(Arc::clone(&control));
            let operation = LineageState::new(Arc::downgrade(&control));
            let registration = OperationRegistration::new(Arc::clone(&operation));
            let (_scope_lifecycle, scopes) = ScopeRegistry::for_test();
            let scope = scopes.root();
            let identity = OperationDeclaration::identity("panicking body").in_scope(scope);
            let generation = registry.register_named_generation(identity.clone(), Arc::clone(&operation));
            let ancestry = OperationAncestry::default().with_generation(Arc::clone(&operation));
            let lineage = LineageState::new(Arc::downgrade(&control));
            let prepared = registry.prepare_with_operations(scope, Arc::clone(&lineage), &[generation], &ancestry);
            let completion = prepared.sender_token().upgrade().unwrap();
            let observed_pending = Arc::new(AtomicBool::new(false));
            let drops = Arc::new(AtomicUsize::new(0));
            let payload = NamedDropProbe {
                operation: Arc::clone(&operation),
                observed_pending: Arc::clone(&observed_pending),
                drops: Arc::clone(&drops),
                panic: true,
            };
            let mut wrapper: Pin<Box<dyn Future<Output = ()>>> = match local {
                #[cfg(feature = "local")]
                true => {
                    let payload = std::rc::Rc::new(payload);
                    registry.register_local(prepared, |_| std::future::poll_fn(move |_| {
                        // Retain the !Send payload after Ready until the concrete future drops.
                        assert_eq!(std::rc::Rc::strong_count(&payload), 1);
                        Poll::Ready(())
                    }))
                }
                _ => registry.register(prepared, payload),
            };
            drop(registration);
            lineage.finish_registration();
            let mut wait = Box::pin(registry.capture_operation(&identity));
            assert!(wait.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
            let before = control.epoch();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                if poll_ready {
                    let _ = wrapper.as_mut().poll(&mut Context::from_waker(Waker::noop()));
                } else {
                    drop(wrapper);
                }
            }));
            assert!(result.is_err());
            assert!(observed_pending.load(Ordering::Relaxed));
            assert_eq!(drops.load(Ordering::Relaxed), 1);
            assert_eq!(completion.status(), TaskStatus::Panicked);
            assert_eq!(wait.as_mut().poll(&mut Context::from_waker(Waker::noop())), Poll::Ready(Ok(())));
            assert!(control.epoch() > before);
            registry.prune_operations();
            assert!(registry.cancellations.is_empty());
        }
    }

    #[test]
    #[cfg_attr(
        not(feature = "local"),
        expect(
            clippy::single_element_loop,
            reason = "The feature-gated scenario table retains only shared registration without Local"
        )
    )]
    fn named_registration_factory_unwind_releases_payload_before_completion() {
        use crate::effect::operation::{OperationAncestry, OperationDeclaration, OperationRegistration};

        for local in [
            false,
            #[cfg(feature = "local")]
            true,
        ] {
            let control = ControlWake::new();
            let mut registry = TaskRegistry::new(Arc::clone(&control));
            let operation = LineageState::new(Arc::downgrade(&control));
            let registration = OperationRegistration::new(Arc::clone(&operation));
            let (_scope_lifecycle, scopes) = ScopeRegistry::for_test();
            let scope = scopes.root();
            let identity = OperationDeclaration::identity("panicking factory").in_scope(scope);
            let generation = registry.register_named_generation(identity.clone(), Arc::clone(&operation));
            let ancestry = OperationAncestry::default().with_generation(Arc::clone(&operation));
            let prepared = registry.prepare_with_operations(scope, LineageState::new(Arc::downgrade(&control)), &[generation], &ancestry);
            let completion = prepared.sender_token().upgrade().unwrap();
            let observed_pending = Arc::new(AtomicBool::new(false));
            let drops = Arc::new(AtomicUsize::new(0));
            let payload = NamedDropProbe {
                operation: Arc::clone(&operation),
                observed_pending: Arc::clone(&observed_pending),
                drops: Arc::clone(&drops),
                panic: false,
            };
            drop(registration);
            let mut wait = Box::pin(registry.capture_operation(&identity));
            assert!(wait.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
            let before = control.epoch();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let factory = move || -> std::future::Ready<()> {
                    let _payload = payload;
                    panic!("intentional named factory panic");
                };
                match local {
                    #[cfg(feature = "local")]
                    true => drop(registry.register_local(prepared, |_| factory())),
                    _ => drop(registry.register_with_cancellation(prepared, |_| factory())),
                }
            }));
            assert!(result.is_err());
            assert!(observed_pending.load(Ordering::Relaxed));
            assert_eq!(drops.load(Ordering::Relaxed), 1);
            assert_eq!(completion.status(), TaskStatus::Panicked);
            assert_eq!(wait.as_mut().poll(&mut Context::from_waker(Waker::noop())), Poll::Ready(Ok(())));
            assert!(control.epoch() > before);
            registry.prune_operations();
            assert!(registry.cancellations.is_empty());
        }
    }

    #[test]
    fn cancelling_terminal_actor_work_preserves_completion_and_live_sibling() {
        // A completed actor task can still be registered until control harvesting.
        for (by_scope, has_timers) in [(false, true), (true, false), (true, true)] {
            let control = ControlWake::new();
            let mut registry = TaskRegistry::new(Arc::clone(&control));
            let (_scopes_lifecycle, mut scopes) = ScopeRegistry::for_test();
            let root = scopes.root();
            let node = ScopeRegistry::node(&mut ScopeSlot::new());
            let scope = scopes.mount(root, node, ScopeIdentity::unit());
            let lineage = LineageState::new(Arc::downgrade(&control));
            let identity = UnscopedCancellationIdentity::new("retiring work").in_scope(scope);
            let generation = registry.register_generation(identity.clone());
            let ids: Vec<_> = (0..2)
                .map(|_| {
                    let prepared = registry.prepare(
                        scope,
                        Arc::clone(&lineage),
                        std::slice::from_ref(&generation),
                    );
                    registry.register_actor(prepared)
                })
                .collect();
            let sibling = registry.prepare(root, Arc::clone(&lineage), &[]);
            let sibling = registry.register_actor(sibling);
            lineage.finish_registration();
            registry.complete_actor(ids[0], TaskStatus::Completed);
            let mut transitions = ScopeTransitionBatch::default();
            transitions.extend(scopes.leave(scope));

            let cancelled = if by_scope {
                registry.cancel_scopes(&transitions, has_timers)
            } else {
                registry.cancel_identity(&identity).into_iter().collect()
            };
            if by_scope {
                assert_eq!(cancelled, if has_timers { ids.as_slice() } else { &[] });
            } else {
                assert_eq!(cancelled, [ids[1]]);
            }
            let epoch = control.epoch();
            let repeated = if by_scope {
                registry.cancel_scopes(&transitions, has_timers)
            } else {
                registry.cancel_identity(&identity).into_iter().collect()
            };
            assert_eq!(repeated, if by_scope && has_timers { ids.as_slice() } else { &[] });
            assert_eq!(control.epoch(), epoch);
            assert!(registry.task_is_running(sibling));
            assert!(!lineage.is_finished());
            let terminal = registry.process_control().terminal;
            let outcomes: Vec<_> = terminal.iter().map(|task| (task.id, task.status)).collect();
            assert_eq!(
                outcomes,
                [(ids[0], TaskStatus::Completed), (ids[1], TaskStatus::Cancelled)]
            );
            assert!(registry.process_control().terminal.is_empty());
            assert!(registry.task_is_running(sibling));
            assert!(registry.timer_authority(ids[1]).is_none());
            assert!(registry.timer_authority(sibling).is_some());
            registry.release_generation(&generation);
            assert!(!generation.is_live());

            registry.complete_actor(sibling, TaskStatus::Completed);
            let terminal = registry.process_control().terminal;
            assert_eq!(terminal.len(), 1);
            assert_eq!(
                (terminal[0].id, terminal[0].status),
                (sibling, TaskStatus::Completed)
            );
            assert!(lineage.is_finished());
            assert!(!lineage.is_cancelled());
        }
    }

    type ComparisonHook = Arc<parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>>;

    struct CountedIdentity {
        comparisons: Arc<AtomicUsize>,
        on_compare: Option<ComparisonHook>,
        drops: Option<Arc<AtomicUsize>>,
    }

    impl CountedIdentity {
        fn new(comparisons: Arc<AtomicUsize>) -> Self {
            Self { comparisons, on_compare: None, drops: None }
        }
    }

    impl PartialEq for CountedIdentity {
        fn eq(&self, _: &Self) -> bool {
            self.comparisons.fetch_add(1, Ordering::SeqCst);
            let callback = self.on_compare.as_ref().and_then(|hook| hook.lock().take());
            if let Some(callback) = callback {
                callback();
            }
            true
        }
    }
    impl Eq for CountedIdentity {}
    impl std::hash::Hash for CountedIdentity {
        fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
            state.write_u8(0);
        }
    }
    impl Drop for CountedIdentity {
        fn drop(&mut self) {
            if let Some(drops) = &self.drops {
                drops.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    #[test]
    fn shared_generation_capture_rechecks_cancellation_during_each_membership_lookup() {
        let comparisons = Arc::new(AtomicUsize::new(0));
        let hook: ComparisonHook = Arc::default();
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let lineage = LineageState::new(Arc::downgrade(&control));
        let scope = ScopeRegistry::for_test().1.root();
        let generation = registry.register_generation(
            UnscopedCancellationIdentity::new(CountedIdentity {
                comparisons: Arc::clone(&comparisons),
                on_compare: Some(Arc::clone(&hook)),
                drops: None,
            }).in_scope(scope),
        );
        let captured = TaskGenerations::capture(std::slice::from_ref(&generation));
        let first = registry.prepare_captured(
            scope, Arc::clone(&lineage), captured.clone(), &OperationAncestry::default(),
        );
        assert!(!first.cancelled);
        let first_id = registry.register_actor(first);

        let live = Arc::clone(&generation.live);
        *hook.lock() = Some(Box::new(move || live.store(false, Ordering::Release)));
        comparisons.store(0, Ordering::SeqCst);
        let second = registry.prepare_captured(
            scope, Arc::clone(&lineage), captured.clone(), &OperationAncestry::default(),
        );
        assert!(comparisons.load(Ordering::SeqCst) > 0);
        assert!(second.cancelled, "shared capture cannot cache the first task's liveness");
        let second_id = registry.register_actor(second);
        assert_eq!((first_id, second_id), (0, 1));
        assert!(std::ptr::eq(
            registry.nodes[&first_id].generations.as_slice(),
            registry.nodes[&second_id].generations.as_slice(),
        ));
        let record = &registry.cancellations.values().next().unwrap().active[&generation.generation];
        assert_eq!(record.tasks.len(), 2);
        assert!(record.tasks.contains(first_id));
        assert!(record.tasks.contains(second_id));

        lineage.finish_registration();
        registry.complete_actor(first_id, TaskStatus::Cancelled);
        registry.complete_actor(second_id, TaskStatus::Cancelled);
        let terminal = registry.process_control().terminal;
        assert_eq!(terminal.len(), 2);
        assert_eq!((terminal[0].id, terminal[1].id), (first_id, second_id));
        assert!(lineage.is_finished());
        registry.release_generation(&generation);
        assert!(registry.cancellations.is_empty());
    }

    #[test]
    fn shared_generation_lookup_panic_preserves_payload_work_and_outer_key_lifetime() {
        let comparisons = Arc::new(AtomicUsize::new(0));
        let key_drops = Arc::new(AtomicUsize::new(0));
        let hook: ComparisonHook = Arc::default();
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let lineage = LineageState::new(Arc::downgrade(&control));
        let scope = ScopeRegistry::for_test().1.root();
        let identity = UnscopedCancellationIdentity::new(CountedIdentity {
            comparisons: Arc::clone(&comparisons),
            on_compare: Some(Arc::clone(&hook)),
            drops: Some(Arc::clone(&key_drops)),
        }).in_scope(scope);
        let generations = vec![
            registry.register_generation(identity.clone()),
            registry.register_generation(identity),
        ];
        let captured = TaskGenerations::capture(&generations);
        let first = registry.prepare_captured(
            scope, Arc::clone(&lineage), captured.clone(), &OperationAncestry::default(),
        );
        let first_id = first.id();
        let completion = first.sender_token().upgrade().unwrap();
        let payload_drops = Arc::new(AtomicUsize::new(0));
        let dropped_while_running = Arc::new(AtomicBool::new(false));
        let wrapper = registry.register(first, ReadyDrop {
            dropped: Arc::clone(&dropped_while_running),
            drops: Arc::clone(&payload_drops),
            completion: Arc::clone(&completion),
            panic_on_drop: false,
            _pinned: PhantomPinned,
        });
        let later_lookup = Arc::downgrade(&hook);
        *hook.lock() = Some(Box::new(move || {
            let later_lookup = later_lookup.upgrade().expect("key retains its comparison hook");
            *later_lookup.lock() = Some(Box::new(|| panic!("intentional membership comparison panic")));
        }));
        comparisons.store(0, Ordering::SeqCst);
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = registry.prepare_captured(
                scope, Arc::clone(&lineage), captured.clone(), &OperationAncestry::default(),
            );
        })).expect_err("the second preparation must reach user equality");
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"intentional membership comparison panic"));
        assert_eq!(comparisons.load(Ordering::SeqCst), 2, "panic follows one successful membership insertion");
        assert_eq!(registry.next_id, 2, "the abandoned preparation reserves its own ID");
        assert_eq!(registry.nodes.len(), 1);
        assert!(registry.nodes.get(&first_id).is_some());
        let entry = registry.cancellations.values().next().unwrap();
        let earlier = &entry.active[&generations[0].generation];
        assert_eq!(earlier.tasks.len(), 2);
        assert!(earlier.tasks.contains(first_id));
        assert!(earlier.tasks.contains(1), "aborted preparation leaves its reserved membership");
        let later = &entry.active[&generations[1].generation];
        assert_eq!(later.tasks.len(), 1);
        assert!(later.tasks.contains(first_id));
        assert_eq!(payload_drops.load(Ordering::SeqCst), 0);
        assert_eq!(key_drops.load(Ordering::SeqCst), 0);

        lineage.finish_registration();
        assert!(!lineage.is_finished());
        drop(wrapper);
        assert_eq!(payload_drops.load(Ordering::SeqCst), 1);
        assert!(dropped_while_running.load(Ordering::Relaxed));
        assert_eq!(completion.status(), TaskStatus::RuntimeDropped);
        // Preparation unwind ends the actor phase; do not resume control with
        // the documented abandoned membership still present.
        drop(registry);
        assert!(lineage.is_finished(), "abandoned preparation must release its work");
        drop(captured);
        assert_eq!(key_drops.load(Ordering::SeqCst), 0, "outer vector still owns the key");
        drop(generations);
        assert_eq!(key_drops.load(Ordering::SeqCst), 1);
    }

    /// A vacant first slot must not split the same key across two entries.
    #[test]
    fn overlapping_generations_survive_a_colliding_key_retiring_first() {
        #[derive(Eq, PartialEq)]
        struct Collision(u8);

        impl std::hash::Hash for Collision {
            fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                state.write_u8(0);
            }
        }

        let mut registry = TaskRegistry::new(ControlWake::new());
        let scope = ScopeRegistry::for_test().1.root();
        let key = |id| UnscopedCancellationIdentity::new(Collision(id)).in_scope(scope);
        let a = registry.register_generation(key(1));
        let b = registry.register_generation(key(2));
        registry.release_generation(&a);
        let other_b = registry.register_generation(key(2));
        let c = registry.register_generation(key(3));

        assert!(!a.is_live());
        assert!(b.is_live() && other_b.is_live());
        let _ = registry.cancel_identity(&key(2));
        assert!(!b.is_live() && !other_b.is_live());
        assert!(c.is_live());
        registry.release_generation(&c);
        assert!(registry.cancellations.is_empty());
    }

    /// Equal IDs share a lookup entry, but the second task owns its own key.
    #[test]
    fn shutdown_drops_an_equal_key_before_its_own_work_finishes() {
        struct Key {
            work: Arc<LineageState>,
            dropped_while_pending: Arc<AtomicBool>,
        }

        impl PartialEq for Key {
            fn eq(&self, _: &Self) -> bool {
                true
            }
        }

        impl Eq for Key {}

        impl std::hash::Hash for Key {
            fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                state.write_u8(0);
            }
        }

        impl Drop for Key {
            fn drop(&mut self) {
                self.dropped_while_pending.store(!self.work.is_finished(), Ordering::Relaxed);
            }
        }

        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let scope = ScopeRegistry::for_test().1.root();
        let register = |registry: &mut TaskRegistry| {
            let work = LineageState::new(Arc::downgrade(&control));
            let dropped_while_pending = Arc::new(AtomicBool::new(false));
            let key = Key {
                work: Arc::clone(&work),
                dropped_while_pending: Arc::clone(&dropped_while_pending),
            };
            let id = UnscopedCancellationIdentity::new(key).in_scope(scope);
            let token = registry.register_generation(id);
            let prepared = registry.prepare(scope, Arc::clone(&work), std::slice::from_ref(&token));
            registry.register_actor(prepared);
            registry.release_generation(&token);
            work.finish_registration();
            (work, dropped_while_pending)
        };

        let _first = register(&mut registry);
        let (second, dropped_while_pending) = register(&mut registry);
        assert!(!second.is_finished());
        assert!(!dropped_while_pending.load(Ordering::Relaxed));

        drop(registry);
        assert!(second.is_finished());
        assert!(dropped_while_pending.load(Ordering::Relaxed));
    }

    /// Cancelling with an equal ID keeps unfinished named work, not the original key.
    #[test]
    fn named_cancel_releases_the_previous_key_before_pruning() {
        use crate::effect::operation::OperationDeclaration;

        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let scope = ScopeRegistry::for_test().1.root();
        let work = LineageState::new(Arc::downgrade(&control));
        let key = Arc::new(7_u8);
        let original = Arc::downgrade(&key);
        let id = OperationDeclaration::identity(key).in_scope(scope);
        let token = registry.register_named_generation(id, Arc::clone(&work));
        registry.release_generation(&token);
        drop(token);
        assert!(original.upgrade().is_some());

        let equal = OperationDeclaration::identity(Arc::new(7_u8)).in_scope(scope);
        assert!(registry.cancel_identity(&equal).is_empty());
        assert!(original.upgrade().is_none());
        assert!(work.is_cancelled());
        assert!(!work.is_finished());
        assert_eq!(registry.operation_status(&equal).active_count(), 1);

        work.finish_registration();
        assert_eq!(registry.operation_status(&equal).active_count(), 0);
    }

    // Repeated outer lookups invoke user equality even for one cancellation identity.
    #[test]
    fn generation_retirement_reuses_the_matched_identity_entry() {
        let mut comparison_counts = Vec::new();
        for (task_finishes_last, keep_sibling) in [
            (false, false),
            (false, true),
            (true, false),
            (true, true),
        ] {
            let comparisons = Arc::new(AtomicUsize::new(0));
            let control = ControlWake::new();
            let mut registry = TaskRegistry::new(Arc::clone(&control));
            let lineage = LineageState::new(Arc::downgrade(&control));
            let scope = ScopeRegistry::for_test().1.root();
            let identity = UnscopedCancellationIdentity::new(CountedIdentity::new(Arc::clone(&comparisons)))
                .in_scope(scope);
            let generation = registry.register_generation(identity.clone());
            let sibling = keep_sibling
                .then(|| registry.register_generation(identity.clone()));
            let prepared = registry.prepare(
                scope,
                Arc::clone(&lineage),
                std::slice::from_ref(&generation),
            );
            let id = registry.register_actor(prepared);
            lineage.finish_registration();

            // A valid foreign token can have the same identity and generation number.
            let mut foreign = TaskRegistry::new(Arc::clone(&control));
            let foreign_generation = foreign.register_generation(identity);
            assert_eq!(foreign_generation.generation, generation.generation);
            registry.release_generation(&foreign_generation);
            registry.detach_task(&foreign_generation, id);
            let entry = registry.cancellations.values().next().unwrap();
            let record = &entry.active[&generation.generation];
            assert_eq!(record.holders, 1);
            assert!(record.tasks.contains(id));
            assert!(foreign_generation.is_live());
            assert!(generation.is_live());

            if task_finishes_last {
                registry.release_generation(&generation);
                assert!(generation.is_live());
                assert!(!lineage.is_finished());
                comparisons.store(0, Ordering::SeqCst);
                registry.complete_actor(id, TaskStatus::Completed);
                let terminal = registry.process_control().terminal;
                assert_eq!(terminal.len(), 1);
                assert_eq!(terminal[0].id, id);
                assert_eq!(terminal[0].status, TaskStatus::Completed);
            } else {
                registry.complete_actor(id, TaskStatus::Completed);
                let terminal = registry.process_control().terminal;
                assert_eq!(terminal.len(), 1);
                assert_eq!(terminal[0].id, id);
                assert_eq!(terminal[0].status, TaskStatus::Completed);
                assert!(generation.is_live());
                comparisons.store(0, Ordering::SeqCst);
                registry.release_generation(&generation);
            }
            comparison_counts.push(comparisons.load(Ordering::SeqCst));
            assert!(!generation.is_live());
            assert_eq!(Arc::strong_count(&generation.live), 1);
            assert!(lineage.is_finished());
            assert!(registry.nodes.is_empty());
            assert_eq!(registry.cancellations.len(), usize::from(keep_sibling));
            if let Some(sibling) = sibling {
                assert!(sibling.is_live());
                let entry = registry.cancellations.values().next().unwrap();
                assert_eq!(entry.active.len(), 1);
                assert!(Arc::ptr_eq(&entry.active[&sibling.generation].live, &sibling.live));
                registry.release_generation(&generation);
                assert!(sibling.is_live(), "stale release cannot retire the sibling");
                registry.release_generation(&sibling);
                assert!(!sibling.is_live());
                assert!(registry.cancellations.is_empty());
            }
            assert!(foreign_generation.is_live());
            foreign.release_generation(&foreign_generation);
            assert!(!foreign_generation.is_live());
        }
        assert_eq!(comparison_counts, [1, 1, 1, 1]);
    }

    struct ReadyDrop {
        // Record ordering instead of asserting during a possibly unwinding Drop.
        dropped: Arc<AtomicBool>,
        drops: Arc<AtomicUsize>,
        completion: Arc<super::TaskCompletion>,
        panic_on_drop: bool,
        _pinned: PhantomPinned,
    }

    impl Future for ReadyDrop {
        type Output = ();

        fn poll(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<()> {
            Poll::Ready(())
        }
    }

    impl Drop for ReadyDrop {
        fn drop(&mut self) {
            self.dropped
                .store(self.completion.is_running(), Ordering::Relaxed);
            let previous = self.drops.fetch_add(1, Ordering::Relaxed);
            assert!(
                !(self.panic_on_drop && previous == 0),
                "intentional input drop panic"
            );
        }
    }

    fn assert_unpolled_input_drop_status(panic_on_drop: bool, expected: TaskStatus) {
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let lineage = LineageState::new(Arc::downgrade(&control));
        let scope = ScopeRegistry::for_test().1.root();
        let prepared = registry.prepare(scope, lineage, &[]);
        let completion = prepared
            .sender_token()
            .upgrade()
            .expect("prepared completion");
        let dropped = Arc::new(AtomicBool::new(false));
        let drops = Arc::new(AtomicUsize::new(0));
        let wrapper = registry.register(
            prepared,
            ReadyDrop {
                dropped: Arc::clone(&dropped),
                drops: Arc::clone(&drops),
                completion: Arc::clone(&completion),
                panic_on_drop,
                _pinned: PhantomPinned,
            },
        );
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(wrapper)));
        assert_eq!(result.is_err(), panic_on_drop);
        assert!(dropped.load(Ordering::Relaxed));
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        assert_eq!(completion.status(), expected);
    }

    #[test]
    fn unpolled_concrete_input_drops_before_runtime_drop_publication() {
        assert_unpolled_input_drop_status(false, TaskStatus::RuntimeDropped);
    }

    #[test]
    fn unpolled_concrete_input_drop_panic_is_published_as_panicked() {
        assert_unpolled_input_drop_status(true, TaskStatus::Panicked);
    }

    #[test]
    fn ready_input_drop_panic_is_published_without_a_second_drop() {
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let lineage = LineageState::new(Arc::downgrade(&control));
        let scope = ScopeRegistry::for_test().1.root();
        let prepared = registry.prepare(scope, lineage, &[]);
        let completion = prepared
            .sender_token()
            .upgrade()
            .expect("prepared completion");
        let dropped = Arc::new(AtomicBool::new(false));
        let drops = Arc::new(AtomicUsize::new(0));
        let mut wrapper = registry.register(
            prepared,
            ReadyDrop {
                dropped: Arc::clone(&dropped),
                drops: Arc::clone(&drops),
                completion: Arc::clone(&completion),
                panic_on_drop: true,
                _pinned: PhantomPinned,
            },
        );
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            wrapper
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
        }))
        .expect_err("input destructor panic must escape polling");
        assert!(dropped.load(Ordering::Relaxed));
        assert_eq!(completion.status(), TaskStatus::Panicked);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        drop(wrapper);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn concrete_pinned_input_drops_before_ready_wrapper_is_released() {
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let lineage = LineageState::new(Arc::downgrade(&control));
        let scope = ScopeRegistry::for_test().1.root();
        let prepared = registry.prepare(scope, Arc::clone(&lineage), &[]);
        let completion = prepared
            .sender_token()
            .upgrade()
            .expect("prepared completion");
        let dropped = Arc::new(AtomicBool::new(false));
        let drops = Arc::new(AtomicUsize::new(0));
        let mut wrapper = registry.register(
            prepared,
            ReadyDrop {
                dropped: Arc::clone(&dropped),
                drops: Arc::clone(&drops),
                completion: Arc::clone(&completion),
                panic_on_drop: false,
                _pinned: PhantomPinned,
            },
        );
        lineage.finish_registration();
        assert_eq!(
            format!("{registry:?}"),
            "TaskRegistry { tasks: 1, cancellation_identities: 0, .. }"
        );
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        assert_eq!(completion.status(), TaskStatus::Running);
        assert!(!dropped.load(Ordering::Relaxed));
        assert!(
            wrapper
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_ready()
        );
        assert!(dropped.load(Ordering::Relaxed));
        assert_eq!(completion.status(), TaskStatus::Completed);
        let terminal = registry.process_control().terminal;
        assert_eq!(terminal.len(), 1);
        assert_eq!(terminal[0].status, TaskStatus::Completed);
        assert!(lineage.is_finished());
        assert_eq!(
            format!("{registry:?}"),
            "TaskRegistry { tasks: 0, cancellation_identities: 0, .. }"
        );
        // The completed outer allocation deliberately remains alive through harvest.
        drop(wrapper);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn cancelling_an_unlaunched_reservation_releases_ownership_on_abandonment() {
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let lineage = LineageState::new(Arc::downgrade(&control));
        let scope = ScopeRegistry::for_test().1.root();
        let identity = UnscopedCancellationIdentity::new("unlaunched").in_scope(scope);
        let generation = registry.register_generation(identity.clone());
        let prepared = registry.prepare(
            scope,
            Arc::clone(&lineage),
            std::slice::from_ref(&generation),
        );
        let completion = prepared.sender_token();
        assert!(registry.nodes.is_empty());
        assert!(
            registry.cancellations[&identity].active[&generation.generation]
                .tasks
                .contains(prepared.id())
        );
        lineage.finish_registration();
        let mut finish = Box::pin(lineage.finish());
        let mut context = Context::from_waker(Waker::noop());
        assert!(finish.as_mut().poll(&mut context).is_pending());

        assert!(registry.cancel_identity(&identity).is_empty());
        assert!(!generation.is_live());
        assert!(registry.cancellations.is_empty());
        assert!(registry.process_control().terminal.is_empty());
        assert_eq!(
            completion
                .upgrade()
                .expect("reservation owns completion")
                .status(),
            TaskStatus::Running
        );
        assert!(finish.as_mut().poll(&mut context).is_pending());

        drop(prepared);
        assert!(completion.upgrade().is_none());
        assert!(finish.as_mut().poll(&mut context).is_ready());
        assert_eq!(Arc::strong_count(&generation.live), 1);
        assert!(registry.nodes.is_empty());
        assert!(registry.process_control().terminal.is_empty());
    }

    #[test]
    fn cancelled_generation_never_polls_prepared_runtime_input() {
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let lineage = LineageState::new(Arc::downgrade(&control));
        let scope = ScopeRegistry::for_test().1.root();
        let identity = UnscopedCancellationIdentity::new("cancelled").in_scope(scope);
        let generation = registry.register_generation(identity.clone());
        registry.cancel_identity(&identity);
        let prepared = registry.prepare(scope, Arc::clone(&lineage), &[generation]);
        let polled = Arc::new(AtomicBool::new(false));
        let input_polled = Arc::clone(&polled);
        let wrapper = registry.register(
            prepared,
            std::future::poll_fn(move |_| {
                input_polled.store(true, Ordering::Relaxed);
                Poll::Ready(())
            }),
        );
        lineage.finish_registration();
        futures_executor::block_on(wrapper);
        assert!(!polled.load(Ordering::Relaxed));
        let terminal = registry.process_control().terminal;
        assert_eq!(terminal.len(), 1);
        assert_eq!(terminal[0].status, TaskStatus::Cancelled);
        assert!(lineage.is_finished());
    }

    #[test]
    fn singleton_and_batched_harvest_preserve_id_order_and_running_tasks() {
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let lineage = LineageState::new(Arc::downgrade(&control));
        let scope = ScopeRegistry::for_test().1.root();
        let ids: Vec<_> = (0..8)
            .map(|_| {
                let prepared = registry.prepare(scope, Arc::clone(&lineage), &[]);
                let id = prepared.id();
                registry.register_actor(prepared);
                id
            })
            .collect();
        lineage.finish_registration();
        assert!(registry.process_control().terminal.is_empty());

        registry.complete_actor(ids[3], TaskStatus::Completed);
        let singleton = registry.process_control().terminal;
        assert_eq!(singleton.len(), 1);
        assert_eq!(singleton[0].id, ids[3]);
        assert_eq!(singleton[0].status, TaskStatus::Completed);
        assert_eq!(registry.nodes.len(), 7);
        assert!(!lineage.is_finished());

        registry.complete_actor(ids[6], TaskStatus::Completed);
        registry.complete_actor(ids[0], TaskStatus::Cancelled);
        registry.complete_actor(ids[4], TaskStatus::Completed);
        let batch = registry.process_control().terminal;
        assert_eq!(
            batch
                .iter()
                .map(|task| (task.id, task.status))
                .collect::<Vec<_>>(),
            [
                (ids[0], TaskStatus::Cancelled),
                (ids[4], TaskStatus::Completed),
                (ids[6], TaskStatus::Completed),
            ]
        );
        assert_eq!(registry.nodes.len(), 4);
        for index in [1, 2, 5, 7] {
            assert!(registry.task_is_running(ids[index]));
        }
        assert!(registry.process_control().terminal.is_empty());
        assert!(!lineage.is_finished());

        registry.complete_actor(ids[7], TaskStatus::Cancelled);
        registry.complete_actor(ids[1], TaskStatus::Completed);
        let pair = registry.process_control().terminal;
        assert_eq!(pair.len(), 2);
        assert_eq!(
            (pair[0].id, pair[0].status),
            (ids[1], TaskStatus::Completed)
        );
        assert_eq!(
            (pair[1].id, pair[1].status),
            (ids[7], TaskStatus::Cancelled)
        );
        assert_eq!(registry.nodes.len(), 2);
        assert!(registry.task_is_running(ids[2]));
        assert!(registry.task_is_running(ids[5]));
        assert!(!lineage.is_finished());

        // The first task is gone. The last sibling still lives in the table.
        registry.complete_actor(ids[2], TaskStatus::Completed);
        assert_eq!(registry.process_control().terminal[0].id, ids[2]);
        assert!(!lineage.is_finished());
        lineage.cancel();
        let last = registry.process_control().terminal;
        assert_eq!(last.len(), 1);
        assert_eq!((last[0].id, last[0].status), (ids[5], TaskStatus::Cancelled));
        assert!(lineage.is_finished());
        assert!(registry.process_control().terminal.is_empty());
    }

    #[test]
    fn cancellation_during_ready_poll_remains_cancelled_after_runtime_exit() {
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let lineage = LineageState::new(Arc::downgrade(&control));
        let scope = ScopeRegistry::for_test().1.root();
        let identity = UnscopedCancellationIdentity::new("sequence").in_scope(scope);
        let generation = registry.register_generation(identity.clone());
        let prepared = registry.prepare(scope, Arc::clone(&lineage), &[generation]);
        lineage.finish_registration();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let task_entered = Arc::clone(&entered);
        let task_release = Arc::clone(&release);
        let wrapper = registry.register(
            prepared,
            Box::pin(std::future::poll_fn(move |_| {
                task_entered.wait();
                task_release.wait();
                std::task::Poll::Ready(())
            })),
        );
        let worker = std::thread::spawn(move || futures_executor::block_on(wrapper));

        entered.wait();
        registry.cancel_identity(&identity);
        let before_runtime_exit = registry.process_control().terminal;
        let finished_before_runtime_exit = lineage.is_finished();
        release.wait();
        worker.join().expect("runtime worker exits normally");
        let terminal = registry.process_control().terminal;

        assert!(
            before_runtime_exit.is_empty(),
            "cancellation must wait for runtime exit"
        );
        assert_eq!(terminal.len(), 1);
        assert_eq!(terminal[0].status, TaskStatus::Cancelled);
        assert!(!finished_before_runtime_exit);
        assert!(lineage.is_finished());
    }

    #[test]
    fn cancellation_after_runtime_exit_before_harvest_wins() {
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let lineage = LineageState::new(Arc::downgrade(&control));
        let scope = ScopeRegistry::for_test().1.root();
        let identity = UnscopedCancellationIdentity::new("sequence").in_scope(scope);
        let generation = registry.register_generation(identity.clone());
        let prepared = registry.prepare(scope, lineage, &[generation]);
        let wrapper = registry.register(prepared, Box::pin(std::future::ready(())));

        futures_executor::block_on(wrapper);
        registry.cancel_identity(&identity);
        let terminal = registry.process_control().terminal;

        assert_eq!(terminal.len(), 1);
        assert_eq!(terminal[0].status, TaskStatus::Cancelled);
    }

    #[test]
    fn dropping_unpolled_runtime_wrapper_aborts_the_runtime() {
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let lineage = LineageState::new(Arc::downgrade(&control));
        let scope = crate::store::scope::ScopeRegistry::for_test().1.root();
        let prepared = registry.prepare(scope, Arc::clone(&lineage), &[]);
        let completion = prepared.sender_token();
        let wrapper = registry.register(prepared, Box::pin(std::future::pending()));

        drop(wrapper);

        assert_eq!(
            completion
                .upgrade()
                .expect("registry owns completion")
                .status(),
            TaskStatus::RuntimeDropped
        );
        let terminal = registry.process_control().terminal;
        assert_eq!(terminal.len(), 1);
        assert_eq!(terminal[0].status, TaskStatus::RuntimeDropped);
        assert!(lineage.is_cancelled());
    }

    #[test]
    fn unwinding_runtime_wrapper_is_a_runtime_panic() {
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let lineage = LineageState::new(Arc::downgrade(&control));
        let scope = crate::store::scope::ScopeRegistry::for_test().1.root();
        let prepared = registry.prepare(scope, Arc::clone(&lineage), &[]);
        let completion = prepared.sender_token();
        let wrapper = registry.register(prepared, Box::pin(std::future::pending()));

        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _wrapper = wrapper;
            panic!("intentional runtime unwind");
        }));

        assert!(panic.is_err());
        assert_eq!(
            completion
                .upgrade()
                .expect("registry owns completion")
                .status(),
            TaskStatus::Panicked
        );
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            registry.process_control();
        }));
        assert!(panic.is_err());
        assert!(lineage.is_cancelled());
    }

    #[test]
    fn cancelling_scope_aborts_descendant_tasks_only() {
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let (_scopes_lifecycle, mut scopes) = ScopeRegistry::for_test();
        let root = scopes.root();
        let parent_node = ScopeRegistry::node(&mut ScopeSlot::new());
        let child_node = ScopeRegistry::node(&mut ScopeSlot::new());
        let sibling_node = ScopeRegistry::node(&mut ScopeSlot::new());
        let parent = scopes.mount(root, parent_node, ScopeIdentity::unit());
        let child = scopes.mount(parent, child_node, ScopeIdentity::unit());
        let sibling = scopes.mount(root, sibling_node, ScopeIdentity::unit());

        let parent_lineage = LineageState::new(Arc::downgrade(&control));
        let parent_prepared = registry.prepare(parent, parent_lineage, &[]);
        let parent_completion = parent_prepared.sender_token();
        let parent_wrapper = registry.register(parent_prepared, Box::pin(std::future::pending()));

        let child_lineage = LineageState::new(Arc::downgrade(&control));
        let child_prepared = registry.prepare(child, child_lineage, &[]);
        let child_id = child_prepared.id();
        let child_completion = child_prepared.sender_token();
        registry.register_actor(child_prepared);

        let sibling_lineage = LineageState::new(Arc::downgrade(&control));
        let sibling_prepared = registry.prepare(sibling, sibling_lineage, &[]);
        let sibling_completion = sibling_prepared.sender_token();
        let sibling_wrapper = registry.register(sibling_prepared, Box::pin(std::future::pending()));

        let mut transitions = ScopeTransitionBatch::default();
        transitions.extend(scopes.leave(parent));
        let cancelled_actor_tasks = registry.cancel_scopes(&transitions, true);

        assert_eq!(cancelled_actor_tasks, [child_id]);
        assert_eq!(
            child_completion
                .upgrade()
                .expect("registry retains child completion")
                .status(),
            TaskStatus::Cancelled
        );
        futures_executor::block_on(parent_wrapper);
        assert_eq!(
            parent_completion
                .upgrade()
                .expect("registry retains parent completion")
                .status(),
            TaskStatus::Cancelled
        );
        assert_eq!(
            sibling_completion
                .upgrade()
                .expect("registry retains sibling completion")
                .status(),
            TaskStatus::Running
        );
        drop(sibling_wrapper);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn runtime_task_rejects_actor_completion_without_losing_ownership() {
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let lineage = LineageState::new(Arc::downgrade(&control));
        let scope = ScopeRegistry::for_test().1.root();
        let identity = UnscopedCancellationIdentity::new("runtime authority").in_scope(scope);
        let generation = registry.register_generation(identity.clone());
        let prepared = registry.prepare(
            scope,
            Arc::clone(&lineage),
            std::slice::from_ref(&generation),
        );
        let id = prepared.id();
        let completion = prepared.sender_token();
        let capture = Arc::new(());
        let captured = Arc::downgrade(&capture);
        let wrapper = registry.register(prepared, async move { drop(capture) });
        lineage.finish_registration();
        let epoch = control.epoch();

        // Private phase misuse: runtime authority must not be completed by the actor.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            registry.complete_actor(id, TaskStatus::Completed);
        }))
        .expect_err("runtime-owned work must reject actor completion");

        assert_eq!(control.epoch(), epoch);
        assert!(registry.task_is_running(id));
        assert_eq!(registry.nodes.len(), 1);
        assert!(matches!(
            registry.nodes[&id].authority,
            super::TaskAuthority::Runtime
        ));
        assert!(!lineage.is_finished());
        assert!(!lineage.is_cancelled());
        assert_eq!(captured.strong_count(), 1);
        let record = &registry.cancellations[&identity].active[&generation.generation];
        assert_eq!(record.holders, 1);
        assert_eq!(record.tasks.len(), 1);
        assert!(record.tasks.contains(id));
        assert!(generation.is_live());

        futures_executor::block_on(wrapper);
        assert!(captured.upgrade().is_none());
        let terminal = registry.process_control().terminal;
        assert_eq!(terminal.len(), 1);
        assert_eq!((terminal[0].id, terminal[0].status), (id, TaskStatus::Completed));
        assert!(registry.nodes.is_empty());
        assert!(lineage.is_finished());
        assert!(completion.upgrade().is_none());
        registry.release_generation(&generation);
        assert!(!generation.is_live());
        assert!(registry.cancellations.is_empty());
    }
}
}

#[cfg(all(test, feature = "allocation-measurement"))]
pub(crate) use allocation_tests::{
    actor_registration_reuses_an_exclusive_status_cell,
    paired_harvest_allocates_only_result_buffer,
    singleton_generation_registration_allocates_only_completion,
};

#[cfg(all(test, feature = "allocation-measurement"))]
mod allocation_tests {
    use std::sync::Arc;

    use super::{TaskRegistry, TaskStatus};
    use crate::effect::lineage::{ControlWake, LineageState};
    use crate::store::scope::ScopeRegistry;

    #[cfg(feature = "allocation-measurement")]
    pub(crate) fn actor_registration_reuses_an_exclusive_status_cell() {
        if crate::allocation_test::run_in_child(
            "effect::registry::tests::actor_registration_reuses_an_exclusive_status_cell",
        ) {
            return;
        }
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let lineage = LineageState::new(Arc::downgrade(&control));
        let scope = ScopeRegistry::for_test().1.root();
        let warm = registry.prepare(scope, Arc::clone(&lineage), &[]);
        let warm_id = registry.register_actor(warm);
        registry.complete_actor(warm_id, TaskStatus::Completed);
        assert_eq!(registry.process_control().terminal.len(), 1);

        // With no stale sender a warm registry can keep one status cell.
        let profiler = dhat::Profiler::builder().testing().build();
        let before = dhat::HeapStats::get();
        let prepared = registry.prepare(scope, Arc::clone(&lineage), &[]);
        let id = registry.register_actor(prepared);
        let after = dhat::HeapStats::get();
        let blocks = after.total_blocks - before.total_blocks;
        let bytes = after.total_bytes - before.total_bytes;
        assert!(registry.task_is_running(id));
        lineage.finish_registration();
        registry.complete_actor(id, TaskStatus::Completed);
        let terminal = registry.process_control().terminal;
        assert_eq!(terminal.len(), 1);
        assert_eq!(terminal[0].id, id);
        assert!(lineage.is_finished());
        drop(profiler);
        assert_eq!(
            blocks, 0,
            "actor registration with an exclusive status cell requested {bytes} bytes"
        );
    }

    /// Checks that one captured generation adds no membership allocation.
    pub(crate) fn singleton_generation_registration_allocates_only_completion() {
        if crate::allocation_test::run_in_child(
            "effect::registry::tests::singleton_generation_registration_allocates_only_completion",
        ) {
            return;
        }
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let lineage = LineageState::new(Arc::downgrade(&control));
        let scope = ScopeRegistry::for_test().1.root();
        let warm = registry.prepare(scope, Arc::clone(&lineage), &[]);
        // An old sender can outlive the task. Exercise the fresh-cell budget.
        let sender = warm.sender_token();
        let warm_id = registry.register_actor(warm);
        registry.complete_actor(warm_id, TaskStatus::Completed);
        assert_eq!(registry.process_control().terminal.len(), 1);

        let identity = crate::effect::UnscopedCancellationIdentity::new("singleton-membership")
            .in_scope(scope);
        let generation = registry.register_generation(identity);
        let captured = super::TaskGenerations::capture(std::slice::from_ref(&generation));
        let ancestry = super::OperationAncestry::default();

        // Key, generation and immutable snapshot storage are outside this window.
        let profiler = dhat::Profiler::builder().testing().build();
        let before = dhat::HeapStats::get();
        let prepared =
            registry.prepare_captured(scope, Arc::clone(&lineage), captured.clone(), &ancestry);
        let id = registry.register_actor(prepared);
        let after = dhat::HeapStats::get();
        let blocks = after.total_blocks - before.total_blocks;
        let bytes = after.total_bytes - before.total_bytes;

        assert!(registry.task_is_running(id));
        assert!(sender.upgrade().is_none());
        lineage.finish_registration();
        registry.complete_actor(id, TaskStatus::Completed);
        let terminal = registry.process_control().terminal;
        assert_eq!(terminal.len(), 1);
        assert_eq!(terminal[0].id, id);
        assert!(lineage.is_finished());
        registry.release_generation(&generation);
        assert!(!generation.is_live());
        assert!(registry.cancellations.is_empty());
        drop(terminal);
        drop(captured);
        drop(generation);
        drop(registry);
        drop(lineage);
        drop(control);
        drop(profiler);

        eprintln!(
            "singleton generation registration blocks={blocks} bytes={bytes} generation_record_bytes={} task_node_bytes={}",
            std::mem::size_of::<super::GenerationRecord>(),
            std::mem::size_of::<super::TaskNode>(),
        );
        assert_eq!(
            blocks, 1,
            "singleton generation registration allocated {blocks} blocks / {bytes} bytes; budget is 1 block"
        );
    }

    #[cfg(feature = "allocation-measurement")]
    pub(crate) fn paired_harvest_allocates_only_result_buffer() {
        if crate::allocation_test::run_in_child(
            "effect::registry::tests::paired_harvest_allocates_only_result_buffer",
        ) {
            return;
        }
        let control = ControlWake::new();
        let mut registry = TaskRegistry::new(Arc::clone(&control));
        let lineage = LineageState::new(Arc::downgrade(&control));
        let scope = ScopeRegistry::for_test().1.root();
        let ids: Vec<_> = (0..3)
            .map(|_| {
                let prepared = registry.prepare(scope, Arc::clone(&lineage), &[]);
                registry.register_actor(prepared)
            })
            .collect();
        lineage.finish_registration();
        registry.complete_actor(ids[2], TaskStatus::Cancelled);
        registry.complete_actor(ids[0], TaskStatus::Completed);

        let profiler = dhat::Profiler::builder().testing().build();
        let before = dhat::HeapStats::get();
        let terminal = registry.process_control().terminal;
        let after = dhat::HeapStats::get();
        let blocks = after.total_blocks - before.total_blocks;
        let bytes = after.total_bytes - before.total_bytes;
        assert_eq!(terminal.len(), 2);
        assert_eq!(
            (terminal[0].id, terminal[0].status),
            (ids[0], TaskStatus::Completed)
        );
        assert_eq!(
            (terminal[1].id, terminal[1].status),
            (ids[2], TaskStatus::Cancelled)
        );
        assert!(registry.task_is_running(ids[1]));
        assert!(!lineage.is_finished());
        drop(profiler);
        assert_eq!(
            blocks, 1,
            "paired harvest allocated {blocks} blocks / {bytes} bytes"
        );
        assert_eq!(
            bytes,
            (2 * std::mem::size_of::<super::TerminalTask>()) as u64
        );
    }
}
