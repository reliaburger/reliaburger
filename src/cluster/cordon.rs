//! One cordon record per node (#2106).
//!
//! A cordoned node takes no new work: no new app replica, no new job grant.
//! Before this record there were three cordons and none was the operator's.
//! The bun upgrade and the OS rollout each derived theirs from their own
//! state, and Smoker's `node-drain` fault withdrew the node's readiness on
//! the node itself. Every reader had to ask each of them, and the ones that
//! forgot (`relish status` before #2119, job grants before #2754) showed a
//! cordoned node as an ordinary one.
//!
//! Now the council holds one [`Cordons`] record. Each node in it carries
//! one mark per [`CordonReason`], with who set it and when. The node is cordoned
//! while any mark remains, so clearing one reason never uncordons a node
//! another reason still holds. The bun upgrade, the OS rollout and the
//! node-drain fault write their marks in the same Raft entry that moves
//! their own state, and so does a drain (#656, `RaftRequest::DrainStart`);
//! an operator's mark is written directly with `RaftRequest::Cordon`. The scheduler, job grants,
//! `relish status`, `relish nodes`, `wtf`, the dashboard and the timeline
//! read only this record.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The longest `set_by` a direct cordon write may carry, in bytes. It names
/// a principal; anything longer is refused rather than stored in every
/// replica's state.
pub const MAX_SET_BY_BYTES: usize = 256;

/// The most nodes a direct cordon write may hold in the record. The council
/// can't see gossip membership when it applies an entry, so this bound, with
/// the node-name check, is what stops the record growing for nodes that
/// aren't there. Reaching it refuses a new node and never evicts one; the
/// same bound as the endpoint consumers, one entry per node.
pub const MAX_CORDONED_NODES: usize = crate::onion::catalog::MAX_ENDPOINT_CONSUMERS;

/// Why a node is cordoned. A node can hold several at once.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CordonReason {
    // #656.
    /// A person or an agent cordoned it (`relish cordon`).
    Operator,
    // #656.
    /// An operator is draining it (`relish drain`): what it runs
    /// moves elsewhere, or is named if it can't.
    Drain,
    /// A rolling bun upgrade is swapping its binary (`relish upgrade`).
    Upgrade,
    /// An OS rollout is draining or updating it (`relish os upgrade`).
    OsRollout,
    /// Smoker's `node-drain` fault holds it (`relish fault node-drain`).
    Fault,
}

impl CordonReason {
    /// Every reason, in the order readers list them.
    pub const ALL: [CordonReason; 5] = [
        CordonReason::Operator,
        CordonReason::Drain,
        CordonReason::Upgrade,
        CordonReason::OsRollout,
        CordonReason::Fault,
    ];

    /// Whether this reason also moves the work the node already runs, not
    /// just keeps new work off it. A drain does: that's its point. The OS
    /// rollout does too: the node is about to reboot, and the rollout waits
    /// for the scheduler to move what it can. So does the node-drain fault,
    /// which withdraws the node's readiness, and the leader moves the
    /// replicas of a node that isn't ready; that's the experiment. An
    /// operator's cordon and a bun upgrade's don't: a bun upgrade keeps its
    /// workloads running across the `exec` (chapter 14).
    pub fn moves_work(self) -> bool {
        match self {
            CordonReason::Drain | CordonReason::OsRollout | CordonReason::Fault => true,
            CordonReason::Operator | CordonReason::Upgrade => false,
        }
    }

    /// Whether `RaftRequest::Cordon` and `Uncordon` may set or clear this
    /// reason. The others follow their subsystem's own state, which writes
    /// them in the same entry: an operator clearing an upgrade's mark would
    /// see it come back on the upgrade's next step. A drain's mark follows
    /// its drain record, which carries its timeout and what it forced:
    /// `RaftRequest::DrainStart` sets both, and an `Uncordon` of the
    /// operator's reason clears both.
    pub fn set_directly(self) -> bool {
        match self {
            CordonReason::Operator => true,
            CordonReason::Drain
            | CordonReason::Upgrade
            | CordonReason::OsRollout
            | CordonReason::Fault => false,
        }
    }

    /// What set it, in words, and the command that says more.
    pub fn describe(self) -> (&'static str, &'static str) {
        match self {
            CordonReason::Operator => ("an operator", "relish nodes"),
            CordonReason::Drain => ("a drain", "relish drain status"),
            CordonReason::Upgrade => ("the bun upgrade", "relish upgrade status"),
            CordonReason::OsRollout => ("the OS rollout", "relish os status"),
            CordonReason::Fault => ("a node-drain fault", "relish fault list"),
        }
    }
}

impl fmt::Display for CordonReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            CordonReason::Operator => "operator",
            CordonReason::Drain => "drain",
            CordonReason::Upgrade => "upgrade",
            CordonReason::OsRollout => "os_rollout",
            CordonReason::Fault => "fault",
        })
    }
}

/// One reason's mark on a node: who set it, and when.
///
/// A node holds at most one mark per reason, so it holds one operator mark
/// however many operators cordon it. The last to cordon it replaces who set
/// it and when, and any operator's uncordon clears it. #656's `relish
/// cordon` and `uncordon` keep that model: a cordon says "this node takes no
/// new work", not "until I say so".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CordonMark {
    /// Who set it: the name of the operator's token, as the audit trail
    /// prints it ([`operator_setter`]), or the run that holds the node
    /// (`upgrade up-1`, `OS rollout os-3`, `node-drain fault 7`).
    pub set_by: String,
    // #3206.
    /// When, in Unix milliseconds. It comes from the Raft entry that set the
    /// mark, never from the applying replica's clock, so every replica
    /// stores the same value: the operator's write carries it, the upgrade
    /// and the OS rollout use the time their run moved the node into the
    /// phase that holds it, the fault the time its grant started, and a
    /// drain its start. A drain started again by whoever started it keeps
    /// the mark, so this stays the start of the first.
    pub set_at_unix_ms: u64,
}

/// One reason a node is cordoned, with who set it and when: what readers
/// show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NodeCordon {
    /// Why.
    pub reason: CordonReason,
    /// Who set it.
    pub set_by: String,
    /// When, in Unix milliseconds.
    pub set_at_unix_ms: u64,
}

/// One change to the record, for the timeline: a reason set on a node or
/// cleared from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CordonChange {
    /// The node.
    pub node: String,
    /// The reason that was set or cleared.
    pub reason: CordonReason,
    /// Who set it (for a clear, who had set it).
    pub set_by: String,
    /// Set, or cleared.
    pub set: bool,
    /// Whether the node is cordoned after the change, for any reason.
    pub still_cordoned: bool,
}

/// The cluster's cordon record: for each cordoned node, every reason it's
/// cordoned for. A node with no reason left isn't in it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Cordons {
    nodes: BTreeMap<String, BTreeMap<CordonReason, CordonMark>>,
}

impl Cordons {
    /// Mark `node` cordoned for `reason`, by `set_by` at `set_at_unix_ms`.
    /// Setting a reason the node already holds replaces who set it and when:
    /// the last setter wins. Returns whether anything changed.
    pub fn set(
        &mut self,
        node: &str,
        reason: CordonReason,
        set_by: &str,
        set_at_unix_ms: u64,
    ) -> bool {
        let mark = CordonMark {
            set_by: set_by.to_string(),
            set_at_unix_ms,
        };
        let marks = self.nodes.entry(node.to_string()).or_default();
        marks.insert(reason, mark.clone()) != Some(mark)
    }

    /// Clear `reason` from `node`. The node stays cordoned while it holds
    /// any other reason. Returns whether anything changed.
    pub fn clear(&mut self, node: &str, reason: CordonReason) -> bool {
        let Some(marks) = self.nodes.get_mut(node) else {
            return false;
        };
        let removed = marks.remove(&reason).is_some();
        if marks.is_empty() {
            self.nodes.remove(node);
        }
        removed
    }

    /// Clear every reason from `node`. Returns whether it was cordoned.
    pub fn clear_node(&mut self, node: &str) -> bool {
        self.nodes.remove(node).is_some()
    }

    /// Make `holders` exactly the nodes cordoned for `reason`, each set by
    /// `set_by` at the time `holders` gives it: set it on each holder and
    /// clear it from every other node. A holder that already carries the
    /// mark from the same setter keeps it, time included, so the mark says
    /// when the run first held the node, not when it last moved. This is how
    /// a subsystem whose state decides which nodes it holds (the upgrade,
    /// the OS rollout, the fault) writes its marks.
    pub fn sync_reason(
        &mut self,
        reason: CordonReason,
        holders: &BTreeMap<String, u64>,
        set_by: &str,
    ) {
        let released: Vec<String> = self
            .nodes
            .iter()
            .filter(|(node, marks)| marks.contains_key(&reason) && !holders.contains_key(*node))
            .map(|(node, _)| node.clone())
            .collect();
        for node in released {
            self.clear(&node, reason);
        }
        for (node, set_at_unix_ms) in holders {
            let held = self
                .nodes
                .get(node)
                .and_then(|marks| marks.get(&reason))
                .is_some_and(|mark| mark.set_by == set_by);
            if !held {
                self.set(node, reason, set_by, *set_at_unix_ms);
            }
        }
    }

    /// Whether `node` is cordoned, for any reason.
    pub fn is_cordoned(&self, node: &str) -> bool {
        self.nodes.contains_key(node)
    }

    /// Whether `node` holds `reason`.
    pub fn holds(&self, node: &str, reason: CordonReason) -> bool {
        self.nodes
            .get(node)
            .is_some_and(|marks| marks.contains_key(&reason))
    }

    /// Whether any reason `node` holds also moves the work it runs (see
    /// [`CordonReason::moves_work`]).
    pub fn moves_work(&self, node: &str) -> bool {
        self.nodes
            .get(node)
            .is_some_and(|marks| marks.keys().any(|reason| reason.moves_work()))
    }

    /// Every reason `node` is cordoned for, in [`CordonReason`] order, with
    /// who set each. Empty when it isn't cordoned.
    pub fn of_node(&self, node: &str) -> Vec<NodeCordon> {
        self.nodes
            .get(node)
            .into_iter()
            .flatten()
            .map(|(reason, mark)| NodeCordon {
                reason: *reason,
                set_by: mark.set_by.clone(),
                set_at_unix_ms: mark.set_at_unix_ms,
            })
            .collect()
    }

    /// The cordoned nodes, by name.
    pub fn nodes(&self) -> impl Iterator<Item = &str> {
        self.nodes.keys().map(String::as_str)
    }

    /// The nodes that hold `reason`.
    pub fn holding(&self, reason: CordonReason) -> impl Iterator<Item = &str> {
        self.nodes
            .iter()
            .filter(move |(_, marks)| marks.contains_key(&reason))
            .map(|(node, _)| node.as_str())
    }

    /// How many nodes are cordoned.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Whether no node is cordoned.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// What changed from `before` to `self`: each mark set (or set again,
    /// by another setter or at another time) and each mark cleared, by node
    /// and then reason.
    pub fn changes_since(&self, before: &Cordons) -> Vec<CordonChange> {
        let nodes: BTreeSet<&String> = self.nodes.keys().chain(before.nodes.keys()).collect();
        let empty = BTreeMap::new();
        let mut changes = Vec::new();
        for node in nodes {
            let now = self.nodes.get(node).unwrap_or(&empty);
            let then = before.nodes.get(node).unwrap_or(&empty);
            for reason in CordonReason::ALL {
                match (then.get(&reason), now.get(&reason)) {
                    (old, Some(mark)) if old != Some(mark) => changes.push(CordonChange {
                        node: node.clone(),
                        reason,
                        set_by: mark.set_by.clone(),
                        set: true,
                        still_cordoned: true,
                    }),
                    (Some(mark), None) => changes.push(CordonChange {
                        node: node.clone(),
                        reason,
                        set_by: mark.set_by.clone(),
                        set: false,
                        still_cordoned: !now.is_empty(),
                    }),
                    _ => {}
                }
            }
        }
        changes
    }
}

/// Who an upgrade's marks are set by.
pub fn upgrade_setter(upgrade_id: &str) -> String {
    format!("upgrade {upgrade_id}")
}

/// Who an OS rollout's marks are set by.
pub fn os_rollout_setter(rollout_id: &str) -> String {
    format!("OS rollout {rollout_id}")
}

/// Who a node-drain fault's mark is set by.
pub fn fault_setter(sequence: u64) -> String {
    format!("node-drain fault {sequence}")
}

/// Who an operator's cordon or drain is set by: the name the audit trail
/// prints for the caller, which is `token_name` in the request's
/// authentication (a token's name, `workload:<namespace>/<app>` for a
/// workload identity, the service or console principal's name).
///
/// It's a name people read, in `relish nodes`, `relish drain status` and
/// the timeline, so it isn't the principal id: `token:<sha256>` is no use
/// to a reader, and the timeline's secret redactor takes it for a
/// credential and prints `token:[redacted]`. The audit record of the
/// request holds the id beside the same name.
///
/// A token's name is whatever its creator typed, and the council refuses a
/// `set_by` with a control character or over [`MAX_SET_BY_BYTES`]. So this
/// drops control characters and cuts a long name at a character boundary,
/// rather than have a cordon refused for how a token was named. A name
/// with nothing left is `unnamed`.
pub fn operator_setter(token_name: &str) -> String {
    let mut name: String = token_name
        .chars()
        .filter(|character| !character.is_control())
        .collect();
    let mut end = name.len().min(MAX_SET_BY_BYTES);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name.truncate(end);
    if name.trim().is_empty() {
        return "unnamed".to_string();
    }
    name
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn an_operators_setter_is_the_token_name_made_safe_to_print() {
        assert_eq!(operator_setter("alice"), "alice");
        assert_eq!(
            operator_setter("workload:ci/deployer"),
            "workload:ci/deployer"
        );
        // A control character could rewrite the reader's terminal.
        assert_eq!(operator_setter("al\u{1b}[2Jice\n"), "al[2Jice");
        assert_eq!(operator_setter("\n\t"), "unnamed");
        assert_eq!(operator_setter(""), "unnamed");
        // Cut at a character boundary, within what the council accepts.
        let long = operator_setter(&"é".repeat(MAX_SET_BY_BYTES));
        assert_eq!(long.len(), MAX_SET_BY_BYTES);
        assert!(long.chars().all(|character| character == 'é'));
    }

    #[test]
    fn a_node_with_no_mark_is_not_cordoned() {
        let cordons = Cordons::default();
        assert!(!cordons.is_cordoned("n1"));
        assert!(cordons.of_node("n1").is_empty());
        assert!(cordons.is_empty());
    }

    #[test]
    fn a_mark_cordons_the_node_and_says_who_set_it() {
        let mut cordons = Cordons::default();
        assert!(cordons.set("n1", CordonReason::Operator, "alice", 1));
        assert!(cordons.is_cordoned("n1"));
        assert!(!cordons.is_cordoned("n2"));
        assert_eq!(
            cordons.of_node("n1"),
            vec![NodeCordon {
                reason: CordonReason::Operator,
                set_by: "alice".into(),
                set_at_unix_ms: 1,
            }]
        );
    }

    #[test]
    fn setting_the_same_mark_again_changes_nothing_and_the_last_setter_wins() {
        let mut cordons = Cordons::default();
        cordons.set("n1", CordonReason::Operator, "alice", 10);
        assert!(!cordons.set("n1", CordonReason::Operator, "alice", 10));
        // One operator mark per node: bob's cordon replaces alice's, who
        // and when, rather than adding a second.
        assert!(cordons.set("n1", CordonReason::Operator, "bob", 20));
        assert_eq!(
            cordons.of_node("n1"),
            vec![NodeCordon {
                reason: CordonReason::Operator,
                set_by: "bob".into(),
                set_at_unix_ms: 20,
            }]
        );
        // And either operator's uncordon clears it.
        assert!(cordons.clear("n1", CordonReason::Operator));
        assert!(!cordons.is_cordoned("n1"));
    }

    #[test]
    fn clearing_a_node_drops_every_reason_it_holds() {
        let mut cordons = Cordons::default();
        cordons.set("n1", CordonReason::Operator, "alice", 1);
        cordons.set("n1", CordonReason::Upgrade, "upgrade up-1", 2);
        cordons.set("n2", CordonReason::Operator, "alice", 3);
        assert!(cordons.clear_node("n1"));
        assert!(!cordons.is_cordoned("n1"));
        assert!(cordons.is_cordoned("n2"));
        assert!(!cordons.clear_node("n1"));
    }

    #[test]
    fn two_reasons_with_one_cleared_leave_the_node_cordoned() {
        let mut cordons = Cordons::default();
        cordons.set("n1", CordonReason::Operator, "alice", 1);
        cordons.set("n1", CordonReason::OsRollout, "OS rollout os-1", 1);
        assert!(cordons.clear("n1", CordonReason::Operator));
        assert!(cordons.is_cordoned("n1"), "the OS rollout still holds it");
        assert_eq!(
            cordons.of_node("n1"),
            vec![NodeCordon {
                reason: CordonReason::OsRollout,
                set_by: "OS rollout os-1".into(),
                set_at_unix_ms: 1,
            }]
        );
        assert!(cordons.clear("n1", CordonReason::OsRollout));
        assert!(!cordons.is_cordoned("n1"));
        assert!(cordons.is_empty(), "a node with no reason left is dropped");
    }

    #[test]
    fn clearing_a_reason_the_node_does_not_hold_changes_nothing() {
        let mut cordons = Cordons::default();
        assert!(!cordons.clear("n1", CordonReason::Operator));
        cordons.set("n1", CordonReason::Upgrade, "upgrade up-1", 1);
        assert!(!cordons.clear("n1", CordonReason::Operator));
        assert!(cordons.holds("n1", CordonReason::Upgrade));
    }

    #[test]
    fn a_drain_the_os_rollout_and_the_node_drain_fault_move_work() {
        let moving: Vec<CordonReason> = CordonReason::ALL
            .into_iter()
            .filter(|reason| reason.moves_work())
            .collect();
        assert_eq!(
            moving,
            vec![
                CordonReason::Drain,
                CordonReason::OsRollout,
                CordonReason::Fault
            ]
        );
        let mut cordons = Cordons::default();
        cordons.set("n1", CordonReason::Upgrade, "upgrade up-1", 1);
        assert!(!cordons.moves_work("n1"), "a bun upgrade doesn't drain");
        cordons.set("n1", CordonReason::OsRollout, "OS rollout os-1", 1);
        assert!(cordons.moves_work("n1"));
    }

    #[test]
    fn only_an_operator_cordon_is_set_directly() {
        let direct: Vec<CordonReason> = CordonReason::ALL
            .into_iter()
            .filter(|reason| reason.set_directly())
            .collect();
        assert_eq!(direct, vec![CordonReason::Operator]);
    }

    fn holders(nodes: &[(&str, u64)]) -> BTreeMap<String, u64> {
        nodes
            .iter()
            .map(|(node, at)| ((*node).to_string(), *at))
            .collect()
    }

    #[test]
    fn syncing_a_reason_moves_it_to_exactly_its_holders_and_leaves_the_others() {
        let mut cordons = Cordons::default();
        cordons.set("n1", CordonReason::Operator, "alice", 1);
        cordons.sync_reason(
            CordonReason::Upgrade,
            &holders(&[("n1", 10), ("n2", 10)]),
            "upgrade up-1",
        );
        assert!(cordons.holds("n1", CordonReason::Upgrade));
        assert!(cordons.holds("n2", CordonReason::Upgrade));

        // The upgrade moves on to n3: n2 is released, n1 keeps its operator
        // mark.
        cordons.sync_reason(
            CordonReason::Upgrade,
            &holders(&[("n3", 30)]),
            "upgrade up-1",
        );
        assert_eq!(
            cordons.holding(CordonReason::Upgrade).collect::<Vec<_>>(),
            vec!["n3"]
        );
        assert!(!cordons.is_cordoned("n2"));
        assert!(cordons.holds("n1", CordonReason::Operator));

        cordons.sync_reason(CordonReason::Upgrade, &BTreeMap::new(), "upgrade up-1");
        assert_eq!(cordons.nodes().collect::<Vec<_>>(), vec!["n1"]);
    }

    #[test]
    fn a_synced_mark_keeps_when_its_run_first_held_the_node() {
        let mut cordons = Cordons::default();
        cordons.sync_reason(
            CordonReason::Upgrade,
            &holders(&[("n1", 10)]),
            "upgrade up-1",
        );
        // The node moves from Directed to Verifying, a later phase time.
        cordons.sync_reason(
            CordonReason::Upgrade,
            &holders(&[("n1", 40)]),
            "upgrade up-1",
        );
        assert_eq!(cordons.of_node("n1")[0].set_at_unix_ms, 10);
        // Another run takes the node over: its mark is new.
        cordons.sync_reason(
            CordonReason::Upgrade,
            &holders(&[("n1", 50)]),
            "upgrade up-2",
        );
        assert_eq!(cordons.of_node("n1")[0].set_by, "upgrade up-2");
        assert_eq!(cordons.of_node("n1")[0].set_at_unix_ms, 50);
    }

    #[test]
    fn the_record_serialises_reasons_by_name() {
        let mut cordons = Cordons::default();
        cordons.set("n1", CordonReason::OsRollout, "OS rollout os-1", 1);
        cordons.set("n1", CordonReason::Operator, "alice", 2);
        let json = serde_json::to_value(&cordons).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"n1": {
                "operator": {"set_by": "alice", "set_at_unix_ms": 2},
                "os_rollout": {"set_by": "OS rollout os-1", "set_at_unix_ms": 1},
            }})
        );
        let back: Cordons = serde_json::from_value(json).unwrap();
        assert_eq!(back, cordons);
    }

    #[test]
    fn changes_name_each_mark_set_and_cleared() {
        let mut before = Cordons::default();
        before.set("n1", CordonReason::Operator, "alice", 1);
        before.set("n1", CordonReason::Fault, "node-drain fault 1", 1);
        let mut after = before.clone();
        after.clear("n1", CordonReason::Fault);
        after.set("n2", CordonReason::Upgrade, "upgrade up-1", 1);
        assert_eq!(
            after.changes_since(&before),
            vec![
                CordonChange {
                    node: "n1".into(),
                    reason: CordonReason::Fault,
                    set_by: "node-drain fault 1".into(),
                    set: false,
                    still_cordoned: true,
                },
                CordonChange {
                    node: "n2".into(),
                    reason: CordonReason::Upgrade,
                    set_by: "upgrade up-1".into(),
                    set: true,
                    still_cordoned: true,
                },
            ]
        );
        assert!(after.changes_since(&after).is_empty());
        let cleared = Cordons::default().changes_since(&after);
        assert!(cleared.iter().all(|change| !change.set));
        assert!(
            cleared
                .iter()
                .any(|change| change.node == "n1" && !change.still_cordoned)
        );
    }

    fn reason() -> impl Strategy<Value = CordonReason> {
        prop::sample::select(CordonReason::ALL.to_vec())
    }

    proptest! {
        /// Any set of reasons, any one of them cleared: the node stays
        /// cordoned while a reason remains, and only then is it free.
        #[test]
        fn a_node_stays_cordoned_while_any_reason_remains(
            reasons in prop::collection::btree_set(reason(), 1..=5),
            pick in any::<prop::sample::Index>(),
            others in prop::collection::btree_set(reason(), 0..=5),
        ) {
            let mut cordons = Cordons::default();
            for reason in &reasons {
                cordons.set("n1", *reason, "someone", 1);
            }
            // Another node's marks never matter to n1.
            for reason in &others {
                cordons.set("n2", *reason, "someone", 1);
            }
            let reasons: Vec<CordonReason> = reasons.into_iter().collect();
            let cleared = reasons[pick.index(reasons.len())];
            prop_assert!(cordons.clear("n1", cleared));
            let remaining: Vec<CordonReason> =
                reasons.iter().copied().filter(|reason| *reason != cleared).collect();
            prop_assert_eq!(cordons.is_cordoned("n1"), !remaining.is_empty());
            prop_assert_eq!(
                cordons.of_node("n1").into_iter().map(|cordon| cordon.reason).collect::<Vec<_>>(),
                remaining
            );
            prop_assert_eq!(cordons.is_cordoned("n2"), !others.is_empty());
        }

        /// Clearing reasons one by one in any order uncordons the node only
        /// with the last.
        #[test]
        fn only_the_last_clear_uncordons(
            order in Just(CordonReason::ALL.to_vec()).prop_shuffle(),
        ) {
            let mut cordons = Cordons::default();
            for reason in &order {
                cordons.set("n1", *reason, "someone", 1);
            }
            for (cleared, reason) in order.iter().enumerate() {
                prop_assert!(cordons.is_cordoned("n1"));
                cordons.clear("n1", *reason);
                prop_assert_eq!(cordons.is_cordoned("n1"), cleared + 1 < order.len());
            }
        }
    }
}
