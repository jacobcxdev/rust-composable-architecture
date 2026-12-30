//! Actor-owned finite descendant discovery over the existing declaration roster.
//!
//! A frame keeps the visited prefix and unvisited suffix in one allocation.
//! Retirement can consume an old subtree before any successor recipe runs.
//! Only discovery needs a stack of frames. A stable roster stays in place.

#[cfg(all(test, feature = "test-util"))]
pub(super) mod fold_model;

#[cfg(test)]
use super::super::mounted::path::{ComposedPath, KeyedPath};
use super::{
    Arc, Batch, Binding, Carriers, Command, Lifecycle, MountDeclaration, MountPosition, OnceLock,
    ScopeRegistry, ScopeToken, ScopeTransitionBatch, reaction, with_payload,
};
#[cfg(test)]
use super::{
    BorrowPath, Descriptor, Feature, Hash, MountIdentity, MountSite, OptionalMount, Shared,
    attach_descriptor,
};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

/// A roster and the start of its unvisited suffix.
type Suffix<'a, M> = (&'a mut VecDeque<Box<M>>, usize);

/// Borrows the unvisited descendant prefix of one depth-first frame.
pub(crate) struct Descendants<'a, R, A, C: Carriers<R, A>> {
    /// Remaining owned declarations; absent on the flat, recipe-free path.
    remaining: Option<Suffix<'a, C::Mount>>,
    /// Parent depth that bounds the contiguous descendant prefix.
    depth: usize,
    /// Whether collection reconciliation changed this parent's child ordering.
    pub(super) reordered: bool,
    /// Number of settled leaf entries whose parent just proved their identity and liveness.
    pub(super) settled_leaves: usize,
}

impl<R, A, C: Carriers<R, A>> Descendants<'_, R, A, C> {
    /// Represents a declaration whose construction cannot discover descendants.
    pub(super) fn empty() -> Self {
        Self {
            remaining: None,
            depth: 0,
            reordered: false,
            settled_leaves: 0,
        }
    }

    /// Only a structural change or a liveness check needs the actual entries.
    fn suffix(&mut self) -> &mut [Box<C::Mount>] {
        let Some((remaining, start)) = &mut self.remaining else {
            return &mut [];
        };
        &mut remaining.make_contiguous()[*start..]
    }

    /// Checks fixed, direct leaves and indexes their hooks in the same pass.
    pub(super) fn validate_leaves(
        &mut self,
        count: usize,
        scopes: &ScopeRegistry,
    ) -> Option<reaction::LeafReactions> {
        use reaction::LeafReactions;

        // Until the first gap, every leaf has a hook and needs no stored offset.
        let mut offsets: Option<Vec<usize>> = None;
        for (index, leaf) in self.suffix()[..count].iter().enumerate() {
            #[cfg(all(test, feature = "allocation-measurement"))]
            super::collection_costs::record_inspected(1);
            if !scopes.is_current(leaf.installed_scope()?) {
                return None;
            }
            match (&mut offsets, leaf.has_reactions()) {
                (None, false) => offsets = Some((0..index).collect()),
                (Some(entries), true) => entries.push(index),
                _ => {}
            }
        }
        Some(match offsets {
            None => LeafReactions::All(count),
            Some(entries) if entries.is_empty() => LeafReactions::None(count),
            Some(entries) => LeafReactions::Sparse(count, entries.into()),
        })
    }

    /// Counts descendants up to, but not including, the next sibling or ancestor.
    fn count(&mut self) -> usize {
        let depth = self.depth;
        let slice = self.suffix();
        let end = slice
            .iter()
            .take_while(|child| child.depth() > depth)
            .count();
        #[cfg(all(test, feature = "allocation-measurement"))]
        super::collection_costs::record_inspected(end);
        end
    }

    /// Checks direct-child authority without first measuring the whole descendant prefix.
    pub(super) fn has_inactive_direct_child(&mut self, scopes: &ScopeRegistry) -> bool {
        let parent = self.depth;
        for child in self.suffix() {
            let depth = child.depth();
            if depth <= parent {
                break;
            }
            #[cfg(all(test, feature = "allocation-measurement"))]
            super::collection_costs::record_inspected(1);
            if depth == parent + 1
                && child
                    .installed_scope()
                    .is_none_or(|token| !scopes.is_current(token))
            {
                return true;
            }
        }
        false
    }

    /// Moves the descendant prefix into collection reconciliation's replacement roster.
    ///
    /// Collection declarations always run inside a real iterator frame. The
    /// flat path cannot call this method because it contains no collections.
    pub(super) fn take(&mut self) -> Vec<Box<C::Mount>> {
        let count = self.count();
        #[cfg(all(test, feature = "allocation-measurement"))]
        super::collection_costs::record_moved(count);
        let (owners, start) = self
            .remaining
            .as_mut()
            .expect("collection reconciliation owns a DFS frame");
        owners.drain(*start..*start + count).collect()
    }

    /// Drops the already-invalidated subtree in reverse depth-first order.
    ///
    /// Each child drops before its ancestor. Siblings also drop in reverse
    /// roster order. Reverse the storage, not the iterator: if a destructor
    /// panics, the drain drops its remaining elements in forward order.
    pub(super) fn retire(&mut self) {
        let count = self.count();
        self.suffix()[..count].reverse();
        if let Some((owners, start)) = &mut self.remaining {
            for child in owners.drain(*start..*start + count) {
                drop(child);
            }
        }
    }
}

/// Reconciles declarations without retaining a particular declaration owner.
pub(crate) type RosterReconciler<R, A, C> = fn(
    &mut Vec<Box<<C as Carriers<R, A>>::Mount>>,
    bool,
    &R,
    &mut ScopeRegistry,
    &mut ScopeTransitionBatch,
    &mut Vec<Box<<C as Carriers<R, A>>::Node>>,
    #[cfg(feature = "diagnostics")] Option<crate::diagnostics::LifecycleCall<'_>>,
);

/// Flat rosters cannot discover children and need no traversal stack.
fn reconcile_flat<R, A, C: Carriers<R, A>>(
    mounts: &[Box<C::Mount>],
    state: &R,
    scopes: &mut ScopeRegistry,
    transitions: &mut ScopeTransitionBatch,
    mounted: &mut Vec<Box<C::Node>>,
    #[cfg(feature = "diagnostics")] mut lifecycle: Option<crate::diagnostics::LifecycleCall<'_>>,
) {
    for owner in mounts {
        if !scopes.installation_is_live() {
            break;
        }
        owner.reconcile(
            state,
            scopes,
            transitions,
            mounted,
            scopes.root(),
            &mut Vec::new(),
            &mut Descendants::empty(),
            #[cfg(feature = "diagnostics")]
            lifecycle
                .as_mut()
                .map(crate::diagnostics::LifecycleCall::reborrow),
        );
    }
}

/// Keeps the frame's allocation if the roster has not split at a discovery.
fn append_frame<M>(next: &mut Vec<M>, frame: VecDeque<M>) {
    if next.is_empty() {
        *next = frame.into();
    } else {
        next.extend(frame);
    }
}

/// Reconciles the finite roster, visiting newly declared descendants before later siblings.
///
/// `has_recipes` comes from construction, not from the current child count. The
/// flat path therefore cannot discover work. The nested path preserves unvisited
/// ownership after root closure but enters no more user callbacks. A panic ends
/// the actor; this function does not restore a partially reconciled roster.
pub(in crate::store) fn reconcile_roster<R, A, C: Carriers<R, A>>(
    mounts: &mut Vec<Box<C::Mount>>,
    has_recipes: bool,
    state: &R,
    scopes: &mut ScopeRegistry,
    transitions: &mut ScopeTransitionBatch,
    mounted: &mut Vec<Box<C::Node>>,
    #[cfg(feature = "diagnostics")] mut lifecycle: Option<crate::diagnostics::LifecycleCall<'_>>,
) {
    if !has_recipes {
        return reconcile_flat::<R, A, C>(
            mounts,
            state,
            scopes,
            transitions,
            mounted,
            #[cfg(feature = "diagnostics")]
            lifecycle,
        );
    }
    let has_collections = mounts.iter().any(|owner| owner.can_reorder());
    let mut reordered = crate::id_map::ScopeMap::default();
    let mut next: Vec<Box<C::Mount>> = Vec::new();
    let mut frames: Vec<(_, usize)> = Vec::new();
    let mut frame = VecDeque::from(std::mem::take(mounts));
    let mut cursor = 0;
    loop {
        let Some(owner) = frame.get(cursor) else {
            append_frame(&mut next, frame);
            let Some((resume, index)) = frames.pop() else {
                break;
            };
            if scopes.installation_is_live() {
                next[index].finish_reconcile(&next[index + 1..]);
            }
            frame = resume;
            cursor = 0;
            continue;
        };
        let position = owner.position();
        let parent = position.parent.unwrap_or_else(|| scopes.root());
        if !scopes.is_current(parent) {
            next.extend(frame.drain(..cursor));
            frame.pop_front();
            cursor = 0;
            continue;
        }
        if !scopes.installation_is_live() {
            // Preserve remaining ownership for normal actor disposal, without
            // entering any more selectors, constructors or recipes.
            append_frame(&mut next, frame);
            for (frame, _) in frames.into_iter().rev() {
                next.extend(frame);
            }
            break;
        }
        let depth = position.depth;
        let previous_len = frame.len();
        // Borrow the suffix independently of its owner. Swapping with the
        // front only disturbs the visited prefix, never the owner's children.
        let owner = frame
            .swap_remove_front(cursor)
            .expect("current declaration");
        let mut descendants = Descendants {
            remaining: Some((&mut frame, cursor)),
            depth,
            ..Descendants::empty()
        };
        let mut discovered = Vec::new();
        // Once a parent needs relinking, stop comparing its children's tokens.
        // Each child must still select its state after sibling callbacks.
        let previous =
            (has_collections && !reordered.contains_key(&parent)).then(|| owner.installed_scope());
        owner.reconcile(
            state,
            scopes,
            transitions,
            mounted,
            parent,
            &mut discovered,
            &mut descendants,
            #[cfg(feature = "diagnostics")]
            lifecycle
                .as_mut()
                .map(crate::diagnostics::LifecycleCall::reborrow),
        );
        if descendants.reordered || previous.is_some_and(|old| old != owner.installed_scope()) {
            reordered.entry(parent).or_default();
        }
        if discovered.is_empty() && scopes.installation_is_live() {
            owner.finish_reconcile(&[]);
        }
        let next_cursor = cursor + 1 + descendants.settled_leaves;
        frame.push_front(owner);
        frame.swap(0, cursor);
        cursor = next_cursor;
        // After a removal, drain the visited prefix too. Otherwise consecutive
        // retiring siblings could shift the same prefix on every removal.
        if !discovered.is_empty() || frame.len() != previous_len {
            next.extend(frame.drain(..cursor));
            cursor = 0;
            if !discovered.is_empty() {
                frames.push((frame, next.len() - 1));
                frame = discovered.into();
            }
        }
    }
    if scopes.installation_is_live() && !reordered.is_empty() {
        relink_reordered_children::<R, A, C>(&next, reordered, scopes);
    }
    *mounts = next;
}

/// Restores registry sibling order only for parents whose roster changed.
fn relink_reordered_children<R, A, C: Carriers<R, A>>(
    mounts: &[Box<C::Mount>],
    mut desired: crate::id_map::ScopeMap<Vec<ScopeToken>>,
    scopes: &mut ScopeRegistry,
) {
    // A single changed parent needs no per-child lookup in the reorder map.
    if desired.len() == 1 {
        let parent = *desired.keys().next().expect("one changed parent");
        let mut siblings = Vec::with_capacity(scopes.child_count(parent).min(mounts.len()));
        for owner in mounts {
            if let Some(token) = owner.installed_scope()
                && scopes.parent(token) == Some(parent)
            {
                siblings.push(token);
            }
        }
        scopes.relink_native_children(parent, &siblings);
        return;
    }
    for owner in mounts {
        if let Some(token) = owner.installed_scope()
            && let Some(parent) = scopes.parent(token)
            && let Some(siblings) = desired.get_mut(&parent)
        {
            siblings.push(token);
        }
    }
    for (parent, siblings) in desired {
        scopes.relink_native_children(parent, &siblings);
    }
}

/// Adds the enclosing lifetime and depth to an existing declaration owner.
pub(super) struct NestedOwner<I> {
    /// Concrete declaration; callbacks and retirement remain owned by it.
    pub(super) inner: I,
    /// Parent incarnation, checked before this declaration is reconciled.
    pub(super) parent: ScopeToken,
    /// Depth in the flat roster, including non-Feature declaration entries.
    pub(super) depth: usize,
}

impl<R, A, C: Carriers<R, A>, I: MountDeclaration<R, A, C>> MountDeclaration<R, A, C>
    for NestedOwner<I>
{
    fn can_reorder(&self) -> bool {
        self.inner.can_reorder()
    }

    fn leaf_reactions(&self) -> Option<reaction::LeafReactions> {
        self.inner.leaf_reactions()
    }

    fn depth(&self) -> usize {
        self.depth
    }

    fn position(&self) -> MountPosition<'_> {
        MountPosition {
            depth: self.depth,
            parent: Some(self.parent),
            ..self.inner.position()
        }
    }

    fn installed_scope(&self) -> Option<ScopeToken> {
        self.inner.installed_scope()
    }

    fn finish_reconcile(&self, children: &[Box<C::Mount>]) {
        self.inner.finish_reconcile(children);
    }

    fn settled(&self) -> bool {
        self.inner.settled()
    }

    fn registration_identity(&self) -> Option<usize> {
        self.inner.registration_identity()
    }

    fn has_reactions(&self) -> bool {
        self.inner.has_reactions()
    }

    fn capture_reactions(
        &self,
        state: &R,
        scopes: &ScopeRegistry,
        frame: &mut reaction::Frame<R, Batch<R, A, C>>,
    ) {
        self.inner.capture_reactions(state, scopes, frame);
    }

    fn reaction_entry(&self) -> Option<(ScopeToken, &dyn super::ReactionRunner<R, A, C>)> {
        self.inner.reaction_entry()
    }

    fn bind(
        &self,
        ingress: &Arc<super::super::ingress::CommandIngress<Command<R, A, C>>>,
        lifecycle: &Arc<Lifecycle>,
    ) {
        self.inner.bind(ingress, lifecycle);
    }

    fn reconcile(
        &self,
        state: &R,
        scopes: &mut ScopeRegistry,
        transitions: &mut ScopeTransitionBatch,
        mounted: &mut Vec<Box<C::Node>>,
        parent: ScopeToken,
        discovered: &mut Vec<Box<C::Mount>>,
        retire_descendants: &mut Descendants<'_, R, A, C>,
        #[cfg(feature = "diagnostics")] lifecycle: Option<crate::diagnostics::LifecycleCall<'_>>,
    ) {
        self.inner.reconcile(
            state,
            scopes,
            transitions,
            mounted,
            parent,
            discovered,
            retire_descendants,
            #[cfg(feature = "diagnostics")]
            lifecycle,
        );
    }
}

/// Runs an owned child recipe once for each selectable parent incarnation.
pub(super) struct RecipeOwner<R, A, C: Carriers<R, A>, I, G> {
    /// Parent declaration reconciled before its recipe can run.
    inner: I,
    /// Callback returns whether it entered the user recipe. A panic consumes it.
    recipe: RefCell<Option<G>>,
    /// Last token whose recipe ran; missing selection leaves discovery pending.
    observed: Cell<Option<ScopeToken>>,
    /// Weak actor binding passed to newly discovered declarations.
    binding: OnceLock<Binding<R, A, C>>,
}

impl<R, A, C: Carriers<R, A>, I, G> RecipeOwner<R, A, C, I, G> {
    /// Retains a recipe without selecting State or declaring descendants yet.
    pub(super) fn new(inner: I, recipe: G) -> Self {
        Self {
            inner,
            recipe: RefCell::new(Some(recipe)),
            observed: Cell::new(None),
            binding: OnceLock::new(),
        }
    }
}

impl<R, A, C: Carriers<R, A>, I: MountDeclaration<R, A, C>, G> MountDeclaration<R, A, C>
    for RecipeOwner<R, A, C, I, G>
where
    G: FnMut(&R, ScopeToken, usize, &Binding<R, A, C>, &mut Vec<Box<C::Mount>>) -> bool,
{
    fn can_discover(&self) -> bool {
        true
    }

    fn can_reorder(&self) -> bool {
        self.inner.can_reorder()
    }

    fn depth(&self) -> usize {
        self.inner.depth()
    }

    fn position(&self) -> MountPosition<'_> {
        self.inner.position()
    }

    fn installed_scope(&self) -> Option<ScopeToken> {
        self.inner.installed_scope()
    }

    fn finish_reconcile(&self, children: &[Box<C::Mount>]) {
        self.inner.finish_reconcile(children);
    }

    fn settled(&self) -> bool {
        self.observed.get().is_some() && self.observed.get() == self.inner.installed_scope()
    }

    fn registration_identity(&self) -> Option<usize> {
        self.inner.registration_identity()
    }

    fn has_reactions(&self) -> bool {
        self.inner.has_reactions()
    }

    fn capture_reactions(
        &self,
        state: &R,
        scopes: &ScopeRegistry,
        frame: &mut reaction::Frame<R, Batch<R, A, C>>,
    ) {
        self.inner.capture_reactions(state, scopes, frame);
    }

    fn reaction_entry(&self) -> Option<(ScopeToken, &dyn super::ReactionRunner<R, A, C>)> {
        self.inner.reaction_entry()
    }

    fn bind(
        &self,
        ingress: &Arc<super::super::ingress::CommandIngress<Command<R, A, C>>>,
        lifecycle: &Arc<Lifecycle>,
    ) {
        self.inner.bind(ingress, lifecycle);
        let result = self.binding.set(Binding {
            ingress: Arc::downgrade(ingress),
            lifecycle: Arc::downgrade(lifecycle),
        });
        assert!(result.is_ok(), "consuming recipe binds one actor");
    }

    fn reconcile(
        &self,
        state: &R,
        scopes: &mut ScopeRegistry,
        transitions: &mut ScopeTransitionBatch,
        mounted: &mut Vec<Box<C::Node>>,
        parent: ScopeToken,
        discovered: &mut Vec<Box<C::Mount>>,
        retire_descendants: &mut Descendants<'_, R, A, C>,
        #[cfg(feature = "diagnostics")] lifecycle: Option<crate::diagnostics::LifecycleCall<'_>>,
    ) {
        self.inner.reconcile(
            state,
            scopes,
            transitions,
            mounted,
            parent,
            discovered,
            retire_descendants,
            #[cfg(feature = "diagnostics")]
            lifecycle,
        );
        let installed = self.inner.installed_scope();
        let Some(token) = installed else {
            self.observed.set(None);
            return;
        };
        if installed == self.observed.get() || !scopes.installation_is_live() {
            return;
        }
        let binding = self
            .binding
            .get()
            .expect("actor binds recipe before reconciliation");
        // Own replacement retains this reusable recipe; only retired
        // descendant recipe owners lose their callbacks at the barrier.
        let entered = with_payload(&self.recipe, |recipe| {
            recipe(state, token, self.depth(), binding, discovered)
        });
        if entered {
            self.observed.set(installed);
        }
    }
}

/// Supplies the private single-entry fixture with real descendant attachment.
#[cfg(test)]
pub(super) struct ChildMounts<'a, R, A, P> {
    /// Root-to-parent path used to compose each test child route.
    path: P,
    /// Installed parent lifetime for each discovered test declaration.
    parent: ScopeToken,
    /// Parent depth before adding a child level.
    depth: usize,
    /// Existing weak binding; the fixture cannot create a separate actor.
    binding: &'a Binding<R, A>,
    /// Production discovery output used by the real roster traversal.
    discovered: &'a mut Vec<Box<<Shared as Carriers<R, A>>::Mount>>,
}

#[cfg(test)]
impl<R: Send + 'static, A: Send + 'static, P: BorrowPath<R> + Send + Sync + 'static>
    ChildMounts<'_, R, A, P>
where
    P::State: 'static,
{
    ordinary_test_items! {
        /// Attaches a real output handler for test-util retirement and routing tests.
        #[cfg(feature = "test-util")]
        pub(super) fn output<O: Send + 'static>(
            &mut self,
            source: &MountSite<R, impl Send + 'static, impl Send + 'static, A>,
            configure: impl FnOnce(&mut super::super::output::OutputHandlers<R, A, O>),
        ) -> super::super::output::Output<O> {
            let (inner, output) = super::super::output::attach_owner(
                source.output_registration(),
                configure,
            );
            let owner = NestedOwner {
                inner,
                parent: self.parent,
                depth: self.depth.checked_add(1).expect("mount depth space exhausted"),
            };
            let ingress = self
                .binding
                .ingress
                .upgrade()
                .expect("reconciling actor has ingress");
            let lifecycle = self
                .binding
                .lifecycle
                .upgrade()
                .expect("reconciling actor has lifecycle");
            owner.bind(&ingress, &lifecycle);
            self.discovered.push(Box::new(owner));
            output
        }
    }

    /// Composes one optional test child and binds it to the existing actor.
    pub(super) fn optional<F, K>(
        &mut self,
        descriptor: OptionalMount<P::State, F, K>,
    ) -> MountSite<R, F::State, F::Action, A>
    where
        F: Feature + Send + 'static,
        F::State: Send + 'static,
        F::Action: Send + 'static,
        K: Eq + Hash + Clone + Send + Sync + 'static,
    {
        let OptionalMount {
            path,
            mut identity,
            make,
            initial,
            reactions,
        } = descriptor;
        let parent_path = self.path.clone();
        let descriptor = Descriptor {
            path: ComposedPath::new(self.path.clone(), path),
            identity: Box::new(move |root, live| {
                let parent = parent_path.read_structural(root, live)?;
                if !live() {
                    return None;
                }
                identity(parent, live)
            }),
            make,
            initial,
            reactions,
        };
        let (inner, site) = attach_descriptor(descriptor);
        let owner = NestedOwner {
            inner,
            parent: self.parent,
            depth: self
                .depth
                .checked_add(1)
                .expect("mount depth space exhausted"),
        };
        let ingress = self
            .binding
            .ingress
            .upgrade()
            .expect("reconciling actor has ingress");
        let lifecycle = self
            .binding
            .lifecycle
            .upgrade()
            .expect("reconciling actor has lifecycle");
        owner.bind(&ingress, &lifecycle);
        self.discovered.push(Box::new(owner));
        site
    }
}

/// Attaches one keyed entry for the private nested-ownership compiler fixture.
///
/// This helper exercises the real declaration and roster, not the public
/// collection authoring API or its multi-entry reconciliation algorithm.
#[cfg(test)]
#[expect(
    clippy::type_complexity,
    reason = "keep the paired shared declaration owner and typed mount site explicit in the test helper"
)]
pub(super) fn attach_selected_key<R, A, F, K, G>(
    read: for<'a> fn(&'a R) -> &'a crate::KeyedState<K, F::State>,
    write: for<'a> fn(&'a mut R) -> &'a mut crate::KeyedState<K, F::State>,
    key: K,
    make: impl FnMut(&F::State) -> F + Send + 'static,
    mut recipe: G,
) -> (
    Box<dyn MountDeclaration<R, A> + Send>,
    MountSite<R, F::State, F::Action, A>,
)
where
    R: Send + 'static,
    A: Send + 'static,
    F: Feature + Send + 'static,
    F::State: Send + 'static,
    F::Action: Send + 'static,
    K: Eq + Hash + Send + Sync + 'static,
    G: FnMut(&F::State, &mut ChildMounts<'_, R, A, KeyedPath<R, K, F::State, Arc<K>>>)
        + Send
        + 'static,
{
    let key = Arc::new(key);
    let path = KeyedPath::new(read, write, std::sync::Arc::clone(&key));
    let descriptor = Descriptor {
        path: path.clone(),
        identity: Box::new(move |root, live| {
            let collection = read(root);
            if !live() {
                return None;
            }
            collection.entry_stamp(&*key).map(|stamp| MountIdentity {
                key: stamp.to_owned(),
                replacement: 0,
                configuration: 0,
            })
        }),
        make: Box::new(make),
        initial: None,
        reactions: Vec::new(),
    };
    let (inner, site) = attach_descriptor(descriptor);
    let owner = RecipeOwner::new(
        inner,
        move |root: &R,
              parent,
              depth,
              binding: &Binding<R, A>,
              discovered: &mut Vec<Box<<Shared as Carriers<R, A>>::Mount>>| {
            let live = || {
                binding
                    .lifecycle
                    .upgrade()
                    .is_some_and(|lifecycle| !lifecycle.is_closed())
            };
            let state = path.read_structural(root, &live);
            if !live() {
                return false;
            }
            let Some(state) = state else {
                return false;
            };
            recipe(
                state,
                &mut ChildMounts {
                    path: path.clone(),
                    parent,
                    depth,
                    binding,
                    discovered,
                },
            );
            true
        },
    );
    (Box::new(owner), site)
}

#[cfg(test)]
ordinary_test_items! {
mod tests {
    use super::*;
    use crate::store::ingress::CommandIngress;
    use crate::store::scope::{ScopeIdentity, ScopeSlot};
    use parking_lot::Mutex;

    /// Records exact metadata visits independently of the scope-check result.
    type Trace = Arc<Mutex<Vec<(usize, &'static str)>>>;

    /// Records placement and authority reads without adding production instrumentation.
    struct ScopeProbe {
        /// Distinguishes each owned declaration in the literal visit trace.
        index: usize,
        /// Places this declaration inside or outside the inspected subtree.
        depth: usize,
        /// Supplies a real registry token, or a not-yet-installed entry.
        scope: Option<ScopeToken>,
        /// Captures every depth and installed-token query.
        trace: Trace,
        /// Interrupts retirement to check the remaining destruction order.
        panic_on_drop: bool,
    }

    impl Drop for ScopeProbe {
        fn drop(&mut self) {
            self.trace.lock().push((self.index, "drop"));
            assert!(!self.panic_on_drop, "interrupted retirement");
        }
    }

    impl MountDeclaration<(), ()> for ScopeProbe {
        fn depth(&self) -> usize {
            self.trace.lock().push((self.index, "depth"));
            self.depth
        }

        fn installed_scope(&self) -> Option<ScopeToken> {
            self.trace.lock().push((self.index, "scope"));
            self.scope
        }

        fn bind(&self, _: &Arc<CommandIngress<Command<(), ()>>>, _: &Arc<Lifecycle>) {}

        fn reconcile(
            &self,
            (): &(),
            _: &mut ScopeRegistry,
            _: &mut ScopeTransitionBatch,
            _: &mut Vec<Box<<Shared as Carriers<(), ()>>::Node>>,
            _: ScopeToken,
            _: &mut Vec<Box<<Shared as Carriers<(), ()>>::Mount>>,
            retire_descendants: &mut Descendants<'_, (), (), Shared>,
            #[cfg(feature = "diagnostics")] _: Option<crate::diagnostics::LifecycleCall<'_>>,
        ) {
            assert_eq!(self.depth, 0, "retired declaration was revisited");
            self.trace.lock().push((self.index, "visit"));
            retire_descendants.retire();
        }
    }

    #[test]
    fn consecutive_retirements_preserve_visited_and_unvisited_siblings() {
        let trace = Trace::default();
        let mut mounts = [0, 0, 1, 2, 0, 1, 2, 0, 1, 0].into_iter().enumerate().map(|(index, depth)| {
            Box::new(ScopeProbe {
                index,
                depth,
                scope: None,
                trace: Arc::clone(&trace),
                panic_on_drop: false,
            }) as Box<dyn MountDeclaration<(), ()> + Send>
        }).collect::<Vec<_>>();
        let (_lifecycle, mut scopes) = ScopeRegistry::for_test();
        for pass in 0..2 {
            reconcile_roster::<(), (), Shared>(
                &mut mounts,
                true,
                &(),
                &mut scopes,
                &mut ScopeTransitionBatch::default(),
                &mut Vec::new(),
                #[cfg(feature = "diagnostics")]
                None,
            );
            let events = std::mem::take(&mut *trace.lock());
            let events_of = |name| events.iter().filter_map(move |&(id, event)| (event == name).then_some(id));
            assert!(events_of("visit").eq([0, 1, 4, 7, 9]));
            let drops = if pass == 0 { &[3, 2, 6, 5, 8][..] } else { &[] };
            assert!(events_of("drop").eq(drops.iter().copied()));
            assert_eq!(mounts.len(), 5);
        }
    }

    #[test]
    fn interrupted_retirement_still_drops_a_child_before_its_parent() {
        let trace = Trace::default();
        // A visited sibling, parent and child, panicking sibling, then an unrelated owner.
        let mut frame = [2, 3, 4, 3, 2].into_iter().enumerate().map(|(index, depth)| {
            Box::new(ScopeProbe {
                index,
                depth,
                scope: None,
                trace: Arc::clone(&trace),
                panic_on_drop: index == 3,
            }) as Box<dyn MountDeclaration<(), ()> + Send>
        }).collect::<VecDeque<_>>();
        let mut descendants = Descendants::<(), (), Shared> {
            remaining: Some((&mut frame, 1)),
            depth: 2,
            reordered: false,
            settled_leaves: 0,
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| descendants.retire()));
        assert!(result.is_err());
        let drops = trace.lock().iter().filter_map(|(id, event)| (*event == "drop").then_some(*id)).collect::<Vec<_>>();
        assert_eq!(drops, [3, 2, 1]);
        assert_eq!(frame.len(), 2);
    }

    /// Checks the real query against literal visits and leaves its owned frame intact.
    fn check_direct_scopes(
        scopes: &ScopeRegistry,
        layout: &[(usize, Option<ScopeToken>)],
        inactive: bool,
        expected: &[(usize, &'static str)],
    ) {
        let trace = Arc::new(Mutex::new(Vec::new()));
        let owners: Vec<Box<dyn MountDeclaration<(), ()> + Send>> = layout
            .iter()
            .enumerate()
            .map(|(index, &(depth, scope))| {
                Box::new(ScopeProbe {
                    index,
                    depth,
                    scope,
                    trace: Arc::clone(&trace),
                    panic_on_drop: false,
                }) as Box<dyn MountDeclaration<(), ()> + Send>
            })
            .collect();
        let mut remaining = owners.into();
        let mut descendants = Descendants::<(), (), Shared> {
            remaining: Some((&mut remaining, 0)),
            depth: 2,
            reordered: false,
            settled_leaves: 0,
        };
        assert_eq!(descendants.has_inactive_direct_child(scopes), inactive);
        assert_eq!(&*trace.lock(), expected);
        assert_eq!(
            remaining.len(),
            layout.len(),
            "inspection cannot consume owners"
        );
    }

    #[test]
    fn direct_scope_check_visits_each_depth_once_and_stops_at_subtree_boundary() {
        let (_lifecycle, mut scopes) = ScopeRegistry::for_test();
        let root = scopes.root();
        let live = scopes.mount(
            root,
            ScopeRegistry::node(&mut ScopeSlot::new()),
            ScopeIdentity::unit(),
        );
        let later_live = scopes.mount(
            root,
            ScopeRegistry::node(&mut ScopeSlot::new()),
            ScopeIdentity::unit(),
        );
        let stale = scopes.mount(
            root,
            ScopeRegistry::node(&mut ScopeSlot::new()),
            ScopeIdentity::unit(),
        );
        scopes.leave(stale);
        for boundary in [1, 2] {
            check_direct_scopes(
                &scopes,
                &[
                    (3, Some(live)),
                    (4, None),
                    (5, Some(stale)),
                    (3, Some(later_live)),
                    (boundary, None),
                    (3, None),
                ],
                false,
                &[
                    (0, "depth"),
                    (0, "scope"),
                    (1, "depth"),
                    (2, "depth"),
                    (3, "depth"),
                    (3, "scope"),
                    (4, "depth"),
                ],
            );
        }
    }

    #[test]
    fn direct_scope_check_rejects_missing_or_retired_direct_entries_without_consuming() {
        let (_lifecycle, mut scopes) = ScopeRegistry::for_test();
        let root = scopes.root();
        let live = scopes.mount(
            root,
            ScopeRegistry::node(&mut ScopeSlot::new()),
            ScopeIdentity::unit(),
        );
        let stale = scopes.mount(
            root,
            ScopeRegistry::node(&mut ScopeSlot::new()),
            ScopeIdentity::unit(),
        );
        scopes.leave(stale);
        for inactive in [None, Some(stale)] {
            check_direct_scopes(
                &scopes,
                &[(3, Some(live)), (4, None), (3, inactive), (3, Some(live))],
                true,
                &[
                    (0, "depth"),
                    (0, "scope"),
                    (1, "depth"),
                    (2, "depth"),
                    (2, "scope"),
                ],
            );
        }
    }

    #[test]
    fn direct_scope_check_accepts_flat_empty_and_outside_subtree_rosters() {
        let (_lifecycle, scopes) = ScopeRegistry::for_test();
        assert!(!Descendants::<(), (), Shared>::empty().has_inactive_direct_child(&scopes));
        check_direct_scopes(&scopes, &[], false, &[]);
        check_direct_scopes(
            &scopes,
            &[(2, None), (3, None)],
            false,
            &[(0, "depth")],
        );
    }
}
}
