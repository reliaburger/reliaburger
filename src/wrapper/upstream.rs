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

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::http::Uri;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::{Connected, Connection, HttpConnector};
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
            Ok(TokioIo::new(KeepReading {
                stream,
                peer_gone: false,
            }))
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
    /// Set by the first write the peer refused.
    peer_gone: bool,
}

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
    /// Pass `result` on, unless the backend has gone, in which case the
    /// write counts as `written` and the socket stops sending.
    fn absorb<T>(&mut self, result: Poll<io::Result<T>>, written: T) -> Poll<io::Result<T>> {
        match result {
            Poll::Ready(Err(error)) if is_peer_gone(&error) => {
                self.peer_gone = true;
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
        if self.peer_gone {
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
        if self.peer_gone {
            return Poll::Ready(Ok(total));
        }
        let result = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.absorb(result, total)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.peer_gone {
            return Poll::Ready(Ok(()));
        }
        let result = Pin::new(&mut self.stream).poll_flush(cx);
        self.absorb(result, ())
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.peer_gone {
            return Poll::Ready(Ok(()));
        }
        let result = Pin::new(&mut self.stream).poll_shutdown(cx);
        self.absorb(result, ())
    }
}

impl Connection for KeepReading {
    fn connected(&self) -> Connected {
        self.stream.connected()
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
        let proxy = KeepReading {
            stream: stream.unwrap(),
            peer_gone: false,
        };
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
        assert!(proxy.peer_gone, "the reset never reached a write");
        let mut answer = [0u8; 12];
        proxy.read_exact(&mut answer).await.unwrap();
        assert_eq!(&answer, b"HTTP/1.1 401");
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
