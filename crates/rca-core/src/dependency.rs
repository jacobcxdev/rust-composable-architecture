//! Lends scoped dependencies and runtime services during reduction.

use std::any::{Any, TypeId};
use std::fmt;
use std::hash::Hash;
use std::sync::Arc;

#[doc(inline)]
pub use rca_dependencies::__private::DependencyKey;
#[doc(inline)]
pub use rca_dependencies::{
    ApplicationIds, CivilData, DependencyDefaultPolicy, DependencyDefaults, DependencyMockMismatch,
    DependencyPreparationError, DependencyRegistrationError, DependencyValues, RandomBytes,
    WallTime, try_dependency_mock,
};

use crate::MonotonicInstant;
use crate::store::scope::{
    ScopeIdentity, ScopeNodeId, ScopeRegistry, ScopeSlot, ScopeToken, ScopeTransitionBatch,
};

/// Owns one typed feature override for repeated, allocation-free reduction borrows.
pub(crate) struct SharedDependency {
    /// Identifies the key, rather than the possibly shared value type.
    key: TypeId,
    /// Stores exactly the value type associated with `key` at construction.
    value: Box<dyn Any + Send + Sync>,
}

impl SharedDependency {
    /// Erases one owned value while retaining its associated key identity.
    pub(crate) fn new<K: DependencyKey>(value: K::Value) -> Self {
        Self {
            key: TypeId::of::<K>(),
            value: Box::new(value),
        }
    }
}

/// Borrows one lexical override and the next outer override in the same tier.
struct DependencyLayer<'a> {
    /// Identifies the key whose associated value is borrowed by this layer.
    key: TypeId,
    /// Borrows the value without extending its owner's lifetime or cloning it.
    value: &'a (dyn Any + Send + Sync),
    /// Searches outer layers only when this layer has a different key.
    parent: Option<&'a DependencyLayer<'a>>,
}

impl DependencyLayer<'_> {
    /// Returns the innermost value for a key, or lets another tier supply it.
    fn value<K: DependencyKey>(&self) -> Option<&K::Value> {
        let mut layer = Some(self);
        while let Some(current) = layer {
            if current.key == TypeId::of::<K>() {
                return Some(
                    current
                        .value
                        .downcast_ref::<K::Value>()
                        .expect("dependency key must retain one value type"),
                );
            }
            layer = current.parent;
        }
        None
    }
}

/// Lends store-owned dependencies during reduction.
///
/// Lookup precedence is deterministic test values, action overrides, feature
/// overrides, explicit store values, then the store's selected defaults.
/// Within each overlay tier, the innermost matching key wins.
///
/// This context cannot outlive reduction. For asynchronous work, capture an owned
/// dependency handle or the result of [`Self::issue_reporter`] or [`Self::dismiss`].
pub struct ReduceContext<'a> {
    /// Borrows the Store's reporting endpoint until work captures its own copy.
    issues: &'a crate::IssueReporter,
    /// Names the nearest presentation lifetime, without extending its authority.
    dismiss_target: Option<&'a crate::composition::DismissTarget>,
    /// Borrows the store's cache and overrides exclusively for this reduction.
    dependencies: &'a mut DependencyValues,
    /// Captures one monotonic time for the entire reduction and its child contexts.
    now: MonotonicInstant,
    /// Borrows the registry of live scopes that this reduction can enter or retire.
    scopes: &'a mut ScopeRegistry,
    /// Selects the parent for newly mounted scopes and input gate operations.
    current_scope: ScopeToken,
    /// Borrows an unregistered child selection only during its synchronous reduction.
    pending: Option<&'a mut PendingEntry>,
    /// Collects retirements for the store's later effect and task reconciliation.
    transitions: &'a mut ScopeTransitionBatch,
    /// Borrows reducer-owned overlays, from the innermost layer outwards.
    feature_dependencies: Option<&'a DependencyLayer<'a>>,
    /// Borrows action-specific overlays, independently of feature nesting.
    explicit_dependencies: Option<&'a DependencyLayer<'a>>,
    /// Shares this reduction's lifecycle diagnostic sequence with nested operations.
    #[cfg(feature = "diagnostics")]
    lifecycle: Option<crate::diagnostics::LifecycleCall<'a>>,
}

impl<'a> ReduceContext<'a> {
    /// Starts a root context without lexical overlays or presentation authority.
    pub(crate) fn new(
        dependencies: &'a mut DependencyValues,
        now: MonotonicInstant,
        scopes: &'a mut ScopeRegistry,
        transitions: &'a mut ScopeTransitionBatch,
    ) -> Self {
        Self {
            issues: &crate::issue::DISABLED,
            dismiss_target: None,
            dependencies,
            now,
            current_scope: scopes.root(),
            pending: None,
            scopes,
            transitions,
            feature_dependencies: None,
            explicit_dependencies: None,
            #[cfg(feature = "diagnostics")]
            lifecycle: None,
        }
    }

    /// Replaces the endpoint inherited by child contexts and captured reporters.
    pub(crate) fn with_issue_reporter(mut self, issues: &'a crate::IssueReporter) -> Self {
        self.issues = issues;
        self
    }

    /// Attaches the store's current lifecycle call without starting a new sequence.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn with_lifecycle_diagnostics(
        mut self,
        call: Option<crate::diagnostics::LifecycleCall<'a>>,
    ) -> Self {
        self.lifecycle = call;
        self
    }

    /// Lends all context state for a shorter borrow, retaining the active scope.
    pub(crate) fn reborrow(&mut self) -> ReduceContext<'_> {
        ReduceContext {
            issues: self.issues,
            dismiss_target: self.dismiss_target,
            dependencies: self.dependencies,
            now: self.now,
            scopes: self.scopes,
            current_scope: self.current_scope,
            pending: self.pending.as_deref_mut(),
            transitions: self.transitions,
            feature_dependencies: self.feature_dependencies,
            explicit_dependencies: self.explicit_dependencies,
            #[cfg(feature = "diagnostics")]
            lifecycle: self
                .lifecycle
                .as_mut()
                .map(crate::diagnostics::LifecycleCall::reborrow),
        }
    }

    /// Exposes scope liveness without permitting registry changes.
    pub(crate) fn scopes(&self) -> &ScopeRegistry {
        self.scopes
    }

    /// Returns this Store's reporter for synchronous or captured asynchronous work.
    #[must_use]
    pub fn issue_reporter(&self) -> crate::IssueReporter {
        self.issues.clone()
    }

    /// Captures owned dismissal authority for the nearest presentation lifetime.
    ///
    /// Cloning or retaining the returned client does not renew its authority.
    /// Outside presentation reduction, calling [`crate::Dismiss::effect`] reports
    /// a required issue; requesting the client alone does not report.
    #[must_use]
    pub fn dismiss(&self) -> crate::Dismiss {
        crate::Dismiss::new(self.dismiss_target.cloned(), self.issues.clone())
    }

    /// Runs child reduction with temporary authority for its presentation lifetime.
    ///
    /// The parent retains its dismissal target, including when the operation panics.
    pub(crate) fn with_dismiss_target<Output>(
        &mut self,
        target: &crate::composition::DismissTarget,
        operation: impl FnOnce(&mut ReduceContext<'_>) -> Output,
    ) -> Output {
        let mut child = self.reborrow();
        child.dismiss_target = Some(target);
        operation(&mut child)
    }

    /// Reports a recoverable issue through this Store's endpoint.
    ///
    /// # Errors
    /// Returns the original issue when reporting is disabled or closed.
    ///
    /// # Panics
    /// Propagates any configured issue handler panic.
    pub fn report_issue(&self, issue: crate::Issue) -> Result<(), crate::IssueReportError> {
        self.issues.report(issue)
    }

    /// Returns a dependency, lazily creating the Store's selected default when absent.
    ///
    /// Ordinary Stores default to Live but honour an imported environment's policy.
    /// `TestStore` always selects Test. Explicit test, action, feature and Store
    /// values take precedence over defaults.
    ///
    /// # Panics
    ///
    /// Panics if the selected default factory panics (including an unimplemented
    /// test default) or RCA's internal typed-key invariant is violated.
    pub fn dependency<K: DependencyKey>(&mut self) -> &K::Value {
        #[cfg(feature = "test-util")]
        if self.dependencies.has_test::<K>() {
            // The presence check ends its borrow before the mutable default lookup below.
            return self.dependencies.test_value::<K>();
        }
        if let Some(value) = self
            .explicit_dependencies
            .and_then(DependencyLayer::value::<K>)
        {
            return value;
        }
        if let Some(value) = self
            .feature_dependencies
            .and_then(DependencyLayer::value::<K>)
        {
            return value;
        }
        self.dependencies.get_or_insert::<K>()
    }

    /// Clones one selected dependency without retaining this borrowed reduction context.
    ///
    /// Uses the same test, action, feature and store precedence as [`Self::dependency`].
    /// Only this key's value needs `Clone`; domains and other dependencies do not.
    /// Clone semantics belong to the value: handles usually share their provider.
    /// Capturing a handle neither extends nor renews its output authority.
    ///
    /// # Panics
    /// Propagates the selected default factory or value's clone panic.
    pub fn capture_dependency<K: DependencyKey>(&mut self) -> K::Value
    where
        K::Value: Clone,
    {
        self.dependency::<K>().clone()
    }

    /// Borrows a reducer-owned override without changing store values or caches.
    pub(crate) fn with_feature_dependency<Output>(
        &mut self,
        dependency: &SharedDependency,
        operation: impl FnOnce(&mut ReduceContext<'_>) -> Output,
    ) -> Output {
        let layer = DependencyLayer {
            key: dependency.key,
            value: dependency.value.as_ref(),
            parent: self.feature_dependencies,
        };
        let mut child = ReduceContext {
            issues: self.issues,
            dismiss_target: self.dismiss_target,
            dependencies: self.dependencies,
            now: self.now,
            scopes: self.scopes,
            current_scope: self.current_scope,
            pending: self.pending.as_deref_mut(),
            transitions: self.transitions,
            feature_dependencies: Some(&layer),
            explicit_dependencies: self.explicit_dependencies,
            #[cfg(feature = "diagnostics")]
            lifecycle: self
                .lifecycle
                .as_mut()
                .map(crate::diagnostics::LifecycleCall::reborrow),
        };
        operation(&mut child)
    }

    /// Runs one synchronous operation beneath an action-specific dependency override.
    ///
    /// This override has higher precedence than reducer feature overlays. Its borrowed
    /// environment cannot escape `operation`. Deterministic test values still win.
    /// The override is dropped after the operation, including during unwinding.
    /// Parent dependencies remain unchanged. Other context changes are not rolled back.
    ///
    /// # Panics
    /// Propagates operation panics and the override value's destructor panic.
    pub fn with_dependency_override<K, Output>(
        &mut self,
        value: K::Value,
        operation: impl FnOnce(&mut ReduceContext<'_>) -> Output,
    ) -> Output
    where
        K: DependencyKey,
    {
        let output = {
            let layer = DependencyLayer {
                key: TypeId::of::<K>(),
                value: &value,
                parent: self.explicit_dependencies,
            };
            let mut child = ReduceContext {
                issues: self.issues,
                dismiss_target: self.dismiss_target,
                dependencies: self.dependencies,
                now: self.now,
                scopes: self.scopes,
                current_scope: self.current_scope,
                pending: self.pending.as_deref_mut(),
                transitions: self.transitions,
                feature_dependencies: self.feature_dependencies,
                explicit_dependencies: Some(&layer),
                #[cfg(feature = "diagnostics")]
                lifecycle: self
                    .lifecycle
                    .as_mut()
                    .map(crate::diagnostics::LifecycleCall::reborrow),
            };
            operation(&mut child)
        };
        drop(value);
        output
    }

    /// Returns the monotonic time captured at the start of this reduction.
    ///
    /// ```compile_fail
    /// # use rca_core as rca;
    /// use rca::{MonotonicInstant, WallTime};
    /// use std::time::SystemTime;
    /// let deadline: MonotonicInstant = WallTime::constant(SystemTime::UNIX_EPOCH).now();
    /// ```
    #[must_use]
    pub const fn now(&self) -> MonotonicInstant {
        self.now
    }

    /// Resolves a structural slot to its stable node identity.
    pub(crate) fn node(slot: &mut ScopeSlot) -> ScopeNodeId {
        ScopeRegistry::node(slot)
    }

    /// Shares the store-local namespace used to bind dismissal authority.
    pub(crate) fn presentation_namespace(&mut self) -> Arc<()> {
        self.scopes.presentation_namespace()
    }

    /// Changes a gate only when it belongs to this context's active lifetime.
    pub(crate) fn set_input_open(
        &mut self,
        gate: &crate::InputGate,
        open: bool,
    ) -> Result<(), crate::TaskAccessError> {
        let owner = self.resolve_scope();
        self.scopes.set_input_open(owner, gate, open)
    }

    #[cfg(test)]
    ordinary_test_items! {
        pub(crate) const fn scope_token(&self) -> ScopeToken {
            self.current_scope
        }
    }

    /// Borrows typed reconciliation state from a scope, without creating it.
    pub(crate) fn scope_cache<T: Send + 'static>(&self, token: ScopeToken) -> Option<&T> {
        self.scopes.scope_cache(token)
    }

    /// Removes a scope's typed reconciliation state for an owned update.
    pub(crate) fn take_scope_cache<T: Send + 'static>(
        &mut self,
        token: ScopeToken,
    ) -> Option<Box<T>> {
        self.scopes.take_scope_cache(token)
    }

    /// Returns owned reconciliation state to its live scope.
    pub(crate) fn put_scope_cache<T: Send + 'static>(&mut self, token: ScopeToken, cache: Box<T>) {
        self.scopes.put_scope_cache(token, cache);
    }

    /// Resolves an unkeyed declaration without a second search by identity.
    pub(crate) fn mount_unit(&mut self, slot: &mut ScopeSlot) -> ScopeToken {
        let parent = self.resolve_scope();
        if let Some(token) = self.scopes.current_unit(parent, slot) {
            return token;
        }
        let token = self.mount(Self::node(slot), ScopeIdentity::unit());
        slot.remember_unit(token);
        token
    }

    /// Resolves a child lifetime and reports installation only when it is new.
    pub(crate) fn mount<Value>(
        &mut self,
        node: ScopeNodeId,
        identity: ScopeIdentity<Value>,
    ) -> ScopeToken
    where
        Value: Eq + Hash + Send + Sync + 'static,
    {
        let parent = self.resolve_scope();
        let outcome = self.scopes.mount_outcome(parent, node, identity);
        #[cfg(feature = "diagnostics")]
        if outcome.inserted
            && let Some(call) = self.lifecycle.as_mut()
        {
            call.emit(crate::diagnostics::LifecycleKind::Installed {
                lifetime: outcome.token.diagnostic_id(),
                parent: Some(parent.diagnostic_id()),
                configuration: None,
            });
        }
        outcome.token
    }

    /// Returns whether an observer needs installation events for untouched entries.
    pub(crate) fn observes_lifetimes(&self) -> bool {
        #[cfg(feature = "diagnostics")]
        return self.lifecycle.is_some();
        #[cfg(not(feature = "diagnostics"))]
        false
    }

    /// Enters an insertion which has not acquired effect or descendant authority.
    pub(crate) fn with_keyed_entry<T>(
        &mut self,
        collection: ScopeToken,
        revision: u64,
        index: usize,
        resolve: fn(&mut ScopeRegistry, ScopeToken, u64, usize) -> ScopeToken,
        operation: impl FnOnce(&mut ReduceContext<'_>) -> T,
    ) -> (T, Option<ScopeToken>) {
        let mut entry = PendingEntry {
            collection,
            revision,
            index,
            resolve,
            token: None,
        };
        let mut child = self.reborrow().in_scope(collection);
        child.pending = Some(&mut entry);
        let output = operation(&mut child);
        (output, entry.token)
    }

    /// Acquires the child's actual lifetime before mounting or capturing any work.
    #[inline]
    fn resolve_scope(&mut self) -> ScopeToken {
        if let Some(entry) = self.pending.as_deref_mut()
            && self.current_scope == entry.collection
        {
            self.current_scope = *entry.token.get_or_insert_with(|| {
                (entry.resolve)(self.scopes, entry.collection, entry.revision, entry.index)
            });
        }
        self.current_scope
    }

    /// Lends the registry for a child effect after its synchronous selection ends.
    pub(crate) fn scopes_mut(&mut self) -> &mut ScopeRegistry {
        self.scopes
    }

    /// Selects a token already validated by the transaction boundary before user entry.
    pub(crate) fn in_scope(mut self, token: ScopeToken) -> Self {
        self.current_scope = token;
        self
    }

    /// Reports whether the registry still permits installation during this transaction.
    pub(crate) fn installation_is_live(&self) -> bool {
        self.scopes.installation_is_live()
    }

    /// Enters a live scope and restores the previous selection, including during unwinding.
    ///
    /// Scope mutations remain in the registry. Restoring selection does not restore
    /// a retired lifetime or roll back the operation's other changes.
    ///
    /// # Panics
    /// Rejects an inactive token before the callback and propagates callback panics.
    pub(crate) fn with_scope<T>(
        &mut self,
        token: ScopeToken,
        operation: impl FnOnce(&mut Self) -> T,
    ) -> T {
        assert!(
            self.scopes.is_current(token),
            "cannot reduce within an inactive scope"
        );
        let previous = std::mem::replace(&mut self.current_scope, token);
        let guard = ScopeGuard {
            context: self,
            previous,
        };
        operation(&mut *guard.context)
    }

    /// Ends a keyed reservation. An idle row owns no resources, but its
    /// departure still triggers pruning of wrapped work. One actual token
    /// is enough to request pruning when no registered child has left.
    pub(crate) fn leave_entry(&mut self, token: ScopeToken) {
        self.leave(token);
        if self.transitions.is_empty() {
            self.transitions.extend(std::iter::once(token));
        }
    }

    /// Retires a scope subtree and records transitions before lifecycle notifications.
    pub(crate) fn leave(&mut self, token: ScopeToken) {
        let Some(descendants) = self.scopes.retire(token) else {
            return;
        };
        let retired = descendants.iter().copied().chain(std::iter::once(token));
        #[cfg(feature = "diagnostics")]
        {
            self.transitions.extend(retired.clone());
            if let Some(call) = self.lifecycle.as_mut() {
                for token in retired {
                    call.emit(crate::diagnostics::LifecycleKind::Retired {
                        lifetime: token.diagnostic_id(),
                    });
                }
            }
        }
        #[cfg(not(feature = "diagnostics"))]
        self.transitions.extend(retired);
    }
}

/// Lends one keyed selection across nested dependency layers.
struct PendingEntry {
    /// Names the collection that owns the snapshot and this child.
    collection: ScopeToken,
    /// Names this insertion within that snapshot.
    revision: u64,
    /// Identifies a candidate slot; the revision must agree before use.
    index: usize,
    /// Resolves the typed snapshot before a descendant can capture its parent.
    resolve: fn(&mut ScopeRegistry, ScopeToken, u64, usize) -> ScopeToken,
    /// Allows a second reborrow to select the same parent after resolution.
    token: Option<ScopeToken>,
}

/// Restores the context's selected scope without undoing registry mutations.
struct ScopeGuard<'context, 'store> {
    /// Exclusively borrows the context while its temporary scope is selected.
    context: &'context mut ReduceContext<'store>,
    /// Remembers the selection to restore on normal return or unwinding.
    previous: ScopeToken,
}

impl Drop for ScopeGuard<'_, '_> {
    fn drop(&mut self) {
        self.context.current_scope = self.previous;
    }
}

impl fmt::Debug for ReduceContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReduceContext")
            .field("now", &self.now)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
ordinary_test_items! {
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Arc;

    use super::{DependencyKey, DependencyValues, ReduceContext};
    use crate::MonotonicInstant;
    use crate::store::scope::{ScopeIdentity, ScopeRegistry, ScopeSlot};

    #[test]
    fn unit_hints_do_not_transfer_authority_across_registries_or_parents() {
        let mut dependencies = DependencyValues::new();
        let (_first, mut first) = ScopeRegistry::for_test();
        let (_second, mut second) = ScopeRegistry::for_test();
        let mut transitions = crate::store::scope::ScopeTransitionBatch::default();
        let mut slot = ScopeSlot::new();
        let original = ReduceContext::new(
            &mut dependencies,
            MonotonicInstant::ZERO,
            &mut first,
            &mut transitions,
        ).mount_unit(&mut slot);

        let (_third, mut third) = ScopeRegistry::for_test();
        let mut keyed = ReduceContext::new(
            &mut dependencies,
            MonotonicInstant::ZERO,
            &mut third,
            &mut transitions,
        );
        let key = keyed.mount(ReduceContext::node(&mut slot), ScopeIdentity::new(()));
        assert_eq!(key, original);
        assert_ne!(keyed.mount_unit(&mut slot), key);
        slot.remember_unit(original);

        let mut context = ReduceContext::new(
            &mut dependencies,
            MonotonicInstant::ZERO,
            &mut second,
            &mut transitions,
        );
        let unrelated = context.mount_unit(&mut ScopeSlot::new());
        assert_eq!(original, unrelated, "token numbers collide across Stores");
        let other = context.mount_unit(&mut slot);
        assert_ne!(other, unrelated);
        assert_eq!(context.mount_unit(&mut slot), other);
        let nested = context.with_scope(unrelated, |context| context.mount_unit(&mut slot));
        assert_ne!(nested, other);
        assert_eq!(context.mount_unit(&mut slot), other);
        context.leave(other);
        assert_ne!(context.mount_unit(&mut slot), other);
        assert_eq!(context.with_scope(unrelated, |context| context.mount_unit(&mut slot)), nested);
    }

    #[test]
    fn nested_scope_panics_restore_selection_without_undoing_retirement() {
        let mut dependencies = DependencyValues::new();
        let (_scopes_lifecycle, mut scopes) = ScopeRegistry::for_test();
        let root_token = scopes.root();
        let mut transitions = crate::store::scope::ScopeTransitionBatch::default();
        let mut context = ReduceContext::new(
            &mut dependencies,
            MonotonicInstant::ZERO,
            &mut scopes,
            &mut transitions,
        );
        let outer = context.mount(
            ReduceContext::node(&mut ScopeSlot::new()),
            ScopeIdentity::unit(),
        );
        let mut retired_inner = None;

        let panic = catch_unwind(AssertUnwindSafe(|| {
            context.with_scope(outer, |context| {
                assert_eq!(context.current_scope, outer);
                let inner = context.mount(
                    ReduceContext::node(&mut ScopeSlot::new()),
                    ScopeIdentity::unit(),
                );
                let panic = catch_unwind(AssertUnwindSafe(|| {
                    context.with_scope(inner, |context| {
                        assert_eq!(context.current_scope, inner);
                        context.leave(inner);
                        panic!("inner scope panic");
                    });
                }))
                .expect_err("inner callback panic must propagate");
                assert_eq!(panic.downcast_ref::<&str>(), Some(&"inner scope panic"));
                assert_eq!(context.current_scope, outer);
                assert!(!context.scopes().is_current(inner));
                retired_inner = Some(inner);
                panic!("outer scope panic");
            });
        }))
        .expect_err("outer callback panic must propagate");

        assert_eq!(panic.downcast_ref::<&str>(), Some(&"outer scope panic"));
        assert_eq!(context.current_scope, root_token);
        assert!(context.scopes().is_current(outer));
        assert!(context.scopes().is_current(root_token));
        assert!(transitions.contains(retired_inner.expect("inner callback ran")));
        assert!(!transitions.contains(outer));
    }

    #[test]
    fn inactive_scope_rejects_the_callback_without_changing_selection() {
        let mut dependencies = DependencyValues::new();
        let (_scopes_lifecycle, mut scopes) = ScopeRegistry::for_test();
        let root_token = scopes.root();
        let mut transitions = crate::store::scope::ScopeTransitionBatch::default();
        let mut context = ReduceContext::new(
            &mut dependencies,
            MonotonicInstant::ZERO,
            &mut scopes,
            &mut transitions,
        );
        let retired = context.mount(
            ReduceContext::node(&mut ScopeSlot::new()),
            ScopeIdentity::unit(),
        );
        context.leave(retired);
        let mut callback_ran = false;
        let panic = catch_unwind(AssertUnwindSafe(|| {
            context.with_scope(retired, |_| callback_ran = true);
        }))
        .expect_err("retired scope must be rejected");

        assert_eq!(
            panic.downcast_ref::<&str>(),
            Some(&"cannot reduce within an inactive scope"),
        );
        assert!(!callback_ran);
        assert_eq!(context.current_scope, root_token);
        assert!(context.scopes().is_current(root_token));
    }

    #[test]
    fn dependency_override_preserves_root_transitions_and_releases_resources() {
        struct Resource;
        impl DependencyKey for Resource {
            type Value = Arc<()>;
        }

        let stored = Arc::new(());
        let stored_weak = Arc::downgrade(&stored);
        let override_value = Arc::new(());
        let override_weak = Arc::downgrade(&override_value);
        let mut dependencies = DependencyValues::new();
        dependencies.set::<Resource>(stored);
        let (_scopes_lifecycle, mut scopes) = ScopeRegistry::for_test();
        let root_token = scopes.root();
        let mut root_transitions = crate::store::scope::ScopeTransitionBatch::default();
        let mut root = ReduceContext::new(
            &mut dependencies,
            MonotonicInstant::ZERO,
            &mut scopes,
            &mut root_transitions,
        );
        let first = root.mount(
            ReduceContext::node(&mut ScopeSlot::new()),
            ScopeIdentity::unit(),
        );
        let second = root.mount(
            ReduceContext::node(&mut ScopeSlot::new()),
            ScopeIdentity::unit(),
        );
        root.leave(first);

        root.with_dependency_override::<Resource, _>(override_value, |child| {
            assert_eq!(Arc::strong_count(child.dependency::<Resource>()), 1);
            child.leave(second);
        });

        assert!(override_weak.upgrade().is_none());
        assert_eq!(root.current_scope, root_token);
        assert!(Arc::ptr_eq(
            root.dependency::<Resource>(),
            &stored_weak.upgrade().unwrap(),
        ));
        let transitions = root_transitions;
        assert!(transitions.contains(first));
        assert!(transitions.contains(second));
        assert!(!transitions.contains(root_token));
        assert!(scopes.is_current(root_token));
        assert!(!scopes.is_current(first));
        assert!(!scopes.is_current(second));
        drop(transitions);
        drop(scopes);
        drop(dependencies);
        assert!(stored_weak.upgrade().is_none());
    }
}
}
