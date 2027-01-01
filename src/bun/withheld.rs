//! Nodes withheld from new job work, and why a run waits on them (#2754,
//! #2763).
//!
//! The task-array leader grants no new chunks to a node the scheduler
//! would keep new app replicas off: one that isn't ready, one whose egress
//! enforcement is degraded, one whose certificate was retired, and one the
//! cordon record holds (#2106), for any reason. [`withheld_causes`] is that
//! decision, with the cause of each; the leader's tick and the status
//! reads both call it, so what `relish batch-status` says is what the
//! leader did.
//!
//! When every node that could run a queued run is withheld, the run waits
//! without failing. [`WithheldView::waiting`] says so, naming each node and
//! its cause. Nothing about it is stored: the leader works it out when the
//! status is read (maintainer decision, 9 December 2026), so the council's
//! state and its format don't change.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use super::api::ApiState;
use super::task_array_leader::NodeView;
use crate::meat::NodeId;
use crate::meat::task_array_store::TaskArrayRecord;

/// Why a node takes no new job work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WithheldCause {
    /// Its latest readiness report says it isn't ready (`relish fault
    /// node-drain` withdraws it, as does a failing critical subsystem).
    NotReady,
    /// Its capability report says its egress enforcement is degraded.
    EgressDegraded,
    /// Its certificate was retired (`relish nodes retire`).
    Retired,
    /// An operator has cordoned it (#2106).
    CordonedByOperator,
    /// An operator is draining it (#656).
    CordonedByDrain,
    /// A rolling bun upgrade has cordoned it.
    CordonedByUpgrade,
    /// An OS rollout has cordoned it.
    CordonedByOsRollout,
    /// A node-drain fault has cordoned it (#2106).
    CordonedByFault,
}

impl fmt::Display for WithheldCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotReady => "not ready",
            Self::EgressDegraded => "egress enforcement degraded",
            Self::Retired => "retired",
            Self::CordonedByOperator => "cordoned by an operator",
            Self::CordonedByDrain => "cordoned by a drain",
            Self::CordonedByUpgrade => "cordoned by the bun upgrade",
            Self::CordonedByOsRollout => "cordoned by the OS rollout",
            Self::CordonedByFault => "cordoned by a node-drain fault",
        })
    }
}

/// The nodes whose latest reports, as the leader aggregated them, say they
/// aren't ready: a readiness report that says not ready, or a capability
/// report with degraded egress enforcement. These are the app scheduler's
/// two readiness signals (`SchedulerNodeState::ready`). A node with
/// neither report isn't listed. A node with both is `NotReady`.
pub fn unready_in(
    aggregated: &crate::reporting::aggregator::AggregatedState,
) -> BTreeMap<NodeId, WithheldCause> {
    let egress_degraded = aggregated
        .capabilities
        .iter()
        .filter(|(_, report)| report.egress_degraded)
        .map(|(node, _)| (node.clone(), WithheldCause::EgressDegraded));
    let not_ready = aggregated
        .readiness
        .iter()
        .filter(|(_, report)| !report.evidence.ready)
        .map(|(node, _)| (node.clone(), WithheldCause::NotReady));
    // Later entries win, so a node both unready and degraded is unready.
    egress_degraded.chain(not_ready).collect()
}

/// [`unready_in`] the leader's aggregated reports. Empty off the leader or
/// before any report.
pub(crate) fn unready_nodes(state: &ApiState) -> BTreeMap<NodeId, WithheldCause> {
    let Some(aggregated) = &state.aggregated_rx else {
        return BTreeMap::new();
    };
    // One borrow, released at the end of the statement.
    unready_in(&aggregated.borrow())
}

/// Which of `targets` take no new job work, and why, for the same reasons
/// the scheduler keeps new app replicas off them (#2754). `unready` holds
/// the nodes [`unready_in`] lists. A node with no report yet isn't
/// withheld: jobs don't stall while reports catch up after a leader
/// change, and a node that is really gone stops answering syncs anyway.
///
/// A node withheld for more than one reason gets the most lasting one: a
/// retirement outlasts a cordon, and a cordon explains the unreadiness of
/// the restart it causes.
pub fn withheld_causes(
    targets: &[NodeId],
    unready: &BTreeMap<NodeId, WithheldCause>,
    desired: Option<&crate::council::types::DesiredState>,
) -> BTreeMap<NodeId, WithheldCause> {
    targets
        .iter()
        .filter_map(|node| {
            let cause = desired
                .and_then(|desired| council_cause(&node.0, desired))
                .or_else(|| unready.get(node).copied())?;
            Some((node.clone(), cause))
        })
        .collect()
}

/// Why the council's desired state keeps `node` from new work, if it does.
/// A node cordoned for several reasons is named by the first, in
/// [`CordonReason`](crate::cluster::cordon::CordonReason) order.
fn council_cause(
    node: &str,
    desired: &crate::council::types::DesiredState,
) -> Option<WithheldCause> {
    use crate::cluster::cordon::CordonReason;
    if desired.security_state.crl.retired_nodes.contains_key(node) {
        return Some(WithheldCause::Retired);
    }
    let mark = desired.cordons.of_node(node).into_iter().next()?;
    Some(match mark.reason {
        CordonReason::Operator => WithheldCause::CordonedByOperator,
        CordonReason::Drain => WithheldCause::CordonedByDrain,
        CordonReason::Upgrade => WithheldCause::CordonedByUpgrade,
        CordonReason::OsRollout => WithheldCause::CordonedByOsRollout,
        CordonReason::Fault => WithheldCause::CordonedByFault,
    })
}

/// One withheld node a waiting run could otherwise use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WithheldNode {
    /// The node.
    pub node: NodeId,
    /// Why it takes no new work.
    pub cause: WithheldCause,
}

/// Most nodes a waiting run's reason names; the rest are counted.
pub const MAX_NAMED_NODES: usize = 8;

/// A queued run that waits because every node that could run it is
/// withheld.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithheldWait {
    /// Every node that could run it, each with its cause, by name.
    pub nodes: Vec<WithheldNode>,
}

impl fmt::Display for WithheldWait {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("every node that could run it is withheld from new work: ")?;
        let named: Vec<String> = self
            .nodes
            .iter()
            .take(MAX_NAMED_NODES)
            .map(|withheld| format!("{} ({})", withheld.node.0, withheld.cause))
            .collect();
        f.write_str(&named.join(", "))?;
        let rest = self.nodes.len().saturating_sub(MAX_NAMED_NODES);
        if rest > 0 {
            write!(f, " and {rest} more")?;
        }
        Ok(())
    }
}

/// What the leader knows, when a status is read, about the nodes job
/// work could go to and which of them are withheld.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WithheldView {
    /// Every node the leader syncs: itself and each live member.
    pub targets: Vec<NodeId>,
    /// The withheld ones among them, with why.
    pub causes: BTreeMap<NodeId, WithheldCause>,
}

impl WithheldView {
    /// Read the view the leader's next tick would use. Only meaningful on
    /// the leader (or a standalone node), which is where the status
    /// handlers answer.
    pub async fn read(state: &ApiState) -> Self {
        let targets: Vec<NodeId> = super::task_array_leader::sync_targets(state)
            .await
            .into_iter()
            .map(|(node, _)| node)
            .collect();
        let unready = unready_nodes(state);
        let nodes = targets.clone();
        let causes = super::task_array_leader::read_control(state, move |view| {
            withheld_causes(&nodes, &unready, view.desired)
        })
        .await
        .unwrap_or_default();
        Self { targets, causes }
    }

    /// Why `record` waits on withheld nodes, or `None` when it doesn't:
    /// it has nothing queued, it has stopped or finished, it waits on its
    /// quota (that reason stands), it was refused, or some node that could
    /// run it isn't withheld. `views` are the nodes' answers about the run:
    /// a node that refused it can't run it, withheld or not.
    pub fn waiting(&self, record: &TaskArrayRecord, views: &[NodeView]) -> Option<WithheldWait> {
        if record.state.queued().is_empty()
            || record.state.stop_reason().is_some()
            || record.terminal_at_epoch_secs.is_some()
            || record.quota_blocked.is_some()
            || record.unrunnable.is_some()
        {
            return None;
        }
        let refused: BTreeSet<&NodeId> = views
            .iter()
            .filter(|view| view.refused.is_some())
            .map(|view| &view.node)
            .collect();
        let mut nodes = Vec::new();
        for node in self.targets.iter().filter(|node| !refused.contains(node)) {
            let cause = *self.causes.get(node)?;
            nodes.push(WithheldNode {
                node: node.clone(),
                cause,
            });
        }
        if nodes.is_empty() {
            return None;
        }
        nodes.sort_by(|left, right| left.node.cmp(&right.node));
        Some(WithheldWait { nodes })
    }
}

/// Most withheld nodes a summary lists; [`WithheldWait`]'s reason counts
/// them all.
const MAX_LISTED_NODES: usize = 64;

/// Add `withheld_reason` and `withheld_nodes` to a run's summary JSON:
/// `null` and `[]` unless the run waits on withheld nodes.
pub fn attach(summary: &mut serde_json::Value, wait: Option<&WithheldWait>) {
    summary["withheld_reason"] = serde_json::json!(wait.map(ToString::to_string));
    summary["withheld_nodes"] = serde_json::json!(
        wait.map(|wait| &wait.nodes[..wait.nodes.len().min(MAX_LISTED_NODES)])
            .unwrap_or_default()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::task_array_store::TaskArrays;
    use crate::reporting::aggregator::AggregatedState;
    use crate::reporting::types::{NodeCapabilityReport, NodeReadinessReport};

    fn node(name: &str) -> NodeId {
        NodeId::new(name)
    }

    fn readiness(name: &str, ready: bool) -> (NodeId, NodeReadinessReport) {
        (
            node(name),
            NodeReadinessReport {
                node_id: node(name),
                evidence: crate::bun::readiness::NodeReadinessEvidence {
                    ready,
                    observed_at_unix_ms: 1,
                    subsystems: Vec::new(),
                },
            },
        )
    }

    fn capability(name: &str, egress_degraded: bool) -> (NodeId, NodeCapabilityReport) {
        (
            node(name),
            NodeCapabilityReport {
                node_id: node(name),
                capabilities: Default::default(),
                egress_enforcement: Vec::new(),
                egress_degraded,
                egress_affected_workloads: Vec::new(),
            },
        )
    }

    /// The app scheduler counts degraded egress enforcement as not ready,
    /// so job grants must too; a node with no report isn't listed.
    #[test]
    fn unready_nodes_are_those_reporting_not_ready_or_degraded_egress() {
        let aggregated = AggregatedState {
            readiness: std::collections::HashMap::from([
                readiness("drained", false),
                readiness("fenced", true),
                readiness("both", false),
                readiness("ready", true),
            ]),
            capabilities: std::collections::HashMap::from([
                capability("fenced", true),
                capability("both", true),
                capability("ready", false),
                capability("unreported-readiness", true),
            ]),
            ..Default::default()
        };
        assert_eq!(
            unready_in(&aggregated),
            BTreeMap::from([
                (node("both"), WithheldCause::NotReady),
                (node("drained"), WithheldCause::NotReady),
                (node("fenced"), WithheldCause::EgressDegraded),
                (node("unreported-readiness"), WithheldCause::EgressDegraded),
            ])
        );
        assert!(unready_in(&AggregatedState::default()).is_empty());
    }

    fn retirement(name: &str) -> crate::cluster::retirement::NodeRetirement {
        crate::cluster::retirement::NodeRetirement {
            node_id: name.into(),
            retired_by: "operator".into(),
            reason: "powered off".into(),
            retired_at_unix_ms: 30,
            released_placements: Default::default(),
            released_registry_writers: Default::default(),
            released_node_fault: None,
            released_endpoint_consumer: false,
            held_copies_lost: Vec::new(),
        }
    }

    /// A desired state where `retired` is retired and `rolling` is being
    /// drained by an OS rollout.
    fn desired_with_retired_and_rolling() -> crate::council::types::DesiredState {
        use crate::os::rollout::{OsNodePhase, plan};
        let mut desired = crate::council::types::DesiredState::default();
        desired
            .security_state
            .crl
            .retired_nodes
            .insert("retired".into(), retirement("retired"));
        let mut rollout = plan(
            "os-1",
            "2026.42.0",
            "https://example/os-channel.json",
            "ready",
            vec![
                ("rolling".into(), "a".into(), false, "2026.41.0".into()),
                ("ready".into(), "b".into(), true, "2026.41.0".into()),
            ],
            0,
        );
        rollout.nodes[0].phase = OsNodePhase::Draining;
        // The council writes the rollout's marks in the entry that moves it.
        desired.cordons.sync_reason(
            crate::cluster::cordon::CordonReason::OsRollout,
            &rollout.cordoned_nodes(),
            "OS rollout os-1",
        );
        desired.os_rollout = Some(rollout);
        desired
    }

    #[test]
    fn withheld_nodes_are_the_unready_the_retired_and_the_cordoned() {
        let targets: Vec<NodeId> = [
            "drained",
            "fenced",
            "retired",
            "rolling",
            "ready",
            "unreported",
        ]
        .into_iter()
        .map(node)
        .collect();
        let unready = BTreeMap::from([
            (node("drained"), WithheldCause::NotReady),
            (node("fenced"), WithheldCause::EgressDegraded),
            // Restarting for the rollout, it's unready too: the cordon
            // says more.
            (node("rolling"), WithheldCause::NotReady),
        ]);
        let desired = desired_with_retired_and_rolling();
        assert_eq!(
            withheld_causes(&targets, &unready, Some(&desired)),
            BTreeMap::from([
                (node("drained"), WithheldCause::NotReady),
                (node("fenced"), WithheldCause::EgressDegraded),
                (node("retired"), WithheldCause::Retired),
                (node("rolling"), WithheldCause::CordonedByOsRollout),
            ])
        );
        // Without the desired state (a standalone node) only readiness counts.
        assert_eq!(
            withheld_causes(&targets, &unready, None),
            unready,
            "standalone, only the reports count"
        );
    }

    #[test]
    fn a_bun_upgrade_cordon_is_named_as_the_upgrade() {
        let mut desired = crate::council::types::DesiredState::default();
        use crate::upgrade::types::{
            ClusterUpgradePhase, ClusterUpgradeState, NodeRole, NodeUpgradePhase,
            NodeUpgradeRecord, UpgradeDirection,
        };
        let record = |name: &str, phase| NodeUpgradeRecord {
            node_id: name.into(),
            address: format!("addr-{name}"),
            role: NodeRole::Worker,
            platform: None,
            from_version: None,
            phase,
            since: None,
            directive_retry: None,
        };
        let upgrade = ClusterUpgradeState {
            upgrade_id: "up-1".into(),
            target_version: "0.4.0".parse().unwrap(),
            binaries: Vec::new(),
            parallel: 1,
            direction: UpgradeDirection::Upgrade,
            phase: ClusterUpgradePhase::UpgradingWorkers,
            registry_address: String::new(),
            allow_downgrade: false,
            nodes: vec![
                record("upgrading", NodeUpgradePhase::Directed),
                record("next", NodeUpgradePhase::Pending),
            ],
        };
        desired.cordons.sync_reason(
            crate::cluster::cordon::CordonReason::Upgrade,
            &upgrade.cordoned_nodes(),
            "upgrade up-1",
        );
        desired.active_upgrade = Some(upgrade);
        let withheld = withheld_causes(
            &[node("upgrading"), node("next")],
            &BTreeMap::new(),
            Some(&desired),
        );
        assert_eq!(
            withheld,
            BTreeMap::from([(node("upgrading"), WithheldCause::CordonedByUpgrade)])
        );
    }

    /// #2106: a node an operator or a node-drain fault cordoned gets no new
    /// job work either, and the record, not the readiness, names why.
    #[test]
    fn an_operator_or_fault_cordon_withholds_the_node() {
        use crate::cluster::cordon::CordonReason;
        let mut desired = crate::council::types::DesiredState::default();
        desired
            .cordons
            .set("held", CordonReason::Operator, "alice", 1);
        desired
            .cordons
            .set("drained", CordonReason::Fault, "node-drain fault 2", 1);
        desired
            .cordons
            .set("both", CordonReason::Fault, "node-drain fault 2", 1);
        desired
            .cordons
            .set("both", CordonReason::Operator, "alice", 1);
        let unready = BTreeMap::from([(node("drained"), WithheldCause::NotReady)]);
        let targets: Vec<NodeId> = ["held", "drained", "both", "free"]
            .into_iter()
            .map(node)
            .collect();
        assert_eq!(
            withheld_causes(&targets, &unready, Some(&desired)),
            BTreeMap::from([
                (node("held"), WithheldCause::CordonedByOperator),
                (node("drained"), WithheldCause::CordonedByFault),
                (node("both"), WithheldCause::CordonedByOperator),
            ])
        );
    }

    fn template() -> crate::config::job::JobSpec {
        crate::config::job::JobSpec {
            pids: None,
            runtime: crate::config::job::JobRuntime::Process,
            image: None,
            command: None,
            schedule: None,
            run_before: Vec::new(),
            memory: None,
            cpu: None,
            env: Default::default(),
            namespace: None,
            exec: Some("/usr/bin/true".into()),
            script: None,
            firewall: None,
            egress: None,
            max_attempts: None,
            task_timeout_secs: None,
            overlap: None,
            replay_unknown: false,
            provenance: None,
        }
    }

    /// A one-task run, id 1, nothing granted yet.
    fn queued_run() -> TaskArrayRecord {
        let mut arrays = TaskArrays::default();
        arrays
            .apply(
                &crate::meat::task_array_store::TaskArrayWrite::Register {
                    name: "nightly".into(),
                    namespace: "default".into(),
                    template: Box::new(template()),
                    spec: crate::meat::task_array::TaskArraySpec::with_count(1),
                    submitted_at_epoch_secs: 1,
                },
                || 1,
            )
            .unwrap();
        arrays.get(1).unwrap().clone()
    }

    fn view(withheld: &[(&str, WithheldCause)], targets: &[&str]) -> WithheldView {
        WithheldView {
            targets: targets.iter().copied().map(node).collect(),
            causes: withheld
                .iter()
                .map(|(name, cause)| (node(name), *cause))
                .collect(),
        }
    }

    #[test]
    fn a_run_waits_on_each_withheld_cause_by_name() {
        for cause in [
            WithheldCause::NotReady,
            WithheldCause::EgressDegraded,
            WithheldCause::Retired,
            WithheldCause::CordonedByOperator,
            WithheldCause::CordonedByDrain,
            WithheldCause::CordonedByUpgrade,
            WithheldCause::CordonedByOsRollout,
            WithheldCause::CordonedByFault,
        ] {
            let wait = view(&[("node-1", cause)], &["node-1"])
                .waiting(&queued_run(), &[])
                .expect("the one node is withheld");
            assert_eq!(
                wait.to_string(),
                format!("every node that could run it is withheld from new work: node-1 ({cause})")
            );
        }
        assert_eq!(WithheldCause::NotReady.to_string(), "not ready");
        assert_eq!(
            WithheldCause::CordonedByUpgrade.to_string(),
            "cordoned by the bun upgrade"
        );
        assert_eq!(
            WithheldCause::CordonedByOsRollout.to_string(),
            "cordoned by the OS rollout"
        );
    }

    #[test]
    fn a_mix_of_causes_names_every_node_with_its_own() {
        let view = view(
            &[
                ("c", WithheldCause::CordonedByUpgrade),
                ("a", WithheldCause::NotReady),
                ("b", WithheldCause::Retired),
            ],
            &["c", "a", "b"],
        );
        let wait = view.waiting(&queued_run(), &[]).unwrap();
        assert_eq!(
            wait.to_string(),
            "every node that could run it is withheld from new work: \
             a (not ready), b (retired), c (cordoned by the bun upgrade)"
        );
        let mut summary = serde_json::json!({});
        attach(&mut summary, Some(&wait));
        assert_eq!(summary["withheld_reason"], wait.to_string());
        assert_eq!(
            summary["withheld_nodes"],
            serde_json::json!([
                {"node": "a", "cause": "not_ready"},
                {"node": "b", "cause": "retired"},
                {"node": "c", "cause": "cordoned_by_upgrade"},
            ])
        );
    }

    #[test]
    fn one_node_free_to_take_work_means_no_wait() {
        let view = view(&[("a", WithheldCause::NotReady)], &["a", "b"]);
        assert_eq!(view.waiting(&queued_run(), &[]), None);
        let mut summary = serde_json::json!({});
        attach(&mut summary, None);
        assert_eq!(summary["withheld_reason"], serde_json::Value::Null);
        assert_eq!(summary["withheld_nodes"], serde_json::json!([]));
    }

    /// A node that refused the run can't run it whether or not it's
    /// withheld, so the wait is on the others.
    #[test]
    fn a_node_that_refused_the_run_is_not_one_it_waits_on() {
        let view = view(&[("a", WithheldCause::NotReady)], &["a", "b"]);
        let refused = NodeView {
            node: node("b"),
            slots: 0,
            refused: Some("host arrays need mount_isolation off".into()),
            counters: Default::default(),
        };
        let wait = view.waiting(&queued_run(), &[refused]).unwrap();
        assert_eq!(
            wait.nodes,
            vec![WithheldNode {
                node: node("a"),
                cause: WithheldCause::NotReady
            }]
        );
    }

    #[test]
    fn a_run_waiting_on_its_quota_keeps_its_quota_reason() {
        let view = view(&[("a", WithheldCause::NotReady)], &["a"]);
        let mut run = queued_run();
        run.quota_blocked = Some(crate::meat::quota::QuotaError::MaxAppsExceeded {
            namespace: "default".into(),
            current: 1,
            limit: 1,
        });
        assert_eq!(view.waiting(&run, &[]), None);
    }

    #[test]
    fn a_run_with_nothing_queued_or_already_refused_does_not_wait() {
        let view = view(&[("a", WithheldCause::NotReady)], &["a"]);
        let mut refused = queued_run();
        refused.unrunnable = Some("no node can run it".into());
        assert_eq!(view.waiting(&refused, &[]), None);
        let mut finished = queued_run();
        finished.terminal_at_epoch_secs = Some(9);
        assert_eq!(view.waiting(&finished, &[]), None);
        // No targets at all is no node to wait on.
        assert_eq!(WithheldView::default().waiting(&queued_run(), &[]), None);
    }

    #[test]
    fn a_long_list_names_the_first_nodes_and_counts_the_rest() {
        let names: Vec<String> = (0..10).map(|n| format!("n{n:02}")).collect();
        let targets: Vec<&str> = names.iter().map(String::as_str).collect();
        let withheld: Vec<(&str, WithheldCause)> = targets
            .iter()
            .map(|name| (*name, WithheldCause::NotReady))
            .collect();
        let wait = view(&withheld, &targets)
            .waiting(&queued_run(), &[])
            .unwrap();
        let reason = wait.to_string();
        assert!(reason.contains("n07 (not ready)"), "{reason}");
        assert!(!reason.contains("n08"), "{reason}");
        assert!(reason.ends_with(" and 2 more"), "{reason}");
        assert_eq!(wait.nodes.len(), 10);
    }
}
