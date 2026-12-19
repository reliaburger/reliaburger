/// Mustard gossip protocol.
///
/// SWIM-based cluster membership and failure detection. Every node
/// participates in the gossip mesh, probing random peers each protocol
/// period and piggybacking membership updates on PING/ACK exchanges.
/// A periodic push-pull exchange of full membership with one random peer
/// (anti-entropy) repairs whatever the bounded piggybacking misses.
///
/// This module is built incrementally across Phase 2:
/// - Step 2: state machine, membership table, messages, dissemination
/// - Step 3: transport trait, SWIM probe cycle protocol
pub mod config;
pub mod directory;
pub mod dissemination;
pub mod membership;
pub mod message;
pub mod protocol;
pub mod state;
pub mod stats;
pub mod transport;

pub use config::GossipConfig;
pub use directory::{NodeDirectory, NodeEndpoints};
pub use dissemination::DisseminationQueue;
pub use membership::{MembershipSnapshot, MembershipTable, NodeMembership, ResourceSummary};
pub use message::{
    DirectoryExtension, GossipMessage, GossipPayload, LeaderHint, MAX_FAILURE_PIGGYBACK_UPDATES,
    MAX_PIGGYBACK_UPDATES, MAX_SYNC_DATAGRAMS, MAX_SYNC_ENTRIES, MembershipUpdate, SequenceFloor,
};
pub use protocol::MustardNode;
pub use state::NodeState;
pub use transport::{InMemoryNetwork, InMemoryTransport, MustardTransport, UdpMustardTransport};

/// Errors from Mustard gossip operations.
#[derive(Debug, thiserror::Error)]
pub enum MustardError {
    #[error("transport send failed: {reason}")]
    SendFailed { reason: String },

    /// The gossip socket couldn't bind its address. `error` keeps the OS
    /// error, so a caller can tell a taken port (`AddrInUse`) from the rest.
    /// The message prints it, so it isn't also the `source()` (#2577).
    #[error("failed to bind UDP socket on {addr}: {error}")]
    BindFailed {
        addr: std::net::SocketAddr,
        error: std::io::Error,
    },

    #[error("transport receive failed: {reason}")]
    RecvFailed { reason: String },

    #[error("message serialisation failed: {0}")]
    Serialisation(String),
}
