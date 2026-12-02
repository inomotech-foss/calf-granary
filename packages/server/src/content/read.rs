//! Reading content.

use core::error::Error;
use core::time::Duration;
use std::io;
use std::sync::Arc;

use async_compression::Level;
use async_compression::tokio::bufread::{ZstdDecoder, ZstdEncoder};
use bytes::Bytes;
use calf_granary_server_db::client::GenericClient;
use calf_granary_server_db::queries::content::{blob_chunks, zstd_size};
use calf_granary_server_db::types::ChunkCompression;
use futures::stream::{self, BoxStream};
use futures::{StreamExt as _, TryStreamExt as _};
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt as _};
use tokio::task::{self, JoinError};
use tokio::time::sleep;
use tokio_util::io::{ReaderStream, StreamReader};

use super::{Content, zstd};

/// How many chunks are fetched ahead of the one being sent. Chunks are small,
/// so fetching one at a time leaves a large file bound by the round trip.
const PREFETCH: usize = 8;

/// How often reading a chunk is tried. A failure after the response started
/// can only end it, so one failed read must not cost the whole file.
const ATTEMPTS: u32 = 3;

/// The wait before the second attempt, doubled for each further one.
const RETRY_DELAY: Duration = Duration::from_millis(100);

/// The largest chunk that is converted in memory. Larger ones, which only
/// whole content has, are converted as a stream.
const MAX_BULK_SIZE: usize = 4 * 1024 * 1024;

/// The encoding of the delivered bytes of a blob.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Encoding {
    /// The plain content.
    Plain,
    /// One zstd frame per chunk, which zstd decoders read as one stream.
    Zstd,
}

impl From<ChunkCompression> for Encoding {
    fn from(compression: ChunkCompression) -> Self {
        match compression {
            ChunkCompression::Plain => Self::Plain,
            ChunkCompression::Zstd => Self::Zstd,
        }
    }
}

/// A chunk to read.
struct Part {
    /// The store that contains the object.
    store: Arc<dyn ObjectStore>,
    /// The object.
    key: Path,
    /// The encoding of the stored object.
    stored: Encoding,
    /// The plain size in bytes.
    size: usize,
    /// The encoding of the delivered chunk.
    encoding: Encoding,
}

impl Part {
    /// Streams the chunk in its encoding.
    ///
    /// Chunks up to [`MAX_BULK_SIZE`] are read whole, with retries, and
    /// converted in memory. Larger ones, which only whole content has, are
    /// streamed and converted as a stream.
    async fn open(self) -> Result<BoxStream<'static, Result<Bytes, ChunkError>>, ChunkError> {
        if self.size > MAX_BULK_SIZE {
            return self.stream().await;
        }
        let stored = self.fetch().await.map_err(ChunkError::Store)?;
        if self.stored == self.encoding {
            return Ok(stream::once(async { Ok(stored) }).boxed());
        }
        let converted = task::spawn_blocking(move || match self.stored {
            Encoding::Zstd => zstd::decompress(&stored, self.size),
            Encoding::Plain => zstd::compress(&stored),
        })
        .await
        .map_err(ChunkError::Task)?
        .map_err(ChunkError::Convert)?;
        Ok(stream::once(async { Ok(Bytes::from(converted)) }).boxed())
    }

    /// Reads the stored chunk whole, up to [`ATTEMPTS`] times. A missing
    /// object is not retried.
    async fn fetch(&self) -> Result<Bytes, object_store::Error> {
        let mut delay = RETRY_DELAY;
        for _retry in 1..ATTEMPTS {
            match self.fetch_once().await {
                Err(err)
                    if !matches!(err, object_store::Error::NotFound { path: _, source: _ }) =>
                {
                    tracing::warn!(error = &err as &dyn Error, key = %self.key, "retrying a chunk read");
                    sleep(delay).await;
                    delay = delay.saturating_mul(2);
                }
                result => return result,
            }
        }
        self.fetch_once().await
    }

    async fn fetch_once(&self) -> Result<Bytes, object_store::Error> {
        self.store.get(&self.key).await?.bytes().await
    }

    async fn stream(self) -> Result<BoxStream<'static, Result<Bytes, ChunkError>>, ChunkError> {
        let object = self.store.get(&self.key).await.map_err(ChunkError::Store)?;
        if self.stored == self.encoding {
            return Ok(object.into_stream().map_err(ChunkError::Store).boxed());
        }
        let reader = StreamReader::new(object.into_stream().map_err(io::Error::other));
        let converted = match self.stored {
            Encoding::Zstd => ReaderStream::new(ZstdDecoder::new(reader)).boxed(),
            Encoding::Plain => ReaderStream::new(ZstdEncoder::with_quality(
                reader,
                Level::Precise(zstd::LEVEL),
            ))
            .boxed(),
        };
        Ok(converted.map_err(ChunkError::Convert).boxed())
    }
}

impl Content {
    /// The size of a blob in the zstd encoding, if every chunk is stored as
    /// zstd and the frames are served as they are.
    pub(crate) async fn zstd_size<C>(
        &self,
        client: &C,
        blob_id: i64,
    ) -> Result<Option<u64>, tokio_postgres::Error>
    where
        C: GenericClient + Sync,
    {
        let size = zstd_size().bind(client, &blob_id).one().await?;
        Ok(size.and_then(|size| u64::try_from(size).ok()))
    }

    /// Streams the content of a blob in the encoding.
    ///
    /// The chunk list is read up front, so the stream doesn't hold a
    /// database connection. A chunk that still fails after its retries ends
    /// the stream, and is logged here since the response has already begun.
    pub(crate) async fn read<C>(
        &self,
        client: &C,
        blob_id: i64,
        encoding: Encoding,
    ) -> Result<BoxStream<'static, Result<Bytes, ChunkError>>, ReadError>
    where
        C: GenericClient + Sync,
    {
        let mut parts = Vec::new();
        for chunk in blob_chunks().bind(client, &blob_id).all().await? {
            let store = self
                .stores
                .get(&chunk.store)
                .ok_or_else(|| ReadError::UnknownStore(chunk.store.clone()))?;
            parts.push(Part {
                store: Arc::clone(store),
                key: Path::from(chunk.object_key),
                stored: chunk.compression.into(),
                encoding,
                size: usize::try_from(chunk.size).map_err(|_overflow| ReadError::TooLarge)?,
            });
        }
        Ok(stream::iter(parts)
            .map(Part::open)
            .buffered(PREFETCH)
            .try_flatten()
            .inspect_err(move |err| {
                tracing::error!(
                    error = err as &dyn Error,
                    blob_id,
                    "failed to stream a blob"
                );
            })
            .boxed())
    }
}

/// Errors from reading a blob's chunk list.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ReadError {
    /// Looking up the chunks failed.
    #[error("failed to look up the chunks")]
    Database(#[from] tokio_postgres::Error),
    /// A chunk is larger than memory can hold.
    #[error("a chunk is too large")]
    TooLarge,
    /// A chunk is in a store that isn't configured.
    #[error("the store {0} isn't configured")]
    UnknownStore(String),
}

/// Errors from streaming a chunk.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ChunkError {
    /// The chunk can't be compressed, or isn't a valid zstd frame of the
    /// recorded size.
    #[error("failed to convert a chunk")]
    Convert(#[source] io::Error),
    /// Object storage failed.
    #[error("failed to read a chunk")]
    Store(#[source] object_store::Error),
    /// A conversion task panicked.
    #[error("the conversion task failed")]
    Task(#[source] JoinError),
}
