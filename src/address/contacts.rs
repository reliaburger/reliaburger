//! The leader's memory of who renewed, and when (#2109).
//!
//! Renewals are not Raft writes: a write per address per second would be a
//! council write every second forever. The leader keeps the time it last
//! answered each node here, as `ConsumerContacts` does for the view lease,
//! and only a change of holder goes through Raft.
//!
//! A new leader doesn't know when its predecessor last answered, so it
//! starts as if it had answered every node at the moment it took over:
//! [`AddressContacts::observe_term`] forgets everything on a new term and
//! remembers when the term began.

use std::collections::BTreeMap;
use std::time::Instant;

use crate::meat::NodeId;

use super::types::HolderReport;

/// One node's last renewal the leader answered.
#[derive(Debug, Clone)]
pub struct Contact {
    /// When the leader answered it, after the leadership proof.
    pub answered_at: Instant,
    /// What the node said about itself.
    pub report: HolderReport,
}

/// The leader's record of renewals in its current term.
#[derive(Debug, Default)]
pub struct AddressContacts {
    term: Option<u64>,
    leader_since: Option<Instant>,
    nodes: BTreeMap<NodeId, Contact>,
}

impl AddressContacts {
    /// No term yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Note the current Raft term. A new term forgets every contact and
    /// starts the wait for silent holders again from `now`.
    pub fn observe_term(&mut self, term: u64, now: Instant) {
        if self.term != Some(term) {
            self.term = Some(term);
            self.leader_since = Some(now);
            self.nodes.clear();
        }
    }

    /// When this term began, if one has been observed.
    pub fn leader_since(&self) -> Option<Instant> {
        self.leader_since
    }

    /// Record a renewal answered at `now`.
    pub fn record(&mut self, node: NodeId, report: HolderReport, now: Instant) {
        self.nodes.insert(
            node,
            Contact {
                answered_at: now,
                report,
            },
        );
    }

    /// `node` gave an address up because it's leaving or unhealthy: until
    /// its next renewal says otherwise, it can't hold one. Without this, the
    /// report from just before it left would let the assigner grant the
    /// address straight back.
    pub fn mark_unready(&mut self, node: &NodeId, reason: String) {
        if let Some(contact) = self.nodes.get_mut(node) {
            contact.report.unready = Some(reason);
        }
    }

    /// The latest moment the leader may count as having answered `node`:
    /// its last renewal, or the start of the term, whichever is later.
    pub fn last_heard(&self, node: &NodeId) -> Option<Instant> {
        let answered = self.nodes.get(node).map(|contact| contact.answered_at);
        match (answered, self.leader_since) {
            (Some(answered), Some(since)) => Some(answered.max(since)),
            (answered, since) => answered.or(since),
        }
    }

    /// Every node heard from this term, with its last renewal.
    pub fn nodes(&self) -> impl Iterator<Item = (&NodeId, &Contact)> {
        self.nodes.iter()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_new_term_counts_every_holder_as_heard_when_it_began() {
        let start = Instant::now();
        let mut contacts = AddressContacts::new();
        contacts.observe_term(3, start);
        contacts.record(NodeId("n1".into()), HolderReport::default(), start);
        let later = start + Duration::from_secs(4);
        contacts.observe_term(4, later);
        assert_eq!(contacts.nodes().count(), 0);
        // n1 hasn't renewed with this leader, but counts as heard at the
        // start of its term, and so does a node never heard at all.
        assert_eq!(contacts.last_heard(&NodeId("n1".into())), Some(later));
        assert_eq!(contacts.last_heard(&NodeId("n9".into())), Some(later));
    }

    #[test]
    fn a_node_that_left_is_not_eligible_until_it_renews_again() {
        let start = Instant::now();
        let mut contacts = AddressContacts::new();
        contacts.observe_term(1, start);
        let node = NodeId("n1".into());
        contacts.record(node.clone(), HolderReport::default(), start);
        contacts.mark_unready(&node, "the holder stopped".into());
        let report = &contacts.nodes().next().unwrap().1.report;
        assert_eq!(report.unready.as_deref(), Some("the holder stopped"));
        // Its next renewal says what it is now.
        contacts.record(node, HolderReport::default(), start);
        assert_eq!(contacts.nodes().next().unwrap().1.report.unready, None);
    }

    #[test]
    fn the_same_term_keeps_its_contacts() {
        let start = Instant::now();
        let mut contacts = AddressContacts::new();
        contacts.observe_term(3, start);
        let answered = start + Duration::from_secs(1);
        contacts.record(NodeId("n1".into()), HolderReport::default(), answered);
        contacts.observe_term(3, start + Duration::from_secs(2));
        assert_eq!(contacts.last_heard(&NodeId("n1".into())), Some(answered));
    }
}
