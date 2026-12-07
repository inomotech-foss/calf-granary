//! Writing content.

use core::error::Error;
use std::io;

use aws_lc_rs::error::Unspecified;
use bytes::Bytes;
use calf_granary_server_db::client::GenericClient;
use calf_granary_server_db::queries::content::{
    claim_chunks, insert_blob, insert_blob_chunks, insert_chunk, touch_chunk,
};
use calf_granary_server_db::queries::task::request_task;
use calf_granary_server_db::types::ChunkCompression;
use deadpool_postgres::{Pool, PoolError};
use futures::stream::FuturesOrdered;
use futures::{Stream, StreamExt as _};
use object_store::path::Path;
use object_store::{
    ObjectStore, ObjectStoreExt as _, PutMultipartOptions, PutOptions, PutPayload, WriteMultipart,
};
use tokio::task::{self, JoinError};

use super::chunker::Chunker;
use super::upload::Upload;
use super::{Content, new_object_key, zstd};
use crate::sha256::{Hasher, Sha256};
use crate::store::{Pause, PauseReason, StoreName};
use crate::tasks::TaskKind;

/// The size of the parts of multipart uploads. Smaller objects are uploaded
/// in one request.
const PART_SIZE: usize = 8 * 1024 * 1024;

/// Text in object storage errors that means the bucket can't take more.
///
/// - `QuotaExceeded` from Ceph and `MinIO`
/// - "quota is reached" from Garage
/// - `XMinioStorageFull` for a full disk
/// - HTTP 507
///
/// The errors include the bucket name, so the markers are whole phrases.
const FULL_MARKERS: [&str; 4] = [
    "quotaexceeded",
    "quota is reached",
    "storagefull",
    "507 insufficient storage",
];

/// How many parts of one object are uploaded concurrently.
const PART_CONCURRENCY: usize = 4;

/// How many chunks of one blob are stored concurrently.
const CHUNK_CONCURRENCY: usize = 8;

/// A blob whose chunks are stored but which no entry references yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NewBlob {
    /// The SHA-256 of the plain content.
    hash: Sha256,
    /// The size of the plain content in bytes.
    pub(crate) size: u64,
    /// The chunk IDs in order.
    chunks: Vec<i64>,
}

impl NewBlob {
    /// The SHA-256 of the plain content.
    pub(crate) const fn hash(&self) -> &Sha256 {
        &self.hash
    }
}

impl Content {
    /// Stores content as one uncompressed chunk in `store`.
    ///
    /// Fails fast while writes to the store are paused. A write that the
    /// bucket refuses as full, or several failed writes in a row, pause them.
    pub(crate) async fn write<S, E>(
        &self,
        pool: &Pool,
        store: &StoreName,
        body: S,
    ) -> Result<NewBlob, WriteError>
    where
        S: Stream<Item = Result<Bytes, E>> + Unpin + Send,
        E: Error + Send + Sync + 'static,
    {
        self.check_writable(store)?;
        match self.write_plain(pool, store, body).await {
            Ok(blob) => {
                self.stores.write_succeeded(store.as_ref());
                Ok(blob)
            }
            Err(err) => Err(self.check_failed(pool, store, err).await),
        }
    }

    /// Splits content into chunks and stores the new ones compressed with
    /// zstd in `store`.
    ///
    /// Fails fast while writes to the store are paused. A write that the
    /// bucket refuses as full, or several failed writes in a row, pause them.
    pub(crate) async fn write_chunked<S, E>(
        &self,
        pool: &Pool,
        store: &StoreName,
        body: S,
    ) -> Result<NewBlob, WriteError>
    where
        S: Stream<Item = Result<Bytes, E>> + Unpin + Send,
        E: Error + Send + Sync + 'static,
    {
        self.check_writable(store)?;
        match self.write_chunks(pool, store, body).await {
            Ok(blob) => {
                self.stores.write_succeeded(store.as_ref());
                Ok(blob)
            }
            Err(err) => Err(self.check_failed(pool, store, err).await),
        }
    }

    /// Fails while writes to the store are paused.
    pub(super) fn check_writable(&self, store: &StoreName) -> Result<(), WriteError> {
        self.stores.paused(store.as_ref()).map_or(Ok(()), |pause| {
            Err(WriteError::Paused {
                store: store.clone(),
                pause,
            })
        })
    }

    /// Pauses writes to the store and requests an eviction if the bucket
    /// refused the write as full, or if several writes failed in a row.
    pub(super) async fn check_failed(
        &self,
        pool: &Pool,
        store: &StoreName,
        err: WriteError,
    ) -> WriteError {
        let WriteError::Store(source) = err else {
            return err;
        };
        let reason = if refuses_writes(&source) {
            PauseReason::Full
        } else if self.stores.write_failed(store.as_ref()) {
            PauseReason::Failing
        } else {
            return WriteError::Store(source);
        };
        let Some(pause) = self.stores.pause(store.as_ref(), reason) else {
            return WriteError::Store(source);
        };
        tracing::warn!(
            error = &source as &dyn Error,
            store = store.as_ref(),
            ?reason,
            retry_after_seconds = pause.retry_after.as_secs(),
            "pausing writes to the store"
        );
        request_eviction(pool).await;
        WriteError::Refused {
            store: store.clone(),
            pause,
            source,
        }
    }

    /// Stores content as one uncompressed chunk in `store`.
    ///
    /// A database connection is only taken once the object is stored. If an
    /// identical chunk exists, the new object is deleted again and the
    /// existing chunk is used.
    async fn write_plain<S, E>(
        &self,
        pool: &Pool,
        store: &StoreName,
        body: S,
    ) -> Result<NewBlob, WriteError>
    where
        S: Stream<Item = Result<Bytes, E>> + Unpin + Send,
        E: Error + Send + Sync + 'static,
    {
        let objects = self
            .stores
            .writer(store.as_ref())
            .ok_or_else(|| WriteError::UnknownStore(store.clone()))?;
        let _permit = self.uploads.acquire().await.ok();
        let key = new_object_key().map_err(WriteError::Random)?;
        let (hash, size) = upload(objects.as_ref(), &key, body).await?;
        let stored_size = i64::try_from(size).map_err(|_overflow| WriteError::TooLarge)?;
        let client = match pool.get().await {
            Ok(client) => client,
            Err(err) => {
                discard(objects.as_ref(), &key).await;
                return Err(WriteError::Connect(err));
            }
        };
        let inserted = insert_chunk()
            .bind(
                &client,
                &hash.as_bytes().as_slice(),
                &stored_size,
                &ChunkCompression::Plain,
                &stored_size,
                &store.as_ref(),
                &key.as_ref(),
            )
            .one()
            .await;
        let chunk = match inserted {
            Ok(chunk) => chunk,
            Err(err) => {
                discard(objects.as_ref(), &key).await;
                return Err(WriteError::Database(err));
            }
        };
        if !chunk.inserted {
            discard(objects.as_ref(), &key).await;
        }
        Ok(NewBlob {
            hash,
            size,
            chunks: vec![chunk.id],
        })
    }

    /// Splits content into chunks and stores the new ones compressed with
    /// zstd in `store`.
    ///
    /// Chunks that exist already, in any store, are reused.
    async fn write_chunks<S, E>(
        &self,
        pool: &Pool,
        store: &StoreName,
        mut body: S,
    ) -> Result<NewBlob, WriteError>
    where
        S: Stream<Item = Result<Bytes, E>> + Unpin + Send,
        E: Error + Send + Sync + 'static,
    {
        let objects = self
            .stores
            .writer(store.as_ref())
            .ok_or_else(|| WriteError::UnknownStore(store.clone()))?
            .as_ref();
        let _permit = self.uploads.acquire().await.ok();
        let mut hash = Hasher::new();
        let mut size = 0u64;
        let mut chunker = Chunker::default();
        let mut ready = Vec::new();
        let mut pending = FuturesOrdered::new();
        let mut chunks = Vec::new();
        let mut finished = false;
        while !finished {
            if let Some(bytes) = body.next().await {
                let bytes = bytes.map_err(|source| WriteError::Body(Box::new(source)))?;
                hash.update(&bytes);
                size = size.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
                chunker.push(&bytes, &mut ready);
            } else {
                finished = true;
                chunker.finish(&mut ready);
            }
            #[expect(
                clippy::iter_with_drain,
                reason = "draining keeps the allocation for the next read"
            )]
            for chunk in ready.drain(..) {
                if pending.len() >= CHUNK_CONCURRENCY
                    && let Some(id) = pending.next().await
                {
                    chunks.push(id?);
                }
                pending.push_back(store_chunk(pool, objects, store, chunk));
            }
        }
        while let Some(id) = pending.next().await {
            chunks.push(id?);
        }
        Ok(NewBlob {
            hash: hash.finish(),
            size,
            chunks,
        })
    }

    /// Records a blob and its chunks and returns its ID.
    ///
    /// Run this in the transaction that references the blob. Fails if
    /// collection took a chunk while the blob was uploaded.
    pub(crate) async fn commit<C>(&self, client: &C, blob: &NewBlob) -> Result<i64, WriteError>
    where
        C: GenericClient + Sync,
    {
        let size = i64::try_from(blob.size).map_err(|_overflow| WriteError::TooLarge)?;
        let row = insert_blob()
            .bind(client, &blob.hash.as_bytes().as_slice(), &size)
            .one()
            .await?;
        if row.inserted {
            let all_valid = claim_chunks()
                .bind(client, &blob.chunks.as_slice())
                .one()
                .await?;
            if !all_valid {
                return Err(WriteError::Collected);
            }
            insert_blob_chunks()
                .bind(client, &row.id, &blob.chunks.as_slice())
                .await?;
        }
        Ok(row.id)
    }
}

/// Errors from writing content.
#[derive(Debug, thiserror::Error)]
pub(crate) enum WriteError {
    /// Reading the body failed, usually because the client disconnected.
    #[error("failed to read the content")]
    Body(#[source] Box<dyn Error + Send + Sync>),
    /// Collection deleted a chunk before the blob was recorded.
    #[error("a chunk was collected during the upload")]
    Collected,
    /// Compressing a chunk failed.
    #[error("failed to compress a chunk")]
    Compress(#[source] io::Error),
    /// Getting a database connection failed.
    #[error("failed to get a database connection")]
    Connect(#[source] PoolError),
    /// Recording the content failed.
    #[error("failed to record the content")]
    Database(#[from] tokio_postgres::Error),
    /// Generating a random object key failed.
    #[error("failed to generate an object key")]
    Random(#[source] Unspecified),
    /// Object storage failed.
    #[error("failed to store the content")]
    Store(#[source] object_store::Error),
    /// Writes to the store are paused.
    #[error("writes to the store {store} are paused")]
    Paused {
        /// The store.
        store: StoreName,
        /// Why and how long writes stay paused.
        pause: Pause,
    },
    /// The write failed and paused the writes to the store, because the
    /// bucket is full or several writes failed in a row.
    #[error("the write to the store {store} failed and paused its writes")]
    Refused {
        /// The store.
        store: StoreName,
        /// Why and how long writes stay paused.
        pause: Pause,
        /// The error from object storage.
        #[source]
        source: object_store::Error,
    },
    /// A compression task panicked.
    #[error("the compression task failed")]
    Task(#[source] JoinError),
    /// The content size exceeds the Postgres integer range.
    #[error("the content is too large")]
    TooLarge,
    /// The store isn't configured.
    #[error("the store {0} isn't configured")]
    UnknownStore(StoreName),
}

impl WriteError {
    /// The pause of the writes to the store, if they are paused.
    pub(crate) const fn pause(&self) -> Option<Pause> {
        match self {
            Self::Paused { pause, store: _ }
            | Self::Refused {
                pause,
                store: _,
                source: _,
            } => Some(*pause),
            Self::Body(_)
            | Self::Collected
            | Self::Compress(_)
            | Self::Connect(_)
            | Self::Database(_)
            | Self::Random(_)
            | Self::Store(_)
            | Self::Task(_)
            | Self::TooLarge
            | Self::UnknownStore(_) => None,
        }
    }
}

/// Stores one chunk compressed with zstd unless it exists already, and
/// returns its ID.
async fn store_chunk(
    pool: &Pool,
    objects: &dyn ObjectStore,
    store: &StoreName,
    chunk: Bytes,
) -> Result<i64, WriteError> {
    let hash = Sha256::of(&chunk);
    let existing = touch_chunk()
        .bind(
            &pool.get().await.map_err(WriteError::Connect)?,
            &hash.as_bytes().as_slice(),
        )
        .opt()
        .await?;
    if let Some(id) = existing {
        return Ok(id);
    }
    let size = i64::try_from(chunk.len()).map_err(|_overflow| WriteError::TooLarge)?;
    let compressed = task::spawn_blocking(move || zstd::compress(&chunk))
        .await
        .map_err(WriteError::Task)?
        .map_err(WriteError::Compress)?;
    let stored_size = i64::try_from(compressed.len()).map_err(|_overflow| WriteError::TooLarge)?;
    let key = new_object_key().map_err(WriteError::Random)?;
    objects
        .put(&key, PutPayload::from(compressed))
        .await
        .map_err(WriteError::Store)?;
    let inserted = match pool.get().await {
        Ok(client) => insert_chunk()
            .bind(
                &client,
                &hash.as_bytes().as_slice(),
                &size,
                &ChunkCompression::Zstd,
                &stored_size,
                &store.as_ref(),
                &key.as_ref(),
            )
            .one()
            .await
            .map_err(WriteError::Database),
        Err(err) => Err(WriteError::Connect(err)),
    };
    let row = match inserted {
        Ok(row) => row,
        Err(err) => {
            discard(objects, &key).await;
            return Err(err);
        }
    };
    if !row.inserted {
        discard(objects, &key).await;
    }
    Ok(row.id)
}

/// Uploads a stream to one object and returns its SHA-256 and size.
///
/// Objects that fit in one part are uploaded in one request, larger ones in
/// parts. An unfinished multipart upload is aborted.
pub(super) async fn upload<S, E>(
    objects: &dyn ObjectStore,
    key: &Path,
    mut body: S,
) -> Result<(Sha256, u64), WriteError>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin + Send,
    E: Error + Send + Sync + 'static,
{
    let mut hash = Hasher::new();
    let mut size = 0u64;
    let mut next = async || -> Result<Option<Bytes>, WriteError> {
        let Some(chunk) = body.next().await else {
            return Ok(None);
        };
        let chunk = chunk.map_err(|source| WriteError::Body(Box::new(source)))?;
        hash.update(&chunk);
        size = size.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
        Ok(Some(chunk))
    };

    let mut parts = Vec::new();
    let mut buffered = 0usize;
    while buffered < PART_SIZE {
        let Some(chunk) = next().await? else {
            let payload: PutPayload = parts.into_iter().collect();
            objects
                .put_opts(key, payload, PutOptions::default())
                .await
                .map_err(WriteError::Store)?;
            drop(next);
            return Ok((hash.finish(), size));
        };
        buffered = buffered.saturating_add(chunk.len());
        parts.push(chunk);
    }

    let upload = objects
        .put_multipart_opts(key, PutMultipartOptions::default())
        .await
        .map_err(WriteError::Store)?;
    let mut upload = Upload::new(WriteMultipart::new_with_chunk_size(upload, PART_SIZE));
    for part in parts {
        upload
            .put(part, PART_CONCURRENCY)
            .await
            .map_err(WriteError::Store)?;
    }
    while let Some(chunk) = next().await? {
        upload
            .put(chunk, PART_CONCURRENCY)
            .await
            .map_err(WriteError::Store)?;
    }
    upload.finish().await.map_err(WriteError::Store)?;
    drop(next);
    Ok((hash.finish(), size))
}

/// Whether object storage refused a write because the bucket is full.
fn refuses_writes(err: &object_store::Error) -> bool {
    let mut source: Option<&(dyn Error + 'static)> = Some(err);
    while let Some(current) = source {
        let text = current.to_string().to_ascii_lowercase();
        if FULL_MARKERS.iter().any(|marker| text.contains(marker)) {
            return true;
        }
        source = current.source();
    }
    false
}

/// Asks a worker to evict entries soon, logging failures.
async fn request_eviction(pool: &Pool) {
    let requested = match pool.get().await {
        Ok(client) => request_task()
            .bind(&client, &TaskKind::Evict.name(), &"refused-write")
            .one()
            .await
            .map_err(WriteError::Database),
        Err(err) => Err(WriteError::Connect(err)),
    };
    match requested {
        Ok(Some(task)) => tracing::info!(task, "requested an eviction"),
        Ok(None) => {}
        Err(err) => tracing::warn!(error = &err as &dyn Error, "failed to request an eviction"),
    }
}

/// Deletes an object that is unreferenced by chunks, logging failures.
///
/// Objects that remain are swept by garbage collection.
pub(super) async fn discard(objects: &dyn ObjectStore, key: &Path) {
    if let Err(err) = objects.delete(key).await {
        tracing::warn!(
            error = &err as &dyn Error,
            key = key.as_ref(),
            "failed to delete an unused object"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_refused_writes() {
        let refused = [
            "Server returned non-2xx status code: 403 Forbidden: \
             <Error><Code>AccessDenied</Code><Message>Forbidden: Bucket size quota is \
             reached</Message></Error>",
            "Server returned non-2xx status code: 403 Forbidden: \
             <Error><Code>QuotaExceeded</Code></Error>",
            "Server returned non-2xx status code: 507 Insufficient Storage: \
             <Error><Code>XMinioStorageFull</Code></Error>",
        ];
        for text in refused {
            let err = object_store::Error::PermissionDenied {
                path: "chunks/a".to_owned(),
                source: text.into(),
            };
            assert!(refuses_writes(&err), "{text} refuses writes");
        }
        let passing = [
            "Server returned non-2xx status code: 403 Forbidden: \
             <Error><Code>SignatureDoesNotMatch</Code></Error>",
            "Server returned non-2xx status code: 500 Internal Server Error: \
             <Error><Code>InternalError</Code><BucketName>ci-quota</BucketName></Error>",
            "error sending request",
        ];
        for text in passing {
            let err = object_store::Error::Generic {
                store: "S3",
                source: text.into(),
            };
            assert!(!refuses_writes(&err), "{text} may pass");
        }
    }
}
