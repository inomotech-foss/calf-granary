//! The configuration file.

use core::num::NonZeroUsize;
use core::time::Duration;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::{fs, io, path};

use object_store::aws::AmazonS3Builder;
use object_store::path::Path;
use object_store::prefix::PrefixStore;
use object_store::{BackoffConfig, ObjectStore, RetryConfig};
use reqwest::Client;
use serde::Deserialize;
use toml::de::Error as TomlError;

use crate::cache::{Cache, CacheName, Caches, NixCache, Protocol, ProtocolName};
use crate::content::{CHUNK_PREFIX, Content};
use crate::duration::ConfigDuration;
use crate::exchange::Exchange;
use crate::nix::{SigningKey, SigningKeyError};
use crate::oidc::{Issuer, IssuerConfig};
use crate::size::ConfigSize;
use crate::store::{Store, StoreName, Stores};
use crate::tasks::Schedules;
use crate::tiers::Tiers;
use crate::token::TokenKey;

/// The `Priority` of Nix caches unless configured, just after
/// cache.nixos.org.
const DEFAULT_NIX_PRIORITY: u32 = 41;

/// How long unreferenced content is kept unless configured.
const DEFAULT_COLLECTION_GRACE: Duration = Duration::from_hours(2);

/// The shortest grace period that is safe for slow uploads.
const SAFE_COLLECTION_GRACE: Duration = Duration::from_hours(1);

/// How many uploads one process stores concurrently unless configured.
const DEFAULT_MAX_UPLOADS: NonZeroUsize = NonZeroUsize::new(16).unwrap();

/// How long issued tokens are valid unless configured.
const DEFAULT_TOKEN_LIFETIME: Duration = Duration::from_hours(6);

/// How writes to object storage are retried. A full bucket can answer 507,
/// which the default configuration retries for minutes.
const WRITE_RETRY: RetryConfig = RetryConfig {
    backoff: BackoffConfig {
        init_backoff: Duration::from_millis(100),
        max_backoff: Duration::from_secs(5),
        base: 2.0,
    },
    max_retries: 2,
    retry_timeout: Duration::from_secs(30),
};

/// The shortest probation. Reads promote entries only an hour after they
/// were written.
const MIN_PROBATION: Duration = Duration::from_hours(1);

/// How long fetching an issuer's keys may take.
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// The configuration file.
///
/// Object storage endpoints and credentials come from the standard `AWS_*`
/// environment variables.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    /// The stores that hold chunk objects, by name.
    stores: BTreeMap<StoreName, StoreConfig>,
    /// The caches by name.
    caches: BTreeMap<CacheName, CacheConfig>,
    /// The issuers whose ID tokens are accepted, by name.
    #[serde(default)]
    issuers: BTreeMap<String, IssuerConfig>,
    /// The tiers that map ID tokens to the caches they may write.
    #[serde(default)]
    tiers: Tiers,
    /// How long issued tokens are valid, 6 hours by default.
    token_lifetime: Option<ConfigDuration>,
    /// The URL that clients use for the server, such as
    /// `https://granary.example.org`.
    ///
    /// Without it, `/token` derives URLs from the request's `Host` and
    /// `X-Forwarded-Proto` headers.
    public_url: Option<String>,
    /// How long unreferenced chunks and blobs are kept, 2 hours by default.
    ///
    /// Uploads must finish within this time.
    collection_grace: Option<ConfigDuration>,
    /// How often the worker runs each task kind.
    #[serde(default)]
    tasks: Schedules,
    /// How many uploads one process stores concurrently, 16 by default.
    /// Further uploads wait for a free slot. Each upload buffers up to 40 MiB.
    max_uploads: Option<NonZeroUsize>,
}

impl Config {
    /// Reads and parses the configuration file.
    pub(crate) fn load(path: &path::Path) -> Result<Self, ConfigError> {
        let text = fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_owned(),
            source,
        })?;
        toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.to_owned(),
            source,
        })
    }

    /// Connects every store to its bucket.
    ///
    /// Fails if two stores share objects, since each would collect the
    /// other's objects.
    pub(crate) fn content(&self) -> Result<Content, ConfigError> {
        for (store, config) in &self.stores {
            let shared = self
                .stores
                .iter()
                .find(|(other, other_config)| other != &store && config.contains(other_config));
            if let Some((other, _)) = shared {
                return Err(ConfigError::SharedStorage {
                    store: store.clone(),
                    other: other.clone(),
                });
            }
        }
        let mut stores = BTreeMap::new();
        for (name, store) in &self.stores {
            let max_size: Option<u64> = store.max_size.map(Into::into);
            if max_size == Some(0) {
                return Err(ConfigError::MaxSize {
                    store: name.clone(),
                });
            }
            let objects = store.connect(name, RetryConfig::default())?;
            let writes = store.connect(name, WRITE_RETRY)?;
            stores.insert(name.clone(), Store::new(objects, writes, max_size));
        }
        let grace = self
            .collection_grace
            .map_or(DEFAULT_COLLECTION_GRACE, Into::into);
        if grace < SAFE_COLLECTION_GRACE {
            tracing::warn!(
                grace_seconds = grace.as_secs(),
                "collection_grace is short, uploads that take longer fail"
            );
        }
        Ok(Content::new(
            Stores::new(stores),
            grace,
            self.max_uploads.unwrap_or(DEFAULT_MAX_UPLOADS),
        ))
    }

    /// The periods of the task kinds.
    ///
    /// Fails if a period is zero.
    pub(crate) fn schedules(&self) -> Result<&Schedules, ConfigError> {
        if self.tasks.is_valid() {
            Ok(&self.tasks)
        } else {
            Err(ConfigError::Period)
        }
    }

    /// Sets up the caches.
    ///
    /// Fails if a cache references an unknown store, or if a fallback
    /// references an unknown cache or a cache that has a fallback itself.
    pub(crate) fn caches(&self) -> Result<Caches, ConfigError> {
        for (name, cache) in &self.caches {
            match (&cache.store, cache.protocol) {
                (Some(store), ProtocolName::Files | ProtocolName::Nix)
                    if !self.stores.contains_key(store) =>
                {
                    return Err(ConfigError::Store {
                        cache: name.clone(),
                        store: store.clone(),
                    });
                }
                (Some(_), ProtocolName::Files | ProtocolName::Nix)
                | (None, ProtocolName::Hashserv) => {}
                (None, ProtocolName::Files | ProtocolName::Nix)
                | (Some(_), ProtocolName::Hashserv) => {
                    return Err(ConfigError::StoreSetting {
                        cache: name.clone(),
                    });
                }
            }
        }
        let mut caches = BTreeMap::new();
        for (name, cache) in self
            .caches
            .iter()
            .filter(|(_, cache)| cache.fallback.is_none())
        {
            caches.insert(name.clone(), Arc::new(cache.build(name, None)?));
        }
        for (name, cache) in &self.caches {
            let Some(fallback) = &cache.fallback else {
                continue;
            };
            let fallback = caches
                .get(fallback)
                .cloned()
                .ok_or_else(|| ConfigError::Fallback {
                    cache: name.clone(),
                    fallback: fallback.clone(),
                })?;
            caches.insert(name.clone(), Arc::new(cache.build(name, Some(fallback))?));
        }
        Ok(Caches::new(caches))
    }

    /// The URL that clients use for the server.
    pub(crate) fn public_url(&self) -> Option<&str> {
        self.public_url.as_deref()
    }

    /// Sets up the token exchange.
    ///
    /// Fails if a tier references an unknown cache.
    pub(crate) fn exchange(self, key: TokenKey) -> Result<Exchange, ConfigError> {
        for tier in self.tiers.iter() {
            if let Some(cache) = tier
                .caches()
                .find(|cache| !self.caches.contains_key(*cache))
            {
                return Err(ConfigError::TierCache {
                    tier: tier.name.clone(),
                    cache: cache.clone(),
                });
            }
        }
        let client = Client::builder()
            .timeout(FETCH_TIMEOUT)
            .build()
            .map_err(ConfigError::HttpClient)?;
        let issuers = self
            .issuers
            .into_values()
            .map(|issuer| Issuer::new(issuer, client.clone()))
            .collect();
        let lifetime = self
            .token_lifetime
            .map_or(DEFAULT_TOKEN_LIFETIME, Into::into);
        Ok(Exchange::new(issuers, self.tiers, key, lifetime))
    }
}

/// The configuration of one store.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoreConfig {
    /// The bucket that holds the objects.
    bucket: String,
    /// A key prefix within the bucket.
    prefix: Option<String>,
    /// The size that eviction keeps the store under by deleting the least
    /// recently used entries. Eviction shrinks the store to 90% of it. It
    /// runs every 10 minutes and when the bucket refuses a write.
    ///
    /// Only content that entries reference counts. Set it below the bucket's
    /// quota to leave room for uploads and for content that awaits collection.
    /// Evicted content stays in the bucket for up to `collection_grace` plus
    /// one eviction period, so leave room for that much uploaded content.
    max_size: Option<ConfigSize>,
}

impl StoreConfig {
    /// Whether the other store's chunk objects lie among this store's.
    fn contains(&self, other: &Self) -> bool {
        self.bucket == other.bucket && other.chunks().prefix_matches(&self.chunks())
    }

    /// Where the chunk objects lie in the bucket.
    fn chunks(&self) -> Path {
        let prefix = Path::from(self.prefix.as_deref().unwrap_or_default());
        prefix
            .parts()
            .chain(Path::from(CHUNK_PREFIX).parts())
            .collect()
    }

    /// Creates a client for the bucket.
    fn connect(
        &self,
        name: &StoreName,
        retry: RetryConfig,
    ) -> Result<Arc<dyn ObjectStore>, ConfigError> {
        let store = AmazonS3Builder::from_env()
            .with_bucket_name(&self.bucket)
            .with_retry(retry)
            .build()
            .map_err(|source| ConfigError::Storage {
                store: name.clone(),
                source,
            })?;
        Ok(match self.prefix.as_deref() {
            Some(prefix) if !prefix.is_empty() => {
                Arc::new(PrefixStore::new(store, Path::from(prefix)))
            }
            _ => Arc::new(store),
        })
    }
}

/// The configuration of one cache.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CacheConfig {
    /// The store that new chunks go to. Required unless the protocol is
    /// hashserv, which doesn't store content.
    store: Option<StoreName>,
    /// Whether content is split into deduplicated, compressed chunks.
    ///
    /// Use it for content that isn't compressed already.
    #[serde(default)]
    chunking: bool,
    /// The protocol that clients speak.
    #[serde(default)]
    protocol: ProtocolName,
    /// What clients use the cache for, such as `sstate` or `downloads`.
    ///
    /// Defaults to the protocol name.
    role: Option<String>,
    /// The Nix secret key that signs narinfos. Required for Nix caches.
    signing_key: Option<path::PathBuf>,
    /// The `Priority` in `nix-cache-info`. Lower numbers are preferred.
    priority: Option<u32>,
    /// How long entries are kept after they were last read or written.
    retention: Option<ConfigDuration>,
    /// How long new entries are kept unless they are read again at least an
    /// hour after they were written. Entries that were read again are kept
    /// for the retention. Eviction deletes entries on probation first.
    ///
    /// Entries expire when `prune` runs, so set `tasks.prune` to check more
    /// often. At least 1h, and not for hashserv caches.
    probation: Option<ConfigDuration>,
    /// The cache to read from when an entry is missing.
    fallback: Option<CacheName>,
    /// Whether anyone may read the cache without a token, such as CI jobs
    /// for pull requests from forks.
    #[serde(default)]
    public: bool,
}

impl CacheConfig {
    /// Creates the cache.
    ///
    /// Nix caches always chunk, because NARs are uncompressed.
    fn build(&self, name: &CacheName, fallback: Option<Arc<Cache>>) -> Result<Cache, ConfigError> {
        let protocol = match (self.protocol, &self.signing_key) {
            (ProtocolName::Files, None) if self.priority.is_none() => Protocol::Files,
            (ProtocolName::Hashserv, None) if self.priority.is_none() && !self.chunking => {
                Protocol::Hashserv
            }
            (ProtocolName::Nix, Some(path)) => Protocol::Nix(NixCache::new(
                SigningKey::load(path).map_err(|source| ConfigError::SigningKey {
                    cache: name.clone(),
                    source,
                })?,
                self.priority.unwrap_or(DEFAULT_NIX_PRIORITY),
            )),
            (ProtocolName::Files | ProtocolName::Hashserv, _) | (ProtocolName::Nix, None) => {
                return Err(ConfigError::NixSettings {
                    cache: name.clone(),
                });
            }
        };
        if self
            .probation
            .is_some_and(|probation| Duration::from(probation) < MIN_PROBATION)
        {
            return Err(ConfigError::ShortProbation {
                cache: name.clone(),
            });
        }
        if self.probation.is_some() && self.protocol == ProtocolName::Hashserv {
            return Err(ConfigError::Probation {
                cache: name.clone(),
            });
        }
        if let Some(fallback) = &fallback
            && fallback.protocol().name() != self.protocol
        {
            return Err(ConfigError::FallbackProtocol {
                cache: name.clone(),
            });
        }
        let chunking = self.chunking || self.protocol == ProtocolName::Nix;
        let cache = Cache::new(
            name.clone(),
            self.store.clone(),
            chunking,
            self.retention.map(Into::into),
            protocol,
            self.role.clone(),
            fallback,
        );
        let cache = match self.probation {
            Some(probation) => cache.with_probation(probation.into()),
            None => cache,
        };
        Ok(if self.public {
            cache.with_public_reads()
        } else {
            cache
        })
    }
}

/// Errors from loading the configuration.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ConfigError {
    /// A fallback references a missing cache or one with its own fallback.
    #[error("cache {cache} falls back to {fallback}, which is missing or has a fallback itself")]
    Fallback {
        /// The cache with the fallback.
        cache: CacheName,
        /// The fallback cache.
        fallback: CacheName,
    },
    /// A cache falls back to a cache with another protocol.
    #[error("cache {cache} falls back to a cache with another protocol")]
    FallbackProtocol {
        /// The cache with the fallback.
        cache: CacheName,
    },
    /// The HTTP client for fetching issuer keys can't be created.
    #[error("failed to create the HTTP client")]
    HttpClient(#[source] reqwest::Error),
    /// A cache sets Nix settings without being a Nix cache, or is a Nix cache
    /// without a signing key.
    #[error(
        "cache {cache}: signing_key and priority only apply to nix caches, which need signing_key"
    )]
    NixSettings {
        /// The cache.
        cache: CacheName,
    },
    /// A store's maximum size is zero.
    #[error("store {store}: max_size must be larger than zero")]
    MaxSize {
        /// The store.
        store: StoreName,
    },
    /// A task period is zero.
    #[error("task periods must be longer than zero")]
    Period,
    /// A probation is too short for any entry to be promoted.
    #[error("cache {cache}: probation must be at least 1h")]
    ShortProbation {
        /// The cache.
        cache: CacheName,
    },
    /// A hashserv cache has a probation.
    #[error("cache {cache}: probation doesn't apply to hashserv caches")]
    Probation {
        /// The cache.
        cache: CacheName,
    },
    /// The file isn't valid.
    #[error("failed to parse {}", path.display())]
    Parse {
        /// The configuration file.
        path: path::PathBuf,
        /// The parser error.
        #[source]
        source: TomlError,
    },
    /// The stores share objects.
    #[error("stores {store} and {other} use the same bucket and prefix")]
    SharedStorage {
        /// The store whose prefix contains the other's.
        store: StoreName,
        /// The other store.
        other: StoreName,
    },
    /// The file can't be read.
    #[error("failed to read {}", path.display())]
    Read {
        /// The configuration file.
        path: path::PathBuf,
        /// The error from the operating system.
        #[source]
        source: io::Error,
    },
    /// A signing key can't be loaded.
    #[error("failed to load the signing key of cache {cache}")]
    SigningKey {
        /// The cache.
        cache: CacheName,
        /// The error from loading the key.
        #[source]
        source: SigningKeyError,
    },
    /// A cache has a store although its protocol doesn't store content, or
    /// lacks one although it does.
    #[error("cache {cache}: files and nix caches need a store, hashserv caches have none")]
    StoreSetting {
        /// The cache.
        cache: CacheName,
    },
    /// A cache references an unknown store.
    #[error("cache {cache} names the unknown store {store}")]
    Store {
        /// The cache.
        cache: CacheName,
        /// The unknown store.
        store: StoreName,
    },
    /// A tier references an unknown cache.
    #[error("tier {tier} names the unknown cache {cache}")]
    TierCache {
        /// The tier.
        tier: String,
        /// The unknown cache.
        cache: CacheName,
    },
    /// The object storage client can't be created.
    #[error("failed to set up the store {store}")]
    Storage {
        /// The store.
        store: StoreName,
        /// The error from the storage client.
        #[source]
        source: object_store::Error,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(bucket: &str, prefix: Option<&str>) -> StoreConfig {
        StoreConfig {
            bucket: bucket.to_owned(),
            prefix: prefix.map(str::to_owned),
            max_size: None,
        }
    }

    #[test]
    fn finds_stores_that_share_objects() {
        let root = store("cache", None);
        assert!(
            root.contains(&store("cache", Some("/"))),
            "the same objects"
        );
        assert!(
            !root.contains(&store("cache", Some("short"))),
            "a prefix next to the chunks"
        );
        assert!(
            root.contains(&store("cache", Some("chunks/old"))),
            "a prefix within the chunks"
        );
        assert!(!root.contains(&store("other", None)), "another bucket");
    }

    #[test]
    fn rejects_short_probations() {
        let config: Config = toml::from_str(
            "[stores.s]\nbucket = \"b\"\n[caches.main]\nstore = \"s\"\nprobation = \"30m\"",
        )
        .unwrap();
        assert!(
            matches!(
                config.caches(),
                Err(ConfigError::ShortProbation { cache: _ })
            ),
            "no entry could be promoted"
        );
    }

    #[test]
    fn rejects_zero_task_periods() {
        let config: Config =
            toml::from_str("stores = {}\ncaches = {}\n[tasks]\nevict = \"0s\"").unwrap();
        assert!(
            matches!(config.schedules(), Err(ConfigError::Period)),
            "a zero period is rejected"
        );
    }
}
