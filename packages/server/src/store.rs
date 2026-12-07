//! Storage classes: the buckets that hold chunk objects.

use core::borrow::Borrow;
use core::fmt;
use core::time::Duration;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use object_store::ObjectStore;
use serde::Deserialize;

/// How long writes to a store pause after it refused one.
const WRITE_PAUSE: Duration = Duration::from_mins(5);

/// The name of a store.
///
/// Names consist of lowercase ASCII letters, digits and dashes and start with
/// a letter or digit. Chunks record the name of the store that contains them.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct StoreName(String);

impl AsRef<str> for StoreName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for StoreName {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for StoreName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for StoreName {
    type Error = InvalidStoreName;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        let valid = name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if valid {
            Ok(Self(name))
        } else {
            Err(InvalidStoreName { name })
        }
    }
}

/// A store name with characters outside the allowed set.
#[derive(Debug, thiserror::Error)]
#[error("invalid store name {name:?}")]
pub(crate) struct InvalidStoreName {
    /// The rejected name.
    name: String,
}

/// A bucket that holds chunk objects.
#[derive(Debug)]
pub(crate) struct Store {
    /// The client for the bucket.
    objects: Arc<dyn ObjectStore>,
    /// The client for writes, which retries less so that a full bucket
    /// pauses writes soon.
    writes: Arc<dyn ObjectStore>,
    /// The size that eviction keeps the referenced content under.
    max_size: Option<u64>,
    /// When writes resume after the bucket refused one.
    paused_until: Mutex<Option<Instant>>,
}

impl Store {
    /// Wraps the clients for the bucket.
    pub(crate) const fn new(
        objects: Arc<dyn ObjectStore>,
        writes: Arc<dyn ObjectStore>,
        max_size: Option<u64>,
    ) -> Self {
        Self {
            objects,
            writes,
            max_size,
            paused_until: Mutex::new(None),
        }
    }

    /// How long writes stay paused, if they are.
    fn paused(&self, now: Instant) -> Option<Duration> {
        let until = (*self
            .paused_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner))?;
        until
            .checked_duration_since(now)
            .filter(|left| !left.is_zero())
    }

    /// Pauses writes and returns for how long.
    fn pause(&self, now: Instant) -> Duration {
        *self
            .paused_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = now.checked_add(WRITE_PAUSE);
        WRITE_PAUSE
    }
}

/// The configured stores by name.
#[derive(Debug)]
pub(crate) struct Stores(BTreeMap<StoreName, Store>);

impl Stores {
    /// Wraps the stores.
    pub(crate) const fn new(stores: BTreeMap<StoreName, Store>) -> Self {
        Self(stores)
    }

    /// Returns the store with the name.
    pub(crate) fn get(&self, name: &str) -> Option<&Arc<dyn ObjectStore>> {
        self.0.get(name).map(|store| &store.objects)
    }

    /// Returns the client for writes to the store with the name.
    pub(crate) fn writer(&self, name: &str) -> Option<&Arc<dyn ObjectStore>> {
        self.0.get(name).map(|store| &store.writes)
    }

    /// Returns every store with its name.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&StoreName, &Arc<dyn ObjectStore>)> {
        self.0.iter().map(|(name, store)| (name, &store.objects))
    }

    /// The time left until writes to the store resume, if they are paused.
    pub(crate) fn paused(&self, name: &str) -> Option<Duration> {
        self.0.get(name)?.paused(Instant::now())
    }

    /// Pauses writes to the store after its bucket refused one.
    ///
    /// Returns the length of the pause.
    pub(crate) fn pause(&self, name: &str) -> Duration {
        self.0
            .get(name)
            .map_or(WRITE_PAUSE, |store| store.pause(Instant::now()))
    }

    /// Returns every store that has a maximum size with that size.
    pub(crate) fn max_sizes(&self) -> impl Iterator<Item = (&StoreName, u64)> {
        self.0
            .iter()
            .filter_map(|(name, store)| Some((name, store.max_size?)))
    }
}

#[cfg(test)]
mod tests {
    use object_store::memory::InMemory;

    use super::*;

    #[test]
    fn pauses_writes_for_a_while() {
        let objects: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let store = Store::new(Arc::clone(&objects), objects, None);
        let now = Instant::now();
        assert_eq!(store.paused(now), None, "writes start unpaused");
        assert_eq!(
            store.pause(now),
            WRITE_PAUSE,
            "the pause has a fixed length"
        );
        assert_eq!(
            store.paused(now + Duration::from_mins(1)),
            Some(Duration::from_mins(4)),
            "the rest of the pause is reported"
        );
        assert_eq!(
            store.paused(now + WRITE_PAUSE),
            None,
            "writes resume after the pause"
        );
    }
}
