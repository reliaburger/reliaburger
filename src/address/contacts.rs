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
use std::time::{Duration, Instant};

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

/// The shortest wait after a node failed to take an address; it doubles
/// with each failure in a row, up to [`MAX_FAILURE_BACKOFF`].
pub const FAILURE_BACKOFF: Duration = Duration::from_secs(10);

/// How long after its last reported stall a node isn't offered an
/// address, so nodes that keep stalling don't toss one back and forth.
pub const STALL_COOLDOWN: Duration = Duration::from_secs(300);

/// The longest a node waits after failing to take an address.
pub const MAX_FAILURE_BACKOFF: Duration = Duration::from_secs(300);

/// A node's failures to take an address, in a row.
#[derive(Debug, Clone)]
struct Failures {
    count: u32,
    last: Instant,
    detail: String,
}

/// The leader's record of renewals in its current term.
#[derive(Debug, Default)]
pub struct AddressContacts {
    term: Option<u64>,
    leader_since: Option<Instant>,
    nodes: BTreeMap<NodeId, Contact>,
    /// Nodes that gave an address back because they couldn't take it
    /// (a probe or `ip` that failed). Each waits before it's offered one
    /// again, longer each time, so a healthy node gets the address.
    failures: BTreeMap<NodeId, Failures>,
    /// When each node last reported its agent loop stalled.
    stalls: BTreeMap<NodeId, Instant>,
    /// Each node's latest report, from an answered renewal or an idle one
    /// (nothing declared, so no proof and no answer time). It says where
    /// the node is, for `relish apply`'s segment warning, and survives a
    /// new term: a node's interfaces don't change with the leader.
    reported: BTreeMap<NodeId, HolderReport>,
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
            self.failures.clear();
        }
    }

    /// When this term began, if one has been observed.
    pub fn leader_since(&self) -> Option<Instant> {
        self.leader_since
    }

    /// Record a renewal answered at `now`.
    pub fn record(&mut self, node: NodeId, report: HolderReport, now: Instant) {
        if report.stalled.is_some() {
            self.stalls.insert(node.clone(), now);
        }
        self.reported.insert(node.clone(), report.clone());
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

    /// `node` gave an address back because it couldn't take it. A failure
    /// long after the last one starts the count again.
    pub fn record_failure(&mut self, node: &NodeId, detail: String, now: Instant) {
        let failures = self.failures.entry(node.clone()).or_insert(Failures {
            count: 0,
            last: now,
            detail: String::new(),
        });
        if now.saturating_duration_since(failures.last) > MAX_FAILURE_BACKOFF * 2 {
            failures.count = 0;
        }
        failures.count = failures.count.saturating_add(1);
        failures.last = now;
        failures.detail = detail;
    }

    /// Why `node` isn't offered an address yet, if it failed to take one
    /// recently.
    pub fn backing_off(&self, node: &NodeId, now: Instant) -> Option<String> {
        if let Some(stalled) = self.stalls.get(node) {
            let until = *stalled + STALL_COOLDOWN;
            if now < until {
                return Some(format!(
                    "its agent loop stalled; offered an address again in {} s",
                    until.saturating_duration_since(now).as_secs().max(1)
                ));
            }
        }
        let failures = self.failures.get(node)?;
        let wait = FAILURE_BACKOFF
            .saturating_mul(1u32 << failures.count.saturating_sub(1).min(16))
            .min(MAX_FAILURE_BACKOFF);
        let until = failures.last + wait;
        (now < until).then(|| {
            format!(
                "failed to take it {} time(s) in a row ({}); offered again in {} s",
                failures.count,
                failures.detail,
                until.saturating_duration_since(now).as_secs().max(1)
            )
        })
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

    /// Keep what an idle renewal said about `node`, without counting it as
    /// heard: it was answered without a leadership proof.
    pub fn note_report(&mut self, node: NodeId, report: HolderReport) {
        self.reported.insert(node, report);
    }

    /// Every node's latest report, answered or idle.
    pub fn reports(&self) -> impl Iterator<Item = &HolderReport> {
        self.reported.values()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// An idle renewal (nothing declared, answered without a proof) tells
    /// the leader where a node is, for `relish apply`'s segment warning,
    /// but isn't an answered renewal: it doesn't count as hearing from it.
    #[test]
    fn an_idle_report_says_where_a_node_is_without_counting_as_heard() {
        let start = Instant::now();
        let mut contacts = AddressContacts::new();
        let report = HolderReport {
            interface_named: true,
            ..HolderReport::default()
        };
        contacts.note_report(NodeId("n1".into()), report.clone());
        assert_eq!(contacts.nodes().count(), 0);
        assert_eq!(contacts.last_heard(&NodeId("n1".into())), None);
        assert_eq!(contacts.reports().collect::<Vec<_>>(), vec![&report]);
        // A new term forgets who renewed, not where the nodes are.
        contacts.observe_term(2, start);
        assert_eq!(contacts.reports().count(), 1);
        // An answered renewal's report replaces it.
        contacts.record(NodeId("n1".into()), HolderReport::default(), start);
        assert_eq!(
            contacts.reports().collect::<Vec<_>>(),
            vec![&HolderReport::default()]
        );
    }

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
    fn a_node_that_keeps_failing_waits_longer_each_time() {
        let start = Instant::now();
        let mut contacts = AddressContacts::new();
        contacts.observe_term(1, start);
        let node = NodeId("n1".into());
        assert_eq!(contacts.backing_off(&node, start), None);
        contacts.record_failure(&node, "probe failed".into(), start);
        assert!(contacts.backing_off(&node, start).is_some());
        assert_eq!(contacts.backing_off(&node, start + FAILURE_BACKOFF), None);
        // A second failure in a row: twice as long.
        let again = start + FAILURE_BACKOFF;
        contacts.record_failure(&node, "probe failed".into(), again);
        let reason = contacts
            .backing_off(&node, again + FAILURE_BACKOFF)
            .unwrap();
        assert!(reason.contains("2 time(s) in a row"), "{reason}");
        assert!(reason.contains("probe failed"), "{reason}");
        assert_eq!(
            contacts.backing_off(&node, again + FAILURE_BACKOFF * 2),
            None
        );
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
