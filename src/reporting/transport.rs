/// Network transport for reporting tree messages.
///
/// Follows the same pattern as `MustardTransport`: a trait for
/// dependency injection with an in-memory implementation for testing.
/// The TCP transport optionally runs over mTLS: when the node has an
/// identity, the accept loop requires a client certificate and sends dial
/// peers over TLS, using the same verifiers and CRL handle as the Raft RPC
/// transport. A worker keeps one connection open to the leader and sends
/// every report over it (#2605).
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::ReportingError;
use super::types::ReportingMessage;
use crate::meat::NodeId;

/// An inbound reporting message plus the sender's authenticated identity.
///
/// `peer_node_id` is `Some` only when the connection was mutually
/// authenticated and the peer's certificate carries a node SPIFFE id; it is
/// `None` on plaintext transports (mTLS off). The aggregator uses it to bind a
/// self-report's claimed `node_id` to the cert identity so a peer can't
/// overwrite another node's entry (C6).
pub type InboundReport = (SocketAddr, Option<NodeId>, ReportingMessage);

/// Transport for sending and receiving reporting tree messages.
///
/// Implementations must be `Send + Sync` for use across async tasks.
/// Uses RPITIT (Rust 2024) to avoid `async_trait` overhead.
pub trait ReportingTransport: Send + Sync {
    /// Send a report, returning an error when transport admission is refused
    /// or unacknowledged. Success does not promise durable processing.
    fn send(
        &self,
        target: SocketAddr,
        message: &ReportingMessage,
    ) -> impl std::future::Future<Output = Result<(), ReportingError>> + Send;

    /// Receive the next inbound reporting message.
    /// Returns the sender's address, its authenticated node id (if the
    /// connection was mutually authenticated), and the message.
    /// Returns `None` when the transport is shut down.
    fn recv(&self) -> impl std::future::Future<Output = Option<InboundReport>> + Send;
}

// ---------------------------------------------------------------------------
// In-memory transport for testing
// ---------------------------------------------------------------------------

/// Routes reporting messages between nodes in the same process.
pub struct InMemoryReportingNetwork {
    inner: Arc<Mutex<NetworkInner>>,
}

struct NetworkInner {
    inboxes: HashMap<SocketAddr, mpsc::Sender<InboundReport>>,
    partitions: Vec<(SocketAddr, SocketAddr)>,
}

impl InMemoryReportingNetwork {
    /// Create a new in-memory reporting network.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(NetworkInner {
                inboxes: HashMap::new(),
                partitions: Vec::new(),
            })),
        }
    }

    /// Create a transport handle for a node at the given address. Messages it
    /// sends carry no authenticated identity (models a plaintext peer).
    pub async fn register(&self, address: SocketAddr) -> InMemoryReportingTransport {
        self.register_as(address, None).await
    }

    /// Like [`register`](Self::register), but messages this handle sends are
    /// tagged with `authenticated_as` — modelling a peer whose mTLS client
    /// certificate binds it to that node id, for testing the C6 identity check.
    pub async fn register_as(
        &self,
        address: SocketAddr,
        authenticated_as: Option<NodeId>,
    ) -> InMemoryReportingTransport {
        let (tx, rx) = mpsc::channel(256);
        let mut inner = self.inner.lock().await;
        inner.inboxes.insert(address, tx);
        InMemoryReportingTransport {
            address,
            authenticated_as,
            network: Arc::clone(&self.inner),
            rx: Mutex::new(rx),
        }
    }

    /// Block all messages between two addresses (bidirectional).
    pub async fn partition(&self, a: SocketAddr, b: SocketAddr) {
        let mut inner = self.inner.lock().await;
        inner.partitions.push((a, b));
        inner.partitions.push((b, a));
    }

    /// Remove all partitions, restoring full connectivity.
    pub async fn heal(&self) {
        let mut inner = self.inner.lock().await;
        inner.partitions.clear();
    }
}

impl Default for InMemoryReportingNetwork {
    fn default() -> Self {
        Self::new()
    }
}

/// A single node's handle into the in-memory reporting network.
pub struct InMemoryReportingTransport {
    address: SocketAddr,
    /// The node id this handle's messages present as (mTLS cert identity).
    authenticated_as: Option<NodeId>,
    network: Arc<Mutex<NetworkInner>>,
    rx: Mutex<mpsc::Receiver<InboundReport>>,
}

impl InMemoryReportingTransport {
    /// Non-blocking receive for tests.
    pub fn try_recv(&self) -> Option<InboundReport> {
        if let Ok(mut rx) = self.rx.try_lock() {
            rx.try_recv().ok()
        } else {
            None
        }
    }
}

impl ReportingTransport for InMemoryReportingTransport {
    async fn send(
        &self,
        target: SocketAddr,
        message: &ReportingMessage,
    ) -> Result<(), ReportingError> {
        // The same frame limit as the TCP transport, so tests see what a
        // real send would refuse (#2426).
        checked_frame_size(message)?;
        let inner = self.network.lock().await;

        if inner
            .partitions
            .iter()
            .any(|(from, to)| *from == self.address && *to == target)
        {
            return Err(ReportingError::SendFailed {
                reason: "reporting target is partitioned".into(),
            });
        }

        if let Some(tx) = inner.inboxes.get(&target) {
            tx.try_send((self.address, self.authenticated_as.clone(), message.clone()))
                .map_err(|error| ReportingError::SendFailed {
                    reason: error.to_string(),
                })
        } else {
            Err(ReportingError::SendFailed {
                reason: format!("no node registered at {target}"),
            })
        }
    }

    async fn recv(&self) -> Option<InboundReport> {
        let mut rx = self.rx.lock().await;
        rx.recv().await
    }
}

// ---------------------------------------------------------------------------
// TCP transport for production
// ---------------------------------------------------------------------------

/// Maximum reporting message size (1 MiB), header included.
pub(crate) const MAX_REPORT_SIZE: usize = 1_048_576;
/// Long-lived connections that have delivered a report (#2605). Each worker
/// keeps one open to the leader and sends every report over it, so a fleet
/// needs about one per node. Past this, a connection with a whole first
/// frame waits, inside its accept deadline, for one to close; every one
/// closes within `SERVER_CONNECTION_MAX_AGE` plus a frame.
const MAX_REPORT_CONNECTIONS: usize = 4096;
/// Connections that haven't yet delivered a whole report: the TLS handshake
/// (under mTLS) and the first framed message. They have proved nothing, so
/// they get a budget of their own, and can't spend the one above (#2380).
/// The listener doesn't accept past this; later connections wait in the
/// kernel's listen backlog.
const MAX_PENDING_CONNECTIONS: usize = 64;
/// Pending connections one source address may hold. A node opens one
/// connection and keeps it, so it needs one. Loopback is exempt: the
/// hollow-node harness runs a thousand nodes on 127.0.0.1.
const MAX_PENDING_PER_SOURCE: usize = 4;
/// How long a pending connection keeps its slot while a newer one waits
/// for it. An honest sender finishes its handshake and frame in
/// milliseconds, so the oldest pending connection is the likeliest to be
/// stalled, and it is closed to make room.
const PENDING_EVICTION_AGE: Duration = Duration::from_secs(1);
/// Reports admitted but not yet taken by the aggregator. A connection whose
/// report finds the queue full waits for room, inside its frame deadline,
/// rather than being refused.
const MAX_QUEUED_REPORTS: usize = 256;
/// Payload bytes the listener holds in frames it is reading or queueing,
/// across every connection. A frame takes its share once its length is
/// known and before anything is allocated, so thousands of open connections
/// can't each hold a megabyte at once.
const MAX_FRAME_BYTES_IN_FLIGHT: usize = 64 * MAX_REPORT_SIZE;
const ADMITTED: u8 = 1;
/// Fixed event admission limit for protocol generation three.
pub(crate) const MAX_EVENTS_PER_REPORT: usize = 100;

/// How long the accept side waits for a new connection to complete its
/// handshake and deliver its first whole frame, and for any later frame,
/// once its length has arrived, to arrive, be queued and acknowledged
/// (CP11). A stalled peer (partial frame, half-open TLS) must not hold the
/// task.
const REPORT_ACCEPT_DEADLINE: Duration = Duration::from_secs(10);
/// How long the leader keeps a connection open with no frame starting.
pub(crate) const SERVER_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// The oldest a connection may be before the leader closes it after its
/// current frame. This bounds how long a connection authenticated with an
/// old certificate or trust set lasts, whatever the sender does.
pub(crate) const SERVER_CONNECTION_MAX_AGE: Duration = Duration::from_secs(60);
/// A sender stops reusing a connection idle this long, and dials afresh.
const CONNECTION_IDLE_TIMEOUT: Duration = Duration::from_secs(20);
/// A sender stops reusing a connection this old, and dials afresh.
const CONNECTION_MAX_AGE: Duration = Duration::from_secs(50);
/// How long a sender waits for the TCP connect.
const CONNECT_DEADLINE: Duration = Duration::from_secs(5);
/// How long a sender waits for the TLS handshake (on a new connection), the
/// frame's write and its acknowledgement (O8).
const SEND_DEADLINE: Duration = Duration::from_secs(10);
/// The first wait after a failed dial; it doubles with each failure.
const RECONNECT_BACKOFF_MIN: Duration = Duration::from_millis(200);
/// The longest wait between dials to an unreachable leader. Under the
/// default five-second report interval, so a leader that comes back gets
/// the next tick's report.
const RECONNECT_BACKOFF_MAX: Duration = Duration::from_secs(4);

// The sender must stop reusing a connection before the leader closes it, or
// a reused connection would often be dead on arrival. Checked at compile
// time: a failed `assert!` in a `const` item is a build error.
const _: () = assert!(CONNECTION_MAX_AGE.as_secs() < SERVER_CONNECTION_MAX_AGE.as_secs());
const _: () = assert!(CONNECTION_IDLE_TIMEOUT.as_secs() < SERVER_IDLE_TIMEOUT.as_secs());
const _: () = assert!(MAX_FRAME_BYTES_IN_FLIGHT >= MAX_REPORT_SIZE);

/// A byte stream a report connection runs over: plain TCP or mTLS. It has
/// no methods of its own; it names the traits a connection needs so that
/// `Box<dyn ReportIo>` can hold either kind of stream.
trait ReportIo: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> ReportIo for T {}

/// One open connection from a worker to the leader's report listener.
struct ReportConnection {
    target: SocketAddr,
    stream: Box<dyn ReportIo>,
    established: Instant,
    last_used: Instant,
}

impl ReportConnection {
    /// Whether a report to `target` may go over this connection.
    fn reusable_for(&self, target: SocketAddr, now: Instant) -> bool {
        self.target == target
            && now.duration_since(self.established) < CONNECTION_MAX_AGE
            && now.duration_since(self.last_used) < CONNECTION_IDLE_TIMEOUT
    }
}

/// When a sender may next dial a target it failed to reach.
struct Backoff {
    target: SocketAddr,
    delay: Duration,
    retry_at: Instant,
}

impl Backoff {
    /// The backoff after one more failed dial to `target`.
    fn after_failure(previous: Option<&Backoff>, target: SocketAddr, now: Instant) -> Self {
        let delay = match previous {
            Some(previous) if previous.target == target => {
                (previous.delay * 2).min(RECONNECT_BACKOFF_MAX)
            }
            _ => RECONNECT_BACKOFF_MIN,
        };
        Self {
            target,
            delay,
            retry_at: now + delay,
        }
    }
}

/// What a sender keeps between reports.
#[derive(Default)]
struct SenderState {
    connection: Option<ReportConnection>,
    backoff: Option<Backoff>,
}

/// How one attempt to send a frame failed.
enum AttemptError {
    /// No connection: the TCP connect or the TLS handshake failed or timed
    /// out. The leader is down, unreachable or refusing this node.
    Unreachable(ReportingError),
    /// The frame's deadline passed on an open connection: the leader may be
    /// stalled.
    TimedOut(ReportingError),
    /// The open connection failed: closed or reset before the frame was
    /// acknowledged. The leader is reachable, but closed it: a restart, its
    /// idle or age limit, or a frame it couldn't queue in time.
    Failed(ReportingError),
}

impl AttemptError {
    /// Whether the next dial should wait: after a leader that can't be
    /// reached or has stalled, not after one that answered and closed.
    fn backs_off(&self) -> bool {
        matches!(self, Self::Unreachable(_) | Self::TimedOut(_))
    }

    fn into_inner(self) -> ReportingError {
        match self {
            Self::Unreachable(error) | Self::TimedOut(error) | Self::Failed(error) => error,
        }
    }
}

/// Outbound-only reporting transport for worker snapshots and rollups.
/// It owns no listening socket or accept task, so workers cannot occupy a
/// service port while that service is restarting.
///
/// It keeps one connection open to the leader and sends every report over
/// it, one frame after another, each acknowledged before the next (#2605).
/// A connection that has broken is replaced at once; a leader that can't be
/// reached is dialled again only after a backoff. A report to a different
/// target (a new leader) closes the old connection and opens a new one.
pub struct TcpReportingSender {
    connector: Option<tokio_rustls::TlsConnector>,
    node_gate: crate::smoker::node_fault::NodeTransportGate,
    /// The open connection and the backoff. The lock is held only to take
    /// the connection out or put it back, never across a send: a send owns
    /// its connection while it uses it, so a send cancelled halfway drops
    /// the connection with it, and the next send can't find it mid-frame.
    state: Mutex<SenderState>,
}

impl TcpReportingSender {
    /// Create a sender retaining the cluster's TLS identity and fault gate.
    pub fn new(
        connector: Option<tokio_rustls::TlsConnector>,
        node_gate: crate::smoker::node_fault::NodeTransportGate,
    ) -> Self {
        Self {
            connector,
            node_gate,
            state: Mutex::new(SenderState::default()),
        }
    }

    /// Send one framed report to `target`, over the open connection when it
    /// still fits, otherwise over a new one.
    async fn send_frame(&self, target: SocketAddr, payload: &[u8]) -> Result<(), ReportingError> {
        let now = Instant::now();
        let (reusable, retry_at) = {
            let mut state = self.state.lock().await;
            // Taking the connection out closes one that doesn't fit when it
            // drops at the end of this block: idle, old, or to a leader that
            // has since changed.
            let reusable = state
                .connection
                .take()
                .filter(|connection| connection.reusable_for(target, now));
            let retry_at = state
                .backoff
                .as_ref()
                .filter(|backoff| backoff.target == target && backoff.retry_at > now)
                .map(|backoff| backoff.retry_at);
            (reusable, retry_at)
        };

        if let Some(mut connection) = reusable {
            match timeout_attempt(target, exchange(&mut connection.stream, payload, target)).await {
                Ok(()) => {
                    connection.last_used = Instant::now();
                    self.state.lock().await.connection = Some(connection);
                    return Ok(());
                }
                // The leader closed the connection (its idle or age limit, a
                // restart) or it broke. Reports are idempotent, so the same
                // report goes again over a fresh connection.
                Err(AttemptError::Failed(_)) => {}
                // A leader that stops answering mid-report may be stalled:
                // dialling it again at once would only wait out another
                // deadline. (An open connection is never `Unreachable`.)
                Err(error) => {
                    self.record_failure(target).await;
                    return Err(error.into_inner());
                }
            }
        }

        if let Some(retry_at) = retry_at {
            return Err(ReportingError::SendFailed {
                reason: format!(
                    "reconnecting to {target} after a failed attempt; next try in {} ms",
                    retry_at.saturating_duration_since(now).as_millis()
                ),
            });
        }

        match self.dial_and_send(target, payload).await {
            Ok(connection) => {
                let mut state = self.state.lock().await;
                state.backoff = None;
                state.connection = Some(connection);
                Ok(())
            }
            Err(error) => {
                if error.backs_off() {
                    self.record_failure(target).await;
                }
                Err(error.into_inner())
            }
        }
    }

    /// Count one more failed attempt at `target` towards its backoff.
    async fn record_failure(&self, target: SocketAddr) {
        let mut state = self.state.lock().await;
        state.backoff = Some(Backoff::after_failure(
            state.backoff.as_ref(),
            target,
            Instant::now(),
        ));
    }

    /// Open a new connection to `target` and send the first frame over it.
    async fn dial_and_send(
        &self,
        target: SocketAddr,
        payload: &[u8],
    ) -> Result<ReportConnection, AttemptError> {
        let tcp = tokio::time::timeout(CONNECT_DEADLINE, TcpStream::connect(target))
            .await
            .map_err(|_| {
                AttemptError::Unreachable(ReportingError::SendFailed {
                    reason: format!("TCP connect to {target} timed out"),
                })
            })?
            .map_err(|e| {
                AttemptError::Unreachable(ReportingError::SendFailed {
                    reason: format!("TCP connect to {target}: {e}"),
                })
            })?;
        // The frame and its one-byte acknowledgement are small and waited
        // on: send each at once rather than behind Nagle's algorithm.
        // Failing to set it only costs latency.
        let _ = tcp.set_nodelay(true);
        let mut stream: Box<dyn ReportIo> = match &self.connector {
            Some(connector) => {
                // The pinned server verifier ignores the name; rustls still
                // requires a valid one.
                let name = rustls::pki_types::ServerName::IpAddress(target.ip().into());
                let tls = tokio::time::timeout(SEND_DEADLINE, connector.connect(name, tcp))
                    .await
                    .map_err(|_| {
                        AttemptError::Unreachable(ReportingError::SendFailed {
                            reason: format!("TLS connect to {target} timed out"),
                        })
                    })?
                    .map_err(|e| {
                        AttemptError::Unreachable(ReportingError::SendFailed {
                            reason: format!("TLS connect to {target}: {e}"),
                        })
                    })?;
                Box::new(tls)
            }
            None => Box::new(tcp),
        };
        timeout_attempt(target, exchange(&mut stream, payload, target)).await?;
        let now = Instant::now();
        Ok(ReportConnection {
            target,
            stream,
            established: now,
            last_used: now,
        })
    }
}

impl ReportingTransport for TcpReportingSender {
    async fn send(
        &self,
        target: SocketAddr,
        message: &ReportingMessage,
    ) -> Result<(), ReportingError> {
        if self.node_gate.is_quiesced() {
            // A quiesced node keeps no connection open either.
            self.state.lock().await.connection = None;
            return Err(ReportingError::SendFailed {
                reason: "reporting is quiesced".into(),
            });
        }
        let payload = encode_report(message)?;
        self.send_frame(target, &payload).await
    }

    async fn recv(&self) -> Option<InboundReport> {
        None
    }
}

/// Run one frame's exchange under `SEND_DEADLINE`, telling a deadline apart
/// from a failure.
async fn timeout_attempt(
    target: SocketAddr,
    attempt: impl std::future::Future<Output = Result<(), ReportingError>>,
) -> Result<(), AttemptError> {
    match tokio::time::timeout(SEND_DEADLINE, attempt).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(AttemptError::Failed(error)),
        Err(_) => Err(AttemptError::TimedOut(ReportingError::SendFailed {
            reason: format!("send to {target} timed out"),
        })),
    }
}

/// Write one length-prefixed payload and wait for its acknowledgement.
async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    payload: &[u8],
    target: SocketAddr,
) -> Result<(), ReportingError> {
    let write_failed = |e: std::io::Error| ReportingError::SendFailed {
        reason: format!("TCP write to {target}: {e}"),
    };
    let len_bytes = (payload.len() as u32).to_be_bytes();
    stream.write_all(&len_bytes).await.map_err(write_failed)?;
    stream.write_all(payload).await.map_err(write_failed)?;
    // TLS buffers until flushed; harmless on plain TCP.
    stream.flush().await.map_err(write_failed)?;
    let admission = stream
        .read_u8()
        .await
        .map_err(|error| ReportingError::SendFailed {
            reason: format!("report admission at {target} was not acknowledged: {error}"),
        })?;
    if admission != ADMITTED {
        return Err(ReportingError::SendFailed {
            reason: format!("report admission at {target} was refused"),
        });
    }
    Ok(())
}

/// Real TCP transport for reporting tree messages.
///
/// Uses length-prefixed framing: 4-byte big-endian length + postcard payload,
/// each frame acknowledged with one byte, any number of frames on one
/// connection. Server mode accepts incoming connections (council members).
/// Its own sends go through a [`TcpReportingSender`].
/// Supports a runtime blocklist for chaos testing.
pub struct TcpReportingTransport {
    address: SocketAddr,
    inbound_rx: Mutex<mpsc::Receiver<InboundReport>>,
    /// Connection tasks alive right now, pending and established together.
    connection_tasks: Arc<AtomicUsize>,
    /// Connections the listener has accepted since it started.
    connections_accepted: Arc<AtomicUsize>,
    blocklist: std::sync::Arc<tokio::sync::RwLock<std::collections::HashSet<SocketAddr>>>,
    node_gate: crate::smoker::node_fault::NodeTransportGate,
    sender: TcpReportingSender,
}

/// What every connection task shares with the listener.
#[derive(Clone)]
struct Inbox {
    tx: mpsc::Sender<InboundReport>,
    /// Payload bytes held by frames being read or queued, across all
    /// connections (`MAX_FRAME_BYTES_IN_FLIGHT`).
    frame_bytes: Arc<Semaphore>,
    node_gate: crate::smoker::node_fault::NodeTransportGate,
}

/// One frame's payload, and its share of the listener's frame bytes.
struct Frame {
    payload: Vec<u8>,
    _bytes: OwnedSemaphorePermit,
}

impl TcpReportingTransport {
    /// Create a plaintext TCP reporting transport bound to the given address.
    pub async fn bind(
        addr: SocketAddr,
        shutdown: CancellationToken,
    ) -> Result<Self, ReportingError> {
        Self::bind_tls(addr, shutdown, None, None).await
    }

    /// Create a TCP reporting transport, optionally over mTLS.
    ///
    /// When `acceptor` is set the accept loop requires a client certificate;
    /// when `connector` is set, sends dial peers over TLS. Spawns a background
    /// accept loop to receive inbound messages.
    pub async fn bind_tls(
        addr: SocketAddr,
        shutdown: CancellationToken,
        acceptor: Option<tokio_rustls::TlsAcceptor>,
        connector: Option<tokio_rustls::TlsConnector>,
    ) -> Result<Self, ReportingError> {
        Self::bind_tls_with_node_gate(
            addr,
            shutdown,
            acceptor,
            connector,
            crate::smoker::node_fault::NodeTransportGate::new(),
            None,
        )
        .await
    }

    /// Create a TCP reporting transport sharing the cluster-wide node gate.
    ///
    /// With `crl` set, every frame on an mTLS connection is checked against
    /// it: a connection outlives the handshake that checked its certificate,
    /// so a revocation must still stop the next report (#2605).
    pub async fn bind_tls_with_node_gate(
        addr: SocketAddr,
        shutdown: CancellationToken,
        acceptor: Option<tokio_rustls::TlsAcceptor>,
        connector: Option<tokio_rustls::TlsConnector>,
        node_gate: crate::smoker::node_fault::NodeTransportGate,
        crl: Option<crate::sesame::mtls::CrlHandle>,
    ) -> Result<Self, ReportingError> {
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|e| ReportingError::SendFailed {
                reason: format!("failed to bind TCP on {addr}: {e}"),
            })?;
        let bound_addr = listener
            .local_addr()
            .map_err(|e| ReportingError::SendFailed {
                reason: format!("failed to get local address: {e}"),
            })?;

        let (inbound_tx, inbound_rx) = mpsc::channel(MAX_QUEUED_REPORTS);
        let connection_tasks = Arc::new(AtomicUsize::new(0));
        let connections_accepted = Arc::new(AtomicUsize::new(0));
        let inbox = Inbox {
            tx: inbound_tx,
            frame_bytes: Arc::new(Semaphore::new(MAX_FRAME_BYTES_IN_FLIGHT)),
            node_gate: node_gate.clone(),
        };

        tokio::spawn(Self::accept_loop(
            listener,
            inbox,
            shutdown,
            acceptor,
            crl,
            Counters {
                tasks: Arc::clone(&connection_tasks),
                accepted: Arc::clone(&connections_accepted),
            },
        ));

        Ok(Self {
            address: bound_addr,
            inbound_rx: Mutex::new(inbound_rx),
            connection_tasks,
            connections_accepted,
            blocklist: std::sync::Arc::new(tokio::sync::RwLock::new(
                std::collections::HashSet::new(),
            )),
            sender: TcpReportingSender::new(connector, node_gate.clone()),
            node_gate,
        })
    }

    /// The local address this transport is bound to.
    pub fn local_addr(&self) -> SocketAddr {
        self.address
    }

    /// How many connection tasks the listener has running: never more than
    /// its pending and established budgets together.
    pub fn connection_tasks(&self) -> usize {
        self.connection_tasks.load(Ordering::SeqCst)
    }

    /// How many connections the listener has accepted since it started.
    pub fn connections_accepted(&self) -> usize {
        self.connections_accepted.load(Ordering::SeqCst)
    }

    /// Get a handle to the blocklist for chaos injection.
    pub fn blocklist(
        &self,
    ) -> std::sync::Arc<tokio::sync::RwLock<std::collections::HashSet<SocketAddr>>> {
        std::sync::Arc::clone(&self.blocklist)
    }

    /// Background task: accept connections and serve each in a task of its
    /// own, for as long as it stays open.
    ///
    /// Two budgets, so a socket that proves nothing can't hold a slot a
    /// node's reports need (#2380). A connection is *pending* from accept
    /// until its first whole frame has arrived (with mTLS, that includes
    /// the handshake that checks its certificate), and takes one of
    /// `MAX_PENDING_CONNECTIONS` slots. With a whole frame in, it waits for
    /// one of `MAX_REPORT_CONNECTIONS` established slots, then gives its
    /// pending slot back, and keeps the established one until it closes.
    /// Each task holds at least one slot for its whole life, so there are
    /// never more than the two budgets together. The accept loop itself
    /// waits only for a pending slot, never for a frame.
    async fn accept_loop(
        listener: TcpListener,
        inbox: Inbox,
        shutdown: CancellationToken,
        acceptor: Option<tokio_rustls::TlsAcceptor>,
        crl: Option<crate::sesame::mtls::CrlHandle>,
        counters: Counters,
    ) {
        let mut connections = tokio::task::JoinSet::new();
        let pending_slots = Arc::new(Semaphore::new(MAX_PENDING_CONNECTIONS));
        let established_slots = Arc::new(Semaphore::new(MAX_REPORT_CONNECTIONS));
        // Pending connections, oldest first.
        let mut pending: VecDeque<PendingConnection> = VecDeque::new();
        'accept: loop {
            // Completed tasks also occupy JoinSet storage until reaped.
            while connections.try_join_next().is_some() {}
            let (stream, peer) = tokio::select! {
                _ = shutdown.cancelled() => break,
                result = listener.accept() => match result {
                    Ok(accepted) => accepted,
                    Err(_) => continue,
                },
            };
            counters.accepted.fetch_add(1, Ordering::SeqCst);
            if inbox.node_gate.is_quiesced() {
                continue;
            }
            pending.retain_mut(PendingConnection::is_pending);
            if source_is_full(peer.ip(), &pending) {
                continue;
            }
            // A slot for the newcomer: a free one, or the oldest pending
            // connection's once it has stalled for PENDING_EVICTION_AGE.
            // Until then the newcomer waits here, and the connections behind
            // it wait in the listen backlog: backpressure, not refusal.
            let pending_slot = loop {
                let eviction_due = pending
                    .front()
                    .map(|oldest| oldest.since + PENDING_EVICTION_AGE);
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break 'accept,
                    permit = Arc::clone(&pending_slots).acquire_owned() => match permit {
                        Ok(permit) => break permit,
                        Err(_) => break 'accept,
                    },
                    _ = sleep_until_due(eviction_due) => {
                        if let Some(oldest) = pending.pop_front() {
                            oldest.evict.cancel();
                            // Wait for it to go, which gives its slot back,
                            // so one newcomer closes one connection, not
                            // every old one at once.
                            let _ = oldest.still_pending.await;
                        }
                        pending.retain_mut(PendingConnection::is_pending);
                    }
                }
            };
            let (entry, slot) =
                PendingConnection::start(peer.ip(), pending_slot, Arc::clone(&established_slots));
            pending.push_back(entry);
            let _ = stream.set_nodelay(true);
            let inbox = inbox.clone();
            let acceptor = acceptor.clone();
            let crl = crl.clone();
            let task_count = TaskCount::start(&counters.tasks);
            let first_frame_by = Instant::now() + REPORT_ACCEPT_DEADLINE;
            connections.spawn(async move {
                let _task_count = task_count;
                match acceptor {
                    Some(acceptor) => {
                        let handshake = tokio::time::timeout_at(first_frame_by, async {
                            tokio::select! {
                                biased;
                                _ = slot.evict.cancelled() => None,
                                handshake = acceptor.accept(stream) => handshake.ok(),
                            }
                        })
                        .await;
                        let Ok(Some(tls)) = handshake else { return };
                        let peer_id = peer_node_id_from_tls(&tls);
                        let admitted =
                            move |tls: &TlsServerStream| still_admitted(tls, crl.as_ref());
                        Self::serve_connection(
                            tls,
                            peer,
                            peer_id,
                            inbox,
                            slot,
                            first_frame_by,
                            admitted,
                        )
                        .await;
                    }
                    None => {
                        Self::serve_connection(
                            stream,
                            peer,
                            None,
                            inbox,
                            slot,
                            first_frame_by,
                            |_| true,
                        )
                        .await;
                    }
                }
            });
        }
        connections.abort_all();
        while connections.join_next().await.is_some() {}
    }

    /// Serve one connection's frames until it should close (#2605).
    ///
    /// The first frame arrives while the connection is pending: it can be
    /// evicted, and it has until `first_frame_by`, which also covers the
    /// wait for an established slot, the queue and the acknowledgement.
    /// After that, each frame's length must start arriving within
    /// `SERVER_IDLE_TIMEOUT`, and the rest of the frame, its place in the
    /// queue and its acknowledgement take at most `REPORT_ACCEPT_DEADLINE`.
    /// The connection closes when the peer closes it, misses either
    /// deadline, sends a frame this side refuses, is no longer `admitted`
    /// (its certificate was revoked or has expired), the node is quiesced,
    /// or it has been open for `SERVER_CONNECTION_MAX_AGE`.
    ///
    /// `admitted` is a closure: `F: Fn(&S) -> bool` means any function or
    /// closure that borrows the stream and returns a `bool`. The TLS path
    /// passes one that reads the peer's certificates out of the TLS session;
    /// the plain path passes `|_| true`.
    async fn serve_connection<S, F>(
        mut stream: S,
        peer: SocketAddr,
        peer_node_id: Option<NodeId>,
        inbox: Inbox,
        slot: PendingSlot,
        first_frame_by: Instant,
        admitted: F,
    ) where
        S: AsyncRead + AsyncWrite + Unpin,
        F: Fn(&S) -> bool,
    {
        let first = tokio::time::timeout_at(first_frame_by, async {
            let frame = tokio::select! {
                biased;
                _ = slot.evict.cancelled() => return None,
                frame = read_frame(&mut stream, &inbox.frame_bytes) => frame?,
            };
            let established = slot.into_established().await?;
            if !admitted(&stream) {
                return None;
            }
            admit_frame(&mut stream, peer, &peer_node_id, &inbox, frame)
                .await
                .then_some(established)
        })
        .await;
        // Held until the connection closes.
        let Ok(Some(_established)) = first else {
            return;
        };

        let opened = Instant::now();
        while opened.elapsed() < SERVER_CONNECTION_MAX_AGE {
            let Ok(Some(length)) =
                tokio::time::timeout(SERVER_IDLE_TIMEOUT, read_frame_length(&mut stream)).await
            else {
                return;
            };
            let served = tokio::time::timeout(REPORT_ACCEPT_DEADLINE, async {
                let frame = read_frame_body(&mut stream, length, &inbox.frame_bytes).await?;
                if !admitted(&stream) {
                    return None;
                }
                admit_frame(&mut stream, peer, &peer_node_id, &inbox, frame)
                    .await
                    .then_some(())
            })
            .await;
            if !matches!(served, Ok(Some(()))) {
                return;
            }
        }
    }
}

impl ReportingTransport for TcpReportingTransport {
    async fn send(
        &self,
        target: SocketAddr,
        message: &ReportingMessage,
    ) -> Result<(), ReportingError> {
        if self.blocklist.read().await.contains(&target) {
            return Err(ReportingError::SendFailed {
                reason: "reporting target is partitioned".into(),
            });
        }
        self.sender.send(target, message).await
    }

    async fn recv(&self) -> Option<InboundReport> {
        let mut rx = self.inbound_rx.lock().await;
        loop {
            let report = rx.recv().await?;
            if !self.node_gate.is_quiesced() {
                return Some(report);
            }
        }
    }
}

/// The listener's counters, shared with the transport that reports them.
struct Counters {
    tasks: Arc<AtomicUsize>,
    accepted: Arc<AtomicUsize>,
}

/// An mTLS connection as the listener holds it.
type TlsServerStream = tokio_rustls::server::TlsStream<TcpStream>;

/// Whether the certificate an mTLS peer presented at its handshake would
/// still be admitted now: nothing in its chain revoked or retired, and its
/// leaf not expired. A handshake checks once; a connection that carries
/// many reports checks again before each, so a revocation or an expiry
/// stops the next report, as it did when every report had a handshake of
/// its own.
fn still_admitted(tls: &TlsServerStream, crl: Option<&crate::sesame::mtls::CrlHandle>) -> bool {
    let Some(chain) = tls.get_ref().1.peer_certificates() else {
        return false;
    };
    let Some(leaf) = chain.first() else {
        return false;
    };
    crate::sesame::cert::check_validity(leaf.as_ref()).is_ok()
        && crl.is_none_or(|crl| crl.admits(chain))
}

/// Queue one frame's report for the aggregator and acknowledge it. Returns
/// whether the connection may carry another frame: `false` when the frame
/// is refused, the node is quiesced, or the queue or the acknowledgement
/// fails.
///
/// Waiting for room in the queue is bounded by the caller's deadline; a
/// report that never fits is never acknowledged, so its sender knows.
async fn admit_frame<S: AsyncWrite + Unpin>(
    stream: &mut S,
    peer: SocketAddr,
    peer_node_id: &Option<NodeId>,
    inbox: &Inbox,
    frame: Frame,
) -> bool {
    if inbox.node_gate.is_quiesced() {
        return false;
    }
    let Ok(message) = decode_report(&frame.payload) else {
        return false;
    };
    if inbox
        .tx
        .send((peer, peer_node_id.clone(), message))
        .await
        .is_err()
    {
        return false;
    }
    // Admission is volatile, not a durable processing receipt. A lost ACK
    // can cause a retry; snapshots and owned rollups are idempotent.
    stream.write_all(&[ADMITTED]).await.is_ok() && stream.flush().await.is_ok()
}

/// Read a frame's 4-byte big-endian length. `None` when the peer closes
/// early or claims more than `MAX_REPORT_SIZE`.
async fn read_frame_length<S: AsyncRead + Unpin>(stream: &mut S) -> Option<usize> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await.ok()?;
    let len = u32::from_be_bytes(len_buf) as usize;
    (len <= MAX_REPORT_SIZE).then_some(len)
}

/// Read a frame's `len` payload bytes, once the listener's frame-byte
/// budget has room for them: the length is checked and the budget taken
/// before anything is allocated.
async fn read_frame_body<S: AsyncRead + Unpin>(
    stream: &mut S,
    len: usize,
    frame_bytes: &Arc<Semaphore>,
) -> Option<Frame> {
    // `len` is at most MAX_REPORT_SIZE, which fits a u32 and the budget.
    let permits = u32::try_from(len).ok()?;
    let bytes = Arc::clone(frame_bytes)
        .acquire_many_owned(permits)
        .await
        .ok()?;
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).await.ok()?;
    Some(Frame {
        payload,
        _bytes: bytes,
    })
}

/// Read one whole frame: its length, then its payload.
async fn read_frame<S: AsyncRead + Unpin>(
    stream: &mut S,
    frame_bytes: &Arc<Semaphore>,
) -> Option<Frame> {
    let len = read_frame_length(stream).await?;
    read_frame_body(stream, len, frame_bytes).await
}

/// Extract the peer's node id from its verified TLS client certificate.
///
/// The accept path only reaches here after the client verifier accepted the
/// chain, so the leaf certificate is trusted; we read the node SPIFFE id from
/// its URI SAN. Returns `None` if the peer presented no certificate or none
/// carrying a node identity (in which case the aggregator applies no binding).
fn peer_node_id_from_tls(
    tls: &tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
) -> Option<NodeId> {
    let (_, connection) = tls.get_ref();
    let leaf = connection.peer_certificates()?.first()?;
    let uris = crate::sesame::cert::subject_uri_sans(leaf.as_ref()).ok()?;
    uris.iter()
        .find_map(|uri| crate::sesame::ca::node_id_from_spiffe_uri(uri))
        .map(NodeId::new)
}

/// The accept loop's record of one pending connection.
struct PendingConnection {
    source: IpAddr,
    since: Instant,
    /// Cancelled to close the connection while it is still pending.
    evict: tokio_util::sync::CancellationToken,
    /// Its sender lives in the connection's `PendingSlot` and is dropped,
    /// never sent on, once the connection stops being pending. A oneshot
    /// used only for its drop is a cheap one-way "done" flag.
    still_pending: tokio::sync::oneshot::Receiver<()>,
}

/// What a connection task holds while it is pending.
struct PendingSlot {
    evict: tokio_util::sync::CancellationToken,
    still_pending: tokio::sync::oneshot::Sender<()>,
    pending_slot: OwnedSemaphorePermit,
    established_slots: Arc<Semaphore>,
}

impl PendingConnection {
    /// Record a newly accepted connection, and hand its task the other half.
    fn start(
        source: IpAddr,
        pending_slot: OwnedSemaphorePermit,
        established_slots: Arc<Semaphore>,
    ) -> (Self, PendingSlot) {
        let evict = tokio_util::sync::CancellationToken::new();
        let (still_pending_tx, still_pending_rx) = tokio::sync::oneshot::channel();
        (
            Self {
                source,
                since: Instant::now(),
                evict: evict.clone(),
                still_pending: still_pending_rx,
            },
            PendingSlot {
                evict,
                still_pending: still_pending_tx,
                pending_slot,
                established_slots,
            },
        )
    }

    /// Whether the connection is still handshaking or reading its frame.
    fn is_pending(&mut self) -> bool {
        matches!(
            self.still_pending.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        )
    }
}

impl PendingSlot {
    /// Leave the pending budget for the established one, and keep the
    /// established slot for as long as the connection stays open. The
    /// pending slot is given back only once the established slot is held,
    /// so the number of tasks stays bounded while they wait. `self` is
    /// taken by value: the slot can't be used again afterwards, and the
    /// compiler checks that.
    async fn into_established(self) -> Option<OwnedSemaphorePermit> {
        let PendingSlot {
            still_pending,
            pending_slot,
            established_slots,
            ..
        } = self;
        drop(still_pending);
        let established = established_slots.acquire_owned().await.ok()?;
        drop(pending_slot);
        Some(established)
    }
}

/// Whether `source` already holds its share of the pending budget.
fn source_is_full(source: IpAddr, pending: &VecDeque<PendingConnection>) -> bool {
    let source = source.to_canonical();
    !source.is_loopback()
        && pending
            .iter()
            .filter(|connection| connection.source.to_canonical() == source)
            .count()
            >= MAX_PENDING_PER_SOURCE
}

/// Sleep until `due`; with nothing due, never wake.
async fn sleep_until_due(due: Option<Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(due).await,
        None => std::future::pending().await,
    }
}

/// Counts a connection task for as long as it lives, dropped or aborted.
struct TaskCount(Arc<AtomicUsize>);

impl TaskCount {
    fn start(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(count))
    }
}

impl Drop for TaskCount {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn report_header() -> [u8; 12] {
    let mut header = [0; 12];
    header[..4].copy_from_slice(b"RBRP");
    header[4..8].copy_from_slice(&crate::compatibility::CURRENT.protocol.to_be_bytes());
    header[8..].copy_from_slice(&crate::compatibility::CURRENT.state.to_be_bytes());
    header
}

fn check_event_admission(message: &ReportingMessage) -> Result<(), String> {
    let too_many = match message {
        ReportingMessage::Report(report) => report.event_log.len() > MAX_EVENTS_PER_REPORT,
        _ => false,
    };
    if too_many {
        return Err(format!(
            "report exceeds the {MAX_EVENTS_PER_REPORT}-event admission limit; no events admitted"
        ));
    }
    Ok(())
}

/// The size of `message`'s frame, header included, or `ReportTooLarge`
/// when it is over [`MAX_REPORT_SIZE`]. The size pass traverses borrowed
/// data without allocating an encoded copy.
pub(crate) fn checked_frame_size(message: &ReportingMessage) -> Result<usize, ReportingError> {
    let body_size = postcard::experimental::serialized_size(message)
        .map_err(|error| ReportingError::Serialisation(error.to_string()))?;
    let size = body_size.saturating_add(report_header().len());
    if size > MAX_REPORT_SIZE {
        return Err(ReportingError::ReportTooLarge {
            size,
            max: MAX_REPORT_SIZE,
        });
    }
    Ok(size)
}

fn encode_report(message: &ReportingMessage) -> Result<Vec<u8>, ReportingError> {
    check_event_admission(message).map_err(|reason| ReportingError::SendFailed { reason })?;
    let size = checked_frame_size(message)?;
    let mut bytes = Vec::with_capacity(size);
    bytes.extend(report_header());
    postcard::to_extend(message, bytes)
        .map_err(|error| ReportingError::Serialisation(error.to_string()))
}

fn decode_report(payload: &[u8]) -> Result<ReportingMessage, ReportingError> {
    // The receiver never reads a longer frame, but the decoder doesn't lean
    // on that: no sender may produce one, so it isn't decoded.
    if payload.len() > MAX_REPORT_SIZE {
        return Err(ReportingError::ReportTooLarge {
            size: payload.len(),
            max: MAX_REPORT_SIZE,
        });
    }
    let body = payload
        .strip_prefix(&report_header())
        .ok_or_else(|| ReportingError::Deserialisation("incompatible reporting formats".into()))?;
    // postcard reads only the slice it's given and checks each length prefix
    // against the bytes left, so a hostile prefix is a decode error rather
    // than an allocation. `take_from_bytes` returns what the message didn't
    // use, and a frame holds exactly one message, so anything left over is
    // refused.
    let (message, rest) = postcard::take_from_bytes::<ReportingMessage>(body)
        .map_err(|error| ReportingError::Deserialisation(error.to_string()))?;
    if !rest.is_empty() {
        return Err(ReportingError::Deserialisation(format!(
            "{} trailing bytes after the report",
            rest.len()
        )));
    }
    check_event_admission(&message).map_err(ReportingError::Deserialisation)?;
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::NodeId;
    use crate::reporting::types::{ResourceUsage, StateReport};
    use std::time::{Duration, SystemTime};

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    /// What a connection task shares with the listener, around `tx`.
    fn inbox(tx: mpsc::Sender<InboundReport>) -> Inbox {
        Inbox {
            tx,
            frame_bytes: Arc::new(Semaphore::new(MAX_FRAME_BYTES_IN_FLIGHT)),
            node_gate: Default::default(),
        }
    }

    /// Serve a plaintext connection as the listener would, without one.
    async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
        stream: S,
        tx: mpsc::Sender<InboundReport>,
        slot: PendingSlot,
    ) {
        TcpReportingTransport::serve_connection(
            stream,
            addr(1),
            None,
            inbox(tx),
            slot,
            Instant::now() + REPORT_ACCEPT_DEADLINE,
            |_| true,
        )
        .await
    }

    /// A pending slot for driving `serve_connection` without a listener.
    fn slot() -> PendingSlot {
        let pending = Arc::new(tokio::sync::Semaphore::new(1))
            .try_acquire_owned()
            .unwrap();
        let reports = Arc::new(tokio::sync::Semaphore::new(1));
        PendingConnection::start(addr(0).ip(), pending, reports).1
    }

    fn pending_from(source: IpAddr) -> PendingConnection {
        let permit = Arc::new(tokio::sync::Semaphore::new(1))
            .try_acquire_owned()
            .unwrap();
        let (connection, slot) =
            PendingConnection::start(source, permit, Arc::new(tokio::sync::Semaphore::new(1)));
        // Keep the task's half alive, so the connection stays pending.
        std::mem::forget(slot);
        connection
    }

    /// A fixed timestamp, so a message's encoded size depends only on its
    /// name: postcard writes the seconds and nanoseconds as varints.
    fn sample_msg(name: &str) -> ReportingMessage {
        ReportingMessage::Report(StateReport {
            has_buildah: false,
            node_id: NodeId::new(name),
            timestamp: SystemTime::UNIX_EPOCH + Duration::new(1_800_000_000, 500_000_000),
            running_apps: vec![],
            cached_specs: vec![],
            rollouts: Vec::new(),
            resource_usage: ResourceUsage::default(),
            event_log: vec![],
            job_reservations: Default::default(),
            capacity_refusals: Vec::new(),
        })
    }

    #[tokio::test]
    async fn oversized_events_and_metrics_refuse_without_partial_delivery() {
        use crate::mayo::rollup::{NodeRollup, RollupAggregate, RollupEntry};
        use crate::reporting::{EventKind, NodeEvent};
        let shutdown = tokio_util::sync::CancellationToken::new();
        let receiver = TcpReportingTransport::bind(addr(0), shutdown.clone())
            .await
            .unwrap();
        let sender = TcpReportingSender::new(None, Default::default());
        let ReportingMessage::Report(mut events) = sample_msg("worker") else {
            unreachable!()
        };
        events.event_log.push(NodeEvent {
            timestamp: SystemTime::now(),
            kind: EventKind::ContainerStart,
            detail: "e".repeat(MAX_REPORT_SIZE),
        });
        let metrics = ReportingMessage::MetricsRollup(NodeRollup {
            node_id: NodeId::new("worker"),
            timestamp: 60,
            part: 0,
            entries: vec![RollupEntry {
                metric_name: "m".repeat(MAX_REPORT_SIZE),
                labels: Default::default(),
                aggregate: RollupAggregate {
                    min: 1.0,
                    max: 1.0,
                    sum: 1.0,
                    count: 1,
                },
            }],
        });
        for message in [ReportingMessage::Report(events.clone()), metrics] {
            assert!(matches!(
                sender.send(receiver.local_addr(), &message).await,
                Err(ReportingError::ReportTooLarge { .. })
            ));
        }
        events.event_log[0].detail = "small".into();
        events.event_log = vec![events.event_log[0].clone(); 101];
        assert!(
            sender
                .send(receiver.local_addr(), &ReportingMessage::Report(events))
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), receiver.recv())
                .await
                .is_err()
        );
        shutdown.cancel();
    }

    #[tokio::test]
    async fn exact_byte_limit_is_admitted_and_one_extra_byte_is_refused() {
        let shutdown = tokio_util::sync::CancellationToken::new();
        let receiver = TcpReportingTransport::bind(addr(0), shutdown.clone())
            .await
            .unwrap();
        let sender = TcpReportingSender::new(None, Default::default());
        // postcard writes the name's length as a varint, so a longer name
        // costs a byte or two more than its characters: shrink it until the
        // frame lands on the limit exactly.
        let frame_size = |name: &str| encode_report(&sample_msg(name)).map(|frame| frame.len());
        let mut name = "w".repeat(MAX_REPORT_SIZE);
        while frame_size(&name).is_err() {
            name.pop();
        }
        assert_eq!(frame_size(&name).unwrap(), MAX_REPORT_SIZE);
        sender
            .send(receiver.local_addr(), &sample_msg(&name))
            .await
            .unwrap();
        let (_, _, received) = receiver.recv().await.unwrap();
        let ReportingMessage::Report(report) = received else {
            panic!("missing report")
        };
        assert_eq!(report.node_id, NodeId::new(&name));
        assert!(matches!(
            sender
                .send(receiver.local_addr(), &sample_msg(&(name + "x")))
                .await,
            Err(ReportingError::ReportTooLarge { .. })
        ));
        shutdown.cancel();
    }

    #[tokio::test]
    async fn connections_past_the_limit_wait_for_a_slot_instead_of_being_refused() {
        use tokio::io::AsyncWriteExt;
        let shutdown = tokio_util::sync::CancellationToken::new();
        let receiver = TcpReportingTransport::bind(addr(0), shutdown.clone())
            .await
            .unwrap();
        // Slow peers hold every pending slot: half a length prefix, then
        // nothing yet. They are younger than PENDING_EVICTION_AGE, so none
        // is closed to make room.
        let mut stalled = Vec::new();
        for _ in 0..MAX_PENDING_CONNECTIONS {
            let mut client = tokio::net::TcpStream::connect(receiver.local_addr())
                .await
                .unwrap();
            client.write_all(&[0, 0]).await.unwrap();
            stalled.push(client);
        }
        // One more report waits rather than spawning a task or being refused.
        let target = receiver.local_addr();
        let waiting = tokio::spawn(async move {
            TcpReportingSender::new(None, Default::default())
                .send(target, &sample_msg("waiting"))
                .await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(300), receiver.recv())
                .await
                .is_err(),
            "a report was read past the connection limit"
        );
        // A slot frees up, and the waiting report is admitted.
        drop(stalled.pop());
        let (_, _, message) = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("the waiting report was never read")
            .unwrap();
        let ReportingMessage::Report(report) = message else {
            panic!("expected a report")
        };
        assert_eq!(report.node_id, NodeId::new("waiting"));
        waiting.await.unwrap().unwrap();
        shutdown.cancel();
    }

    #[tokio::test]
    async fn stalled_connections_do_not_stop_a_complete_report_being_admitted() {
        // #2380: sockets that connect and send nothing must not hold the
        // listener's report budget. More of them than there are slots, so a
        // budget spent at accept time can't hide behind a short queue.
        let shutdown = tokio_util::sync::CancellationToken::new();
        let receiver = TcpReportingTransport::bind(addr(0), shutdown.clone())
            .await
            .unwrap();
        let mut idle = Vec::new();
        for _ in 0..MAX_PENDING_CONNECTIONS + 32 {
            idle.push(
                tokio::net::TcpStream::connect(receiver.local_addr())
                    .await
                    .unwrap(),
            );
        }
        let sender = TcpReportingSender::new(None, Default::default());
        let sent = tokio::time::timeout(
            Duration::from_secs(5),
            sender.send(receiver.local_addr(), &sample_msg("worker")),
        )
        .await;
        assert!(
            matches!(sent, Ok(Ok(()))),
            "idle sockets kept a whole report out: {sent:?}"
        );
        let (_, _, message) = receiver.recv().await.unwrap();
        let ReportingMessage::Report(report) = message else {
            panic!("expected a report")
        };
        assert_eq!(report.node_id, NodeId::new("worker"));
        drop(idle);
        shutdown.cancel();
    }

    #[tokio::test]
    async fn stalled_connections_cannot_create_unbounded_receiver_tasks() {
        // Idle sockets well past the pending budget, held while the listener
        // closes the oldest to make room for the newest: the tasks never
        // outnumber the pending budget, because none of them delivers a
        // frame. Reports being admitted add at most MAX_REPORT_CONNECTIONS.
        let shutdown = tokio_util::sync::CancellationToken::new();
        let receiver = TcpReportingTransport::bind(addr(0), shutdown.clone())
            .await
            .unwrap();
        let mut idle = Vec::new();
        for _ in 0..MAX_PENDING_CONNECTIONS + 40 {
            idle.push(
                tokio::net::TcpStream::connect(receiver.local_addr())
                    .await
                    .unwrap(),
            );
        }
        let mut most = 0;
        for _ in 0..25 {
            most = most.max(receiver.connection_tasks());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(most > 0, "the listener never accepted a connection");
        assert!(
            most <= MAX_PENDING_CONNECTIONS,
            "{most} connection tasks for idle sockets"
        );
        drop(idle);
        shutdown.cancel();
    }

    #[test]
    fn one_source_address_holds_at_most_its_share_of_pending_slots() {
        let remote: IpAddr = "10.0.1.7".parse().unwrap();
        let other: IpAddr = "10.0.1.8".parse().unwrap();
        let mut pending: VecDeque<PendingConnection> = VecDeque::new();
        for _ in 0..MAX_PENDING_PER_SOURCE - 1 {
            pending.push_back(pending_from(remote));
        }
        assert!(!source_is_full(remote, &pending));
        pending.push_back(pending_from(remote));
        assert!(source_is_full(remote, &pending));
        // The same address written as IPv4-mapped IPv6 is the same source.
        let mapped: IpAddr = "::ffff:10.0.1.7".parse().unwrap();
        assert!(source_is_full(mapped, &pending));
        assert!(!source_is_full(other, &pending));
        // Loopback is exempt: the hollow-node harness puts every node there.
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        for _ in 0..MAX_PENDING_PER_SOURCE * 2 {
            pending.push_back(pending_from(loopback));
        }
        assert!(!source_is_full(loopback, &pending));
    }

    #[tokio::test]
    async fn a_connection_stops_being_pending_once_its_frame_is_in() {
        use tokio::io::AsyncWriteExt;
        let frame = encode_report(&sample_msg("worker")).unwrap();
        let (mut client, server) = tokio::io::duplex(frame.len() + 8);
        let permit = Arc::new(tokio::sync::Semaphore::new(1))
            .try_acquire_owned()
            .unwrap();
        let (mut connection, slot) = PendingConnection::start(
            addr(1).ip(),
            permit,
            Arc::new(tokio::sync::Semaphore::new(1)),
        );
        let (tx, mut rx) = mpsc::channel(1);
        let handle = tokio::spawn(serve(server, tx, slot));
        assert!(connection.is_pending());
        client
            .write_all(&(frame.len() as u32).to_be_bytes())
            .await
            .unwrap();
        client.write_all(&frame).await.unwrap();
        assert!(rx.recv().await.is_some());
        assert!(!connection.is_pending());
        // Evicting it now does nothing: it has proved itself.
        connection.evict.cancel();
        drop(client);
        let _ = handle.await;
    }

    #[tokio::test]
    async fn full_receiver_holds_the_sender_until_there_is_room() {
        let shutdown = tokio_util::sync::CancellationToken::new();
        let receiver = TcpReportingTransport::bind(addr(0), shutdown.clone())
            .await
            .unwrap();
        let sender = TcpReportingSender::new(None, Default::default());
        for _ in 0..MAX_QUEUED_REPORTS {
            sender
                .send(receiver.local_addr(), &sample_msg("worker"))
                .await
                .unwrap();
        }
        // The queue is full: the next report isn't acknowledged yet...
        let target = receiver.local_addr();
        let mut overflow = tokio::spawn(async move {
            TcpReportingSender::new(None, Default::default())
                .send(target, &sample_msg("overflow"))
                .await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut overflow)
                .await
                .is_err(),
            "a report was acknowledged while the queue was full"
        );
        // ...and is admitted once the aggregator takes one.
        assert!(receiver.recv().await.is_some());
        tokio::time::timeout(Duration::from_secs(5), overflow)
            .await
            .expect("the held report was never admitted")
            .unwrap()
            .unwrap();
        shutdown.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn a_report_that_never_finds_room_is_not_acknowledged() {
        // The receiving half of the accept path: a queue nobody drains.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (tx, _rx) = mpsc::channel(1);
        tx.try_send((addr(1), None, sample_msg("filler"))).unwrap();
        let frame = encode_report(&sample_msg("worker")).unwrap();
        let (mut client, server) = tokio::io::duplex(frame.len() + 8);
        client
            .write_all(&(frame.len() as u32).to_be_bytes())
            .await
            .unwrap();
        client.write_all(&frame).await.unwrap();
        let _ = tokio::time::timeout(REPORT_ACCEPT_DEADLINE, serve(server, tx, slot())).await;
        let mut ack = [0];
        assert!(
            !matches!(client.read(&mut ack).await, Ok(1)),
            "a report that was never queued was acknowledged"
        );
    }

    #[tokio::test]
    async fn completed_write_without_admission_ack_is_a_failure() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind(addr(0)).await.unwrap();
        let target = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let length = stream.read_u32().await.unwrap();
            let mut payload = vec![0; length as usize];
            stream.read_exact(&mut payload).await.unwrap();
            // Simulate a receiver dying before admitting the message.
        });
        let sender = TcpReportingSender::new(None, Default::default());
        assert!(sender.send(target, &sample_msg("worker")).await.is_err());
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_closes_stalled_reporting_connections() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let shutdown = tokio_util::sync::CancellationToken::new();
        let receiver = TcpReportingTransport::bind(addr(0), shutdown.clone())
            .await
            .unwrap();
        let mut client = tokio::net::TcpStream::connect(receiver.local_addr())
            .await
            .unwrap();
        client.write_all(&[0, 0]).await.unwrap();
        tokio::task::yield_now().await;
        shutdown.cancel();
        let mut byte = [0];
        let result = tokio::time::timeout(Duration::from_secs(1), client.read(&mut byte)).await;
        assert!(
            matches!(result, Ok(Ok(0)) | Ok(Err(_))),
            "stalled peer survived shutdown: {result:?}"
        );
    }

    #[test]
    fn reporting_rejects_either_format_mismatch_and_oversized_collection_claims() {
        let valid = encode_report(&sample_msg("current")).unwrap();
        assert!(decode_report(&valid).is_ok());
        for offset in [7, 11] {
            let mut wrong = valid.clone();
            wrong[offset] = 99;
            assert!(decode_report(&wrong).is_err());
        }
        // The Report variant and `has_buildah`, then a node-id length that
        // claims 2^64 - 1 bytes: a decode error, not an allocation.
        let unnamed = encode_report(&sample_msg("")).unwrap();
        let mut malicious = unnamed[..report_header().len() + 2].to_vec();
        malicious.extend([0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01]);
        assert!(decode_report(&malicious).is_err());
    }

    #[test]
    fn every_reporting_message_round_trips_through_a_frame() {
        use crate::mayo::rollup::{NodeRollup, RollupAggregate, RollupEntry};
        let rollup = ReportingMessage::MetricsRollup(NodeRollup {
            node_id: NodeId::new("worker"),
            timestamp: 60,
            part: 0,
            entries: vec![RollupEntry {
                metric_name: "cpu".into(),
                labels: [("app".to_string(), "web".to_string())].into(),
                aggregate: RollupAggregate {
                    min: 0.5,
                    max: 9.5,
                    sum: 20.0,
                    count: 4,
                },
            }],
        });
        for message in [sample_msg("worker"), rollup] {
            let decoded = decode_report(&encode_report(&message).unwrap()).unwrap();
            assert_eq!(
                serde_json::to_value(&decoded).unwrap(),
                serde_json::to_value(&message).unwrap()
            );
        }
    }

    #[test]
    fn a_frame_with_trailing_bytes_is_refused() {
        let mut frame = encode_report(&sample_msg("worker")).unwrap();
        assert!(decode_report(&frame).is_ok());
        frame.push(0);
        assert!(decode_report(&frame).is_err());
    }

    #[test]
    fn a_frame_over_the_size_limit_is_refused_before_decoding() {
        let mut frame = encode_report(&sample_msg("worker")).unwrap();
        frame.resize(MAX_REPORT_SIZE + 1, 0);
        assert!(matches!(
            decode_report(&frame),
            Err(ReportingError::ReportTooLarge { .. })
        ));
    }

    /// A bincode frame from the generation before postcard: its header names
    /// protocol 52 and state 69, so it's refused before the body is read.
    #[test]
    fn a_bincode_frame_from_the_previous_generation_is_refused() {
        let mut old = b"RBRP".to_vec();
        old.extend(52u32.to_be_bytes());
        old.extend(69u32.to_be_bytes());
        old.extend(0u32.to_le_bytes()); // Report
        old.push(0); // has_buildah
        old.extend(1u64.to_le_bytes()); // node-id length
        old.push(b'w');
        assert!(decode_report(&old).is_err());
    }

    #[tokio::test]
    async fn unversioned_reporting_frame_never_reaches_the_inbox() {
        let payload = postcard::to_stdvec(&sample_msg("unversioned")).unwrap();
        let mut frame = (payload.len() as u32).to_be_bytes().to_vec();
        frame.extend(payload);
        let (tx, mut rx) = mpsc::channel(1);
        use tokio::io::AsyncWriteExt;
        let (mut client, server) = tokio::io::duplex(frame.len());
        client.write_all(&frame).await.unwrap();
        serve(server, tx, slot()).await;
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn a_connection_never_completes_on_a_stalled_half_frame() {
        // CP11: a peer that sends a partial length prefix then stalls would
        // hold its connection task open forever. Under a short timeout (standing
        // in for REPORT_ACCEPT_DEADLINE) it is abandoned instead.
        use tokio::io::AsyncWriteExt;

        let (mut client, server) = tokio::io::duplex(64);
        client.write_all(&[0u8, 0u8]).await.unwrap();

        let (tx, _rx) = mpsc::channel(4);
        let result =
            tokio::time::timeout(Duration::from_millis(200), serve(server, tx, slot())).await;
        assert!(
            result.is_err(),
            "a stalled half-frame must be cut off by the deadline, not return"
        );
    }

    // -- One connection per worker (#2605) ----------------------------------

    /// Receive one report and return its node id.
    async fn next_node(receiver: &TcpReportingTransport) -> NodeId {
        let (_, _, message) = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("no report arrived")
            .unwrap();
        let ReportingMessage::Report(report) = message else {
            panic!("expected a report")
        };
        report.node_id
    }

    #[tokio::test]
    async fn reports_from_one_worker_reuse_one_connection() {
        let shutdown = tokio_util::sync::CancellationToken::new();
        let receiver = TcpReportingTransport::bind(addr(0), shutdown.clone())
            .await
            .unwrap();
        let sender = TcpReportingSender::new(None, Default::default());
        for index in 0..5 {
            sender
                .send(receiver.local_addr(), &sample_msg(&format!("w{index}")))
                .await
                .unwrap();
            assert_eq!(next_node(&receiver).await, NodeId::new(format!("w{index}")));
        }
        assert_eq!(
            receiver.connections_accepted(),
            1,
            "five reports from one worker should share one connection"
        );
        shutdown.cancel();
    }

    #[tokio::test]
    async fn a_broken_connection_reconnects_and_the_next_report_gets_through() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // A leader that acknowledges one report on its first connection and
        // then closes it, as a restart or its idle limit would, then serves
        // everything that follows on its second connection.
        let listener = tokio::net::TcpListener::bind(addr(0)).await.unwrap();
        let target = listener.local_addr().unwrap();
        let leader = tokio::spawn(async move {
            let mut frames_per_connection = Vec::new();
            for limit in [1, usize::MAX] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut frames = 0;
                while frames < limit {
                    let Ok(length) = stream.read_u32().await else {
                        break;
                    };
                    let mut payload = vec![0; length as usize];
                    stream.read_exact(&mut payload).await.unwrap();
                    stream.write_all(&[ADMITTED]).await.unwrap();
                    frames += 1;
                }
                frames_per_connection.push(frames);
            }
            frames_per_connection
        });
        let sender = TcpReportingSender::new(None, Default::default());
        for name in ["first", "second", "third"] {
            sender.send(target, &sample_msg(name)).await.unwrap();
        }
        // Closing the sender closes its connection, which ends the leader.
        drop(sender);
        let frames = tokio::time::timeout(Duration::from_secs(5), leader)
            .await
            .expect("the leader never saw the connection close")
            .unwrap();
        assert_eq!(
            frames,
            vec![1, 2],
            "the reports after the break should share one new connection"
        );
    }

    #[tokio::test]
    async fn a_leader_change_moves_the_connection() {
        let shutdown = tokio_util::sync::CancellationToken::new();
        let old_leader = TcpReportingTransport::bind(addr(0), shutdown.clone())
            .await
            .unwrap();
        let new_leader = TcpReportingTransport::bind(addr(0), shutdown.clone())
            .await
            .unwrap();
        let sender = TcpReportingSender::new(None, Default::default());
        for _ in 0..2 {
            sender
                .send(old_leader.local_addr(), &sample_msg("worker"))
                .await
                .unwrap();
            next_node(&old_leader).await;
        }
        for _ in 0..2 {
            sender
                .send(new_leader.local_addr(), &sample_msg("worker"))
                .await
                .unwrap();
            next_node(&new_leader).await;
        }
        assert_eq!(old_leader.connections_accepted(), 1);
        assert_eq!(new_leader.connections_accepted(), 1);
        // The old leader's connection is closed, not left open beside the
        // new one.
        let closed = tokio::time::timeout(Duration::from_secs(5), async {
            while old_leader.connection_tasks() > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(closed.is_ok(), "the old leader still holds the connection");
        assert_eq!(new_leader.connection_tasks(), 1);
        shutdown.cancel();
    }

    #[tokio::test]
    async fn a_stalled_sender_does_not_block_other_workers_reports() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let shutdown = tokio_util::sync::CancellationToken::new();
        let receiver = TcpReportingTransport::bind(addr(0), shutdown.clone())
            .await
            .unwrap();
        // More stalled workers than the pending budget: each delivers one
        // report on its connection, then sends half of the next one's
        // length and stops.
        let frame = encode_report(&sample_msg("stalled")).unwrap();
        let mut stalled = Vec::new();
        for _ in 0..MAX_PENDING_CONNECTIONS + 16 {
            let mut client = tokio::net::TcpStream::connect(receiver.local_addr())
                .await
                .unwrap();
            client
                .write_all(&(frame.len() as u32).to_be_bytes())
                .await
                .unwrap();
            client.write_all(&frame).await.unwrap();
            assert_eq!(client.read_u8().await.unwrap(), ADMITTED);
            next_node(&receiver).await;
            client.write_all(&[0, 0]).await.unwrap();
            stalled.push(client);
        }
        // Another worker's reports go straight through.
        let sender = TcpReportingSender::new(None, Default::default());
        for _ in 0..3 {
            tokio::time::timeout(
                Duration::from_secs(1),
                sender.send(receiver.local_addr(), &sample_msg("busy")),
            )
            .await
            .expect("a stalled worker held up another's report")
            .unwrap();
            assert_eq!(next_node(&receiver).await, NodeId::new("busy"));
        }
        // And a stalled worker that resumes is served on the same connection.
        let mut resumed = stalled.pop().unwrap();
        let length = (frame.len() as u32).to_be_bytes();
        resumed.write_all(&length[2..]).await.unwrap();
        resumed.write_all(&frame).await.unwrap();
        assert_eq!(resumed.read_u8().await.unwrap(), ADMITTED);
        assert_eq!(next_node(&receiver).await, NodeId::new("stalled"));
        shutdown.cancel();
    }

    #[tokio::test]
    async fn an_unreachable_leader_is_redialled_only_after_a_backoff() {
        // A port with nothing listening refuses at once. Leased, because the
        // receiver binds it later: a port from `bind(0)` is released at once,
        // and can be another process's by then (#3030).
        let target = addr(crate::testkit::ports::reserve_port_block(1).unwrap());
        let sender = TcpReportingSender::new(None, Default::default());
        assert!(sender.send(target, &sample_msg("w")).await.is_err());
        // The next report, straight after, doesn't dial again.
        let error = sender.send(target, &sample_msg("w")).await.unwrap_err();
        assert!(
            error.to_string().contains("reconnecting"),
            "a second dial went out inside the backoff: {error}"
        );
        // Once the leader is back and the backoff has passed, it goes through.
        let shutdown = tokio_util::sync::CancellationToken::new();
        let receiver = TcpReportingTransport::bind(target, shutdown.clone())
            .await
            .unwrap();
        tokio::time::sleep(RECONNECT_BACKOFF_MIN * 2).await;
        sender.send(target, &sample_msg("w")).await.unwrap();
        assert_eq!(next_node(&receiver).await, NodeId::new("w"));
        shutdown.cancel();
    }

    #[tokio::test]
    async fn a_leader_that_closes_without_acknowledging_is_dialled_again_at_once() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // The leader is reachable but closes the first connection without
        // acknowledging its report, as it does when its queue stays full
        // past the frame deadline. That's not a reason to stop dialling it:
        // the worker's next report, straight after, must go out.
        let listener = tokio::net::TcpListener::bind(addr(0)).await.unwrap();
        let target = listener.local_addr().unwrap();
        let leader = tokio::spawn(async move {
            for acknowledge in [false, true] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let length = stream.read_u32().await.unwrap();
                let mut payload = vec![0; length as usize];
                stream.read_exact(&mut payload).await.unwrap();
                if acknowledge {
                    stream.write_all(&[ADMITTED]).await.unwrap();
                }
            }
        });
        let sender = TcpReportingSender::new(None, Default::default());
        assert!(sender.send(target, &sample_msg("first")).await.is_err());
        sender.send(target, &sample_msg("second")).await.unwrap();
        leader.await.unwrap();
    }

    #[test]
    fn the_backoff_doubles_up_to_its_cap_and_resets_for_a_new_target() {
        let now = Instant::now();
        let mut backoff = Backoff::after_failure(None, addr(1), now);
        assert_eq!(backoff.delay, RECONNECT_BACKOFF_MIN);
        for _ in 0..20 {
            backoff = Backoff::after_failure(Some(&backoff), addr(1), now);
        }
        assert_eq!(backoff.delay, RECONNECT_BACKOFF_MAX);
        let other = Backoff::after_failure(Some(&backoff), addr(2), now);
        assert_eq!(other.delay, RECONNECT_BACKOFF_MIN);
    }

    #[tokio::test(start_paused = true)]
    async fn a_leader_that_never_acknowledges_times_the_send_out() {
        // A leader that takes the frame and never answers. An in-memory
        // stream, not a socket: paused time jumps ahead whenever the
        // runtime is idle, which would also fire a real connect's deadline
        // while the kernel was still completing it.
        let (mut stream, _leader) = tokio::io::duplex(64 * 1024);
        let payload = encode_report(&sample_msg("w")).unwrap();
        let started = Instant::now();
        let result = timeout_attempt(addr(1), exchange(&mut stream, &payload, addr(1))).await;
        let Err(error) = result else {
            panic!("an unanswered report was accepted")
        };
        assert!(matches!(error, AttemptError::TimedOut(_)));
        // A stalled leader isn't dialled again straight away.
        assert!(error.backs_off());
        assert!(started.elapsed() >= SEND_DEADLINE);
    }

    #[tokio::test(start_paused = true)]
    async fn the_leader_closes_a_connection_that_goes_quiet() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let frame = encode_report(&sample_msg("worker")).unwrap();
        let (mut client, server) = tokio::io::duplex(frame.len() + 8);
        client
            .write_all(&(frame.len() as u32).to_be_bytes())
            .await
            .unwrap();
        client.write_all(&frame).await.unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        let started = Instant::now();
        serve(server, tx, slot()).await;
        assert!(rx.recv().await.is_some());
        assert!(started.elapsed() >= SERVER_IDLE_TIMEOUT);
        assert!(started.elapsed() < SERVER_IDLE_TIMEOUT + REPORT_ACCEPT_DEADLINE);
        let mut ack = [0];
        assert_eq!(client.read(&mut ack).await.unwrap(), 1);
        assert_eq!(client.read(&mut ack).await.unwrap(), 0, "still open");
    }

    #[tokio::test(start_paused = true)]
    async fn the_leader_closes_a_connection_past_its_maximum_age() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let frame = encode_report(&sample_msg("worker")).unwrap();
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let (tx, mut rx) = mpsc::channel(1024);
        let started = Instant::now();
        // A worker that reports every half idle timeout, so only the age
        // limit can close its connection. Driven with `join!` rather than a
        // spawned task, which paused time doesn't mix with.
        let worker = async {
            for _ in 0..1000 {
                let wrote = client
                    .write_all(&(frame.len() as u32).to_be_bytes())
                    .await
                    .is_ok()
                    && client.write_all(&frame).await.is_ok();
                if !wrote || !matches!(client.read_u8().await, Ok(ADMITTED)) {
                    return;
                }
                assert!(rx.recv().await.is_some());
                tokio::time::sleep(SERVER_IDLE_TIMEOUT / 2).await;
            }
            panic!("the connection never closed");
        };
        tokio::join!(serve(server, tx, slot()), worker);
        assert!(started.elapsed() >= SERVER_CONNECTION_MAX_AGE);
        assert!(started.elapsed() < SERVER_CONNECTION_MAX_AGE + SERVER_IDLE_TIMEOUT);
    }

    #[tokio::test]
    async fn a_peer_no_longer_admitted_gets_no_further_report_through() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let frame = encode_report(&sample_msg("worker")).unwrap();
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let (tx, mut rx) = mpsc::channel(4);
        let revoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let check = Arc::clone(&revoked);
        let serve = tokio::spawn(TcpReportingTransport::serve_connection(
            server,
            addr(1),
            None,
            inbox(tx),
            slot(),
            Instant::now() + REPORT_ACCEPT_DEADLINE,
            move |_| !check.load(Ordering::SeqCst),
        ));
        for _ in 0..2 {
            client
                .write_all(&(frame.len() as u32).to_be_bytes())
                .await
                .unwrap();
            client.write_all(&frame).await.unwrap();
            assert_eq!(client.read_u8().await.unwrap(), ADMITTED);
            assert!(rx.recv().await.is_some());
        }
        revoked.store(true, Ordering::SeqCst);
        client
            .write_all(&(frame.len() as u32).to_be_bytes())
            .await
            .unwrap();
        client.write_all(&frame).await.unwrap();
        assert!(
            client.read_u8().await.is_err(),
            "acknowledged after revocation"
        );
        serve.await.unwrap();
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn send_and_receive_between_two_nodes() {
        let net = InMemoryReportingNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;

        t1.send(addr(2), &sample_msg("w1")).await.unwrap();

        let (from, _, msg) = t2.recv().await.unwrap();
        assert_eq!(from, addr(1));
        match msg {
            ReportingMessage::Report(r) => assert_eq!(r.node_id, NodeId::new("w1")),
            _ => panic!("expected Report"),
        }
    }

    #[tokio::test]
    async fn send_to_unregistered_address_fails() {
        let net = InMemoryReportingNetwork::new();
        let t1 = net.register(addr(1)).await;

        let result = t1.send(addr(99), &sample_msg("w1")).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn partition_drops_messages() {
        let net = InMemoryReportingNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;

        net.partition(addr(1), addr(2)).await;

        assert!(t1.send(addr(2), &sample_msg("w1")).await.is_err());

        let result = tokio::time::timeout(Duration::from_millis(50), t2.recv()).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn heal_restores_connectivity() {
        let net = InMemoryReportingNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;

        net.partition(addr(1), addr(2)).await;
        net.heal().await;

        t1.send(addr(2), &sample_msg("w1")).await.unwrap();
        let (from, _, _) = t2.recv().await.unwrap();
        assert_eq!(from, addr(1));
    }

    #[tokio::test]
    async fn node_transport_gate_drops_and_then_restores_reports() {
        let shutdown = tokio_util::sync::CancellationToken::new();
        let gate = crate::smoker::node_fault::NodeTransportGate::new();
        let t1 = TcpReportingSender::new(None, gate.clone());
        assert!(
            t1.recv().await.is_none(),
            "send-only workers have no inbound listener"
        );
        let t2 = TcpReportingTransport::bind(addr(0), shutdown.clone())
            .await
            .unwrap();

        gate.quiesce();
        assert!(t1.send(t2.local_addr(), &sample_msg("w1")).await.is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(100), t2.recv())
                .await
                .is_err()
        );

        gate.restore();
        t1.send(t2.local_addr(), &sample_msg("w1")).await.unwrap();
        let (_, _, message) = tokio::time::timeout(Duration::from_millis(500), t2.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(message, ReportingMessage::Report(_)));
        shutdown.cancel();
    }
}
