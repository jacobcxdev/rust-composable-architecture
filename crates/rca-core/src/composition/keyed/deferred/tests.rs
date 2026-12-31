//! Compares reserved identities with the original immediate installation order.

use super::super::{KeyedLifecycle, KeyedSnapshot};
use super::{
    BLOCK_LEN, Block, Installation, KeyedState, ReduceContext, ScopeRegistry, ScopeToken, resolve,
};
use crate::store::scope::{ScopeIdentity, ScopeSlot, ScopeTransitionBatch};
use crate::{DependencyValues, MonotonicInstant};

/// Runs the same edits with immediate and delayed installation. Return both
/// early effect owners and the final sibling order, not just the public rows.
fn owners(defer: bool) -> Vec<ScopeToken> {
    let mut rows = KeyedState::new();
    let mut lifecycle = KeyedLifecycle::<usize>::new();
    let mut dependencies = DependencyValues::new();
    let (_owner, mut scopes) = ScopeRegistry::for_test();
    let mut transitions = ScopeTransitionBatch::default();
    let mut context = ReduceContext::new(
        &mut dependencies,
        MonotonicInstant::ZERO,
        &mut scopes,
        &mut transitions,
    );
    let mut observed = Vec::new();
    let mut reconcile = |rows: &KeyedState<usize, ()>, context: &mut ReduceContext<'_>| {
        lifecycle.reconcile_inner(rows, context, defer, |_| ()).0
    };
    let collection = reconcile(&rows, &mut context);
    // No child reached the Store between these two empty snapshots.
    rows.insert(0, ());
    rows.clear();
    assert_eq!(collection, reconcile(&rows, &mut context));
    assert_eq!(context.scopes().child_count(collection), 0);
    let last = BLOCK_LEN * 2 + 7;
    for id in 0..=last {
        if id == 2 {
            // This advances only the shared lineage, not the Store.
            rows.clone().insert(last + 1, ());
        }
        if id == BLOCK_LEN + 2 {
            // This advances only the Store, not the collection.
            observed.push(context.mount(
                ReduceContext::node(&mut ScopeSlot::new()),
                ScopeIdentity::unit(),
            ));
        }
        rows.insert(id, ());
        assert_eq!(collection, reconcile(&rows, &mut context));
    }
    for id in [last, BLOCK_LEN + 2, 2, 0, last] {
        let token = if defer {
            let revision = rows.entry_stamp(&id).unwrap().revision;
            resolve::<usize>(context.scopes_mut(), collection, revision, id)
        } else {
            context
                .scope_cache::<KeyedSnapshot<usize>>(collection)
                .unwrap()
                .active(&id)
                .unwrap()
                .1
        };
        assert_eq!(context.scopes().parent(token), Some(collection));
        observed.push(token);
    }
    assert_eq!(observed[1], observed[5]);
    for id in [last, 0, BLOCK_LEN + 1, 2] {
        rows.remove(&id).unwrap();
        reconcile(&rows, &mut context);
    }
    for (index, token) in observed.iter().enumerate() {
        assert_eq!(
            context.scopes().is_current(*token),
            index == 0 || index == 2
        );
    }
    rows.move_index(0, rows.len() - 1);
    reconcile(&rows, &mut context);
    // Replace, insert, and retire in one scan after the order has changed.
    rows.remove(&(BLOCK_LEN + 2)).unwrap();
    rows.insert(BLOCK_LEN + 2, ());
    rows.insert(last + 1, ());
    rows.remove(&4).unwrap();
    reconcile(&rows, &mut context);
    assert!(!context.scopes().is_current(observed[2]));
    if defer {
        // Visiting every child in reverse lets us compare the complete
        // retirement sequence with immediate installation.
        for (id, stamp) in rows.entry_stamps().rev() {
            let snapshot = context
                .scope_cache::<KeyedSnapshot<usize>>(collection)
                .unwrap();
            let (super::Route::Deferred(index), _) = snapshot.route(&rows, id).unwrap() else {
                panic!("the first child must not activate its siblings");
            };
            resolve::<usize>(context.scopes_mut(), collection, stamp.revision, index);
        }
    }
    observed.extend(context.scopes_mut().leave(collection));
    observed
}

#[test]
fn gaps_repeated_effects_moves_and_replacements_preserve_the_original_owners() {
    assert_eq!(owners(true), owners(false));
}

#[test]
fn scalar_keys_leave_idle_siblings_uninstalled() {
    fn check<Id: Eq + super::Hash + Copy + Send + Sync + 'static>(first: Id, second: Id) {
        let mut rows = KeyedState::new();
        rows.insert(first, ());
        rows.insert(second, ());
        let (_owner, mut scopes) = ScopeRegistry::for_test();
        let mut dependencies = DependencyValues::new();
        let mut transitions = ScopeTransitionBatch::default();
        let mut context = ReduceContext::new(
            &mut dependencies,
            MonotonicInstant::ZERO,
            &mut scopes,
            &mut transitions,
        );
        let mut lifecycle = KeyedLifecycle::new();
        let (collection, route) =
            lifecycle.reconcile_inner(&rows, &mut context, super::eligible::<Id>(), |snapshot| {
                snapshot.route(&rows, &second)
            });
        let Some((super::Route::Deferred(index), stamp)) = route else {
            panic!("a scalar key should not install its siblings");
        };
        assert_eq!(context.scopes().child_count(collection), 0);
        let token = resolve::<Id>(context.scopes_mut(), collection, stamp.revision, index);
        assert_eq!(context.scopes_mut().leave(collection), [token, collection]);
    }

    check(u64::MIN, u64::MAX);
    check(i64::MIN, i64::MAX);
    check(usize::MIN, usize::MAX);
    check(u32::MIN, u32::MAX);
    check(i32::MIN, i32::MAX);
    check(isize::MIN, isize::MAX);
    check(u16::MIN, u16::MAX);
    check(i16::MIN, i16::MAX);
    check(u8::MIN, u8::MAX);
    check(i8::MIN, i8::MAX);
    check(u128::MIN, u128::MAX);
    check(i128::MIN, i128::MAX);
    check(char::MIN, char::MAX);
}

#[test]
fn a_run_cannot_wrap_either_identity() {
    let (_owner, mut scopes) = ScopeRegistry::for_test();
    let token = scopes.reserve_token();
    let near_last_revision = Installation {
        revision: u64::MAX - 1,
        token,
    };
    assert!(near_last_revision.offset(2).is_none());

    // Tokens encode the diagnostic ID plus one. The final two IDs still
    // form a run, but extending it must not produce a new root token.
    let near_last_token = Installation {
        revision: 1,
        token: token
            .checked_offset(u64::MAX - 2 - token.diagnostic_id())
            .unwrap(),
    };
    let last = near_last_token.offset(1).unwrap();
    assert_eq!(last.token.diagnostic_id(), u64::MAX - 1);
    assert!(near_last_token.offset(2).is_none());
}

#[test]
fn removing_near_the_last_revision_preserves_every_remaining_pair() {
    let (_owner, mut scopes) = ScopeRegistry::for_test();
    let mut issued = |revision| Installation {
        revision,
        token: scopes.reserve_token(),
    };
    let mut block = Block::new(issued(1));
    let mut expected = Vec::new();
    for id in 0..6 {
        let entry = issued(u64::MAX - 6 + id);
        block.push(id, entry);
        expected.push((id, entry));
    }
    for offset in [0, 4, 1, 0] {
        block.remove(offset);
        expected.remove(offset);
    }
    let entry = issued(17);
    block.push(77, entry);
    expected.push((77, entry));
    assert!(block.drain().eq(expected));
}

#[test]
fn a_front_removal_keeps_later_blocks_compact() {
    let last = 2 * BLOCK_LEN;
    let mut rows: KeyedState<usize, ()> = (0..=last).map(|id| (id, ())).collect();
    let (_owner, mut scopes) = ScopeRegistry::for_test();
    let mut dependencies = DependencyValues::new();
    let mut transitions = ScopeTransitionBatch::default();
    let mut context = ReduceContext::new(
        &mut dependencies,
        MonotonicInstant::ZERO,
        &mut scopes,
        &mut transitions,
    );
    let mut lifecycle = KeyedLifecycle::new();
    let (collection, ()) = lifecycle.reconcile_inner(&rows, &mut context, true, |_| ());
    let tail = rows.entry_stamp(&last).unwrap().revision;
    let removed = resolve::<usize>(context.scopes_mut(), collection, tail, last);
    rows.remove(&last).unwrap();
    lifecycle.reconcile_inner(&rows, &mut context, true, |_| ());
    assert!(!context.scopes().is_current(removed));
    let stamp = rows.entry_stamp(&BLOCK_LEN).unwrap().revision;
    rows.remove(&0).unwrap();
    lifecycle.reconcile_inner(&rows, &mut context, true, |_| ());
    let selected = resolve::<usize>(context.scopes_mut(), collection, stamp, BLOCK_LEN - 1);
    let snapshot = context
        .scope_cache::<KeyedSnapshot<usize>>(collection)
        .unwrap();
    let super::Tracking::Packed(entries) = &snapshot.tracking else {
        panic!("end removals should not build an index");
    };
    assert_eq!(entries.rows.len(), 2);
    assert!(snapshot.entries.is_empty());
    assert_eq!(
        context.scopes_mut().leave(collection),
        [selected, collection]
    );
}

#[test]
fn removing_a_moved_child_after_a_revision_gap_retires_only_its_reservation() {
    let mut rows = KeyedState::new();
    rows.insert(0_usize, ());
    // The sibling spends enough revisions to put the original-position
    // hint outside every block in this branch.
    rows.clone().extend((1..=BLOCK_LEN).map(|id| (id, ())));
    rows.insert(1, ());
    rows.insert(2, ());
    let (_owner, mut scopes) = ScopeRegistry::for_test();
    let mut dependencies = DependencyValues::new();
    let mut transitions = ScopeTransitionBatch::default();
    let mut context = ReduceContext::new(
        &mut dependencies,
        MonotonicInstant::ZERO,
        &mut scopes,
        &mut transitions,
    );
    let mut lifecycle = KeyedLifecycle::new();
    let (collection, ()) = lifecycle.reconcile_inner(&rows, &mut context, true, |_| ());
    let [retained, removed] = [0, 1].map(|id| {
        let revision = rows.entry_stamp(&id).unwrap().revision;
        resolve::<usize>(context.scopes_mut(), collection, revision, id)
    });
    rows.move_index(1, 0);
    lifecycle.reconcile_inner(&rows, &mut context, true, |_| ());
    rows.remove(&1).unwrap();
    lifecycle.reconcile_inner(&rows, &mut context, true, |snapshot| {
        assert!(snapshot.route(&rows, &1).is_none());
    });
    assert!(!context.scopes().is_current(removed));
    assert_eq!(
        context.scopes_mut().leave(collection),
        [retained, collection]
    );
}

#[test]
fn a_move_preserves_work_but_rebuilding_the_same_rows_retires_it() {
    let make_rows = || KeyedState::from_iter([(1_usize, ()), (2, ())]);
    let mut rows = make_rows();
    let (_owner, mut scopes) = ScopeRegistry::for_test();
    let mut dependencies = DependencyValues::new();
    let mut transitions = ScopeTransitionBatch::default();
    let mut context = ReduceContext::new(
        &mut dependencies,
        MonotonicInstant::ZERO,
        &mut scopes,
        &mut transitions,
    );
    let mut lifecycle = KeyedLifecycle::new();
    let mut select = |rows: &KeyedState<usize, ()>| {
        let (collection, route) = lifecycle.reconcile_inner(rows, &mut context, true, |snapshot| {
            snapshot.route(rows, &1)
        });
        let Some((super::Route::Deferred(index), stamp)) = route else {
            panic!("the selected row must keep its reservation");
        };
        resolve::<usize>(context.scopes_mut(), collection, stamp.revision, index)
    };

    let original = select(&rows);
    rows.move_index(0, 1);
    assert_eq!(select(&rows), original);

    // The new collection assigns the same numeric revision to the same ID.
    // Only its origin distinguishes this insertion from the previous one.
    let replacement = select(&make_rows());
    assert_ne!(replacement, original);
    assert!(!scopes.is_current(original));
    assert!(scopes.is_current(replacement));
}

#[test]
fn reordered_first_use_keeps_its_reservation_even_when_later_scans_fail() {
    let mut rows: KeyedState<usize, ()> = (0..3).map(|id| (id, ())).collect();
    rows.move_index(2, 0);
    let (_owner, mut scopes) = ScopeRegistry::for_test();
    let mut dependencies = DependencyValues::new();
    let mut transitions = ScopeTransitionBatch::default();
    let mut context = ReduceContext::new(
        &mut dependencies,
        MonotonicInstant::ZERO,
        &mut scopes,
        &mut transitions,
    );
    let mut lifecycle = KeyedLifecycle::new();
    let (collection, expected) = lifecycle.reconcile_inner(&rows, &mut context, true, |snapshot| {
        let super::Tracking::Packed(entries) = &snapshot.tracking else {
            panic!("only reservations are needed before the first action");
        };
        entries.rows[0].at(1).token
    });

    // ID 0 now lives at public index 2 but was installed second and has
    // a revision older than the first row. Neither position hint can match.
    rows.move_index(1, 2);
    lifecycle.reconcile_inner(&rows, &mut context, true, |_| ());
    let revision = rows.entry_stamp(&0).unwrap().revision;
    for _ in 0..2 {
        let snapshot = context
            .scope_cache::<KeyedSnapshot<usize>>(collection)
            .unwrap();
        let (super::Route::Deferred(index), _) = snapshot.route(&rows, &0).unwrap() else {
            panic!("a move must not install idle siblings");
        };
        let selected = resolve::<usize>(context.scopes_mut(), collection, revision, index);
        assert_eq!(selected, expected);
    }

    let mut snapshot = context
        .take_scope_cache::<KeyedSnapshot<usize>>(collection)
        .unwrap();
    assert!(matches!(snapshot.tracking, super::Tracking::Indexed));
    snapshot.epoch = u64::MAX;
    context.put_scope_cache(collection, snapshot);
    rows.clear();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        lifecycle.reconcile_inner(&rows, &mut context, true, |_| ());
    }));
    assert!(result.is_err());
    assert!(
        context
            .scope_cache::<KeyedSnapshot<usize>>(collection)
            .is_none()
    );
    assert!(context.scopes().is_current(expected));
    assert_eq!(
        context.scopes_mut().leave(collection),
        [expected, collection]
    );
}

#[test]
fn a_page_keeps_the_prefix_but_a_divergent_clone_retires_it() {
    let mut rows: KeyedState<usize, ()> = (0..BLOCK_LEN).map(|id| (id, ())).collect();
    let mut other = rows.clone();
    let (_owner, mut scopes) = ScopeRegistry::for_test();
    let mut dependencies = DependencyValues::new();
    let mut transitions = ScopeTransitionBatch::default();
    let mut context = ReduceContext::new(
        &mut dependencies,
        MonotonicInstant::ZERO,
        &mut scopes,
        &mut transitions,
    );
    let mut lifecycle = KeyedLifecycle::new();
    let (collection, ()) = lifecycle.reconcile_inner(&rows, &mut context, true, |_| ());
    for id in BLOCK_LEN..2 * BLOCK_LEN {
        rows.insert(id, ());
    }
    lifecycle.reconcile_inner(&rows, &mut context, true, |snapshot| {
        assert!(matches!(snapshot.tracking, super::Tracking::Packed(_)));
        assert!(snapshot.entries.is_empty());
    });
    // A sibling allocation breaks the revision run. The retained prefix
    // still agrees and the current page should not need a separate index.
    rows.clone().insert(4 * BLOCK_LEN, ());
    rows.try_insert_at(rows.len(), 2 * BLOCK_LEN, ()).unwrap();
    lifecycle.reconcile_inner(&rows, &mut context, true, |snapshot| {
        assert!(matches!(snapshot.tracking, super::Tracking::Packed(_)));
        assert!(snapshot.entries.is_empty());
    });

    let activate = |id, context: &mut ReduceContext<'_>| {
        let stamp = rows.entry_stamp(&id).unwrap();
        resolve::<usize>(context.scopes_mut(), collection, stamp.revision, id)
    };
    let retained = activate(0, &mut context);
    let replaced = activate(BLOCK_LEN, &mut context);
    for id in BLOCK_LEN..=3 * BLOCK_LEN {
        other.insert(id, ());
    }
    // The gap now spans the whole collection, so only the prefix can match.
    rows.try_insert_at(rows.len(), 2 * BLOCK_LEN + 1, ())
        .unwrap();
    lifecycle.reconcile_inner(&rows, &mut context, true, |snapshot| {
        assert!(matches!(snapshot.tracking, super::Tracking::Packed(_)));
    });
    // The longer branch has an older structural revision.
    lifecycle.reconcile_inner(&other, &mut context, true, |_| ());
    assert!(context.scopes().is_current(retained));
    assert!(!context.scopes().is_current(replaced));
    assert_eq!(
        context.scopes_mut().leave(collection),
        [retained, collection]
    );
}
