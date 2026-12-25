//! Tables indexed only by the actor's own sequential numbers.
//!
//! User keys, including cancellation identities and document IDs, still use
//! randomised hashing. Never put user-selected values in these tables.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

/// Stores tasks, sequences, or timer payloads under their assigned IDs.
pub(crate) type IdMap<T> = HashMap<u64, T, BuildHasherDefault<IdHasher>>;

/// Maps an internal scope number to its record, children, or cached value.
pub(crate) type ScopeMap<T> =
    HashMap<crate::store::scope::ScopeToken, T, BuildHasherDefault<IdHasher>>;

/// Spreads the high bits used by the table's lookup tags across nearby IDs.
#[derive(Default)]
pub(crate) struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        // The golden ratio multiplier is odd, so each ID has a different hash.
        self.0.wrapping_mul(0x9e37_79b9_7f4a_7c15)
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        // Hash for u64 supplies exactly one native-endian word.
        for chunk in bytes.chunks(8) {
            let mut word = [0; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.0 = self.0.wrapping_add(u64::from_ne_bytes(word));
        }
    }
}
