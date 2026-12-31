//! Checks that a removed key cannot affect a replacement or a surviving row.

use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use indexmap::map::raw_entry_v1::RawEntryApiV1;

use super::{KeyedLifecycle, KeyedSnapshot, KeyedState};
use crate::store::scope::{ScopeRegistry, ScopeTransitionBatch};
use crate::{DependencyValues, MonotonicInstant, ReduceContext};

/// Models an ID whose owner can change it after removing its row.
struct DetachedId {
    /// The value used by all copies of this key.
    value: Arc<AtomicUsize>,
    /// When cloned, update a different key that no longer belongs to the collection.
    change_on_clone: Option<Arc<AtomicUsize>>,
}

impl DetachedId {
    fn new(value: usize) -> Self {
        Self {
            value: Arc::new(AtomicUsize::new(value)),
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
            value: Arc::clone(&self.value),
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
