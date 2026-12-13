//! What `GET /v1/addresses`, `relish addresses`, `relish status` and
//! `relish wtf` show about the failover addresses (#2109).

use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::meat::NodeId;

use super::assign::{Unheld, why_unheld};
use super::contacts::AddressContacts;
use super::types::{
    AddressConflict, AddressMove, AddressName, AddressNetwork, AddressPurpose, FailoverAddresses,
};

/// Every failover address, as the API serves them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressListing {
    /// One entry per declared address, by name.
    pub addresses: Vec<AddressStatus>,
    /// Whether the leader answered: only the leader knows which nodes are
    /// eligible, so `eligible` and `unheld` are empty otherwise.
    #[serde(default)]
    pub from_leader: bool,
}

/// One failover address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressStatus {
    /// Its name.
    pub name: AddressName,
    /// The address and its segment's prefix.
    pub network: AddressNetwork,
    /// What it serves.
    pub purpose: AddressPurpose,
    /// The node that holds it.
    pub holder: Option<NodeId>,
    /// Its generation.
    pub generation: u64,
    /// When the holder was granted it, wall clock, if it holds it.
    pub held_since_unix_ms: Option<u64>,
    /// The last time it changed hands.
    pub last_move: Option<AddressMove>,
    /// The last conflict a probe found.
    pub conflict: Option<AddressConflict>,
    /// Being removed.
    #[serde(default)]
    pub removing: bool,
    /// A handover asked for by hand, and where to.
    #[serde(default)]
    pub move_requested: Option<Option<NodeId>>,
    /// The nodes that could hold it now, from the leader's renewals.
    #[serde(default)]
    pub eligible: Vec<NodeId>,
    /// Why nobody holds it, from the leader.
    #[serde(default)]
    pub unheld: Option<String>,
}

/// Build the listing. `leader` is the leader's view (its contacts, its
/// node id and the time) when this node leads; `None` on a follower.
pub fn listing(
    addresses: &FailoverAddresses,
    leader: Option<(&AddressContacts, &NodeId, Instant)>,
    now_unix_ms: u64,
) -> AddressListing {
    let entries = addresses
        .records
        .iter()
        .map(|(name, record)| {
            let held_since_unix_ms = record.holder.as_ref().and_then(|holder| {
                record
                    .last_move
                    .as_ref()
                    .filter(|last| last.to.as_ref() == Some(holder))
                    .map(|last| last.at_unix_ms)
            });
            let (eligible, unheld) = match leader {
                Some((contacts, leader, now)) => {
                    let eligible = contacts
                        .nodes()
                        .filter(|(_, contact)| {
                            now.saturating_duration_since(contact.answered_at) < super::LEASE
                                && contact.report.ineligible_for(&record.network).is_none()
                        })
                        .map(|(node, _)| node.clone())
                        .collect();
                    let unheld = why_unheld(record, contacts, leader, now, now_unix_ms)
                        .map(|why| describe(&why));
                    (eligible, unheld)
                }
                None => (Vec::new(), None),
            };
            AddressStatus {
                name: name.clone(),
                network: record.network,
                purpose: record.purpose,
                holder: record.holder.clone(),
                generation: record.generation,
                held_since_unix_ms,
                last_move: record.last_move.clone(),
                conflict: record.conflict.clone(),
                removing: record.removing,
                move_requested: record
                    .move_requested
                    .as_ref()
                    .map(|request| request.to.clone()),
                eligible,
                unheld,
            }
        })
        .collect();
    AddressListing {
        addresses: entries,
        from_leader: leader.is_some(),
    }
}

/// Say why an address has no holder.
pub fn describe(why: &Unheld) -> String {
    match why {
        Unheld::Removing => "being removed".into(),
        Unheld::Conflict { mac } => {
            format!("another device ({mac}) answers for it; trying again shortly")
        }
        Unheld::NoEligibleNode(reasons) if reasons.is_empty() => {
            "no ingress node has renewed with the leader".into()
        }
        Unheld::NoEligibleNode(reasons) => {
            let each: Vec<String> = reasons
                .iter()
                .map(|(node, reason)| format!("{node}: {reason}"))
                .collect();
            format!("no eligible node ({})", each.join("; "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::address::types::{
        AddressChange, AddressNetworkOnInterface, AddressSpec, HolderReport,
    };

    #[test]
    fn the_leader_says_who_could_hold_an_address_and_why_nobody_does() {
        let mut addresses = FailoverAddresses::default();
        addresses
            .apply(&AddressChange::Declare {
                name: "front".parse().unwrap(),
                spec: AddressSpec {
                    network: "192.168.1.50/24".parse().unwrap(),
                    serves: AddressPurpose::Ingress,
                },
            })
            .unwrap();
        let now = Instant::now();
        let mut contacts = AddressContacts::new();
        contacts.observe_term(1, now);
        contacts.record(
            NodeId("wyse-2".into()),
            HolderReport {
                cannot_hold: Some("Bun runs rootless".into()),
                ..HolderReport::default()
            },
            now,
        );
        let leader = NodeId("wyse-1".into());
        let listed = listing(&addresses, Some((&contacts, &leader, now)), 0);
        assert!(listed.from_leader);
        assert_eq!(
            listed.addresses[0].unheld.as_deref(),
            Some("no eligible node (wyse-2: Bun runs rootless)")
        );
        contacts.record(
            NodeId("wyse-3".into()),
            HolderReport {
                interfaces: vec![AddressNetworkOnInterface {
                    address: "192.168.1.13".parse().unwrap(),
                    prefix: 24,
                }],
                ..HolderReport::default()
            },
            now,
        );
        let listed = listing(&addresses, Some((&contacts, &leader, now)), 0);
        assert_eq!(listed.addresses[0].eligible, vec![NodeId("wyse-3".into())]);
        assert_eq!(listed.addresses[0].unheld, None);
        // A follower can't say.
        let listed = listing(&addresses, None, 0);
        assert!(!listed.from_leader);
        assert!(listed.addresses[0].eligible.is_empty());
    }
}
