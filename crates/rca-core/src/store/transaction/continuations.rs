//! Holds a single delay in the space otherwise needed by two table headers.
//!
//! The first overlap or general sequence moves pending work to the indexes.
//! Keep those indexes afterwards so repeated bursts can reuse their capacity.

use std::collections::hash_map::{Entry, OccupiedEntry};

use super::{Continuation, EffectLeaves, Sequence, TaskId};
use crate::id_map::IdMap;

/// Retains the next work for each task until the actor harvests it.
pub(in crate::store) enum Continuations<A, E: EffectLeaves<A>, Q> {
    /// A single delay needs only a task ID and its successor.
    Single(Option<(TaskId, Continuation<A, E>)>),
    /// Several tasks can belong to the same sequence.
    Indexed {
        /// Work to resume for each terminating task.
        tasks: IdMap<Continuation<A, E>>,
        /// Remaining steps for each sequence.
        sequences: IdMap<Sequence<Q>>,
    },
}

impl<A, E: EffectLeaves<A>, Q> Default for Continuations<A, E, Q> {
    fn default() -> Self {
        Self::Single(None)
    }
}

impl<A, E: EffectLeaves<A>, Q> Continuations<A, E, Q> {
    /// Checks whether a terminal task could release more work.
    pub(in crate::store) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Associates a newly registered task with its successor.
    pub(super) fn insert(&mut self, id: TaskId, next: Continuation<A, E>) {
        match self {
            Self::Single(slot @ None) => *slot = Some((id, next)),
            Self::Single(_) | Self::Indexed { .. } => {
                self.tables().0.insert(id, next);
            }
        }
    }

    /// Creates the shared indexes on the first overlap or sequence.
    fn tables(&mut self) -> (&mut IdMap<Continuation<A, E>>, &mut IdMap<Sequence<Q>>) {
        match self {
            Self::Indexed { tasks, sequences } => (tasks, sequences),
            Self::Single(slot) => {
                let mut tasks = IdMap::default();
                if let Some((id, previous)) = slot.take() {
                    tasks.insert(id, previous);
                }
                *self = Self::Indexed {
                    tasks,
                    sequences: IdMap::default(),
                };
                self.tables()
            }
        }
    }

    /// Gives a general sequence its own slot without disturbing an earlier wait.
    pub(super) fn sequences(&mut self) -> &mut IdMap<Sequence<Q>> {
        self.tables().1
    }

    /// Keeps the actor responsible for cleanup if key comparison panics.
    pub(super) fn entry(&mut self, id: TaskId) -> Option<Pending<'_, A, E>> {
        match self {
            Self::Single(slot) if slot.as_ref()?.0 == id => Some(Pending::Single(slot)),
            Self::Single(_) => None,
            Self::Indexed { tasks, .. } => match tasks.entry(id) {
                Entry::Occupied(entry) => Some(Pending::Indexed(entry)),
                Entry::Vacant(_) => None,
            },
        }
    }

    /// Counts unfinished tasks with successors without allocating an index.
    pub(in crate::store) fn len(&self) -> usize {
        match self {
            Self::Single(slot) => usize::from(slot.is_some()),
            Self::Indexed { tasks, .. } => tasks.len(),
        }
    }

    #[cfg(test)]
    /// Inspects retained sequences without forcing promotion.
    pub(in crate::store) fn retained(&self) -> impl Iterator<Item = &Sequence<Q>> {
        let tables = match self {
            Self::Single(_) => None,
            Self::Indexed { sequences, .. } => Some(sequences),
        };
        tables.into_iter().flat_map(|sequences| sequences.values())
    }
}

/// Borrows an occupied slot until preparation either succeeds or unwinds.
pub(super) enum Pending<'a, A, E: EffectLeaves<A>> {
    /// Matching single task.
    Single(&'a mut Option<(TaskId, Continuation<A, E>)>),
    /// Matching task in the shared index.
    Indexed(OccupiedEntry<'a, TaskId, Continuation<A, E>>),
}

impl<A, E: EffectLeaves<A>> Pending<'_, A, E> {
    /// Borrows the payload without detaching its causal work.
    pub(super) fn get_mut(&mut self) -> &mut Continuation<A, E> {
        match self {
            Self::Single(slot) => &mut slot.as_mut().expect("occupied task slot").1,
            Self::Indexed(entry) => entry.get_mut(),
        }
    }

    /// Transfers the payload once user key comparisons have finished.
    pub(super) fn remove(self) -> Continuation<A, E> {
        match self {
            Self::Single(slot) => slot.take().expect("occupied task slot").1,
            Self::Indexed(entry) => entry.remove(),
        }
    }
}
