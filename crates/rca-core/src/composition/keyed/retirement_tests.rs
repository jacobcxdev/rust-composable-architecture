//! Checks ownership and retirement order for effects and keys in nested rows.

use std::hash::{Hash, Hasher};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};

use super::{KeyedState, for_each};
use crate::effect::Program;
use crate::store::scope::{ScopeRegistry, ScopeTransitionBatch};
use crate::{
    ActionPath, DependencyKey, DependencyValues, Effect, KeyedAction, KeyedActionPath,
    KeyedStatePath, MonotonicInstant, OptionalStatePath, Reduce, ReduceContext, Reducer, if_some,
};

/// The state and the nested lifetime share this key. Only the last owner logs its release.
struct NestedKey {
    /// Identifies the outer row without depending on its current position.
    row: u8,
    /// Records releases across rows in the same reduction.
    releases: Arc<Mutex<Vec<u8>>>,
}

impl PartialEq for NestedKey {
    fn eq(&self, other: &Self) -> bool {
        self.row == other.row
    }
}

impl Eq for NestedKey {}

impl Hash for NestedKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.row.hash(state);
    }
}

impl Drop for NestedKey {
    fn drop(&mut self) {
        self.releases.lock().unwrap().push(self.row);
    }
}

/// A nested collection whose last key owner records the release.
type Row = KeyedState<Arc<NestedKey>, ()>;
/// Numbered rows in the optional parent.
type Rows = KeyedState<u8, Row>;

/// Separates starting an effect from installing nested children.
enum RowAction {
    /// Acquire the row's lifetime without touching its children.
    Start,
    /// Visit the nested collection under the same lifetime.
    Visit,
}

/// Changes which row lifetimes survive a parent reduction.
enum Action {
    /// Route an action to one row.
    Row(KeyedAction<u8, RowAction>),
    /// Retire both observed rows together.
    RemoveBoth,
    /// Remove both rows and reinsert the second ID before returning.
    ReplaceSecond,
    /// Retire the enclosing optional parent.
    Close,
}

/// Starts work in one row before either row visits its nested collection.
fn row_reducer() -> impl Reducer<State = Row, Action = RowAction> {
    let mut nested = for_each(
        Reduce::new(|_: &mut Row, (): &(), _| Effect::none()),
        KeyedStatePath::new(|row| row, |row| row),
        KeyedActionPath::new(|(): &()| None, |_| ()),
        Reduce::new(|(): &mut (), (): &(), _| Effect::none()),
    );
    Reduce::new(
        move |row: &mut Row, action: &RowAction, context| match action {
            RowAction::Start => Effect::send(RowAction::Visit),
            RowAction::Visit => nested.reduce(row, &(), context).map(|()| RowAction::Visit),
        },
    )
}

/// Exercises the same two rows through direct removal and enclosing retirement.
fn retirement_order(first: u8, end: &Action) -> Vec<u8> {
    let releases = Arc::new(Mutex::new(Vec::new()));
    let mut rows = Rows::new();
    for row in 1..=2 {
        let key = Arc::new(NestedKey {
            row,
            releases: Arc::clone(&releases),
        });
        rows.insert(row, [(key, ())].into_iter().collect());
    }
    rows.insert(3, Row::new());
    rows.insert(4, Row::new());
    let mut state = Some(rows);

    let collection = for_each(
        Reduce::new(|rows: &mut Rows, action: &Action, _| {
            if matches!(action, Action::RemoveBoth | Action::ReplaceSecond) {
                rows.retain(|id, _| *id > 2);
                if matches!(action, Action::ReplaceSecond) {
                    rows.insert(2, Row::new());
                }
            }
            Effect::none()
        }),
        KeyedStatePath::new(|rows| rows, |rows| rows),
        KeyedActionPath::new(
            |action: &Action| match action {
                Action::Row(row) => Some(row),
                _ => None,
            },
            Action::Row,
        ),
        row_reducer(),
    );
    let mut reducer = if_some(
        Reduce::new(|state: &mut Option<Rows>, action: &Action, _| {
            if matches!(action, Action::Close) {
                *state = None;
            }
            Effect::none()
        }),
        OptionalStatePath::new(Option::as_ref, Option::as_mut),
        ActionPath::new(|action: &Action| Some(action), core::convert::identity),
        collection,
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

    // Issue the effect, then drive both visits explicitly without an executor.
    for (id, action) in [
        (first, RowAction::Start),
        (1, RowAction::Visit),
        (2, RowAction::Visit),
    ] {
        let action = Action::Row(KeyedAction::new(id, action));
        drop(reducer.reduce(&mut state, &action, &mut context));
    }
    assert!(releases.lock().unwrap().is_empty());
    drop(reducer.reduce(&mut state, end, &mut context));
    releases.lock().unwrap().clone()
}

#[test]
fn nested_keys_retire_in_installation_order_even_when_the_second_row_works_first() {
    assert_eq!(retirement_order(2, &Action::RemoveBoth), [1, 2]);
    assert_eq!(retirement_order(2, &Action::Close), [1, 2]);
}

#[test]
fn replaced_row_retires_before_a_missing_sibling_in_the_same_reduction() {
    assert_eq!(retirement_order(1, &Action::ReplaceSecond), [2, 1]);
}

#[test]
fn replacing_a_row_retires_only_the_child_output_in_a_merge() {
    let mut rows = Rows::from_iter([(1, Row::new())]);
    let mut reducer = for_each(
        Reduce::new(|rows: &mut Rows, action: &Action, _| {
            let Action::Row(row) = action else {
                return Effect::none();
            };
            rows.remove(row.id()).unwrap();
            rows.insert(*row.id(), Row::new());
            Effect::send(Action::Close)
        }),
        KeyedStatePath::new(|rows| rows, |rows| rows),
        KeyedActionPath::new(
            |action: &Action| match action {
                Action::Row(row) => Some(row),
                _ => None,
            },
            Action::Row,
        ),
        row_reducer(),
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

    // Replacing a child that returned no work must not retire the parent's reply.
    let visit = Action::Row(KeyedAction::new(1, RowAction::Visit));
    let Program::Merge(effects) = reducer.reduce(&mut rows, &visit, &mut context).program else {
        panic!("expected the parent close");
    };
    let [parent] = effects.as_slice() else {
        panic!("only the parent sends an action");
    };
    assert!(matches!(parent.program, Program::Send(Action::Close)));
    assert!(parent.scope.is_none());

    let start = Action::Row(KeyedAction::new(1, RowAction::Start));
    let effect = reducer.reduce(&mut rows, &start, &mut context);
    assert!(effect.scope.is_none());
    let Program::Merge(effects) = effect.program else {
        panic!("expected both the child visit and the parent close");
    };
    let [child, parent] = effects.as_slice() else {
        panic!("each reducer sends one action");
    };
    let Program::Send(Action::Row(visit)) = &child.program else {
        panic!("the child's mapped visit must come first");
    };
    assert_eq!(*visit.id(), 1);
    assert!(matches!(visit.action(), RowAction::Visit));
    let retired = child.scope.expect("the visit retains its row scope");
    assert!(!scopes.is_current(retired));
    assert!(transitions.contains(retired));
    assert!(matches!(parent.program, Program::Send(Action::Close)));
    assert!(parent.scope.is_none());
}

/// Both levels use scalar keys so neither needs an active child before its first effect.
type Children = KeyedState<u8, ()>;

/// Lets the nested reducer check which dependency environment it received.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Visit {
    /// Return normally from the borrowed context.
    Override,
    /// Unwind while the nested child is selected.
    Interrupt,
    /// Return work under the original context.
    Original,
}

impl DependencyKey for Visit {
    type Value = Self;
}

/// A keyed reducer keeps the child's authority inside its unscoped merge.
fn only_child<A>(effect: &Effect<A>) -> &Effect<A> {
    let Program::Merge(children) = &effect.program else {
        panic!("expected a merged child effect");
    };
    let [child] = children.as_slice() else {
        panic!("only the child produces work");
    };
    child
}

/// Revisit the same child through the original context after the override ends.
fn reentering_row() -> impl Reducer<State = Children, Action = Visit> {
    let mut nested = for_each(
        Reduce::new(|_: &mut Children, _: &KeyedAction<u8, Visit>, _| Effect::none()),
        KeyedStatePath::new(|children| children, |children| children),
        KeyedActionPath::new(
            |action: &KeyedAction<u8, Visit>| Some(action),
            core::convert::identity,
        ),
        Reduce::new(|(): &mut (), visit: &Visit, context| {
            assert_eq!(context.dependency::<Visit>(), visit);
            assert!(*visit != Visit::Interrupt, "interrupted nested visit");
            Effect::send(*visit)
        }),
    );
    Reduce::new(move |children: &mut Children, visit: &Visit, context| {
        let first = catch_unwind(AssertUnwindSafe(|| {
            context.with_dependency_override::<Visit, _>(*visit, |borrowed| {
                nested.reduce(children, &KeyedAction::new(7, *visit), borrowed)
            })
        }));
        let next = nested.reduce(children, &KeyedAction::new(7, Visit::Original), context);
        match first {
            Ok(effect) => {
                assert_eq!(*visit, Visit::Override);
                assert_eq!(only_child(&effect).scope, only_child(&next).scope);
            }
            Err(payload) => {
                assert_eq!(*visit, Visit::Interrupt);
                assert_eq!(
                    payload.downcast_ref::<&str>(),
                    Some(&"interrupted nested visit")
                );
            }
        }
        next.map(|action| action.into_parts().1)
    })
}

/// Both rows use the same nested ID. Removing one must leave the other's work live.
fn check_reentry(visit: Visit) {
    let mut reducer = for_each(
        Reduce::new(
            |_: &mut KeyedState<u8, Children>, _: &KeyedAction<u8, Visit>, _| Effect::none(),
        ),
        KeyedStatePath::new(|rows| rows, |rows| rows),
        KeyedActionPath::new(
            |action: &KeyedAction<u8, Visit>| Some(action),
            core::convert::identity,
        ),
        reentering_row(),
    );
    let children = || [(7, ())].into_iter().collect::<Children>();
    let mut rows = [(1, children()), (2, children())].into_iter().collect();
    let mut dependencies = DependencyValues::new();
    dependencies.set::<Visit>(Visit::Original);
    let (_owner, mut scopes) = ScopeRegistry::for_test();
    let mut transitions = ScopeTransitionBatch::default();
    let mut context = ReduceContext::new(
        &mut dependencies,
        MonotonicInstant::ZERO,
        &mut scopes,
        &mut transitions,
    );
    let mut send = |rows: &mut KeyedState<u8, Children>, id, visit| {
        let effect = reducer.reduce(rows, &KeyedAction::new(id, visit), &mut context);
        let row = only_child(&effect);
        let child = only_child(row);
        (row.scope.unwrap(), child.scope.unwrap())
    };

    let original = send(&mut rows, 1, visit);
    assert_ne!(original.0, original.1);
    assert_eq!(send(&mut rows, 1, Visit::Override), original);
    let sibling = send(&mut rows, 2, Visit::Override);
    rows.remove(&1).unwrap();
    assert_eq!(send(&mut rows, 2, Visit::Override), sibling);
    rows.insert(1, children());
    let replacement = send(&mut rows, 1, Visit::Override);

    for token in [original.0, original.1] {
        assert!(!context.scopes().is_current(token));
    }
    for token in [sibling.0, sibling.1, replacement.0, replacement.1] {
        assert!(context.scopes().is_current(token));
    }
}

#[test]
fn nested_override_and_original_context_share_the_same_child_lifetime() {
    check_reentry(Visit::Override);
}

#[test]
fn caught_nested_panic_restores_the_outer_selection_and_original_dependencies() {
    check_reentry(Visit::Interrupt);
}
