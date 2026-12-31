//! Checks that a removed key cannot affect a replacement or a surviving row.

use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use indexmap::map::raw_entry_v1::RawEntryApiV1;

use super::{KeyedLifecycle, KeyedSnapshot, KeyedState};
use crate::store::scope::{ScopeRegistry, ScopeTransitionBatch};
use crate::{DependencyValues, MonotonicInstant, ReduceContext};

/// Models an ID whose owner can change it after removing its row.
struct DetachedId {
    /// The value used by copies that share the key.
    value: Arc<AtomicUsize>,
    /// A copy of the collection may own its own storage for the same ID.
    copy_value: Arc<AtomicBool>,
    /// When cloned, update a different key that no longer belongs to the collection.
    change_on_clone: Option<Arc<AtomicUsize>>,
}

impl DetachedId {
    fn new(value: usize) -> Self {
        Self {
            value: Arc::new(AtomicUsize::new(value)),
            copy_value: Arc::default(),
            change_on_clone: None,
        }
    }

    fn value(&self) -> usize {
        self.value.load(Ordering::Relaxed)
    }
}

impl Clone for DetachedId {
    fn clone(&self) -> Self {
        if let Some(detached) = &self.change_on_clone {
            detached.store(self.value(), Ordering::Relaxed);
        }
        Self {
            value: if self.copy_value.load(Ordering::Relaxed) {
                Arc::new(AtomicUsize::new(self.value()))
            } else {
                Arc::clone(&self.value)
            },
            copy_value: Arc::clone(&self.copy_value),
            change_on_clone: self.change_on_clone.clone(),
        }
    }
}

impl PartialEq for DetachedId {
    fn eq(&self, other: &Self) -> bool {
        self.value() == other.value()
    }
}

impl Eq for DetachedId {}

impl Hash for DetachedId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Let distinct IDs collide without depending on the map's random seed.
        (self.value() % 1024).hash(state);
    }
}

#[test]
fn a_pending_child_reply_after_copy_targets_its_own_insertion() {
    check_pending_reply(true);
    check_pending_reply(false);
}

fn check_pending_reply(switch_in_parent: bool) {
    use crate::effect::{Program, RuntimeLeaf};
    use crate::{Effect, KeyedAction, KeyedActionPath, KeyedStatePath, Reduce, Reducer};
    type Rows = KeyedState<DetachedId, u8>;
    type Action = KeyedAction<DetachedId, u8>;

    let first = DetachedId::new(1);
    let sibling = if switch_in_parent { 1025 } else { 2 };
    let mut rows = Rows::from_iter([(first.clone(), 0), (DetachedId::new(sibling), 0)]);
    let parent_id = first.clone();
    let mut reducer = super::for_each(
        Reduce::new(move |rows: &mut Rows, action: &Action, _| {
            if switch_in_parent && *action.action() == 1 {
                // Switch after the child has created its effect. The shape
                // and insertion stamps stay identical across this assignment.
                parent_id.copy_value.store(true, Ordering::Relaxed);
                *rows = rows.clone();
                parent_id.value.store(1025, Ordering::Relaxed);
            }
            Effect::none()
        }),
        KeyedStatePath::new(|state| state, |state| state),
        KeyedActionPath::new(|action: &Action| Some(action), core::convert::identity),
        Reduce::new(|state: &mut u8, action: &u8, _| {
            *state += *action;
            Effect::future(async { Some(5) })
        }),
    );
    let mut dependencies = DependencyValues::new();
    let (_owner, mut scopes) = ScopeRegistry::for_test();
    let mut transitions = ScopeTransitionBatch::default();
    let mut context = ReduceContext::new(
        &mut dependencies,
        MonotonicInstant::ZERO,
        &mut scopes,
        &mut transitions,
    );
    let action = Action::new(DetachedId::new(1), 1);
    let Program::Merge(mut children) = reducer.reduce(&mut rows, &action, &mut context).program
    else {
        panic!("the child should return a delayed reply");
    };
    let effect = children.pop().unwrap();
    let scope = effect.scope.unwrap();
    let Program::Runtime(RuntimeLeaf::Future(reply)) = effect.program else {
        panic!("the reply should not run before the collection switches");
    };
    if !switch_in_parent {
        first.copy_value.store(true, Ordering::Relaxed);
        let mut copy = rows.clone();
        rows.clear();
        first.value.store(1025, Ordering::Relaxed);
        copy.remove(&DetachedId::new(2)).unwrap();
        copy.insert(DetachedId::new(1025), 0);
        reducer.lifecycle.reconcile(&copy, &mut context);
        rows = copy;
    }
    assert!(context.scopes_mut().is_current(scope));
    let output = futures_executor::block_on(reply).unwrap();
    drop(reducer.reduce(&mut rows, &output, &mut context));
    assert_eq!(
        (
            rows.get(&DetachedId::new(1)),
            rows.get(&DetachedId::new(1025))
        ),
        (Some(&6), Some(&0))
    );
}

#[test]
fn copying_a_collection_does_not_break_a_run_of_consecutive_insertions() {
    let mut rows = KeyedState::from_iter([(1_u64, ())]);
    let first = rows.entry_stamp(&1).unwrap().revision;
    let copy = rows.clone();
    rows.insert(2, ());
    assert_eq!(rows.entry_stamp(&2).unwrap().revision, first + 1);
    assert!(!copy.contains_id(&2));
}

#[test]
fn copying_an_unchanged_collection_keeps_the_scope_but_owns_its_id() {
    let first = DetachedId::new(1);
    let mut rows = KeyedState::from_iter([(first.clone(), ())]);
    let mut lifecycle = KeyedLifecycle::new();
    let mut dependencies = DependencyValues::new();
    let (_owner, mut scopes) = ScopeRegistry::for_test();
    let mut transitions = ScopeTransitionBatch::default();
    let mut context = ReduceContext::new(
        &mut dependencies,
        MonotonicInstant::ZERO,
        &mut scopes,
        &mut transitions,
    );
    let select =
        |snapshot: &KeyedSnapshot<DetachedId>| snapshot.active(&DetachedId::new(1)).unwrap();
    let (_, (old, token, _)) = lifecycle.reconcile_with(&rows, &mut context, select);
    first.copy_value.store(true, Ordering::Relaxed);
    let copy = rows.clone();
    let (_, (fresh, copied, _)) = lifecycle.reconcile_with(&copy, &mut context, select);
    assert_eq!(token, copied);
    rows.clear();
    first.value.store(2, Ordering::Relaxed);
    assert_eq!(old.value(), 2);
    assert_eq!(fresh.value(), 1);
    assert_eq!(
        lifecycle.reconcile_with(&copy, &mut context, select).1.1,
        token
    );

    // The same copy number in another collection doesn't identify this row.
    let mut other = KeyedState::from_iter([(DetachedId::new(1), ())]);
    let replacement = other.clone();
    lifecycle.reconcile(&other, &mut context);
    other.clear();
    let (_, (_, last, _)) = lifecycle.reconcile_with(&replacement, &mut context, select);
    assert_ne!(last, token);
    assert!(!scopes.is_current(token));
    assert!(scopes.is_current(last));
}

#[test]
fn a_detached_id_cannot_retire_an_insertion_in_an_independent_copy() {
    check_independent_copy(false);
    check_independent_copy(true);
}

fn check_independent_copy(reordered: bool) {
    let first = DetachedId::new(1);
    let second = DetachedId::new(2);
    let mut rows = KeyedState::from_iter([(first.clone(), ()), (second.clone(), ())]);
    if reordered {
        rows.insert(DetachedId::new(7), ());
    }
    let mut lifecycle = KeyedLifecycle::new();
    let mut dependencies = DependencyValues::new();
    let (_owner, mut scopes) = ScopeRegistry::for_test();
    let mut transitions = ScopeTransitionBatch::default();
    let mut context = ReduceContext::new(
        &mut dependencies,
        MonotonicInstant::ZERO,
        &mut scopes,
        &mut transitions,
    );
    let tokens = |snapshot: &KeyedSnapshot<DetachedId>| {
        [1, 2, 1025].map(|id| snapshot.active(&DetachedId::new(id)).map(|entry| entry.1))
    };
    let (_, [kept, removed, _]) = lifecycle.reconcile_with(&rows, &mut context, tokens);

    first.copy_value.store(true, Ordering::Relaxed);
    let mut copy = rows.clone();
    if reordered {
        copy.move_index(0, 2);
    }
    rows.clear();
    first.value.store(1025, Ordering::Relaxed);
    copy.remove(&second).unwrap();
    copy.insert(DetachedId::new(1025), ());

    let (_, [current, missing, added]) = lifecycle.reconcile_with(&copy, &mut context, tokens);
    assert_eq!(current, kept);
    assert!(missing.is_none());
    assert_ne!(added, kept);
    assert_ne!(added, removed);
    assert!(scopes.is_current(kept.unwrap()));
    assert!(scopes.is_current(added.unwrap()));
    assert!(!scopes.is_current(removed.unwrap()));
}

#[test]
fn detached_id_changing_during_clone_cannot_keep_its_old_lifetime() {
    let old = DetachedId::new(1);
    let mut rows = KeyedState::from_iter([(old.clone(), ())]);
    let mut lifecycle = KeyedLifecycle::new();
    let mut dependencies = DependencyValues::new();
    let (_owner, mut scopes) = ScopeRegistry::for_test();
    let mut transitions = ScopeTransitionBatch::default();
    let mut context = ReduceContext::new(
        &mut dependencies,
        MonotonicInstant::ZERO,
        &mut scopes,
        &mut transitions,
    );
    let (_, token) = lifecycle.reconcile_with(&rows, &mut context, |snapshot| {
        snapshot.active(&old).unwrap().1
    });
    rows.clear();
    let mut replacement = DetachedId::new(1025);
    replacement.change_on_clone = Some(Arc::clone(&old.value));
    rows.insert(replacement, ());
    assert_eq!(old.value(), 1);
    let (_, current) = lifecycle.reconcile_with(&rows, &mut context, |snapshot| {
        snapshot.active(&DetachedId::new(1025)).unwrap().1
    });
    assert_eq!(old.value(), 1025);
    assert!(!scopes.is_current(token));
    assert!(scopes.is_current(current));
}

#[test]
fn detached_id_replacement_stays_reachable_after_growth() {
    let old = DetachedId::new(1);
    let mut rows = KeyedState::from_iter([(old.clone(), ())]);
    let mut lifecycle = KeyedLifecycle::new();
    let mut dependencies = DependencyValues::new();
    let (_owner, mut scopes) = ScopeRegistry::for_test();
    let mut transitions = ScopeTransitionBatch::default();
    let mut context = ReduceContext::new(
        &mut dependencies,
        MonotonicInstant::ZERO,
        &mut scopes,
        &mut transitions,
    );
    let (_, replacement) = lifecycle.reconcile_with(&rows, &mut context, |snapshot| {
        let map = &snapshot.entries;
        (2..1024)
            .map(DetachedId::new)
            .find(|id| {
                let hash = map.hasher().hash_one(id);
                map.raw_entry_v1().from_hash(hash, |_| true).is_none()
            })
            .unwrap()
    });
    rows.remove(&old).unwrap();
    old.value.store(replacement.value(), Ordering::Relaxed);
    rows.insert(replacement.clone(), ());
    let select = |snapshot: &KeyedSnapshot<DetachedId>| snapshot.active(&replacement).map(|v| v.1);
    let (_, current) = lifecycle.reconcile_with(&rows, &mut context, select);
    assert!(current.is_some());
    rows.insert(DetachedId::new(0), ());
    assert_eq!(
        lifecycle.reconcile_with(&rows, &mut context, select).1,
        current
    );
}

#[test]
fn detached_id_cannot_displace_a_live_sibling_during_a_scan() {
    // The sibling can be the last row swapped into the hole or stay
    // in place as another row moves past it.
    for with_tail in [false, true] {
        let pair = [DetachedId::new(1), DetachedId::new(1025)];
        let mut rows = KeyedState::from_iter(pair.iter().cloned().map(|id| (id, ())));
        if with_tail {
            rows.insert(DetachedId::new(7), ());
        }
        let mut lifecycle = KeyedLifecycle::new();
        let mut dependencies = DependencyValues::new();
        let (_owner, mut scopes) = ScopeRegistry::for_test();
        let mut transitions = ScopeTransitionBatch::default();
        let mut context = ReduceContext::new(
            &mut dependencies,
            MonotonicInstant::ZERO,
            &mut scopes,
            &mut transitions,
        );
        let (_, (old, kept, token)) = lifecycle.reconcile_with(&rows, &mut context, |snapshot| {
            let map = &snapshot.entries;
            let hash = map.hasher().hash_one(&pair[0]);
            let (first, _) = map
                .raw_entry_v1()
                .from_hash(hash, |key| key.value() % 1024 == 1)
                .unwrap();
            let kept = pair.iter().find(|id| *id != first.as_ref()).unwrap();
            (
                first.as_ref().clone(),
                kept,
                snapshot.active(kept).unwrap().1,
            )
        });
        rows.remove(&old).unwrap();
        old.value.store(kept.value(), Ordering::Relaxed);
        rows.insert(DetachedId::new(2), ());
        rows.insert(DetachedId::new(3), ());
        let (_, current) = lifecycle.reconcile_with(&rows, &mut context, |snapshot| {
            snapshot.active(kept).unwrap().1
        });
        assert_eq!(current, token);
        assert!(scopes.is_current(token));
    }
}
