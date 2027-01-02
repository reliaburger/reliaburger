/// Network transport abstraction for gossip messages.
///
/// Decouples the SWIM protocol logic from the actual network layer.
/// The real implementation sends UDP datagrams; the in-memory
/// implementation routes messages between `MustardNode` instances
/// in the same process for testing.
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use tokio::sync::{Mutex, mpsc};

use super::MustardError;
use super::message::GossipMessage;

/// Network transport for sending and receiving gossip messages.
///
/// Implementations must be `Send + Sync` so they can be shared
/// across async tasks. The trait uses `impl Future` return types
/// (Rust 2024 edition RPITit) rather than `async_trait`, which
/// avoids the heap allocation that `Box<dyn Future>` requires.
pub trait MustardTransport: Send + Sync {
    /// Send a gossip message to a specific node address.
    fn send(
        &self,
        target: SocketAddr,
        message: &GossipMessage,
    ) -> impl std::future::Future<Output = Result<(), MustardError>> + Send;

    /// Receive the next inbound gossip message.
    /// Returns the sender's address and the message.
    /// Returns `None` when the transport is shut down.
    fn recv(&self)
    -> impl std::future::Future<Output = Option<(SocketAddr, GossipMessage)>> + Send;
}

// ---------------------------------------------------------------------------
// In-memory transport for testing
// ---------------------------------------------------------------------------

/// Routes gossip messages between nodes in the same process.
///
/// Each node gets its own `InMemoryTransport` handle, all connected
/// through a shared `InMemoryNetwork`. The network supports partition
/// injection for chaos testing.
pub struct InMemoryNetwork {
    inner: Arc<Mutex<NetworkInner>>,
}

struct NetworkInner {
    /// Per-address inbox: messages waiting to be received.
    inboxes: HashMap<SocketAddr, mpsc::Sender<(SocketAddr, GossipMessage)>>,
    /// Blocked routes: messages from A to B are silently dropped.
    partitions: Vec<(SocketAddr, SocketAddr)>,
}

impl InMemoryNetwork {
    /// Create a new in-memory network.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(NetworkInner {
                inboxes: HashMap::new(),
                partitions: Vec::new(),
            })),
        }
    }

    /// Create a transport handle for a node at the given address.
    /// The node can send to any other registered address and receive
    /// messages addressed to itself.
    pub async fn register(&self, address: SocketAddr) -> InMemoryTransport {
        let (tx, rx) = mpsc::channel(256);
        let mut inner = self.inner.lock().await;
        inner.inboxes.insert(address, tx);
        InMemoryTransport {
            address,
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

impl Default for InMemoryNetwork {
    fn default() -> Self {
        Self::new()
    }
}

/// A single node's handle into the in-memory network.
pub struct InMemoryTransport {
    address: SocketAddr,
    network: Arc<Mutex<NetworkInner>>,
    rx: Mutex<mpsc::Receiver<(SocketAddr, GossipMessage)>>,
}

impl InMemoryTransport {
    /// Non-blocking receive. Returns immediately if no message is available.
    /// Used in tests to drain messages without involving timers.
    pub fn try_recv(&self) -> Option<(SocketAddr, GossipMessage)> {
        // try_lock: if the mutex is held, no message for us right now
        if let Ok(mut rx) = self.rx.try_lock() {
            rx.try_recv().ok()
        } else {
            None
        }
    }
}

impl MustardTransport for InMemoryTransport {
    async fn send(&self, target: SocketAddr, message: &GossipMessage) -> Result<(), MustardError> {
        let inner = self.network.lock().await;

        // Check for partition
        if inner
            .partitions
            .iter()
            .any(|(from, to)| *from == self.address && *to == target)
        {
            // Silently drop — the sender doesn't know about the partition
            return Ok(());
        }

        if let Some(tx) = inner.inboxes.get(&target) {
            // Ignore send errors (receiver dropped = node shut down)
            let _ = tx.try_send((self.address, message.clone()));
            Ok(())
        } else {
            Err(MustardError::SendFailed {
                reason: format!("no node registered at {target}"),
            })
        }
    }

    async fn recv(&self) -> Option<(SocketAddr, GossipMessage)> {
        let mut rx = self.rx.lock().await;
        rx.recv().await
    }
}

// ---------------------------------------------------------------------------
// UDP transport for production
// ---------------------------------------------------------------------------

use super::message::MAX_DATAGRAM_BYTES;

/// Real UDP transport for gossip messages.
///
/// Binds a single UDP socket that handles both sending and receiving.
/// Messages are serialised with postcard. Datagrams exceeding
/// [`MAX_DATAGRAM_BYTES`] are refused with an error to avoid
/// fragmentation; the protocol sizes every message to fit first.
///
/// Supports a runtime blocklist for chaos testing: messages to/from
/// blocked addresses are silently dropped. The blocklist is shared
/// via `Arc<RwLock>` so the agent can update it without restarting.
pub struct UdpMustardTransport {
    socket: tokio::net::UdpSocket,
    blocklist: Arc<tokio::sync::RwLock<std::collections::HashSet<SocketAddr>>>,
    node_gate: crate::smoker::node_fault::NodeTransportGate,
    /// Shared gossip HMAC key. When set, outgoing datagrams are signed and
    /// incoming ones whose tag doesn't verify are dropped. `None` disables HMAC
    /// (single-node / no master key), preserving the plaintext behaviour.
    hmac_key: Option<ring::hmac::Key>,
}

impl UdpMustardTransport {
    /// Bind a UDP socket to the given address.
    pub async fn bind(addr: SocketAddr) -> Result<Self, MustardError> {
        let socket = tokio::net::UdpSocket::bind(addr)
            .await
            .map_err(|error| MustardError::BindFailed { addr, error })?;
        Ok(Self {
            socket,
            blocklist: Arc::new(tokio::sync::RwLock::new(std::collections::HashSet::new())),
            node_gate: crate::smoker::node_fault::NodeTransportGate::new(),
            hmac_key: None,
        })
    }

    /// Attach a gossip HMAC key (or `None` to leave datagrams unauthenticated).
    pub fn with_key(mut self, key: Option<ring::hmac::Key>) -> Self {
        self.hmac_key = key;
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
    pub fn blocklist(&self) -> Arc<tokio::sync::RwLock<std::collections::HashSet<SocketAddr>>> {
        Arc::clone(&self.blocklist)
    }

    /// The local address this socket is bound to.
    pub fn local_addr(&self) -> Result<SocketAddr, MustardError> {
        self.socket
            .local_addr()
            .map_err(|e| MustardError::RecvFailed {
                reason: format!("UDP socket has no local address: {e}"),
            })
    }
}

impl MustardTransport for UdpMustardTransport {
    async fn send(&self, target: SocketAddr, message: &GossipMessage) -> Result<(), MustardError> {
        if self.node_gate.is_quiesced() {
            return Ok(());
        }
        // Check blocklist for chaos testing
        if self.blocklist.read().await.contains(&target) {
            return Ok(()); // silently drop
        }

        // Sign the datagram if a key is configured. Signing zeroes then fills
        // the `hmac` field, so it doesn't change the on-wire size. The
        // directory extension gets its own tag (over the message's canonical
        // bytes plus the extension), because the message HMAC deliberately
        // excludes the extension, so dropping a bad extension never costs the
        // membership payload.
        let bytes = match &self.hmac_key {
            Some(key) => {
                let mut signed = message
                    .clone()
                    .signed(key)
                    .map_err(|e| MustardError::Serialisation(e.to_string()))?;
                if let Some(extension) = signed.extension.take() {
                    let canonical = signed
                        .canonical_bytes()
                        .map_err(|e| MustardError::Serialisation(e.to_string()))?;
                    signed.extension = Some(
                        extension
                            .signed(key, &canonical)
                            .map_err(|e| MustardError::Serialisation(e.to_string()))?,
                    );
                }
                super::message::encode_datagram(&signed)
                    .map_err(|e| MustardError::Serialisation(e.to_string()))?
            }
            None => super::message::encode_datagram(message)
                .map_err(|e| MustardError::Serialisation(e.to_string()))?,
        };

        if bytes.len() > MAX_DATAGRAM_BYTES {
            return Err(MustardError::Serialisation(format!(
                "gossip message too large: {} bytes (max {MAX_DATAGRAM_BYTES})",
                bytes.len()
            )));
        }

        self.socket
            .send_to(&bytes, target)
            .await
            .map_err(|e| MustardError::SendFailed {
                reason: format!("UDP send to {target}: {e}"),
            })?;
        Ok(())
    }

    async fn recv(&self) -> Option<(SocketAddr, GossipMessage)> {
        let mut buf = [0u8; 1500];
        loop {
            match self.socket.recv_from(&mut buf).await {
                Ok((len, from)) => {
                    if self.node_gate.is_quiesced() {
                        continue;
                    }
                    // Check blocklist for chaos testing
                    if self.blocklist.read().await.contains(&from) {
                        continue; // silently drop
                    }
                    match super::message::decode_datagram(&buf[..len]) {
                        Ok(mut msg) => {
                            if let Some(key) = &self.hmac_key {
                                // Drop datagrams that don't carry a valid HMAC
                                // when a key is configured — the integrity gate.
                                if !msg.verify_hmac(key) {
                                    continue;
                                }
                                // The extension authenticates separately; a bad
                                // tag drops the extension, not the message.
                                let extension_ok = msg.extension.as_ref().is_some_and(|e| {
                                    msg.canonical_bytes()
                                        .map(|c| e.verify_hmac(key, &c))
                                        .unwrap_or(false)
                                });
                                if !extension_ok {
                                    msg.extension = None;
                                }
                            }
                            return Some((from, msg));
                        }
                        Err(_) => {
                            // Skip malformed datagrams — don't crash on garbage.
                            continue;
                        }
                    }
                }
                Err(_) => return None,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::NodeId;
    use crate::mustard::message::{GossipMessage, GossipPayload};

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    fn ping_msg(sender: &str) -> GossipMessage {
        GossipMessage::new(
            NodeId::new(sender),
            1,
            GossipPayload::Ping { updates: vec![] },
        )
    }

    #[tokio::test]
    async fn send_and_receive_between_two_nodes() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;

        t1.send(addr(2), &ping_msg("node-1")).await.unwrap();

        let (from, msg) = t2.recv().await.unwrap();
        assert_eq!(from, addr(1));
        assert_eq!(msg.sender, NodeId::new("node-1"));
    }

    #[tokio::test]
    async fn send_to_unregistered_address_fails() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;

        let result = t1.send(addr(99), &ping_msg("node-1")).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn partition_drops_messages() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;

        net.partition(addr(1), addr(2)).await;

        // Send should succeed (sender doesn't know about partition)
        t1.send(addr(2), &ping_msg("node-1")).await.unwrap();

        // But receiver gets nothing
        let result = tokio::time::timeout(std::time::Duration::from_millis(50), t2.recv()).await;
        assert!(result.is_err()); // Timeout — no message arrived
    }

    #[tokio::test]
    async fn partition_is_bidirectional() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;

        net.partition(addr(1), addr(2)).await;

        // Neither direction works
        t2.send(addr(1), &ping_msg("node-2")).await.unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_millis(50), t1.recv()).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn heal_restores_connectivity() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;

        net.partition(addr(1), addr(2)).await;
        net.heal().await;

        t1.send(addr(2), &ping_msg("node-1")).await.unwrap();
        let (from, _) = t2.recv().await.unwrap();
        assert_eq!(from, addr(1));
    }

    #[tokio::test]
    async fn multiple_nodes_communicate() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;
        let t3 = net.register(addr(3)).await;

        // t1 sends to t2 and t3
        t1.send(addr(2), &ping_msg("node-1")).await.unwrap();
        t1.send(addr(3), &ping_msg("node-1")).await.unwrap();

        let (from2, _) = t2.recv().await.unwrap();
        let (from3, _) = t3.recv().await.unwrap();
        assert_eq!(from2, addr(1));
        assert_eq!(from3, addr(1));
    }

    #[tokio::test]
    async fn partition_only_affects_specified_pair() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;
        let t3 = net.register(addr(3)).await;

        // Partition 1<->2 but not 1<->3
        net.partition(addr(1), addr(2)).await;

        t1.send(addr(3), &ping_msg("node-1")).await.unwrap();
        let (from, _) = t3.recv().await.unwrap();
        assert_eq!(from, addr(1));

        // But 1->2 is blocked
        t1.send(addr(2), &ping_msg("node-1")).await.unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_millis(50), t2.recv()).await;
        assert!(result.is_err());
    }

    /// A caller tells a taken port from any other bind failure by its kind:
    /// the test fixtures lease a fresh port block on `AddrInUse` (#2597).
    #[tokio::test]
    async fn binding_a_taken_port_reports_address_in_use() {
        let holder = std::net::UdpSocket::bind(addr(0)).unwrap();
        let taken = holder.local_addr().unwrap();
        let Err(error) = UdpMustardTransport::bind(taken).await else {
            panic!("bound a port another socket holds");
        };
        match &error {
            MustardError::BindFailed { addr, error } => {
                assert_eq!(*addr, taken);
                assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
            }
            other => panic!("expected BindFailed, got {other:?}"),
        }
        assert!(
            error
                .to_string()
                .starts_with(&format!("failed to bind UDP socket on {taken}: ")),
            "{error}"
        );
    }

    // --- gossip HMAC on the real UDP transport (ephemeral ports) ---

    fn gossip_key(seed: u8) -> ring::hmac::Key {
        crate::sesame::mtls::gossip_hmac::derive_gossip_key(&[seed; 32])
    }

    #[tokio::test]
    async fn udp_transport_with_matching_keys_delivers_the_message() {
        let t1 = UdpMustardTransport::bind(addr(0))
            .await
            .unwrap()
            .with_key(Some(gossip_key(1)));
        let t2 = UdpMustardTransport::bind(addr(0))
            .await
            .unwrap()
            .with_key(Some(gossip_key(1)));
        let dst = t2.local_addr().unwrap();

        t1.send(dst, &ping_msg("node-1")).await.unwrap();
        // Hang guards here and below on a loopback UDP round trip, which takes
        // microseconds; a busy host can stretch it (#2955).
        let (_, msg) = tokio::time::timeout(std::time::Duration::from_secs(5), t2.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(msg.sender, NodeId::new("node-1"));
    }

    #[tokio::test]
    async fn udp_transport_with_mismatched_keys_drops_the_message() {
        let t1 = UdpMustardTransport::bind(addr(0))
            .await
            .unwrap()
            .with_key(Some(gossip_key(1)));
        let t2 = UdpMustardTransport::bind(addr(0))
            .await
            .unwrap()
            .with_key(Some(gossip_key(2)));
        let dst = t2.local_addr().unwrap();

        t1.send(dst, &ping_msg("node-1")).await.unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_millis(100), t2.recv()).await;
        assert!(result.is_err(), "a wrong-key datagram must be dropped");
    }

    #[tokio::test]
    async fn node_transport_gate_drops_and_then_restores_gossip() {
        let gate = crate::smoker::node_fault::NodeTransportGate::new();
        let t1 = UdpMustardTransport::bind(addr(0))
            .await
            .unwrap()
            .with_node_gate(gate.clone());
        let t2 = UdpMustardTransport::bind(addr(0)).await.unwrap();
        let dst = t2.local_addr().unwrap();

        gate.quiesce();
        t1.send(dst, &ping_msg("node-1")).await.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), t2.recv())
                .await
                .is_err()
        );

        gate.restore();
        t1.send(dst, &ping_msg("node-1")).await.unwrap();
        let (_, received) = tokio::time::timeout(std::time::Duration::from_secs(5), t2.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received.sender, NodeId::new("node-1"));
    }

    fn an_extension() -> crate::mustard::message::DirectoryExtension {
        crate::mustard::message::DirectoryExtension {
            node_id: NodeId::new("node-1"),
            api_address: addr(9117),
            reporting_address: addr(9445),
            leader: None,
            leader_age_ms: 0,
            labels: std::collections::BTreeMap::new(),
            disk_pressured: false,
            recovery_epoch: None,
            recovery_id: None,
            jobs: None,
            ingress: true,
            hmac: [0u8; 32],
        }
    }

    #[tokio::test]
    async fn udp_transport_delivers_a_signed_extension() {
        let t1 = UdpMustardTransport::bind(addr(0))
            .await
            .unwrap()
            .with_key(Some(gossip_key(1)));
        let t2 = UdpMustardTransport::bind(addr(0))
            .await
            .unwrap()
            .with_key(Some(gossip_key(1)));
        let dst = t2.local_addr().unwrap();

        let mut msg = ping_msg("node-1");
        msg.extension = Some(an_extension());
        t1.send(dst, &msg).await.unwrap();

        let (_, received) = tokio::time::timeout(std::time::Duration::from_secs(5), t2.recv())
            .await
            .unwrap()
            .unwrap();
        let extension = received.extension.expect("extension should survive UDP");
        assert_eq!(extension.node_id, NodeId::new("node-1"));
        assert_eq!(extension.api_address, addr(9117));
    }

    #[tokio::test]
    async fn udp_transport_without_keys_delivers_the_extension_unsigned() {
        let t1 = UdpMustardTransport::bind(addr(0)).await.unwrap();
        let t2 = UdpMustardTransport::bind(addr(0)).await.unwrap();
        let dst = t2.local_addr().unwrap();

        let mut msg = ping_msg("node-1");
        msg.extension = Some(an_extension());
        t1.send(dst, &msg).await.unwrap();

        let (_, received) = tokio::time::timeout(std::time::Duration::from_secs(5), t2.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(received.extension.is_some());
    }

    #[tokio::test]
    async fn keyed_receiver_drops_an_unsigned_extension_but_keeps_the_message() {
        // A keyed cluster must not trust unauthenticated directory data:
        // hand-craft a datagram whose message is properly signed but whose
        // extension tag is zeroed.
        let key = gossip_key(1);
        let t2 = UdpMustardTransport::bind(addr(0))
            .await
            .unwrap()
            .with_key(Some(key));
        let dst = t2.local_addr().unwrap();

        let mut msg = ping_msg("node-1")
            .signed(&crate::sesame::mtls::gossip_hmac::derive_gossip_key(
                &[1u8; 32],
            ))
            .unwrap();
        msg.extension = Some(an_extension()); // hmac stays zeroed
        let datagram = crate::mustard::message::encode_datagram(&msg).unwrap();
        let raw = tokio::net::UdpSocket::bind(addr(0)).await.unwrap();
        raw.send_to(&datagram, dst).await.unwrap();

        let (_, received) = tokio::time::timeout(std::time::Duration::from_secs(5), t2.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received.sender, NodeId::new("node-1"));
        assert!(
            received.extension.is_none(),
            "an unsigned extension must be dropped under a keyed transport"
        );
    }

    #[tokio::test]
    async fn udp_transport_without_keys_still_delivers() {
        let t1 = UdpMustardTransport::bind(addr(0)).await.unwrap();
        let t2 = UdpMustardTransport::bind(addr(0)).await.unwrap();
        let dst = t2.local_addr().unwrap();

        t1.send(dst, &ping_msg("node-1")).await.unwrap();
        let (_, msg) = tokio::time::timeout(std::time::Duration::from_secs(5), t2.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(msg.sender, NodeId::new("node-1"));
    }
}
