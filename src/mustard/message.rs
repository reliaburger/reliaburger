/// Gossip message types.
///
/// Every message fits one UDP datagram of at most [`MAX_DATAGRAM_BYTES`].
/// Membership updates are piggybacked on every PING/ACK exchange,
/// achieving O(log N) convergence without dedicated broadcast messages;
/// a probe carries as many as fit in the bytes its header and directory
/// extension leave over.
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::meat::NodeId;

use super::state::NodeState;

/// Largest gossip datagram any node sends, in bytes. Stays below a
/// typical 1500-byte MTU so a datagram is never fragmented.
pub const MAX_DATAGRAM_BYTES: usize = 1400;

/// Most piggybacked membership updates one gossip message carries. A probe
/// carries fewer when its header and directory extension leave no room:
/// the byte budget ([`GossipMessage::piggyback_room`]) is the real limit,
/// and this count only bounds the work per message.
pub const MAX_PIGGYBACK_UPDATES: usize = 8;

/// Most piggybacked updates one gossip message carries when they are
/// failure rumours (`Suspect`, `Dead`, `Left`) or urgent refutations, as
/// far as the byte budget allows (#2605). Ordinary updates still stop at
/// [`MAX_PIGGYBACK_UPDATES`]. After a tenth of a 1,000-node fleet failed
/// together, each node held about a hundred fresh failure rumours and
/// eight slots a datagram gave each of them one send every few seconds,
/// so the news took ten times as long to reach every node as one failure's
/// did. Kept under 128, so the list's varint length prefix stays one byte.
pub const MAX_FAILURE_PIGGYBACK_UPDATES: usize = 32;

/// Most datagrams one side sends in a single anti-entropy exchange.
///
/// Each [`GossipPayload::Sync`] datagram carries at most
/// [`MAX_PIGGYBACK_UPDATES`] entries and no directory extension, which keeps
/// it under the 1400-byte UDP budget even with 63-byte (DNS-label-length)
/// node names and IPv6 addresses. Capping the datagram count caps the
/// exchange too: a node sends at most [`MAX_SYNC_ENTRIES`] membership
/// entries per exchange however large the cluster, and a larger table goes
/// out as a rotating window.
pub const MAX_SYNC_DATAGRAMS: usize = 8;

/// Most membership entries one side sends in a single anti-entropy exchange.
/// A table this size or smaller is exchanged whole every time.
pub const MAX_SYNC_ENTRIES: usize = MAX_PIGGYBACK_UPDATES * MAX_SYNC_DATAGRAMS;

/// Most label keys a directory extension will carry. Labels ride every
/// gossip datagram, so an unbounded set would blow past the UDP budget;
/// past this many keys we drop the rest (deterministically — `BTreeMap`
/// iterates in key order, so every node truncates the same way).
pub const MAX_DIRECTORY_LABELS: usize = 16;

/// Longest label key or value we advertise. A key or value longer than
/// this is skipped rather than truncated mid-string (a truncated value
/// would silently mismatch a placement constraint).
pub const MAX_DIRECTORY_LABEL_LEN: usize = 64;

/// Bun refuses to start with labels over any of these three limits
/// ([`NodeSection::validate`](crate::config::node::NodeSection::validate),
/// #3454), so nothing of a node's own is ever dropped.
///
/// Total bytes of label key+value data we advertise. This is the real
/// guard: even 16 keys of 64 bytes each would overflow the MTU alongside
/// the message body, so we stop accumulating once this budget is hit.
pub const MAX_DIRECTORY_LABEL_BYTES: usize = 512;

/// Top-level gossip message sent as a single UDP datagram.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GossipMessage {
    /// Protocol version for forward compatibility.
    pub version: u8,
    /// Durable state generation required for cluster admission.
    pub state_format: u32,
    /// Sender's node identity.
    pub sender: NodeId,
    /// Sender's current incarnation number.
    pub incarnation: u64,
    /// The sender's message counter, which rises with every message it
    /// creates. The HMAC covers it, so a receiver that keeps the highest
    /// sequence seen per sender can drop a replayed datagram: its sequence
    /// is old, and an attacker can't raise it without the key.
    pub sequence: u64,
    /// HMAC-SHA256 over the rest of the message. Zeroed at construction; the
    /// transport signs it on send and verifies it on receive when keyed.
    pub hmac: [u8; 32],
    /// The message payload.
    pub payload: GossipPayload,
    /// Optional directory data outside the positional postcard message body.
    /// Peers within the same protocol/state generation may omit or ignore
    /// this extension. Unsupported development generations are refused first.
    #[serde(skip)]
    pub extension: Option<DirectoryExtension>,
}

impl GossipMessage {
    /// Current protocol version.
    pub const VERSION: u8 = crate::compatibility::CURRENT.protocol as u8;

    /// Create a new gossip message with the given sender and payload, and
    /// the next [`sequence`](Self::sequence) number.
    /// HMAC is zeroed; the transport signs it on send when a key is configured.
    pub fn new(sender: NodeId, incarnation: u64, payload: GossipPayload) -> Self {
        Self {
            version: Self::VERSION,
            state_format: crate::compatibility::CURRENT.state,
            sender,
            incarnation,
            sequence: next_sequence(),
            hmac: [0u8; 32],
            payload,
            extension: None,
        }
    }

    /// The canonical bytes the HMAC is computed over: the whole message with
    /// `hmac` zeroed. Both sender and receiver compute this identically.
    ///
    /// This is deterministic only because the payload contains no unordered
    /// collections (`GossipPayload` is `Vec`s and scalars). **Any future map
    /// field must be an ordered map (`BTreeMap`)** — a `HashMap`'s iteration
    /// order varies per process and would silently break cross-node
    /// verification.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, postcard::Error> {
        let mut canonical = self.clone();
        canonical.hmac = [0u8; 32];
        postcard::to_stdvec(&canonical)
    }

    /// Return a copy of this message with `hmac` set to the HMAC of its
    /// canonical bytes under `key`.
    pub fn signed(mut self, key: &ring::hmac::Key) -> Result<Self, postcard::Error> {
        self.hmac = [0u8; 32];
        let tag = crate::sesame::mtls::gossip_hmac::sign(key, &self.canonical_bytes()?);
        // HMAC-SHA256 is always 32 bytes.
        self.hmac.copy_from_slice(&tag);
        Ok(self)
    }

    /// Verify this message's `hmac` against its canonical bytes under `key`.
    /// Returns `false` on any serialisation error or tag mismatch.
    pub fn verify_hmac(&self, key: &ring::hmac::Key) -> bool {
        match self.canonical_bytes() {
            Ok(bytes) => crate::sesame::mtls::gossip_hmac::verify(key, &bytes, &self.hmac),
            Err(_) => false,
        }
    }

    /// The size of this message on the wire, directory extension included.
    /// Signing fills fixed-size tags (postcard writes a byte array as its
    /// bytes, with no length), so it never changes the size.
    /// `usize::MAX` if the message can't be encoded at all.
    pub fn encoded_len(&self) -> usize {
        let extension = self.extension.as_ref().map_or(0, encoded_size);
        encoded_size(self).saturating_add(extension)
    }

    /// Bytes left in the datagram for more piggybacked updates.
    pub fn piggyback_room(&self) -> usize {
        MAX_DATAGRAM_BYTES.saturating_sub(self.encoded_len())
    }

    /// Attach `extension`, replacing any other, if the datagram still fits
    /// with it. Returns the bytes then left for piggybacked updates, and
    /// leaves the message without an extension if it didn't fit: membership
    /// matters more than directory data.
    pub fn attach_extension(&mut self, extension: DirectoryExtension) -> usize {
        self.extension = None;
        let room = self.piggyback_room();
        let cost = encoded_size(&extension);
        if cost > room {
            return room;
        }
        self.extension = Some(extension);
        room - cost
    }
}

/// The process-wide message counter behind [`GossipMessage::sequence`].
///
/// It starts at the wall clock in microseconds, so a restarted node's
/// counter starts above everything its previous run sent (a node sends a
/// few dozen datagrams a second, far fewer than a million). One process
/// runs one gossip node, so a per-process counter is a per-sender counter.
static SEQUENCE: OnceLock<AtomicU64> = OnceLock::new();

/// The next value of the process-wide message counter.
fn next_sequence() -> u64 {
    SEQUENCE
        .get_or_init(|| {
            let micros = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX / 2))
                .unwrap_or(1);
            AtomicU64::new(micros)
        })
        .fetch_add(1, Ordering::Relaxed)
}

/// The payload of a gossip message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum GossipPayload {
    /// Direct probe: "are you alive?"
    Ping {
        /// Piggybacked membership updates.
        updates: Vec<MembershipUpdate>,
    },
    /// Indirect probe request: "please probe this target for me."
    PingReq {
        /// The node to probe.
        target: NodeId,
        /// Who asked for the indirect probe (so the ACK can be routed back).
        requester: NodeId,
        /// Piggybacked membership updates.
        updates: Vec<MembershipUpdate>,
    },
    /// Response to a PING or forwarded PING-REQ.
    Ack {
        /// Piggybacked membership updates.
        updates: Vec<MembershipUpdate>,
        /// The probed node this ACK vouches for when a relay forwards it
        /// (an indirect-probe rescue); `None` when the sender answers for
        /// itself. A forwarded ACK's sender is the relay, which stamped and
        /// sent it, so its sequence number and socket address are the
        /// relay's own, and nobody records the probed node at the relay's
        /// address (M13).
        relayed_for: Option<NodeId>,
    },
    /// Anti-entropy push-pull: part of the sender's full membership table.
    ///
    /// An exchange is a burst of these datagrams, each carrying at most
    /// [`MAX_PIGGYBACK_UPDATES`] entries. The receiver merges every entry
    /// under the normal SWIM precedence (incarnation, then state), exactly as
    /// it would a piggybacked update. Only the first datagram of a request
    /// sets `wants_reply`, and a reply never does, so an exchange is one
    /// push and one pull rather than a ping-pong.
    Sync {
        /// Membership entries from the sender's table, in any state.
        entries: Vec<MembershipUpdate>,
        /// The sequence floors the sender keeps for departed members. A
        /// datagram carries entries or floors, never both, and at most
        /// [`MAX_PIGGYBACK_UPDATES`] of either.
        floors: Vec<SequenceFloor>,
        /// Whether the receiver should answer with its own table.
        wants_reply: bool,
        /// How many members the sender's table holds. A peer that knows more
        /// than a window fewer than the receiver is joining, and a request from it is
        /// answered with a page of the whole table rather than one
        /// anti-entropy window (#2442).
        known_members: u32,
    },
    /// "Your datagram was no newer than what I hold for you." The answer to
    /// a datagram dropped by the freshness check, so a node that restarted
    /// (at incarnation 1, with a counter that may have started lower if its
    /// clock went backwards) refutes past `held_incarnation` and is heard
    /// on its next datagram. Only the node itself can act on it: a recorded
    /// datagram can't refute.
    Stale {
        /// The incarnation of the freshest datagram the sender holds from
        /// the receiver.
        held_incarnation: u64,
        /// That datagram's sequence. The receiver refutes only if it's
        /// fresher than anything the receiver has sent this run, so a
        /// duplicate of a live node's datagram never makes it refute.
        held_sequence: u64,
        /// Piggybacked membership updates.
        updates: Vec<MembershipUpdate>,
    },
}

/// The freshest (incarnation, sequence) a node accepted from a member that
/// has since been reaped, shared in anti-entropy so a node that never heard the member
/// (one that joined later, or restarted) learns it too.
///
/// A receiver drops any later datagram from `node_id` that isn't newer, by
/// incarnation and then sequence, until the floor expires. A genuinely
/// restarted member is told the incarnation and refutes past it (see
/// [`GossipPayload::Stale`]), so the floor only stops old datagrams.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SequenceFloor {
    /// The departed member.
    pub node_id: NodeId,
    /// The incarnation of the freshest datagram accepted from it.
    pub incarnation: u64,
    /// That datagram's sequence.
    pub sequence: u64,
    /// Seconds left before the floor expires. A floor travels with its
    /// remaining time, not a fresh one, so passing it around never makes
    /// it outlive the node that first recorded it.
    pub expires_in_secs: u32,
}

impl GossipPayload {
    /// Extract the piggybacked updates from any payload variant.
    pub fn updates(&self) -> &[MembershipUpdate] {
        match self {
            GossipPayload::Ping { updates }
            | GossipPayload::PingReq { updates, .. }
            | GossipPayload::Ack { updates, .. }
            | GossipPayload::Stale { updates, .. }
            | GossipPayload::Sync {
                entries: updates, ..
            } => updates,
        }
    }

    /// Mutable access to the piggybacked updates of any payload variant.
    pub fn updates_mut(&mut self) -> &mut Vec<MembershipUpdate> {
        match self {
            GossipPayload::Ping { updates }
            | GossipPayload::PingReq { updates, .. }
            | GossipPayload::Ack { updates, .. }
            | GossipPayload::Stale { updates, .. }
            | GossipPayload::Sync {
                entries: updates, ..
            } => updates,
        }
    }
}

/// A single membership update piggybacked on gossip messages.
///
/// Carries the node's identity, its new state and the incarnation number
/// for conflict resolution. The address is included so that nodes learning about a peer through
/// gossip (not direct contact) can reach it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MembershipUpdate {
    /// Which node this update concerns.
    pub node_id: NodeId,
    /// The node's cluster address.
    pub address: SocketAddr,
    /// The reported state of the node.
    pub state: NodeState,
    /// Incarnation number for CRDT-like conflict resolution.
    pub incarnation: u64,
}

impl MembershipUpdate {
    /// The bytes this update adds to a datagram's piggyback list.
    /// `usize::MAX` if it can't be encoded, so it never fits.
    ///
    /// The list's own length prefix is a varint, one byte for up to 127
    /// entries, and a message carries at most
    /// [`MAX_FAILURE_PIGGYBACK_UPDATES`], so adding an update never grows
    /// the prefix.
    pub fn encoded_len(&self) -> usize {
        encoded_size(self)
    }
}

// ---------------------------------------------------------------------------
// Directory extension (Phase 12b.2)
// ---------------------------------------------------------------------------

/// The sender's best knowledge of the current Raft leader, carried on every
/// gossip datagram so nodes outside the voter set can route to the leader.
///
/// The leader originates its own hint (from its Raft metrics and its
/// configured endpoints); every other node just relays the highest-term hint
/// it has seen. Terms only grow in Raft, so `term` resolves conflicts: a
/// deposed leader's stale hint always loses to the new leader's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaderHint {
    /// The leader's gossip node id.
    pub node_id: NodeId,
    /// The Raft term this hint was observed under.
    pub term: u64,
    /// The leader's recovery epoch (#424). A recovered council restarts its
    /// term line, so hints order by epoch first and term second: otherwise
    /// a stale hint from the replaced council's higher term would win.
    pub recovery_epoch: u64,
    /// The leader's advertised HTTP API endpoint.
    pub api_address: SocketAddr,
    /// The leader's advertised reporting-tree endpoint.
    pub reporting_address: SocketAddr,
}

/// Per-datagram node-directory extension.
///
/// Carries the sending node's advertised control-plane endpoints and its
/// best leader hint. Appended after the postcard-encoded [`GossipMessage`]
/// rather than inside it, with its own HMAC, so a missing or bad extension
/// costs directory data but never the membership payload — see
/// [`encode_datagram`].
///
/// `node_id` names the node the endpoints belong to: the node that stamped
/// the datagram, which is always `GossipMessage::sender`. A receiver
/// ignores an extension that names anyone else, so directory data is bound
/// to the sender's sequence number like the rest of the message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DirectoryExtension {
    /// The node these endpoints belong to (the stamping node).
    pub node_id: NodeId,
    /// This node's advertised HTTP API endpoint.
    pub api_address: SocketAddr,
    /// This node's advertised reporting-tree endpoint.
    pub reporting_address: SocketAddr,
    /// Best known leader, relayed epidemically; highest term wins.
    pub leader: Option<LeaderHint>,
    /// How long ago, in milliseconds, the stamping node last heard
    /// `leader` fresh: zero when it is the leader stamping its own hint.
    /// A relay passes on the age it holds, so a hint nobody re-advertises
    /// ages everywhere and expires (#2406,
    /// [`LEADER_HINT_EXPIRY`](super::directory::LEADER_HINT_EXPIRY)).
    pub leader_age_ms: u32,
    /// The stamping node's placement labels (zone, rack, gpu_model, …).
    /// Bounded on the way out by [`bounded_labels`] so gossip datagrams
    /// stay under the UDP budget. `BTreeMap` for a deterministic wire
    /// order (a `HashMap` would break the HMAC across nodes).
    pub labels: BTreeMap<String, String>,
    /// Whether the stamping node's disk has been under sustained pressure long
    /// enough that it should resign its council seat (12b.2 T3). A voter only
    /// knows its OWN disk locally; advertising this bit is how the leader (who
    /// runs the reconciler) learns which OTHER voters are pressured and must be
    /// replaced. The extension HMAC covers it, so a flipped `disk_pressured`
    /// bit fails verification.
    pub disk_pressured: bool,
    /// The stamping node's recovery epoch (#424), or `None` while it holds
    /// none (a fresh node no council has contacted yet). A restarted voter
    /// reads its peers' epochs here to learn, before it serves Raft, whether
    /// a recovery replaced its council.
    pub recovery_epoch: Option<u64>,
    /// The recovery that started the stamping node's epoch (#694): `None`
    /// at epoch 0, or while it holds no epoch. Two nodes advertising the
    /// same epoch with different ids belong to two councils that came from
    /// separate recoveries; each fences itself as a split when it sees the
    /// other's advertisement.
    pub recovery_id: Option<crate::council::types::RecoveryId>,
    /// The kinds of job the stamping node runs (#788), or `None` while it
    /// has no task executor to say. The leader refuses a job run at
    /// submission when every live node's summary refuses it. Nine bytes, so
    /// it never crowds out the membership updates beside it.
    pub jobs: Option<crate::meat::job_capability::JobCapabilities>,
    /// HMAC-SHA256 over the carrying message's canonical bytes plus this
    /// extension with `hmac` zeroed. Zeroed when gossip runs unkeyed.
    pub hmac: [u8; 32],
    /// Whether `[ingress]` is enabled in the stamping node's config now. It
    /// says nothing about whether the node has served a request. Per-app
    /// request counts stay on the node that served them, so a query for them
    /// asks only the nodes that say yes here, or haven't been heard. The
    /// extension HMAC covers it, though it comes after `hmac`.
    pub ingress: bool,
}

/// Trim a label set to what a gossip datagram can safely carry: at most
/// [`MAX_DIRECTORY_LABELS`] keys, each key and value at most
/// [`MAX_DIRECTORY_LABEL_LEN`] bytes. Over-long entries are skipped, not
/// truncated (a half a value would mis-match a placement constraint).
pub fn bounded_labels(labels: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut bytes = 0usize;
    for (k, v) in labels {
        if out.len() >= MAX_DIRECTORY_LABELS {
            break;
        }
        if k.len() > MAX_DIRECTORY_LABEL_LEN || v.len() > MAX_DIRECTORY_LABEL_LEN {
            continue;
        }
        let cost = k.len() + v.len();
        if bytes + cost > MAX_DIRECTORY_LABEL_BYTES {
            break;
        }
        bytes += cost;
        out.insert(k.clone(), v.clone());
    }
    out
}

/// The biggest extension a node with this name and these labels can stamp:
/// IPv6 endpoints, a leader with the longest name, a recovery claim and every
/// number at its largest.
fn largest_extension(node_id: &NodeId, labels: &BTreeMap<String, String>) -> DirectoryExtension {
    let address = SocketAddr::from(([0xffff; 8], u16::MAX));
    DirectoryExtension {
        node_id: node_id.clone(),
        api_address: address,
        reporting_address: address,
        leader: Some(LeaderHint {
            node_id: longest_peer_name(),
            term: u64::MAX,
            recovery_epoch: u64::MAX,
            api_address: address,
            reporting_address: address,
        }),
        leader_age_ms: u32::MAX,
        labels: labels.clone(),
        disk_pressured: true,
        recovery_epoch: Some(u64::MAX),
        recovery_id: Some(crate::council::types::RecoveryId(u128::MAX)),
        jobs: Some(crate::meat::job_capability::JobCapabilities {
            host: true,
            host_limits: true,
            containers: true,
            singleton_images: true,
            singleton_image_limits: true,
            encrypted_env: true,
            network_policy: true,
            mount_isolation: true,
            binaries: true,
        }),
        hmac: [0xff; 32],
        ingress: true,
    }
}

/// A peer's name of the longest length a node may have.
fn longest_peer_name() -> NodeId {
    NodeId::new("n".repeat(crate::config::node::MAX_NODE_NAME_BYTES))
}

/// How many bytes too long the largest probe of a node with this name and
/// these labels would be, or `None` when every probe carries its directory.
///
/// A probe the directory doesn't fit goes out without it, so the node's peers
/// would never learn its labels or its API address (#3454).
pub fn largest_probe_overrun(node_id: &NodeId, labels: &BTreeMap<String, String>) -> Option<usize> {
    let updates = Vec::new;
    [
        GossipPayload::Ping { updates: updates() },
        GossipPayload::PingReq {
            target: longest_peer_name(),
            requester: longest_peer_name(),
            updates: updates(),
        },
        GossipPayload::Ack {
            updates: updates(),
            relayed_for: Some(longest_peer_name()),
        },
    ]
    .into_iter()
    .map(|payload| {
        let mut message = GossipMessage::new(node_id.clone(), u64::MAX, payload);
        message.sequence = u64::MAX;
        message.extension = Some(largest_extension(node_id, labels));
        message.encoded_len().saturating_sub(MAX_DATAGRAM_BYTES)
    })
    .max()
    .filter(|overrun| *overrun > 0)
}

impl DirectoryExtension {
    /// The canonical bytes the extension HMAC covers: the extension with
    /// `hmac` zeroed. Combined with the carrying message's canonical bytes
    /// so a valid extension can't be detached and replayed onto another
    /// message.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, postcard::Error> {
        let mut canonical = self.clone();
        canonical.hmac = [0u8; 32];
        postcard::to_stdvec(&canonical)
    }

    /// Return a copy with `hmac` set over `message_canonical` plus this
    /// extension's canonical bytes, under `key`.
    pub fn signed(
        mut self,
        key: &ring::hmac::Key,
        message_canonical: &[u8],
    ) -> Result<Self, postcard::Error> {
        self.hmac = [0u8; 32];
        let mut bytes = message_canonical.to_vec();
        bytes.extend(self.canonical_bytes()?);
        let tag = crate::sesame::mtls::gossip_hmac::sign(key, &bytes);
        // HMAC-SHA256 is always 32 bytes.
        self.hmac.copy_from_slice(&tag);
        Ok(self)
    }

    /// Verify this extension's `hmac` against the carrying message's
    /// canonical bytes under `key`. Returns `false` on any serialisation
    /// error or tag mismatch.
    pub fn verify_hmac(&self, key: &ring::hmac::Key, message_canonical: &[u8]) -> bool {
        match self.canonical_bytes() {
            Ok(ext_bytes) => {
                let mut bytes = message_canonical.to_vec();
                bytes.extend(ext_bytes);
                crate::sesame::mtls::gossip_hmac::verify(key, &bytes, &self.hmac)
            }
            Err(_) => false,
        }
    }
}

/// Encode a gossip message (and its directory extension, if any) into a
/// single datagram: `postcard(message) || postcard(extension)`.
///
/// The extension is optional within one explicit format generation.
/// postcard fields are positional, so extension bytes follow the message
/// body, and a decoder finds them in whatever the body leaves over.
pub fn encode_datagram(message: &GossipMessage) -> Result<Vec<u8>, postcard::Error> {
    // `extension` is `#[serde(skip)]`, so it's encoded separately.
    let mut bytes = postcard::to_stdvec(message)?;
    if let Some(extension) = &message.extension {
        bytes.extend(postcard::to_stdvec(extension)?);
    }
    Ok(bytes)
}

/// Why a datagram was refused before it reached the gossip state machine.
#[derive(Debug, thiserror::Error)]
pub enum DatagramError {
    /// Longer than any peer sends: [`MAX_DATAGRAM_BYTES`].
    #[error("datagram of {len} bytes exceeds the {MAX_DATAGRAM_BYTES}-byte budget")]
    TooLarge { len: usize },
    /// The first byte names another protocol generation.
    #[error("incompatible gossip protocol")]
    IncompatibleProtocol,
    /// The sender's durable state generation differs from ours.
    #[error("incompatible gossip state format")]
    IncompatibleState,
    /// The bytes aren't a postcard-encoded [`GossipMessage`].
    #[error("malformed datagram: {0}")]
    Decode(postcard::Error),
}

crate::error_chain::cause_from!(DatagramError::Decode(postcard::Error),);

/// Decode a supported datagram, rejecting protocol/state mismatches.
/// An absent or malformed directory extension does not invalidate the
/// membership payload; callers still require endpoint/readiness evidence.
pub fn decode_datagram(bytes: &[u8]) -> Result<GossipMessage, DatagramError> {
    // The HMAC lives *inside* the encoded message, so we cannot authenticate
    // before decoding — decoding is how we get the tag. That makes this the
    // one place where unauthenticated bytes from any sender reach a
    // deserialiser, so bound what that deserialiser can be asked to do (O20).
    //
    // First, the size: no peer sends more than the budget, so a longer
    // datagram is refused before decoding starts.
    if bytes.len() > MAX_DATAGRAM_BYTES {
        return Err(DatagramError::TooLarge { len: bytes.len() });
    }
    // postcard writes a `u8` as one raw byte, so the protocol generation is
    // still the first byte, and an older generation (bincode, before 53) is
    // refused here instead of being misread as varints.
    if bytes.first() != Some(&GossipMessage::VERSION) {
        return Err(DatagramError::IncompatibleProtocol);
    }

    // Second, the length prefixes. One inside a 1400-byte datagram can claim
    // a multi-gigabyte `Vec`: the same "a number is a promise, not a fact"
    // mistake as the Raft frame reader (O6), one layer down. postcard reads
    // from the slice it's given and never past it. A string's claimed length
    // is checked against the bytes left before anything is copied, and a
    // sequence that claims more elements than there are bytes left gets no
    // capacity reserved up front (serde's `Vec` caps what it reserves in any
    // case). So an over-long claim is a decode error, not an allocation.
    // `a_hostile_length_prefix_is_a_decode_error` pins that.
    //
    // `take_from_bytes` hands back what the message didn't use: the
    // directory extension, if the sender attached one.
    let (mut message, rest) = postcard::take_from_bytes::<GossipMessage>(bytes)?;
    if message.state_format != crate::compatibility::CURRENT.state {
        return Err(DatagramError::IncompatibleState);
    }
    if !rest.is_empty()
        && let Ok((extension, _)) = postcard::take_from_bytes::<DirectoryExtension>(rest)
    {
        message.extension = Some(extension);
    }
    Ok(message)
}

/// The postcard-encoded size of `value`, or `usize::MAX` if it can't be
/// encoded at all, so it never fits a budget.
fn encoded_size<T: Serialize + ?Sized>(value: &T) -> usize {
    postcard::experimental::serialized_size(value).unwrap_or(usize::MAX)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incompatible_gossip_generation_is_refused() {
        for version in [1, 255] {
            let mut message = a_message();
            message.version = version;
            assert!(decode_datagram(&encode_datagram(&message).unwrap()).is_err());
        }
    }

    #[test]
    fn incompatible_gossip_state_format_is_refused() {
        let mut message = a_message();
        message.state_format = 99;
        assert!(decode_datagram(&encode_datagram(&message).unwrap()).is_err());
    }

    #[test]
    fn gossip_message_new_sets_version_and_zeroed_hmac() {
        let msg = GossipMessage::new(
            NodeId::new("node-1"),
            1,
            GossipPayload::Ping { updates: vec![] },
        );
        assert_eq!(msg.version, GossipMessage::VERSION);
        assert_eq!(msg.hmac, [0u8; 32]);
        assert_eq!(msg.sender, NodeId::new("node-1"));
        assert_eq!(msg.incarnation, 1);
    }

    fn a_message() -> GossipMessage {
        GossipMessage::new(
            NodeId::new("sender"),
            5,
            GossipPayload::Ping {
                updates: vec![MembershipUpdate {
                    node_id: NodeId::new("target"),
                    address: test_addr(),
                    state: NodeState::Alive,
                    incarnation: 3,
                }],
            },
        )
    }

    #[test]
    fn canonical_bytes_are_identical_regardless_of_hmac_contents() {
        let mut a = a_message();
        let mut b = a.clone();
        a.hmac = [1u8; 32];
        b.hmac = [2u8; 32];
        assert_eq!(a.canonical_bytes().unwrap(), b.canonical_bytes().unwrap());
    }

    #[test]
    fn signed_message_verifies_with_the_same_key() {
        let key = crate::sesame::mtls::gossip_hmac::derive_gossip_key(&[3u8; 32]);
        let signed = a_message().signed(&key).unwrap();
        assert_ne!(signed.hmac, [0u8; 32]);
        assert!(signed.verify_hmac(&key));
    }

    #[test]
    fn signed_message_fails_verification_after_payload_is_mutated() {
        let key = crate::sesame::mtls::gossip_hmac::derive_gossip_key(&[3u8; 32]);
        let mut signed = a_message().signed(&key).unwrap();
        signed.incarnation += 1;
        assert!(!signed.verify_hmac(&key));
    }

    #[test]
    fn signed_message_fails_verification_under_a_different_key() {
        let key = crate::sesame::mtls::gossip_hmac::derive_gossip_key(&[3u8; 32]);
        let other = crate::sesame::mtls::gossip_hmac::derive_gossip_key(&[4u8; 32]);
        let signed = a_message().signed(&key).unwrap();
        assert!(!signed.verify_hmac(&other));
    }

    fn test_addr() -> std::net::SocketAddr {
        std::net::SocketAddr::from(([127, 0, 0, 1], 9000))
    }

    #[test]
    fn gossip_payload_updates_extracts_from_ping() {
        let updates = vec![MembershipUpdate {
            node_id: NodeId::new("node-2"),
            address: test_addr(),
            state: NodeState::Alive,
            incarnation: 1,
        }];
        let payload = GossipPayload::Ping {
            updates: updates.clone(),
        };
        assert_eq!(payload.updates(), &updates);
    }

    #[test]
    fn gossip_payload_updates_extracts_from_ping_req() {
        let updates = vec![MembershipUpdate {
            node_id: NodeId::new("node-3"),
            address: test_addr(),
            state: NodeState::Suspect,
            incarnation: 2,
        }];
        let payload = GossipPayload::PingReq {
            target: NodeId::new("node-2"),
            requester: NodeId::new("node-1"),
            updates: updates.clone(),
        };
        assert_eq!(payload.updates(), &updates);
    }

    #[test]
    fn gossip_payload_updates_extracts_from_ack() {
        let payload = GossipPayload::Ack {
            updates: vec![],
            relayed_for: None,
        };
        assert!(payload.updates().is_empty());
    }

    fn a_sync_message(wants_reply: bool) -> GossipMessage {
        let entries = (0..MAX_PIGGYBACK_UPDATES)
            .map(|i| MembershipUpdate {
                node_id: NodeId::new(format!("node-{i}")),
                address: test_addr(),
                state: NodeState::Dead,
                incarnation: i as u64,
            })
            .collect();
        GossipMessage::new(
            NodeId::new("sender"),
            3,
            GossipPayload::Sync {
                entries,
                floors: vec![],
                wants_reply,
                known_members: u32::MAX,
            },
        )
    }

    #[test]
    fn sync_datagram_round_trips_with_its_entries_and_reply_flag() {
        let msg = a_sync_message(true);
        let decoded = decode_datagram(&encode_datagram(&msg).unwrap()).unwrap();
        assert_eq!(decoded.payload.updates(), msg.payload.updates());
        assert!(matches!(
            decoded.payload,
            GossipPayload::Sync {
                wants_reply: true,
                ..
            }
        ));
    }

    #[test]
    fn sync_entries_are_covered_by_the_message_hmac() {
        let key = crate::sesame::mtls::gossip_hmac::derive_gossip_key(&[3u8; 32]);
        let mut signed = a_sync_message(false).signed(&key).unwrap();
        assert!(signed.verify_hmac(&key));
        // A forged resurrection inside a signed sync must not verify.
        if let GossipPayload::Sync { entries, .. } = &mut signed.payload {
            entries[0].state = NodeState::Alive;
            entries[0].incarnation = u64::MAX;
        }
        assert!(!signed.verify_hmac(&key));
    }

    #[test]
    fn a_full_sync_datagram_fits_the_udp_budget() {
        // 63-byte names (the longest DNS label) and IPv6 addresses for the
        // sender and every entry: the worst case a sync datagram carries.
        // Sync goes out without a directory extension, so this is all of it.
        let long_name = |i: u64| NodeId::new(format!("{}{i}", "n".repeat(62)));
        let mut msg = a_sync_message(true);
        msg.sender = long_name(9);
        msg.incarnation = u64::MAX;
        if let GossipPayload::Sync { entries, .. } = &mut msg.payload {
            for entry in entries.iter_mut() {
                entry.node_id = long_name(entry.incarnation);
                entry.address = "[fd00::1]:9443".parse().unwrap();
                entry.incarnation = u64::MAX;
            }
        }
        let datagram = encode_datagram(&msg).unwrap();
        assert!(
            datagram.len() < 1400,
            "full sync datagram too large: {} bytes",
            datagram.len()
        );
    }

    #[test]
    fn a_full_floor_datagram_fits_the_udp_budget() {
        // Floors go in their own sync datagrams, at most
        // MAX_PIGGYBACK_UPDATES each, with the longest names and the
        // largest values every varint can carry.
        let long_name = |i: u64| NodeId::new(format!("{}{i}", "n".repeat(62)));
        let floors = (0..MAX_PIGGYBACK_UPDATES as u64)
            .map(|i| SequenceFloor {
                node_id: long_name(i),
                incarnation: u64::MAX,
                sequence: u64::MAX,
                expires_in_secs: u32::MAX,
            })
            .collect();
        let mut msg = GossipMessage::new(
            long_name(9),
            u64::MAX,
            GossipPayload::Sync {
                entries: vec![],
                floors,
                wants_reply: false,
                known_members: u32::MAX,
            },
        );
        msg.sequence = u64::MAX;
        let datagram = encode_datagram(&msg).unwrap();
        assert!(
            datagram.len() < MAX_DATAGRAM_BYTES,
            "full floor datagram too large: {} bytes",
            datagram.len()
        );
        let decoded = decode_datagram(&datagram).unwrap();
        let GossipPayload::Sync { floors, .. } = decoded.payload else {
            panic!("a sync datagram decoded as something else");
        };
        assert_eq!(floors.len(), MAX_PIGGYBACK_UPDATES);
    }

    // -- datagram byte budget (#696) -----------------------------------------

    /// A 63-byte (DNS-label-length) node name.
    fn longest_name(tag: u64) -> NodeId {
        let tag = tag.to_string();
        NodeId::new(format!("{}{tag}", "n".repeat(63 - tag.len())))
    }

    fn ipv6(port: u16) -> SocketAddr {
        SocketAddr::from((
            [
                0xfd00, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff,
            ],
            port,
        ))
    }

    /// The biggest extension a node can stamp: 63-byte names, IPv6
    /// endpoints, a leader hint, a recovery claim and a full label set (16
    /// labels using every byte of the label budget).
    fn worst_case_extension() -> DirectoryExtension {
        let labels: BTreeMap<String, String> = (0..MAX_DIRECTORY_LABELS)
            .map(|i| (format!("{i:0>16}"), "v".repeat(16)))
            .collect();
        let labels = bounded_labels(&labels);
        assert_eq!(labels.len(), MAX_DIRECTORY_LABELS);
        assert_eq!(
            labels.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>(),
            MAX_DIRECTORY_LABEL_BYTES
        );
        largest_extension(&longest_name(1), &labels)
    }

    /// The job summary with every flag set (#788).
    fn every_job_capability() -> crate::meat::job_capability::JobCapabilities {
        crate::meat::job_capability::JobCapabilities {
            host: true,
            host_limits: true,
            containers: true,
            singleton_images: true,
            singleton_image_limits: true,
            encrypted_env: true,
            network_policy: true,
            mount_isolation: true,
            binaries: true,
        }
    }

    /// #788: the job summary stays small, since it rides every probe.
    #[test]
    fn the_job_summary_costs_ten_bytes_at_most() {
        let cost = postcard::experimental::serialized_size(&Some(every_job_capability())).unwrap();
        assert!(cost <= 10, "job summary costs {cost} bytes");
    }

    /// #788: a node with a 63-byte name, IPv6 endpoints, a leader hint, a
    /// recovery claim and a full label set still fits its job summary in a
    /// probe, with room left for a membership update.
    #[test]
    fn a_worst_case_extension_with_job_capabilities_still_carries_an_update() {
        assert!(worst_case_extension().jobs.is_some());
        let mut message = GossipMessage::new(
            longest_name(1),
            u64::MAX,
            GossipPayload::Ping { updates: vec![] },
        );
        message.sequence = u64::MAX;
        message.attach_extension(worst_case_extension());
        assert_eq!(
            message
                .extension
                .as_ref()
                .and_then(|extension| extension.jobs),
            Some(every_job_capability())
        );
        assert!(fill_worst_case(GossipPayload::Ping { updates: vec![] }) >= 1);
    }

    fn worst_case_update(tag: u64) -> MembershipUpdate {
        MembershipUpdate {
            node_id: longest_name(tag),
            address: ipv6(9443),
            state: NodeState::Suspect,
            incarnation: u64::MAX,
        }
    }

    /// Stamp the worst-case extension on `payload`, fill the room it leaves
    /// with worst-case updates, and check the signed datagram fits and that
    /// the room the message reported was exact. Returns how many updates it
    /// carried.
    fn fill_worst_case(payload: GossipPayload) -> usize {
        let mut message = GossipMessage::new(longest_name(1), u64::MAX, payload);
        message.sequence = u64::MAX;
        let mut room = message.attach_extension(worst_case_extension());
        assert!(
            message.extension.is_some(),
            "the worst-case extension must fit beside a worst-case header"
        );
        assert_eq!(room, message.piggyback_room());
        let mut carried = 0;
        for update in (10..).map(worst_case_update) {
            let cost = update.encoded_len();
            if carried == MAX_PIGGYBACK_UPDATES || cost > room {
                break;
            }
            room -= cost;
            message.payload.updates_mut().push(update);
            carried += 1;
        }

        let key = crate::sesame::mtls::gossip_hmac::derive_gossip_key(&[3u8; 32]);
        let mut signed = message.signed(&key).unwrap();
        let extension = signed.extension.take().unwrap();
        let canonical = signed.canonical_bytes().unwrap();
        signed.extension = Some(extension.signed(&key, &canonical).unwrap());
        let datagram = encode_datagram(&signed).unwrap();
        assert!(
            datagram.len() <= MAX_DATAGRAM_BYTES,
            "datagram of {} bytes exceeds the {MAX_DATAGRAM_BYTES}-byte budget",
            datagram.len()
        );
        assert_eq!(datagram.len(), signed.encoded_len());
        assert_eq!(datagram.len(), MAX_DATAGRAM_BYTES - room);
        carried
    }

    #[test]
    fn worst_case_ping_with_full_extension_fits_the_udp_budget() {
        let carried = fill_worst_case(GossipPayload::Ping { updates: vec![] });
        assert!(
            carried >= 1,
            "a worst-case ping must still carry at least one update"
        );
    }

    #[test]
    fn worst_case_ack_and_ping_req_fit_the_udp_budget() {
        fill_worst_case(GossipPayload::Ack {
            updates: vec![],
            relayed_for: Some(longest_name(3)),
        });
        fill_worst_case(GossipPayload::PingReq {
            target: longest_name(3),
            requester: longest_name(4),
            updates: vec![],
        });
    }

    /// #3454: a node whose extension doesn't fit a probe is never heard, so
    /// Bun asks before it starts. The longest name with the most labels
    /// fits; a name no node may have doesn't.
    #[test]
    fn the_largest_extension_is_checked_against_every_probe() {
        let labels = worst_case_extension().labels;
        assert!(largest_probe_overrun(&longest_name(1), &labels).is_none());
        // What the tightest probe leaves spare, by adding to the name.
        let spare = (1..MAX_DATAGRAM_BYTES)
            .find(|extra| {
                let name = NodeId::new("n".repeat(63 + extra));
                largest_probe_overrun(&name, &labels).is_some()
            })
            .expect("some name is too long");
        assert!(spare > 1, "nothing to spare");
        let over = largest_probe_overrun(&NodeId::new("n".repeat(63 + spare)), &labels);
        assert!(
            over.is_some_and(|bytes| (1..=4).contains(&bytes)),
            "{over:?}"
        );
    }

    #[test]
    fn an_extension_that_cannot_fit_is_left_off() {
        let mut message = GossipMessage::new(
            NodeId::new("x".repeat(MAX_DATAGRAM_BYTES)),
            1,
            GossipPayload::Ping { updates: vec![] },
        );
        assert_eq!(message.attach_extension(worst_case_extension()), 0);
        assert!(message.extension.is_none());
    }

    #[test]
    fn every_new_message_has_a_higher_sequence() {
        let first = a_message();
        let second = a_message();
        assert!(second.sequence > first.sequence);
    }

    #[test]
    fn the_sequence_is_covered_by_the_message_hmac() {
        let key = crate::sesame::mtls::gossip_hmac::derive_gossip_key(&[3u8; 32]);
        let mut signed = a_message().signed(&key).unwrap();
        signed.sequence += 1;
        assert!(!signed.verify_hmac(&key));
    }

    #[test]
    fn membership_update_serialisation_round_trip() {
        let update = MembershipUpdate {
            node_id: NodeId::new("node-1"),
            address: test_addr(),
            state: NodeState::Suspect,
            incarnation: 42,
        };
        let json = serde_json::to_string(&update).unwrap();
        let decoded: MembershipUpdate = serde_json::from_str(&json).unwrap();
        assert_eq!(update, decoded);
    }

    // -- directory extension wire tolerance (12b.2) ---------------------------

    fn an_extension() -> DirectoryExtension {
        DirectoryExtension {
            node_id: NodeId::new("sender"),
            api_address: SocketAddr::from(([127, 0, 0, 1], 9117)),
            reporting_address: SocketAddr::from(([127, 0, 0, 1], 9445)),
            leader: Some(LeaderHint {
                node_id: NodeId::new("leader"),
                term: 7,
                recovery_epoch: 0,
                api_address: SocketAddr::from(([10, 0, 0, 1], 9117)),
                reporting_address: SocketAddr::from(([10, 0, 0, 1], 9445)),
            }),
            leader_age_ms: 0,
            labels: BTreeMap::from([("zone".to_string(), "us-east".to_string())]),
            disk_pressured: false,
            recovery_epoch: None,
            recovery_id: None,
            jobs: None,
            ingress: true,
            hmac: [0u8; 32],
        }
    }

    #[test]
    fn datagram_round_trip_preserves_the_extension() {
        let mut msg = a_message();
        msg.extension = Some(an_extension());
        let datagram = encode_datagram(&msg).unwrap();

        let decoded = decode_datagram(&datagram).unwrap();
        assert_eq!(decoded.extension, Some(an_extension()));
        assert_eq!(decoded.sender, msg.sender);
    }

    #[test]
    fn garbage_trailing_bytes_drop_the_extension_not_the_message() {
        let msg = a_message();
        let mut datagram = encode_datagram(&msg).unwrap();
        datagram.extend_from_slice(&[0xFF, 0x01]);

        let decoded = decode_datagram(&datagram).unwrap();
        assert_eq!(decoded.sender, msg.sender);
        // Two junk bytes can't decode as an extension — dropped silently.
        assert!(decoded.extension.is_none());
    }

    #[test]
    fn extension_is_excluded_from_message_canonical_bytes() {
        let without = a_message();
        let mut with = without.clone();
        with.extension = Some(an_extension());
        // The message HMAC must not change when an extension is attached,
        // so a datagram whose extension is dropped still verifies.
        assert_eq!(
            with.canonical_bytes().unwrap(),
            without.canonical_bytes().unwrap()
        );
    }

    #[test]
    fn signed_extension_verifies_and_rejects_detach_and_tamper() {
        let key = crate::sesame::mtls::gossip_hmac::derive_gossip_key(&[3u8; 32]);
        let msg = a_message().signed(&key).unwrap();
        let canonical = msg.canonical_bytes().unwrap();
        let ext = an_extension().signed(&key, &canonical).unwrap();
        assert!(ext.verify_hmac(&key, &canonical));

        // Tampered content fails.
        let mut tampered = ext.clone();
        tampered.api_address = SocketAddr::from(([9, 9, 9, 9], 1));
        assert!(!tampered.verify_hmac(&key, &canonical));

        // Detached onto a different message fails.
        let other = GossipMessage::new(
            NodeId::new("other"),
            1,
            GossipPayload::Ping { updates: vec![] },
        );
        assert!(!ext.verify_hmac(&key, &other.canonical_bytes().unwrap()));
    }

    #[test]
    fn extension_stays_within_the_udp_budget() {
        let mut msg = a_message();
        msg.extension = Some(an_extension());
        let plain = postcard::to_stdvec(&msg).unwrap();
        let datagram = encode_datagram(&msg).unwrap();
        // The extension costs well under 200 bytes of the 1400-byte budget.
        assert!(
            datagram.len() - plain.len() < 200,
            "extension too large: {} bytes",
            datagram.len() - plain.len()
        );
    }

    #[test]
    fn extension_carries_labels_round_trip() {
        let mut msg = a_message();
        msg.extension = Some(an_extension());
        let datagram = encode_datagram(&msg).unwrap();
        let decoded = decode_datagram(&datagram).unwrap();
        let labels = &decoded.extension.unwrap().labels;
        assert_eq!(labels.get("zone").map(String::as_str), Some("us-east"));
    }

    #[test]
    fn extension_carries_disk_pressured_round_trip() {
        let mut ext = an_extension();
        ext.disk_pressured = true;
        let mut msg = a_message();
        msg.extension = Some(ext);
        let datagram = encode_datagram(&msg).unwrap();
        let decoded = decode_datagram(&datagram).unwrap();
        assert!(decoded.extension.unwrap().disk_pressured);
    }

    /// #788: the job summary survives the wire, and the extension HMAC
    /// covers it, so nobody can make a node look able to run what it
    /// refuses.
    #[test]
    fn job_capabilities_round_trip_under_the_extension_hmac() {
        let key = crate::sesame::mtls::gossip_hmac::derive_gossip_key(&[3u8; 32]);
        let msg = a_message().signed(&key).unwrap();
        let canonical = msg.canonical_bytes().unwrap();
        let mut ext = an_extension();
        ext.jobs = Some(crate::meat::job_capability::JobCapabilities {
            containers: false,
            ..every_job_capability()
        });
        let signed = ext.signed(&key, &canonical).unwrap();
        assert!(signed.verify_hmac(&key, &canonical));

        let mut carrying = msg.clone();
        carrying.extension = Some(signed.clone());
        let decoded = decode_datagram(&encode_datagram(&carrying).unwrap()).unwrap();
        assert_eq!(decoded.extension.unwrap().jobs, signed.jobs);

        let mut tampered = signed;
        if let Some(jobs) = tampered.jobs.as_mut() {
            jobs.containers = true;
        }
        assert!(!tampered.verify_hmac(&key, &canonical));
    }

    #[test]
    fn signed_extension_rejects_a_flipped_disk_pressured_bit() {
        let key = crate::sesame::mtls::gossip_hmac::derive_gossip_key(&[3u8; 32]);
        let msg = a_message().signed(&key).unwrap();
        let canonical = msg.canonical_bytes().unwrap();
        let mut ext = an_extension();
        ext.disk_pressured = false;
        let signed = ext.signed(&key, &canonical).unwrap();
        assert!(signed.verify_hmac(&key, &canonical));

        // Flip only the disk-pressure bit: the HMAC must reject it.
        let mut tampered = signed.clone();
        tampered.disk_pressured = true;
        assert!(!tampered.verify_hmac(&key, &canonical));
    }

    /// The field comes after `hmac`, and the HMAC still covers it: it's over
    /// the whole extension with only `hmac` zeroed.
    #[test]
    fn a_flipped_ingress_bit_in_a_signed_datagram_fails_verification() {
        let key = crate::sesame::mtls::gossip_hmac::derive_gossip_key(&[3u8; 32]);
        for ingress in [true, false] {
            let mut msg = a_message().signed(&key).unwrap();
            let canonical = msg.canonical_bytes().unwrap();
            let ext = DirectoryExtension {
                ingress,
                ..an_extension()
            };
            msg.extension = Some(ext.signed(&key, &canonical).unwrap());
            let mut datagram = encode_datagram(&msg).unwrap();
            let received = decode_datagram(&datagram).unwrap().extension.unwrap();
            assert_eq!(received.ingress, ingress);
            assert!(received.verify_hmac(&key, &canonical));

            // It's the datagram's last byte.
            *datagram.last_mut().unwrap() ^= 1;
            let flipped = decode_datagram(&datagram).unwrap().extension.unwrap();
            assert_eq!(flipped.ingress, !ingress);
            assert!(!flipped.verify_hmac(&key, &canonical));
        }
    }

    #[test]
    fn bounded_labels_caps_key_count_and_length() {
        let mut labels = BTreeMap::new();
        for i in 0..100 {
            labels.insert(format!("k{i:03}"), "v".to_string());
        }
        labels.insert("toolong".to_string(), "x".repeat(200));
        let bounded = bounded_labels(&labels);
        assert_eq!(bounded.len(), MAX_DIRECTORY_LABELS);
        // The over-long value was skipped entirely.
        assert!(!bounded.contains_key("toolong"));
        // Truncation is deterministic (lowest keys survive).
        assert!(bounded.contains_key("k000"));
    }

    #[test]
    fn labelled_extension_stays_within_the_udp_budget() {
        let mut labels = BTreeMap::new();
        for i in 0..MAX_DIRECTORY_LABELS {
            labels.insert(format!("key{i:02}"), "value".repeat(4));
        }
        let mut ext = an_extension();
        ext.labels = bounded_labels(&labels);
        let mut msg = a_message();
        msg.extension = Some(ext);
        let plain = postcard::to_stdvec(&msg).unwrap();
        let datagram = encode_datagram(&msg).unwrap();
        // A full label set plus endpoints stays well under the 1400-byte MTU.
        assert!(
            datagram.len() < 1400,
            "labelled datagram too large: {} bytes",
            datagram.len()
        );
        assert!(datagram.len() > plain.len());
    }

    #[test]
    fn gossip_message_serialisation_round_trip() {
        let msg = GossipMessage::new(
            NodeId::new("sender"),
            5,
            GossipPayload::Ping {
                updates: vec![MembershipUpdate {
                    node_id: NodeId::new("target"),
                    address: test_addr(),
                    state: NodeState::Dead,
                    incarnation: 3,
                }],
            },
        );
        let json = serde_json::to_string(&msg).unwrap();
        let decoded: GossipMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.version, msg.version);
        assert_eq!(decoded.sender, msg.sender);
        assert_eq!(decoded.incarnation, msg.incarnation);
    }

    /// The wire encoding is postcard's: varint integers, a `u8` as one raw
    /// byte (so the protocol generation stays the first byte), strings and
    /// sequences behind a varint length. Pin the exact bytes of a small
    /// message so a codec or configuration change shows up here, not as a
    /// cluster whose nodes silently stop understanding each other.
    #[test]
    fn the_gossip_wire_bytes_are_pinned() {
        let mut msg =
            GossipMessage::new(NodeId::new("a"), 1, GossipPayload::Ping { updates: vec![] });
        msg.sequence = 2;
        let state = u8::try_from(crate::compatibility::CURRENT.state).unwrap();
        assert!(state < 0x80, "a one-byte varint");

        let mut expected = vec![GossipMessage::VERSION, state, 1, b'a', 1, 2];
        expected.extend([0u8; 32]); // hmac
        expected.extend([0, 0]); // Ping, no updates
        assert_eq!(encode_datagram(&msg).unwrap(), expected);
        assert_eq!(msg.encoded_len(), expected.len());

        let decoded = decode_datagram(&expected).expect("pinned bytes must decode");
        assert_eq!(decoded.sender, msg.sender);
        assert_eq!(decoded.sequence, 2);
    }

    /// A bincode datagram from the generation before postcard (protocol 52):
    /// the version byte, then fixed-width little-endian integers. The first
    /// byte names the old generation, so it's refused before anything is
    /// decoded, rather than misread as postcard varints.
    #[test]
    fn a_bincode_datagram_from_the_previous_generation_is_refused() {
        let mut old = vec![52u8];
        old.extend(69u32.to_le_bytes()); // state_format
        old.extend(1u64.to_le_bytes()); // sender length
        old.push(b'a');
        old.extend(1u64.to_le_bytes()); // incarnation
        old.extend(2u64.to_le_bytes()); // sequence
        old.extend([0u8; 32]); // hmac
        old.extend(0u32.to_le_bytes()); // Ping
        old.extend(0u64.to_le_bytes()); // no updates
        assert!(matches!(
            decode_datagram(&old),
            Err(DatagramError::IncompatibleProtocol)
        ));
    }

    /// A length prefix inside the datagram can claim any size. postcard
    /// checks a string's length against the bytes left before it borrows
    /// them, and a sequence that claims more elements than there are bytes
    /// left reserves nothing up front, so the claim is a decode error, not
    /// an allocation.
    #[test]
    fn a_hostile_length_prefix_is_a_decode_error() {
        let state = u8::try_from(crate::compatibility::CURRENT.state).unwrap();
        let huge = [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01];

        // The sender's name claims 2^64 - 1 bytes.
        let mut hostile_name = vec![GossipMessage::VERSION, state];
        hostile_name.extend(huge);
        assert!(decode_datagram(&hostile_name).is_err());

        // A valid header, then a Ping whose update list claims 2^64 - 1
        // entries and carries none.
        let quiet = GossipMessage::new(
            NodeId::new("sender"),
            1,
            GossipPayload::Ping { updates: vec![] },
        );
        let mut hostile_list = encode_datagram(&quiet).unwrap();
        assert_eq!(hostile_list.pop(), Some(0), "the empty update list");
        hostile_list.extend(huge);
        assert!(decode_datagram(&hostile_list).is_err());
    }

    /// No legitimate peer sends more than [`MAX_DATAGRAM_BYTES`]: the sender
    /// refuses to. So a longer datagram is refused before any of it reaches
    /// the deserialiser, which bounds what decoding can be asked to do.
    #[test]
    fn a_datagram_longer_than_the_budget_is_refused_before_decoding() {
        let mut datagram = encode_datagram(&a_message()).unwrap();
        datagram.resize(MAX_DATAGRAM_BYTES, 0);
        assert!(decode_datagram(&datagram).is_ok(), "exactly the budget");
        datagram.push(0);
        assert!(matches!(
            decode_datagram(&datagram),
            Err(DatagramError::TooLarge { .. })
        ));
    }

    /// Bytes a peer of this generation sends, straight from postcard, decode.
    #[test]
    fn postcard_wire_bytes_decode_unchanged() {
        let msg = GossipMessage::new(
            NodeId::new("peer"),
            42,
            GossipPayload::Ack {
                updates: vec![MembershipUpdate {
                    node_id: NodeId::new("target"),
                    address: test_addr(),
                    state: NodeState::Suspect,
                    incarnation: 7,
                }],
                relayed_for: None,
            },
        );
        let bytes = postcard::to_stdvec(&msg).expect("encode");
        let decoded = decode_datagram(&bytes).expect("peer bytes must decode");

        assert_eq!(decoded.version, msg.version);
        assert_eq!(decoded.sender, msg.sender);
        assert_eq!(decoded.incarnation, 42);
        assert_eq!(decoded.payload.updates().len(), 1);
        assert_eq!(decoded.payload.updates()[0].incarnation, 7);
        assert!(
            decoded.extension.is_none(),
            "a bare datagram carries no directory extension"
        );
    }

    /// O20: `decode_datagram` is the one place unauthenticated bytes from any
    /// sender reach a deserialiser — the HMAC is inside the message, so we
    /// have to decode to get the tag. A decoder that trusted its length
    /// prefixes would honour one that claims gigabytes, from a datagram of a
    /// few dozen bytes.
    #[test]
    fn a_datagram_claiming_more_than_it_carries_is_a_decode_error() {
        // A real message, then a hostile one built by overwriting the first
        // Vec length prefix we can reach with an enormous value. Rather than
        // hand-assemble the encoding, take a valid datagram and corrupt its
        // length fields one at a time — every position that decodes must not
        // allocate beyond the datagram.
        let msg = GossipMessage::new(
            NodeId::new("sender"),
            1,
            GossipPayload::Ping {
                updates: vec![MembershipUpdate {
                    node_id: NodeId::new("target"),
                    address: test_addr(),
                    state: NodeState::Alive,
                    incarnation: 1,
                }],
            },
        );
        let valid = encode_datagram(&msg).expect("encode");
        assert!(decode_datagram(&valid).is_ok(), "baseline must decode");

        // Any 8-byte window of 0xFF read as a varint length becomes a
        // gigantic claim. None of them may succeed with a huge allocation;
        // each must either fail or decode within the datagram's budget.
        let mut rejected = 0;
        for offset in 0..valid.len().saturating_sub(8) {
            let mut hostile = valid.clone();
            hostile[offset..offset + 8].copy_from_slice(&u64::MAX.to_le_bytes());
            if decode_datagram(&hostile).is_err() {
                rejected += 1;
            }
        }
        assert!(
            rejected > 0,
            "no corrupted length was rejected — the decode budget is not being applied"
        );
    }

    /// The bound must not reject anything a peer can legitimately send, so a
    /// full-size datagram (many updates, labels, endpoints) still decodes.
    #[test]
    fn a_large_but_legitimate_datagram_still_decodes() {
        let updates: Vec<MembershipUpdate> = (0..MAX_PIGGYBACK_UPDATES)
            .map(|i| MembershipUpdate {
                node_id: NodeId::new(format!("node-with-a-fairly-long-name-{i}")),
                address: test_addr(),
                state: NodeState::Suspect,
                incarnation: u64::MAX,
            })
            .collect();
        let msg = GossipMessage::new(
            NodeId::new("sender"),
            u64::MAX,
            GossipPayload::Ping { updates },
        );
        let bytes = encode_datagram(&msg).expect("encode");
        let decoded = decode_datagram(&bytes).expect("a full-size datagram must decode");
        assert_eq!(decoded.sender, msg.sender);
    }
}
