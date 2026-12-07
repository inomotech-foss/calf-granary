//! Reading and writing objects in caches.

mod hashserv;
mod metrics;
mod nix;

use core::error::Error;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::header::{
    CONTENT_LENGTH, CONTENT_TYPE, ETAG, LAST_MODIFIED, RETRY_AFTER, WWW_AUTHENTICATE,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use deadpool_postgres::{Client, Pool};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use self::hashserv::HashservStats;
use self::metrics::{Lookup, ObjectMetrics, Upload};
use super::credential;
use crate::access::{AccessLog, Accessed};
use crate::cache::{Cache, Caches, Hit, ObjectKey, Protocol, PutError, Stored};
use crate::content::{Content, Encoding, WriteError};
use crate::store::{Pause, PauseReason};
use crate::token::{Grant, TokenKey};

/// The most keys one missing-keys request may ask about.
const MAX_KEYS: usize = 10_000;

/// How many NAR files are compressed with xz concurrently.
const XZ_CONCURRENCY: usize = 2;

/// Shared state of the object routes.
#[derive(Clone, Debug)]
struct Objects {
    /// The caches.
    caches: Arc<Caches>,
    /// The content of the entries.
    content: Arc<Content>,
    /// Postgres connections.
    pool: Pool,
    /// Where reads are recorded.
    access: Arc<AccessLog>,
    /// The key that verifies write tokens.
    key: TokenKey,
    /// Records reads and writes.
    metrics: ObjectMetrics,
    /// Request statistics of hashserv caches.
    hashserv: Arc<HashservStats>,
    /// Limits the NAR files compressed with xz concurrently.
    xz: Arc<Semaphore>,
}

/// Why a request may not read a cache.
#[derive(Clone, Copy, Debug)]
enum ReadDenied {
    /// The request has no valid token.
    Unauthenticated,
    /// The token doesn't grant the cache.
    NotGranted,
}

impl IntoResponse for ReadDenied {
    fn into_response(self) -> Response {
        match self {
            Self::Unauthenticated => (
                StatusCode::UNAUTHORIZED,
                [(
                    WWW_AUTHENTICATE,
                    HeaderValue::from_static("Basic realm=\"granary\""),
                )],
            )
                .into_response(),
            Self::NotGranted => StatusCode::FORBIDDEN.into_response(),
        }
    }
}

/// A question about which keys a cache lacks.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MissingRequest {
    /// The keys.
    keys: Vec<String>,
}

/// The keys that a cache lacks.
#[derive(Debug, Serialize)]
struct MissingResponse {
    /// The keys that neither the cache nor its fallback has.
    missing: Vec<String>,
}

impl Objects {
    /// Looks up an entry and records the read.
    async fn fetch(&self, client: &Client, found: &Cache, key: &str) -> Result<Hit, StatusCode> {
        let cache = found.name();
        let object =
            ObjectKey::try_from(key.to_owned()).map_err(|_invalid| StatusCode::BAD_REQUEST)?;
        match found.get(client, &object).await {
            Ok(Some(hit)) => {
                let lookup = if hit.fallback {
                    Lookup::Fallback
                } else {
                    Lookup::Hit
                };
                self.metrics.lookup(cache, lookup);
                self.access.record(Accessed {
                    cache: hit.cache.clone(),
                    key: object,
                });
                Ok(hit)
            }
            Ok(None) => {
                self.metrics.lookup(cache, Lookup::Miss);
                Err(StatusCode::NOT_FOUND)
            }
            Err(err) => {
                self.metrics.lookup(cache, Lookup::Error);
                tracing::error!(
                    error = &err as &dyn Error,
                    cache = cache.as_ref(),
                    key,
                    "failed to look up an entry"
                );
                Err(StatusCode::SERVICE_UNAVAILABLE)
            }
        }
    }

    /// Checks that the cache is public or the request contains a granary
    /// token that may read it.
    ///
    /// Refusals without a token challenge for basic authentication, so that
    /// clients like wget send their netrc credentials.
    fn authorize_read(&self, headers: &HeaderMap, cache: &Cache) -> Result<(), ReadDenied> {
        if cache.is_public() {
            return Ok(());
        }
        let grant = credential(headers)
            .and_then(|token| self.key.verify(&token).ok())
            .ok_or(ReadDenied::Unauthenticated)?;
        if grant.access.may_read(cache.name().as_ref()) {
            Ok(())
        } else {
            Err(ReadDenied::NotGranted)
        }
    }

    /// Checks that the request contains a granary token that may write to the
    /// cache.
    fn authorize(&self, headers: &HeaderMap, cache: &str) -> Result<Grant, StatusCode> {
        let token = credential(headers).ok_or(StatusCode::UNAUTHORIZED)?;
        let grant = self.key.verify(&token).map_err(|err| {
            tracing::info!(error = &err as &dyn Error, "rejected a write token");
            StatusCode::UNAUTHORIZED
        })?;
        if grant.access.may_write(cache) {
            Ok(grant)
        } else {
            tracing::info!(sub = grant.sub, cache, "rejected a write outside the grant");
            Err(StatusCode::FORBIDDEN)
        }
    }

    /// Takes a database connection.
    async fn client(&self) -> Result<Client, StatusCode> {
        self.pool.get().await.map_err(|err| {
            tracing::error!(
                error = &err as &dyn Error,
                "failed to get a database connection"
            );
            StatusCode::SERVICE_UNAVAILABLE
        })
    }
}

/// Builds the router for reading and writing objects.
pub(super) fn router(
    caches: Arc<Caches>,
    content: Arc<Content>,
    pool: Pool,
    access: Arc<AccessLog>,
    key: TokenKey,
) -> Router {
    Router::new()
        .route(
            "/{cache}/{*key}",
            get(get_object).head(head_object).put(put_object),
        )
        .route("/_api/nix/{cache}/upload", put(nix::upload))
        .route("/_api/nix/{cache}/missing", post(nix::missing))
        .route("/_api/nix/{cache}/public-key", get(nix::public_key))
        .route("/_hashserv/{cache}", get(hashserv::connect))
        .route("/_api/files/{cache}/missing", post(missing))
        .with_state(Objects {
            caches,
            content,
            pool,
            access,
            key,
            metrics: ObjectMetrics::new(),
            hashserv: Arc::new(HashservStats::new()),
            xz: Arc::new(Semaphore::new(XZ_CONCURRENCY)),
        })
}

/// Streams an object, from the fallback cache if needed.
async fn get_object(
    State(state): State<Objects>,
    path: Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Path((cache, key)) = &path;
    let Some(found) = state.caches.get(cache) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Err(denied) = state.authorize_read(&headers, found) {
        return denied.into_response();
    }
    if let Protocol::Nix(settings) = found.protocol() {
        return nix::get(&state, found, settings, key, false).await;
    }
    serve_file(&state, found, key, false).await
}

/// Returns the headers of an object, from the fallback cache if needed.
async fn head_object(
    State(state): State<Objects>,
    path: Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Path((cache, key)) = &path;
    let Some(found) = state.caches.get(cache) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Err(denied) = state.authorize_read(&headers, found) {
        return denied.into_response();
    }
    if let Protocol::Nix(settings) = found.protocol() {
        return nix::get(&state, found, settings, key, true).await;
    }
    serve_file(&state, found, key, true).await
}

/// Serves the plain content of an entry, from the fallback cache if needed.
async fn serve_file(state: &Objects, cache: &Cache, key: &str, head: bool) -> Response {
    let client = match state.client().await {
        Ok(client) => client,
        Err(status) => return status.into_response(),
    };
    let hit = match state.fetch(&client, cache, key).await {
        Ok(hit) => hit,
        Err(status) => return status.into_response(),
    };
    if head {
        return object_headers(&hit).into_response();
    }
    match state
        .content
        .read(&client, hit.blob_id, Encoding::Plain)
        .await
    {
        Ok(stream) => {
            state.metrics.served(cache.name(), hit.size);
            (object_headers(&hit), Body::from_stream(stream)).into_response()
        }
        Err(err) => {
            tracing::error!(error = &err as &dyn Error, "failed to read an object");
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

/// Stores an object unless the cache already has it.
///
/// Needs a granary token that grants the cache. Answers `201 Created` for new
/// objects and `204 No Content` for existing ones.
async fn put_object(
    State(state): State<Objects>,
    Path((cache, key)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let grant = match state.authorize(&headers, &cache) {
        Ok(grant) => grant,
        Err(status) => return status.into_response(),
    };
    let Some(found) = state.caches.get(&cache) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match found.protocol() {
        Protocol::Files => {}
        Protocol::Nix(_) => return nix::put(&state, found, &key, body).await,
        Protocol::Hashserv => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
    let Ok(object) = ObjectKey::try_from(key) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    match found
        .put(
            &state.content,
            &state.pool,
            &object,
            body.into_data_stream(),
        )
        .await
    {
        Ok(Stored::New { size }) => {
            tracing::debug!(
                sub = grant.sub,
                cache,
                key = object.as_ref(),
                size,
                "stored an object"
            );
            state.metrics.upload(found.name(), Upload::Stored);
            state.metrics.stored(found.name(), size);
            StatusCode::CREATED.into_response()
        }
        Ok(Stored::Existing) => {
            state.metrics.upload(found.name(), Upload::Existing);
            StatusCode::NO_CONTENT.into_response()
        }
        Err(PutError::Write(err)) if let Some(pause) = err.pause() => {
            state.metrics.upload(found.name(), Upload::Refused);
            paused(pause)
        }
        Err(err @ PutError::Write(WriteError::Body(_))) => {
            state.metrics.upload(found.name(), Upload::Aborted);
            tracing::info!(
                error = &err as &dyn Error,
                cache,
                key = object.as_ref(),
                "upload aborted"
            );
            StatusCode::BAD_REQUEST.into_response()
        }
        Err(err) => {
            state.metrics.upload(found.name(), Upload::Error);
            tracing::error!(
                error = &err as &dyn Error,
                cache,
                key = object.as_ref(),
                "failed to store an object"
            );
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

/// Answers that writes are paused, with the seconds until they resume so
/// that clients stop uploading until then.
///
/// A full bucket answers `507 Insufficient Storage`, failing writes answer
/// `503 Service Unavailable`.
pub(super) fn paused(pause: Pause) -> Response {
    let status = match pause.reason {
        PauseReason::Full => StatusCode::INSUFFICIENT_STORAGE,
        PauseReason::Failing => StatusCode::SERVICE_UNAVAILABLE,
    };
    let seconds = pause.retry_after.as_secs().max(1);
    (status, [(RETRY_AFTER, seconds.to_string())]).into_response()
}

/// Answers which keys neither a files cache nor its fallback has.
async fn missing(
    State(state): State<Objects>,
    Path(cache): Path<String>,
    headers: HeaderMap,
    Json(request): Json<MissingRequest>,
) -> Response {
    let Some(found) = state.caches.get(&cache) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Err(denied) = state.authorize_read(&headers, found) {
        return denied.into_response();
    }
    if !matches!(found.protocol(), Protocol::Files) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if request.keys.len() > MAX_KEYS {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let Ok(keys) = request
        .keys
        .into_iter()
        .map(ObjectKey::try_from)
        .collect::<Result<Vec<_>, _>>()
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let client = match state.client().await {
        Ok(client) => client,
        Err(status) => return status.into_response(),
    };
    match found.missing(&client, &keys).await {
        Ok(missing) => Json(MissingResponse { missing }).into_response(),
        Err(err) => {
            tracing::error!(error = &err as &dyn Error, "failed to look up missing keys");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

/// The headers that describe an object.
fn object_headers(hit: &Hit) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(CONTENT_LENGTH, HeaderValue::from(hit.size));
    let last_modified = hit
        .created_at
        .to_utc()
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string();
    if let Ok(value) = HeaderValue::from_str(&last_modified) {
        headers.insert(LAST_MODIFIED, value);
    }
    if let Ok(value) = HeaderValue::from_str(&format!("\"{}\"", hit.hash)) {
        headers.insert(ETAG, value);
    }
    headers
}
