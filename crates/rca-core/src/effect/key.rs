//! Reuses cancellation IDs without retaining a scope or task generation.

use std::fmt;
use std::hash::Hash;

use super::leaves::{EffectLeaves, EffectValue, SharedEffects};
use super::{Effect, Program, UnscopedCancellationIdentity};
#[cfg(feature = "local")]
use crate::store::local::{self, LocalEffects};

/// Reuses a typed cancellation ID across effects without hashing it again.
///
/// Create one key when you build your feature. Each effect shares the stored ID
/// instead of allocating a new copy. Prefer [ordinary IDs](crate::Effect::cancellable)
/// for one-off work.
///
/// An equal ID of the same type still matches in the same reducer scope.
/// The Store supplies the scope at registration. Reusing the key does not
/// give a new child control over its siblings or a previous child.
/// Named operations use separate IDs. Local effects can share this key;
/// their IDs still need to implement [`Send`] and [`Sync`].
///
/// Keep equality and hashing stable while any key, effect, or registered work holds the ID.
/// Cloning a key shares the ID. Dropping a key does not cancel work.
/// To stop matching work, return [`Effect::cancel_with`].
///
/// # Examples
///
/// ```
/// # use rca_core as rca;
/// use rca::{CancellationKey, Effect};
/// use std::time::Duration;
///
/// #[derive(PartialEq, Eq, Hash)]
/// struct Save;
///
/// let save = CancellationKey::new(Save);
/// let schedule = |draft: String| {
///     Effect::send_after(Duration::from_secs(1), draft).cancellable_in_flight_with(&save)
/// };
/// // Return one effect per edit. The second replaces the first pending timer.
/// let first = schedule("Draft".to_owned());
/// let next = schedule("Ready".to_owned());
/// // Return this to cancel the pending timer. `Effect::cancel(Save)` works too.
/// let stop = Effect::<String>::cancel_with(&save);
/// ```
#[derive(Clone)]
pub struct CancellationKey(UnscopedCancellationIdentity);

impl CancellationKey {
    /// Takes ownership of `id` and caches its hash.
    ///
    /// The ID need not implement [`Clone`]. RCA still compares IDs for equality
    /// when their hashes match, even when two keys share the same ID.
    ///
    /// # Panics
    ///
    /// Panics if hashing `id` panics.
    #[must_use]
    pub fn new<ID: Hash + Eq + Send + Sync + 'static>(id: ID) -> Self {
        Self(UnscopedCancellationIdentity::new(id))
    }

    /// Describes cancellation without choosing the scope or retaining the caller's borrow.
    fn cancel<A, C: EffectLeaves<A>>(&self) -> C::Effect {
        C::Effect::from_parts(Program::Cancel(self.0.clone()), None)
    }

    /// Keeps the effect's own scope inside the ordinary cancellation wrapper.
    fn wrap<A, C: EffectLeaves<A>>(&self, effect: C::Effect, cancel_in_flight: bool) -> C::Effect {
        self.0.clone().wrap::<A, C>(effect, cancel_in_flight)
    }
}

impl UnscopedCancellationIdentity {
    /// Avoids a box only if the future and its entire delay fit beside the key.
    /// A child scope belongs to the inner effect. Never move it onto the wrapper.
    pub(crate) fn wrap<A, C: EffectLeaves<A>>(
        self,
        effect: C::Effect,
        cancel_in_flight: bool,
    ) -> C::Effect {
        let effect = if cancel_in_flight {
            match effect.into_parts() {
                (Program::Delayed(duration, super::RuntimeLeaf::Future(future)), None)
                    if let Ok(nanos) = u32::try_from(duration.as_nanos()) =>
                {
                    return C::Effect::from_parts(
                        Program::ReplacingFuture {
                            future,
                            nanos,
                            identity: self,
                        },
                        None,
                    );
                }
                (program, scope) => C::Effect::from_parts(program, scope),
            }
        } else {
            effect
        };
        C::Effect::from_parts(
            Program::Cancellable {
                effect: Box::new(effect),
                identity: self,
                cancel_in_flight,
            },
            None,
        )
    }
}

impl fmt::Debug for CancellationKey {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancellationKey").finish_non_exhaustive()
    }
}

impl<Action> Effect<Action> {
    /// Cancels all work matching a reusable key in this reducer scope.
    ///
    /// This also matches ordinary IDs, as in [`Self::cancel`]. The effect owns
    /// a share of the ID, so the caller need not keep the key alive.
    #[must_use = "return the effect to the Store to request cancellation"]
    pub fn cancel_with(key: &CancellationKey) -> Self {
        key.cancel::<Action, SharedEffects>()
    }

    /// Groups this effect under a reusable key without cancelling earlier work.
    ///
    /// Like [`Self::cancellable`], this registers a new generation in the current
    /// reducer scope. Ordinary IDs and reusable keys can share the group.
    #[must_use]
    pub fn cancellable_with(self, key: &CancellationKey) -> Self {
        key.wrap::<Action, SharedEffects>(self, false)
    }

    /// Replaces work matching a reusable key in this reducer scope.
    ///
    /// Like [`Self::cancellable_in_flight`], this requests cancellation before
    /// registering the replacement. It does not wait for earlier work to finish.
    /// To replace a pending delay too, call this method after `delay`.
    #[must_use]
    pub fn cancellable_in_flight_with(self, key: &CancellationKey) -> Self {
        key.wrap::<Action, SharedEffects>(self, true)
    }
}

#[cfg(feature = "local")]
impl<Action: 'static> local::Effect<Action> {
    /// Cancels all work matching a reusable key in this reducer scope.
    ///
    /// This also matches ordinary IDs, as in [`Self::cancel`]. The effect owns
    /// a share of the ID, so the caller need not keep the key alive.
    #[must_use = "return the effect to the Store to request cancellation"]
    pub fn cancel_with(key: &CancellationKey) -> Self {
        key.cancel::<Action, LocalEffects>()
    }

    /// Groups this effect under a reusable key without cancelling earlier work.
    ///
    /// Like [`Self::cancellable`], this registers a new generation in the current
    /// reducer scope. Ordinary IDs and reusable keys can share the group.
    #[must_use]
    pub fn cancellable_with(self, key: &CancellationKey) -> Self {
        key.wrap::<Action, LocalEffects>(self, false)
    }

    /// Replaces work matching a reusable key in this reducer scope.
    ///
    /// Like [`Self::cancellable_in_flight`], this requests cancellation before
    /// registering the replacement. It does not wait for earlier work to finish.
    /// To replace a pending delay too, call this method after `delay`.
    #[must_use]
    pub fn cancellable_in_flight_with(self, key: &CancellationKey) -> Self {
        key.wrap::<Action, LocalEffects>(self, true)
    }
}
