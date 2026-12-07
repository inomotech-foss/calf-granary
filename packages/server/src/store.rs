//! Storage classes: the buckets that hold chunk objects.

mod pause;

use core::borrow::Borrow;
use core::fmt;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use object_store::ObjectStore;
use serde::Deserialize;

use self::pause::WriteHealth;
pub(crate) use self::pause::{Pause, PauseReason};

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
    /// Whether writes work, and when paused writes resume.
    health: WriteHealth,
}

impl Store {
    /// Wraps the clients for the bucket.
    pub(crate) fn new(
        objects: Arc<dyn ObjectStore>,
        writes: Arc<dyn ObjectStore>,
        max_size: Option<u64>,
    ) -> Self {
        Self {
            objects,
            writes,
            max_size,
            health: WriteHealth::default(),
        }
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

    /// The current pause of the writes to the store, if they are paused.
    pub(crate) fn paused(&self, name: &str) -> Option<Pause> {
        self.0.get(name)?.health.paused(Instant::now())
    }

    /// Pauses writes to the store.
    pub(crate) fn pause(&self, name: &str, reason: PauseReason) -> Option<Pause> {
        Some(self.0.get(name)?.health.pause(Instant::now(), reason))
    }

    /// Counts a failed write to the store. Returns whether enough writes
    /// failed in a row that writes should pause.
    pub(crate) fn write_failed(&self, name: &str) -> bool {
        self.0.get(name).is_some_and(|store| store.health.failed())
    }

    /// Counts a write to the store that worked.
    pub(crate) fn write_succeeded(&self, name: &str) {
        if let Some(store) = self.0.get(name) {
            store.health.succeeded();
        }
    }

    /// Returns every store that has a maximum size with that size.
    pub(crate) fn max_sizes(&self) -> impl Iterator<Item = (&StoreName, u64)> {
        self.0
            .iter()
            .filter_map(|(name, store)| Some((name, store.max_size?)))
    }
}
