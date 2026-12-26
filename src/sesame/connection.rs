//! Connection deadlines for Bun's HTTP listeners (API, registry, ingress):
//! handshake, idle, stall and lifetime limits, plus the shared accept loops
//! and their back-off when the process runs out of descriptors.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Maximum lifetime of an authenticated API or ingress TLS connection.
pub const MAX_TLS_CONNECTION_LIFETIME: Duration = Duration::from_secs(3600);

/// Time reserved for HTTP requests to drain before the lifetime limit.
/// A connection that lives for less than twice this drains for half its life.
pub const TLS_CONNECTION_DRAIN_GRACE: Duration = Duration::from_secs(30);

/// How long a TLS connection whose client presented `peer_certificate` may
/// stay open, counted from `now`.
///
/// TLS checks the client's certificate once, at the handshake, and a pooled
/// client connection that never goes idle can outlive that certificate by
/// hours. Renewal installs a new leaf, but only new handshakes present it
/// (#509). So the lifetime is [`MAX_TLS_CONNECTION_LIFETIME`], cut short to
/// the instant the client's leaf expires. A client without a certificate gets
/// the full lifetime; a certificate this function can't read gets none.
pub fn tls_connection_lifetime(peer_certificate: Option<&[u8]>, now: SystemTime) -> Duration {
    let Some(certificate_der) = peer_certificate else {
        return MAX_TLS_CONNECTION_LIFETIME;
    };
    let Ok((_, leaf)) = x509_parser::parse_x509_certificate(certificate_der) else {
        return Duration::ZERO;
    };
    let expires = u64::try_from(leaf.validity().not_after.timestamp())
        .ok()
        .and_then(|seconds| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds)));
    let Some(expires) = expires else {
        return Duration::ZERO;
    };
    expires
        .duration_since(now)
        .unwrap_or(Duration::ZERO)
        .min(MAX_TLS_CONNECTION_LIFETIME)
}

/// An I/O stream whose lifetime limit follows it through HTTP upgrades.
///
/// Limiting only the HTTP serving future misses WebSockets: Hyper hands their
/// stream to a different task after the upgrade response.
pub struct LifetimeLimitedIo<S> {
    inner: S,
    expires: Pin<Box<tokio::time::Sleep>>,
}

impl<S> LifetimeLimitedIo<S> {
    /// Keep the stream usable only for the supplied lifetime from now.
    pub fn new(inner: S, lifetime: Duration) -> Self {
        Self {
            inner,
            expires: Box::pin(tokio::time::sleep(lifetime)),
        }
    }

    fn check_deadline(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        if self.expires.as_mut().poll(cx).is_ready() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "tls connection lifetime exceeded",
            ));
        }
        Ok(())
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for LifetimeLimitedIo<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.check_deadline(cx)?;
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for LifetimeLimitedIo<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.check_deadline(cx)?;
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    // Forwarded so Hyper sees the inner stream's vectored writes. Without
    // them it copies every response body into its own write buffer, which
    // keeps the capacity of the largest answer for as long as the connection
    // stays open (#892). See `StallGuardedIo`.
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.check_deadline(cx)?;
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.check_deadline(cx)?;
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.check_deadline(cx)?;
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Request extension proving the request arrived on a TLS connection.
///
/// [`serve_router_over_tls`] attaches it to every request it serves; a plain
/// listener never does. Handlers that must refuse secrets sent in the clear
/// (HTTP Basic credentials at the registry, for one) check for this marker
/// rather than trusting configuration that says TLS *should* be on: a node
/// whose TLS setup failed falls back to plaintext, and the marker follows what
/// actually happened on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TlsTransport;

/// Request extension that resolves once the connection carrying the request
/// has finished: every answer on it written and flushed, and the socket
/// closed.
///
/// [`serve_http_connection`] attaches it to every request. A handler whose
/// answer must reach the client before the process execs (a self-upgrade)
/// answers with `Connection: close` and hands this to whoever execs, so
/// the exec waits for the answer instead of guessing how long it takes.
#[derive(Debug, Clone)]
pub struct ConnectionClosed(tokio_util::sync::CancellationToken);

impl ConnectionClosed {
    /// One that resolves when `token` is cancelled, for callers (and tests)
    /// that stand in for a connection.
    pub fn from_token(token: tokio_util::sync::CancellationToken) -> Self {
        Self(token)
    }

    /// Wait until the connection has closed.
    pub async fn wait(&self) {
        self.0.cancelled().await
    }
}

/// A listener's switch for ending kept-alive connections to one address
/// (#2109).
///
/// While an address drains, every connection the listener holds *to that
/// address* is asked to finish: an idle HTTP/1 connection closes, a busy one
/// closes after its answer, and an HTTP/2 connection gets `GOAWAY`. New
/// connections to it are still served, one answer each, with `Connection:
/// close`. A failover address's handover drains the address, so clients
/// reconnect (to its next holder) instead of reusing a connection to a node
/// that is about to let it go. Connections to the node's own address, or to
/// another failover address, are left alone.
///
/// Each drain of an address is counted, and a connection finishes once the
/// count passes the one it was born with. A drain turned on and off before
/// a connection task looked still counts, which a plain on/off value, read
/// only at its latest, would miss.
#[derive(Debug, Clone)]
pub struct ConnectionDrain(std::sync::Arc<tokio::sync::watch::Sender<DrainState>>);

/// Which addresses drain now, and how many drains each has had.
#[derive(Debug, Clone, Default)]
pub struct DrainState {
    started: std::collections::BTreeMap<std::net::IpAddr, u64>,
    active: std::collections::BTreeSet<std::net::IpAddr>,
}

impl ConnectionDrain {
    /// A switch with nothing draining.
    pub fn new() -> Self {
        Self(std::sync::Arc::new(tokio::sync::watch::Sender::new(
            DrainState::default(),
        )))
    }

    /// Start ending kept-alive connections to `address`.
    pub fn start(&self, address: std::net::IpAddr) {
        let address = address.to_canonical();
        self.0.send_modify(|state| {
            *state.started.entry(address).or_default() += 1;
            state.active.insert(address);
        });
    }

    /// Keep connections to `address` alive again.
    pub fn stop(&self, address: std::net::IpAddr) {
        let address = address.to_canonical();
        self.0.send_modify(|state| {
            state.active.remove(&address);
        });
    }

    /// How many drains of `address` have started.
    pub fn drains_started(&self, address: std::net::IpAddr) -> u64 {
        let address = address.to_canonical();
        self.0.borrow().started.get(&address).copied().unwrap_or(0)
    }

    /// What a connection accepted on `local` watches to know when to
    /// finish.
    pub fn watch(&self, local: std::net::IpAddr) -> DrainWatch {
        DrainWatch {
            receiver: self.0.subscribe(),
            local: local.to_canonical(),
        }
    }
}

impl Default for ConnectionDrain {
    fn default() -> Self {
        Self::new()
    }
}

/// One connection's view of a [`ConnectionDrain`]: its own local address.
#[derive(Debug, Clone)]
pub struct DrainWatch {
    receiver: tokio::sync::watch::Receiver<DrainState>,
    local: std::net::IpAddr,
}

impl DrainWatch {
    fn started(&self) -> u64 {
        self.receiver
            .borrow()
            .started
            .get(&self.local)
            .copied()
            .unwrap_or(0)
    }

    fn active(&self) -> bool {
        self.receiver.borrow().active.contains(&self.local)
    }

    /// Resolve once a drain of this connection's address starts after
    /// `seen` had. Never resolves if the switch is gone.
    async fn started_after(mut self, seen: u64) {
        let local = self.local;
        let started = self
            .receiver
            .wait_for(|state| state.started.get(&local).copied().unwrap_or(0) > seen)
            .await
            .is_ok();
        if !started {
            std::future::pending::<()>().await;
        }
    }
}

/// Deadlines every HTTP listener in Bun applies to the connections it accepts.
///
/// Hyper and axum switch none of these on by default: an idle keep-alive
/// connection, or one whose peer silently went away, lives until the process
/// exits. Lima's port forwarder produces exactly that. It never closes the
/// guest side of a forwarded connection when the host client disconnects, so
/// every poll through a forwarded port used to leave one more socket (and its
/// TLS and HTTP buffers) behind in Bun.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionTimeouts {
    /// How long a TLS handshake may take before the socket is dropped.
    pub tls_handshake: Duration,
    /// How long a connection may wait for the first byte of a request, and
    /// then for the complete HTTP/1 request head. Hyper restarts this clock
    /// whenever an HTTP/1 connection goes idle between requests, so it is also
    /// the keep-alive idle timeout. It never runs while a response streams.
    pub request_head: Duration,
    /// How often an HTTP/2 connection pings its peer.
    pub http2_ping_interval: Duration,
    /// How long an HTTP/2 connection waits for a ping acknowledgement before
    /// closing.
    pub http2_ping_timeout: Duration,
    /// How long a write may make no progress at all before the connection is
    /// treated as dead. Covers streaming responses and upgraded WebSockets
    /// whose reader vanished without closing the socket.
    pub write_stall: Duration,
    /// Idle time before the kernel starts sending TCP keepalive probes.
    pub tcp_keepalive_idle: Duration,
    /// Gap between TCP keepalive probes once they start.
    pub tcp_keepalive_interval: Duration,
    /// How long the ingress proxy waits for the next piece of a request body
    /// before it answers 408. Only the ingress proxy reads this: the API and
    /// registry listeners stream long uploads and set no body deadline here.
    pub request_body_idle: Duration,
}

impl ConnectionTimeouts {
    /// The deadlines Bun's API, registry and ingress listeners use.
    ///
    /// `request_head` is 75 seconds (nginx's keep-alive default): shorter than
    /// reqwest's 90-second pool idle time, and a pooled client that sees the
    /// server's FIN drops the connection instead of reusing it. The write-stall
    /// limit is generous because someone piping `relish logs -f` into a pager
    /// legitimately stops reading for a while.
    pub const PRODUCTION: Self = Self {
        tls_handshake: Duration::from_secs(10),
        request_head: Duration::from_secs(75),
        http2_ping_interval: Duration::from_secs(30),
        http2_ping_timeout: Duration::from_secs(20),
        write_stall: Duration::from_secs(300),
        tcp_keepalive_idle: Duration::from_secs(60),
        tcp_keepalive_interval: Duration::from_secs(15),
        request_body_idle: Duration::from_secs(30),
    };
}

/// Switch on TCP keepalive for an accepted socket.
///
/// Keepalive only notices peers that vanished off the network (a crashed host,
/// a dropped NAT mapping). A live proxy holding a dead session open still
/// answers the probes, which is why the HTTP-level deadlines exist as well.
pub fn configure_accepted_socket(
    tcp: &tokio::net::TcpStream,
    timeouts: &ConnectionTimeouts,
) -> io::Result<()> {
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(timeouts.tcp_keepalive_idle)
        .with_interval(timeouts.tcp_keepalive_interval);
    socket2::SockRef::from(tcp).set_tcp_keepalive(&keepalive)
}

/// An I/O stream that fails when its peer stops cooperating.
///
/// It enforces two deadlines Hyper has no setting for:
///
/// - **First byte.** Hyper's auto-detecting server reads the connection
///   preface before it knows whether to speak HTTP/1 or HTTP/2, and that read
///   has no timeout. A client that connects and sends nothing would sit there
///   forever.
/// - **Write stall.** A write that stays pending (the peer's receive window is
///   full and nobody drains it) fails once it has made no progress for the
///   stall limit. Every completed write resets the clock, so a slow but live
///   reader is fine.
pub struct StallGuardedIo<S> {
    inner: S,
    first_byte: Option<Pin<Box<tokio::time::Sleep>>>,
    write_stall_limit: Duration,
    write_stall: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<S> StallGuardedIo<S> {
    /// Guard `inner`, expecting its first byte within `first_byte` and never
    /// letting a write sit without progress for longer than `write_stall`.
    pub fn new(inner: S, first_byte: Duration, write_stall: Duration) -> Self {
        Self {
            inner,
            first_byte: Some(Box::pin(tokio::time::sleep(first_byte))),
            write_stall_limit: write_stall,
            write_stall: None,
        }
    }

    /// Track a pending or finished write, failing once it stalled too long.
    fn track_write<T>(
        &mut self,
        cx: &mut Context<'_>,
        poll: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        if poll.is_ready() {
            self.write_stall = None;
            return poll;
        }
        let limit = self.write_stall_limit;
        let stall = self
            .write_stall
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(limit)));
        if stall.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "peer stopped reading",
            )));
        }
        Poll::Pending
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for StallGuardedIo<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        let Some(deadline) = self.first_byte.as_mut() else {
            return poll;
        };
        match poll {
            Poll::Ready(Ok(())) if buf.filled().len() > before => self.first_byte = None,
            Poll::Pending if deadline.as_mut().poll(cx).is_ready() => {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "no request arrived on the connection",
                )));
            }
            _ => {}
        }
        poll
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for StallGuardedIo<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.track_write(cx, poll)
    }

    // Hyper picks how to write a response from `is_write_vectored`. A
    // wrapper that keeps the trait's default (`false`) makes it "flatten":
    // copy every body chunk into one write buffer, whole, however big. That
    // buffer is cleared but never shrunk between requests, so each kept-alive
    // connection held the capacity of the largest answer it ever sent. On
    // the soak's API node, where Lima's port forwarder keeps every forwarded
    // connection open until its idle timeout, that was about 3 MB per open
    // connection and over 400 MB in all (#892). Forwarding the inner
    // stream's vectored writes lets Hyper queue the body's own buffers.
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        self.track_write(cx, poll)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let poll = Pin::new(&mut self.inner).poll_flush(cx);
        self.track_write(cx, poll)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let poll = Pin::new(&mut self.inner).poll_shutdown(cx);
        self.track_write(cx, poll)
    }
}

/// Build the Hyper connection builder with every deadline switched on.
///
/// Hyper's timers only run when the builder has a timer to drive them; without
/// one, `header_read_timeout` and HTTP/2 keep-alive are silently ignored. That
/// is the state `axum::serve` leaves them in.
fn http_builder(
    timeouts: &ConnectionTimeouts,
) -> hyper_util::server::conn::auto::Builder<hyper_util::rt::TokioExecutor> {
    let mut builder =
        hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new());
    builder
        .http1()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(timeouts.request_head);
    builder
        .http2()
        .timer(hyper_util::rt::TokioTimer::new())
        .keep_alive_interval(timeouts.http2_ping_interval)
        .keep_alive_timeout(timeouts.http2_ping_timeout);
    builder
}

/// Serve one accepted connection through `router` until it finishes.
///
/// When `shutdown` fires, or `lifetime` (if any) is about to run out, the
/// connection is asked to finish gracefully: an idle connection closes at
/// once, a busy one gets [`TLS_CONNECTION_DRAIN_GRACE`] to complete its
/// in-flight requests.
pub async fn serve_http_connection<I>(
    io: I,
    router: axum::Router,
    timeouts: ConnectionTimeouts,
    lifetime: Option<Duration>,
    shutdown: tokio_util::sync::CancellationToken,
) where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    serve_http_connection_with_drain(io, router, timeouts, lifetime, None, shutdown).await;
}

/// [`serve_http_connection`], also finishing the connection when `drain`
/// turns on ([`ConnectionDrain`]).
pub async fn serve_http_connection_with_drain<I>(
    io: I,
    router: axum::Router,
    timeouts: ConnectionTimeouts,
    lifetime: Option<Duration>,
    drain: Option<DrainWatch>,
    shutdown: tokio_util::sync::CancellationToken,
) where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let closed = tokio_util::sync::CancellationToken::new();
    // Cancelled however this function returns, after the connection is done.
    let _closed_on_return = closed.clone().drop_guard();
    let router = router.layer(axum::Extension(ConnectionClosed(closed)));
    // Set by an answer written while draining: the connection finishes
    // after it.
    let answered_while_draining = tokio_util::sync::CancellationToken::new();
    let router = match &drain {
        Some(drain) => close_answers_while_draining(router, drain, &answered_while_draining),
        None => router,
    };
    let io = StallGuardedIo::new(io, timeouts.request_head, timeouts.write_stall);
    let hyper_service = hyper_util::service::TowerToHyperService::new(router);
    let builder = http_builder(&timeouts);
    let connection =
        builder.serve_connection_with_upgrades(hyper_util::rt::TokioIo::new(io), hyper_service);
    tokio::pin!(connection);
    let drain_at = async {
        match lifetime {
            Some(lifetime) => {
                // A short lifetime (a client leaf about to expire) still gets
                // half of it to serve requests before draining starts.
                let grace = TLS_CONNECTION_DRAIN_GRACE.min(lifetime / 2);
                tokio::time::sleep(lifetime - grace).await
            }
            None => std::future::pending().await,
        }
    };
    // A connection open when draining starts finishes; one opened while
    // draining finishes after its first answer, below.
    let draining_from_the_start = drain.as_ref().is_some_and(DrainWatch::active);
    let drain_starts = async move {
        match drain {
            Some(drain) if !draining_from_the_start => {
                let seen = drain.started();
                drain.started_after(seen).await;
            }
            _ => std::future::pending().await,
        }
    };
    let draining = tokio::select! {
        _ = &mut connection => return,
        _ = shutdown.cancelled() => false,
        _ = drain_at => false,
        _ = drain_starts => true,
        _ = answered_while_draining.cancelled() => true,
    };
    // HTTP/1: an idle connection closes now, a busy one after its answer,
    // with `Connection: close`. HTTP/2: `GOAWAY`, then the streams finish.
    connection.as_mut().graceful_shutdown();
    if draining {
        // The listener keeps running: let the requests in flight finish,
        // for as long as a lifetime's drain would, unless Bun itself stops
        // meanwhile. The address has moved by then, so a request still
        // going can't reach its client anyway.
        tokio::select! {
            _ = &mut connection => return,
            _ = shutdown.cancelled() => {},
            _ = tokio::time::sleep(TLS_CONNECTION_DRAIN_GRACE) => return,
        }
    }
    let _ = tokio::time::timeout(TLS_CONNECTION_DRAIN_GRACE, connection).await;
}

/// Wrap `router` so that an HTTP/1 answer written while `drain` is on says
/// `Connection: close`, and `answered` fires so the connection finishes
/// after it. A protocol switch (a WebSocket) is left alone: its `101` must
/// keep `Connection: upgrade`.
fn close_answers_while_draining(
    router: axum::Router,
    drain: &DrainWatch,
    answered: &tokio_util::sync::CancellationToken,
) -> axum::Router {
    let drain = drain.clone();
    let answered = answered.clone();
    router.layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let drain = drain.clone();
            let answered = answered.clone();
            async move {
                let version = request.version();
                let mut response = next.run(request).await;
                let draining = drain.active();
                if draining && response.status() != axum::http::StatusCode::SWITCHING_PROTOCOLS {
                    if version < axum::http::Version::HTTP_2 {
                        response.headers_mut().insert(
                            axum::http::header::CONNECTION,
                            axum::http::HeaderValue::from_static("close"),
                        );
                    }
                    answered.cancel();
                }
                response
            }
        },
    ))
}

/// How long an accept loop should pause after `error` before accepting
/// again, or `None` to carry on at once.
///
/// Running out of file descriptors (`EMFILE`, `ENFILE`) or kernel memory
/// (`ENOBUFS`, `ENOMEM`) leaves the pending connection queued, so the
/// listener stays readable and an immediate retry fails the same way: the
/// loop would spin a core until something else frees a descriptor (#2383).
/// Any other error belongs to the one connection that failed.
pub fn accept_backoff(error: &io::Error) -> Option<Duration> {
    const PAUSE: Duration = Duration::from_millis(100);
    let exhausted = [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM];
    error
        .raw_os_error()
        .filter(|code| exhausted.contains(code))
        .map(|_| PAUSE)
}

/// Pause an accept loop after `error`, as [`accept_backoff`] says, unless
/// `shutdown` fires first.
pub async fn pause_after_accept_error(
    error: &io::Error,
    shutdown: &tokio_util::sync::CancellationToken,
) {
    if let Some(pause) = accept_backoff(error) {
        tokio::select! {
            _ = shutdown.cancelled() => {}
            _ = tokio::time::sleep(pause) => {}
        }
    }
}

/// Serve an axum router over plain TCP with the given deadlines.
///
/// This replaces `axum::serve`, which has no way to set Hyper's timers. Every
/// request carries the client's address as
/// `axum::extract::ConnectInfo<SocketAddr>`. Runs until `shutdown` is
/// cancelled. It sets no cap on open connections: Bun's registry listener
/// and a standard node's API use it. The ingress, and a lite node's API,
/// use [`serve_router_plain_capped`].
pub async fn serve_router_plain(
    listener: tokio::net::TcpListener,
    router: axum::Router,
    timeouts: ConnectionTimeouts,
    shutdown: tokio_util::sync::CancellationToken,
) {
    serve_plain(listener, router, timeouts, None, None, shutdown).await;
}

/// [`serve_router_plain`], holding at most as many connections open as
/// `connections` has permits. A connection accepted when none is free is
/// closed at once, before it costs a task (#2383).
pub async fn serve_router_plain_capped(
    listener: tokio::net::TcpListener,
    router: axum::Router,
    timeouts: ConnectionTimeouts,
    connections: std::sync::Arc<tokio::sync::Semaphore>,
    shutdown: tokio_util::sync::CancellationToken,
) {
    serve_plain(
        listener,
        router,
        timeouts,
        Some(connections),
        None,
        shutdown,
    )
    .await;
}

/// [`serve_router_plain_capped`], finishing connections while `drain` is
/// on ([`ConnectionDrain`]). The ingress uses it.
pub async fn serve_router_plain_draining(
    listener: tokio::net::TcpListener,
    router: axum::Router,
    timeouts: ConnectionTimeouts,
    connections: std::sync::Arc<tokio::sync::Semaphore>,
    drain: &ConnectionDrain,
    shutdown: tokio_util::sync::CancellationToken,
) {
    serve_plain(
        listener,
        router,
        timeouts,
        Some(connections),
        Some(drain),
        shutdown,
    )
    .await;
}

async fn serve_plain(
    listener: tokio::net::TcpListener,
    router: axum::Router,
    timeouts: ConnectionTimeouts,
    connections: Option<std::sync::Arc<tokio::sync::Semaphore>>,
    drain: Option<&ConnectionDrain>,
    shutdown: tokio_util::sync::CancellationToken,
) {
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            accepted = listener.accept() => {
                // Accept errors must not stop the listener: back off when
                // the process is out of descriptors, and keep accepting.
                let (tcp, remote) = match accepted {
                    Ok(pair) => pair,
                    Err(error) => {
                        pause_after_accept_error(&error, &shutdown).await;
                        continue;
                    }
                };
                let permit = match &connections {
                    Some(connections) => match std::sync::Arc::clone(connections).try_acquire_owned() {
                        Ok(permit) => Some(permit),
                        // At the cap: dropping `tcp` closes the socket.
                        Err(_) => continue,
                    },
                    None => None,
                };
                let _ = configure_accepted_socket(&tcp, &timeouts);
                let router = router
                    .clone()
                    .layer(axum::Extension(axum::extract::ConnectInfo(remote)));
                let shutdown = shutdown.clone();
                let drain = drain.and_then(|drain| {
                    tcp.local_addr()
                        .ok()
                        .map(|local| drain.watch(local.ip()))
                });
                tokio::spawn(async move {
                    // Held until the connection closes.
                    let _permit = permit;
                    serve_http_connection_with_drain(tcp, router, timeouts, None, drain, shutdown)
                        .await;
                });
            }
        }
    }
}

/// Serve an axum router over TLS, handshaking each connection in its own task
/// (a slow handshaker never blocks the accept loop). Runs until `shutdown` is
/// cancelled.
///
/// Every request carries [`TlsTransport`], the client's address as
/// `axum::extract::ConnectInfo<SocketAddr>`, and the client's leaf certificate
/// as [`super::renewal::TlsPeerCertificate`] when it presented one.
/// Connections retire after [`MAX_TLS_CONNECTION_LIFETIME`], or when the
/// client's leaf certificate expires if that comes first
/// ([`tls_connection_lifetime`]).
pub async fn serve_router_over_tls(
    listener: tokio::net::TcpListener,
    acceptor: tokio_rustls::TlsAcceptor,
    router: axum::Router,
    timeouts: ConnectionTimeouts,
    shutdown: tokio_util::sync::CancellationToken,
) {
    serve_router_over_tls_with_clock(
        listener,
        acceptor,
        router,
        timeouts,
        None,
        shutdown,
        SystemTime::now,
    )
    .await;
}

/// [`serve_router_over_tls`], holding at most as many connections open as
/// `connections` has permits. A connection accepted when none is free is
/// closed at once, before its handshake costs anything (#2561).
pub async fn serve_router_over_tls_capped(
    listener: tokio::net::TcpListener,
    acceptor: tokio_rustls::TlsAcceptor,
    router: axum::Router,
    timeouts: ConnectionTimeouts,
    connections: std::sync::Arc<tokio::sync::Semaphore>,
    shutdown: tokio_util::sync::CancellationToken,
) {
    serve_router_over_tls_with_clock(
        listener,
        acceptor,
        router,
        timeouts,
        Some(connections),
        shutdown,
        SystemTime::now,
    )
    .await;
}

// Inject only the lifetime calculation clock. TLS certificate verification
// continues to use its real clock, including in the renewal regression.
async fn serve_router_over_tls_with_clock<F>(
    listener: tokio::net::TcpListener,
    acceptor: tokio_rustls::TlsAcceptor,
    router: axum::Router,
    timeouts: ConnectionTimeouts,
    connections: Option<std::sync::Arc<tokio::sync::Semaphore>>,
    shutdown: tokio_util::sync::CancellationToken,
    lifetime_clock: F,
) where
    F: Fn() -> SystemTime + Clone + Send + Sync + 'static,
{
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            accepted = listener.accept() => {
                let (tcp, remote) = match accepted {
                    Ok(pair) => pair,
                    Err(error) => {
                        pause_after_accept_error(&error, &shutdown).await;
                        continue;
                    }
                };
                let permit = match &connections {
                    Some(connections) => match std::sync::Arc::clone(connections).try_acquire_owned() {
                        Ok(permit) => Some(permit),
                        // At the cap: dropping `tcp` closes the socket.
                        Err(_) => continue,
                    },
                    None => None,
                };
                let _ = configure_accepted_socket(&tcp, &timeouts);
                let connection = serve_tls_connection(
                    tcp,
                    remote,
                    acceptor.clone(),
                    router.clone(),
                    timeouts,
                    shutdown.clone(),
                    lifetime_clock.clone(),
                );
                tokio::spawn(async move {
                    // Held until the connection closes.
                    let _permit = permit;
                    connection.await;
                });
            }
        }
    }
}

async fn serve_tls_connection<F>(
    tcp: tokio::net::TcpStream,
    remote: std::net::SocketAddr,
    acceptor: tokio_rustls::TlsAcceptor,
    router: axum::Router,
    timeouts: ConnectionTimeouts,
    shutdown: tokio_util::sync::CancellationToken,
    lifetime_clock: F,
) where
    F: Fn() -> SystemTime + Send + Sync + 'static,
{
    let Ok(Ok(tls)) = tokio::time::timeout(timeouts.tls_handshake, acceptor.accept(tcp)).await
    else {
        return;
    };
    let router = router
        .layer(axum::Extension(TlsTransport))
        .layer(axum::Extension(axum::extract::ConnectInfo(remote)));
    let peer_certificate = tls
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|certificates| certificates.first())
        .cloned();
    let lifetime = tls_connection_lifetime(
        peer_certificate
            .as_ref()
            .map(|certificate| certificate.as_ref()),
        lifetime_clock(),
    );
    let router = match peer_certificate {
        Some(certificate) => router.layer(axum::Extension(super::renewal::TlsPeerCertificate(
            certificate,
        ))),
        None => router,
    };
    let tls = LifetimeLimitedIo::new(tls, lifetime);
    serve_http_connection(tls, router, timeouts, Some(lifetime), shutdown).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #2383: running out of descriptors or kernel memory leaves the
    /// listener readable, so retrying at once spins a core. Those errors back
    /// off; a connection the peer aborted is that one socket's problem.
    #[test]
    fn accept_backs_off_when_descriptors_run_out() {
        for errno in [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM] {
            let error = io::Error::from_raw_os_error(errno);
            assert!(accept_backoff(&error).is_some(), "{error}");
        }
        let aborted = io::Error::from(io::ErrorKind::ConnectionAborted);
        assert_eq!(accept_backoff(&aborted), None);
    }
    use crate::sesame::{
        ca, cert, credentials::LiveNodeIdentity, identity_store, identity_store::NodeIdentity,
        mtls, renewal::TlsPeerCertificate, types::SerialNumber,
    };
    use std::time::SystemTime;

    /// A connected loopback TCP pair: a stream that supports vectored
    /// writes, as the API's TLS and plain sockets do.
    async fn tcp_pair() -> (tokio::net::TcpStream, tokio::net::TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (client, accepted) =
            tokio::join!(tokio::net::TcpStream::connect(address), listener.accept());
        (client.unwrap(), accepted.unwrap().0)
    }

    /// Write two slices in one vectored write and read back what arrived.
    async fn vectored_round_trip<W: AsyncWrite + Unpin>(
        writer: &mut W,
        reader: &mut tokio::net::TcpStream,
    ) -> Vec<u8> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let slices = [io::IoSlice::new(b"head "), io::IoSlice::new(b"body")];
        let written =
            std::future::poll_fn(|cx| Pin::new(&mut *writer).poll_write_vectored(cx, &slices))
                .await
                .unwrap();
        writer.flush().await.unwrap();
        let mut received = vec![0u8; written];
        reader.read_exact(&mut received).await.unwrap();
        received
    }

    /// #892: Hyper copies every response into a per-connection buffer it
    /// never shrinks unless the stream says it takes vectored writes. The
    /// guard must say what the socket under it says, and pass them through.
    #[tokio::test]
    async fn the_stall_guard_keeps_the_sockets_vectored_writes() {
        let (client, mut server) = tcp_pair().await;
        assert!(client.is_write_vectored());
        let mut guarded =
            StallGuardedIo::new(client, Duration::from_secs(5), Duration::from_secs(5));

        assert!(guarded.is_write_vectored());
        let received = vectored_round_trip(&mut guarded, &mut server).await;
        assert!(b"head body".starts_with(&received) && !received.is_empty());
    }

    #[tokio::test]
    async fn the_lifetime_limit_keeps_the_sockets_vectored_writes() {
        let (client, mut server) = tcp_pair().await;
        let mut limited = LifetimeLimitedIo::new(client, Duration::from_secs(5));

        assert!(limited.is_write_vectored());
        let received = vectored_round_trip(&mut limited, &mut server).await;
        assert!(b"head body".starts_with(&received) && !received.is_empty());
    }

    /// A vectored write that makes no progress still trips the stall limit.
    #[tokio::test]
    async fn a_stalled_vectored_write_fails_once_the_limit_passes() {
        let (client, _server) = tcp_pair().await;
        let mut guarded =
            StallGuardedIo::new(client, Duration::from_secs(5), Duration::from_millis(200));
        let piece = vec![0u8; 1024 * 1024];
        let slices = [io::IoSlice::new(&piece)];
        // Nobody reads the other end, so the socket buffers fill and stay full.
        let outcome = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Err(error) = std::future::poll_fn(|cx| {
                    Pin::new(&mut guarded).poll_write_vectored(cx, &slices)
                })
                .await
                {
                    return error;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(outcome.kind(), io::ErrorKind::TimedOut);
    }

    /// Bun execs straight after it answers an upgrade, and exec closes every
    /// socket, so the answer has to be on the wire first (#526). The
    /// extension resolves only once Hyper has written a closing answer in
    /// full and ended the connection.
    #[tokio::test]
    async fn connection_closed_waits_until_a_closing_answer_is_written() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (seen_tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let router = axum::Router::new().route(
            "/",
            axum::routing::post(
                move |axum::Extension(closed): axum::Extension<ConnectionClosed>| {
                    let seen_tx = seen_tx.clone();
                    async move {
                        let _ = seen_tx.send(closed);
                        (
                            [(axum::http::header::CONNECTION, "close")],
                            "x".repeat(4096),
                        )
                    }
                },
            ),
        );
        // A small pipe: the answer can't all be written until the client reads.
        let (client, server) = tokio::io::duplex(64);
        tokio::spawn(serve_http_connection(
            server,
            router,
            ConnectionTimeouts::PRODUCTION,
            None,
            tokio_util::sync::CancellationToken::new(),
        ));
        let (mut read, mut write) = tokio::io::split(client);
        write
            .write_all(b"POST / HTTP/1.1\r\nhost: bun\r\ncontent-length: 0\r\n\r\n")
            .await
            .unwrap();
        let closed = seen.recv().await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(200), closed.wait())
                .await
                .is_err(),
            "resolved while the answer was still unread"
        );
        let mut answer = Vec::new();
        read.read_to_end(&mut answer).await.unwrap();
        assert!(answer.ends_with("x".repeat(4096).as_bytes()));
        tokio::time::timeout(Duration::from_secs(5), closed.wait())
            .await
            .expect("still open after the whole answer was read");
    }

    /// A node identity for `node` whose leaf lives for `lifetime`.
    fn node_identity(
        hierarchy: &ca::CaHierarchy,
        node: &str,
        serial: u64,
        lifetime: Duration,
    ) -> NodeIdentity {
        let (csr, private_key_der) = ca::create_node_csr(node).unwrap();
        let (certificate_der, serial) = ca::sign_node_csr(
            &csr,
            node,
            SerialNumber(serial),
            lifetime,
            &hierarchy.node.signing_keypair,
            &hierarchy.node.certificate_params,
            None,
        )
        .unwrap();
        NodeIdentity {
            node_id: node.into(),
            certificate_der,
            private_key_der,
            serial,
            ca_generation: 0,
            trust: crate::sesame::trust::TrustSet::single(
                hierarchy.node.ca.certificate_der.clone(),
                hierarchy.root.ca.certificate_der.clone(),
            ),
            node_ca_der: hierarchy.node.ca.certificate_der.clone(),
            root_ca_der: hierarchy.root.ca.certificate_der.clone(),
            not_before: SystemTime::UNIX_EPOCH,
            not_after: SystemTime::UNIX_EPOCH,
        }
    }

    fn leaf_not_after(certificate_der: &[u8]) -> SystemTime {
        let (_, leaf) = x509_parser::parse_x509_certificate(certificate_der).unwrap();
        SystemTime::UNIX_EPOCH + Duration::from_secs(leaf.validity().not_after.timestamp() as u64)
    }

    #[test]
    fn a_connection_without_a_client_certificate_gets_the_full_lifetime() {
        assert_eq!(
            tls_connection_lifetime(None, SystemTime::now()),
            MAX_TLS_CONNECTION_LIFETIME
        );
    }

    #[test]
    fn a_connection_ends_when_its_client_leaf_expires() {
        let hierarchy = ca::generate_ca_hierarchy("leaf-lifetime", b"test-ikm").unwrap();
        let leaf = node_identity(&hierarchy, "client", 11, Duration::from_secs(600));
        let expires = leaf_not_after(&leaf.certificate_der);
        let at = |before_expiry| expires - Duration::from_secs(before_expiry);
        assert_eq!(
            tls_connection_lifetime(Some(&leaf.certificate_der), at(120)),
            Duration::from_secs(120)
        );
        assert_eq!(
            tls_connection_lifetime(Some(&leaf.certificate_der), expires),
            Duration::ZERO
        );
        assert_eq!(
            tls_connection_lifetime(
                Some(&leaf.certificate_der),
                expires + Duration::from_secs(5)
            ),
            Duration::ZERO,
            "an expired leaf gets no lifetime at all"
        );
    }

    #[test]
    fn a_long_lived_client_leaf_still_retires_at_the_maximum_lifetime() {
        let hierarchy = ca::generate_ca_hierarchy("leaf-lifetime-max", b"test-ikm").unwrap();
        let leaf = node_identity(&hierarchy, "client", 11, Duration::from_secs(86_400));
        assert_eq!(
            tls_connection_lifetime(Some(&leaf.certificate_der), SystemTime::now()),
            MAX_TLS_CONNECTION_LIFETIME
        );
    }

    #[test]
    fn an_unreadable_client_certificate_gets_no_lifetime() {
        assert_eq!(
            tls_connection_lifetime(Some(b"not a certificate"), SystemTime::now()),
            Duration::ZERO
        );
    }

    // Keep the real TLS accept loop, live certificate resolver and pooled
    // client, but decouple TLS handshake validity from the retirement clock.
    async fn pooled_renewal_fixture(retire_connection: bool) -> Result<(), String> {
        let hierarchy = ca::generate_ca_hierarchy("pooled-renewal", b"test-ikm").unwrap();
        let server = node_identity(&hierarchy, "server", 10, Duration::from_secs(3600));
        let old_leaf = node_identity(&hierarchy, "client", 11, Duration::from_secs(120));
        let old_leaf_expires = leaf_not_after(&old_leaf.certificate_der);
        // Long enough that a busy host's first request lands inside it: at
        // 400 ms, a slow handler read the old leaf as already expired
        // (#2955).
        let lifetime = Duration::from_secs(3);
        let directory = tempfile::tempdir().unwrap();
        identity_store::save(directory.path(), &old_leaf).unwrap();
        let live = LiveNodeIdentity::load(directory.path()).unwrap();
        let deadline = std::sync::Arc::new(std::sync::OnceLock::<tokio::time::Instant>::new());
        let expired_request = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handler_deadline = deadline.clone();
        let handler_expired = expired_request.clone();
        let router = axum::Router::new().route(
            "/peer",
            axum::routing::get(move |peer: axum::Extension<TlsPeerCertificate>| {
                let deadline = handler_deadline.clone();
                let expired = handler_expired.clone();
                async move {
                    let serial = cert::serial_from_der(&peer.0.0).unwrap().0;
                    if serial == 11
                        && deadline
                            .get()
                            .is_some_and(|at| tokio::time::Instant::now() >= *at)
                    {
                        expired.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    serial.to_string()
                }
            }),
        );
        let config = mtls::build_api_server_config(&server, mtls::CrlHandle::default()).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://{}/peer", listener.local_addr().unwrap());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let clock_deadline = deadline.clone();
        let serving = tokio::spawn(serve_router_over_tls_with_clock(
            listener,
            tokio_rustls::TlsAcceptor::from(config),
            router,
            ConnectionTimeouts::PRODUCTION,
            None,
            shutdown.clone(),
            move || {
                let _ = clock_deadline.set(tokio::time::Instant::now() + lifetime);
                if retire_connection {
                    old_leaf_expires - lifetime
                } else {
                    SystemTime::UNIX_EPOCH
                }
            },
        ));
        let http =
            mtls::build_live_cluster_http_client(&live, mtls::CrlHandle::default(), None).unwrap();
        let presented = || async {
            http.get(&url)
                .timeout(Duration::from_secs(5))
                .send()
                .await?
                .text()
                .await
        };
        let result = async {
            let first = presented().await.map_err(|error| error.to_string())?;
            if first != "11" {
                return Err(format!("first connection presented {first}"));
            }
            let expires = *deadline
                .get()
                .expect("TLS lifetime clock was read after handshake");
            let renewed = node_identity(&hierarchy, "client", 12, Duration::from_secs(3600));
            let trust = renewed.trust.clone();
            live.replace(renewed, &trust).await.unwrap();
            let finish = expires + Duration::from_secs(20);
            let mut observed_renewal = false;
            while tokio::time::Instant::now() < finish {
                let sent_at = tokio::time::Instant::now();
                // Graceful/hard retirement can race a pooled request. A
                // bounded transport error is allowed, but a successful old
                // identity after expiry is always a failure.
                if let Ok(serial) = presented().await {
                    if serial == "11" && sent_at >= expires {
                        return Err(
                            "server accepted the expired leaf over a pooled connection".into()
                        );
                    }
                    if serial != "11" && serial != "12" {
                        return Err(format!("unexpected leaf serial {serial}"));
                    }
                    if serial == "12" && sent_at >= expires {
                        observed_renewal = true;
                    }
                }
                if expired_request.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err("server accepted the expired leaf over a pooled connection".into());
                }
                if observed_renewal {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err("pooled client never reconnected with its renewed leaf".into())
        }
        .await;
        shutdown.cancel();
        serving.await.unwrap();
        result
    }

    /// Whether the server closed a fresh connection to `address` within
    /// `wait`, rather than holding it open for a TLS handshake (which it
    /// does for `tls_handshake`, 10 seconds).
    async fn closed_within(address: std::net::SocketAddr, wait: Duration) -> bool {
        use tokio::io::AsyncReadExt as _;
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut byte = [0u8; 1];
        match tokio::time::timeout(wait, stream.read(&mut byte)).await {
            // End of stream, or a reset: the server dropped the socket.
            Ok(Ok(0)) | Ok(Err(_)) => true,
            // A TLS server never speaks first, so data here is a bug.
            Ok(Ok(_)) => panic!("the server sent bytes before the client hello"),
            Err(_) => false,
        }
    }

    /// #2561: a lite node's API holds at most so many connections. One over
    /// the cap is closed before it costs a handshake or a task, and a slot
    /// comes back when a held connection closes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_capped_tls_listener_closes_connections_over_the_cap() {
        let hierarchy = ca::generate_ca_hierarchy("capped-api", b"test-ikm").unwrap();
        let server = node_identity(&hierarchy, "server", 10, Duration::from_secs(3600));
        let config = mtls::build_api_server_config(&server, mtls::CrlHandle::default()).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let serving = tokio::spawn(serve_router_over_tls_capped(
            listener,
            tokio_rustls::TlsAcceptor::from(config),
            axum::Router::new(),
            ConnectionTimeouts::PRODUCTION,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            shutdown.clone(),
        ));

        // The one slot: held open, waiting for a client hello.
        let held = tokio::net::TcpStream::connect(address).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        // Generous, so a loaded machine's slow accept isn't read as "kept".
        assert!(
            closed_within(address, Duration::from_secs(5)).await,
            "a second connection was kept"
        );

        // Closing the held one frees its slot once the handshake sees EOF.
        drop(held);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while closed_within(address, Duration::from_secs(1)).await {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the slot never came back"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        shutdown.cancel();
        serving.await.unwrap();
    }

    /// The address the in-memory connections stand in for.
    const LOCAL: std::net::IpAddr = std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 50));

    /// A connection served with `drain`, over an in-memory pipe.
    fn drained_connection(drain: &ConnectionDrain) -> tokio::io::DuplexStream {
        let router = axum::Router::new().route("/", axum::routing::get(|| async { "ok" }));
        let (client, server) = tokio::io::duplex(4096);
        tokio::spawn(serve_http_connection_with_drain(
            server,
            router,
            ConnectionTimeouts::PRODUCTION,
            None,
            Some(drain.watch(LOCAL)),
            tokio_util::sync::CancellationToken::new(),
        ));
        client
    }

    /// Read one HTTP/1 answer's head and its two-byte body.
    async fn read_answer(client: &mut tokio::io::DuplexStream) -> String {
        use tokio::io::AsyncReadExt as _;
        let mut answer = Vec::new();
        let mut byte = [0u8; 1];
        while !answer.ends_with(b"\r\n\r\nok") {
            let read = client.read(&mut byte).await.unwrap();
            assert_eq!(
                read,
                1,
                "closed mid-answer: {:?}",
                String::from_utf8_lossy(&answer)
            );
            answer.push(byte[0]);
        }
        String::from_utf8(answer).unwrap().to_lowercase()
    }

    async fn ends_within(client: &mut tokio::io::DuplexStream, wait: Duration) -> bool {
        use tokio::io::AsyncReadExt as _;
        let mut rest = Vec::new();
        matches!(
            tokio::time::timeout(wait, client.read_to_end(&mut rest)).await,
            Ok(Ok(0))
        )
    }

    /// #2109: when a failover address is handed over, a client holding a
    /// kept-alive connection to the old holder must reconnect, or its next
    /// request goes to a node that no longer has the address. Draining
    /// closes an idle kept-alive connection at once.
    #[tokio::test]
    async fn an_idle_kept_alive_connection_closes_when_draining_starts() {
        use tokio::io::AsyncWriteExt as _;
        let drain = ConnectionDrain::new();
        let mut client = drained_connection(&drain);
        client
            .write_all(b"GET / HTTP/1.1\r\nhost: bun\r\n\r\n")
            .await
            .unwrap();
        let answer = read_answer(&mut client).await;
        assert!(!answer.contains("connection: close"), "{answer}");
        assert!(
            !ends_within(&mut client, Duration::from_millis(200)).await,
            "closed before draining started"
        );
        drain.start(LOCAL);
        assert!(
            ends_within(&mut client, Duration::from_secs(5)).await,
            "the kept-alive connection stayed open while draining"
        );
    }

    /// #2109 review: with only idle keep-alives open, a handover has no
    /// request to wait for, so it turns the drain on and off again at once.
    /// The connections must still close: a drain that started counts, even
    /// if it ended before the connection task looked.
    #[tokio::test]
    async fn an_idle_kept_alive_connection_closes_even_when_the_drain_ends_at_once() {
        use tokio::io::AsyncWriteExt as _;
        let drain = ConnectionDrain::new();
        let mut client = drained_connection(&drain);
        client
            .write_all(b"GET / HTTP/1.1\r\nhost: bun\r\n\r\n")
            .await
            .unwrap();
        read_answer(&mut client).await;
        drain.start(LOCAL);
        drain.stop(LOCAL);
        assert!(
            ends_within(&mut client, Duration::from_secs(5)).await,
            "a drain that started and stopped at once left the keep-alive open"
        );
    }

    /// #2109 review: draining one failover address leaves connections to
    /// the node's own address, and to other addresses, alone.
    #[tokio::test]
    async fn draining_one_address_leaves_connections_to_others_open() {
        use tokio::io::AsyncWriteExt as _;
        let drain = ConnectionDrain::new();
        let mut client = drained_connection(&drain);
        client
            .write_all(b"GET / HTTP/1.1\r\nhost: bun\r\n\r\n")
            .await
            .unwrap();
        read_answer(&mut client).await;
        drain.start("192.168.1.51".parse().unwrap());
        assert!(
            !ends_within(&mut client, Duration::from_millis(300)).await,
            "draining another address closed this connection"
        );
        drain.start(LOCAL);
        assert!(ends_within(&mut client, Duration::from_secs(5)).await);
    }

    /// #2109: a connection opened while draining is still served, so a
    /// client that arrives during the handover gets its answer, but the
    /// answer says `Connection: close` and the connection ends with it.
    #[tokio::test]
    async fn an_answer_while_draining_says_connection_close() {
        use tokio::io::AsyncWriteExt as _;
        let drain = ConnectionDrain::new();
        drain.start(LOCAL);
        let mut client = drained_connection(&drain);
        client
            .write_all(b"GET / HTTP/1.1\r\nhost: bun\r\n\r\n")
            .await
            .unwrap();
        let answer = read_answer(&mut client).await;
        assert!(answer.contains("connection: close"), "{answer}");
        assert!(ends_within(&mut client, Duration::from_secs(5)).await);

        // Once draining stops, connections are kept alive again.
        drain.stop(LOCAL);
        let mut client = drained_connection(&drain);
        client
            .write_all(b"GET / HTTP/1.1\r\nhost: bun\r\n\r\n")
            .await
            .unwrap();
        let answer = read_answer(&mut client).await;
        assert!(!answer.contains("connection: close"), "{answer}");
    }

    /// #2109: HTTP/2 has no `Connection` header. Draining sends GOAWAY, so
    /// the client opens a new connection for its next request, and the old
    /// one closes once its streams are done.
    #[tokio::test]
    async fn an_http2_connection_gets_goaway_when_draining_starts() {
        let drain = ConnectionDrain::new();
        let client = drained_connection(&drain);
        let (mut sender, connection) = hyper::client::conn::http2::handshake(
            hyper_util::rt::TokioExecutor::new(),
            hyper_util::rt::TokioIo::new(client),
        )
        .await
        .unwrap();
        let mut connection = tokio::spawn(connection);
        let request = axum::http::Request::get("http://bun/")
            .body(http_body_util::Empty::<hyper::body::Bytes>::new())
            .unwrap();
        let answer = sender.send_request(request).await.unwrap();
        assert_eq!(answer.status(), 200);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut connection)
                .await
                .is_err(),
            "closed before draining started"
        );
        drain.start(LOCAL);
        tokio::time::timeout(Duration::from_secs(5), connection)
            .await
            .expect("the HTTP/2 connection stayed open while draining")
            .unwrap()
            .unwrap();
        assert!(sender.is_closed() || !sender.is_ready());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_connection_opened_before_renewal_never_presents_the_expired_leaf() {
        pooled_renewal_fixture(true).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pooled_renewal_fixture_detects_disabled_connection_retirement() {
        assert_eq!(
            pooled_renewal_fixture(false).await.unwrap_err(),
            "server accepted the expired leaf over a pooled connection"
        );
    }
}
