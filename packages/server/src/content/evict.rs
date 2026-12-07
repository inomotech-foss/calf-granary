//! Deleting the least recently used entries of stores that exceed their
//! maximum size.
//!
//! Entries share chunks, so deleting an entry may free less than its size.
//! Eviction measures the store again after each round and evicts more until
//! the store fits.

use std::collections::BTreeMap;

use calf_granary_server_db::queries::content::{evict_entries, referenced_size, store_sizes};
use deadpool_postgres::Client;

use super::Content;
use crate::store::StoreName;

/// The most rounds of eviction per store.
const MAX_ROUNDS: usize = 10;

/// How many entries were evicted from a store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Eviction<'a> {
    /// The store.
    pub(crate) store: &'a StoreName,
    /// The deleted entries.
    pub(crate) evicted: u64,
    /// Whether the store contained more than its maximum size, counting content
    /// that awaits collection.
    pub(crate) full: bool,
}

impl Content {
    /// Deletes the least recently used entries of every store whose
    /// referenced content exceeds its maximum size, until it fits in 90% of
    /// that size.
    ///
    /// Returns one result for every store with a maximum size.
    pub(crate) async fn evict(
        &self,
        client: &Client,
    ) -> Result<Vec<Eviction<'_>>, tokio_postgres::Error> {
        let mut evictions = Vec::new();
        let stored: BTreeMap<String, i64> = store_sizes()
            .bind(client)
            .all()
            .await?
            .into_iter()
            .map(|row| (row.store, row.stored_bytes))
            .collect();
        for (store, max_size) in self.stores.max_sizes() {
            let limit = i64::try_from(max_size).unwrap_or(i64::MAX);
            if stored
                .get(store.as_ref())
                .is_none_or(|bytes| *bytes <= limit)
            {
                evictions.push(Eviction {
                    store,
                    evicted: 0,
                    full: false,
                });
                continue;
            }
            let target = i64::try_from(max_size.saturating_sub(max_size / 10)).unwrap_or(i64::MAX);
            let measure = async || referenced_size().bind(client, &store.as_ref()).one().await;
            let mut size = measure().await?;
            let mut evicted = 0u64;
            if size > limit {
                for _ in 0..MAX_ROUNDS {
                    let deleted = evict_entries()
                        .bind(client, &store.as_ref(), &size.saturating_sub(target))
                        .await?;
                    evicted = evicted.saturating_add(deleted);
                    size = measure().await?;
                    if deleted == 0 || size <= target {
                        break;
                    }
                }
                if size > target {
                    tracing::warn!(
                        store = store.as_ref(),
                        "the store still exceeds its target size after eviction"
                    );
                }
            }
            evictions.push(Eviction {
                store,
                evicted,
                full: true,
            });
        }
        Ok(evictions)
    }
}
