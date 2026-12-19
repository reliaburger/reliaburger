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
//! one mark per [`CordonReason`], with who set it. The node is cordoned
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

/// Why a node is cordoned. A node can hold several at once.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CordonReason {
    /// A person or an agent cordoned it (`relish cordon`, #656).
    Operator,
    /// An operator is draining it (`relish drain`, #656): what it runs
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
    /// just keeps new work off it. A drain does, and so does the OS
    /// rollout: the node is about to reboot, and the rollout waits for the
    /// scheduler to move what it can. A bun upgrade keeps its workloads
    /// running across the `exec` (chapter 14), so it doesn't.
    pub fn moves_work(self) -> bool {
        match self {
            CordonReason::Drain | CordonReason::OsRollout => true,
            CordonReason::Operator | CordonReason::Upgrade | CordonReason::Fault => false,
        }
    }

    /// Whether `RaftRequest::Cordon` and `Uncordon` may set or clear this
    /// reason. The others follow their subsystem's own state, which writes
    /// them in the same entry: an operator clearing an upgrade's mark would
    /// see it come back on the upgrade's next step. A drain's mark follows
    /// its drain record (`RaftRequest::DrainStart` and `DrainEnd`), which
    /// carries its timeout and what it forced.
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

/// One reason's mark on a node: who set it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CordonMark {
    /// Who set it: the operator's principal, or the run that holds the node
    /// (`upgrade up-1`, `OS rollout os-3`, `node-drain fault 7`).
    pub set_by: String,
}

/// One reason a node is cordoned, with who set it: what readers show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NodeCordon {
    /// Why.
    pub reason: CordonReason,
    /// Who set it.
    pub set_by: String,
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
    /// Mark `node` cordoned for `reason`, by `set_by`. Setting a reason the
    /// node already holds replaces who set it. Returns whether anything
    /// changed.
    pub fn set(&mut self, node: &str, reason: CordonReason, set_by: &str) -> bool {
        let mark = CordonMark {
            set_by: set_by.to_string(),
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

    /// Make `holders` exactly the nodes cordoned for `reason`, each set by
    /// `set_by`: set it on each holder and clear it from every other node.
    /// This is how a subsystem whose state decides which nodes it holds
    /// (the upgrade, the OS rollout, the fault) writes its marks.
    pub fn sync_reason(&mut self, reason: CordonReason, holders: &BTreeSet<String>, set_by: &str) {
        let released: Vec<String> = self
            .nodes
            .iter()
            .filter(|(node, marks)| marks.contains_key(&reason) && !holders.contains(*node))
            .map(|(node, _)| node.clone())
            .collect();
        for node in released {
            self.clear(&node, reason);
        }
        for node in holders {
            self.set(node, reason, set_by);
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

    /// What changed from `before` to `self`: each mark set (or whose setter
    /// changed) and each mark cleared, by node and then reason.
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

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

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
        assert!(cordons.set("n1", CordonReason::Operator, "alice"));
        assert!(cordons.is_cordoned("n1"));
        assert!(!cordons.is_cordoned("n2"));
        assert_eq!(
            cordons.of_node("n1"),
            vec![NodeCordon {
                reason: CordonReason::Operator,
                set_by: "alice".into(),
            }]
        );
    }

    #[test]
    fn setting_the_same_mark_again_changes_nothing_and_a_new_setter_replaces_it() {
        let mut cordons = Cordons::default();
        cordons.set("n1", CordonReason::Operator, "alice");
        assert!(!cordons.set("n1", CordonReason::Operator, "alice"));
        assert!(cordons.set("n1", CordonReason::Operator, "bob"));
        assert_eq!(cordons.of_node("n1")[0].set_by, "bob");
    }

    #[test]
    fn two_reasons_with_one_cleared_leave_the_node_cordoned() {
        let mut cordons = Cordons::default();
        cordons.set("n1", CordonReason::Operator, "alice");
        cordons.set("n1", CordonReason::OsRollout, "OS rollout os-1");
        assert!(cordons.clear("n1", CordonReason::Operator));
        assert!(cordons.is_cordoned("n1"), "the OS rollout still holds it");
        assert_eq!(
            cordons.of_node("n1"),
            vec![NodeCordon {
                reason: CordonReason::OsRollout,
                set_by: "OS rollout os-1".into(),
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
        cordons.set("n1", CordonReason::Upgrade, "upgrade up-1");
        assert!(!cordons.clear("n1", CordonReason::Operator));
        assert!(cordons.holds("n1", CordonReason::Upgrade));
    }

    #[test]
    fn only_a_drain_and_the_os_rollout_move_work() {
        let moving: Vec<CordonReason> = CordonReason::ALL
            .into_iter()
            .filter(|reason| reason.moves_work())
            .collect();
        assert_eq!(moving, vec![CordonReason::Drain, CordonReason::OsRollout]);
        let mut cordons = Cordons::default();
        cordons.set("n1", CordonReason::Upgrade, "upgrade up-1");
        assert!(!cordons.moves_work("n1"), "a bun upgrade doesn't drain");
        cordons.set("n1", CordonReason::OsRollout, "OS rollout os-1");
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

    #[test]
    fn syncing_a_reason_moves_it_to_exactly_its_holders_and_leaves_the_others() {
        let mut cordons = Cordons::default();
        cordons.set("n1", CordonReason::Operator, "alice");
        cordons.sync_reason(
            CordonReason::Upgrade,
            &BTreeSet::from(["n1".to_string(), "n2".to_string()]),
            "upgrade up-1",
        );
        assert!(cordons.holds("n1", CordonReason::Upgrade));
        assert!(cordons.holds("n2", CordonReason::Upgrade));

        // The upgrade moves on to n3: n2 is released, n1 keeps its operator
        // mark.
        cordons.sync_reason(
            CordonReason::Upgrade,
            &BTreeSet::from(["n3".to_string()]),
            "upgrade up-1",
        );
        assert_eq!(
            cordons.holding(CordonReason::Upgrade).collect::<Vec<_>>(),
            vec!["n3"]
        );
        assert!(!cordons.is_cordoned("n2"));
        assert!(cordons.holds("n1", CordonReason::Operator));

        cordons.sync_reason(CordonReason::Upgrade, &BTreeSet::new(), "upgrade up-1");
        assert_eq!(cordons.nodes().collect::<Vec<_>>(), vec!["n1"]);
    }

    #[test]
    fn the_record_serialises_reasons_by_name() {
        let mut cordons = Cordons::default();
        cordons.set("n1", CordonReason::OsRollout, "OS rollout os-1");
        cordons.set("n1", CordonReason::Operator, "alice");
        let json = serde_json::to_value(&cordons).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"n1": {
                "operator": {"set_by": "alice"},
                "os_rollout": {"set_by": "OS rollout os-1"},
            }})
        );
        let back: Cordons = serde_json::from_value(json).unwrap();
        assert_eq!(back, cordons);
    }

    #[test]
    fn changes_name_each_mark_set_and_cleared() {
        let mut before = Cordons::default();
        before.set("n1", CordonReason::Operator, "alice");
        before.set("n1", CordonReason::Fault, "node-drain fault 1");
        let mut after = before.clone();
        after.clear("n1", CordonReason::Fault);
        after.set("n2", CordonReason::Upgrade, "upgrade up-1");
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
                cordons.set("n1", *reason, "someone");
            }
            // Another node's marks never matter to n1.
            for reason in &others {
                cordons.set("n2", *reason, "someone");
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
                cordons.set("n1", *reason, "someone");
            }
            for (cleared, reason) in order.iter().enumerate() {
                prop_assert!(cordons.is_cordoned("n1"));
                cordons.clear("n1", *reason);
                prop_assert_eq!(cordons.is_cordoned("n1"), cleared + 1 < order.len());
            }
        }
    }
}
