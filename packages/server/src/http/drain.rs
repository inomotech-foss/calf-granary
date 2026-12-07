//! Reading the rest of request bodies that handlers leave unread.

use core::pin::Pin;
use core::task::{Context, Poll};
use core::time::Duration;

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::Request;
use axum::http::header::EXPECT;
use futures::StreamExt as _;
use http_body::{Frame, SizeHint};
use tokio::runtime::Handle;
use tokio::time;

/// The most bytes of an unread request body that are read after the response.
const DRAIN_LIMIT: usize = 64 << 20;

/// How long the rest of an unread request body is read after the response.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// A request body that reads its rest in the background when it is dropped
/// unread.
///
/// Handlers can answer before they read the body, for example when they
/// refuse an upload. Closing a connection with unread data makes the kernel
/// reset it. A client that hasn't read the response yet then loses it.
struct Drained(Option<Body>);

impl Drained {
    /// Reads and discards `body` until it ends or fails, or until it exceeds
    /// [`DRAIN_LIMIT`] or [`DRAIN_TIMEOUT`].
    async fn drain(body: Body) {
        let mut data = body.into_data_stream();
        let read = async {
            let mut left = DRAIN_LIMIT;
            while let Some(Ok(chunk)) = data.next().await {
                left = left.checked_sub(chunk.len())?;
            }
            Some(())
        };
        if !matches!(time::timeout(DRAIN_TIMEOUT, read).await, Ok(Some(()))) {
            tracing::debug!("stopped draining an unread request body");
        }
    }
}

impl HttpBody for Drained {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        self.get_mut()
            .0
            .as_mut()
            .map_or(Poll::Ready(None), |body| Pin::new(body).poll_frame(cx))
    }

    fn is_end_stream(&self) -> bool {
        self.0.as_ref().is_none_or(HttpBody::is_end_stream)
    }

    fn size_hint(&self) -> SizeHint {
        self.0
            .as_ref()
            .map_or_else(|| SizeHint::with_exact(0), HttpBody::size_hint)
    }
}

impl Drop for Drained {
    fn drop(&mut self) {
        let Some(body) = self.0.take().filter(|body| !body.is_end_stream()) else {
            return;
        };
        if let Ok(runtime) = Handle::try_current() {
            runtime.spawn(Self::drain(body));
        }
    }
}

/// Wraps the request body so that its unread rest is drained.
///
/// A client that expects `100 Continue` only sends the body once the handler
/// reads it, so there is nothing to drain. Draining would ask for the body.
pub(super) async fn drain_unread(request: Request) -> Request {
    let expects_continue = request
        .headers()
        .get(EXPECT)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"100-continue"));
    if expects_continue {
        return request;
    }
    request.map(|body| Body::new(Drained(Some(body))))
}

#[cfg(test)]
mod tests {
    use core::net::SocketAddr;

    use axum::http::StatusCode;
    use axum::routing::put;
    use axum::{Router, middleware};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    /// Serves a route that drops every upload unread and refuses it a moment
    /// later.
    async fn refusing_server() -> SocketAddr {
        let router = Router::new()
            .route(
                "/",
                put(async |body: Body| {
                    drop(body);
                    time::sleep(Duration::from_millis(100)).await;
                    StatusCode::INSUFFICIENT_STORAGE
                }),
            )
            .layer(middleware::map_request(drain_unread));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await });
        address
    }

    /// Reads the status line of the next response.
    async fn status(stream: &mut TcpStream) -> [u8; 12] {
        let mut status = [0; 12];
        stream.read_exact(&mut status).await.unwrap();
        status
    }

    #[tokio::test]
    async fn the_client_reads_a_response_sent_before_the_body() {
        let mut stream = TcpStream::connect(refusing_server().await).await.unwrap();
        stream
            .write_all(b"PUT / HTTP/1.1\r\nhost: granary\r\ncontent-length: 16777216\r\n\r\n")
            .await
            .unwrap();
        stream.write_all(&vec![0; 1 << 20]).await.unwrap();
        time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            &status(&mut stream).await,
            b"HTTP/1.1 507",
            "the response survives the unread body"
        );
    }

    #[tokio::test]
    async fn draining_stops_at_the_limit() {
        let mut stream = TcpStream::connect(refusing_server().await).await.unwrap();
        let size = 2 * DRAIN_LIMIT;
        stream
            .write_all(
                format!("PUT / HTTP/1.1\r\nhost: granary\r\ncontent-length: {size}\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        assert_eq!(
            &status(&mut stream).await,
            b"HTTP/1.1 507",
            "the upload is refused"
        );
        let chunk = vec![0; 1 << 20];
        let mut sent = 0;
        while sent < size && stream.write_all(&chunk).await.is_ok() {
            sent += chunk.len();
        }
        assert!(sent < size, "the server stops reading the body");
    }

    #[tokio::test]
    async fn a_refusal_does_not_ask_for_the_body() {
        let mut stream = TcpStream::connect(refusing_server().await).await.unwrap();
        stream
            .write_all(
                concat!(
                    "PUT / HTTP/1.1\r\nhost: granary\r\ncontent-length: 16777216\r\n",
                    "expect: 100-continue\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        assert_eq!(
            &status(&mut stream).await,
            b"HTTP/1.1 507",
            "the server answers without a 100 Continue"
        );
    }
}
