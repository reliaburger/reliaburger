//! Cluster runtime wiring for the `bun` binary.
//!
//! The gossip, Raft council, and reporting-tree subsystems are implemented
//! in `mustard`, `council`, and `reporting` and tested with in-memory
//! harnesses. This module is the glue that starts them with *real* network
//! transports and assembles a [`crate::bun::agent::ClusterHandle`], so the
//! shipping binary actually forms a multi-node cluster rather than running
//! single-node.
//!
//! It is built incrementally, one subsystem at a time. Right now it wires
//! the gossip layer: a node joins by address, gossip membership converges,
//! and the agent sees the cluster via `membership_rx`. Raft council and the
//! reporting tree are layered on in follow-up changes.

pub mod applied;
pub mod capacity;
pub mod consumer;
pub mod cordon;
pub mod deploy_backoff;
pub mod directory;
pub mod drain;
pub mod drain_events;
pub mod home_problem;
pub mod http;
pub mod identity;
mod leader_wake;
pub mod move_events;
pub mod move_guard;
pub mod orchestrate;
pub mod placement_index;
pub mod producer;
pub mod recovery_fence;
pub mod resilience;
pub mod retirement;
pub mod rollout;
pub mod runtime;
pub mod volume_hold;
pub mod workload_identity;

pub use http::ClusterHttp;
