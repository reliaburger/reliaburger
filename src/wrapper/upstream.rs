//! The HTTP client Wrapper forwards requests to backends with.
//!
//! It is hyper's own pooled client, the one reqwest wraps, with one change
//! underneath: a socket whose writes fail keeps being read (#2980).
//!
//! A backend may answer before it has read the request body, a 401 to an
//! unauthenticated upload for one, and then close the connection with the
//! rest of the body unread. The kernel answers the proxy's next write with a
//! reset. hyper's client polls the read side before the write side, but
//! when the answer and the reset land between the two, the write fails
//! first and hyper fails the whole request with the answer still unread in
//! the socket. The client then got a 502 for a request the backend had
//! answered. [`KeepReading`] turns a write that fails because the peer has
//! gone into a write that went nowhere, so hyper goes on to read whatever
//! the backend sent. If it sent nothing, the read side fails too, and the
//! request fails as it did before.
//!
//! The pool needs one more guard (#3053). A backend that answers early may
//! keep the connection alive and then close it anyway, with the rest of the
//! upload unread. hyper would put that connection back in the pool once the
//! proxy had written the body, and the next request sent down it met the
//! reset: a 502, and a POST can't be sent twice. [`watch`] marks each
//! request, and [`Exchange::answered`] keeps out of the pool a connection
//! whose answer came before the proxy had handed over the whole body, or
//! whose backend refused a write.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, HttpBody};
use axum::http::{Request, Response, Uri};
use futures_util::StreamExt;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::{
    CaptureConnection, Connected, Connection, HttpConnector, capture_connection,
};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

/// A pooled HTTP/1.1 client for backend requests.
pub type UpstreamClient = Client<UpstreamConnector, axum::body::Body>;

/// The error a backend request fails with.
pub type UpstreamError = hyper_util::client::legacy::Error;

/// How long the proxy waits for a backend's TCP handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Build a client that keeps up to `max_idle_per_host` idle connections to
/// each backend, each for at most `idle_timeout`. Zero idle connections
/// means every request dials a fresh socket.
pub fn client(max_idle_per_host: usize, idle_timeout: Duration) -> UpstreamClient {
    let mut http = HttpConnector::new();
    http.set_nodelay(true);
    http.set_connect_timeout(Some(CONNECT_TIMEOUT));
    // The keepalive reqwest set on our behalf before #2980, so a backend
    // host that vanishes is noticed on an idle pooled connection.
    http.set_keepalive(Some(Duration::from_secs(15)));
    http.set_keepalive_interval(Some(Duration::from_secs(15)));
    http.set_keepalive_retries(Some(3));
    Client::builder(TokioExecutor::new())
        .pool_timer(TokioTimer::new())
        .pool_max_idle_per_host(max_idle_per_host)
        .pool_idle_timeout(idle_timeout)
        .build(UpstreamConnector { http })
}

/// Dials backends with hyper's [`HttpConnector`] and wraps each socket in
/// [`KeepReading`].
#[derive(Clone)]
pub struct UpstreamConnector {
    http: HttpConnector,
}

impl tower::Service<Uri> for UpstreamConnector {
    type Response = TokioIo<KeepReading>;
    type Error = <HttpConnector as tower::Service<Uri>>::Error;
    type Future =
        Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send + 'static>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.http.poll_ready(cx)
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let connecting = self.http.call(uri);
        Box::pin(async move {
            let stream = connecting.await?.into_inner();
            Ok(TokioIo::new(KeepReading::new(stream)))
        })
    }
}

/// A backend socket whose failed writes don't stop it being read.
///
/// Once a write fails because the peer has closed or reset the connection,
/// every later write reports success and sends nothing. The read side is
/// untouched, so it still yields what the backend sent before it went, and
/// then the connection's end.
pub struct KeepReading {
    stream: TcpStream,
    /// Set by the first write the peer refused. Shared with every response
    /// from this connection, as a [`PeerGone`] extension.
    peer_gone: Arc<AtomicBool>,
}

/// Whether a write on the connection a response came from found the
/// backend gone. hyper copies it into each response's extensions.
#[derive(Clone)]
struct PeerGone(Arc<AtomicBool>);

/// Whether a write failed because the backend closed or reset the socket.
fn is_peer_gone(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
    )
}

impl KeepReading {
    fn new(stream: TcpStream) -> Self {
        KeepReading {
            stream,
            peer_gone: Arc::new(AtomicBool::new(false)),
        }
    }

    fn peer_gone(&self) -> bool {
        self.peer_gone.load(Ordering::SeqCst)
    }

    /// Pass `result` on, unless the backend has gone, in which case the
    /// write counts as `written` and the socket stops sending.
    fn absorb<T>(&mut self, result: Poll<io::Result<T>>, written: T) -> Poll<io::Result<T>> {
        match result {
            Poll::Ready(Err(error)) if is_peer_gone(&error) => {
                self.peer_gone.store(true, Ordering::SeqCst);
                Poll::Ready(Ok(written))
            }
            other => other,
        }
    }
}

impl AsyncRead for KeepReading {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for KeepReading {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.peer_gone() {
            return Poll::Ready(Ok(buf.len()));
        }
        let result = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.absorb(result, buf.len())
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let total = bufs.iter().map(|buf| buf.len()).sum();
        if self.peer_gone() {
            return Poll::Ready(Ok(total));
        }
        let result = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.absorb(result, total)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.peer_gone() {
            return Poll::Ready(Ok(()));
        }
        let result = Pin::new(&mut self.stream).poll_flush(cx);
        self.absorb(result, ())
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.peer_gone() {
            return Poll::Ready(Ok(()));
        }
        let result = Pin::new(&mut self.stream).poll_shutdown(cx);
        self.absorb(result, ())
    }
}

impl Connection for KeepReading {
    fn connected(&self) -> Connected {
        self.stream
            .connected()
            .extra(PeerGone(Arc::clone(&self.peer_gone)))
    }
}

/// One request on its way to a backend, watched so that a connection that
/// isn't safe to use again stays out of the pool (#3053).
pub struct Exchange {
    /// The pooled connection the request went out on, once it has one.
    connection: CaptureConnection,
    /// Set when hyper lets go of the request body: it has handed over the
    /// last of it, or given up on it.
    body_done: Arc<AtomicBool>,
}

/// Sets its flag when dropped.
struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Watch `request` on its way to the backend. Call
/// [`Exchange::answered`] with the response head.
pub fn watch(request: Request<Body>) -> (Request<Body>, Exchange) {
    let (parts, body) = request.into_parts();
    let body_done = Arc::new(AtomicBool::new(false));
    let body = if body.is_end_stream() {
        body_done.store(true, Ordering::SeqCst);
        body
    } else {
        // hyper drops the body as soon as it has taken the last chunk, or
        // stops writing it. The closure owns the guard, so the flag goes up
        // at that moment and not before.
        let done = SetOnDrop(Arc::clone(&body_done));
        Body::from_stream(body.into_data_stream().map(move |chunk| {
            let _ = &done;
            chunk
        }))
    };
    let mut request = Request::from_parts(parts, body);
    let connection = capture_connection(&mut request);
    (
        request,
        Exchange {
            connection,
            body_done,
        },
    )
}

impl Exchange {
    /// Note the backend's response head. A connection whose backend
    /// answered before it had the whole request body, or refused a write,
    /// is retired: it finishes this request, and the pool never hands it
    /// out again. The backend may still close it with the upload unread,
    /// and a request sent down it in that moment would be lost.
    pub fn answered<B>(&self, response: &Response<B>) {
        let early = !self.body_done.load(Ordering::SeqCst);
        let refused = response
            .extensions()
            .get::<PeerGone>()
            .is_some_and(|gone| gone.0.load(Ordering::SeqCst));
        if !(early || refused) {
            return;
        }
        if let Some(connected) = self.connection.connection_metadata().as_ref() {
            connected.poison();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A connected pair: the proxy's side wrapped, and the backend's.
    async fn pair() -> (KeepReading, TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stream, accepted) = tokio::join!(TcpStream::connect(address), listener.accept());
        let proxy = KeepReading::new(stream.unwrap());
        (proxy, accepted.unwrap().0)
    }

    /// The backend's answer stays readable after it resets the connection
    /// and the proxy's writes start failing.
    #[tokio::test]
    async fn writes_after_a_reset_succeed_and_the_answer_is_still_read() {
        let (mut proxy, mut backend) = pair().await;
        backend.write_all(b"HTTP/1.1 401").await.unwrap();
        socket2::SockRef::from(&backend)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(backend);
        // Without the wrapper, writes into a reset socket fail.
        let piece = vec![b'x'; 64 * 1024];
        for _ in 0..64 {
            proxy.write_all(&piece).await.unwrap();
        }
        proxy.flush().await.unwrap();
        assert!(proxy.peer_gone(), "the reset never reached a write");
        let mut answer = [0u8; 12];
        proxy.read_exact(&mut answer).await.unwrap();
        assert_eq!(&answer, b"HTTP/1.1 401");
    }

    /// A request with no body has nothing left to hand over, so an answer
    /// to it is never early.
    #[test]
    fn an_empty_body_counts_as_handed_over_from_the_start() {
        let (_request, exchange) = watch(Request::new(Body::empty()));
        assert!(exchange.body_done.load(Ordering::SeqCst));
    }

    /// A body counts as handed over only once the HTTP client lets go of
    /// it, which is when hyper drops it.
    #[test]
    fn a_body_counts_as_handed_over_once_it_is_dropped() {
        let (request, exchange) = watch(Request::new(Body::from("hello")));
        assert!(!exchange.body_done.load(Ordering::SeqCst));
        drop(request);
        assert!(exchange.body_done.load(Ordering::SeqCst));
    }

    /// A backend that resets without answering still fails the read, so
    /// the request still fails.
    #[tokio::test]
    async fn a_reset_with_no_answer_still_fails_the_read() {
        let (mut proxy, backend) = pair().await;
        socket2::SockRef::from(&backend)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(backend);
        let piece = vec![b'x'; 64 * 1024];
        for _ in 0..64 {
            proxy.write_all(&piece).await.unwrap();
        }
        let mut buffer = [0u8; 16];
        let read = proxy.read(&mut buffer).await;
        assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
    }
}
