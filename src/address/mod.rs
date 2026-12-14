//! Failover addresses: a cluster address that one node holds at a time
//! (#2109).
//!
//! A home router's port forward names one LAN address, so it names one node.
//! A failover address is a LAN address the cluster moves between its ingress
//! nodes: the council grants it to one node, that node adds it to its
//! interface and announces it, and when the node dies or leaves, the council
//! grants it to another.
//!
//! Three fences keep two nodes from answering for an address at once:
//!
//! 1. **The holder fences itself.** Its lease runs for [`LEASE`] from the
//!    moment it *sent* the last renewal the leader answered. When the lease
//!    runs out, Bun removes the address before anything else.
//! 2. **The kernel fences a dead Bun.** Bun adds the address with a valid
//!    lifetime equal to what's left of the lease. A Bun that crashed or hung
//!    stops refreshing it, and the kernel removes the address by itself.
//! 3. **The leader waits it out.** The leader takes the address from a
//!    silent holder only after [`LEASE`] + [`MARGIN`] without answering it,
//!    and a new leader treats every holder as answered the moment it took
//!    over.
//!
//! The leader answers a renewal only after a leadership proof, so a leader
//! cut off in a minority stops keeping holders alive. Renewals are not Raft
//! writes: only a change of holder is.
//!
//! - [`types`]: the record in council state and the changes that move it.
//! - [`assign`]: the leader's pure decision of who holds what.
//! - [`contacts`]: the leader's in-memory record of renewals.
//! - [`holder`]: the node's state machine for one address.
//! - [`frame`]: the ARP and neighbour advertisement frames.
//! - [`layer`]: the node-side work (probe, add, announce, remove) behind a
//!   trait, with the Linux implementation and a recording fake.

pub mod assign;
pub mod contacts;
pub mod frame;
pub mod holder;
pub mod layer;
pub mod status;
pub mod types;

#[cfg(test)]
mod model_tests;

use std::time::Duration;

pub use types::{
    AddressChange, AddressName, AddressNetwork, AddressPurpose, AddressRefusal, AddressSpec,
    FailoverAddress, FailoverAddresses, HeldAddress, HolderReport, ReleaseReason, RenewAnswer,
    RenewRequest,
};

/// How often a holder renews its addresses with the leader.
pub const RENEW_EVERY: Duration = Duration::from_secs(1);

/// How long a holder keeps an address after it sent the last renewal the
/// leader answered.
pub const LEASE: Duration = Duration::from_secs(5);

/// How much longer than [`LEASE`] the leader waits before it takes an
/// address from a silent holder. It covers clocks running at slightly
/// different rates, a tick of lateness, and the kernel's lifetime check.
pub const MARGIN: Duration = Duration::from_secs(2);

/// The silence after which the leader takes an address from its holder.
pub const TAKE_AFTER: Duration = Duration::from_secs(LEASE.as_secs() + MARGIN.as_secs());

/// How long the leader waits before it tries an address again after a node
/// found another device answering for it. The cluster doesn't fight a
/// device that took the address: it tries again, a probe first, this often.
pub const CONFLICT_BACKOFF: Duration = Duration::from_secs(30);

/// How long a holder serves requests already in flight before it gives an
/// address up on purpose (question 10 of the plan).
pub const HANDOVER_DRAIN: Duration = Duration::from_secs(5);

/// The most addresses a cluster may declare.
pub const MAX_ADDRESSES: usize = 8;

/// How often a node probes the declared addresses it doesn't hold, and
/// checks that their ingress answers (#2109).
pub const OBSERVE_EVERY: Duration = Duration::from_secs(30);
