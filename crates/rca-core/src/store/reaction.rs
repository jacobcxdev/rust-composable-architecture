//! Owns callback registrations and independent, synchronous transaction projections.
//!
//! Each admitted mutation captures owned values before it changes state. The
//! post-mutation roster pairs those values with surviving registration authority.
//! Selectors, equality, factories and value destructors run without callback guards.
//! These synchronous phases can use non-`Send` projections even for Shared stores.

#[cfg(test)]
mod guard_tests;

use super::carriers::Carriers;
use super::mount::MountDeclaration;
use super::mount::ReactionRunner;
use super::scope::ScopeToken;
use super::scope::{ScopeAuthority, ScopeRegistry};
use super::transaction::Batch;
use crate::feature::{InitialPolicy, ReactionChange};
use crate::{ReactionContext, ReduceContext, Task};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::{Arc, Weak};

/// Captures reaction values immediately before an admitted mutation.
///
/// The callback borrows state only for this synchronous call. A false result
/// means that the Store closed and the caller must not enter the mutation.
pub(crate) type BeforeMutation<'a, S> = dyn FnMut(&S, &ScopeRegistry) -> bool + 'a;

/// Positions of changed hooks in a completed run of direct, fixed leaves.
///
/// The collection retains no state, scope authority, or callbacks here.
/// Runs with hooks on all or none of their leaves need no offsets.
#[derive(Clone)]
pub(crate) enum LeafReactions {
    /// All leaves can be skipped.
    None(usize),
    /// Visit every leaf without asking it for subtree metadata.
    All(usize),
    /// Visit only these offsets within the given number of leaves.
    Sparse(usize, Arc<[usize]>),
}

/// Visits every structural boundary, but skips known hook-free leaves.
///
/// Keeping the collection itself in the traversal closes earlier subtrees
/// before a sibling starts. The count lets callers reserve storage before a
/// known group of callbacks, without guessing from the total roster size.
pub(super) fn roster<R, A, C: Carriers<R, A>>(
    mounts: &[Box<C::Mount>],
) -> impl Iterator<Item = (usize, &C::Mount)> {
    let mut cursor = 0;
    let mut active: Option<Arc<[usize]>> = None;
    let mut start = 0;
    let mut offset = 0;
    let mut dense_end = 0;
    std::iter::from_fn(move || {
        if let Some(offsets) = &active {
            if let Some(&relative) = offsets.get(offset) {
                offset += 1;
                let index = start + relative;
                return Some((0, mounts[index].as_ref()));
            }
            active = None;
        }
        let index = cursor;
        let owner = mounts.get(index)?;
        cursor += 1;
        let mut upcoming = 0;
        if index >= dense_end
            && let Some(leaves) = owner.leaf_reactions()
        {
            match leaves {
                LeafReactions::None(count) => cursor += count,
                LeafReactions::All(count) => {
                    upcoming = count;
                    dense_end = cursor + count;
                }
                LeafReactions::Sparse(count, offsets) => {
                    upcoming = offsets.len();
                    start = cursor;
                    cursor += count;
                    active = Some(offsets);
                    offset = 0;
                }
            }
        }
        Some((upcoming, owner.as_ref()))
    })
}

/// The runner and scope selected before the first factory runs.
type Entry<'a, S, A, C> = (ScopeToken, &'a dyn ReactionRunner<S, A, C>);

/// Orders child factories before parents, with the root last.
pub(super) fn freeze<S, A, C: Carriers<S, A>>(
    mounts: &[Box<C::Mount>],
    root: ScopeToken,
    has_recipes: bool,
) -> Vec<Entry<'_, S, A, C>> {
    // Freeze metadata before invoking any hook. Factories can construct owned
    // work, but cannot discover another registration or poll it in this turn.
    let mut initial_roster = Vec::new();
    let mut root_initial = None;
    // Only recipe-enabled rosters need the depth stack. The ordinary flat path
    // keeps its existing single finite roster allocation and declaration order.
    let mut parents = Vec::new();
    for (upcoming, mount) in roster::<S, A, C>(mounts) {
        let selected = mount.reaction_entry();
        if selected.is_some_and(|(scope, _)| scope == root) {
            root_initial = selected;
            continue;
        }
        if upcoming != 0 {
            initial_roster.reserve(upcoming);
        }
        if has_recipes {
            while let Some((_, entry)) = parents.pop_if(|(depth, _)| *depth >= mount.depth()) {
                initial_roster.push(entry);
            }
        }
        if let Some(entry) = selected {
            if has_recipes {
                parents.push((mount.depth(), entry));
            } else {
                initial_roster.push(entry);
            }
        }
    }
    initial_roster.extend(parents.into_iter().rev().map(|(_, entry)| entry));
    // The root is the actual enclosing scope, not a depth-zero sibling whose
    // physical registration position could run it before a mounted subtree.
    initial_roster.extend(root_initial);
    initial_roster
}

/// Receives the same authority used to validate this capture before delivery.
type Delivery<S, T> = dyn for<'a> FnOnce(&S, ReduceContext<'a>, ScopeAuthority) -> Option<T>;

/// Keeps one projection paired with its original scope configuration.
pub(super) struct Saved<S, T> {
    /// Authority captured before the mutation, including ancestor configurations.
    authority: ScopeAuthority,
    /// Owns the old value and a weak callback header until pairing or disposal.
    capture: Box<Delivery<S, T>>,
}

impl<S, T> Saved<S, T> {
    /// Gives the callback its checked authority without a second retained copy.
    pub(super) fn run(self, state: &S, context: ReduceContext<'_>) -> Option<T> {
        (self.capture)(state, context, self.authority)
    }
}

/// Pairs a live declaration address with its callback ordinal.
type Key = (usize, usize);

/// Holds the independent reaction projections for one admitted mutation.
/// The post-mutation roster decides delivery order, never this container.
pub(crate) struct Frame<S, T> {
    /// In capture order, often also the order in which hooks run.
    captures: Vec<(Key, Option<Saved<S, T>>)>,
    /// First value not yet delivered or indexed.
    next: usize,
    /// Only a reorder, removal, or child-before-parent visit needs an index.
    skipped: Option<HashMap<Key, usize>>,
}

impl<S, T> Default for Frame<S, T> {
    fn default() -> Self {
        Self {
            captures: Vec::new(),
            next: 0,
            skipped: None,
        }
    }
}

impl<S, T> Frame<S, T> {
    /// Capture visits each declaration once and its ordinals in order.
    pub(super) fn insert(
        &mut self,
        declaration: usize,
        ordinal: usize,
        authority: ScopeAuthority,
        capture: Box<Delivery<S, T>>,
    ) {
        debug_assert!(
            self.captures
                .last()
                .is_none_or(|((last, index), _)| { *last != declaration || *index < ordinal })
        );
        self.captures
            .push(((declaration, ordinal), Some(Saved { authority, capture })));
    }

    /// Removes a capture and returns it only while its authority still matches.
    ///
    /// Rejected captures drop their owned values before this method returns.
    /// The caller checks Store liveness before the next user callback.
    pub(super) fn take(
        &mut self,
        declaration: usize,
        ordinal: usize,
        scopes: &ScopeRegistry,
    ) -> Option<Saved<S, T>> {
        let key = (declaration, ordinal);
        let saved = if self
            .captures
            .get(self.next)
            .is_some_and(|(first, _)| *first == key)
        {
            self.next += 1;
            self.captures[self.next - 1].1.take()
        } else {
            self.take_out_of_order(key)
        }?;
        // New incarnations run Initial hooks instead of consuming old captures.
        // Retained incarnations must still validate their captured authority.
        scopes.accepts(&saved.authority).then_some(saved)
    }

    /// Leave saved values in place. Each skipped position enters the index once.
    fn take_out_of_order(&mut self, key: Key) -> Option<Saved<S, T>> {
        if let Some(index) = self.skipped.as_mut().and_then(|map| map.remove(&key)) {
            return self.captures[index].1.take();
        }
        // Reversing a list needs no index either.
        if self.next < self.captures.len()
            && let Some((_, saved)) = self.captures.pop_if(|(last, _)| *last == key)
        {
            return saved;
        }
        while let Some((next, saved)) = self.captures.get_mut(self.next) {
            let index = self.next;
            self.next += 1;
            if *next == key {
                return saved.take();
            }
            let previous = self.skipped.get_or_insert_default().insert(*next, index);
            assert!(previous.is_none(), "one capture per registration");
        }
        None
    }
}

/// Captures the current mounts in declaration order while the Store remains open.
///
/// A false result stops the caller before mutation. Captures already stored in
/// the frame remain owned by that frame until normal cleanup or unwinding.
pub(super) fn capture<R, A, C: Carriers<R, A>>(
    mounts: &[Box<C::Mount>],
    state: &R,
    scopes: &ScopeRegistry,
    frame: &mut Frame<R, Batch<R, A, C>>,
) -> bool {
    for (upcoming, mount) in roster::<R, A, C>(mounts) {
        if !scopes.installation_is_live() {
            return false;
        }
        if upcoming != 0 {
            frame.captures.reserve(upcoming);
        }
        mount.capture_reactions(state, scopes, frame);
    }
    scopes.installation_is_live()
}

/// Wraps a returned root task without polling its future.
pub(super) fn root_batch<R, A, C: super::carriers::Execution<R, A>>(
    task: C::Task,
) -> Batch<R, A, C> {
    let mut work = crate::feature::Work::default();
    work.push(crate::feature::WorkItem::Task(task));
    Batch::Root(crate::feature::RootWork::new(work, C::ROOT_REGISTRAR))
}

/// Consumes an old projection against post-mutation state without suspending.
///
/// The caller preserves the paired declaration and checks its authority before
/// entry. The capture itself does not keep callback payloads alive after retirement.
pub(super) type Captured<S, T> = dyn for<'a> FnOnce(&S, ReduceContext<'a>) -> Option<T>;

/// Erases projection and factory types without imposing bounds on owned history.
pub(crate) trait Hook<S, T> {
    /// Reports whether a fresh incarnation runs the initial factory.
    fn runs_initial(&self) -> bool;

    /// Selects the old value and retains it only if the Store remains open.
    fn capture(&self, state: &S, live: &dyn Fn() -> bool) -> Option<Box<Captured<S, T>>>;

    /// Selects the current value and creates initial work while the Store is open.
    fn initial(&self, state: &S, context: ReduceContext<'_>) -> Option<T>;
}

/// Transfers callback ownership with Shared stores, without requiring `Sync` state.
pub(super) type SharedHook<S, A> = Box<dyn Hook<S, Task<S, A>> + Send>;

/// Keeps Local callbacks and their tasks on the owner thread.
#[cfg(feature = "local")]
pub(super) type LocalHook<S, A> = Box<dyn Hook<S, crate::local::Task<S, A>>>;

/// Detaches actor-owned callbacks before any user code runs.
///
/// Guards protect storage access only. Callers retain exclusive serial execution
/// of the detached payload, including its destruction on failure or retirement.
trait Cell<P>: Clone + 'static {
    /// Keeps the storage header reserved without retaining its payload.
    type Weak: 'static;

    /// Reserves this header for an old projection without owning its callbacks.
    fn downgrade(&self) -> Self::Weak;

    /// Acquires a strong header reference while an owner remains.
    fn upgrade(weak: &Self::Weak) -> Option<Self>;

    /// Removes the payload and releases the guard before returning it.
    fn take(&self) -> Option<P>;

    /// Swaps storage with the caller's slot without dropping either payload.
    ///
    /// Any displaced payload remains in the slot for destruction outside the guard.
    fn restore(&self, payload: &mut Option<P>);
}

impl<P: 'static> Cell<P> for Arc<Mutex<Option<P>>> {
    type Weak = Weak<Mutex<Option<P>>>;

    fn downgrade(&self) -> Self::Weak {
        Arc::downgrade(self)
    }

    fn upgrade(weak: &Self::Weak) -> Option<Self> {
        weak.upgrade()
    }

    fn take(&self) -> Option<P> {
        self.lock().take()
    }

    fn restore(&self, payload: &mut Option<P>) {
        std::mem::swap(&mut *self.lock(), payload);
    }
}

#[cfg(feature = "local")]
impl<P: 'static> Cell<P> for std::rc::Rc<std::cell::RefCell<Option<P>>> {
    type Weak = std::rc::Weak<std::cell::RefCell<Option<P>>>;

    fn downgrade(&self) -> Self::Weak {
        std::rc::Rc::downgrade(self)
    }

    fn upgrade(weak: &Self::Weak) -> Option<Self> {
        weak.upgrade()
    }

    fn take(&self) -> Option<P> {
        self.borrow_mut().take()
    }

    fn restore(&self, payload: &mut Option<P>) {
        std::mem::swap(&mut *self.borrow_mut(), payload);
    }
}

/// Runs user code with detached callbacks and restores them on normal return.
///
/// If user code panics, unwinding drops the payload outside its storage guard.
/// The actor then terminates. This function does not restore or resume callbacks
/// after a panic, and it does not support recursive entry into the same registration.
fn with_callbacks<P, C: Cell<P>, T>(cell: &C, apply: impl FnOnce(&mut P) -> T) -> T {
    let mut payload = cell.take().expect("serial actor owns reaction callbacks");
    let result = apply(&mut payload);
    let mut restoring = Some(payload);
    cell.restore(&mut restoring);
    drop(restoring);
    result
}

/// Owns one selector and factory until its declaration retires.
struct Registration<S, T, V, P, F, C: Cell<(P, F)>> {
    /// Holds both callbacks between serial actor calls.
    callbacks: C,
    /// Controls fresh-incarnation delivery independently of changed-value delivery.
    initial: InitialPolicy,
    /// Relates callback types without owning state, tasks or selected values.
    #[expect(
        clippy::type_complexity,
        reason = "non-owning marker preserves contravariant State and covariant task, value and callback parameters"
    )]
    domain: PhantomData<fn(&S) -> (T, V, P, F)>,
}

impl<S, T, V, P, F, C: Cell<(P, F)>> Drop for Registration<S, T, V, P, F, C> {
    fn drop(&mut self) {
        // Captures retain only Weak headers. Retirement destroys callbacks here,
        // even if a temporary header upgrade remains alive.
        let callbacks = self.callbacks.take();
        drop(callbacks);
    }
}

impl<S: 'static, T: 'static, V: PartialEq + 'static, P, F, C> Hook<S, T>
    for Registration<S, T, V, P, F, C>
where
    P: FnMut(&S) -> V + 'static,
    F: for<'a> FnMut(ReactionChange<V>, ReduceContext<'a>) -> T + 'static,
    C: Cell<(P, F)>,
{
    fn runs_initial(&self) -> bool {
        self.initial == InitialPolicy::Run
    }

    fn capture(&self, state: &S, live: &dyn Fn() -> bool) -> Option<Box<Captured<S, T>>> {
        let previous = with_callbacks(&self.callbacks, |(select, _)| select(state));
        if !live() {
            return None;
        }
        let weak = self.callbacks.downgrade();
        Some(Box::new(move |state: &S, context: ReduceContext<'_>| {
            let cell = C::upgrade(&weak).expect("paired declaration owns its callbacks");
            with_callbacks(&cell, |(select, factory)| {
                let current = select(state);
                if !context.installation_is_live() {
                    return None;
                }
                let changed = previous != current;
                if !context.installation_is_live() || !changed {
                    return None;
                }
                Some(factory(
                    ReactionChange::Changed { previous, current },
                    context,
                ))
            })
        }))
    }

    fn initial(&self, state: &S, context: ReduceContext<'_>) -> Option<T> {
        with_callbacks(&self.callbacks, |(select, factory)| {
            let current = select(state);
            if !context.installation_is_live() {
                return None;
            }
            Some(factory(ReactionChange::Initial { current }, context))
        })
    }
}

/// Creates a transferable registration with synchronous, potentially non-`Send` projections.
pub(super) fn shared<S: 'static, A: 'static, V: PartialEq + 'static>(
    select: impl FnMut(&S) -> V + Send + 'static,
    initial: InitialPolicy,
    mut factory: impl for<'a> FnMut(ReactionChange<V>, ReactionContext<'a, S, A>) -> Task<S, A>
    + Send
    + 'static,
) -> SharedHook<S, A> {
    let factory = move |change: ReactionChange<V>, context: ReduceContext<'_>| {
        factory(change, ReactionContext::new(context))
    };
    Box::new(Registration {
        callbacks: Arc::new(Mutex::new(Some((select, factory)))),
        initial,
        domain: PhantomData,
    })
}

/// Creates a thread-confined registration without `Send` callback or task bounds.
#[cfg(feature = "local")]
pub(super) fn local<S: 'static, A: 'static, V: PartialEq + 'static>(
    select: impl FnMut(&S) -> V + 'static,
    initial: InitialPolicy,
    mut factory: impl for<'a> FnMut(
        ReactionChange<V>,
        ReactionContext<'a, S, A>,
    ) -> crate::local::Task<S, A>
    + 'static,
) -> LocalHook<S, A> {
    let factory = move |change: ReactionChange<V>, context: ReduceContext<'_>| {
        factory(change, ReactionContext::new(context))
    };
    Box::new(Registration {
        callbacks: std::rc::Rc::new(std::cell::RefCell::new(Some((select, factory)))),
        initial,
        domain: PhantomData,
    })
}

#[cfg(test)]
mod frame_tests {
    ordinary_test_items! {
        use super::{Frame, ScopeRegistry};
        use std::rc::Rc;

        #[test]
        fn reversed_delivery_needs_no_index_and_a_missing_first_value_loses_nothing() {
            let (_lifecycle, scopes) = ScopeRegistry::for_test();
            for missing in [false, true] {
                let mut frame = Frame::<(), ()>::default();
                for declaration in 0..16 {
                    frame.insert(declaration, 0, scopes.authority(scopes.root()), Box::new(|(), _, _| None));
                }
                if missing {
                    assert!(frame.take(16, 0, &scopes).is_none());
                }
                for declaration in (0..16).rev() {
                    assert!(frame.take(declaration, 0, &scopes).is_some());
                }
                if !missing {
                    assert!(frame.skipped.is_none(), "reversal allocated an index");
                }
                for declaration in 0..16 {
                    assert!(frame.take(declaration, 0, &scopes).is_none());
                }
            }
        }

        #[test]
        fn changing_order_after_a_matching_prefix_keeps_each_value_with_its_registration() {
            let (_lifecycle, scopes) = ScopeRegistry::for_test();
            let scope = scopes.root();
            let mut frame = Frame::<(), ()>::default();
            let labels = [(7, 0), (8, 0), (8, 2), (9, 0), (10, 0)];
            let values = labels.map(|_| Rc::new(()));
            for ((declaration, ordinal), value) in labels.into_iter().zip(&values) {
                let captured = Rc::clone(value);
                frame.insert(
                    declaration,
                    ordinal,
                    scopes.authority(scope),
                    Box::new(move |(), _, _| {
                        drop(captured);
                        Some(())
                    }),
                );
            }
            for i in [0, 3, 2, 1] {
                let (declaration, ordinal) = labels[i];
                assert_eq!(Rc::strong_count(&values[i]), 2);
                drop(frame.take(declaration, ordinal, &scopes).unwrap());
                assert_eq!(Rc::strong_count(&values[i]), 1);
                if i == 3 {
                    assert!(frame.take(8, 1, &scopes).is_none());
                    assert!(frame.take(7, 0, &scopes).is_none());
                }
            }
            assert_eq!(Rc::strong_count(&values[4]), 2);
            drop(frame);
            assert!(values.iter().all(|value| Rc::strong_count(value) == 1));
        }

        #[test]
        fn frame_takes_each_capture_once_and_returns_none_when_empty() {
            let (_lifecycle, scopes) = ScopeRegistry::for_test();
            let scope = scopes.root();
            let mut frame = Frame::<(), ()>::default();
            assert!(frame.take(7, 3, &scopes).is_none());

            let value = Rc::new(());
            let retained = Rc::downgrade(&value);
            frame.insert(
                7,
                3,
                scopes.authority(scope),
                Box::new(move |(), _, _| {
                    drop(value);
                    Some(())
                }),
            );
            assert!(frame.take(7, 4, &scopes).is_none());
            let captured = frame.take(7, 3, &scopes).unwrap();
            assert!(frame.take(7, 3, &scopes).is_none());
            drop(frame);
            assert!(retained.upgrade().is_some());
            drop(captured);
            assert!(retained.upgrade().is_none());
        }

        #[test]
        fn frame_drops_untaken_capture_values() {
            let (_lifecycle, scopes) = ScopeRegistry::for_test();
            let scope = scopes.root();
            let value = Rc::new(());
            let retained = Rc::downgrade(&value);
            let mut frame = Frame::<(), ()>::default();
            frame.insert(
                7,
                3,
                scopes.authority(scope),
                Box::new(move |(), _, _| {
                    drop(value);
                    Some(())
                }),
            );
            drop(frame);
            assert!(retained.upgrade().is_none());
        }
    }
}
