//! Standby copies: a second node keeps a recent copy of a volume app's data
//! (#2114, the first half of 0.4.2's "When a node dies").
//!
//! An app states the data-loss window it accepts:
//!
//! ```toml
//! [app.db.standby]
//! max_loss = "5m"
//! ```
//!
//! The leader picks a node to hold the copy and records it in the council
//! ([`types::StandbyRecord`]); the home node takes a consistent Btrfs cut of
//! the app's volumes every half window and the standby receives it, and the
//! leader records each complete cut, so every node can say how old the
//! copy is. When the home dies, the leader fails the app over onto the
//! standby's newest cut ([`failover`]).
//!
//! - [`spec`]: `[app.x.standby]` and the refusals the spec alone decides.
//! - [`types`]: the record, its phases and the changes that move it.
//! - [`place`]: the leader's pure decision of where each standby goes.
//! - [`node`]: what the leader hands each node about its standbys.
//! - [`copy`]: where cuts live on disk, and taking, receiving and pruning
//!   them.
//! - [`frame`] and [`send`]: the framed `btrfs send` stream between nodes.
//! - [`worker`]: a node's side, once per placement pass.
//! - [`failover`]: the council's failover entry and the leader's decision.
//! - [`activate`]: the new home's side of a failover, making the cut the
//!   live volume.
//! - [`evidence`]: what `relish inspect` and `relish wtf` show of it.
//! - [`advice`]: what `relish wtf` says to do when the app's node dies.

pub mod activate;
pub mod advice;
pub mod copy;
pub mod evidence;
pub mod failover;
pub mod frame;
pub mod gauge;
pub mod node;
pub mod place;
pub mod send;
pub mod spec;
pub mod types;
pub mod worker;

#[cfg(test)]
mod api_tests;

pub use spec::{FailoverMode, MaxLoss, StandbySpec};
pub use types::{
    StandbyAdmission, StandbyApplied, StandbyChange, StandbyCut, StandbyPhase, StandbyRecord,
    StandbyRefusal, StandbyState, Standbys,
};
