//! The failover address record in council state, and the changes that move
//! it (#2109).
//!
//! Every change that moves an address names the generation it was decided
//! against, and the state machine applies it only when the record is still
//! at that generation, as `PolicyFenced` and `LeaseFenced` compare two
//! numbers. A stale holder's release, or a leader's grant decided before
//! another committed, is refused by number.

use std::collections::BTreeMap;
use std::fmt;
use std::net::IpAddr;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::meat::NodeId;

use super::MAX_ADDRESSES;

/// The name of a failover address, the `front` in `[address.front]`.
///
/// A DNS label: lowercase letters, digits and `-`, 1 to 63 characters, not
/// starting or ending with `-`.
#[derive(Debug, Clone, Hash, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AddressName(String);

impl AddressName {
    /// The name as written.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for AddressName {
    type Error = AddressRefusal;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        let valid = !name.is_empty()
            && name.len() <= 63
            && !name.starts_with('-')
            && !name.ends_with('-')
            && name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
        if valid {
            Ok(Self(name))
        } else {
            Err(AddressRefusal::InvalidName(name))
        }
    }
}

impl FromStr for AddressName {
    type Err = AddressRefusal;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::try_from(name.to_string())
    }
}

impl From<AddressName> for String {
    fn from(name: AddressName) -> Self {
        name.0
    }
}

impl fmt::Display for AddressName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// An address and the prefix of the segment it lives on, such as
/// `192.168.1.50/24` or `2001:db8::50/64`.
///
/// The prefix says which nodes may hold the address: those with an address
/// of their own inside it. The node adds the address itself as a host route
/// (`/32` or `/128`), never as a subnet.
#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AddressNetwork {
    /// The address itself.
    pub address: IpAddr,
    /// The length of the segment's prefix, in bits.
    pub prefix: u8,
}

impl AddressNetwork {
    /// Whether `other` lies inside this address's segment.
    pub fn contains(&self, other: IpAddr) -> bool {
        match (self.address, other) {
            (IpAddr::V4(mine), IpAddr::V4(theirs)) => {
                let bits = u32::from(self.prefix.min(32));
                let mask = u32::MAX.checked_shl(32 - bits).unwrap_or(0);
                u32::from(mine) & mask == u32::from(theirs) & mask
            }
            (IpAddr::V6(mine), IpAddr::V6(theirs)) => {
                let bits = u32::from(self.prefix.min(128));
                let mask = u128::MAX.checked_shl(128 - bits).unwrap_or(0);
                u128::from(mine) & mask == u128::from(theirs) & mask
            }
            _ => false,
        }
    }

    /// The prefix length of a single host of this family: 32 or 128.
    pub fn host_prefix(&self) -> u8 {
        match self.address {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        }
    }
}

impl TryFrom<String> for AddressNetwork {
    type Error = AddressRefusal;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let invalid = || AddressRefusal::InvalidNetwork(text.clone());
        let (address, prefix) = text.split_once('/').ok_or_else(invalid)?;
        let address: IpAddr = address.parse().map_err(|_| invalid())?;
        // `parse::<u8>` takes a leading `+`; a prefix is digits only.
        if prefix.is_empty() || !prefix.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(invalid());
        }
        let prefix: u8 = prefix.parse().map_err(|_| invalid())?;
        let network = Self { address, prefix };
        let usable = match address {
            IpAddr::V4(v4) => {
                !(v4.is_unspecified()
                    || v4.is_loopback()
                    || v4.is_multicast()
                    || v4.is_broadcast()
                    || v4.is_link_local())
            }
            IpAddr::V6(v6) => {
                !(v6.is_unspecified()
                    || v6.is_loopback()
                    || v6.is_multicast()
                    || v6.is_unicast_link_local())
            }
        };
        // A host prefix names no segment, so no node could be on it.
        if !usable || prefix == 0 || prefix >= network.host_prefix() {
            return Err(invalid());
        }
        Ok(network)
    }
}

impl FromStr for AddressNetwork {
    type Err = AddressRefusal;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::try_from(text.to_string())
    }
}

impl From<AddressNetwork> for String {
    fn from(network: AddressNetwork) -> Self {
        network.to_string()
    }
}

impl fmt::Display for AddressNetwork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.address, self.prefix)
    }
}

/// What an address is for. Only the ingress in 0.4.0; #662 adds a workload.
#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddressPurpose {
    /// The address leads to the holder's ingress listeners, ports 80 and 443.
    Ingress,
}

impl fmt::Display for AddressPurpose {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ingress => f.write_str("ingress"),
        }
    }
}

/// One `[address.<name>]` table.
///
/// ```
/// use reliaburger::config::Config;
///
/// let config = Config::parse(r#"
///     [address.front]
///     network = "192.168.1.50/24"
///     serves = "ingress"
/// "#).unwrap();
/// assert_eq!(config.address["front"].network.to_string(), "192.168.1.50/24");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddressSpec {
    /// The address, and its segment's prefix.
    pub network: AddressNetwork,
    /// What the address is for.
    pub serves: AddressPurpose,
}

/// Why an address stopped being held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "reason")]
#[serde(deny_unknown_fields)]
pub enum ReleaseReason {
    /// The leader heard nothing from the holder for [`super::TAKE_AFTER`].
    Expired,
    /// The holder's Bun is stopping.
    Stopping,
    /// The holder's Bun is upgrading, or its OS is rebooting.
    Upgrading,
    /// The holder's ingress isn't serving.
    Unhealthy {
        /// What the holder found wrong.
        detail: String,
    },
    /// Another device answered for the address when the holder probed.
    Conflict {
        /// The hardware address that answered.
        mac: String,
    },
    /// `relish addresses move` asked for a handover.
    Moved,
    /// The address was removed from the cluster's configuration.
    Removed,
}

impl fmt::Display for ReleaseReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Expired => f.write_str("the holder went silent"),
            Self::Stopping => f.write_str("the holder stopped"),
            Self::Upgrading => f.write_str("the holder upgraded or rebooted"),
            Self::Unhealthy { detail } => write!(f, "the holder's ingress is unhealthy: {detail}"),
            Self::Conflict { mac } => write!(f, "another device ({mac}) answers for the address"),
            Self::Moved => f.write_str("moved by hand"),
            Self::Removed => f.write_str("the address was removed"),
        }
    }
}

/// The last time an address changed hands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddressMove {
    /// The node that held it before, if any.
    pub from: Option<NodeId>,
    /// The node that holds it after, if any.
    pub to: Option<NodeId>,
    /// Why it moved: a release reason, or `None` for a grant.
    pub reason: Option<ReleaseReason>,
    /// Wall-clock time of the change, as the leader proposed it. For
    /// display only: no safety decision reads it.
    pub at_unix_ms: u64,
}

/// Another device answering for an address, as a node's probe saw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddressConflict {
    /// The node whose probe was answered.
    pub seen_by: NodeId,
    /// The hardware address that answered.
    pub mac: String,
    /// When the node released the grant because of it. The leader waits
    /// [`super::CONFLICT_BACKOFF`] from here before it tries again: a
    /// backoff, not a safety rule, so a wall clock is good enough.
    pub at_unix_ms: u64,
}

/// A cluster address that one node holds at a time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailoverAddress {
    /// The address, and the prefix of the segment it lives on.
    pub network: AddressNetwork,
    /// What the address is for.
    pub purpose: AddressPurpose,
    /// The node granted the address, if any.
    pub holder: Option<NodeId>,
    /// Bumped on every grant and release, so a stale holder's messages are
    /// refused by number.
    pub generation: u64,
    /// Removed from the configuration while held: the holder gives it up,
    /// then the record goes. Never granted again in this state.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removing: bool,
    /// A handover asked for by `relish addresses move`: the holder gives the
    /// address up, and the leader grants it to `to` if that node is
    /// eligible, or to the best eligible node otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_requested: Option<MoveRequest>,
    /// The last time the address changed hands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_move: Option<AddressMove>,
    /// The last conflict a probe found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict: Option<AddressConflict>,
}

/// A handover asked for by hand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoveRequest {
    /// Where the address should go, or `None` for the best eligible node.
    pub to: Option<NodeId>,
}

/// One change to the cluster's failover addresses: a Raft entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "change")]
#[serde(deny_unknown_fields)]
pub enum AddressChange {
    /// Declare an address, from an `[address.<name>]` table.
    Declare {
        /// Its name.
        name: AddressName,
        /// What the table says.
        spec: AddressSpec,
    },
    /// Remove an address. A held one is given up first.
    Remove {
        /// Its name.
        name: AddressName,
    },
    /// Grant an unheld address to a node.
    Grant {
        /// The address.
        name: AddressName,
        /// The node it goes to.
        node: NodeId,
        /// The generation the grant was decided at.
        generation: u64,
        /// When the leader proposed it, for display.
        at_unix_ms: u64,
    },
    /// The holder gave the address up, or the leader took it from a silent
    /// holder.
    Release {
        /// The address.
        name: AddressName,
        /// The node that held it.
        node: NodeId,
        /// The generation the holder held it at.
        generation: u64,
        /// Why.
        reason: ReleaseReason,
        /// When it was proposed, for display.
        at_unix_ms: u64,
    },
    /// Ask the holder to hand the address over.
    RequestMove {
        /// The address.
        name: AddressName,
        /// Where to, or the best eligible node.
        to: Option<NodeId>,
    },
}

/// Why a change to the failover addresses was refused. A refused change
/// leaves the state as it was.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AddressRefusal {
    /// The name isn't a DNS label.
    #[error(
        "address name {0:?} must be 1-63 lowercase letters, digits or '-', not starting or ending with '-'"
    )]
    InvalidName(String),
    /// The network isn't an address and a segment prefix.
    #[error(
        "address network {0:?} must be a unicast address and its segment's prefix, such as 192.168.1.50/24"
    )]
    InvalidNetwork(String),
    /// No address of that name.
    #[error("no address named {0}")]
    Unknown(AddressName),
    /// The cluster already declares [`MAX_ADDRESSES`].
    #[error("a cluster may declare at most {MAX_ADDRESSES} addresses")]
    TooMany,
    /// Another declared address uses the same IP.
    #[error("address {name} already uses {address}")]
    Duplicate {
        /// The address that has it.
        name: AddressName,
        /// The IP.
        address: IpAddr,
    },
    /// A held address can't change its IP in place.
    #[error(
        "address {name} is held by {holder}: remove it, wait for the release, then declare the new network"
    )]
    NetworkChangeWhileHeld {
        /// The address.
        name: AddressName,
        /// Its holder.
        holder: NodeId,
    },
    /// The address is being removed.
    #[error("address {0} is being removed")]
    Removing(AddressName),
    /// The address has moved on since the change was decided.
    #[error("address {name} is at generation {current}, not {expected}")]
    GenerationMoved {
        /// The address.
        name: AddressName,
        /// The generation the change named.
        expected: u64,
        /// The record's generation.
        current: u64,
    },
    /// A grant for an address someone holds.
    #[error("address {name} is held by {holder}")]
    Held {
        /// The address.
        name: AddressName,
        /// Its holder.
        holder: NodeId,
    },
    /// A release from a node that doesn't hold the address.
    #[error("address {name} is not held by {node}")]
    NotHolder {
        /// The address.
        name: AddressName,
        /// The node that asked.
        node: NodeId,
    },
}

/// Every failover address the cluster declares, keyed by name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailoverAddresses {
    /// The records.
    pub records: BTreeMap<AddressName, FailoverAddress>,
}

impl FailoverAddresses {
    /// Apply one change. A refused change leaves the state as it was.
    pub fn apply(&mut self, change: &AddressChange) -> Result<(), AddressRefusal> {
        match change {
            AddressChange::Declare { name, spec } => self.declare(name, spec),
            AddressChange::Remove { name } => self.remove(name),
            AddressChange::Grant {
                name,
                node,
                generation,
                at_unix_ms,
            } => {
                let record = self.current(name, *generation)?;
                if record.removing {
                    return Err(AddressRefusal::Removing(name.clone()));
                }
                if let Some(holder) = &record.holder {
                    return Err(AddressRefusal::Held {
                        name: name.clone(),
                        holder: holder.clone(),
                    });
                }
                record.holder = Some(node.clone());
                record.generation += 1;
                record.move_requested = None;
                let from = record.last_move.as_ref().and_then(|last| last.from.clone());
                record.last_move = Some(AddressMove {
                    from,
                    to: Some(node.clone()),
                    reason: None,
                    at_unix_ms: *at_unix_ms,
                });
                Ok(())
            }
            AddressChange::Release {
                name,
                node,
                generation,
                reason,
                at_unix_ms,
            } => {
                let record = self.current(name, *generation)?;
                if record.holder.as_ref() != Some(node) {
                    return Err(AddressRefusal::NotHolder {
                        name: name.clone(),
                        node: node.clone(),
                    });
                }
                record.holder = None;
                record.generation += 1;
                record.last_move = Some(AddressMove {
                    from: Some(node.clone()),
                    to: None,
                    reason: Some(reason.clone()),
                    at_unix_ms: *at_unix_ms,
                });
                if let ReleaseReason::Conflict { mac } = reason {
                    record.conflict = Some(AddressConflict {
                        seen_by: node.clone(),
                        mac: mac.clone(),
                        at_unix_ms: *at_unix_ms,
                    });
                }
                if record.removing {
                    self.records.remove(name);
                }
                Ok(())
            }
            AddressChange::RequestMove { name, to } => {
                let record = self
                    .records
                    .get_mut(name)
                    .ok_or_else(|| AddressRefusal::Unknown(name.clone()))?;
                if record.removing {
                    return Err(AddressRefusal::Removing(name.clone()));
                }
                record.move_requested = Some(MoveRequest { to: to.clone() });
                // A conflict is what a move by hand is usually for: try
                // again now rather than after the backoff.
                record.conflict = None;
                Ok(())
            }
        }
    }

    fn declare(&mut self, name: &AddressName, spec: &AddressSpec) -> Result<(), AddressRefusal> {
        if let Some((other, _)) = self.records.iter().find(|(other, record)| {
            *other != name && record.network.address == spec.network.address
        }) {
            return Err(AddressRefusal::Duplicate {
                name: other.clone(),
                address: spec.network.address,
            });
        }
        match self.records.get_mut(name) {
            Some(record) => {
                if record.network != spec.network {
                    if let Some(holder) = &record.holder {
                        return Err(AddressRefusal::NetworkChangeWhileHeld {
                            name: name.clone(),
                            holder: holder.clone(),
                        });
                    }
                    record.network = spec.network;
                    record.generation += 1;
                    record.conflict = None;
                }
                record.purpose = spec.serves;
                record.removing = false;
            }
            None => {
                if self.records.len() >= MAX_ADDRESSES {
                    return Err(AddressRefusal::TooMany);
                }
                self.records.insert(
                    name.clone(),
                    FailoverAddress {
                        network: spec.network,
                        purpose: spec.serves,
                        holder: None,
                        generation: 0,
                        removing: false,
                        move_requested: None,
                        last_move: None,
                        conflict: None,
                    },
                );
            }
        }
        Ok(())
    }

    fn remove(&mut self, name: &AddressName) -> Result<(), AddressRefusal> {
        let record = self
            .records
            .get_mut(name)
            .ok_or_else(|| AddressRefusal::Unknown(name.clone()))?;
        if record.holder.is_some() {
            record.removing = true;
            record.move_requested = None;
        } else {
            self.records.remove(name);
        }
        Ok(())
    }

    /// The record, if it is at `generation`.
    fn current(
        &mut self,
        name: &AddressName,
        generation: u64,
    ) -> Result<&mut FailoverAddress, AddressRefusal> {
        let record = self
            .records
            .get_mut(name)
            .ok_or_else(|| AddressRefusal::Unknown(name.clone()))?;
        if record.generation != generation {
            return Err(AddressRefusal::GenerationMoved {
                name: name.clone(),
                expected: generation,
                current: record.generation,
            });
        }
        Ok(record)
    }

    /// Every declared address that isn't being removed, as the
    /// `[address.NAME]` tables that declare them: what an export and a
    /// GitOps diff compare.
    pub fn specs(&self) -> BTreeMap<String, AddressSpec> {
        self.records
            .iter()
            .filter(|(_, record)| !record.removing)
            .map(|(name, record)| {
                (
                    name.to_string(),
                    AddressSpec {
                        network: record.network,
                        serves: record.purpose,
                    },
                )
            })
            .collect()
    }

    /// The addresses `node` holds, as a renewal answer lists them.
    pub fn held_by(&self, node: &NodeId) -> Vec<HeldAddress> {
        self.records
            .iter()
            .filter(|(_, record)| record.holder.as_ref() == Some(node))
            .map(|(name, record)| HeldAddress {
                name: name.clone(),
                network: record.network,
                generation: record.generation,
                release_requested: record.removing || record.move_requested.is_some(),
            })
            .collect()
    }
}

/// The first `[address.NAME]` whose IP is a cluster node's own address,
/// as `relish apply` refuses it: granted, it would put the front door on
/// that node's own address, wherever the address went.
pub fn node_address_clash<'a>(
    specs: impl IntoIterator<Item = (&'a String, &'a AddressSpec)>,
    nodes: &[(NodeId, IpAddr)],
) -> Option<String> {
    specs.into_iter().find_map(|(name, spec)| {
        nodes
            .iter()
            .find(|(_, address)| *address == spec.network.address)
            .map(|(node, address)| {
                format!("address.{name}: {address} is node {node}'s own address; pick a free one")
            })
    })
}

/// One warning for each `[address.NAME]` that none of the ingress nodes in
/// `reports` could hold, because none has an address of its own on its
/// segment or names an `[ingress] address_interface`. `relish apply` warns
/// rather than refuses, since a node on that segment may join later. With
/// no reports (a leader that took over a moment ago, or no ingress node
/// yet) there's nothing to judge by, and no warning; nor is there from a
/// report that lists no interface and names none, which says nothing about
/// where its node is.
pub fn off_segment_warnings<'a>(
    specs: impl IntoIterator<Item = (&'a String, &'a AddressSpec)>,
    reports: &[&HolderReport],
) -> Vec<String> {
    let reports: Vec<&HolderReport> = reports
        .iter()
        .copied()
        .filter(|report| report.interface_named || !report.interfaces.is_empty())
        .collect();
    if reports.is_empty() {
        return Vec::new();
    }
    specs
        .into_iter()
        .filter(|(_, spec)| {
            !reports
                .iter()
                .any(|report| report.interface_named || report.on_segment(&spec.network))
        })
        .map(|(name, spec)| {
            let network = spec.network;
            format!(
                "address.{name}: {network} is outside every ingress node's network segment, so no \
                 node can hold it until a node with an address in {network} joins or one sets \
                 [ingress] address_interface"
            )
        })
        .collect()
}

/// What a node tells the leader with every renewal: whether it could hold
/// an address, and which segments it is on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HolderReport {
    /// Both ingress listeners are bound and its view of the cluster is
    /// current. `None` means ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unready: Option<String>,
    /// Why the node can't hold an address at all (a rootless Bun, a
    /// non-Linux host), if it can't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cannot_hold: Option<String>,
    /// The node's own interface addresses, with their prefixes.
    #[serde(default)]
    pub interfaces: Vec<AddressNetworkOnInterface>,
    /// `[ingress] address_interface` is set, so the node holds any address
    /// on that interface whatever its own addresses are.
    #[serde(default)]
    pub interface_named: bool,
    /// The node is upgrading or rebooting.
    #[serde(default)]
    pub upgrading: bool,
    /// Why the node's agent loop counts as stalled, if it does. Its
    /// Wrapper still serves, so it keeps what it holds; the leader moves
    /// an address away only when another node can take it, and offers the
    /// node nothing new for [`super::contacts::STALL_COOLDOWN`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stalled: Option<String>,
    /// The hardware addresses of the node's interfaces, so the leader can
    /// tell this node's answers for an address it holds from another
    /// device's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub macs: Vec<String>,
    /// What the node last saw of the declared addresses it doesn't hold:
    /// who answered a probe for each, and whether its ingress answered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub observed: Vec<AddressObservation>,
}

/// What a node that doesn't hold an address saw of it, every
/// [`super::OBSERVE_EVERY`]: the plan's conflict probe and reachability
/// check, run from the other nodes (#2109).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressObservation {
    /// The address.
    pub address: IpAddr,
    /// Every hardware address that answered an ARP probe or neighbour
    /// solicitation for it, lowercase. Empty when the node has no interface
    /// on its segment, or nothing answered.
    #[serde(default)]
    pub answered_by: Vec<String>,
    /// Whether the probe ran: a node with no interface on the segment
    /// can't probe, and says nothing about who answers.
    #[serde(default)]
    pub probed: bool,
    /// Whether the node sent a plain HTTP request to the address's ingress
    /// port.
    #[serde(default)]
    pub checked_http: bool,
    /// Why that request got no HTTP answer, or `None` when it got one (any
    /// status) or wasn't sent.
    #[serde(default)]
    pub unreachable: Option<String>,
    /// When it looked, on the node's wall clock.
    pub at_unix_ms: u64,
}

impl HolderReport {
    /// Why this node may not hold `network`, or `None` if it may.
    pub fn ineligible_for(&self, network: &AddressNetwork) -> Option<String> {
        if let Some(reason) = &self.cannot_hold {
            return Some(reason.clone());
        }
        if let Some(reason) = &self.unready {
            return Some(format!("ingress not ready: {reason}"));
        }
        if self.upgrading {
            return Some("upgrading".into());
        }
        // An address the node already has as its own (a WireGuard or
        // Tailscale `/32`, or its LAN address): granting it would put the
        // cluster's front door on whatever owns it, and sweeping it would
        // take it from that.
        if self
            .interfaces
            .iter()
            .any(|own| own.address == network.address)
        {
            return Some(format!(
                "{} is one of this node's own addresses",
                network.address
            ));
        }
        if self.interface_named || self.on_segment(network) {
            return None;
        }
        Some(format!("no interface on {network}"))
    }

    /// Whether the node has an address of its own inside `network`'s
    /// segment.
    pub fn on_segment(&self, network: &AddressNetwork) -> bool {
        self.interfaces
            .iter()
            .any(|own| own.address != network.address && network.contains(own.address))
    }
}

/// One of a node's own interface addresses, as `ip -o addr` shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressNetworkOnInterface {
    /// The address.
    pub address: IpAddr,
    /// Its prefix length.
    pub prefix: u8,
}

/// A renewal: sent by every ingress node once a second, holder or not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenewRequest {
    /// The node renewing.
    pub node_id: String,
    /// Whether it could hold an address.
    pub report: HolderReport,
}

/// One address the leader says a node holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldAddress {
    /// The address's name.
    pub name: AddressName,
    /// The address.
    pub network: AddressNetwork,
    /// The generation the node holds it at.
    pub generation: u64,
    /// The holder should hand it over: a move, or a removal.
    #[serde(default)]
    pub release_requested: bool,
}

/// The leader's answer to a renewal, given only after a leadership proof
/// that started after the renewal arrived.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenewAnswer {
    /// Every address the renewing node holds in committed state.
    pub held: Vec<HeldAddress>,
    /// Every declared address. A node removes any of these it finds on its
    /// interfaces that it doesn't hold: left behind by a Bun that crashed,
    /// or by a release that never reached it.
    #[serde(default)]
    pub declared: Vec<AddressNetwork>,
}

impl FailoverAddresses {
    /// The answer to `node`'s renewal.
    pub fn answer_for(&self, node: &NodeId) -> RenewAnswer {
        RenewAnswer {
            held: self.held_by(node),
            declared: self.records.values().map(|record| record.network).collect(),
        }
    }
}

/// A holder's release, sent to the leader.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseRequest {
    /// The node giving the address up.
    pub node_id: String,
    /// The address.
    pub name: AddressName,
    /// The generation it held the address at.
    pub generation: u64,
    /// Why.
    pub reason: ReleaseReason,
}

/// What a holder learns from its release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseOutcome {
    /// The release committed.
    Released,
    /// The address had already moved on: the leader took it, or it was
    /// removed. Nothing to retry.
    AlreadyMoved,
}

/// `POST /v1/addresses/move`'s body: `relish addresses move`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveCommand {
    /// The address.
    pub name: AddressName,
    /// Where to, or the best eligible node.
    #[serde(default)]
    pub to: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(text: &str) -> AddressName {
        text.parse().unwrap()
    }

    fn network(text: &str) -> AddressNetwork {
        text.parse().unwrap()
    }

    fn spec(text: &str) -> AddressSpec {
        AddressSpec {
            network: network(text),
            serves: AddressPurpose::Ingress,
        }
    }

    fn node(id: &str) -> NodeId {
        NodeId(id.into())
    }

    fn declared() -> FailoverAddresses {
        let mut addresses = FailoverAddresses::default();
        addresses
            .apply(&AddressChange::Declare {
                name: name("front"),
                spec: spec("192.168.1.50/24"),
            })
            .unwrap();
        addresses
    }

    fn grant(generation: u64, to: &str) -> AddressChange {
        AddressChange::Grant {
            name: name("front"),
            node: node(to),
            generation,
            at_unix_ms: 1,
        }
    }

    fn release(generation: u64, from: &str, reason: ReleaseReason) -> AddressChange {
        AddressChange::Release {
            name: name("front"),
            node: node(from),
            generation,
            reason,
            at_unix_ms: 2,
        }
    }

    #[test]
    fn networks_parse_with_their_segment_prefix() {
        let v4 = network("192.168.1.50/24");
        assert!(v4.contains("192.168.1.11".parse().unwrap()));
        assert!(!v4.contains("192.168.2.11".parse().unwrap()));
        assert!(!v4.contains("2001:db8::1".parse().unwrap()));
        let v6 = network("2001:db8::50/64");
        assert!(v6.contains("2001:db8::11".parse().unwrap()));
        assert!(!v6.contains("2001:db9::11".parse().unwrap()));
        assert_eq!(v6.to_string(), "2001:db8::50/64");
    }

    #[test]
    fn networks_that_name_no_usable_segment_are_refused() {
        for text in [
            "192.168.1.50",
            "192.168.1.50/32",
            "192.168.1.50/0",
            "192.168.1.50/+24",
            "192.168.1.50/33",
            "0.0.0.0/24",
            "127.0.0.2/8",
            "224.0.0.1/24",
            "169.254.1.1/16",
            "fe80::1/64",
            "::1/64",
            "2001:db8::50/128",
            "example.com/24",
        ] {
            assert!(text.parse::<AddressNetwork>().is_err(), "{text}");
        }
    }

    #[test]
    fn names_are_dns_labels() {
        assert!("front".parse::<AddressName>().is_ok());
        assert!("front-2".parse::<AddressName>().is_ok());
        for bad in [
            "",
            "Front",
            "-front",
            "front-",
            "front.door",
            &"a".repeat(64),
        ] {
            assert!(bad.parse::<AddressName>().is_err(), "{bad}");
        }
    }

    #[test]
    fn a_grant_bumps_the_generation_and_names_the_holder() {
        let mut addresses = declared();
        addresses.apply(&grant(0, "n1")).unwrap();
        let record = &addresses.records[&name("front")];
        assert_eq!(record.holder, Some(node("n1")));
        assert_eq!(record.generation, 1);
    }

    #[test]
    fn a_grant_decided_at_an_old_generation_is_refused() {
        let mut addresses = declared();
        addresses.apply(&grant(0, "n1")).unwrap();
        addresses
            .apply(&release(1, "n1", ReleaseReason::Stopping))
            .unwrap();
        let before = addresses.clone();
        assert!(matches!(
            addresses.apply(&grant(0, "n2")),
            Err(AddressRefusal::GenerationMoved { .. })
        ));
        assert_eq!(addresses, before);
    }

    #[test]
    fn a_grant_of_a_held_address_is_refused() {
        let mut addresses = declared();
        addresses.apply(&grant(0, "n1")).unwrap();
        assert!(matches!(
            addresses.apply(&grant(1, "n2")),
            Err(AddressRefusal::Held { .. })
        ));
    }

    #[test]
    fn a_release_from_a_stale_holder_is_refused() {
        let mut addresses = declared();
        addresses.apply(&grant(0, "n1")).unwrap();
        addresses
            .apply(&release(1, "n1", ReleaseReason::Expired))
            .unwrap();
        addresses.apply(&grant(2, "n2")).unwrap();
        // n1 comes back and releases what it thinks it holds.
        assert!(matches!(
            addresses.apply(&release(1, "n1", ReleaseReason::Stopping)),
            Err(AddressRefusal::GenerationMoved { .. })
        ));
        assert!(matches!(
            addresses.apply(&release(3, "n1", ReleaseReason::Stopping)),
            Err(AddressRefusal::NotHolder { .. })
        ));
        assert_eq!(addresses.records[&name("front")].holder, Some(node("n2")));
    }

    #[test]
    fn generations_only_go_up() {
        let mut addresses = declared();
        let mut last = 0;
        for (index, change) in [
            grant(0, "n1"),
            release(1, "n1", ReleaseReason::Moved),
            grant(2, "n2"),
            release(3, "n2", ReleaseReason::Expired),
        ]
        .iter()
        .enumerate()
        {
            addresses.apply(change).unwrap();
            let generation = addresses.records[&name("front")].generation;
            assert!(generation > last || index == 0 && generation == 1);
            last = generation;
        }
    }

    #[test]
    fn a_conflict_release_records_who_answered() {
        let mut addresses = declared();
        addresses.apply(&grant(0, "n1")).unwrap();
        addresses
            .apply(&release(
                1,
                "n1",
                ReleaseReason::Conflict {
                    mac: "aa:bb:cc:dd:ee:ff".into(),
                },
            ))
            .unwrap();
        let conflict = addresses.records[&name("front")].conflict.clone().unwrap();
        assert_eq!(conflict.mac, "aa:bb:cc:dd:ee:ff");
        assert_eq!(conflict.seen_by, node("n1"));
    }

    #[test]
    fn removing_a_held_address_waits_for_its_release() {
        let mut addresses = declared();
        addresses.apply(&grant(0, "n1")).unwrap();
        addresses
            .apply(&AddressChange::Remove {
                name: name("front"),
            })
            .unwrap();
        let record = &addresses.records[&name("front")];
        assert!(record.removing);
        assert!(addresses.held_by(&node("n1"))[0].release_requested);
        assert!(matches!(
            addresses.apply(&grant(1, "n2")),
            Err(AddressRefusal::Removing(_))
        ));
        addresses
            .apply(&release(1, "n1", ReleaseReason::Removed))
            .unwrap();
        assert!(addresses.records.is_empty());
    }

    #[test]
    fn removing_an_unheld_address_drops_it_at_once() {
        let mut addresses = declared();
        addresses
            .apply(&AddressChange::Remove {
                name: name("front"),
            })
            .unwrap();
        assert!(addresses.records.is_empty());
    }

    #[test]
    fn a_held_address_cannot_change_its_network() {
        let mut addresses = declared();
        addresses.apply(&grant(0, "n1")).unwrap();
        assert!(matches!(
            addresses.apply(&AddressChange::Declare {
                name: name("front"),
                spec: spec("192.168.1.51/24"),
            }),
            Err(AddressRefusal::NetworkChangeWhileHeld { .. })
        ));
        // Declaring it as it is changes nothing.
        let before = addresses.clone();
        addresses
            .apply(&AddressChange::Declare {
                name: name("front"),
                spec: spec("192.168.1.50/24"),
            })
            .unwrap();
        assert_eq!(addresses, before);
    }

    #[test]
    fn two_names_cannot_share_an_address() {
        let mut addresses = declared();
        assert!(matches!(
            addresses.apply(&AddressChange::Declare {
                name: name("other"),
                spec: spec("192.168.1.50/24"),
            }),
            Err(AddressRefusal::Duplicate { .. })
        ));
    }

    #[test]
    fn at_most_eight_addresses() {
        let mut addresses = FailoverAddresses::default();
        for index in 0..MAX_ADDRESSES {
            addresses
                .apply(&AddressChange::Declare {
                    name: name(&format!("a{index}")),
                    spec: spec(&format!("10.0.0.{}/24", index + 10)),
                })
                .unwrap();
        }
        assert_eq!(
            addresses.apply(&AddressChange::Declare {
                name: name("one-more"),
                spec: spec("10.0.0.99/24"),
            }),
            Err(AddressRefusal::TooMany)
        );
    }

    #[test]
    fn a_move_request_asks_the_holder_to_release() {
        let mut addresses = declared();
        addresses.apply(&grant(0, "n1")).unwrap();
        assert!(!addresses.held_by(&node("n1"))[0].release_requested);
        addresses
            .apply(&AddressChange::RequestMove {
                name: name("front"),
                to: Some(node("n2")),
            })
            .unwrap();
        assert!(addresses.held_by(&node("n1"))[0].release_requested);
        addresses
            .apply(&release(1, "n1", ReleaseReason::Moved))
            .unwrap();
        addresses.apply(&grant(2, "n2")).unwrap();
        assert!(addresses.records[&name("front")].move_requested.is_none());
    }

    #[test]
    fn a_node_is_on_a_segment_only_with_an_address_of_its_own_in_it() {
        let report = HolderReport {
            interfaces: vec![AddressNetworkOnInterface {
                address: "192.168.1.11".parse().unwrap(),
                prefix: 24,
            }],
            ..HolderReport::default()
        };
        assert_eq!(report.ineligible_for(&network("192.168.1.50/24")), None);
        assert!(report.ineligible_for(&network("10.0.0.50/24")).is_some());
        // The failover address itself on the interface isn't "its own".
        let holding_only = HolderReport {
            interfaces: vec![AddressNetworkOnInterface {
                address: "10.0.0.50".parse().unwrap(),
                prefix: 24,
            }],
            ..HolderReport::default()
        };
        assert!(
            holding_only
                .ineligible_for(&network("10.0.0.50/24"))
                .is_some()
        );
        // A node that has the address as its own, a `/32` on wg0 say, may
        // not hold it, whatever its segment.
        let wireguard = HolderReport {
            interfaces: vec![
                AddressNetworkOnInterface {
                    address: "192.168.1.11".parse().unwrap(),
                    prefix: 24,
                },
                AddressNetworkOnInterface {
                    address: "192.168.1.50".parse().unwrap(),
                    prefix: 32,
                },
            ],
            ..HolderReport::default()
        };
        assert_eq!(
            wireguard
                .ineligible_for(&network("192.168.1.50/24"))
                .as_deref(),
            Some("192.168.1.50 is one of this node's own addresses")
        );
        let rootless = HolderReport {
            cannot_hold: Some("rootless".into()),
            ..report.clone()
        };
        assert!(
            rootless
                .ineligible_for(&network("192.168.1.50/24"))
                .is_some()
        );
    }

    #[test]
    fn an_address_that_is_a_nodes_own_is_refused() {
        let specs = std::collections::BTreeMap::from([
            ("front".to_string(), spec("192.168.1.50/24")),
            ("back".to_string(), spec("192.168.1.12/24")),
        ]);
        let nodes = [
            (node("wyse-1"), "192.168.1.11".parse().unwrap()),
            (node("wyse-2"), "192.168.1.12".parse().unwrap()),
        ];
        assert_eq!(
            node_address_clash(&specs, &nodes).as_deref(),
            Some("address.back: 192.168.1.12 is node wyse-2's own address; pick a free one")
        );
        assert_eq!(node_address_clash(&specs, &nodes[..1]), None);
    }

    fn on(addresses: &[&str]) -> HolderReport {
        HolderReport {
            interfaces: addresses
                .iter()
                .map(|text| {
                    let (address, prefix) = text.split_once('/').unwrap();
                    AddressNetworkOnInterface {
                        address: address.parse().unwrap(),
                        prefix: prefix.parse().unwrap(),
                    }
                })
                .collect(),
            ..HolderReport::default()
        }
    }

    #[test]
    fn an_address_outside_every_nodes_segment_is_warned_about() {
        let specs = std::collections::BTreeMap::from([
            ("front".to_string(), spec("192.168.1.50/24")),
            ("lost".to_string(), spec("10.9.0.50/24")),
        ]);
        let wyse_1 = on(&["127.0.0.1/8", "192.168.1.11/24"]);
        let wyse_2 = on(&["192.168.1.12/24"]);
        assert_eq!(
            off_segment_warnings(&specs, &[&wyse_1, &wyse_2]),
            vec![
                "address.lost: 10.9.0.50/24 is outside every ingress node's network segment, \
                 so no node can hold it until a node with an address in 10.9.0.50/24 joins \
                 or one sets [ingress] address_interface"
                    .to_string()
            ]
        );
    }

    #[test]
    fn an_address_some_node_could_hold_gets_no_warning() {
        let specs = std::collections::BTreeMap::from([("front".to_string(), spec("10.9.0.50/24"))]);
        let elsewhere = on(&["192.168.1.11/24"]);
        let on_segment = on(&["10.9.0.7/24"]);
        assert!(off_segment_warnings(&specs, &[&elsewhere, &on_segment]).is_empty());
        // A node that names its interface holds an address on any segment.
        let named = HolderReport {
            interface_named: true,
            ..elsewhere.clone()
        };
        assert!(off_segment_warnings(&specs, &[&elsewhere, &named]).is_empty());
        // Before any ingress node has said where it is (a new leader, or no
        // ingress yet), there's nothing to judge by, and a report with no
        // interfaces says nothing either.
        assert!(off_segment_warnings(&specs, &[]).is_empty());
        assert!(off_segment_warnings(&specs, &[&HolderReport::default()]).is_empty());
    }

    #[test]
    fn the_record_round_trips_through_json() {
        let mut addresses = declared();
        addresses.apply(&grant(0, "n1")).unwrap();
        let json = serde_json::to_string(&addresses).unwrap();
        assert!(json.contains("\"192.168.1.50/24\""), "{json}");
        let back: FailoverAddresses = serde_json::from_str(&json).unwrap();
        assert_eq!(back, addresses);
    }
}
