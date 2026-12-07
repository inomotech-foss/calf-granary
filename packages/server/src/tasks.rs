//! Background tasks recorded in Postgres.

mod lease;
mod metrics;
mod schedules;

use core::error::Error as _;
use core::str::FromStr;
use core::time::Duration;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;
use std::{env, process};

use calf_granary_server_db::queries::content::{StoreSizes, store_sizes};
use calf_granary_server_db::queries::task::delete_finished_tasks;
use calf_granary_server_db::queries::task_result::{
    record_eviction, record_prune_collection, record_prune_expiry, record_tier_run,
};
use chrono::Utc;
use deadpool_postgres::{Client, Pool, PoolError};
use tracing::Instrument as _;

pub(crate) use self::lease::{LEASE, LeaseLost, renewing as renewing_lease};
use self::metrics::TaskMetrics;
pub(crate) use self::schedules::Schedules;
use crate::cache::{CacheName, Caches, ExpireError};
use crate::content::{CollectError, CollectStats, Content, Eviction, Placement, TierError};

/// How long finished tasks and their results are kept.
const TASK_RETENTION: Duration = Duration::from_hours(30 * 24);

/// A kind of task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskKind {
    /// Delete the least recently used entries of stores that exceed their
    /// maximum size.
    Evict,
    /// Delete objects that weren't used within their cache's retention.
    Prune,
    /// Move chunks to the store of their longest-lived cache.
    Tier,
}

impl TaskKind {
    /// Every kind that this binary runs.
    pub(crate) const ALL: [Self; 3] = [Self::Evict, Self::Prune, Self::Tier];

    /// The name stored in the database.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Evict => "evict",
            Self::Prune => "prune",
            Self::Tier => "tier",
        }
    }
}

impl FromStr for TaskKind {
    type Err = UnknownTaskKind;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        match name {
            "evict" => Ok(Self::Evict),
            "prune" => Ok(Self::Prune),
            "tier" => Ok(Self::Tier),
            _ => Err(UnknownTaskKind),
        }
    }
}

/// A task kind that this binary doesn't know.
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("unknown task kind")]
pub(crate) struct UnknownTaskKind;

/// Identifies the process that runs a task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorkerId(String);

impl WorkerId {
    /// The ID of this process, from the host name and the process ID.
    pub(crate) fn current() -> Self {
        let host = env::var("HOSTNAME").unwrap_or_else(|_unset| "unknown".to_owned());
        Self(format!("{host}:{}", process::id()))
    }
}

impl AsRef<str> for WorkerId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Runs tasks.
#[derive(Debug)]
pub(crate) struct Runner {
    /// Postgres connections.
    pool: Pool,
    /// The caches.
    caches: Arc<Caches>,
    /// The content of the entries.
    content: Arc<Content>,
    /// Records task runs.
    metrics: TaskMetrics,
}

impl Runner {
    /// Creates a runner.
    pub(crate) fn new(pool: Pool, caches: Arc<Caches>, content: Arc<Content>) -> Self {
        Self {
            pool,
            caches,
            content,
            metrics: TaskMetrics::new(),
        }
    }

    /// Runs a task.
    pub(crate) async fn run(&self, id: i64, kind: TaskKind) -> Result<(), TaskError> {
        let span = tracing::info_span!("task", otel.name = kind.name(), task.id = id);
        let start = Instant::now();
        let result = match kind {
            TaskKind::Evict => self.evict(id).instrument(span).await,
            TaskKind::Prune => self.prune(id).instrument(span).await,
            TaskKind::Tier => self.tier(id).instrument(span).await,
        };
        self.metrics.finished(kind, result.is_ok(), start.elapsed());
        result
    }

    /// Evicts entries from stores that exceed their maximum size and
    /// collects the orphaned content while a store is full.
    ///
    /// Records what was deleted.
    async fn evict(&self, id: i64) -> Result<(), TaskError> {
        let client = self.pool.get().await?;
        let count = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
        let mut collect = false;
        for Eviction {
            store,
            evicted,
            full,
        } in self.content.evict(&client).await?
        {
            collect |= full;
            self.metrics.evicted(store, evicted);
            record_eviction()
                .bind(&client, &id, &store.as_ref(), &count(evicted))
                .await?;
            if evicted > 0 {
                tracing::info!(store = store.as_ref(), evicted, "evicted entries");
            }
        }
        if collect {
            let stats = self.content.collect_orphans(&client).await?;
            self.record_collection(&client, id, stats).await?;
        }
        self.record_store_sizes(&client).await
    }

    /// Records what collection deleted.
    async fn record_collection(
        &self,
        client: &Client,
        id: i64,
        stats: CollectStats,
    ) -> Result<(), TaskError> {
        self.metrics.collected(stats);
        let count = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
        let CollectStats {
            deleted_blobs,
            deleted_chunks,
            freed_bytes,
            swept_objects,
            retired_objects,
        } = stats;
        record_prune_collection()
            .bind(
                client,
                &id,
                &count(deleted_blobs),
                &count(deleted_chunks),
                &count(freed_bytes),
                &count(swept_objects),
                &count(retired_objects),
            )
            .await?;
        tracing::info!(
            deleted_blobs,
            deleted_chunks,
            freed_bytes,
            swept_objects,
            retired_objects,
            "collected unreferenced content"
        );
        Ok(())
    }

    /// Expires the entries of every cache and collects unreferenced content.
    ///
    /// Also deletes finished tasks older than [`TASK_RETENTION`].
    async fn prune(&self, id: i64) -> Result<(), TaskError> {
        let client = self.pool.get().await?;
        let now = Utc::now();
        let count = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
        for (name, cache) in self.caches.iter() {
            let expired = cache
                .expire(&client, now)
                .await
                .map_err(|source| TaskError::Expire {
                    cache: name.clone(),
                    source,
                })?;
            let Some(expired) = expired else {
                continue;
            };
            self.metrics.expired(name, expired);
            record_prune_expiry()
                .bind(&client, &id, &name.as_ref(), &count(expired))
                .await?;
            tracing::info!(cache = name.as_ref(), expired, "expired entries");
        }

        let stats = self.content.collect(&client, now).await?;
        self.record_collection(&client, id, stats).await?;

        let deleted_tasks = delete_finished_tasks()
            .bind(&client, &TASK_RETENTION.as_secs_f64())
            .await?;
        tracing::info!(deleted_tasks, "deleted old finished tasks");
        self.record_store_sizes(&client).await
    }

    /// Moves chunks to the store of their longest-lived cache and records
    /// what moved.
    async fn tier(&self, id: i64) -> Result<(), TaskError> {
        let placements: Vec<Placement<'_>> = self
            .caches
            .iter()
            .filter_map(|(name, cache)| {
                let (store, retention) = cache.placement()?;
                Some(Placement {
                    cache: name.as_ref(),
                    store: store.as_ref(),
                    retention: retention.map_or(f64::INFINITY, |retention| retention.as_secs_f64()),
                })
            })
            .collect();
        let stats = self.content.tier(&self.pool, &placements).await?;
        self.metrics.tiered(stats);
        let count = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
        let client = self.pool.get().await?;
        record_tier_run()
            .bind(
                &client,
                &id,
                &count(stats.moved_chunks),
                &count(stats.moved_bytes),
            )
            .await?;
        tracing::info!(
            moved_chunks = stats.moved_chunks,
            moved_bytes = stats.moved_bytes,
            "moved chunks to longer-lived stores"
        );
        self.record_store_sizes(&client).await
    }

    /// Records the size of every configured store.
    async fn record_store_sizes(&self, client: &Client) -> Result<(), TaskError> {
        let sizes: BTreeMap<String, StoreSizes> = store_sizes()
            .bind(client)
            .all()
            .await?
            .into_iter()
            .map(|row| (row.store.clone(), row))
            .collect();
        for store in self.content.store_names() {
            let (chunks, bytes) = sizes.get(store.as_ref()).map_or((0, 0), |row| {
                (
                    u64::try_from(row.chunks).unwrap_or_default(),
                    u64::try_from(row.stored_bytes).unwrap_or_default(),
                )
            });
            self.metrics.store(store.as_ref(), chunks, bytes);
        }
        Ok(())
    }
}

/// Errors from running a task.
#[derive(Debug, thiserror::Error)]
pub(crate) enum TaskError {
    /// Collecting unreferenced content failed.
    #[error("failed to collect unreferenced content")]
    Collect(#[from] CollectError),
    /// Recording the task's results failed.
    #[error("failed to record the results")]
    Database(#[from] tokio_postgres::Error),
    /// Moving chunks between stores failed.
    #[error("failed to move chunks between stores")]
    Tier(#[from] TierError),
    /// No database connection was available.
    #[error("failed to get a database connection")]
    Pool(#[from] PoolError),
    /// Expiring the entries of a cache failed.
    #[error("failed to expire the entries of cache {cache}")]
    Expire {
        /// The cache.
        cache: CacheName,
        /// The error from expiring.
        #[source]
        source: ExpireError,
    },
}

impl TaskError {
    /// Describes the error and its sources for the task record.
    pub(crate) fn describe(&self) -> String {
        let mut description = self.to_string();
        let mut source = self.source();
        while let Some(err) = source {
            description.push_str(": ");
            description.push_str(&err.to_string());
            source = err.source();
        }
        description
    }
}
