//! The `nix push` command.

use core::error::Error;
use std::collections::{BTreeSet, HashSet};

use bytes::Bytes;
use clap::Args;
use futures::{FutureExt as _, StreamExt as _, TryStreamExt as _, future, stream};
use reqwest::{Body, Client, StatusCode};
use serde::{Deserialize, Serialize};
use tokio_util::io::ReaderStream;
use url::Url;

use crate::nix::{self, Closure, Derivations, NixError, PathInfo};
use crate::pause::Pause;
use crate::target::{Connection, Target};

/// How many store paths one missing-paths request checks.
const MISSING_BATCH: usize = 1000;

/// Command-line arguments of `nix push`.
#[derive(Debug, Args)]
pub(crate) struct PushArgs {
    /// The Nix cache.
    #[command(flatten)]
    target: Target,
    /// The store paths to push, with everything they reference.
    #[arg(required = true)]
    paths: Vec<String>,
}

/// The answer to a missing-paths request.
#[derive(Debug, Deserialize)]
struct Missing {
    /// The hash parts of the store paths that the cache lacks.
    missing: Vec<String>,
}

/// The metadata of an uploaded NAR.
#[derive(Debug, Serialize)]
struct UploadInfo<'a> {
    /// The full store path.
    store_path: &'a str,
    /// The full store paths that the path references.
    references: &'a [String],
    /// The full store path of the derivation that built the path.
    deriver: Option<&'a str>,
    /// The system that built the path, if its derivation is in the store.
    system: Option<&'a str>,
    /// The content address of a content-addressed path.
    ca: Option<&'a str>,
    /// The SHA-256 of the NAR.
    nar_hash: &'a str,
    /// The size of the NAR.
    nar_size: u64,
}

/// The body of a missing-paths request.
#[derive(Debug, Serialize)]
struct MissingRequest<'a> {
    /// The hash parts of the store paths to ask about.
    hashes: &'a [&'a str],
}

/// What a push did.
#[derive(Debug)]
pub(crate) struct Pushed {
    /// The closure of the pushed paths.
    pub(crate) closure: Closure,
    /// The paths that weren't uploaded because they or their references
    /// failed.
    pub(crate) failed: HashSet<String>,
    /// The missing paths that weren't uploaded because their derivation sets
    /// `granarySkip` and no uploaded path needs them.
    pub(crate) skipped: HashSet<String>,
}

/// Where and how to upload NARs.
#[derive(Debug)]
struct Uploader<'a> {
    /// The HTTP client.
    http: Client,
    /// The upload endpoint.
    url: Url,
    /// The server.
    connection: &'a Connection,
    /// The derivations in the closure.
    derivations: Derivations,
}

impl PushArgs {
    /// Uploads the closure of the paths, except what the cache has.
    pub(crate) async fn run(self) -> Result<(), PushError> {
        let pushed = push(
            self.target.connection(),
            self.target.cache(),
            &self.paths,
            |_| false,
        )
        .await?;
        if !pushed.failed.is_empty() && self.target.connection().pause().remaining().is_some() {
            return Err(PushError::Paused);
        }
        if !pushed.failed.is_empty() {
            return Err(PushError::Failed(pushed.failed.len()));
        }
        Ok(())
    }
}

impl Uploader<'_> {
    /// Uploads the NAR of one store path.
    async fn upload(&self, path: &str, info: &PathInfo) -> Result<(), PushError> {
        if self.connection.pause().remaining().is_some() {
            return Err(PushError::Paused);
        }
        let metadata = UploadInfo {
            store_path: path,
            references: &info.references,
            deriver: info.deriver.as_deref(),
            system: info
                .deriver
                .as_deref()
                .and_then(|deriver| self.derivations.system(deriver)),
            ca: info.ca.as_deref(),
            nar_hash: &info.nar_hash,
            nar_size: info.nar_size,
        };
        let mut line = serde_json::to_vec(&metadata).map_err(PushError::Metadata)?;
        line.push(b'\n');
        let mut dump = nix::dump(path)?;
        let stdout = dump.stdout.take().ok_or(PushError::Dump)?;
        let body = stream::iter([Ok(Bytes::from(line))]).chain(ReaderStream::new(stdout));
        let response = self
            .http
            .put(self.url.clone())
            .bearer_auth(self.connection.token())
            .body(Body::wrap_stream(body))
            .send()
            .await
            .map_err(|source| PushError::Upload {
                path: path.to_owned(),
                source,
            })?;
        let dumped = dump
            .wait()
            .await
            .map_err(|err| PushError::Nix(NixError::Spawn(err)))?;
        if !dumped.success() {
            return Err(PushError::Dump);
        }
        match response.status() {
            StatusCode::CREATED => tracing::info!(path, "uploaded"),
            StatusCode::NO_CONTENT => tracing::info!(path, "already cached"),
            _ if Pause::requested(&response) => {
                self.connection.pause().start(&response);
                return Err(PushError::Paused);
            }
            status => {
                return Err(PushError::Rejected {
                    path: path.to_owned(),
                    status,
                });
            }
        }
        Ok(())
    }
}

/// Errors from pushing store paths.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PushError {
    /// Some store paths weren't uploaded.
    #[error("failed to upload {0} store paths")]
    Failed(usize),
    /// `nix store dump-path` failed.
    #[error("failed to dump a store path")]
    Dump,
    /// The upload metadata can't be encoded.
    #[error("failed to encode the upload metadata")]
    Metadata(#[source] serde_json::Error),
    /// Asking which paths are missing failed.
    #[error("failed to ask the cache which paths it lacks")]
    Missing(#[source] reqwest::Error),
    /// Nix failed.
    #[error(transparent)]
    Nix(#[from] NixError),
    /// The server can't store uploads right now, so they are paused.
    #[error("the server paused uploads")]
    Paused,
    /// The cache rejected an upload.
    #[error("the cache rejected {path} with {status}")]
    Rejected {
        /// The store path.
        path: String,
        /// The response status.
        status: StatusCode,
    },
    /// Sending an upload failed.
    #[error("failed to upload {path}")]
    Upload {
        /// The store path.
        path: String,
        /// The error from the HTTP client.
        #[source]
        source: reqwest::Error,
    },
}

/// Uploads the closure of `paths` to `cache`, except what the cache has and
/// the paths that are `cached`. A path that fails is logged and skipped,
/// with the paths that reference it.
pub(crate) async fn push<F>(
    connection: &Connection,
    cache: &str,
    paths: &[String],
    cached: F,
) -> Result<Pushed, PushError>
where
    F: Fn(&str) -> bool + Sync,
{
    let closure = Closure::of(paths).await?;
    let derivations: BTreeSet<&str> = closure
        .iter()
        .filter_map(|(_, info)| info.deriver.as_deref())
        .collect();
    let http = Client::new();
    let missing_url = connection.url(["_api", "nix", cache, "missing"]);
    let hashes = closure
        .iter()
        .filter(|(path, _)| !cached(path))
        .filter_map(|(path, _)| nix::hash_part(path));
    let missing: HashSet<String> = stream::iter(hashes)
        .chunks(MISSING_BATCH)
        .then(|batch| ask_missing(&http, &missing_url, connection, batch))
        .map_ok(|batch| stream::iter(batch).map(Ok::<_, PushError>))
        .try_flatten()
        .try_collect()
        .await?;
    tracing::info!(
        closure = closure.len(),
        missing = missing.len(),
        "checked the cache"
    );
    let uploader = Uploader {
        http,
        url: connection.url(["_api", "nix", cache, "upload"]),
        connection,
        derivations: Derivations::read(&derivations).await?,
    };
    let wanted = |path: &str| {
        nix::hash_part(path).is_some_and(|hash| missing.contains(hash)) && !cached(path)
    };
    let skipped = closure.skipped(wanted, |info| {
        info.deriver
            .as_deref()
            .is_some_and(|deriver| uploader.derivations.skips(deriver))
    });
    for path in &skipped {
        tracing::info!(path, "skipped because of granarySkip");
    }
    let rounds = closure.rounds(|path| wanted(path) && !skipped.contains(path));
    let skipped = skipped.into_iter().map(str::to_owned).collect();
    let mut failed = HashSet::new();
    for mut round in rounds {
        let mut blocked = Vec::new();
        round.retain(|(path, info)| {
            let ready = !info
                .references
                .iter()
                .any(|reference| failed.contains(reference));
            if !ready {
                tracing::info!(path, "skipped because a reference failed");
                blocked.push(*path);
            }
            ready
        });
        failed.extend(blocked.into_iter().map(str::to_owned));
        stream::iter(round)
            .map(|(path, info)| {
                uploader
                    .upload(path, info)
                    .map(move |uploaded| (path, uploaded))
            })
            .buffer_unordered(connection.jobs())
            .for_each(|(path, uploaded)| {
                match uploaded {
                    Ok(()) => {}
                    Err(PushError::Paused) => {
                        failed.insert(path.to_owned());
                    }
                    Err(err) => {
                        tracing::warn!(error = &err as &dyn Error, path, "push failed");
                        failed.insert(path.to_owned());
                    }
                }
                future::ready(())
            })
            .await;
    }
    Ok(Pushed {
        closure,
        failed,
        skipped,
    })
}

/// Asks the cache which store paths of a batch it lacks.
async fn ask_missing(
    http: &Client,
    url: &Url,
    connection: &Connection,
    hashes: Vec<&str>,
) -> Result<Vec<String>, PushError> {
    if connection.pause().remaining().is_some() {
        return Err(PushError::Paused);
    }
    let answer: Missing = http
        .post(url.clone())
        .bearer_auth(connection.token())
        .json(&MissingRequest { hashes: &hashes })
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(PushError::Missing)?
        .json()
        .await
        .map_err(PushError::Missing)?;
    Ok(answer.missing)
}
