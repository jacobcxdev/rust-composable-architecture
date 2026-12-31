//! Keeps idle keyed children in installation order until a lifetime can escape.

use super::{
    Arc, BorrowedCollectionStamp, CollectionStamp, Edit, Hash, KeyedSnapshot, KeyedState,
    Projection, ReduceContext, ScopeToken,
};
use crate::store::scope::ScopeRegistry;
use core::any::TypeId;
use std::collections::VecDeque;

#[cfg(test)]
ordinary_test_items! { mod tests; }

/// Only built-in keys have no user code in clone, hash, equality, or destruction.
pub(super) fn eligible<Id: 'static>() -> bool {
    let ty = TypeId::of::<Id>();
    ty == TypeId::of::<u64>()
        || ty == TypeId::of::<i64>()
        || ty == TypeId::of::<usize>()
        || ty == TypeId::of::<u32>()
        || ty == TypeId::of::<i32>()
        || ty == TypeId::of::<isize>()
        || ty == TypeId::of::<u16>()
        || ty == TypeId::of::<i16>()
        || ty == TypeId::of::<u8>()
        || ty == TypeId::of::<i8>()
        || ty == TypeId::of::<u128>()
        || ty == TypeId::of::<i128>()
        || ty == TypeId::of::<char>()
}

/// Limits a 64-bit key block to 4 KiB. Tiny collections still grow on demand.
const BLOCK_LEN: usize = 512;

/// Identifies one insertion in both its lineage and its Store.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Installation {
    /// The collection and its clones share the counter that assigns this revision.
    revision: u64,
    /// Reserved in the same order as for observed installations.
    token: ScopeToken,
}

impl Installation {
    /// Decodes consecutive pairs only after checking both sequences on insertion.
    fn offset(self, index: usize) -> Option<Self> {
        Some(Self {
            revision: self.revision.checked_add(index as u64)?,
            token: self.token.checked_offset(index as u64)?,
        })
    }
}

/// Groups IDs to bound growth copies. A gap makes only this block explicit.
struct Block<Id> {
    /// Caller IDs in the original installation order.
    ids: VecDeque<Id>,
    /// Starting point when the two sequences advance together.
    first: Installation,
    /// Empty for a run. Otherwise, one installation per ID.
    explicit: VecDeque<Installation>,
}

impl<Id> Block<Id> {
    /// Starts a new run with the observed insertion, not a predicted value.
    fn new(first: Installation) -> Self {
        Self {
            first,
            ids: VecDeque::new(),
            explicit: VecDeque::new(),
        }
    }

    /// Looks up a previously validated position.
    fn at(&self, index: usize) -> Installation {
        self.explicit
            .get(index)
            .copied()
            .unwrap_or_else(|| self.first.offset(index).unwrap())
    }

    /// Splits a run only on a real discontinuity.
    fn record_installations(&mut self) {
        if self.explicit.is_empty() {
            self.explicit
                .extend((0..self.ids.len()).map(|index| self.first.offset(index).unwrap()));
        }
    }

    /// Compare each actual insertion, including those from another branch.
    fn push(&mut self, id: Id, entry: Installation) {
        if self.ids.is_empty() {
            self.first = entry;
        } else if self.first.offset(self.ids.len()) != Some(entry) {
            self.record_installations();
        }
        if !self.explicit.is_empty() {
            self.explicit.push_back(entry);
        }
        self.ids.push_back(id);
    }

    /// Removing from either end preserves an existing run.
    fn remove(&mut self, index: usize) {
        if self.explicit.is_empty() && self.ids.len() > 1 && index == 0 {
            self.first = self.at(1);
        } else if index + 1 < self.ids.len() {
            self.record_installations();
        }
        self.explicit.remove(index);
        self.ids.remove(index);
    }

    /// Visits the original pairs without allocating when a scope is needed.
    fn drain(mut self) -> impl Iterator<Item = (Id, Installation)> {
        self.ids.into_iter().enumerate().map(move |(index, id)| {
            let entry = self
                .explicit
                .pop_front()
                .unwrap_or_else(|| self.first.offset(index).unwrap());
            (id, entry)
        })
    }
}

/// Records scalar IDs in installation order without allocating an owner per ID.
pub(super) struct DeferredEntries<Id> {
    /// Keeps order through moves and swaps without repeatedly moving a large allocation.
    rows: VecDeque<Block<Id>>,
}

/// Promotes only when a lookup or an observation needs the extra information.
pub(super) enum Tracking<Id> {
    /// All scopes are installed for observable lifetimes or user-defined keys.
    Installed,
    /// Maps each key to its original position through repeated moves and replacements.
    Indexed,
    /// Keeps insertion order and compact runs while the state's position is sufficient.
    Packed(DeferredEntries<Id>),
}

impl<Id> Tracking<Id> {
    /// Only packed snapshots retain reservations outside the ID index.
    fn packed_mut(&mut self) -> Option<&mut DeferredEntries<Id>> {
        match self {
            Self::Packed(entries) => Some(entries),
            Self::Installed | Self::Indexed => None,
        }
    }
}

/// Selects a lifetime without lending the snapshot across a callback.
pub(super) enum Route<Id> {
    /// A child whose lifetime already has a registry record.
    Active(Arc<Id>, ScopeToken),
    /// A selection checked by insertion rather than by identifier alone.
    Deferred(usize),
}

impl<Id: Clone> DeferredEntries<Id> {
    /// Starts with the observed insertion order, which can differ from revision order.
    pub(super) fn new<T>(states: &KeyedState<Id, T>, scopes: &mut ScopeRegistry) -> Self {
        let mut rows = Self {
            rows: VecDeque::with_capacity(states.len().div_ceil(BLOCK_LEN)),
        };
        for (index, (id, stamp)) in states.entry_stamps().enumerate() {
            rows.push(id, stamp.revision, states.len() - index, scopes);
        }
        rows
    }

    /// Caps each growth step at a block of entries, independent of collection size.
    fn push(&mut self, id: &Id, revision: u64, remaining: usize, scopes: &mut ScopeRegistry) {
        let entry = Installation {
            revision,
            token: scopes.reserve_token(),
        };
        if self
            .rows
            .back()
            .is_none_or(|block| block.ids.len() == BLOCK_LEN)
        {
            let mut block = Block::new(entry);
            // Skip intermediate growth steps when the page size is known.
            // Rounding up lets later doubling reach the block limit exactly.
            if remaining > 1 {
                block
                    .ids
                    .reserve(remaining.min(BLOCK_LEN).next_power_of_two());
            }
            self.rows.push_back(block);
        }
        self.rows.back_mut().unwrap().push(id.clone(), entry);
    }

    /// Recognises a page appended to this snapshot, even across clone branches.
    /// First look for the previous revision at the start of a run of insertions.
    /// If every later revision is present as an insertion at the end, none
    /// could have been spent on a move, removal, or change to another branch.
    /// Otherwise, validate each original insertion before making any changes.
    fn append_page<T>(
        &mut self,
        states: &KeyedState<Id, T>,
        previous: u64,
        scopes: &mut ScopeRegistry,
    ) -> bool {
        let last = states.structure.revision;
        if let Some(count) = last
            .checked_sub(previous)
            .and_then(|n| usize::try_from(n).ok())
            && count < states.len()
        {
            let page = &states.entries[states.len() - count - 1..];
            if page
                .values()
                .map(|entry| entry.revision)
                .eq(previous..=last)
            {
                for (index, (id, entry)) in page.iter().enumerate().skip(1) {
                    self.push(id, entry.revision, page.len() - index, scopes);
                }
                return true;
            }
        }

        // A gap can also come from an edit on another clone. Honour it
        // without building an index if the original prefix still agrees.
        let mut current = states.entry_stamps();
        for block in &self.rows {
            for index in 0..block.ids.len() {
                if current.next().map(|(_, stamp)| stamp.revision) != Some(block.at(index).revision)
                {
                    return false;
                }
            }
        }
        while let Some((id, stamp)) = current.next() {
            self.push(id, stamp.revision, current.len() + 1, scopes);
        }
        true
    }

    /// A revision is unique within the retained lineage, even after reordering.
    /// Prefer either end so popping front or back needs no scan.
    fn remove(&mut self, index: usize, revision: u64, context: &mut ReduceContext<'_>) -> bool {
        let last = self.rows.len() - 1;
        let tail = &self.rows[last];
        let end = tail.ids.len() - 1;
        let (position, offset) = if tail.at(end).revision == revision {
            (last, end)
        } else {
            let Some(location) = self.position(index, revision) else {
                return false;
            };
            location
        };
        let block = &mut self.rows[position];
        let token = block.at(offset).token;
        block.remove(offset);
        // Removing the final row uses clear, which keeps one reusable block.
        if block.ids.is_empty() {
            self.rows.remove(position);
        }
        context.leave_entry(token);
        true
    }

    /// Retires only children that can own work. Dormant rows have no registry entry.
    fn clear(&mut self, context: &mut ReduceContext<'_>, collection: ScopeToken) {
        if context.scopes().child_count(collection) != 0 {
            for block in &self.rows {
                for index in 0..block.ids.len() {
                    context.leave(block.at(index).token);
                }
            }
        } else if let Some(block) = self.rows.front().filter(|block| !block.ids.is_empty()) {
            context.leave_entry(block.at(0).token);
        }
        self.rows.truncate(1);
        if let Some(block) = self.rows.front_mut() {
            block.ids.clear();
            block.explicit.clear();
        }
    }
}

impl<Id: Eq + Hash + Clone + Send + Sync + 'static> KeyedSnapshot<Id> {
    /// Uses the original collection's index while its completed stamp matches.
    pub(super) fn route<T>(
        &self,
        states: &KeyedState<Id, T>,
        id: &Id,
    ) -> Option<(Route<Id>, Projection)> {
        let (index, revision) = match self.tracking {
            Tracking::Installed => {
                return self
                    .active(id)
                    .map(|(id, token, stamp)| (Route::Active(id, token), stamp));
            }
            Tracking::Indexed => {
                let (index, _, entry) = self.entries.get_full(id)?;
                (index, entry.revision)
            }
            Tracking::Packed(_) => {
                let (index, _, entry) = states.entries.get_full(id)?;
                (index, entry.revision)
            }
        };
        Some((
            Route::Deferred(index),
            Projection {
                lineage: Arc::as_ptr(states.lineage()),
                revision,
            },
        ))
    }

    /// Replays uncertain edits through the same reconciliation as an observed Store.
    pub(super) fn reconcile_deferred<T>(
        &mut self,
        states: &KeyedState<Id, T>,
        context: &mut ReduceContext<'_>,
        collection: ScopeToken,
        previous: &CollectionStamp,
    ) -> bool {
        let Some(entries) = self.tracking.packed_mut() else {
            return false;
        };
        if states.is_empty() {
            entries.clear(context, collection);
            return true;
        }
        if entries
            .rows
            .front()
            .is_none_or(|block| block.ids.is_empty())
        {
            for (index, (id, stamp)) in states.entry_stamps().enumerate() {
                entries.push(
                    id,
                    stamp.revision,
                    states.len() - index,
                    context.scopes_mut(),
                );
            }
            return true;
        }
        let follows = |from| {
            previous.matches(BorrowedCollectionStamp {
                lineage: states.lineage.as_ref(),
                revision: from,
            })
        };
        match states.structure.edit {
            Edit::Append(from) | Edit::AppendAfterRemoval { from, .. } if follows(from) => {
                let (id, stamp) = states.entry_stamps().next_back().unwrap();
                entries.push(id, stamp.revision, 1, context.scopes_mut());
                return true;
            }
            Edit::Append(_) | Edit::Scan
                if previous
                    .lineage
                    .as_ref()
                    .is_some_and(|old| Arc::ptr_eq(old, states.lineage()))
                    && entries.append_page(states, previous.revision, context.scopes_mut()) =>
            {
                return true;
            }
            Edit::Reorder(from) if follows(from) => return true,
            Edit::Remove {
                from,
                index,
                insertion,
            } if follows(from) && entries.remove(index, insertion, context) => return true,
            _ => {}
        }
        self.index();
        false
    }

    /// Reuses the ordinary ID index when positions diverge. Indexing does not
    /// require installing dormant scopes, even after an arbitrary bulk edit.
    fn index(&mut self) {
        let entries = self
            .tracking
            .packed_mut()
            .expect("only packed snapshots need an index");
        let count = entries.rows.iter().map(|block| block.ids.len()).sum();
        self.entries.reserve_exact(count);
        for (id, Installation { revision, token }) in entries.rows.drain(..).flat_map(Block::drain)
        {
            self.entries.insert(
                Arc::new(id),
                super::ActiveEntry {
                    revision,
                    token,
                    seen_epoch: 0,
                },
            );
        }
        self.tracking = Tracking::Indexed;
    }
}

impl<Id> DeferredEntries<Id> {
    /// Tests a position as if every preceding block were full. An insertion
    /// revision identifies only one row in the snapshot's retained lineage.
    fn hint(&self, index: usize, revision: u64) -> Option<(usize, usize)> {
        let position = index / BLOCK_LEN;
        let offset = index % BLOCK_LEN;
        let block = self.rows.get(position)?;
        (offset < block.ids.len() && block.at(offset).revision == revision)
            .then_some((position, offset))
    }

    /// Check the public position first, then the original run after a move.
    /// The index comes from the reconciled state or the matching removal.
    /// A move can change which row occupies it, but the position still exists.
    fn position(&self, mut index: usize, revision: u64) -> Option<(usize, usize)> {
        if let Some(location) = self.hint(index, revision) {
            return Some(location);
        }
        let first = self.rows[0].first.revision;
        if let Some(original) = revision
            .checked_sub(first)
            .and_then(|n| usize::try_from(n).ok())
            && let Some(location) = self.hint(original, revision)
        {
            return Some(location);
        }
        let mut blocks = self.rows.iter().enumerate();
        loop {
            let (position, block) = blocks
                .next()
                .expect("the snapshot contains the selected row");
            if index < block.ids.len() {
                return (block.at(index).revision == revision).then_some((position, index));
            }
            index -= block.ids.len();
        }
    }
}

/// Acquires only the selected lifetime, whether for a descendant or an effect.
pub(crate) fn resolve<Id: Eq + Hash + Clone + Send + Sync + 'static>(
    scopes: &mut ScopeRegistry,
    collection: ScopeToken,
    revision: u64,
    index: usize,
) -> ScopeToken {
    let snapshot = scopes.scope_cache::<KeyedSnapshot<Id>>(collection).unwrap();
    let token = if let Tracking::Packed(entries) = &snapshot.tracking {
        if let Some((position, offset)) = entries.position(index, revision) {
            entries.rows[position].at(offset).token
        } else {
            // The state has moved away from both position hints. Pay for a
            // single lookup by revision while building a reusable ID index.
            let mut snapshot = scopes
                .take_scope_cache::<KeyedSnapshot<Id>>(collection)
                .unwrap();
            snapshot.index();
            let token = snapshot
                .entries
                .values()
                .find(|entry| entry.revision == revision)
                .expect("the selected insertion is in its snapshot")
                .token;
            scopes.put_scope_cache(collection, snapshot);
            token
        }
    } else {
        let entry = snapshot.entries.get_index(index).unwrap().1;
        assert_eq!(entry.revision, revision);
        entry.token
    };
    scopes.activate_entry(collection, token);
    token
}
