//! In-memory Raft network for testing.
//!
//! Routes RPCs directly between `openraft::Raft` handles without
//! TCP, enabling fast deterministic tests with partition simulation.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;

use openraft::error::{
    InstallSnapshotError, NetworkError, PayloadTooLarge, RPCError, RaftError, Unreachable,
};
use openraft::network::RPCOption;
use openraft::raft::{
    AppendEntriesRequest, AppendEntriesResponse, InstallSnapshotRequest, InstallSnapshotResponse,
    VoteRequest, VoteResponse,
};
use openraft::{Raft, RaftNetwork, RaftNetworkFactory};
use tokio::sync::Mutex;

use super::admission::{CouncilRoster, PeerIdentity, RaftAdmission, Standing};
use super::append_gate::{AppendGate, append_in_slot};
use super::connection_pool::{
    PeerKey, RaftConnection, RaftConnectionPool, ReuseCheck, SERVER_CONNECTION_MAX_AGE,
    SERVER_IDLE_TIMEOUT,
};
use super::fence::{Admission, RecoveryFence};
use super::return_hold::{LeaderContact, counts_as_leader_contact};
use super::types::{CouncilNodeInfo, TypeConfig};
use super::types::{RecoveryClaim, RecoveryId};

// ---------------------------------------------------------------------------
// Error helpers
// ---------------------------------------------------------------------------

/// Thin wrapper to make a string into an `Error`.
#[derive(Debug)]
struct RouterError(String);

impl fmt::Display for RouterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RouterError {}

// ---------------------------------------------------------------------------
// InMemoryRaftRouter
// ---------------------------------------------------------------------------

/// A node as the router holds it: its Raft handle and its leader contact.
type RegisteredNode = (Raft<TypeConfig>, LeaderContact);

/// Routes Raft RPCs between in-memory nodes.
///
/// Each node registers its `Raft<TypeConfig>` handle and its
/// [`LeaderContact`]. Sends look up the target's handle and call its method
/// directly, noting the contact as the TCP server does. Partitions silently
/// return `Unreachable`.
#[derive(Clone, Default)]
pub struct InMemoryRaftRouter {
    rafts: Arc<Mutex<HashMap<u64, RegisteredNode>>>,
    partitions: Arc<Mutex<HashSet<(u64, u64)>>>,
    /// How long each snapshot chunk takes to arrive, in microseconds, as on
    /// a slow link (#2367).
    snapshot_delay_micros: Arc<std::sync::atomic::AtomicU64>,
}

impl fmt::Debug for InMemoryRaftRouter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InMemoryRaftRouter")
            .field("num_rafts", &"<opaque>")
            .field("partitions", &self.partitions)
            .finish()
    }
}

impl InMemoryRaftRouter {
    /// Create a new empty router.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a council node with the router.
    pub async fn register(&self, id: u64, node: &super::CouncilNode) {
        self.rafts
            .lock()
            .await
            .insert(id, (node.raft().clone(), node.leader_contact()));
    }

    /// Simulate a network partition between `a` and `b` (bidirectional).
    pub async fn partition(&self, a: u64, b: u64) {
        let mut parts = self.partitions.lock().await;
        parts.insert((a, b));
        parts.insert((b, a));
    }

    /// Make every later snapshot chunk take `delay` to arrive, as on a link
    /// slower than a heartbeat (#2367).
    pub async fn delay_snapshots(&self, delay: std::time::Duration) {
        let micros = u64::try_from(delay.as_micros()).unwrap_or(u64::MAX);
        self.snapshot_delay_micros
            .store(micros, std::sync::atomic::Ordering::SeqCst);
    }

    /// Heal all partitions.
    pub async fn heal(&self) {
        self.partitions.lock().await.clear();
    }

    /// Check if a message from `from` to `to` would be dropped.
    pub async fn is_partitioned(&self, from: u64, to: u64) -> bool {
        self.partitions.lock().await.contains(&(from, to))
    }

    /// Look up a Raft handle, returning Unreachable if partitioned or not found.
    async fn lookup(&self, from: u64, target: u64) -> Result<RegisteredNode, Unreachable> {
        if self.is_partitioned(from, target).await {
            return Err(Unreachable::new(&RouterError(format!(
                "partitioned: {} -> {}",
                from, target
            ))));
        }
        let rafts = self.rafts.lock().await;
        rafts
            .get(&target)
            .cloned()
            .ok_or_else(|| Unreachable::new(&RouterError(format!("unknown target: {}", target))))
    }
}

// ---------------------------------------------------------------------------
// InMemoryRaftNetworkFactory
// ---------------------------------------------------------------------------

/// Creates `InMemoryRaftNetwork` instances for each target node.
#[derive(Debug, Clone)]
pub struct InMemoryRaftNetworkFactory {
    source_id: u64,
    router: InMemoryRaftRouter,
}

impl InMemoryRaftNetworkFactory {
    /// Create a new factory for a specific source node.
    pub fn new(source_id: u64, router: InMemoryRaftRouter) -> Self {
        Self { source_id, router }
    }
}

impl RaftNetworkFactory<TypeConfig> for InMemoryRaftNetworkFactory {
    type Network = InMemoryRaftNetwork;

    async fn new_client(&mut self, target: u64, _node: &CouncilNodeInfo) -> Self::Network {
        InMemoryRaftNetwork {
            source_id: self.source_id,
            target,
            router: self.router.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// InMemoryRaftNetwork
// ---------------------------------------------------------------------------

/// A single connection in the in-memory Raft network.
#[derive(Debug)]
pub struct InMemoryRaftNetwork {
    source_id: u64,
    target: u64,
    router: InMemoryRaftRouter,
}

impl RaftNetwork<TypeConfig> for InMemoryRaftNetwork {
    async fn append_entries(
        &mut self,
        rpc: AppendEntriesRequest<TypeConfig>,
        _option: RPCOption,
    ) -> Result<AppendEntriesResponse<u64>, RPCError<u64, CouncilNodeInfo, RaftError<u64>>> {
        let (raft, contact) = self
            .router
            .lookup(self.source_id, self.target)
            .await
            .map_err(RPCError::Unreachable)?;
        let response = raft
            .append_entries(rpc)
            .await
            .map_err(|e| RPCError::Network(NetworkError::new(&e)))?;
        if counts_as_leader_contact(&response) {
            contact.note();
        }
        Ok(response)
    }

    async fn install_snapshot(
        &mut self,
        rpc: InstallSnapshotRequest<TypeConfig>,
        _option: RPCOption,
    ) -> Result<
        InstallSnapshotResponse<u64>,
        RPCError<u64, CouncilNodeInfo, RaftError<u64, InstallSnapshotError>>,
    > {
        let (raft, _) = self
            .router
            .lookup(self.source_id, self.target)
            .await
            .map_err(RPCError::Unreachable)?;
        let delay = self
            .router
            .snapshot_delay_micros
            .load(std::sync::atomic::Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_micros(delay)).await;
        }
        raft.install_snapshot(rpc)
            .await
            .map_err(|e| RPCError::Network(NetworkError::new(&e)))
    }

    async fn vote(
        &mut self,
        rpc: VoteRequest<u64>,
        _option: RPCOption,
    ) -> Result<VoteResponse<u64>, RPCError<u64, CouncilNodeInfo, RaftError<u64>>> {
        let (raft, _) = self
            .router
            .lookup(self.source_id, self.target)
            .await
            .map_err(RPCError::Unreachable)?;
        raft.vote(rpc)
            .await
            .map_err(|e| RPCError::Network(NetworkError::new(&e)))
    }
}

// ---------------------------------------------------------------------------
// TCP Raft transport for production
// ---------------------------------------------------------------------------

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Maximum Raft RPC payload size (64 MiB — snapshots can be large).
const MAX_RAFT_RPC_SIZE: usize = 64 * 1024 * 1024;

/// The largest frame this node sends (#2370).
///
/// Below [`MAX_RAFT_RPC_SIZE`], so a frame a peer would drop is never
/// written, and above [`MAX_ENTRY_BYTES`](super::types::MAX_ENTRY_BYTES),
/// so a single entry the council accepted always fits. An AppendEntries
/// over it fails with `PayloadTooLarge`, and openraft retries with fewer
/// entries.
const RAFT_SEND_LIMIT_BYTES: usize = 48 * 1024 * 1024;

const _: () = assert!(super::types::MAX_ENTRY_BYTES < RAFT_SEND_LIMIT_BYTES);
const _: () = assert!(RAFT_SEND_LIMIT_BYTES < MAX_RAFT_RPC_SIZE);

/// How long the accept side waits for a peer to finish its mTLS handshake,
/// and how long it may spend serving one request, before dropping the
/// connection (CP11). A peer that connects and stalls (half-open handshake)
/// must not pin the task forever. Waiting for the next request on an open
/// connection is bounded separately, by `SERVER_IDLE_TIMEOUT` (#928).
const RAFT_ACCEPT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// How much of a frame we read (and therefore allocate) at a time.
///
/// The length prefix is attacker-controlled up to [`MAX_RAFT_RPC_SIZE`], so
/// allocating it up front let one connection claim 64 MiB by sending four
/// bytes. Reading in chunks means the buffer only grows as bytes actually
/// arrive (O6).
const FRAME_CHUNK_SIZE: usize = 64 * 1024;

/// How many Raft RPC connections may be in flight at once.
///
/// Each one is already bounded in time by [`RAFT_ACCEPT_DEADLINE`] and in
/// size by [`MAX_RAFT_RPC_SIZE`]; this bounds them in *number*, so a peer
/// opening connections in a loop can't fan out unbounded tasks and buffers.
/// A real council is a handful of nodes, so this is generous (O6).
const MAX_RAFT_CONNECTIONS: usize = 64;

/// Raft RPC request envelope, serialised over TCP.
#[derive(Serialize, Deserialize)]
pub enum RaftRpc {
    AppendEntries(AppendEntriesRequest<TypeConfig>),
    Vote(VoteRequest<u64>),
    /// One snapshot chunk. Its bytes travel as base64 ([`snapshot_chunk_wire`]).
    InstallSnapshot(#[serde(with = "snapshot_chunk_wire")] InstallSnapshotRequest<TypeConfig>),
    /// Which nodes are voters in your council? A member whose view of the
    /// membership is behind asks this of the voters it knows before it
    /// admits a leader it has never heard of (see [`super::admission`]).
    /// It reaches no Raft state and never moves the recovery fence.
    CouncilVoters,
}

/// The wire form of an `InstallSnapshotRequest`, with its chunk as base64
/// (#2367).
///
/// openraft's request holds the chunk as a `Vec<u8>`, and `serde_json`
/// writes that as an array of decimal numbers: about 3.6 bytes of frame per
/// byte of snapshot. The request is openraft's type, so we can't put a
/// `#[serde(with)]` on its field. Instead `RaftRpc::InstallSnapshot` uses
/// this module, which serialises a local mirror of the request whose `data`
/// is a base64 string, a third larger than the chunk.
mod snapshot_chunk_wire {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use openraft::raft::InstallSnapshotRequest;
    use openraft::{SnapshotMeta, Vote};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::super::types::{CouncilNodeInfo, TypeConfig};

    /// Borrows everything but the chunk, which it holds encoded.
    #[derive(Serialize)]
    struct Outgoing<'a> {
        vote: &'a Vote<u64>,
        meta: &'a SnapshotMeta<u64, CouncilNodeInfo>,
        offset: u64,
        data: String,
        done: bool,
    }

    #[derive(Deserialize)]
    struct Incoming {
        vote: Vote<u64>,
        meta: SnapshotMeta<u64, CouncilNodeInfo>,
        offset: u64,
        data: String,
        done: bool,
    }

    pub(super) fn serialize<S: Serializer>(
        request: &InstallSnapshotRequest<TypeConfig>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        Outgoing {
            vote: &request.vote,
            meta: &request.meta,
            offset: request.offset,
            data: BASE64.encode(&request.data),
            done: request.done,
        }
        .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<InstallSnapshotRequest<TypeConfig>, D::Error> {
        let incoming = Incoming::deserialize(deserializer)?;
        let data = BASE64
            .decode(incoming.data)
            .map_err(serde::de::Error::custom)?;
        Ok(InstallSnapshotRequest {
            vote: incoming.vote,
            meta: incoming.meta,
            offset: incoming.offset,
            data,
            done: incoming.done,
        })
    }
}

/// A Raft RPC stamped with the sender's recovery epoch (C5, #424).
///
/// Disaster recovery (`relish council recover`) bumps a node's recovery epoch
/// and wipes the old Raft log, minting a fresh single-voter council. Stamping
/// the epoch on every RPC lets each side learn the other's. A node that hears
/// of a newer epoch than its own fences itself (see [`super::fence`]), and a
/// node that refuses an RPC says which epoch it knows, so the news reaches
/// every old voter that tries to talk to the recovered council or to an
/// already fenced peer.
#[derive(Serialize, Deserialize)]
pub struct RaftRpcEnvelope {
    /// Protocol and state formats required before this RPC may reach Raft.
    pub compatibility: crate::compatibility::Compatibility,
    /// The sending node's recovery epoch.
    pub sender_recovery_epoch: u64,
    /// The recovery that started the sender's epoch (#694), `None` at epoch
    /// 0. A receiver on the same epoch with a different id fences itself
    /// as a split and names its own id in the refusal.
    pub sender_recovery_id: Option<RecoveryId>,
    /// Versioned request field also makes development decoders refuse this frame.
    #[serde(rename = "request")]
    pub rpc: RaftRpc,
}

/// Decode a stamped Raft RPC frame and run it past the recovery fence.
///
/// Returns `None` (drop the connection) for a malformed or incompatible
/// frame, and otherwise the fence's verdict with the inner RPC. Kept free of
/// I/O so the fence is unit-tested without a `Raft` instance.
#[cfg(any(test, feature = "fuzzing"))]
pub(crate) fn decode_and_admit(
    payload: &[u8],
    fence: &RecoveryFence,
) -> Option<(Admission, RaftRpc)> {
    let (claim, rpc) = decode_envelope(payload)?;
    Some((fence.admit(claim), rpc))
}

/// Decode a stamped Raft RPC frame into the sender's recovery claim and the
/// RPC. `None` for a malformed or incompatible frame.
fn decode_envelope(payload: &[u8]) -> Option<(RecoveryClaim, RaftRpc)> {
    let envelope = serde_json::from_slice::<RaftRpcEnvelope>(payload).ok()?;
    envelope.compatibility.require_current().ok()?;
    let claim = RecoveryClaim {
        epoch: envelope.sender_recovery_epoch,
        id: envelope.sender_recovery_id,
    };
    Some((claim, envelope.rpc))
}

/// Received frames larger than this are decoded on tokio's blocking pool
/// (#2836), the same size [`ENCODE_OFF_RUNTIME_ABOVE_BYTES`] sends there.
const DECODE_OFF_RUNTIME_ABOVE_BYTES: usize = 256 * 1024;

/// Decode a received frame, as [`decode_envelope`] does.
///
/// A frame of more than [`DECODE_OFF_RUNTIME_ABOVE_BYTES`], a batch of
/// entries or a snapshot chunk, is decoded on tokio's blocking pool: up to
/// 64 MiB of JSON took tens to hundreds of milliseconds, all of it on the
/// runtime worker serving the connection, and whatever was queued behind
/// it on that worker waited (#2836). Heartbeats, votes and small commits
/// are decoded in place.
async fn decode_frame(payload: Vec<u8>) -> Option<(RecoveryClaim, RaftRpc)> {
    if payload.len() <= DECODE_OFF_RUNTIME_ABOVE_BYTES {
        return decode_envelope(&payload);
    }
    tokio::task::spawn_blocking(move || decode_envelope(&payload))
        .await
        .ok()
        .flatten()
}

/// Raft RPC response envelope, serialised over TCP.
#[derive(Serialize, Deserialize)]
pub enum RaftRpcResponse {
    AppendEntries(AppendEntriesResponse<u64>),
    Vote(VoteResponse<u64>),
    InstallSnapshot(InstallSnapshotResponse<u64>),
    /// The peer refused the RPC under the recovery fence. `recovery_epoch` is
    /// the newest epoch it knows; a sender holding an older one fences itself.
    /// `recovery_id` is the peer's own recovery id when that epoch is its
    /// own: a sender on that epoch with a different id is a split (#694).
    Fenced {
        recovery_epoch: u64,
        recovery_id: Option<RecoveryId>,
    },
    /// The voters of the answering node's council (committed and effective
    /// membership together), by Raft id, with their node names and Raft
    /// addresses, so a node with no council can follow them (#2397).
    CouncilVoters(CouncilRoster),
}

#[derive(Serialize, Deserialize)]
struct RaftResponseEnvelope {
    compatibility: crate::compatibility::Compatibility,
    response: RaftRpcResponse,
}

/// Read a length-prefixed frame from any byte stream (plain TCP or TLS).
async fn read_frame<S: AsyncRead + Unpin>(stream: &mut S) -> Option<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await.ok()?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_RAFT_RPC_SIZE {
        crate::diag!("raft: dropping oversized frame: {len} bytes (max {MAX_RAFT_RPC_SIZE})");
        return None;
    }
    // O6: grow the buffer as bytes arrive rather than trusting `len`. A peer
    // that declares 64 MiB and then sends nothing costs one chunk, not 64 MiB.
    let mut payload = Vec::new();
    let mut chunk = vec![0u8; FRAME_CHUNK_SIZE.min(len.max(1))];
    let mut remaining = len;
    while remaining > 0 {
        let want = remaining.min(chunk.len());
        stream.read_exact(&mut chunk[..want]).await.ok()?;
        payload.extend_from_slice(&chunk[..want]);
        remaining -= want;
    }
    Some(payload)
}

/// Write a length-prefixed frame to any byte stream (plain TCP or TLS).
async fn write_frame<S: AsyncWrite + Unpin>(stream: &mut S, data: &[u8]) -> Result<(), String> {
    // One write for prefix and payload: two small writes on a reused
    // connection can become two TLS records and two TCP segments (#928).
    let mut frame = Vec::with_capacity(4 + data.len());
    frame.extend_from_slice(&(data.len() as u32).to_be_bytes());
    frame.extend_from_slice(data);
    stream.write_all(&frame).await.map_err(|e| e.to_string())?;
    // TLS buffers until flushed; a plain TCP stream flushes on write.
    stream.flush().await.map_err(|e| e.to_string())?;
    Ok(())
}

/// Serve Raft RPCs over TCP, optionally wrapped in mTLS.
///
/// Accepts connections on `listener` and serves requests on each one in
/// turn, dispatching each to the local `raft` instance and writing its
/// response, until the peer closes the connection, leaves it idle for
/// `SERVER_IDLE_TIMEOUT` or it reaches `SERVER_CONNECTION_MAX_AGE` (#928).
/// When `tls` is `Some`, every connection must complete an mTLS handshake
/// (the peer presents a client certificate) before its first frame is read.
/// Runs until `shutdown` is cancelled.
/// The Raft addresses a council partition cuts this node off from. The
/// network factory refuses to send to them, and the RPC server refuses what
/// they send, so the partition holds in both directions (#1810).
pub type RaftBlocklist = std::sync::Arc<tokio::sync::RwLock<std::collections::HashSet<SocketAddr>>>;

pub async fn serve_raft_rpc(
    listener: tokio::net::TcpListener,
    raft: Raft<TypeConfig>,
    shutdown: tokio_util::sync::CancellationToken,
    tls: Option<tokio_rustls::TlsAcceptor>,
    fence: RecoveryFence,
) {
    serve_raft_rpc_with_limit_and_node_gate(
        listener,
        raft,
        LeaderContact::new(),
        shutdown,
        tls,
        fence,
        MAX_RAFT_CONNECTIONS,
        crate::smoker::node_fault::NodeTransportGate::new(),
        None,
        RaftBlocklist::default(),
        RaftAdmission::without_vouching(),
    )
    .await
}

/// Serve Raft RPCs while observing the reversible node-level fault gate.
///
/// `crl` is the live CRL the TLS acceptor checks at the handshake. With it,
/// each request on an open connection re-checks the peer's certificate, so
/// a revocation takes effect at the peer's next RPC rather than when its
/// connection closes.
///
/// Each AppendEntries from a leader notes `contact`, which ends a returning
/// node's hold on its elections (#1524).
///
/// `blocklist` is the network factory's partition blocklist
/// ([`TcpRaftNetworkFactory::blocklist`]): an RPC from a node whose Raft
/// address it holds is refused, so a council partition cuts both ways.
#[allow(clippy::too_many_arguments)]
pub async fn serve_raft_rpc_with_node_gate(
    listener: tokio::net::TcpListener,
    raft: Raft<TypeConfig>,
    contact: LeaderContact,
    shutdown: tokio_util::sync::CancellationToken,
    tls: Option<tokio_rustls::TlsAcceptor>,
    fence: RecoveryFence,
    node_gate: crate::smoker::node_fault::NodeTransportGate,
    crl: Option<crate::sesame::mtls::CrlHandle>,
    blocklist: RaftBlocklist,
) {
    serve_raft_rpc_with_admission(
        listener,
        raft,
        contact,
        shutdown,
        tls,
        fence,
        node_gate,
        crl,
        blocklist,
        RaftAdmission::without_vouching(),
    )
    .await
}

/// [`serve_raft_rpc_with_node_gate`] with the council membership check's
/// vouching: a member whose view of the membership is behind asks the
/// voters it knows about a leader it has never heard of, instead of
/// refusing it until the leadership moves (see [`super::admission`]).
#[allow(clippy::too_many_arguments)]
pub async fn serve_raft_rpc_with_admission(
    listener: tokio::net::TcpListener,
    raft: Raft<TypeConfig>,
    contact: LeaderContact,
    shutdown: tokio_util::sync::CancellationToken,
    tls: Option<tokio_rustls::TlsAcceptor>,
    fence: RecoveryFence,
    node_gate: crate::smoker::node_fault::NodeTransportGate,
    crl: Option<crate::sesame::mtls::CrlHandle>,
    blocklist: RaftBlocklist,
    admission: RaftAdmission,
) {
    serve_raft_rpc_with_limit_and_node_gate(
        listener,
        raft,
        contact,
        shutdown,
        tls,
        fence,
        MAX_RAFT_CONNECTIONS,
        node_gate,
        crl,
        blocklist,
        admission,
    )
    .await
}

/// [`serve_raft_rpc`] with an injectable connection cap, so the bound can be
/// exercised without opening `MAX_RAFT_CONNECTIONS` sockets.
pub async fn serve_raft_rpc_with_limit(
    listener: tokio::net::TcpListener,
    raft: Raft<TypeConfig>,
    shutdown: tokio_util::sync::CancellationToken,
    tls: Option<tokio_rustls::TlsAcceptor>,
    fence: RecoveryFence,
    max_connections: usize,
) {
    serve_raft_rpc_with_limit_and_node_gate(
        listener,
        raft,
        LeaderContact::new(),
        shutdown,
        tls,
        fence,
        max_connections,
        crate::smoker::node_fault::NodeTransportGate::new(),
        None,
        RaftBlocklist::default(),
        RaftAdmission::without_vouching(),
    )
    .await
}

/// Connection-limited Raft server with a shared node-level fault gate and an
/// optional live CRL (see [`serve_raft_rpc_with_node_gate`]).
#[allow(clippy::too_many_arguments)]
pub async fn serve_raft_rpc_with_limit_and_node_gate(
    listener: tokio::net::TcpListener,
    raft: Raft<TypeConfig>,
    contact: LeaderContact,
    shutdown: tokio_util::sync::CancellationToken,
    tls: Option<tokio_rustls::TlsAcceptor>,
    fence: RecoveryFence,
    max_connections: usize,
    node_gate: crate::smoker::node_fault::NodeTransportGate,
    crl: Option<crate::sesame::mtls::CrlHandle>,
    blocklist: RaftBlocklist,
    admission: RaftAdmission,
) {
    // O6: hold a permit for the whole lifetime of a connection. Acquiring
    // *before* accepting means excess peers queue in the kernel's backlog
    // instead of each costing a task and a buffer. A connection now serves
    // many requests (#928), but every permit is still released in bounded
    // time: the handshake and each request have RAFT_ACCEPT_DEADLINE, the
    // wait between requests has SERVER_IDLE_TIMEOUT, and no connection
    // outlives SERVER_CONNECTION_MAX_AGE by more than one request.
    let connections = std::sync::Arc::new(tokio::sync::Semaphore::new(max_connections));
    // One gate for every connection: the leader's retries come on new ones.
    let appends = AppendGate::default();
    loop {
        let permit = tokio::select! {
            _ = shutdown.cancelled() => break,
            permit = connections.clone().acquire_owned() => match permit {
                Ok(permit) => permit,
                // Only returned once the semaphore is closed, which we never do.
                Err(_) => break,
            },
        };
        tokio::select! {
            _ = shutdown.cancelled() => break,
            result = listener.accept() => {
                match result {
                    Ok((stream, _peer)) => {
                        if node_gate.is_quiesced() {
                            continue;
                        }
                        // Requests and responses are small and waited on:
                        // send each at once instead of letting Nagle's
                        // algorithm hold it for an earlier segment's ACK.
                        // Failing to set it only costs latency.
                        let _ = stream.set_nodelay(true);
                        let raft = raft.clone();
                        let contact = contact.clone();
                        let fence = fence.clone();
                        let connection_gate = node_gate.clone();
                        let connection_blocklist = blocklist.clone();
                        let admission = admission.clone();
                        let appends = appends.clone();
                        match tls.clone() {
                            Some(acceptor) => {
                                let crl = crl.clone();
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    // A failed handshake (no/invalid/revoked
                                    // client cert) is dropped silently — a
                                    // rejected peer must not learn why. A
                                    // stalled handshake can't pin the task
                                    // (CP11).
                                    let Ok(Ok(tls_stream)) =
                                        tokio::time::timeout(RAFT_ACCEPT_DEADLINE, acceptor.accept(stream))
                                            .await
                                    else {
                                        return;
                                    };
                                    // Who the certificate says is talking:
                                    // the council membership check holds
                                    // every RPC on this connection to it.
                                    let peer = PeerIdentity::from_certificates(
                                        tls_stream.get_ref().1.peer_certificates(),
                                    );
                                    // The handshake checked the peer's chain
                                    // against the CRL once; re-check it
                                    // before every later request (#928).
                                    let still_admitted =
                                        |stream: &tokio_rustls::server::TlsStream<tokio::net::TcpStream>| {
                                            match &crl {
                                                Some(crl) => stream
                                                    .get_ref()
                                                    .1
                                                    .peer_certificates()
                                                    .is_some_and(|chain| crl.admits(chain)),
                                                None => true,
                                            }
                                        };
                                    serve_connection(
                                        tls_stream,
                                        Connection {
                                            raft,
                                            contact,
                                            fence,
                                            blocklist: connection_blocklist,
                                            admission,
                                            appends,
                                            identity: peer,
                                        },
                                        connection_gate,
                                        still_admitted,
                                    )
                                    .await;
                                });
                            }
                            None => {
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    serve_connection(
                                        stream,
                                        Connection {
                                            raft,
                                            contact,
                                            fence,
                                            blocklist: connection_blocklist,
                                            admission,
                                            appends,
                                            identity: PeerIdentity::Plaintext,
                                        },
                                        connection_gate,
                                        |_| true,
                                    )
                                    .await;
                                });
                            }
                        }
                    }
                    // Nothing was accepted, so release the permit rather than
                    // leaking it on a transient accept error.
                    Err(_) => continue,
                }
            }
        }
    }
}

/// Whether `rpc` comes from a node this node's council partition blocks.
///
/// The connection's source port is ephemeral, so the sender is named by the
/// RPC itself: every Raft RPC carries the vote of the leader or candidate
/// that sent it. The membership gives that node's Raft address, which is
/// what the blocklist holds. A sender outside the membership isn't blocked:
/// the partition names peers by their place in the council.
async fn sent_by_blocked_peer(
    rpc: &RaftRpc,
    raft: &Raft<TypeConfig>,
    blocklist: &RaftBlocklist,
) -> bool {
    // With no partition, which is nearly always, every RPC stops here: no
    // borrow of the metrics channel, whose writer is the Raft core itself.
    if blocklist.read().await.is_empty() {
        return false;
    }
    let Some(sender) = rpc.sender() else {
        return false;
    };
    // Copy the address out in one statement: the borrow holds the metrics
    // channel's read lock, and must not live across the `.await` below.
    let address = raft
        .metrics()
        .borrow()
        .membership_config
        .membership()
        .get_node(&sender)
        .map(|node| node.addr);
    match address {
        Some(address) => blocklist.read().await.contains(&address),
        None => false,
    }
}

/// Serve requests on one connection until it should close (#928).
///
/// The connection closes when the peer closes it, sends nothing for
/// `SERVER_IDLE_TIMEOUT`, sends something this side can't serve, is no
/// longer `admitted` (its certificate was revoked), or has been open for
/// `SERVER_CONNECTION_MAX_AGE`. The node fault gate is checked per request,
/// so quiescing a node cuts its open connections too.
///
/// `admitted` is a closure: `F: Fn(&S) -> bool` means any function or
/// closure that borrows the stream and returns a `bool`. The TLS path passes
/// one that reads the peer's certificates out of the TLS session; the plain
/// path passes `|_| true`.
async fn serve_connection<S, F>(
    mut stream: S,
    connection: Connection,
    node_gate: crate::smoker::node_fault::NodeTransportGate,
    admitted: F,
) where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Fn(&S) -> bool,
{
    let opened = tokio::time::Instant::now();
    loop {
        let Ok(Some(payload)) =
            tokio::time::timeout(SERVER_IDLE_TIMEOUT, read_frame(&mut stream)).await
        else {
            return;
        };
        if node_gate.is_quiesced() || !admitted(&stream) {
            return;
        }
        let served = tokio::time::timeout(
            RAFT_ACCEPT_DEADLINE,
            handle_raft_frame(&mut stream, payload, &connection),
        )
        .await;
        if !matches!(served, Ok(true)) || opened.elapsed() >= SERVER_CONNECTION_MAX_AGE {
            return;
        }
    }
}

/// What serving one connection needs: this node's Raft, the state each
/// request consults, and who the connection's certificate says is talking.
struct Connection {
    raft: Raft<TypeConfig>,
    contact: LeaderContact,
    fence: RecoveryFence,
    blocklist: RaftBlocklist,
    admission: RaftAdmission,
    /// How many of the leader's appends may be inside Raft at once (#2888).
    appends: AppendGate,
    identity: PeerIdentity,
}

/// Serve one request frame and write its response. Returns whether the
/// connection may carry another request.
async fn handle_raft_frame<S: AsyncWrite + Unpin>(
    stream: &mut S,
    payload: Vec<u8>,
    connection: &Connection,
) -> bool {
    let Connection {
        raft,
        contact,
        fence,
        blocklist,
        admission,
        appends,
        identity,
    } = connection;
    // JSON, not a binary format: AppendEntries carries log entries whose
    // `AppSpec` payload uses `deserialize_any` config types (see
    // durable_log). A positional format like postcard (or the bincode it
    // replaced) isn't self-describing and corrupts them,
    // so a replicated AppSpec entry would never deserialise on the
    // follower and the write would hang forever.
    //
    // The frame is a `RaftRpcEnvelope`; the council membership check and
    // the recovery fence (C5, #424) decide whether it reaches Raft at all.
    let Some((claim, rpc)) = decode_frame(payload).await else {
        return false;
    };
    if matches!(rpc, RaftRpc::CouncilVoters) {
        return answer_council_voters(stream, raft, fence, claim).await;
    }
    // A partitioned peer gets no answer at all, as if the packets were lost:
    // closing the connection makes its client report the peer unreachable.
    if sent_by_blocked_peer(&rpc, raft, blocklist).await {
        return false;
    }
    let sender = rpc.sender();
    let admission_verdict = match admission.standing(raft, sender, identity).await {
        // Only a council member's epoch may move the fence.
        Standing::Member => fence.admit(claim),
        // A node with no council serves a voter of the council it expects
        // (#2397), and adopts that council's epoch while it holds none. One
        // that already holds an epoch (a recovered survivor before it
        // re-forms its council, a joiner between its first contact and its
        // first membership) serves its own epoch but can't be fenced by it.
        Standing::NoCouncil => match fence.admit_if_unclaimed(claim) {
            Some(verdict) => verdict,
            None if fence.peek(claim) == Admission::Serve => Admission::Serve,
            None => match fence.refusal_for_outsider(claim) {
                Some(newest) => Admission::Refuse { newest },
                None => return false,
            },
        },
        Standing::Stranger => {
            // A leader or candidate this node has never heard of may be a
            // voter that joined while this node was away, or, on a node with
            // no council, since it enrolled: ask the voters it knows. Copy the index out of the metrics in one statement.
            let our_last_index = raft.metrics().borrow().last_log_index;
            if let Some(sender) = sender
                && rpc.worth_vouching_for(our_last_index)
            {
                admission.ask_for_vouch(raft, sender, identity);
            }
            // Tell an old voter about a newer epoch, but never learn one
            // from a stranger. Anything else is closed without an answer.
            match fence.refusal_for_outsider(claim) {
                Some(newest) => Admission::Refuse { newest },
                None => return false,
            }
        }
    };
    match admission_verdict {
        Admission::Serve => {}
        Admission::Adopted => {
            // A fresh node joining a council: make the adopted epoch durable
            // before acting on it, or a crash could bring it back claiming
            // nothing with Raft state on disk.
            if let Err(error) = fence.persist().await {
                crate::diag!("raft: could not persist the adopted recovery epoch: {error}");
                return false;
            }
        }
        Admission::Refuse { newest } => {
            // Answer, then close: a fenced peer has nothing more to say here.
            write_response(
                stream,
                RaftRpcResponse::Fenced {
                    recovery_epoch: newest.epoch,
                    recovery_id: newest.id,
                },
            )
            .await;
            return false;
        }
    }

    let response = match rpc {
        RaftRpc::AppendEntries(req) => {
            // While Raft already holds earlier appends (its log write is
            // slow), close this one unanswered rather than queue another
            // copy of the batch inside Raft (#2888). The leader sends it
            // again.
            let slot = if req.entries.is_empty() {
                appends.try_enter_heartbeat()
            } else {
                appends.try_enter()
            };
            let Some(slot) = slot else {
                return false;
            };
            match append_in_slot(raft, req, slot).await {
                Some(Err(divergence)) => return refuse_diverged(stream, fence, divergence).await,
                Some(Ok(Ok(resp))) => {
                    if counts_as_leader_contact(&resp) {
                        contact.note();
                    }
                    RaftRpcResponse::AppendEntries(resp)
                }
                _ => return false,
            }
        }
        RaftRpc::Vote(req) => {
            if let Some(found) = super::divergence::check_candidate(raft, &req).await {
                crate::diag!(
                    "raft: no vote for {}: its log ends at {}, which contradicts the entry this \
                     node committed, {}",
                    req.vote,
                    found.theirs,
                    found.ours
                );
                return false;
            }
            match raft.vote(req).await {
                Ok(resp) => RaftRpcResponse::Vote(resp),
                Err(_) => return false,
            }
        }
        RaftRpc::InstallSnapshot(req) => {
            if let Some(divergence) = super::divergence::check_snapshot(raft, &req).await {
                return refuse_diverged(stream, fence, divergence).await;
            }
            match raft.install_snapshot(req).await {
                Ok(resp) => RaftRpcResponse::InstallSnapshot(resp),
                Err(_) => return false,
            }
        }
        // Answered before the membership check.
        RaftRpc::CouncilVoters => return false,
    };

    write_response(stream, response).await
}

/// EXPERIMENT: this member applied an entry its council replaced. Stop it at
/// once, write that down, and refuse the message as a fenced node does.
///
/// The fence closes before the write, so nothing is served meanwhile. If the
/// write fails, the fence supervisor tries again, and after a crash the
/// leader's next append proves the same thing again.
async fn refuse_diverged<S: AsyncWrite + Unpin>(
    stream: &mut S,
    fence: &RecoveryFence,
    divergence: super::divergence::Divergence,
) -> bool {
    if fence.diverge(divergence) {
        crate::diag!(
            "council: FENCED (diverged): this node applied log entry {}, and the council's \
             leader now holds {} there or before it; this node no longer votes, serves Raft or \
             accepts writes",
            divergence.ours,
            divergence.theirs
        );
        if let Err(error) = fence.persist().await {
            crate::diag!("council: could not write down that this node diverged: {error}");
        }
    }
    let own = fence.snapshot();
    write_response(
        stream,
        RaftRpcResponse::Fenced {
            recovery_epoch: own.newest_known_epoch(),
            recovery_id: own.recovery_id,
        },
    )
    .await;
    false
}

/// Answer a [`RaftRpc::CouncilVoters`] question with this node's council.
///
/// Only a node serving Raft at the asker's own epoch answers: a probing or
/// fenced node's membership may be a replaced council's. Any other asker is
/// told what the fence would tell a member, `Fenced` with the newest epoch
/// this node knows and its own recovery id when that epoch is its own, so an
/// asker on an older epoch fences itself, and one on the same epoch from
/// another recovery sees the split (#694, #2406). The answer reaches no Raft
/// state and never moves this node's fence.
async fn answer_council_voters<S: AsyncWrite + Unpin>(
    stream: &mut S,
    raft: &Raft<TypeConfig>,
    fence: &RecoveryFence,
    claim: RecoveryClaim,
) -> bool {
    match fence.peek(claim) {
        Admission::Serve => {}
        Admission::Refuse { newest } => {
            write_response(
                stream,
                RaftRpcResponse::Fenced {
                    recovery_epoch: newest.epoch,
                    recovery_id: newest.id,
                },
            )
            .await;
            return false;
        }
        Admission::Adopted => return false,
    }
    let Some(roster) = super::admission::council_roster(raft).await else {
        return false;
    };
    write_response(stream, RaftRpcResponse::CouncilVoters(roster)).await
}

/// One large encoding at a time per peer (#2787).
///
/// An encoding on the blocking pool can't be stopped. A caller that gives
/// up, at openraft's deadline or the send budget, leaves it to finish, and
/// openraft's next attempt, 150 ms later, would start another beside it;
/// on a slow core those could pile up. Holding the one permit for the
/// encoding's whole run, even after its caller gave up, makes the next
/// attempt wait for it instead.
///
/// The factory keeps one per [`PeerKey`] and hands the same slot to every
/// client for that peer: openraft builds two per replication stream (one
/// for appends, one for snapshots) and new ones when a stream restarts.
#[derive(Clone)]
struct EncodeSlot {
    permit: std::sync::Arc<tokio::sync::Semaphore>,
    /// How many large encodings have started, for the tests.
    started: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// A test holds this to keep an encoding on the blocking pool from
    /// finishing, so it can check what the encoding still holds.
    #[cfg(test)]
    latch: std::sync::Arc<tokio::sync::Mutex<()>>,
}

impl EncodeSlot {
    fn new() -> Self {
        Self {
            permit: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            started: std::sync::Arc::default(),
            #[cfg(test)]
            latch: std::sync::Arc::default(),
        }
    }
}

/// Encodings larger than this run on tokio's blocking pool (#2787): the
/// size [`DETACH_ABOVE_BYTES`] already treats as large, a few milliseconds
/// of JSON at most when encoded in place.
const ENCODE_OFF_RUNTIME_ABOVE_BYTES: usize = DETACH_ABOVE_BYTES;

/// Encode an outbound RPC as JSON, the wire form [`handle_raft_frame`]
/// reads.
///
/// An append whose entries encode to more than
/// [`ENCODE_OFF_RUNTIME_ABOVE_BYTES`], and a snapshot chunk (256 KiB before
/// base64), are encoded on tokio's blocking pool, so the runtime worker
/// that polls the RPC stays free for other tasks (#2787), one at a time
/// per peer ([`EncodeSlot`]). Everything smaller, which is nearly every
/// commit, every heartbeat and every vote, is encoded in place: a trip to
/// the pool would cost more than the encoding, and a busy pool would stall
/// commits.
async fn encode_envelope(
    envelope: RaftRpcEnvelope,
    slot: &EncodeSlot,
) -> Result<Vec<u8>, Unreachable> {
    let heavy = match &envelope.rpc {
        RaftRpc::AppendEntries(request) => {
            super::types::json_len_exceeds(&request.entries, ENCODE_OFF_RUNTIME_ABOVE_BYTES)
        }
        RaftRpc::InstallSnapshot(_) => true,
        RaftRpc::Vote(_) | RaftRpc::CouncilVoters => false,
    };
    let encode = move || {
        serde_json::to_vec(&envelope)
            .map_err(|e| Unreachable::new(&RouterError(format!("serialize: {e}"))))
    };
    if !heavy {
        return encode();
    }
    let permit = std::sync::Arc::clone(&slot.permit)
        .acquire_owned()
        .await
        .map_err(|e| Unreachable::new(&RouterError(format!("encode slot: {e}"))))?;
    slot.started
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    #[cfg(test)]
    let latch = std::sync::Arc::clone(&slot.latch);
    tokio::task::spawn_blocking(move || {
        let _held_until_encoded = permit;
        #[cfg(test)]
        let _latched = latch.blocking_lock();
        encode()
    })
    .await
    .map_err(|e| Unreachable::new(&RouterError(format!("encode task: {e}"))))?
}

/// Write one enveloped response frame. Returns whether it was written; a
/// failed write only loses this RPC and closes the connection.
async fn write_response<S: AsyncWrite + Unpin>(stream: &mut S, response: RaftRpcResponse) -> bool {
    match serde_json::to_vec(&RaftResponseEnvelope {
        compatibility: crate::compatibility::CURRENT,
        response,
    }) {
        Ok(bytes) => write_frame(stream, &bytes).await.is_ok(),
        Err(_) => false,
    }
}

/// The material needed to build a per-target, node-id-bound mTLS connector
/// (PKI3): this node's identity (CA pins + client cert/key) and the shared,
/// live CRL handle. Held by the factory so `new_client` can bind each peer
/// connection to the specific node id it is dialling.
#[derive(Clone)]
pub struct RaftTlsMaterial {
    identity: crate::sesame::credentials::LiveNodeIdentity,
    crl: crate::sesame::mtls::CrlHandle,
}

impl RaftTlsMaterial {
    /// Bundle a node identity and CRL handle for node-id-bound dialling.
    pub fn new(
        identity: crate::sesame::credentials::LiveNodeIdentity,
        crl: crate::sesame::mtls::CrlHandle,
    ) -> Self {
        Self { identity, crl }
    }

    /// Build a connector that binds the handshake to `expected_node_id`.
    fn connector_for(&self, expected_node_id: &str) -> Option<tokio_rustls::TlsConnector> {
        let config = crate::sesame::mtls::build_live_mtls_client_config(
            &self.identity,
            self.crl.clone(),
            Some(expected_node_id),
        )
        .ok()?;
        Some(tokio_rustls::TlsConnector::from(config))
    }
}

/// Creates TCP-based Raft network connections.
///
/// Supports a runtime blocklist for chaos testing.
#[derive(Clone)]
pub struct TcpRaftNetworkFactory {
    #[allow(dead_code)]
    source_id: u64,
    blocklist: std::sync::Arc<tokio::sync::RwLock<std::collections::HashSet<SocketAddr>>>,
    node_gate: crate::smoker::node_fault::NodeTransportGate,
    /// When set, peers are dialled over mTLS with an unbound connector (CA-pin
    /// + CRL only). Kept for callers that don't thread an identity through.
    tls: Option<tokio_rustls::TlsConnector>,
    /// When set, each peer connection is dialled over a node-id-bound
    /// connector built from this material (PKI3). Takes precedence over `tls`.
    tls_material: Option<RaftTlsMaterial>,
    /// This node's recovery fence: the epoch stamped on every outgoing RPC,
    /// and whether this node may send Raft RPCs at all (C5, #424).
    fence: RecoveryFence,
    /// Established connections to peers, shared by every client this
    /// factory hands out (#928).
    pool: RaftConnectionPool,
    /// One encode slot per peer, shared by every client for it (#2787).
    /// Entries are never removed: the map holds one small slot per
    /// distinct peer this node has ever dialled, which membership bounds.
    encode_slots: EncodeSlots,
}

/// The factory's encode slots, by peer.
type EncodeSlots =
    std::sync::Arc<tokio::sync::Mutex<std::collections::HashMap<PeerKey, EncodeSlot>>>;

impl fmt::Debug for TcpRaftNetworkFactory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TcpRaftNetworkFactory")
            .field("source_id", &self.source_id)
            .field("tls", &(self.tls.is_some() || self.tls_material.is_some()))
            .finish()
    }
}

impl TcpRaftNetworkFactory {
    /// Create a new plaintext factory for a specific source node. It serves
    /// recovery epoch 0; use [`with_fence`](Self::with_fence) to share the
    /// node's real recovery fence.
    pub fn new(source_id: u64) -> Self {
        Self {
            source_id,
            blocklist: std::sync::Arc::new(tokio::sync::RwLock::new(
                std::collections::HashSet::new(),
            )),
            node_gate: crate::smoker::node_fault::NodeTransportGate::new(),
            tls: None,
            tls_material: None,
            fence: RecoveryFence::serving(0),
            pool: RaftConnectionPool::default(),
            encode_slots: EncodeSlots::default(),
        }
    }

    /// Create a factory that dials peers over mTLS with a single shared
    /// (unbound) connector.
    pub fn new_tls(source_id: u64, connector: tokio_rustls::TlsConnector) -> Self {
        Self {
            source_id,
            blocklist: std::sync::Arc::new(tokio::sync::RwLock::new(
                std::collections::HashSet::new(),
            )),
            node_gate: crate::smoker::node_fault::NodeTransportGate::new(),
            tls: Some(connector),
            tls_material: None,
            fence: RecoveryFence::serving(0),
            pool: RaftConnectionPool::default(),
            encode_slots: EncodeSlots::default(),
        }
    }

    /// Create a factory that dials each peer over a node-id-bound mTLS
    /// connector (PKI3), built from this node's identity + the live CRL.
    pub fn new_tls_bound(source_id: u64, material: RaftTlsMaterial) -> Self {
        Self {
            source_id,
            blocklist: std::sync::Arc::new(tokio::sync::RwLock::new(
                std::collections::HashSet::new(),
            )),
            node_gate: crate::smoker::node_fault::NodeTransportGate::new(),
            tls: None,
            tls_material: Some(material),
            fence: RecoveryFence::serving(0),
            pool: RaftConnectionPool::default(),
            encode_slots: EncodeSlots::default(),
        }
    }

    /// Share this node's recovery fence (C5, #424): its epoch is stamped on
    /// every RPC, a fenced or probing node sends none, and a peer's fenced
    /// reply naming a newer epoch fences this node.
    pub fn with_fence(mut self, fence: RecoveryFence) -> Self {
        self.fence = fence;
        self
    }

    /// Share the reversible node-fault gate used by every cluster transport.
    pub fn with_node_gate(
        mut self,
        node_gate: crate::smoker::node_fault::NodeTransportGate,
    ) -> Self {
        self.node_gate = node_gate;
        self
    }

    /// Get a handle to the blocklist for chaos injection.
    pub fn blocklist(
        &self,
    ) -> std::sync::Arc<tokio::sync::RwLock<std::collections::HashSet<SocketAddr>>> {
        std::sync::Arc::clone(&self.blocklist)
    }
}

impl RaftNetworkFactory<TypeConfig> for TcpRaftNetworkFactory {
    type Network = TcpRaftNetwork;

    async fn new_client(&mut self, _target: u64, node: &CouncilNodeInfo) -> Self::Network {
        // Prefer a node-id-bound connector built for this exact peer (PKI3);
        // fall back to the shared unbound connector, then plaintext.
        let tls = match &self.tls_material {
            Some(material) => material.connector_for(&node.name),
            None => self.tls.clone(),
        };
        let peer = PeerKey {
            address: node.addr,
            node_name: node.name.clone(),
        };
        let encode_slot = self
            .encode_slots
            .lock()
            .await
            .entry(peer.clone())
            .or_insert_with(EncodeSlot::new)
            .clone();
        TcpRaftNetwork {
            target_addr: node.addr,
            peer,
            blocklist: std::sync::Arc::clone(&self.blocklist),
            node_gate: self.node_gate.clone(),
            tls,
            identity: self
                .tls_material
                .as_ref()
                .map(|material| material.identity.clone()),
            crl: self
                .tls_material
                .as_ref()
                .map(|material| material.crl.clone()),
            fence: self.fence.clone(),
            pool: self.pool.clone(),
            in_flight: None,
            encode_slot,
        }
    }
}

/// An outbound RPC encoded for the wire, with the recovery claim it was
/// stamped with.
struct EncodedRpc {
    payload: Vec<u8>,
    claim: RecoveryClaim,
}

/// The error for a detached append that isn't there.
fn no_append_in_flight() -> SendError {
    SendError::Unreachable(Unreachable::new(&RouterError("no append in flight".into())))
}

/// The error for a detached append's task that panicked or was aborted.
fn append_task_failed(error: tokio::task::JoinError) -> SendError {
    SendError::Unreachable(Unreachable::new(&RouterError(format!(
        "append task: {error}"
    ))))
}

/// What's left of `send_budget` after an encoding that began at `since`,
/// or [`SendError::SendTooSlow`] if nothing is (#2783).
fn budget_left(
    send_budget: Option<std::time::Duration>,
    since: std::time::Instant,
) -> Result<Option<std::time::Duration>, SendError> {
    let Some(budget) = send_budget else {
        return Ok(None);
    };
    match budget.checked_sub(since.elapsed()) {
        Some(left) if !left.is_zero() => Ok(Some(left)),
        _ => Err(SendError::SendTooSlow { budget }),
    }
}

/// The largest encoded single-entry append sent in place, under openraft's
/// deadline (#2786). A larger one goes straight to its own task.
///
/// Whether a write misses the send budget can't tell a slow link alone:
/// a kernel that has grown a connection's send buffer to a few MiB takes
/// a frame that size at once, the call then waits for an answer the link
/// hasn't delivered the bytes for, openraft drops it at 150 ms, and the
/// closed connection loses them. 256 KiB, the snapshot chunk size, crosses
/// 100 Mbit/s in about 21 ms, so in place it fits the deadline. Small
/// entries stay in place so a follower that was briefly unreachable gets a
/// fresh connection on openraft's next attempt.
const DETACH_ABOVE_BYTES: usize = 256 * 1024;

/// Why an outbound Raft RPC failed before it got an answer.
enum SendError {
    /// The peer couldn't be reached, or the exchange failed.
    Unreachable(Unreachable),
    /// The encoded frame is over [`RAFT_SEND_LIMIT_BYTES`], so it was never
    /// sent (#2370).
    TooLarge { bytes: usize },
    /// Encoding and writing the frame took longer than the send budget it
    /// was given, so it was abandoned part-way (#2783).
    SendTooSlow { budget: std::time::Duration },
}

impl SendError {
    /// The error for an RPC that can't shrink its payload.
    fn into_unreachable(self) -> Unreachable {
        match self {
            Self::Unreachable(error) => error,
            Self::TooLarge { bytes } => Unreachable::new(&RouterError(format!(
                "frame of {bytes} bytes is over the {RAFT_SEND_LIMIT_BYTES}-byte send limit"
            ))),
            Self::SendTooSlow { budget } => Unreachable::new(&RouterError(format!(
                "frame not sent within its {budget:?} budget"
            ))),
        }
    }
}

impl From<Unreachable> for SendError {
    fn from(error: Unreachable) -> Self {
        Self::Unreachable(error)
    }
}

/// A client for one Raft peer (plain TCP or mTLS). It sends each RPC over a
/// pooled connection when one is fit for reuse, and dials otherwise (#928).
pub struct TcpRaftNetwork {
    target_addr: SocketAddr,
    peer: PeerKey,
    blocklist: std::sync::Arc<tokio::sync::RwLock<std::collections::HashSet<SocketAddr>>>,
    node_gate: crate::smoker::node_fault::NodeTransportGate,
    tls: Option<tokio_rustls::TlsConnector>,
    /// This node's live identity, when dialling with one: a pooled connection
    /// made under an older identity is retired.
    identity: Option<crate::sesame::credentials::LiveNodeIdentity>,
    /// The live CRL, when dialling with one: a pooled connection to a peer
    /// whose certificate is now revoked is retired.
    crl: Option<crate::sesame::mtls::CrlHandle>,
    /// This node's recovery fence (C5, #424).
    fence: RecoveryFence,
    /// The factory's connection pool.
    pool: RaftConnectionPool,
    /// An append of one entry still sending after openraft gave up on an
    /// attempt at it (#2786).
    in_flight: Option<InFlightAppend>,
    /// Large encodings to this peer run one at a time (#2787).
    encode_slot: EncodeSlot,
}

/// An append of a single entry still being encoded or sent, on its own
/// task, so it survives openraft dropping the attempt that started it.
///
/// openraft gives an AppendEntries its heartbeat interval and then sends
/// the same append again from the start. A batch can shrink (#2783); one
/// entry can't, so one that takes longer than that to encode (#2787) or to
/// cross the link (#2786) never arrived. Its work carries on here instead,
/// and openraft's next attempt at the same append picks it up. Dropping it
/// stops the task.
struct InFlightAppend {
    key: AppendKey,
    /// The recovery claim its frame is, or will be, stamped with.
    claim: Option<RecoveryClaim>,
    stage: AppendStage,
}

/// Where a detached append has got to.
enum AppendStage {
    /// Being encoded, on the blocking pool (#2787).
    Encoding(tokio::task::JoinHandle<Result<EncodedRpc, SendError>>),
    /// Being sent (#2786).
    Sending(tokio::task::JoinHandle<Result<RaftRpcResponse, SendError>>),
}

impl Drop for InFlightAppend {
    fn drop(&mut self) {
        match &self.stage {
            AppendStage::Encoding(task) => task.abort(),
            AppendStage::Sending(task) => task.abort(),
        }
    }
}

/// What makes two AppendEntries the same append: the leader's vote and the
/// entries' place in the log. `leader_commit` may move between attempts,
/// and an answer to an older commit index is still a correct answer.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AppendKey {
    vote: openraft::Vote<u64>,
    prev_log_id: Option<openraft::LogId<u64>>,
    last_log_id: Option<openraft::LogId<u64>>,
}

impl AppendKey {
    fn of(request: &AppendEntriesRequest<TypeConfig>) -> Self {
        Self {
            vote: request.vote,
            prev_log_id: request.prev_log_id,
            last_log_id: request.entries.last().map(|entry| entry.log_id),
        }
    }
}

impl fmt::Debug for TcpRaftNetwork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TcpRaftNetwork")
            .field("target_addr", &self.target_addr)
            .finish()
    }
}

impl TcpRaftNetwork {
    /// A copy that sends to the same peer, through the same pool, for a
    /// send that outlives the call that started it.
    fn sender(&self) -> Self {
        Self {
            target_addr: self.target_addr,
            peer: self.peer.clone(),
            blocklist: std::sync::Arc::clone(&self.blocklist),
            node_gate: self.node_gate.clone(),
            tls: self.tls.clone(),
            identity: self.identity.clone(),
            crl: self.crl.clone(),
            fence: self.fence.clone(),
            pool: self.pool.clone(),
            in_flight: None,
            encode_slot: self.encode_slot.clone(),
        }
    }

    /// Drop the detached send if `request` supersedes it (#2786).
    ///
    /// The same append keeps it. So does a batch from the same place in
    /// the same leader's log, which starts with the detached entry: once
    /// openraft's smaller-batch hint expires it grows the batch back around
    /// the entry, and dropping the send then would restart it from the first
    /// byte. And so does a heartbeat that doesn't yet cover the entry, since
    /// openraft may send one between its attempts. Anything else (another
    /// entry, a new vote, a heartbeat at or past the entry) means openraft
    /// has moved on.
    fn forget_superseded_send(&mut self, request: &AppendEntriesRequest<TypeConfig>) {
        let Some(in_flight) = &self.in_flight else {
            return;
        };
        let same_append = in_flight.key == AppendKey::of(request);
        let same_place =
            request.vote == in_flight.key.vote && request.prev_log_id == in_flight.key.prev_log_id;
        let batch_starting_with_it = request.entries.len() > 1 && same_place;
        let heartbeat_behind_it = request.entries.is_empty()
            && request.vote == in_flight.key.vote
            && request.prev_log_id < in_flight.key.last_log_id;
        if !same_append && !batch_starting_with_it && !heartbeat_behind_it {
            self.in_flight = None;
        }
    }

    /// Send an append of one entry (#2786).
    ///
    /// The entry is encoded once, on its own task (#2787), so an encoding
    /// slower than openraft's deadline carries on to the next attempt. A
    /// small entry then goes out the usual way, under openraft's deadline,
    /// so a follower that was briefly unreachable gets a fresh connection
    /// on the next attempt. One over [`DETACH_ABOVE_BYTES`], or one too slow
    /// to *send* within the soft TTL, is detached: its send runs on its own
    /// task, kept in `self` rather than in this future, so when openraft
    /// drops this call at its deadline the send carries on, and openraft's
    /// next attempt at the same append waits for it again. An error it
    /// finished with isn't served to a later attempt: that attempt sends
    /// afresh.
    async fn append_one(
        &mut self,
        request: AppendEntriesRequest<TypeConfig>,
        option: &RPCOption,
    ) -> Result<RaftRpcResponse, SendError> {
        if let Some(InFlightAppend {
            stage: AppendStage::Sending(task),
            ..
        }) = &self.in_flight
        {
            if !task.is_finished() {
                return self.collect_detached_send().await;
            }
            // Finished while nobody waited: an answer to this same append
            // is still true, an error is stale.
            if let Ok(Ok(response)) = self.take_finished_send().await {
                return Ok(response);
            }
        }
        let key = AppendKey::of(&request);
        let started = std::time::Instant::now();
        let encoded = self.encode_once(key.clone(), request).await?;
        if encoded.payload.len() <= DETACH_ABOVE_BYTES {
            let in_place = match budget_left(Some(option.soft_ttl()), started) {
                Ok(write_budget) => self.send_encoded(&encoded, write_budget).await,
                Err(too_slow) => Err(too_slow),
            };
            if !matches!(in_place, Err(SendError::SendTooSlow { .. })) {
                return in_place;
            }
        }
        // A large entry's write can sit in the kernel's buffers long after
        // it returns, so its answer gets the transport's 10 s, not
        // openraft's deadline.
        let sender = self.sender();
        let claim = encoded.claim;
        let task = tokio::spawn(async move { sender.send_encoded(&encoded, None).await });
        self.in_flight = Some(InFlightAppend {
            key,
            claim: Some(claim),
            stage: AppendStage::Sending(task),
        });
        self.collect_detached_send().await
    }

    /// Encode a single-entry append on its own task, or wait for the
    /// encoding a dropped attempt at the same append started (#2787).
    async fn encode_once(
        &mut self,
        key: AppendKey,
        request: AppendEntriesRequest<TypeConfig>,
    ) -> Result<EncodedRpc, SendError> {
        // Only this append's own encoding is joined, whatever ran before.
        let encoding_already = matches!(
            &self.in_flight,
            Some(InFlightAppend {
                key: in_flight_key,
                stage: AppendStage::Encoding(_),
                ..
            }) if *in_flight_key == key
        );
        if !encoding_already {
            let sender = self.sender();
            let task =
                tokio::spawn(async move { sender.encode(RaftRpc::AppendEntries(request)).await });
            // The encoding stamps whatever claim the fence holds when it
            // runs; this is the one it would stamp now.
            self.in_flight = Some(InFlightAppend {
                key,
                claim: self.fence.outbound_claim(),
                stage: AppendStage::Encoding(task),
            });
        }
        let joined = match self.in_flight.as_mut() {
            Some(InFlightAppend {
                stage: AppendStage::Encoding(task),
                ..
            }) => task.await,
            _ => return Err(no_append_in_flight()),
        };
        self.in_flight = None;
        joined.map_err(append_task_failed)?
    }

    /// Wait for the detached send to finish and take its outcome. If
    /// openraft drops this wait, the send stays in `self`.
    async fn collect_detached_send(&mut self) -> Result<RaftRpcResponse, SendError> {
        let joined = match self.in_flight.as_mut() {
            Some(InFlightAppend {
                stage: AppendStage::Sending(task),
                ..
            }) => task.await,
            _ => return Err(no_append_in_flight()),
        };
        self.in_flight = None;
        joined.map_err(append_task_failed)?
    }

    /// Take a detached send that has already finished, and its outcome.
    async fn take_finished_send(
        &mut self,
    ) -> Result<Result<RaftRpcResponse, SendError>, tokio::task::JoinError> {
        match self.in_flight.take() {
            Some(InFlightAppend {
                stage: AppendStage::Sending(ref mut task),
                ..
            }) => task.await,
            _ => Ok(Err(no_append_in_flight())),
        }
    }

    /// Send an RPC and read the response.
    ///
    /// The entire operation (any connect and handshake, write and read) is
    /// wrapped in a 10-second timeout to prevent hangs from slow or stalled
    /// peers. openraft also drops this future at its own, shorter deadlines;
    /// that is safe, because the connection in use is dropped with it.
    async fn rpc(&self, rpc: RaftRpc) -> Result<RaftRpcResponse, Unreachable> {
        self.rpc_sized(rpc, None)
            .await
            .map_err(SendError::into_unreachable)
    }

    /// Why this node may not send to the peer now, if it may not: its
    /// transport is quiesced, or a chaos partition blocks the peer.
    async fn refusal(&self) -> Option<Unreachable> {
        if self.node_gate.is_quiesced() {
            return Some(Unreachable::new(&RouterError(
                "node transport quiesced".into(),
            )));
        }
        if self.blocklist.read().await.contains(&self.target_addr) {
            return Some(Unreachable::new(&RouterError(
                "blocked by chaos partition".into(),
            )));
        }
        None
    }

    /// [`Self::rpc`], telling a frame too large to send, or too slow to
    /// send within `send_budget`, apart from a peer that can't be reached,
    /// so an AppendEntries can ask for a smaller batch (#2370, #2783).
    ///
    /// The budget covers encoding the frame and writing it, not dialling
    /// and not waiting for the answer: a follower's fsync and apply are no
    /// reason to send it fewer entries.
    async fn rpc_sized(
        &self,
        rpc: RaftRpc,
        send_budget: Option<std::time::Duration>,
    ) -> Result<RaftRpcResponse, SendError> {
        if let Some(refused) = self.refusal().await {
            return Err(refused.into());
        }
        let encoding = std::time::Instant::now();
        // The budget covers encoding too, which yields while the blocking
        // pool works, so it gets the budget's own timer (#2787). It also
        // covers waiting for the peer's encode slot, so a batch queued
        // behind an abandoned encoding can be asked to shrink one step more
        // than its own size needed; the hint expires after ten attempts, so
        // that costs a little throughput, never progress. Without a budget
        // (a snapshot chunk, a single entry's own encoding task) the
        // encoding runs to the end: its frame is at most the 48 MiB send
        // limit, and the slot queues at most one behind it.
        let encoded = match send_budget {
            Some(budget) => tokio::time::timeout(budget, self.encode(rpc))
                .await
                .map_err(|_| SendError::SendTooSlow { budget })??,
            None => self.encode(rpc).await?,
        };
        let write_budget = budget_left(send_budget, encoding)?;
        self.send_encoded(&encoded, write_budget).await
    }

    /// Stamp `rpc` with this node's recovery claim and encode it for the
    /// wire, refusing a frame too large to send (#2370). A large one is
    /// encoded on the blocking pool ([`encode_envelope`], #2787).
    async fn encode(&self, rpc: RaftRpc) -> Result<EncodedRpc, SendError> {
        // A question reaches no Raft state, so a node that doesn't serve
        // Raft yet (no epoch, or probing) may still ask one (#2397, #2406).
        let claim = if matches!(rpc, RaftRpc::CouncilVoters) {
            self.fence.question_claim()
        } else {
            self.fence.outbound_claim()
        };
        let Some(claim) = claim else {
            return Err(Unreachable::new(&RouterError(
                "recovery fence: this node is not serving raft".into(),
            ))
            .into());
        };
        // JSON to match handle_raft_frame (self-describing; see there). The RPC
        // is wrapped in a `RaftRpcEnvelope` stamped with this node's recovery
        // epoch (C5) so the accept side can fence off a different-epoch peer.
        let envelope = RaftRpcEnvelope {
            compatibility: crate::compatibility::CURRENT,
            sender_recovery_epoch: claim.epoch,
            sender_recovery_id: claim.id,
            rpc,
        };
        let payload = encode_envelope(envelope, &self.encode_slot).await?;
        // A peer drops a frame over MAX_RAFT_RPC_SIZE and closes the
        // connection, which looks like an unreachable peer, so openraft
        // would send the same batch again for ever. Refuse it here instead.
        if payload.len() > RAFT_SEND_LIMIT_BYTES {
            return Err(SendError::TooLarge {
                bytes: payload.len(),
            });
        }
        Ok(EncodedRpc { payload, claim })
    }

    /// Send an encoded RPC and read the answer, all within 10 s, with
    /// `write_budget` bounding the write alone.
    async fn send_encoded(
        &self,
        encoded: &EncodedRpc,
        write_budget: Option<std::time::Duration>,
    ) -> Result<RaftRpcResponse, SendError> {
        if let Some(refused) = self.refusal().await {
            return Err(refused.into());
        }
        // Wrap the entire RPC in a timeout — covers connect, write, and read.
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            self.exchange_on_any_connection(&encoded.payload, write_budget),
        )
        .await
        .map_err(|_| Unreachable::new(&RouterError("rpc timeout (10s)".into())))??;
        if let RaftRpcResponse::Fenced {
            recovery_epoch,
            recovery_id,
        } = response
        {
            let peer = RecoveryClaim {
                epoch: recovery_epoch,
                id: recovery_id,
            };
            if self.fence.observe_peer(peer) {
                crate::diag!(
                    "raft: fenced: peer {} serves recovery epoch {recovery_epoch}, and this \
                     node's council (epoch {}) is either older or a different recovery of the \
                     same epoch",
                    self.target_addr,
                    encoded.claim.epoch
                );
            }
            return Err(Unreachable::new(&RouterError(format!(
                "peer refused the rpc under the recovery fence (its epoch {recovery_epoch})"
            )))
            .into());
        }
        Ok(response)
    }

    /// Ask this peer which nodes are voters in its council, with their
    /// addresses (see [`super::admission`]). A peer on a newer recovery
    /// epoch refuses, and the refusal moves this node's fence.
    pub(crate) async fn council_voters(&self) -> Result<CouncilRoster, Unreachable> {
        match self.rpc(RaftRpc::CouncilVoters).await? {
            RaftRpcResponse::CouncilVoters(voters) => Ok(voters),
            _ => Err(Unreachable::new(&RouterError(
                "unexpected response type".into(),
            ))),
        }
    }

    /// Send `payload` and read the answer: on a pooled connection first,
    /// and if that fails (most often because the peer closed it while it
    /// sat idle), once more on a freshly dialled connection. Sending a Raft
    /// RPC twice is safe: append, vote and snapshot requests are all
    /// idempotent at the receiver.
    async fn exchange_on_any_connection(
        &self,
        payload: &[u8],
        write_budget: Option<std::time::Duration>,
    ) -> Result<RaftRpcResponse, SendError> {
        let check = ReuseCheck {
            current_identity: self.identity.as_ref().map(|identity| identity.snapshot()),
            crl: self.crl.as_ref(),
        };
        if let Some(mut connection) = self.pool.take(&self.peer, &check).await {
            match Self::exchange(&mut connection.stream, payload, write_budget).await {
                Ok(response) => {
                    self.release(connection, &response).await;
                    return Ok(response);
                }
                // Half a frame went out: the connection is dropped, not
                // pooled, and a fresh one wouldn't send any faster.
                Err(error @ SendError::SendTooSlow { .. }) => return Err(error),
                Err(_) => {}
            }
        }
        // No usable pooled connection, or it broke: it was dropped (and so
        // closed) above. Dial a new one.
        let mut connection = self.dial().await?;
        let response = Self::exchange(&mut connection.stream, payload, write_budget).await?;
        self.release(connection, &response).await;
        Ok(response)
    }

    /// Put a connection back after a complete request and response. A
    /// fenced peer closes the connection after refusing, so that one isn't
    /// kept.
    async fn release(&self, connection: RaftConnection, response: &RaftRpcResponse) {
        if !matches!(response, RaftRpcResponse::Fenced { .. }) {
            self.pool.put(&self.peer, connection).await;
        }
    }

    /// Open a new connection to the peer, with an mTLS handshake when the
    /// transport has a connector.
    async fn dial(&self) -> Result<RaftConnection, Unreachable> {
        // Note the identity before the handshake. If it rotates mid-handshake
        // the connection is marked with the old one and retired at its next
        // use, never kept with a certificate older than the mark.
        let presented = self.identity.as_ref().map(|identity| identity.snapshot());
        let tcp = tokio::net::TcpStream::connect(self.target_addr)
            .await
            .map_err(|e| Unreachable::new(&RouterError(format!("connect: {e}"))))?;
        // Small, latency-bound frames: don't let Nagle's algorithm hold one
        // back. Failing to set it only costs latency.
        let _ = tcp.set_nodelay(true);

        match &self.tls {
            Some(connector) => {
                // The pinned server verifier ignores the name, but rustls
                // still requires a syntactically valid one.
                let server_name =
                    rustls::pki_types::ServerName::IpAddress(self.target_addr.ip().into());
                let stream = connector
                    .connect(server_name, tcp)
                    .await
                    .map_err(|e| Unreachable::new(&RouterError(format!("tls: {e}"))))?;
                let peer_chain = stream
                    .get_ref()
                    .1
                    .peer_certificates()
                    .map(|chain| chain.to_vec())
                    .unwrap_or_default();
                Ok(RaftConnection::new(Box::new(stream), presented, peer_chain))
            }
            None => Ok(RaftConnection::new(Box::new(tcp), presented, Vec::new())),
        }
    }

    /// Write one frame and read the response over an established stream.
    ///
    /// The stream is borrowed (`&mut S`), not consumed, so the caller keeps
    /// the connection for its next RPC. `write_budget` bounds the write
    /// only; the wait for the answer is the caller's deadline.
    async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(
        stream: &mut S,
        payload: &[u8],
        write_budget: Option<std::time::Duration>,
    ) -> Result<RaftRpcResponse, SendError> {
        let written = match write_budget {
            Some(budget) => tokio::time::timeout(budget, write_frame(stream, payload))
                .await
                .map_err(|_| SendError::SendTooSlow { budget })?,
            None => write_frame(stream, payload).await,
        };
        written.map_err(|e| Unreachable::new(&RouterError(format!("write: {e}"))))?;

        let resp_payload = read_frame(stream)
            .await
            .ok_or_else(|| Unreachable::new(&RouterError("read response failed".into())))?;

        let envelope: RaftResponseEnvelope = serde_json::from_slice(&resp_payload)
            .map_err(|e| Unreachable::new(&RouterError(format!("deserialize: {e}"))))?;
        envelope
            .compatibility
            .require_current()
            .map_err(|e| Unreachable::new(&RouterError(e.to_string())))?;
        Ok(envelope.response)
    }
}

impl RaftNetwork<TypeConfig> for TcpRaftNetwork {
    async fn append_entries(
        &mut self,
        rpc: AppendEntriesRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<AppendEntriesResponse<u64>, RPCError<u64, CouncilNodeInfo, RaftError<u64>>> {
        let sent = u64::try_from(rpc.entries.len()).unwrap_or(u64::MAX);
        // openraft drops an append at its hard TTL (the heartbeat interval)
        // and sends the same batch again, so a batch that could never be
        // sent in time, on a slow link or a slow CPU, was sent for ever
        // (#2783). A batch not sent within the soft TTL asks for half as
        // many entries instead. The budget covers sending only, so a slow
        // follower fsync doesn't shrink batches. One entry can't shrink, so
        // a send too slow for one deadline outlives openraft's attempts at
        // it instead (#2786).
        if let Some(refused) = self.refusal().await {
            // A fault or a quiesce stops a detached send too.
            self.in_flight = None;
            return Err(RPCError::Unreachable(refused));
        }
        // A detached send carries the recovery claim it was encoded under.
        // If this node's claim has moved since (it was fenced, say), stop
        // it rather than let a joined attempt send the old claim for up to
        // 10 s. The receiver enforces the fence either way.
        let claim = self.fence.outbound_claim();
        if self
            .in_flight
            .as_ref()
            .is_some_and(|in_flight| in_flight.claim != claim)
        {
            self.in_flight = None;
        }
        self.forget_superseded_send(&rpc);
        if sent > 1 && self.in_flight.is_some() {
            // openraft grew the batch back around the entry still sending:
            // ask for that entry alone, so the next attempt joins its send.
            return Err(RPCError::PayloadTooLarge(
                PayloadTooLarge::new_entries_hint(1),
            ));
        }
        let sent_result = if sent == 1 {
            self.append_one(rpc, &option).await
        } else {
            let send_budget = (sent > 1).then(|| option.soft_ttl());
            self.rpc_sized(RaftRpc::AppendEntries(rpc), send_budget)
                .await
        };
        match sent_result {
            Ok(RaftRpcResponse::AppendEntries(resp)) => Ok(resp),
            Ok(_) => Err(RPCError::Unreachable(Unreachable::new(&RouterError(
                "unexpected response type".into(),
            )))),
            // Ask for half the batch. One entry always fits: a write over
            // MAX_ENTRY_BYTES never reaches the log.
            Err(SendError::TooLarge { bytes }) => {
                crate::diag!(
                    "raft: an append of {sent} entries is {bytes} bytes, over the \
                     {RAFT_SEND_LIMIT_BYTES}-byte send limit; asking for a smaller batch"
                );
                Err(RPCError::PayloadTooLarge(
                    PayloadTooLarge::new_entries_hint((sent / 2).max(1)),
                ))
            }
            Err(SendError::SendTooSlow { budget }) => {
                crate::diag!(
                    "raft: an append of {sent} entries wasn't sent within {budget:?}; asking \
                     for a smaller batch"
                );
                Err(RPCError::PayloadTooLarge(
                    PayloadTooLarge::new_entries_hint((sent / 2).max(1)),
                ))
            }
            Err(SendError::Unreachable(e)) => Err(RPCError::Unreachable(e)),
        }
    }

    async fn install_snapshot(
        &mut self,
        rpc: InstallSnapshotRequest<TypeConfig>,
        _option: RPCOption,
    ) -> Result<
        InstallSnapshotResponse<u64>,
        RPCError<u64, CouncilNodeInfo, RaftError<u64, InstallSnapshotError>>,
    > {
        match self.rpc(RaftRpc::InstallSnapshot(rpc)).await {
            Ok(RaftRpcResponse::InstallSnapshot(resp)) => Ok(resp),
            Ok(_) => Err(RPCError::Unreachable(Unreachable::new(&RouterError(
                "unexpected response type".into(),
            )))),
            Err(e) => Err(RPCError::Unreachable(e)),
        }
    }

    async fn vote(
        &mut self,
        rpc: VoteRequest<u64>,
        _option: RPCOption,
    ) -> Result<VoteResponse<u64>, RPCError<u64, CouncilNodeInfo, RaftError<u64>>> {
        match self.rpc(RaftRpc::Vote(rpc)).await {
            Ok(RaftRpcResponse::Vote(resp)) => Ok(resp),
            Ok(_) => Err(RPCError::Unreachable(Unreachable::new(&RouterError(
                "unexpected response type".into(),
            )))),
            Err(e) => Err(RPCError::Unreachable(e)),
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn router_registers_and_routes() {
        let router = InMemoryRaftRouter::new();

        // Unknown target returns Unreachable.
        let err = router.lookup(1, 99).await.err().unwrap();
        assert!(err.to_string().contains("unknown target"));
    }

    #[tokio::test]
    async fn partition_blocks_messages() {
        let router = InMemoryRaftRouter::new();
        router.partition(1, 2).await;

        assert!(router.is_partitioned(1, 2).await);
        assert!(router.is_partitioned(2, 1).await);
        assert!(!router.is_partitioned(1, 3).await);

        let err = router.lookup(1, 2).await.err().unwrap();
        assert!(err.to_string().contains("partitioned"));
    }

    #[tokio::test]
    async fn heal_restores_connectivity() {
        let router = InMemoryRaftRouter::new();
        router.partition(1, 2).await;
        assert!(router.is_partitioned(1, 2).await);

        router.heal().await;
        assert!(!router.is_partitioned(1, 2).await);
        assert!(!router.is_partitioned(2, 1).await);
    }

    #[tokio::test]
    async fn node_transport_gate_refuses_outbound_raft_rpc() {
        let gate = crate::smoker::node_fault::NodeTransportGate::new();
        let network = TcpRaftNetworkFactory::new(1)
            .with_node_gate(gate.clone())
            .new_client(2, &peer_info("127.0.0.1:9".parse().unwrap()))
            .await;
        gate.quiesce();
        let request = VoteRequest::new(openraft::Vote::new(1, 7), None);

        let error = match network.rpc(RaftRpc::Vote(request)).await {
            Ok(_) => panic!("quiesced node must not dial Raft peers"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("node transport quiesced"));
    }

    #[tokio::test]
    async fn unknown_target_returns_error() {
        let router = InMemoryRaftRouter::new();
        let result = router.lookup(1, 42).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn read_frame_never_completes_on_a_stalled_half_frame() {
        // CP11: a peer that sends 2 of the 4 length bytes then stalls would
        // hang read_frame forever without a deadline. Under a short timeout
        // (standing in for RAFT_ACCEPT_DEADLINE) the read is abandoned.
        use tokio::io::AsyncWriteExt;

        let (mut client, mut server) = tokio::io::duplex(64);
        // Write half a length prefix, then hold the connection open by never
        // dropping `client` and never writing more.
        client.write_all(&[0u8, 0u8]).await.unwrap();

        let result = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            read_frame(&mut server),
        )
        .await;
        assert!(
            result.is_err(),
            "a stalled half-frame read must be cut off by the deadline, not return"
        );
    }

    /// O6: a frame spanning several chunks must reassemble byte for byte —
    /// the whole point of the chunked read is that it can't lose or reorder
    /// anything while it grows.
    #[tokio::test]
    async fn read_frame_reassembles_a_multi_chunk_payload() {
        use tokio::io::AsyncWriteExt;

        let payload: Vec<u8> = (0..FRAME_CHUNK_SIZE * 2 + 7)
            .map(|i| (i % 251) as u8)
            .collect();
        let (mut client, mut server) = tokio::io::duplex(4096);
        let writer = tokio::spawn(async move {
            client
                .write_all(&(payload.len() as u32).to_be_bytes())
                .await
                .unwrap();
            client.write_all(&payload).await.unwrap();
            payload
        });

        let read = read_frame(&mut server).await.expect("frame");
        let written = writer.await.unwrap();
        assert_eq!(read, written);
    }

    /// O6: the length prefix is attacker-controlled. Declaring the maximum
    /// and then sending almost nothing must fail on the short read rather
    /// than reserving 64 MiB per connection first.
    #[tokio::test]
    async fn read_frame_does_not_trust_a_declared_length() {
        use tokio::io::AsyncWriteExt;

        let (mut client, mut server) = tokio::io::duplex(1024);
        client
            .write_all(&(MAX_RAFT_RPC_SIZE as u32).to_be_bytes())
            .await
            .unwrap();
        client.write_all(b"ten bytes!").await.unwrap();
        drop(client); // EOF: the rest never arrives.

        assert!(read_frame(&mut server).await.is_none());
    }

    // -- recovery-epoch fence (C5) -------------------------------------------

    fn vote_envelope(sender_recovery_epoch: u64) -> RaftRpcEnvelope {
        RaftRpcEnvelope {
            compatibility: crate::compatibility::CURRENT,
            sender_recovery_epoch,
            sender_recovery_id: None,
            rpc: RaftRpc::Vote(VoteRequest::new(
                openraft::Vote::new(1, 7),
                Some(openraft::LogId::new(
                    openraft::CommittedLeaderId::new(1, 7),
                    0,
                )),
            )),
        }
    }

    /// A snapshot chunk of `len` bytes of JSON text, as the state machine's
    /// snapshot is.
    fn snapshot_chunk(len: usize) -> InstallSnapshotRequest<TypeConfig> {
        let text = br#"{"config":{"key-0042":"value"},"apps":[1,2,3]},"#;
        InstallSnapshotRequest {
            vote: openraft::Vote::new_committed(3, 7),
            meta: Default::default(),
            offset: 4096,
            data: text.iter().copied().cycle().take(len).collect(),
            done: false,
        }
    }

    fn snapshot_envelope(len: usize) -> RaftRpcEnvelope {
        RaftRpcEnvelope {
            compatibility: crate::compatibility::CURRENT,
            sender_recovery_epoch: 0,
            sender_recovery_id: None,
            rpc: RaftRpc::InstallSnapshot(snapshot_chunk(len)),
        }
    }

    /// #2367: `serde_json` writes a `Vec<u8>` as an array of decimal
    /// numbers, about 3.6 bytes of frame per byte of snapshot. The chunk's
    /// bytes travel as base64 instead, a third larger.
    #[test]
    fn an_install_snapshot_frame_is_at_most_a_little_larger_than_its_chunk() {
        let chunk = 64 * 1024;
        let frame = serde_json::to_vec(&snapshot_envelope(chunk)).unwrap();
        assert!(
            frame.len() * 10 <= chunk * 14,
            "a {chunk}-byte chunk made a {}-byte frame",
            frame.len()
        );
    }

    #[test]
    fn an_install_snapshot_chunk_round_trips_through_its_frame() {
        let frame = serde_json::to_vec(&snapshot_envelope(1000)).unwrap();
        let (_, rpc) = decode_envelope(&frame).unwrap();
        let RaftRpc::InstallSnapshot(decoded) = rpc else {
            panic!("decoded another rpc");
        };
        let sent = snapshot_chunk(1000);
        assert_eq!(decoded.data, sent.data);
        assert_eq!(decoded.offset, sent.offset);
        assert_eq!(decoded.vote, sent.vote);
        assert_eq!(decoded.meta, sent.meta);
        assert_eq!(decoded.done, sent.done);
    }

    #[test]
    fn decode_and_admit_refuses_incompatible_formats() {
        let envelope = vote_envelope(0);
        for field in ["protocol", "state"] {
            let mut wrong = serde_json::to_value(&envelope).unwrap();
            wrong["compatibility"][field] = serde_json::json!(99);
            let fence = RecoveryFence::serving(0);
            assert!(decode_and_admit(&serde_json::to_vec(&wrong).unwrap(), &fence).is_none());
        }
    }

    #[test]
    fn a_recovered_node_refuses_an_old_voter_and_names_its_epoch() {
        let payload = serde_json::to_vec(&vote_envelope(0)).unwrap();
        let recovered = RecoveryFence::serving(1);
        let (admission, _) = decode_and_admit(&payload, &recovered).unwrap();
        assert_eq!(
            admission,
            Admission::Refuse {
                newest: RecoveryClaim { epoch: 1, id: None }
            }
        );
        assert!(!recovered.is_fenced());
    }

    #[test]
    fn an_old_voter_contacted_by_a_recovered_node_fences_itself() {
        let payload = serde_json::to_vec(&vote_envelope(1)).unwrap();
        let old = RecoveryFence::serving(0);
        let (admission, _) = decode_and_admit(&payload, &old).unwrap();
        assert_eq!(
            admission,
            Admission::Refuse {
                newest: RecoveryClaim { epoch: 1, id: None }
            }
        );
        assert_eq!(old.snapshot().fenced_by(), Some(1));
    }

    #[test]
    fn same_epoch_rpcs_reach_raft() {
        let payload = serde_json::to_vec(&vote_envelope(0)).unwrap();
        let (admission, rpc) = decode_and_admit(&payload, &RecoveryFence::serving(0)).unwrap();
        assert_eq!(admission, Admission::Serve);
        assert!(matches!(rpc, RaftRpc::Vote(_)));
    }

    /// The #424 split brain, at the transport: an old voter whose peer has
    /// already been fenced must not get a vote out of it, and must come away
    /// fenced too.
    #[tokio::test]
    async fn a_fenced_peer_refuses_and_fences_the_caller() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let fenced_peer = RecoveryFence::new(
            crate::council::fence::FenceSnapshot {
                epoch: 0,
                recovery_id: None,
                state: crate::council::fence::FenceState::Fenced { newer_epoch: 1 },
            },
            None,
        );
        let server_fence = fenced_peer.clone();
        // Serve the refusal by hand: a fenced peer never reaches Raft, so the
        // handler's refusal path needs no `Raft` instance.
        let refusal = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let payload = read_frame(&mut stream).await.unwrap();
            let (admission, _) = decode_and_admit(&payload, &server_fence).unwrap();
            let Admission::Refuse { newest } = admission else {
                panic!("a fenced peer must refuse, got {admission:?}");
            };
            write_response(
                &mut stream,
                RaftRpcResponse::Fenced {
                    recovery_epoch: newest.epoch,
                    recovery_id: newest.id,
                },
            )
            .await;
        });

        let caller = RecoveryFence::serving(0);
        let network = TcpRaftNetworkFactory::new(1)
            .with_fence(caller.clone())
            .new_client(2, &peer_info(address))
            .await;
        let request = VoteRequest::new(openraft::Vote::new(1, 7), None);
        assert!(network.rpc(RaftRpc::Vote(request)).await.is_err());
        refusal.await.unwrap();
        assert_eq!(caller.snapshot().fenced_by(), Some(1));

        // Once fenced, the caller sends nothing at all.
        let request = VoteRequest::new(openraft::Vote::new(1, 7), None);
        let error = match network.rpc(RaftRpc::Vote(request)).await {
            Ok(_) => panic!("a fenced node must not send raft rpcs"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("recovery fence"));
    }

    #[test]
    fn incompatible_or_missing_formats_are_refused_before_raft() {
        let request = serde_json::json!({
            "sender_recovery_epoch": 0,
            "rpc": RaftRpc::Vote(VoteRequest::new(openraft::Vote::new(1, 7), None)),
        });
        let fence = RecoveryFence::serving(0);
        assert!(decode_and_admit(&serde_json::to_vec(&request).unwrap(), &fence).is_none());
    }

    #[test]
    fn decode_and_admit_rejects_a_malformed_frame() {
        assert!(decode_and_admit(b"not json", &RecoveryFence::serving(0)).is_none());
    }

    /// #2370: a batch too big for one frame used to be written anyway; the
    /// receiver dropped it, the sender saw `Unreachable`, and openraft sent
    /// the same batch again for ever. `PayloadTooLarge` makes it send fewer.
    #[tokio::test]
    async fn an_append_too_large_for_a_frame_asks_openraft_for_a_smaller_batch() {
        use openraft::{CommittedLeaderId, Entry, EntryPayload, LogId};
        let entry_bytes = RAFT_SEND_LIMIT_BYTES / 4 + 1024 * 1024;
        let entries: Vec<Entry<TypeConfig>> = (1..=4)
            .map(|index| Entry {
                log_id: LogId::new(CommittedLeaderId::new(1, 1), index),
                payload: EntryPayload::Normal(crate::council::types::RaftRequest::ConfigSet {
                    key: format!("key-{index}"),
                    value: "x".repeat(entry_bytes),
                }),
            })
            .collect();
        // Nothing listens on the discard port: the size check must come
        // before any dial.
        let mut network = TcpRaftNetworkFactory::new(1)
            .new_client(2, &peer_info("127.0.0.1:9".parse().unwrap()))
            .await;
        let request = AppendEntriesRequest {
            vote: openraft::Vote::new_committed(1, 1),
            prev_log_id: None,
            entries,
            leader_commit: None,
        };
        let option = RPCOption::new(Duration::from_secs(10));
        match network.append_entries(request, option).await {
            Err(RPCError::PayloadTooLarge(too_large)) => {
                assert_eq!(too_large.entries_hint(), 2);
            }
            Err(other) => panic!("an oversized batch failed with {other}"),
            Ok(_) => panic!("an oversized batch was answered"),
        }
    }

    /// `count` entries of `bytes` each for an AppendEntries.
    fn entries_of(count: u64, bytes: usize) -> Vec<openraft::Entry<TypeConfig>> {
        use openraft::{CommittedLeaderId, Entry, EntryPayload, LogId};
        (1..=count)
            .map(|index| Entry {
                log_id: LogId::new(CommittedLeaderId::new(1, 1), index),
                payload: EntryPayload::Normal(crate::council::types::RaftRequest::ConfigSet {
                    key: format!("key-{index}"),
                    value: "x".repeat(bytes),
                }),
            })
            .collect()
    }

    /// A peer that accepts connections but never reads from them, with a
    /// small receive buffer: a frame of a few MiB can't finish sending to
    /// it. Counts the connections it accepts.
    async fn deaf_peer() -> (SocketAddr, Arc<AtomicUsize>) {
        let socket =
            socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        socket.set_recv_buffer_size(16 * 1024).unwrap();
        let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
        socket.bind(&any.into()).unwrap();
        socket.listen(16).unwrap();
        socket.set_nonblocking(true).unwrap();
        let listener = tokio::net::TcpListener::from_std(socket.into()).unwrap();
        let address = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                held.push(stream);
            }
        });
        (address, accepted)
    }

    /// A healthy peer that reads every append and answers it, `delay`
    /// later: a follower whose fsync and apply take that long.
    async fn slow_answering_peer(delay: Duration) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    while read_frame(&mut stream).await.is_some() {
                        tokio::time::sleep(delay).await;
                        let response =
                            RaftRpcResponse::AppendEntries(AppendEntriesResponse::Success);
                        write_response(&mut stream, response).await;
                    }
                });
            }
        });
        address
    }

    /// What openraft's replication task sees when it sends an append: the
    /// RPC runs under a timeout of its hard TTL.
    type TimedAppend = Result<
        Result<AppendEntriesResponse<u64>, RPCError<u64, CouncilNodeInfo, RaftError<u64>>>,
        tokio::time::error::Elapsed,
    >;

    async fn client_for(address: SocketAddr) -> TcpRaftNetwork {
        TcpRaftNetworkFactory::new(1)
            .new_client(2, &peer_info(address))
            .await
    }

    async fn append(
        network: &mut TcpRaftNetwork,
        entries: Vec<openraft::Entry<TypeConfig>>,
        hard_ttl: Duration,
    ) -> TimedAppend {
        let request = AppendEntriesRequest {
            vote: openraft::Vote::new_committed(1, 1),
            prev_log_id: None,
            entries,
            leader_commit: None,
        };
        let option = RPCOption::new(hard_ttl);
        tokio::time::timeout(hard_ttl, network.append_entries(request, option)).await
    }

    /// The hint an append came back with, or a panic naming what it got.
    fn entries_hint(result: TimedAppend) -> u64 {
        match result {
            Ok(Err(RPCError::PayloadTooLarge(too_large))) => too_large.entries_hint(),
            Ok(Err(other)) => panic!("the append failed with {other}"),
            Ok(Ok(_)) => panic!("the append was answered"),
            Err(_) => panic!("openraft's timeout fired first, so it would send the batch again"),
        }
    }

    /// #2783: openraft gives an AppendEntries `heartbeat_interval` to finish
    /// and, when it doesn't, sends the same batch again. A batch that could
    /// never be sent in that time (a slow link, or a slow CPU encoding
    /// megabytes of JSON) was sent for ever. Missing the soft deadline while
    /// sending now asks for half the batch, as a frame too large does.
    #[tokio::test]
    async fn an_append_that_cannot_be_sent_before_its_deadline_asks_for_a_smaller_batch() {
        let (address, _) = deaf_peer().await;
        let mut network = client_for(address).await;
        let sent = append(
            &mut network,
            entries_of(4, 2 * 1024 * 1024),
            Duration::from_secs(1),
        );
        assert_eq!(entries_hint(sent.await), 2);
    }

    /// An encoding slower than the whole deadline still answers with a
    /// smaller batch, not openraft's timeout. The send budget's timer (the
    /// soft TTL, 30 ms here) runs inside the RPC and fires well before
    /// openraft's 40 ms. 32 MiB of JSON takes far longer than 40 ms to
    /// encode in a test build.
    #[tokio::test]
    async fn an_encoding_slower_than_the_whole_deadline_still_asks_for_a_smaller_batch() {
        let (address, _) = deaf_peer().await;
        let mut network = client_for(address).await;
        let sent = append(
            &mut network,
            entries_of(2, 16 * 1024 * 1024),
            Duration::from_millis(40),
        );
        assert_eq!(entries_hint(sent.await), 1);
    }

    /// #2787: an append of megabytes took 51 ms to encode as JSON on a fast
    /// core, and 280-430 ms on a slow one under coverage, all of it on the
    /// runtime worker polling the RPC; every task queued on that worker
    /// waited. The encoding now runs on tokio's blocking pool. An append
    /// over the send limit ends as soon as it's encoded, before any network
    /// I/O could yield, so the first poll shows where the encoding ran.
    #[test]
    fn a_large_append_is_encoded_on_the_blocking_pool() {
        let entry_bytes = RAFT_SEND_LIMIT_BYTES / 4 + 1024 * 1024;
        let request = AppendEntriesRequest {
            vote: openraft::Vote::new_committed(1, 1),
            prev_log_id: None,
            entries: entries_of(4, entry_bytes),
            leader_commit: None,
        };
        let sent = crate::off_runtime::assert_runs_on_blocking_pool(async move {
            let mut network = client_for("127.0.0.1:9".parse().unwrap()).await;
            let option = RPCOption::new(Duration::from_secs(10));
            network.append_entries(request, option).await
        });
        assert!(
            matches!(sent, Err(RPCError::PayloadTooLarge(_))),
            "an append over the send limit got {sent:?}"
        );
    }

    /// An encoding on the blocking pool can't be stopped, so each attempt
    /// openraft abandons leaves one running. That encoding must keep the
    /// peer's slot until it finishes, after its attempt has given up, so
    /// later attempts start none beside it (review of #2787). The test
    /// latches the encoding so it can't finish until the checks are done,
    /// and first shows that attempts start nothing while the slot is busy.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn abandoned_encodings_to_one_peer_do_not_pile_up() {
        let (address, _) = deaf_peer().await;
        let mut network = client_for(address).await;
        let entries = entries_of(3, 1024 * 1024);
        let started = |network: &TcpRaftNetwork| {
            network
                .encode_slot
                .started
                .load(std::sync::atomic::Ordering::SeqCst)
        };
        let busy = std::sync::Arc::clone(&network.encode_slot.permit)
            .acquire_owned()
            .await
            .unwrap();
        for _ in 0..4 {
            let _ = append(&mut network, entries.clone(), Duration::from_millis(10)).await;
        }
        assert_eq!(
            started(&network),
            0,
            "no encoding starts while the slot is busy"
        );
        drop(busy);

        let latch = std::sync::Arc::clone(&network.encode_slot.latch);
        let latched = latch.lock().await;
        let _ = append(&mut network, entries.clone(), Duration::from_millis(10)).await;
        assert_eq!(started(&network), 1, "a free slot starts one encoding");
        assert_eq!(
            network.encode_slot.permit.available_permits(),
            0,
            "the abandoned encoding must still hold the slot"
        );
        for _ in 0..4 {
            let _ = append(&mut network, entries.clone(), Duration::from_millis(10)).await;
        }
        assert_eq!(started(&network), 1, "nothing may start beside it");
        drop(latched);
        let released = tokio::time::timeout(Duration::from_secs(30), async {
            while network.encode_slot.permit.available_permits() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(released.is_ok(), "the finished encoding must free the slot");
    }

    /// Every client openraft builds for one peer (one for appends, one for
    /// snapshots, new ones when a stream restarts) shares the peer's encode
    /// slot; another peer has its own (review of #2787).
    #[tokio::test]
    async fn every_client_for_a_peer_shares_its_encode_slot() {
        let mut factory = TcpRaftNetworkFactory::new(1);
        let one = peer_info("127.0.0.1:9".parse().unwrap());
        let other = CouncilNodeInfo {
            addr: "127.0.0.1:10".parse().unwrap(),
            name: "other".into(),
        };
        let first = factory.new_client(2, &one).await;
        let second = factory.new_client(2, &one).await;
        let elsewhere = factory.new_client(3, &other).await;
        assert!(std::sync::Arc::ptr_eq(
            &first.encode_slot.permit,
            &second.encode_slot.permit
        ));
        assert!(!std::sync::Arc::ptr_eq(
            &first.encode_slot.permit,
            &elsewhere.encode_slot.permit
        ));
    }

    /// Whether the first poll of decoding `frame` finishes while the
    /// blocking pool's only thread is busy: it does when it runs in place.
    fn decoded_in_place(frame: Vec<u8>) -> bool {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (holding_tx, holding_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let occupant = tokio::task::spawn_blocking(move || {
                holding_tx.send(()).unwrap();
                let _ = release_rx.recv();
            });
            holding_rx.await.unwrap();
            let mut decoding = std::pin::pin!(decode_frame(frame));
            let first = futures_util::poll!(decoding.as_mut());
            release_tx.send(()).unwrap();
            occupant.await.unwrap();
            let (ready, decoded) = match first {
                std::task::Poll::Ready(decoded) => (true, decoded),
                std::task::Poll::Pending => (false, decoding.await),
            };
            assert!(decoded.is_some(), "the frame must decode");
            ready
        })
    }

    /// #2836: a follower decoded every frame, up to 64 MiB of JSON, on the
    /// runtime worker serving the connection. A large frame now decodes on
    /// the blocking pool; heartbeats, votes and small commits stay in place.
    #[test]
    fn only_large_frames_are_decoded_on_the_blocking_pool() {
        let frame = |rpc| serde_json::to_vec(&envelope_of(rpc)).unwrap();
        let heartbeat = frame(RaftRpc::AppendEntries(append_request_of(Vec::new())));
        let vote = frame(RaftRpc::Vote(VoteRequest::new(
            openraft::Vote::new(2, 1),
            None,
        )));
        let small = frame(RaftRpc::AppendEntries(append_request_of(entries_of(
            1, 100,
        ))));
        let large = frame(RaftRpc::AppendEntries(append_request_of(entries_of(
            1,
            1024 * 1024,
        ))));
        assert!(decoded_in_place(heartbeat));
        assert!(decoded_in_place(vote));
        assert!(decoded_in_place(small));
        assert!(!decoded_in_place(large));
    }

    /// Whether the first poll of `envelope`'s encoding finishes while the
    /// blocking pool's only thread is busy: it does when the encoding runs
    /// in place.
    fn encoded_in_place(envelope: RaftRpcEnvelope) -> bool {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (holding_tx, holding_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let occupant = tokio::task::spawn_blocking(move || {
                holding_tx.send(()).unwrap();
                let _ = release_rx.recv();
            });
            holding_rx.await.unwrap();
            let slot = EncodeSlot::new();
            let mut encoding = std::pin::pin!(encode_envelope(envelope, &slot));
            let ready = futures_util::poll!(encoding.as_mut()).is_ready();
            release_tx.send(()).unwrap();
            occupant.await.unwrap();
            if !ready {
                assert!(encoding.await.is_ok(), "the envelope must encode");
            }
            ready
        })
    }

    fn envelope_of(rpc: RaftRpc) -> RaftRpcEnvelope {
        RaftRpcEnvelope {
            compatibility: crate::compatibility::CURRENT,
            sender_recovery_epoch: 0,
            sender_recovery_id: None,
            rpc,
        }
    }

    /// Heartbeats, votes and small commits are encoded in place, so a busy
    /// blocking pool can't stall them; only a large append goes to the
    /// pool (review of #2787). This tests `encode_envelope`, where the
    /// choice is made: `append_one` still runs a single entry's encoding
    /// on a task of its own, which a small entry passes through quickly.
    #[test]
    fn only_large_appends_are_encoded_on_the_blocking_pool() {
        let heartbeat = append_request_of(Vec::new());
        let vote = VoteRequest::new(openraft::Vote::new(2, 1), None);
        let small = append_request_of(entries_of(1, 100));
        let large = append_request_of(entries_of(1, 1024 * 1024));
        assert!(encoded_in_place(envelope_of(RaftRpc::AppendEntries(
            heartbeat
        ))));
        assert!(encoded_in_place(envelope_of(RaftRpc::Vote(vote))));
        assert!(encoded_in_place(envelope_of(RaftRpc::AppendEntries(small))));
        assert!(!encoded_in_place(envelope_of(RaftRpc::AppendEntries(
            large
        ))));
    }

    fn append_request_of(
        entries: Vec<openraft::Entry<TypeConfig>>,
    ) -> AppendEntriesRequest<TypeConfig> {
        AppendEntriesRequest {
            vote: openraft::Vote::new_committed(1, 1),
            prev_log_id: None,
            entries,
            leader_commit: None,
        }
    }

    /// A single large entry's encoding runs on the blocking pool too
    /// (review of #2787); `encode_once_takes_the_pool_only_for_a_large_entry`
    /// covers the small case.
    #[test]
    fn a_single_large_entry_is_encoded_on_the_blocking_pool() {
        let request = append_request_of(entries_of(1, 1024 * 1024));
        crate::off_runtime::assert_runs_on_blocking_pool(async move {
            let network = client_for("127.0.0.1:9".parse().unwrap()).await;
            assert!(
                network
                    .encode(RaftRpc::AppendEntries(request))
                    .await
                    .is_ok()
            );
        });
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn encode_once_takes_the_pool_only_for_a_large_entry() {
        let mut network = client_for("127.0.0.1:9".parse().unwrap()).await;
        let started = |network: &TcpRaftNetwork| {
            network
                .encode_slot
                .started
                .load(std::sync::atomic::Ordering::SeqCst)
        };
        let small = append_request_of(entries_of(1, 100));
        let encoded = network.encode_once(AppendKey::of(&small), small).await;
        assert!(encoded.is_ok());
        assert_eq!(started(&network), 0, "a small entry is encoded in place");
        let large = append_request_of(entries_of(1, 1024 * 1024));
        let encoded = network.encode_once(AppendKey::of(&large), large).await;
        assert!(encoded.is_ok());
        assert_eq!(started(&network), 1, "a large one on the pool");
    }

    /// The deadline covers sending only. A follower whose fsync and apply
    /// take most of the heartbeat interval, past the soft TTL but inside
    /// the hard one, answers a whole batch in time and must not be cut down
    /// to one entry an append. Scaled up (1.7 s of a 2 s deadline, against
    /// 130 ms of 150) so a loaded test host can't eat the margin.
    #[tokio::test]
    async fn a_peer_that_answers_slowly_but_in_time_gets_the_whole_batch() {
        let address = slow_answering_peer(Duration::from_millis(1700)).await;
        let mut network = client_for(address).await;
        let answered = append(&mut network, entries_of(5, 16), Duration::from_secs(2)).await;
        assert!(
            matches!(answered, Ok(Ok(AppendEntriesResponse::Success))),
            "a peer that answered in 1.7 s of 2 s got {answered:?}"
        );
    }

    /// A half-sent frame leaves its connection unusable, so an abandoned
    /// append must not put it back in the pool: the next append dials anew.
    ///
    /// The deadline is long enough that encoding 8 MiB, slow in a test
    /// build on a loaded or slow core, can't use it up before the dial;
    /// that left no connection at all. And the peer counts a connection
    /// only when its accept loop gets to it, which can be after the
    /// append has given up (the kernel completes the handshake by
    /// itself), so the test waits for the count rather than reading it
    /// once. A pooled, reused connection would never reach two.
    #[tokio::test]
    async fn an_abandoned_append_is_not_pooled_and_the_next_one_redials() {
        let (address, accepted) = deaf_peer().await;
        let mut network = client_for(address).await;
        for _ in 0..2 {
            let sent = append(
                &mut network,
                entries_of(4, 2 * 1024 * 1024),
                Duration::from_secs(4),
            );
            assert_eq!(entries_hint(sent.await), 2);
        }
        let both_accepted = tokio::time::timeout(Duration::from_secs(10), async {
            while accepted.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(
            both_accepted.is_ok(),
            "the second append must dial a connection of its own, got {}",
            accepted.load(Ordering::SeqCst)
        );
        assert_eq!(accepted.load(Ordering::SeqCst), 2);
    }

    /// What a test peer got whole: the leader's term, how many entries,
    /// and the last one's index.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Got {
        term: u64,
        entries: usize,
        last: Option<u64>,
    }

    #[derive(Debug, Clone, Copy)]
    enum PeerBehaviour {
        /// Reads at about 8 MB/s through a small receive buffer, and
        /// answers every append it gets whole.
        SlowReader,
        /// Like `SlowReader`, but closes the connection instead of
        /// answering the first append it gets whole.
        SlowReaderFailsFirst,
        /// Reads at full speed, but never answers on a connection it
        /// accepted in its first `silence`: a brief partition.
        SilentFor(Duration),
        /// Reads at full speed, and answers each append `delay` after it
        /// got it whole: a kernel that took the whole frame at once, and a
        /// link still delivering it.
        AnswersAfter(Duration),
    }

    impl PeerBehaviour {
        fn reads_slowly(self) -> bool {
            matches!(self, Self::SlowReader | Self::SlowReaderFailsFirst)
        }
    }

    struct TestPeer {
        address: SocketAddr,
        got: Arc<std::sync::Mutex<Vec<Got>>>,
        accepted: Arc<AtomicUsize>,
    }

    async fn test_peer(behaviour: PeerBehaviour) -> TestPeer {
        let socket =
            socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        if behaviour.reads_slowly() {
            socket.set_recv_buffer_size(16 * 1024).unwrap();
        }
        let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
        socket.bind(&any.into()).unwrap();
        socket.listen(16).unwrap();
        socket.set_nonblocking(true).unwrap();
        let listener = tokio::net::TcpListener::from_std(socket.into()).unwrap();
        let address = listener.local_addr().unwrap();
        let got = Arc::new(std::sync::Mutex::new(Vec::new()));
        let accepted = Arc::new(AtomicUsize::new(0));
        let failed_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let started = tokio::time::Instant::now();
        let (record, count) = (Arc::clone(&got), Arc::clone(&accepted));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                let deaf = matches!(behaviour, PeerBehaviour::SilentFor(silence) if started.elapsed() < silence);
                let (record, failed_once) = (Arc::clone(&record), Arc::clone(&failed_once));
                tokio::spawn(serve_test_connection(
                    stream,
                    behaviour,
                    deaf,
                    record,
                    failed_once,
                ));
            }
        });
        TestPeer {
            address,
            got,
            accepted,
        }
    }

    async fn serve_test_connection(
        mut stream: tokio::net::TcpStream,
        behaviour: PeerBehaviour,
        deaf: bool,
        record: Arc<std::sync::Mutex<Vec<Got>>>,
        failed_once: Arc<std::sync::atomic::AtomicBool>,
    ) {
        let slow = behaviour.reads_slowly();
        loop {
            let mut length = [0u8; 4];
            if stream.read_exact(&mut length).await.is_err() {
                return;
            }
            let length = u32::from_be_bytes(length) as usize;
            let mut payload = vec![0u8; length];
            let mut filled = 0;
            while filled < length {
                let want = (length - filled).min(16 * 1024);
                match stream.read(&mut payload[filled..filled + want]).await {
                    Ok(0) | Err(_) => return,
                    Ok(read) => filled += read,
                }
                if slow {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
            let (_, rpc) = decode_and_admit(&payload, &RecoveryFence::serving(0)).unwrap();
            if let RaftRpc::AppendEntries(request) = rpc {
                record.lock().unwrap().push(Got {
                    term: request.vote.leader_id().term,
                    entries: request.entries.len(),
                    last: request.entries.last().map(|entry| entry.log_id.index),
                });
            }
            if deaf {
                continue;
            }
            if matches!(behaviour, PeerBehaviour::SlowReaderFailsFirst)
                && !failed_once.swap(true, Ordering::SeqCst)
            {
                return;
            }
            if let PeerBehaviour::AnswersAfter(delay) = behaviour {
                tokio::time::sleep(delay).await;
            }
            let response = RaftRpcResponse::AppendEntries(AppendEntriesResponse::Success);
            write_response(&mut stream, response).await;
        }
    }

    /// One attempt at `request`, the way openraft's replication task makes
    /// it: under a 150 ms deadline.
    async fn attempt(
        network: &mut TcpRaftNetwork,
        request: &AppendEntriesRequest<TypeConfig>,
    ) -> TimedAppend {
        let option = RPCOption::new(Duration::from_millis(150));
        let hard_ttl = option.hard_ttl();
        tokio::time::timeout(hard_ttl, network.append_entries(request.clone(), option)).await
    }

    /// Attempt `request` again after every failure, as openraft does, until
    /// it is answered or `give_up` passes.
    async fn append_until_answered(
        network: &mut TcpRaftNetwork,
        request: &AppendEntriesRequest<TypeConfig>,
        give_up: Duration,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + give_up;
        while tokio::time::Instant::now() < deadline {
            if matches!(
                attempt(network, request).await,
                Ok(Ok(AppendEntriesResponse::Success))
            ) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    fn log_id(term: u64, index: u64) -> openraft::LogId<u64> {
        openraft::LogId::new(openraft::CommittedLeaderId::new(term, 1), index)
    }

    /// An append from the leader of `term`, after `prev`, of one entry of
    /// `bytes` at `prev + 1`.
    fn one_entry(term: u64, prev: u64, bytes: usize) -> AppendEntriesRequest<TypeConfig> {
        let entry = openraft::Entry {
            log_id: log_id(1, prev + 1),
            payload: openraft::EntryPayload::Normal(
                crate::council::types::RaftRequest::ConfigSet {
                    key: format!("key-{}", prev + 1),
                    value: "x".repeat(bytes),
                },
            ),
        };
        AppendEntriesRequest {
            vote: openraft::Vote::new_committed(term, 1),
            prev_log_id: (prev > 0).then(|| log_id(1, prev)),
            entries: vec![entry],
            leader_commit: None,
        }
    }

    /// A heartbeat from the leader of `term`, after `prev`.
    fn heartbeat(term: u64, prev: u64) -> AppendEntriesRequest<TypeConfig> {
        AppendEntriesRequest {
            vote: openraft::Vote::new_committed(term, 1),
            prev_log_id: (prev > 0).then(|| log_id(1, prev)),
            entries: Vec::new(),
            leader_commit: None,
        }
    }

    /// Make one attempt at a large entry, and check that it left its send
    /// in flight, so a test that then stops it stops a real send.
    async fn start_detached_send(
        network: &mut TcpRaftNetwork,
        request: &AppendEntriesRequest<TypeConfig>,
    ) {
        let _ = attempt(network, request).await;
        // An encoding slower than one attempt leaves the entry in the
        // Encoding stage, and openraft's next attempt carries it on: do the
        // same until the send is under way.
        let give_up = tokio::time::Instant::now() + Duration::from_secs(30);
        while is_still_encoding(network) && tokio::time::Instant::now() < give_up {
            let _ = attempt(network, request).await;
        }
        assert!(
            matches!(
                &network.in_flight,
                Some(InFlightAppend {
                    stage: AppendStage::Sending(_),
                    ..
                })
            ),
            "the large entry's send must be in flight"
        );
    }

    fn is_still_encoding(network: &TcpRaftNetwork) -> bool {
        matches!(
            &network.in_flight,
            Some(InFlightAppend {
                stage: AppendStage::Encoding(_),
                ..
            })
        )
    }

    /// The single entries `got` holds: `Got`s of one entry.
    fn single_entries(peer: &TestPeer) -> Vec<Got> {
        let got = peer.got.lock().unwrap();
        got.iter().filter(|got| got.entries == 1).cloned().collect()
    }

    /// Wait, up to a hang guard, until the detached send has finished,
    /// rather than sleep for as long as a send usually takes: on a loaded
    /// host the slow peers read far slower than their 8 MB/s.
    async fn wait_until_the_send_finishes(network: &TcpRaftNetwork) {
        let finished = tokio::time::timeout(Duration::from_secs(30), async {
            while !matches!(
                &network.in_flight,
                Some(InFlightAppend {
                    stage: AppendStage::Sending(task),
                    ..
                }) if task.is_finished()
            ) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(finished.is_ok(), "the detached send never finished");
    }

    /// 4 MiB: at the slow peers' 8 MB/s, half a second, more than three of
    /// openraft's deadlines.
    const LARGE: usize = 4 * 1024 * 1024;

    /// Long enough for a 4 MiB send to a slow peer to have finished, had
    /// anything let it carry on.
    const OUTLAST_A_SEND: Duration = Duration::from_millis(1500);

    /// #2786: one entry can't be split into a smaller batch, and openraft
    /// drops every append at 150 ms and sends it again from the first byte.
    /// An entry that took longer than that to cross the link never arrived.
    /// Its send now carries on between openraft's attempts, and a later
    /// attempt at the same append collects the answer.
    #[tokio::test]
    async fn a_single_entry_too_slow_for_one_deadline_arrives_over_several() {
        let peer = test_peer(PeerBehaviour::SlowReader).await;
        let mut network = client_for(peer.address).await;
        let request = one_entry(1, 0, LARGE);
        assert!(
            append_until_answered(&mut network, &request, Duration::from_secs(10)).await,
            "the entry never arrived"
        );
        let got = peer.got.lock().unwrap().clone();
        assert_eq!(got.len(), 1, "sent once, whole: {got:?}");
    }

    /// A small entry sent while the follower is briefly unreachable must
    /// reach it soon after the partition heals, on a fresh connection, not
    /// wait out a send stuck on the old one (review of #2786).
    #[tokio::test]
    async fn a_small_entry_arrives_soon_after_a_brief_partition_heals() {
        let peer = test_peer(PeerBehaviour::SilentFor(Duration::from_secs(1))).await;
        let mut network = client_for(peer.address).await;
        let request = one_entry(1, 0, 16);
        let started = tokio::time::Instant::now();
        assert!(
            append_until_answered(&mut network, &request, Duration::from_secs(4)).await,
            "the entry wasn't answered within 4 s of a 1 s partition"
        );
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    /// `leader_commit` moves between openraft's attempts at one append; an
    /// attempt with a newer one still joins the send under way.
    #[tokio::test]
    async fn an_attempt_with_a_newer_commit_index_joins_the_send() {
        let peer = test_peer(PeerBehaviour::SlowReader).await;
        let mut network = client_for(peer.address).await;
        let request = one_entry(1, 0, LARGE);
        start_detached_send(&mut network, &request).await;
        let mut later = request.clone();
        later.leader_commit = Some(log_id(1, 1));
        assert!(append_until_answered(&mut network, &later, Duration::from_secs(10)).await);
        let got = peer.got.lock().unwrap().clone();
        assert_eq!(got.len(), 1, "one send, joined: {got:?}");
    }

    /// The same entry under another leader's vote is another append: it
    /// gets a fresh send, and the old one is stopped.
    #[tokio::test]
    async fn the_same_entry_under_a_new_vote_gets_a_fresh_send() {
        let peer = test_peer(PeerBehaviour::SlowReader).await;
        let mut network = client_for(peer.address).await;
        start_detached_send(&mut network, &one_entry(1, 0, LARGE)).await;
        let newer = one_entry(2, 0, LARGE);
        assert!(append_until_answered(&mut network, &newer, Duration::from_secs(10)).await);
        tokio::time::sleep(OUTLAST_A_SEND).await;
        let got = peer.got.lock().unwrap().clone();
        assert!(
            got.iter().all(|got| got.term == 2),
            "the old vote's send must have stopped: {got:?}"
        );
    }

    /// A different entry gets its own send, and the old entry's is stopped.
    #[tokio::test]
    async fn a_different_entry_stops_the_old_send() {
        let peer = test_peer(PeerBehaviour::SlowReader).await;
        let mut network = client_for(peer.address).await;
        start_detached_send(&mut network, &one_entry(1, 0, LARGE)).await;
        let next = one_entry(1, 1, 16);
        assert!(append_until_answered(&mut network, &next, Duration::from_secs(10)).await);
        tokio::time::sleep(OUTLAST_A_SEND).await;
        let got = peer.got.lock().unwrap().clone();
        assert_eq!(
            got,
            vec![Got {
                term: 1,
                entries: 1,
                last: Some(2)
            }],
            "only the second entry may have arrived"
        );
    }

    /// A batch from the same place in the same leader's log starts with
    /// the entry still sending: openraft grows the batch back around it
    /// once its smaller-batch hint expires. That mustn't restart the send
    /// from its first byte; the batch is asked for the entry alone, which
    /// then joins (delta review of #2786).
    #[tokio::test]
    async fn a_batch_from_the_same_place_keeps_the_send() {
        let peer = test_peer(PeerBehaviour::SlowReader).await;
        let mut network = client_for(peer.address).await;
        let request = one_entry(1, 0, LARGE);
        start_detached_send(&mut network, &request).await;
        let mut batch = request.clone();
        batch.entries.extend(one_entry(1, 1, 16).entries);
        match attempt(&mut network, &batch).await {
            Ok(Err(RPCError::PayloadTooLarge(too_large))) => {
                assert_eq!(too_large.entries_hint(), 1);
            }
            other => panic!("the batch got {other:?}"),
        }
        assert!(
            network.in_flight.is_some(),
            "the batch must not stop the send"
        );
        assert!(append_until_answered(&mut network, &request, Duration::from_secs(10)).await);
        assert_eq!(single_entries(&peer).len(), 1, "the entry was sent once");
    }

    /// A batch that arrives after the entry's send has finished is still
    /// asked for the entry alone, and the stored answer then serves it.
    #[tokio::test]
    async fn a_batch_after_the_send_finished_is_deflected_to_the_stored_answer() {
        let peer = test_peer(PeerBehaviour::SlowReader).await;
        let mut network = client_for(peer.address).await;
        let request = one_entry(1, 0, LARGE);
        start_detached_send(&mut network, &request).await;
        wait_until_the_send_finishes(&network).await;
        let mut batch = request.clone();
        batch.entries.extend(one_entry(1, 1, 16).entries);
        match attempt(&mut network, &batch).await {
            Ok(Err(RPCError::PayloadTooLarge(too_large))) => {
                assert_eq!(too_large.entries_hint(), 1);
            }
            other => panic!("the batch got {other:?}"),
        }
        let answered = attempt(&mut network, &request).await;
        assert!(
            matches!(answered, Ok(Ok(AppendEntriesResponse::Success))),
            "got {answered:?}"
        );
        assert_eq!(single_entries(&peer).len(), 1, "the entry was sent once");
    }

    /// A batch from another place in the log means openraft has moved on:
    /// the send stops.
    #[tokio::test]
    async fn a_batch_from_another_place_stops_the_send() {
        let peer = test_peer(PeerBehaviour::SlowReader).await;
        let mut network = client_for(peer.address).await;
        start_detached_send(&mut network, &one_entry(1, 0, LARGE)).await;
        let mut batch = one_entry(1, 1, 16);
        batch.entries.extend(one_entry(1, 2, 16).entries);
        let _ = attempt(&mut network, &batch).await;
        assert!(network.in_flight.is_none(), "the batch must stop the send");
        tokio::time::sleep(OUTLAST_A_SEND).await;
        assert!(
            single_entries(&peer).is_empty(),
            "the stopped entry must not arrive"
        );
    }

    /// A send detached under one recovery claim stops once this node's
    /// claim moves, here because a peer on a newer epoch fenced it.
    #[tokio::test]
    async fn a_send_stops_when_this_nodes_recovery_claim_moves() {
        let peer = test_peer(PeerBehaviour::SlowReader).await;
        let fence = RecoveryFence::serving(0);
        let mut factory = TcpRaftNetworkFactory::new(1).with_fence(fence.clone());
        let mut network = factory.new_client(2, &peer_info(peer.address)).await;
        let request = one_entry(1, 0, LARGE);
        start_detached_send(&mut network, &request).await;
        assert!(fence.observe_peer(RecoveryClaim { epoch: 1, id: None }));
        let _ = attempt(&mut network, &request).await;
        assert!(
            network.in_flight.is_none(),
            "a send under the old claim must stop"
        );
        tokio::time::sleep(OUTLAST_A_SEND).await;
        assert!(
            single_entries(&peer).is_empty(),
            "the old claim's frame must not arrive"
        );
    }

    /// A heartbeat that doesn't yet cover the entry, which openraft can
    /// send between attempts, keeps its send.
    #[tokio::test]
    async fn a_heartbeat_behind_the_entry_keeps_its_send() {
        let peer = test_peer(PeerBehaviour::SlowReader).await;
        let mut network = client_for(peer.address).await;
        let request = one_entry(1, 0, LARGE);
        start_detached_send(&mut network, &request).await;
        let _ = attempt(&mut network, &heartbeat(1, 0)).await;
        assert!(
            network.in_flight.is_some(),
            "the heartbeat must keep the send"
        );
        assert!(append_until_answered(&mut network, &request, Duration::from_secs(10)).await);
        assert_eq!(single_entries(&peer).len(), 1, "the entry was sent once");
    }

    /// A heartbeat at the entry means the follower has it: the send stops.
    #[tokio::test]
    async fn a_heartbeat_at_the_entry_stops_its_send() {
        let peer = test_peer(PeerBehaviour::SlowReader).await;
        let mut network = client_for(peer.address).await;
        start_detached_send(&mut network, &one_entry(1, 0, LARGE)).await;
        let _ = attempt(&mut network, &heartbeat(1, 1)).await;
        assert!(
            network.in_flight.is_none(),
            "the heartbeat must stop the send"
        );
    }

    /// A send that finished with an answer while nobody waited serves it to
    /// the next attempt at once, without sending again.
    #[tokio::test]
    async fn an_answer_that_arrived_while_nobody_waited_is_served_at_once() {
        let peer = test_peer(PeerBehaviour::SlowReader).await;
        let mut network = client_for(peer.address).await;
        let request = one_entry(1, 0, LARGE);
        start_detached_send(&mut network, &request).await;
        wait_until_the_send_finishes(&network).await;
        let asked = tokio::time::Instant::now();
        let answered = attempt(&mut network, &request).await;
        assert!(
            matches!(answered, Ok(Ok(AppendEntriesResponse::Success))),
            "got {answered:?}"
        );
        assert!(asked.elapsed() < Duration::from_millis(50));
        assert_eq!(single_entries(&peer).len(), 1, "the entry was sent once");
    }

    /// A single entry slower to encode than openraft's deadline is encoded
    /// once: the encoding runs on its own task, carries on between
    /// openraft's attempts, and a later attempt picks it up and sends it
    /// (#2787, and the review of #2786's double encoding).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_single_entry_slower_to_encode_than_the_deadline_is_encoded_once() {
        let peer = test_peer(PeerBehaviour::AnswersAfter(Duration::ZERO)).await;
        let mut network = client_for(peer.address).await;
        // 40 MiB: far longer than 10 ms to encode in a test build.
        let request = one_entry(1, 0, 40 * 1024 * 1024);
        let give_up = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut answered = false;
        while !answered && tokio::time::Instant::now() < give_up {
            let option = RPCOption::new(Duration::from_millis(10));
            let hard_ttl = option.hard_ttl();
            let sent = network.append_entries(request.clone(), option);
            answered = matches!(
                tokio::time::timeout(hard_ttl, sent).await,
                Ok(Ok(AppendEntriesResponse::Success))
            );
        }
        assert!(answered, "the entry never got through");
        assert_eq!(
            network
                .encode_slot
                .started
                .load(std::sync::atomic::Ordering::Relaxed),
            1,
            "encoded once"
        );
        assert_eq!(single_entries(&peer).len(), 1, "sent once");
    }

    /// Put `network` in the Encoding stage for `request`: the test holds
    /// the peer's encode slot, so the entry's encoding task waits there.
    /// Returns the held slot.
    async fn start_encoding(
        network: &mut TcpRaftNetwork,
        request: &AppendEntriesRequest<TypeConfig>,
    ) -> tokio::sync::OwnedSemaphorePermit {
        let busy = std::sync::Arc::clone(&network.encode_slot.permit)
            .acquire_owned()
            .await
            .unwrap();
        let _ = attempt(network, request).await;
        assert!(
            is_encoding(network, request),
            "the entry must be left encoding"
        );
        busy
    }

    fn is_encoding(network: &TcpRaftNetwork, request: &AppendEntriesRequest<TypeConfig>) -> bool {
        matches!(
            &network.in_flight,
            Some(InFlightAppend {
                key,
                stage: AppendStage::Encoding(_),
                ..
            }) if *key == AppendKey::of(request)
        )
    }

    /// Another entry replaces a single entry that is still encoding, and
    /// the old encoding never starts (review of #2787).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn another_entry_replaces_one_still_encoding() {
        let peer = test_peer(PeerBehaviour::SlowReader).await;
        let mut network = client_for(peer.address).await;
        let first = one_entry(1, 0, LARGE);
        let busy = start_encoding(&mut network, &first).await;
        let _ = attempt(&mut network, &one_entry(1, 1, 16)).await;
        assert!(!is_encoding(&network, &first), "the old encoding must go");
        drop(busy);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            network
                .encode_slot
                .started
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the replaced encoding must never start"
        );
    }

    /// The same entry under a new vote is another append, so it doesn't
    /// join the old vote's encoding.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_vote_does_not_join_an_encoding() {
        let peer = test_peer(PeerBehaviour::SlowReader).await;
        let mut network = client_for(peer.address).await;
        let first = one_entry(1, 0, LARGE);
        let _busy = start_encoding(&mut network, &first).await;
        let newer = one_entry(2, 0, LARGE);
        let _ = attempt(&mut network, &newer).await;
        assert!(
            !is_encoding(&network, &first),
            "the old vote's encoding must go"
        );
        assert!(
            is_encoding(&network, &newer),
            "the new vote encodes its own"
        );
    }

    /// An encoding started under one recovery claim stops once this node's
    /// claim moves.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_moved_claim_stops_an_encoding() {
        let peer = test_peer(PeerBehaviour::SlowReader).await;
        let fence = RecoveryFence::serving(0);
        let mut factory = TcpRaftNetworkFactory::new(1).with_fence(fence.clone());
        let mut network = factory.new_client(2, &peer_info(peer.address)).await;
        let request = one_entry(1, 0, LARGE);
        let _busy = start_encoding(&mut network, &request).await;
        assert!(fence.observe_peer(RecoveryClaim { epoch: 1, id: None }));
        let _ = attempt(&mut network, &request).await;
        assert!(network.in_flight.is_none(), "the encoding must stop");
    }

    /// A kernel that has grown its send buffer takes a frame of a few MiB
    /// at once, so a write can't show a slow link. An entry over
    /// `DETACH_ABOVE_BYTES` is detached by size, and a 1 MiB entry whose
    /// answer comes after openraft's deadline still arrives (delta review
    /// of #2786).
    #[tokio::test]
    async fn a_large_entry_is_detached_even_when_its_write_returns_at_once() {
        let peer = test_peer(PeerBehaviour::AnswersAfter(Duration::from_millis(300))).await;
        let mut network = client_for(peer.address).await;
        let request = one_entry(1, 0, 1024 * 1024);
        assert!(
            append_until_answered(&mut network, &request, Duration::from_secs(5)).await,
            "a 1 MiB entry answered after 300 ms never got through"
        );
    }

    /// Dropping the network, as openraft does when replication to the peer
    /// ends, stops its send: the frame never arrives, and no connection is
    /// left in the pool.
    #[tokio::test]
    async fn dropping_the_network_stops_its_send() {
        let peer = test_peer(PeerBehaviour::SlowReader).await;
        let mut factory = TcpRaftNetworkFactory::new(1);
        let mut network = factory.new_client(2, &peer_info(peer.address)).await;
        start_detached_send(&mut network, &one_entry(1, 0, LARGE)).await;
        drop(network);
        tokio::time::sleep(OUTLAST_A_SEND).await;
        assert!(
            peer.got.lock().unwrap().is_empty(),
            "the send must have stopped"
        );
        let dialled = peer.accepted.load(Ordering::SeqCst);
        let mut again = factory.new_client(2, &peer_info(peer.address)).await;
        let small = one_entry(1, 0, 16);
        assert!(append_until_answered(&mut again, &small, Duration::from_secs(5)).await);
        assert_eq!(
            peer.accepted.load(Ordering::SeqCst),
            dialled + 1,
            "a stopped send's connection must not be pooled"
        );
    }

    /// A chaos partition stops a send under way, rather than letting it
    /// write into the partition for up to 10 s.
    #[tokio::test]
    async fn a_chaos_partition_stops_a_send_under_way() {
        let peer = test_peer(PeerBehaviour::SlowReader).await;
        let mut factory = TcpRaftNetworkFactory::new(1);
        let mut network = factory.new_client(2, &peer_info(peer.address)).await;
        let request = one_entry(1, 0, LARGE);
        start_detached_send(&mut network, &request).await;
        factory.blocklist().write().await.insert(peer.address);
        assert!(
            matches!(
                attempt(&mut network, &request).await,
                Ok(Err(RPCError::Unreachable(_)))
            ),
            "a partitioned peer is unreachable"
        );
        tokio::time::sleep(OUTLAST_A_SEND).await;
        assert!(
            peer.got.lock().unwrap().is_empty(),
            "the send must have stopped"
        );
    }

    /// A send that finished with an error while nobody waited isn't served
    /// to a later attempt as a stale failure: that attempt sends afresh.
    #[tokio::test]
    async fn a_send_that_failed_earlier_is_not_served_to_a_later_attempt() {
        let peer = test_peer(PeerBehaviour::SlowReaderFailsFirst).await;
        let mut network = client_for(peer.address).await;
        let request = one_entry(1, 0, LARGE);
        start_detached_send(&mut network, &request).await;
        wait_until_the_send_finishes(&network).await;
        assert_eq!(
            peer.got.lock().unwrap().len(),
            1,
            "the first send arrived, unanswered"
        );
        assert!(
            attempt(&mut network, &request).await.is_err(),
            "a later attempt must send afresh, not return the old failure at once"
        );
        assert!(append_until_answered(&mut network, &request, Duration::from_secs(10)).await);
    }

    // -----------------------------------------------------------------------
    // Connection reuse (#928)
    // -----------------------------------------------------------------------

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, SystemTime};

    use crate::sesame::ca::{self, CaHierarchy};
    use crate::sesame::credentials::LiveNodeIdentity;
    use crate::sesame::identity_store::{self, NodeIdentity};
    use crate::sesame::mtls::CrlHandle;
    use crate::sesame::types::SerialNumber;

    fn node_identity(hierarchy: &CaHierarchy, node_id: &str, serial: u64) -> NodeIdentity {
        let (certificate_der, private_key_der, serial) = ca::issue_node_cert(
            node_id,
            SerialNumber(serial),
            &hierarchy.node.signing_keypair,
            &hierarchy.node.certificate_params,
        )
        .unwrap();
        let now = SystemTime::now();
        NodeIdentity {
            node_id: node_id.to_string(),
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
            not_before: now - Duration::from_secs(60),
            not_after: now + Duration::from_secs(24 * 3600),
        }
    }

    fn live_identity(
        hierarchy: &CaHierarchy,
        node_id: &str,
        serial: u64,
    ) -> (tempfile::TempDir, LiveNodeIdentity) {
        let directory = tempfile::tempdir().unwrap();
        identity_store::save(directory.path(), &node_identity(hierarchy, node_id, serial)).unwrap();
        let live = LiveNodeIdentity::load(directory.path()).unwrap();
        (directory, live)
    }

    /// A stand-in Raft peer that grants every vote and records what it saw.
    struct StubPeer {
        address: SocketAddr,
        /// Connections accepted (and, over mTLS, handshakes completed).
        connections: Arc<AtomicUsize>,
        /// The serial of the client certificate each mTLS handshake presented.
        client_serials: Arc<std::sync::Mutex<Vec<u64>>>,
    }

    /// How the stub treats each connection after accepting it.
    #[derive(Clone, Copy)]
    enum StubBehaviour {
        /// Answer every request until the client closes the connection.
        KeepOpen,
        /// Answer one request, then close the connection.
        OneRequestPerConnection,
        /// On the first connection only, answer the first request late.
        FirstAnswerLate(Duration),
    }

    async fn answer_votes<S: AsyncRead + AsyncWrite + Unpin>(
        mut stream: S,
        behaviour: StubBehaviour,
        first_connection: bool,
    ) {
        while let Some(payload) = read_frame(&mut stream).await {
            let (_, rpc) = decode_and_admit(&payload, &RecoveryFence::serving(0)).unwrap();
            let RaftRpc::Vote(request) = rpc else {
                panic!("the stub only answers votes");
            };
            if let (StubBehaviour::FirstAnswerLate(delay), true) = (behaviour, first_connection) {
                tokio::time::sleep(delay).await;
            }
            let response = VoteResponse::new(request.vote, None, true);
            write_response(&mut stream, RaftRpcResponse::Vote(response)).await;
            if matches!(behaviour, StubBehaviour::OneRequestPerConnection) {
                return;
            }
        }
    }

    async fn stub_peer(
        behaviour: StubBehaviour,
        tls: Option<(LiveNodeIdentity, CrlHandle)>,
    ) -> StubPeer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let client_serials = Arc::new(std::sync::Mutex::new(Vec::new()));
        let acceptor = tls.map(|(identity, crl)| {
            tokio_rustls::TlsAcceptor::from(
                crate::sesame::mtls::build_live_mtls_server_config(&identity, crl).unwrap(),
            )
        });
        let accepted = Arc::clone(&connections);
        let serials = Arc::clone(&client_serials);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let accepted = Arc::clone(&accepted);
                let serials = Arc::clone(&serials);
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    match acceptor {
                        Some(acceptor) => {
                            let Ok(stream) = acceptor.accept(stream).await else {
                                return;
                            };
                            let leaf = stream.get_ref().1.peer_certificates().unwrap()[0].clone();
                            serials
                                .lock()
                                .unwrap()
                                .push(crate::sesame::cert::serial_from_der(&leaf).unwrap().0);
                            let first = accepted.fetch_add(1, Ordering::SeqCst) == 0;
                            answer_votes(stream, behaviour, first).await;
                        }
                        None => {
                            let first = accepted.fetch_add(1, Ordering::SeqCst) == 0;
                            answer_votes(stream, behaviour, first).await;
                        }
                    }
                });
            }
        });
        StubPeer {
            address,
            connections,
            client_serials,
        }
    }

    fn peer_info(address: SocketAddr) -> CouncilNodeInfo {
        CouncilNodeInfo {
            addr: address,
            name: "n2".into(),
        }
    }

    async fn vote(network: &mut TcpRaftNetwork) -> bool {
        let request = VoteRequest::new(openraft::Vote::new(1, 1), None);
        network
            .vote(request, RPCOption::new(Duration::from_secs(5)))
            .await
            .map(|response| response.vote_granted)
            .unwrap_or(false)
    }

    /// The #928 done-when: heartbeats and appends to one peer reuse one
    /// connection instead of paying a TCP and mTLS handshake each, and so
    /// does every client the factory hands out (openraft asks for a new one
    /// per replication stream and per vote).
    #[tokio::test]
    async fn many_rpcs_to_one_peer_make_one_handshake() {
        let hierarchy = ca::generate_ca_hierarchy("raft-reuse", b"ikm").unwrap();
        let (_server_dir, server) = live_identity(&hierarchy, "n2", 20);
        let (_client_dir, client) = live_identity(&hierarchy, "n1", 10);
        let peer = stub_peer(
            StubBehaviour::KeepOpen,
            Some((server, CrlHandle::default())),
        )
        .await;
        let mut factory = TcpRaftNetworkFactory::new_tls_bound(
            1,
            RaftTlsMaterial::new(client, CrlHandle::default()),
        );

        let mut network = factory.new_client(2, &peer_info(peer.address)).await;
        for _ in 0..20 {
            assert!(vote(&mut network).await);
        }
        let mut another = factory.new_client(2, &peer_info(peer.address)).await;
        assert!(vote(&mut another).await);

        assert_eq!(peer.connections.load(Ordering::SeqCst), 1);
    }

    /// The other #928 done-when: a renewed certificate is presented on the
    /// next connection, and the pool doesn't keep using one authenticated
    /// with the old certificate.
    #[tokio::test]
    async fn a_reconnect_after_rotation_presents_the_new_certificate() {
        let hierarchy = ca::generate_ca_hierarchy("raft-rotate", b"ikm").unwrap();
        let (_server_dir, server) = live_identity(&hierarchy, "n2", 20);
        let (_client_dir, client) = live_identity(&hierarchy, "n1", 10);
        let peer = stub_peer(
            StubBehaviour::KeepOpen,
            Some((server, CrlHandle::default())),
        )
        .await;
        let mut factory = TcpRaftNetworkFactory::new_tls_bound(
            1,
            RaftTlsMaterial::new(client.clone(), CrlHandle::default()),
        );
        let mut network = factory.new_client(2, &peer_info(peer.address)).await;
        assert!(vote(&mut network).await);
        assert!(vote(&mut network).await);

        let renewed = node_identity(&hierarchy, "n1", 11);
        let trust = renewed.trust.clone();
        client.replace(renewed, &trust).await.unwrap();
        assert!(vote(&mut network).await);
        assert!(vote(&mut network).await);

        assert_eq!(*peer.client_serials.lock().unwrap(), vec![10, 11]);
    }

    /// Revocation still takes effect at the next RPC: a pooled connection to
    /// a peer whose certificate is now on the CRL is not reused, and the new
    /// handshake refuses the peer.
    #[tokio::test]
    async fn a_pooled_connection_to_a_revoked_peer_is_not_reused() {
        let hierarchy = ca::generate_ca_hierarchy("raft-revoke", b"ikm").unwrap();
        let (_server_dir, server) = live_identity(&hierarchy, "n2", 20);
        let (_client_dir, client) = live_identity(&hierarchy, "n1", 10);
        let peer = stub_peer(
            StubBehaviour::KeepOpen,
            Some((server, CrlHandle::default())),
        )
        .await;
        let crl = CrlHandle::default();
        let mut factory =
            TcpRaftNetworkFactory::new_tls_bound(1, RaftTlsMaterial::new(client, crl.clone()));
        let mut network = factory.new_client(2, &peer_info(peer.address)).await;
        assert!(vote(&mut network).await);

        crl.update(crate::sesame::types::Crl {
            retired_nodes: Default::default(),
            entries: vec![crate::sesame::types::CrlEntry {
                serial: SerialNumber(20),
                issuer: crate::sesame::types::CaRole::Node,
                revoked_at: SystemTime::now(),
                reason: "test".to_string(),
                expires_at: None,
            }],
            version: 1,
            updated_at: SystemTime::now(),
        });
        assert!(
            !vote(&mut network).await,
            "a revoked peer must not be reached"
        );
        assert_eq!(peer.connections.load(Ordering::SeqCst), 1);
    }

    /// A pooled connection the peer has since closed costs a reconnect, not
    /// a failed RPC.
    #[tokio::test]
    async fn a_connection_the_peer_closed_is_replaced_transparently() {
        let peer = stub_peer(StubBehaviour::OneRequestPerConnection, None).await;
        let mut factory = TcpRaftNetworkFactory::new(1);
        let mut network = factory.new_client(2, &peer_info(peer.address)).await;
        for _ in 0..3 {
            assert!(vote(&mut network).await);
        }
        assert_eq!(peer.connections.load(Ordering::SeqCst), 3);
    }

    /// Cancellation safety: an RPC dropped while its request is in flight
    /// (openraft does this at its own deadline) must not hand that
    /// connection to the next RPC, which would then read the late answer
    /// meant for the cancelled one.
    #[tokio::test]
    async fn a_cancelled_rpc_does_not_return_its_connection_to_the_pool() {
        let peer = stub_peer(
            StubBehaviour::FirstAnswerLate(Duration::from_millis(300)),
            None,
        )
        .await;
        let mut factory = TcpRaftNetworkFactory::new(1);
        let mut network = factory.new_client(2, &peer_info(peer.address)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), vote(&mut network))
                .await
                .is_err(),
            "the first answer is late, so the first RPC is cancelled"
        );
        assert!(vote(&mut network).await);
        assert_eq!(peer.connections.load(Ordering::SeqCst), 2);
    }

    /// #2888: a follower whose log write is stuck (a slow disk, the soak's
    /// `node-slow-fsync`) took every AppendEntries the leader sent meanwhile.
    /// openraft drops an append at its 150 ms heartbeat deadline and sends
    /// it again, so a few seconds of stall queued hundreds of copies of the
    /// same batch inside the follower's Raft, and its memory rose by
    /// 60-130 MiB. The follower now holds at most `APPENDS_IN_RAFT`: the
    /// one Raft is working on and a few behind it. The rest are closed at
    /// once, unanswered, and the leader sends them again after its backoff.
    mod follower_backlog {
        use std::collections::BTreeMap;
        use std::time::{Duration, Instant};

        use openraft::{CommittedLeaderId, Entry, EntryPayload, LogId};

        use super::*;
        use crate::council::log_store::MemLogStore;
        use crate::council::node::CouncilNode;
        use crate::council::state_machine::CouncilStateMachine;
        use crate::council::types::{CouncilConfig, RaftRequest};

        /// How long the follower's log takes to write each entry.
        const STUCK_WRITE: Duration = Duration::from_secs(4);

        /// A follower of a council {1, 2} that has never heard from node 1,
        /// serving Raft in plaintext on a loopback port, with a log store
        /// whose writes take [`STUCK_WRITE`] an entry.
        async fn stuck_follower(
            shutdown: &tokio_util::sync::CancellationToken,
        ) -> (CouncilNode, SocketAddr) {
            let store = MemLogStore::new();
            let node = CouncilNode::new(
                2,
                CouncilConfig::default(),
                TcpRaftNetworkFactory::new(2),
                store.clone(),
                CouncilStateMachine::new(),
                None,
            )
            .await
            .unwrap();
            let nowhere: SocketAddr = "127.0.0.1:9".parse().unwrap();
            let members: BTreeMap<u64, CouncilNodeInfo> = [1, 2]
                .into_iter()
                .map(|id| {
                    let info = CouncilNodeInfo {
                        addr: nowhere,
                        name: format!("n{id}"),
                    };
                    (id, info)
                })
                .collect();
            node.initialize(members).await.unwrap();
            store.slow_entry_writes(STUCK_WRITE);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let raft = node.raft().clone();
            let serving = shutdown.clone();
            tokio::spawn(async move {
                serve_raft_rpc(listener, raft, serving, None, RecoveryFence::serving(0)).await;
            });
            (node, address)
        }

        /// Leader 1's append of one new entry after the initial membership.
        fn append_frame() -> Vec<u8> {
            let entry = Entry {
                log_id: LogId::new(CommittedLeaderId::new(100, 1), 1),
                payload: EntryPayload::Normal(RaftRequest::ConfigSet {
                    key: "k".into(),
                    value: "v".into(),
                }),
            };
            let request = AppendEntriesRequest {
                vote: openraft::Vote::new_committed(100, 1),
                prev_log_id: Some(LogId::new(CommittedLeaderId::new(0, 0), 0)),
                entries: vec![entry],
                leader_commit: None,
            };
            serde_json::to_vec(&envelope_of(RaftRpc::AppendEntries(request))).unwrap()
        }

        /// What became of one append sent on a fresh connection.
        #[derive(Debug, PartialEq, Eq)]
        enum Fate {
            /// The follower answered it.
            Answered,
            /// The follower closed the connection without an answer.
            Refused,
            /// Still waiting after `patience`.
            Held,
        }

        /// Leader 1's heartbeat: an append with no entries.
        fn heartbeat_frame() -> Vec<u8> {
            let request = AppendEntriesRequest {
                vote: openraft::Vote::new_committed(100, 1),
                prev_log_id: Some(LogId::new(CommittedLeaderId::new(0, 0), 0)),
                entries: Vec::new(),
                leader_commit: None,
            };
            serde_json::to_vec(&envelope_of(RaftRpc::AppendEntries(request))).unwrap()
        }

        async fn send_append(address: SocketAddr, patience: Duration) -> Fate {
            send_frame(address, append_frame(), patience).await
        }

        async fn send_frame(address: SocketAddr, frame: Vec<u8>, patience: Duration) -> Fate {
            let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
            write_frame(&mut stream, &frame).await.unwrap();
            let mut length = [0u8; 4];
            match tokio::time::timeout(patience, stream.read_exact(&mut length)).await {
                Ok(Ok(_)) => Fate::Answered,
                Ok(Err(_)) => Fate::Refused,
                Err(_) => Fate::Held,
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_follower_stuck_on_a_log_write_holds_only_a_few_appends() {
            let shutdown = tokio_util::sync::CancellationToken::new();
            let (_node, address) = stuck_follower(&shutdown).await;

            // The first append reaches Raft, which starts the slow write.
            let first = tokio::spawn(send_append(address, Duration::from_secs(30)));
            tokio::time::sleep(Duration::from_millis(500)).await;

            // The leader's retries, each on a new connection as openraft's
            // deadline drops the old one.
            let started = Instant::now();
            let mut retries = Vec::new();
            for _ in 0..8 {
                retries.push(tokio::spawn(send_append(address, Duration::from_secs(1))));
            }
            let mut fates = Vec::new();
            for retry in retries {
                fates.push(retry.await.unwrap());
            }
            assert!(
                started.elapsed() < STUCK_WRITE,
                "the write must still be stuck while the retries arrive"
            );
            let held = fates.iter().filter(|fate| **fate == Fate::Held).count();
            let behind_the_first = crate::council::append_gate::APPENDS_IN_RAFT - 1;
            assert!(
                held <= behind_the_first,
                "a follower busy with one append held {held} more of 8: {fates:?}"
            );

            // Once the write lands, the follower answers again.
            assert_eq!(first.await.unwrap(), Fate::Answered);
            assert_eq!(
                send_append(address, Duration::from_secs(10)).await,
                Fate::Answered
            );
            shutdown.cancel();
        }

        /// A heartbeat isn't turned away just because batches fill the
        /// gate: it carries no entries, so queueing it costs next to
        /// nothing, and it's what tells a follower stuck on a write that
        /// the leader is still there once the write lands. On the VM, a
        /// follower that turned heartbeats away along with batches started
        /// an election and bumped the term (#2888).
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_follower_full_of_batches_still_takes_a_heartbeat() {
            let shutdown = tokio_util::sync::CancellationToken::new();
            let (_node, address) = stuck_follower(&shutdown).await;
            let first = tokio::spawn(send_append(address, Duration::from_secs(30)));
            tokio::time::sleep(Duration::from_millis(500)).await;
            // Fill the gate with batches, and one more that's turned away.
            let mut batches = Vec::new();
            for _ in 0..crate::council::append_gate::APPENDS_IN_RAFT {
                batches.push(tokio::spawn(send_append(address, Duration::from_secs(1))));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            let heartbeat = send_frame(address, heartbeat_frame(), Duration::from_secs(1)).await;
            assert_eq!(
                heartbeat,
                Fate::Held,
                "a heartbeat must wait for Raft, not be turned away"
            );
            let fates: Vec<Fate> = futures_util::future::join_all(batches)
                .await
                .into_iter()
                .map(Result::unwrap)
                .collect();
            assert!(
                fates.contains(&Fate::Refused),
                "the batches past the gate's limit must still be turned away: {fates:?}"
            );
            assert_eq!(first.await.unwrap(), Fate::Answered);
            shutdown.cancel();
        }

        /// A council member serving Raft in plaintext on a loopback port.
        async fn serving_member(
            id: u64,
            store: MemLogStore,
            shutdown: &tokio_util::sync::CancellationToken,
        ) -> (CouncilNode, CouncilNodeInfo) {
            let node = CouncilNode::new(
                id,
                CouncilConfig::default(),
                TcpRaftNetworkFactory::new(id),
                store,
                CouncilStateMachine::new(),
                None,
            )
            .await
            .unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let info = CouncilNodeInfo {
                addr: listener.local_addr().unwrap(),
                name: format!("n{id}"),
            };
            let raft = node.raft().clone();
            let serving = shutdown.clone();
            tokio::spawn(async move {
                serve_raft_rpc(listener, raft, serving, None, RecoveryFence::serving(0)).await;
            });
            (node, info)
        }

        /// The leader's term and who each node thinks leads, copied out of
        /// the metrics in one statement each.
        fn terms_and_leaders(nodes: &[&CouncilNode]) -> Vec<(u64, Option<u64>)> {
            nodes
                .iter()
                .map(|node| {
                    let metrics = node.metrics();
                    let view = metrics.borrow();
                    (view.current_term, view.current_leader)
                })
                .collect()
        }

        /// The gate turns away the leader's heartbeats too, since they're
        /// appends with no entries. A follower that hears nothing for an
        /// election timeout starts an election, and without pre-vote its
        /// higher term unseats a healthy leader. This pins that a follower
        /// whose appends are being turned away, while its log writes take
        /// longer than the election timeout, never bumps the term (#2888).
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_follower_turning_appends_away_starts_no_election() {
            let shutdown = tokio_util::sync::CancellationToken::new();
            let (leader, leader_info) = serving_member(1, MemLogStore::new(), &shutdown).await;
            let slow = MemLogStore::new();
            let (follower, follower_info) = serving_member(2, slow.clone(), &shutdown).await;
            leader
                .initialize([(1, leader_info)].into_iter().collect())
                .await
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while terms_and_leaders(&[&leader])[0].1 != Some(1) {
                assert!(Instant::now() < deadline, "node 1 never led");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            leader.add_learner(2, follower_info).await.unwrap();
            leader
                .change_membership([1, 2].into_iter().collect())
                .await
                .unwrap();
            let settled = terms_and_leaders(&[&leader, &follower]);
            let term = settled[0].0;
            assert_eq!(settled, vec![(term, Some(1)), (term, Some(1))]);

            // Each entry now takes 1.5 s to write, longer than the 1-2 s
            // election timeout, and the leader keeps writing, so the
            // follower's Raft stays busy and the gate turns appends away.
            slow.slow_entry_writes(Duration::from_millis(1500));
            let writer = {
                let leader = leader.raft().clone();
                tokio::spawn(async move {
                    for index in 0..40 {
                        let request = RaftRequest::ConfigSet {
                            key: format!("k{index}"),
                            value: "v".into(),
                        };
                        let _ = tokio::time::timeout(
                            Duration::from_millis(200),
                            leader.client_write(request),
                        )
                        .await;
                    }
                })
            };
            let watched = Instant::now();
            while watched.elapsed() < Duration::from_secs(10) {
                assert_eq!(
                    terms_and_leaders(&[&leader, &follower]),
                    vec![(term, Some(1)), (term, Some(1))],
                    "the term or the leader moved {:?} into the stall",
                    watched.elapsed()
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            writer.abort();
            shutdown.cancel();
        }
    }
}
