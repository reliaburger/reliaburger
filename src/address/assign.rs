//! Who holds what: the leader's decision, as a pure function (#2109).
//!
//! [`assign`] reads the records, the leader's renewal contacts and the
//! clock, and returns the Raft changes to propose. It never moves an
//! address from a holder the leader heard from within [`TAKE_AFTER`], and it
//! never moves one back to a node that returns: once granted, an address
//! stays put until its holder lets go or goes silent.
//!
//! Among eligible nodes it prefers one that isn't the leader, so losing the
//! leader and losing the address don't stack; then one holding fewer
//! addresses, so several addresses spread over nodes; then the lowest id.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::meat::NodeId;

use super::contacts::AddressContacts;
use super::types::{AddressChange, FailoverAddress, FailoverAddresses, ReleaseReason};
use super::{CONFLICT_BACKOFF, LEASE, TAKE_AFTER};

/// Why an address has no holder, for `relish addresses` and `relish wtf`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unheld {
    /// No node could hold it: each node's reason, by node.
    NoEligibleNode(BTreeMap<NodeId, String>),
    /// A probe found another device answering for it.
    Conflict {
        /// The hardware address that answered.
        mac: String,
    },
    /// It is being removed.
    Removing,
}

/// The Raft changes the leader should propose now.
///
/// `leader` is this node; `now` is the leader's monotonic clock and
/// `now_unix_ms` its wall clock, which only stamps the changes for display
/// and times the conflict backoff.
pub fn assign(
    addresses: &FailoverAddresses,
    contacts: &AddressContacts,
    leader: &NodeId,
    now: Instant,
    now_unix_ms: u64,
) -> Vec<AddressChange> {
    let mut changes = Vec::new();
    // Without an observed term the leader can't know how long it has led.
    if contacts.leader_since().is_none() {
        return changes;
    }
    let mut holding: BTreeMap<NodeId, usize> = BTreeMap::new();
    for record in addresses.records.values() {
        if let Some(holder) = &record.holder {
            *holding.entry(holder.clone()).or_default() += 1;
        }
    }
    for (name, record) in &addresses.records {
        let mut generation = record.generation;
        if let Some(holder) = &record.holder {
            if !silent_for(contacts, holder, now, TAKE_AFTER) {
                if let Some(change) = move_from_stalled(
                    name,
                    record,
                    holder,
                    contacts,
                    leader,
                    &holding,
                    now,
                    now_unix_ms,
                ) {
                    changes.push(change);
                }
                continue;
            }
            changes.push(AddressChange::Release {
                name: name.clone(),
                node: holder.clone(),
                generation,
                reason: ReleaseReason::Expired,
                at_unix_ms: now_unix_ms,
            });
            generation += 1;
            if let Some(count) = holding.get_mut(holder) {
                *count = count.saturating_sub(1);
            }
            if record.removing {
                // The release deletes the record.
                continue;
            }
        }
        let Ok(node) = choose(record, contacts, leader, &holding, now, now_unix_ms) else {
            continue;
        };
        *holding.entry(node.clone()).or_default() += 1;
        changes.push(AddressChange::Grant {
            name: name.clone(),
            node,
            generation,
            at_unix_ms: now_unix_ms,
        });
    }
    changes
}

/// A move away from `holder` when its agent loop stalls and another node can
/// take the address; `None` otherwise. The holder's Wrapper still serves,
/// so with nowhere better to go the address stays (#2109 review). A move
/// already asked for isn't asked again.
#[allow(clippy::too_many_arguments)]
fn move_from_stalled(
    name: &super::AddressName,
    record: &FailoverAddress,
    holder: &NodeId,
    contacts: &AddressContacts,
    leader: &NodeId,
    holding: &BTreeMap<NodeId, usize>,
    now: Instant,
    now_unix_ms: u64,
) -> Option<AddressChange> {
    if record.removing || record.move_requested.is_some() {
        return None;
    }
    let stalled = contacts
        .nodes()
        .find(|(node, _)| *node == holder)
        .is_some_and(|(_, contact)| contact.report.stalled.is_some());
    if !stalled {
        return None;
    }
    // The holder reports a stall, so it's backing off and `choose` passes
    // it over.
    let to = choose(record, contacts, leader, holding, now, now_unix_ms).ok()?;
    Some(AddressChange::RequestMove {
        name: name.clone(),
        to: Some(to),
    })
}

/// Why `record`, unheld, can't be granted right now; or `None` if it can.
pub fn why_unheld(
    record: &FailoverAddress,
    contacts: &AddressContacts,
    leader: &NodeId,
    now: Instant,
    now_unix_ms: u64,
) -> Option<Unheld> {
    if record.holder.is_some() {
        return None;
    }
    choose(record, contacts, leader, &BTreeMap::new(), now, now_unix_ms).err()
}

/// The node to grant `record` to.
fn choose(
    record: &FailoverAddress,
    contacts: &AddressContacts,
    leader: &NodeId,
    holding: &BTreeMap<NodeId, usize>,
    now: Instant,
    now_unix_ms: u64,
) -> Result<NodeId, Unheld> {
    if record.removing {
        return Err(Unheld::Removing);
    }
    if let Some(conflict) = &record.conflict {
        let backoff = u64::try_from(CONFLICT_BACKOFF.as_millis()).unwrap_or(u64::MAX);
        if now_unix_ms < conflict.at_unix_ms.saturating_add(backoff) {
            return Err(Unheld::Conflict {
                mac: conflict.mac.clone(),
            });
        }
    }
    let mut reasons = BTreeMap::new();
    let mut eligible = Vec::new();
    for (node, contact) in contacts.nodes() {
        // A report older than a lease says nothing about the node now.
        if now.saturating_duration_since(contact.answered_at) >= LEASE {
            reasons.insert(node.clone(), "no recent renewal".to_string());
            continue;
        }
        let reason = contact
            .report
            .ineligible_for(&record.network)
            .or_else(|| contacts.backing_off(node, now));
        match reason {
            Some(reason) => {
                reasons.insert(node.clone(), reason);
            }
            None => eligible.push(node.clone()),
        }
    }
    let wanted = record
        .move_requested
        .as_ref()
        .and_then(|request| request.to.as_ref())
        .filter(|to| eligible.contains(to));
    if let Some(to) = wanted {
        return Ok(to.clone());
    }
    // A move by hand is asked to take the address somewhere else: the node
    // that just handed it over ranks last, so it gets the address back only
    // when no other node can hold it.
    let moved_from = record
        .last_move
        .as_ref()
        .filter(|last| matches!(last.reason, Some(ReleaseReason::Moved)))
        .and_then(|last| last.from.as_ref());
    eligible
        .into_iter()
        .min_by_key(|node| {
            (
                Some(node) == moved_from,
                node == leader,
                holding.get(node).copied().unwrap_or(0),
                node.clone(),
            )
        })
        .ok_or(Unheld::NoEligibleNode(reasons))
}

/// Whether the leader has heard nothing from `node` for at least `silence`.
fn silent_for(contacts: &AddressContacts, node: &NodeId, now: Instant, silence: Duration) -> bool {
    contacts
        .last_heard(node)
        .is_none_or(|heard| now.saturating_duration_since(heard) >= silence)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::address::types::{
        AddressChange, AddressName, AddressNetworkOnInterface, AddressPurpose, AddressSpec,
        HolderReport,
    };

    fn name() -> AddressName {
        "front".parse().unwrap()
    }

    fn node(id: &str) -> NodeId {
        NodeId(id.into())
    }

    fn on_lan() -> HolderReport {
        HolderReport {
            interfaces: vec![AddressNetworkOnInterface {
                address: "192.168.1.11".parse().unwrap(),
                prefix: 24,
            }],
            ..HolderReport::default()
        }
    }

    fn declared() -> FailoverAddresses {
        let mut addresses = FailoverAddresses::default();
        addresses
            .apply(&AddressChange::Declare {
                name: name(),
                spec: AddressSpec {
                    network: "192.168.1.50/24".parse().unwrap(),
                    serves: AddressPurpose::Ingress,
                },
            })
            .unwrap();
        addresses
    }

    fn apply_all(addresses: &mut FailoverAddresses, changes: &[AddressChange]) {
        for change in changes {
            addresses.apply(change).unwrap();
        }
    }

    /// Run the assigner and apply what it decides.
    fn step(
        addresses: &mut FailoverAddresses,
        contacts: &AddressContacts,
        leader: &NodeId,
        now: Instant,
        now_unix_ms: u64,
    ) {
        let changes = assign(addresses, contacts, leader, now, now_unix_ms);
        apply_all(addresses, &changes);
    }

    fn holder(addresses: &FailoverAddresses) -> Option<NodeId> {
        addresses.records[&name()].holder.clone()
    }

    fn contacts_with(start: Instant, nodes: &[&str]) -> AddressContacts {
        contacts(start, nodes)
    }

    /// A leader `n1` whose term began at `start`, with `nodes` renewing at
    /// `start`.
    fn contacts(start: Instant, nodes: &[&str]) -> AddressContacts {
        let mut contacts = AddressContacts::new();
        contacts.observe_term(1, start);
        for id in nodes {
            contacts.record(node(id), on_lan(), start);
        }
        contacts
    }

    #[test]
    fn grants_only_to_an_eligible_node() {
        let start = Instant::now();
        let mut contacts = contacts(start, &["n1"]);
        contacts.record(
            node("n2"),
            HolderReport {
                unready: Some("listener not bound".into()),
                ..on_lan()
            },
            start,
        );
        contacts.record(node("n3"), HolderReport::default(), start);
        let changes = assign(&declared(), &contacts, &node("n1"), start, 0);
        // Only the leader is eligible, so it gets the address.
        assert_eq!(
            changes,
            vec![AddressChange::Grant {
                name: name(),
                node: node("n1"),
                generation: 0,
                at_unix_ms: 0,
            }]
        );
    }

    fn stalled() -> HolderReport {
        HolderReport {
            stalled: Some("the agent loop has been stuck in command for 12 s".into()),
            ..on_lan()
        }
    }

    /// #2109 review: a holder whose agent loop stalls still serves. The
    /// leader moves the address only when another node can take it, so a
    /// one-node cluster, or one where every node stalls at once, keeps it.
    #[test]
    fn a_stalled_holder_loses_the_address_only_to_another_node() {
        let start = Instant::now();
        let mut contacts = contacts(start, &["n1", "n2"]);
        let mut addresses = declared();
        step(&mut addresses, &contacts, &node("n1"), start, 0);
        assert_eq!(holder(&addresses), Some(node("n2")));

        // n2 stalls, and n1, the only other node, is unready.
        let later = start + Duration::from_secs(1);
        contacts.record(node("n2"), stalled(), later);
        contacts.record(
            node("n1"),
            HolderReport {
                unready: Some("listener not bound".into()),
                ..on_lan()
            },
            later,
        );
        assert_eq!(assign(&addresses, &contacts, &node("n1"), later, 0), vec![]);

        // Once n1 can take it, the leader asks n2 to hand it over to n1.
        contacts.record(node("n1"), on_lan(), later);
        assert_eq!(
            assign(&addresses, &contacts, &node("n1"), later, 0),
            vec![AddressChange::RequestMove {
                name: name(),
                to: Some(node("n1")),
            }]
        );
    }

    /// #2109 review: a node that stalled isn't offered an address again for
    /// a while, so two nodes that keep stalling don't toss it back and forth.
    #[test]
    fn a_node_that_stalled_is_not_offered_an_address_for_a_while() {
        let start = Instant::now();
        let mut contacts = contacts(start, &["n1"]);
        contacts.record(node("n2"), stalled(), start);
        let later = start + Duration::from_secs(5);
        contacts.record(node("n1"), on_lan(), later);
        contacts.record(node("n2"), on_lan(), later);
        let mut addresses = declared();
        step(&mut addresses, &contacts, &node("n1"), later, 0);
        assert_eq!(
            holder(&addresses),
            Some(node("n1")),
            "n2 got it straight after a stall"
        );

        let mut fresh = declared();
        let much_later = start + super::super::contacts::STALL_COOLDOWN + Duration::from_secs(1);
        contacts.record(node("n1"), on_lan(), much_later);
        contacts.record(node("n2"), on_lan(), much_later);
        step(&mut fresh, &contacts, &node("n1"), much_later, 0);
        assert_eq!(holder(&fresh), Some(node("n2")));
    }

    #[test]
    fn prefers_a_node_that_is_not_the_leader() {
        let start = Instant::now();
        let contacts = contacts(start, &["n1", "n2", "n3"]);
        let mut addresses = declared();
        step(&mut addresses, &contacts, &node("n1"), start, 0);
        assert_eq!(holder(&addresses), Some(node("n2")));
    }

    #[test]
    fn several_addresses_spread_over_nodes() {
        let start = Instant::now();
        let contacts = contacts(start, &["n1", "n2", "n3"]);
        let mut addresses = declared();
        addresses
            .apply(&AddressChange::Declare {
                name: "back".parse().unwrap(),
                spec: AddressSpec {
                    network: "192.168.1.51/24".parse().unwrap(),
                    serves: AddressPurpose::Ingress,
                },
            })
            .unwrap();
        step(&mut addresses, &contacts, &node("n1"), start, 0);
        let holders: Vec<_> = addresses
            .records
            .values()
            .map(|record| record.holder.clone().unwrap())
            .collect();
        assert_eq!(holders, vec![node("n2"), node("n3")]);
    }

    #[test]
    fn never_takes_an_address_before_the_lease_and_margin_run_out() {
        let start = Instant::now();
        let contacts = contacts(start, &["n1", "n2", "n3"]);
        let mut addresses = declared();
        step(&mut addresses, &contacts, &node("n1"), start, 0);
        assert_eq!(holder(&addresses), Some(node("n2")));
        // n2 falls silent. Just inside the window, nothing moves.
        let almost = start + TAKE_AFTER - Duration::from_millis(1);
        assert!(assign(&addresses, &contacts, &node("n1"), almost, 0).is_empty());
        // At the window's end, it is taken and granted on in one pass.
        let after = start + TAKE_AFTER;
        let changes = assign(&addresses, &contacts, &node("n1"), after, 0);
        assert!(matches!(
            &changes[0],
            AddressChange::Release {
                reason: ReleaseReason::Expired,
                ..
            }
        ));
        apply_all(&mut addresses, &changes);
        // Every report is stale by now, so nobody is eligible yet.
        assert_eq!(holder(&addresses), None);
    }

    #[test]
    fn a_silent_holder_is_replaced_by_a_node_still_renewing() {
        let start = Instant::now();
        let mut contacts = contacts(start, &["n1", "n2", "n3"]);
        let mut addresses = declared();
        step(&mut addresses, &contacts, &node("n1"), start, 0);
        let after = start + TAKE_AFTER;
        contacts.record(node("n1"), on_lan(), after);
        contacts.record(node("n3"), on_lan(), after);
        step(&mut addresses, &contacts, &node("n1"), after, 0);
        assert_eq!(holder(&addresses), Some(node("n3")));
    }

    #[test]
    fn a_new_leader_waits_the_full_window_from_its_election() {
        let start = Instant::now();
        let mut addresses = declared();
        step(
            &mut addresses,
            &contacts(start, &["n1", "n2"]),
            &node("n1"),
            start,
            0,
        );
        assert_eq!(holder(&addresses), Some(node("n2")));
        // n3 becomes leader long after n2 last renewed with n1, and has
        // never heard from n2 itself.
        let elected = start + Duration::from_secs(60);
        let mut new_term = AddressContacts::new();
        new_term.observe_term(2, elected);
        new_term.record(node("n3"), on_lan(), elected + TAKE_AFTER);
        let early = elected + TAKE_AFTER - Duration::from_millis(1);
        assert!(assign(&addresses, &new_term, &node("n3"), early, 0).is_empty());
        let late = elected + TAKE_AFTER;
        let changes = assign(&addresses, &new_term, &node("n3"), late, 0);
        assert_eq!(changes.len(), 2, "{changes:?}");
    }

    #[test]
    fn a_released_address_moves_at_once() {
        let start = Instant::now();
        let contacts = contacts(start, &["n1", "n2", "n3"]);
        let mut addresses = declared();
        step(&mut addresses, &contacts, &node("n1"), start, 0);
        addresses
            .apply(&AddressChange::Release {
                name: name(),
                node: node("n2"),
                generation: 1,
                reason: ReleaseReason::Stopping,
                at_unix_ms: 0,
            })
            .unwrap();
        let mut gone = contacts;
        // n2 stopped, so it no longer renews; the others still do.
        let now = start + Duration::from_millis(100);
        gone.record(node("n1"), on_lan(), now);
        gone.record(node("n3"), on_lan(), now);
        gone.record(
            node("n2"),
            HolderReport {
                unready: Some("stopping".into()),
                ..on_lan()
            },
            now,
        );
        step(&mut addresses, &gone, &node("n1"), now, 0);
        assert_eq!(holder(&addresses), Some(node("n3")));
    }

    #[test]
    fn never_moves_back_to_a_node_that_returns() {
        let start = Instant::now();
        let mut contacts = contacts(start, &["n1", "n2", "n3"]);
        let mut addresses = declared();
        step(&mut addresses, &contacts, &node("n1"), start, 0);
        addresses
            .apply(&AddressChange::Release {
                name: name(),
                node: node("n2"),
                generation: 1,
                reason: ReleaseReason::Upgrading,
                at_unix_ms: 0,
            })
            .unwrap();
        contacts.record(
            node("n2"),
            HolderReport {
                upgrading: true,
                ..on_lan()
            },
            start,
        );
        step(&mut addresses, &contacts, &node("n1"), start, 0);
        assert_eq!(holder(&addresses), Some(node("n3")));
        // n2 is back and eligible, and the address stays on n3.
        let later = start + Duration::from_secs(1);
        for id in ["n1", "n2", "n3"] {
            contacts.record(node(id), on_lan(), later);
        }
        assert!(assign(&addresses, &contacts, &node("n1"), later, 0).is_empty());
    }

    #[test]
    fn a_conflict_holds_the_address_back_for_the_backoff() {
        let start = Instant::now();
        let contacts = contacts(start, &["n1", "n2"]);
        let mut addresses = declared();
        step(&mut addresses, &contacts, &node("n1"), start, 1_000);
        addresses
            .apply(&AddressChange::Release {
                name: name(),
                node: node("n2"),
                generation: 1,
                reason: ReleaseReason::Conflict {
                    mac: "aa:bb:cc:dd:ee:ff".into(),
                },
                at_unix_ms: 1_000,
            })
            .unwrap();
        assert!(assign(&addresses, &contacts, &node("n1"), start, 2_000).is_empty());
        let record = &addresses.records[&name()];
        assert_eq!(
            why_unheld(record, &contacts, &node("n1"), start, 2_000),
            Some(Unheld::Conflict {
                mac: "aa:bb:cc:dd:ee:ff".into()
            })
        );
        let backoff = 1_000 + u64::try_from(CONFLICT_BACKOFF.as_millis()).unwrap();
        assert_eq!(
            assign(&addresses, &contacts, &node("n1"), start, backoff).len(),
            1
        );
    }

    /// A move by hand that names no node, then the handover: n2 held the
    /// address with n1 leading.
    fn moved_from_n2(contacts: &AddressContacts, start: Instant) -> FailoverAddresses {
        let mut addresses = declared();
        step(&mut addresses, contacts, &node("n1"), start, 0);
        assert_eq!(holder(&addresses), Some(node("n2")));
        for change in [
            AddressChange::RequestMove {
                name: name(),
                to: None,
            },
            AddressChange::Release {
                name: name(),
                node: node("n2"),
                generation: 1,
                reason: ReleaseReason::Moved,
                at_unix_ms: 0,
            },
        ] {
            addresses.apply(&change).unwrap();
        }
        addresses
    }

    #[test]
    fn a_move_naming_no_node_goes_to_another_node() {
        // The Wyse lab, 15 December 2026: `relish addresses move front`
        // handed the address straight back to wyse-2, which still ranked
        // first as the non-leader holding nothing.
        let start = Instant::now();
        let contacts = contacts(start, &["n1", "n2", "n3"]);
        let mut addresses = moved_from_n2(&contacts, start);
        step(&mut addresses, &contacts, &node("n1"), start, 0);
        assert_eq!(holder(&addresses), Some(node("n3")));
    }

    #[test]
    fn a_move_with_nowhere_else_to_go_comes_back() {
        // Only the old holder can take it: held beats unheld.
        let start = Instant::now();
        let mut contacts = contacts(start, &["n1", "n2"]);
        let mut addresses = moved_from_n2(&contacts, start);
        contacts.record(
            node("n1"),
            HolderReport {
                unready: Some("listener not bound".into()),
                ..on_lan()
            },
            start,
        );
        step(&mut addresses, &contacts, &node("n1"), start, 0);
        assert_eq!(holder(&addresses), Some(node("n2")));
    }

    #[test]
    fn a_move_goes_to_the_named_node_when_it_is_eligible() {
        let start = Instant::now();
        let contacts = contacts(start, &["n1", "n2", "n3"]);
        let mut addresses = declared();
        step(&mut addresses, &contacts, &node("n1"), start, 0);
        addresses
            .apply(&AddressChange::RequestMove {
                name: name(),
                to: Some(node("n1")),
            })
            .unwrap();
        // Asking doesn't move it: the holder hands over first.
        assert!(assign(&addresses, &contacts, &node("n1"), start, 0).is_empty());
        addresses
            .apply(&AddressChange::Release {
                name: name(),
                node: node("n2"),
                generation: 1,
                reason: ReleaseReason::Moved,
                at_unix_ms: 0,
            })
            .unwrap();
        step(&mut addresses, &contacts, &node("n1"), start, 0);
        // The leader is named, so the leader gets it.
        assert_eq!(holder(&addresses), Some(node("n1")));
    }

    #[test]
    fn with_nobody_eligible_it_says_why_for_each_node() {
        let start = Instant::now();
        let mut contacts = contacts(start, &[]);
        contacts.record(node("n2"), HolderReport::default(), start);
        let addresses = declared();
        let record = &addresses.records[&name()];
        let Some(Unheld::NoEligibleNode(reasons)) =
            why_unheld(record, &contacts, &node("n1"), start, 0)
        else {
            panic!("expected no eligible node");
        };
        assert_eq!(reasons[&node("n2")], "no interface on 192.168.1.50/24");
    }

    /// A node that keeps failing to take the address (a probe or `ip`
    /// that fails) waits, so a healthy node gets it; with nobody else, the
    /// reason says so.
    #[test]
    fn a_node_that_failed_to_take_the_address_waits_for_a_healthy_one() {
        let start = Instant::now();
        let mut contacts = contacts(start, &["n1", "n2", "n3"]);
        contacts.record_failure(&node("n2"), "probe failed: timed out".into(), start);
        let mut addresses = declared();
        step(&mut addresses, &contacts, &node("n1"), start, 0);
        assert_eq!(holder(&addresses), Some(node("n3")));

        let mut alone = contacts_with(start, &["n2"]);
        alone.record_failure(&node("n2"), "probe failed: timed out".into(), start);
        let record = &declared().records[&name()];
        let Some(Unheld::NoEligibleNode(reasons)) =
            why_unheld(record, &alone, &node("n1"), start, 0)
        else {
            panic!("expected no eligible node");
        };
        assert!(reasons[&node("n2")].contains("probe failed"), "{reasons:?}");
    }

    #[test]
    fn without_a_term_it_does_nothing() {
        let contacts = AddressContacts::new();
        assert!(assign(&declared(), &contacts, &node("n1"), Instant::now(), 0).is_empty());
    }
}
