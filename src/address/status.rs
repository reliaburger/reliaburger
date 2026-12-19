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
    /// Devices other than the holder that answered another node's probe
    /// for the address while it was held, from the leader.
    #[serde(default)]
    pub intruders: Vec<AddressConflict>,
    /// Whether each other node's plain HTTP request to the address got an
    /// answer from its holder, from the leader.
    #[serde(default)]
    pub reachability: Vec<AddressReachability>,
}

/// One node's last HTTP request to an address it doesn't hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressReachability {
    /// The node that asked.
    pub node: NodeId,
    /// Why it got no HTTP answer, or `None` when it got one.
    pub unreachable: Option<String>,
    /// When it asked, on its wall clock.
    pub at_unix_ms: u64,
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
            let (intruders, reachability) = match (leader, &record.holder) {
                (Some((contacts, _, now)), Some(holder)) => observations(
                    record.network.address,
                    holder,
                    held_since_unix_ms.unwrap_or(0),
                    contacts,
                    now,
                ),
                _ => (Vec::new(), Vec::new()),
            };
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
                intruders,
                reachability,
            }
        })
        .collect();
    AddressListing {
        addresses: entries,
        from_leader: leader.is_some(),
    }
}

/// What the other nodes saw of `address` while `holder` held it: devices
/// that answered a probe with a MAC that isn't one of the holder's, and
/// whether each node's HTTP request got an answer. Observations from before
/// `held_since_unix_ms`, or from nodes the leader hasn't heard from within
/// a lease, are left out. With no MACs from the holder, nobody can be
/// called an intruder.
fn observations(
    address: std::net::IpAddr,
    holder: &NodeId,
    held_since_unix_ms: u64,
    contacts: &AddressContacts,
    now: Instant,
) -> (Vec<AddressConflict>, Vec<AddressReachability>) {
    let holder_macs: Vec<String> = contacts
        .nodes()
        .find(|(node, _)| *node == holder)
        .map(|(_, contact)| {
            contact
                .report
                .macs
                .iter()
                .map(|mac| mac.to_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let cluster_macs: std::collections::BTreeSet<String> = contacts
        .nodes()
        .flat_map(|(_, contact)| contact.report.macs.iter().map(|mac| mac.to_lowercase()))
        .collect();
    let window_ms = u64::try_from(super::OBSERVE_EVERY.as_millis()).unwrap_or(u64::MAX);
    let mut intruders = Vec::new();
    let mut reachability = Vec::new();
    for (node, contact) in contacts.nodes() {
        if node == holder || now.saturating_duration_since(contact.answered_at) >= super::LEASE {
            continue;
        }
        let Some(seen) = contact
            .report
            .observed
            .iter()
            .find(|seen| seen.address == address && seen.at_unix_ms >= held_since_unix_ms)
        else {
            continue;
        };
        // Within a window of the move, a node of the cluster answering (the
        // old holder, still in someone's view) is the move settling, not an
        // intruder; the window also covers an observer's clock running
        // behind the leader's.
        let settling = seen.at_unix_ms < held_since_unix_ms.saturating_add(window_ms);
        if seen.probed && !holder_macs.is_empty() {
            for mac in &seen.answered_by {
                let mac = mac.to_lowercase();
                if holder_macs.contains(&mac) || (settling && cluster_macs.contains(&mac)) {
                    continue;
                }
                intruders.push(AddressConflict {
                    seen_by: node.clone(),
                    mac,
                    at_unix_ms: seen.at_unix_ms,
                });
            }
        }
        if seen.checked_http {
            reachability.push(AddressReachability {
                node: node.clone(),
                unreachable: seen.unreachable.clone(),
                at_unix_ms: seen.at_unix_ms,
            });
        }
    }
    (intruders, reachability)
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

    /// #2109: the leader judges the other nodes' observations against the
    /// holder's own hardware addresses: a MAC that isn't the holder's is an
    /// intruder, and each node's HTTP check is listed. An observation from
    /// before the holder took the address says nothing about it.
    #[test]
    fn the_leader_lists_other_devices_answering_and_whether_the_address_is_reached() {
        use crate::address::types::AddressObservation;
        let mut addresses = FailoverAddresses::default();
        let front: AddressName = "front".parse().unwrap();
        addresses
            .apply(&AddressChange::Declare {
                name: front.clone(),
                spec: AddressSpec {
                    network: "192.168.1.50/24".parse().unwrap(),
                    serves: AddressPurpose::Ingress,
                },
            })
            .unwrap();
        addresses
            .apply(&AddressChange::Grant {
                name: front.clone(),
                node: NodeId("wyse-1".into()),
                generation: 0,
                at_unix_ms: 1_000,
            })
            .unwrap();
        let now = Instant::now();
        let mut contacts = AddressContacts::new();
        contacts.observe_term(1, now);
        contacts.record(
            NodeId("wyse-1".into()),
            HolderReport {
                macs: vec!["52:54:00:00:00:01".into(), "52:54:00:00:00:11".into()],
                ..HolderReport::default()
            },
            now,
        );
        let seen =
            |answered_by: &[&str], unreachable: Option<&str>, at_unix_ms: u64| AddressObservation {
                address: "192.168.1.50".parse().unwrap(),
                answered_by: answered_by.iter().map(|mac| mac.to_string()).collect(),
                probed: true,
                checked_http: true,
                unreachable: unreachable.map(str::to_string),
                at_unix_ms,
            };
        contacts.record(
            NodeId("wyse-2".into()),
            HolderReport {
                observed: vec![seen(
                    &[
                        "52:54:00:00:00:01",
                        "52:54:00:00:00:11",
                        "AA:BB:CC:DD:EE:FF",
                    ],
                    None,
                    5_000,
                )],
                ..HolderReport::default()
            },
            now,
        );
        contacts.record(
            NodeId("wyse-3".into()),
            HolderReport {
                observed: vec![seen(&["52:54:00:00:00:01"], Some("timed out"), 6_000)],
                ..HolderReport::default()
            },
            now,
        );
        // Looked before the grant: says nothing about this holder.
        contacts.record(
            NodeId("wyse-4".into()),
            HolderReport {
                observed: vec![seen(&["de:ad:be:ef:00:01"], Some("refused"), 500)],
                ..HolderReport::default()
            },
            now,
        );
        let leader = NodeId("wyse-9".into());
        let listed = listing(&addresses, Some((&contacts, &leader, now)), 10_000);
        let entry = &listed.addresses[0];
        assert_eq!(
            entry
                .intruders
                .iter()
                .map(|intruder| (intruder.seen_by.0.as_str(), intruder.mac.as_str()))
                .collect::<Vec<_>>(),
            [("wyse-2", "aa:bb:cc:dd:ee:ff")]
        );
        assert_eq!(
            entry
                .reachability
                .iter()
                .map(|each| (each.node.0.as_str(), each.unreachable.as_deref()))
                .collect::<Vec<_>>(),
            [("wyse-2", None), ("wyse-3", Some("timed out"))]
        );
    }

    /// #2109 review: for one observation window after a move, the old
    /// holder can still be in a client's or a switch's view, and an
    /// observer's clock may run behind the leader's. A cluster node's MAC
    /// answering then isn't an intruder; after the window it is, and a
    /// device outside the cluster always is.
    #[test]
    fn a_cluster_nodes_answer_just_after_a_move_is_not_an_intruder() {
        use crate::address::types::AddressObservation;
        let mut addresses = FailoverAddresses::default();
        let front: AddressName = "front".parse().unwrap();
        addresses
            .apply(&AddressChange::Declare {
                name: front.clone(),
                spec: AddressSpec {
                    network: "192.168.1.50/24".parse().unwrap(),
                    serves: AddressPurpose::Ingress,
                },
            })
            .unwrap();
        addresses
            .apply(&AddressChange::Grant {
                name: front.clone(),
                node: NodeId("wyse-1".into()),
                generation: 0,
                at_unix_ms: 100_000,
            })
            .unwrap();
        let now = Instant::now();
        let window = u64::try_from(crate::address::OBSERVE_EVERY.as_millis()).unwrap();
        let listed_with = |at_unix_ms: u64| {
            let mut contacts = AddressContacts::new();
            contacts.observe_term(1, now);
            contacts.record(
                NodeId("wyse-1".into()),
                HolderReport {
                    macs: vec!["52:54:00:00:00:01".into()],
                    ..HolderReport::default()
                },
                now,
            );
            // wyse-3 held the address before.
            contacts.record(
                NodeId("wyse-3".into()),
                HolderReport {
                    macs: vec!["52:54:00:00:00:03".into()],
                    ..HolderReport::default()
                },
                now,
            );
            contacts.record(
                NodeId("wyse-2".into()),
                HolderReport {
                    observed: vec![AddressObservation {
                        address: "192.168.1.50".parse().unwrap(),
                        answered_by: vec![
                            "52:54:00:00:00:01".into(),
                            "52:54:00:00:00:03".into(),
                            "aa:bb:cc:dd:ee:ff".into(),
                        ],
                        probed: true,
                        checked_http: false,
                        unreachable: None,
                        at_unix_ms,
                    }],
                    ..HolderReport::default()
                },
                now,
            );
            listing(
                &addresses,
                Some((&contacts, &NodeId("wyse-9".into()), now)),
                at_unix_ms,
            )
            .addresses[0]
                .intruders
                .iter()
                .map(|intruder| intruder.mac.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(listed_with(100_000 + 2_000), ["aa:bb:cc:dd:ee:ff"]);
        assert_eq!(
            listed_with(100_000 + window + 1),
            ["52:54:00:00:00:03", "aa:bb:cc:dd:ee:ff"]
        );
    }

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
