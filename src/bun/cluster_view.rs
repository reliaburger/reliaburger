//! Cluster-wide views assembled from every node's local answer.
//!
//! Deploy history, events and jobs live on the node that produced them. The
//! node a client talks to asks every live member for its share (with
//! `local=true`, so a peer answers for itself and never fans out again),
//! tags each row with the node it came from, and turns every member that
//! didn't answer into a warning. The shapes here are what those endpoints
//! return; the merging is kept free of I/O so it can be tested on its own.

use serde::{Deserialize, Serialize};

use super::agent::JobStatus;
use super::events::ClusterEvent;
use crate::meat::deploy_types::DeployHistoryEntry;

/// One row of a cluster-wide view, with the node that holds it.
///
/// `flatten` writes the row's own fields next to `node`, so a client that
/// only knew the single-node shape still finds `image` or `state` where it
/// expects them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeTagged<T> {
    /// The node that recorded or runs this row.
    pub node: String,
    /// The row itself.
    #[serde(flatten)]
    pub row: T,
}

/// `GET /v1/deploys/history/{app}`: every node's record of the app's deploys.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterDeployHistory {
    /// The app asked about.
    pub app: String,
    /// Its namespace.
    pub namespace: String,
    /// Oldest first; one entry per node that rolled the deploy out.
    pub history: Vec<NodeTagged<DeployHistoryEntry>>,
    /// One line per member whose share is missing.
    #[serde(default)]
    pub warnings: Vec<String>,
    /// The strictest `[security] spec_redaction` among the nodes that
    /// answered (#2857). A node collecting history redacts every entry's
    /// spec with it, so one node in strict mode hides plain config in the
    /// whole answer.
    #[serde(default)]
    pub spec_redaction: crate::config::node::SpecRedaction,
    /// The app's cluster-wide rollouts from the council (#1776) that
    /// ended, oldest first, as summaries (#3077). Empty on a node without a
    /// council, and in a peer's local answer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rollouts: Vec<crate::meat::deploy_types::RolloutSummary>,
    /// The app's rollout in flight, with every step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout_in_flight: Option<crate::meat::deploy_types::ClusterRollout>,
    /// Steps of the rollout in flight held by nodes out of the cluster
    /// (#3082): the rest of the rollout waits on them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rollout_waiting_on: Vec<crate::cluster::rollout::RolloutWait>,
}

/// `GET /v1/events`: the newest events across every node, oldest first.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClusterEvents {
    /// Merged events; each names its node.
    pub events: Vec<ClusterEvent>,
    /// One line per member whose events are missing.
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// `GET /v1/jobs?cluster=true`: every node's run-to-completion workloads.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClusterJobs {
    /// Jobs sorted by node, namespace and name.
    pub jobs: Vec<NodeTagged<JobStatus>>,
    /// One line per member whose jobs are missing.
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// One API token as `GET /v1/token/list` describes it: never the secret
/// or its hash.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenSummary {
    /// The name given to `relish token create`.
    pub name: String,
    /// The stable principal id audit events name (`token:<digest>`). Names
    /// can be reused after a revoke; this can't, so merging joins on it.
    pub principal: String,
    /// The role the token grants (`admin`, `deployer`, `read-only`).
    pub role: String,
    /// A person's token or an agent's (#1682), so `relish wtf` can leave an
    /// agent token's short life alone.
    #[serde(default)]
    pub kind: crate::sesame::types::TokenKind,
    /// The apps and namespaces the token is confined to; `None` for each
    /// means no restriction.
    pub scope: crate::sesame::types::TokenScope,
    /// Creation time, Unix seconds.
    pub created_at: u64,
    /// Expiry, Unix seconds; `None` for a token that never expires.
    pub expires_at: Option<u64>,
    /// When any node last authenticated a request with this token, Unix
    /// seconds; `None` if no node has since it last started.
    pub last_used: Option<u64>,
    /// An agent token's grant to inject and clear workload faults (#2845),
    /// naming the person who made it; `None` for every other token.
    #[serde(default)]
    pub fault_grant: Option<crate::sesame::types::FaultGrant>,
}

/// `GET /v1/token/list`: the cluster's API tokens, with the latest use any
/// node saw for each.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClusterTokens {
    /// Tokens in the answering node's store order.
    pub tokens: Vec<TokenSummary>,
    /// One line per member whose last-use times are missing.
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Fold every peer's last-use times into this node's token list.
///
/// `local` decides which tokens exist: it comes from this node's Raft
/// state. A peer's row joins on the principal, not the name, so a token
/// revoked and re-created under the same name never inherits the old
/// one's use. Each token keeps the latest time any node saw.
pub fn merge_token_last_used(
    mut local: Vec<TokenSummary>,
    peers: Vec<Vec<TokenSummary>>,
) -> Vec<TokenSummary> {
    let mut latest: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    for row in peers.into_iter().flatten() {
        if let Some(seen) = row.last_used {
            let entry = latest.entry(row.principal).or_insert(seen);
            *entry = (*entry).max(seen);
        }
    }
    for token in &mut local {
        if let Some(&seen) = latest.get(&token.principal) {
            token.last_used = token.last_used.max(Some(seen));
        }
    }
    local
}

/// Tag every row of each node's answer with that node.
pub fn tag_rows<T>(answers: Vec<(String, Vec<T>)>) -> Vec<NodeTagged<T>> {
    answers
        .into_iter()
        .flat_map(|(node, rows)| {
            rows.into_iter().map(move |row| NodeTagged {
                node: node.clone(),
                row,
            })
        })
        .collect()
}

/// Merge each node's history, oldest deploy first.
///
/// Ties on start time order by node so the view is stable between refreshes.
pub fn merge_deploy_history(
    answers: Vec<(String, Vec<DeployHistoryEntry>)>,
) -> Vec<NodeTagged<DeployHistoryEntry>> {
    let mut history = tag_rows(answers);
    history.sort_by(|left, right| {
        (left.row.created_at, &left.node, left.row.id.0).cmp(&(
            right.row.created_at,
            &right.node,
            right.row.id.0,
        ))
    });
    history
}

/// The spec `relish rollback` re-applies on a cluster: the newest spec that
/// rolled out on every node and is a different version from `current`, at
/// `current`'s scale (#692).
///
/// The council keeps these, so a rollback still has somewhere to go after
/// every node restarts and their in-memory histories are gone.
pub fn released_rollback_target(
    rollouts: &crate::meat::deploy_types::AppRollouts,
    current: &crate::config::app::AppSpec,
) -> Option<crate::config::app::AppSpec> {
    // A restart isn't a version: a spec that differs only in its restart
    // stamp is the current one (#1682).
    let version = crate::meat::deploy_types::version_fingerprint(current);
    let mut target = rollouts
        .released
        .iter()
        .rev()
        .find(|released| crate::meat::deploy_types::version_fingerprint(released) != version)?
        .clone();
    target.replicas = current.replicas;
    target.ordinals = None;
    target.restarted_at = current.restarted_at;
    Some(target)
}

/// The spec `relish rollback` re-applies: the newest successful deploy whose
/// spec differs from `current`, with `current`'s replica count.
///
/// `history` is an app's records from every node, in any order. Each node
/// records its own share of a deploy, so one rollout appears once per node,
/// and each copy's `replicas` is that node's share. Comparing specs with the
/// replica count set aside collapses the copies, and taking the count from
/// `current` stops a rollback from shrinking the app to one node's share.
/// So a rollback changes the version, never the scale.
///
/// `current` is the spec in Raft on a cluster. Without one (a single node),
/// the newest record is the current version.
pub fn rollback_target(
    history: &[DeployHistoryEntry],
    current: Option<&crate::config::app::AppSpec>,
) -> Option<crate::config::app::AppSpec> {
    let mut deployed: Vec<&DeployHistoryEntry> = history
        .iter()
        .filter(|entry| {
            entry.result == crate::meat::deploy_types::DeployResult::Completed
                && entry.spec.is_some()
        })
        .collect();
    deployed.sort_by_key(|entry| std::cmp::Reverse(entry.created_at));
    let current = match current {
        Some(spec) => spec.clone(),
        None => (**deployed.first()?.spec.as_ref()?).clone(),
    };
    // A node records its share under the ordinals the leader gave it (#398);
    // they belong to the placement, so they're set aside with the count.
    // So is the restart stamp (#1682): a restart isn't a version to go
    // back to.
    let at_current_scale = |spec: &crate::config::app::AppSpec| {
        let mut spec = spec.clone();
        spec.replicas = current.replicas;
        spec.ordinals = current.ordinals.clone();
        spec.restarted_at = current.restarted_at;
        spec
    };
    deployed
        .iter()
        .filter_map(|entry| entry.spec.as_deref())
        .map(at_current_scale)
        .find(|spec| *spec != current)
}

/// Merge each node's events and keep the newest `limit`, oldest first.
///
/// Each event gets its `recorder`, the node whose answer held it, and an
/// event that didn't name a node gets that node as its `node` too. They
/// sort by timestamp, then recorder, then sequence: timestamps are whole
/// seconds and sequence numbers are per process, so within one second only
/// one recorder's events have a known order, and they keep it whichever
/// nodes they are about (#3170). Two recorders' events in one second have
/// no knowable order; they're listed recorder by recorder.
pub fn merge_events(answers: Vec<(String, Vec<ClusterEvent>)>, limit: usize) -> Vec<ClusterEvent> {
    let mut events: Vec<ClusterEvent> = answers
        .into_iter()
        .flat_map(|(node, events)| {
            events.into_iter().map(move |mut event| {
                if event.node.is_none() {
                    event.node = Some(node.clone());
                }
                event.recorder = Some(node.clone());
                event
            })
        })
        .collect();
    events.sort_by(|left, right| {
        (left.timestamp, &left.recorder, left.sequence).cmp(&(
            right.timestamp,
            &right.recorder,
            right.sequence,
        ))
    });
    let skip = events.len().saturating_sub(limit);
    events.split_off(skip)
}

/// Merge each node's jobs, sorted by node, namespace and name.
pub fn merge_jobs(answers: Vec<(String, Vec<JobStatus>)>) -> Vec<NodeTagged<JobStatus>> {
    let mut jobs = tag_rows(answers);
    jobs.sort_by(|left, right| {
        (
            &left.node,
            &left.row.namespace,
            &left.row.name,
            &left.row.instance_id,
        )
            .cmp(&(
                &right.node,
                &right.row.namespace,
                &right.row.name,
                &right.row.instance_id,
            ))
    });
    jobs
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;
    use crate::bun::events::{EventKind, EventSeverity};
    use crate::meat::deploy_types::{DeployId, DeployResult};
    use crate::meat::types::AppId;

    fn event(sequence: u64, timestamp: u64, node: Option<&str>) -> ClusterEvent {
        ClusterEvent {
            sequence,
            timestamp,
            kind: EventKind::Deploy,
            severity: EventSeverity::Info,
            app: Some("web".into()),
            namespace: Some("default".into()),
            node: node.map(str::to_string),
            recorder: None,
            action: None,
            principal: None,
            source_address: None,
            details: Default::default(),
            message: format!("event {sequence}"),
        }
    }

    fn history_entry(id: u64, created_secs: u64) -> DeployHistoryEntry {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(created_secs);
        DeployHistoryEntry {
            id: DeployId(id),
            app_id: AppId::new("web", "default"),
            image: format!("web:{id}"),
            result: DeployResult::Completed,
            created_at: at,
            completed_at: at,
            steps_completed: 1,
            steps_total: 1,
            spec: None,
        }
    }

    /// What node `node` recorded for deploying `image` at `secs`, with its
    /// share of `replicas`.
    fn rolled_out(image: &str, share: u32, secs: u64) -> DeployHistoryEntry {
        let mut entry = history_entry(secs, secs);
        let spec: crate::config::app::AppSpec =
            toml::from_str(&format!("image = {image:?}\nreplicas = {share}\n")).unwrap();
        entry.image = image.into();
        entry.spec = Some(Box::new(spec));
        entry
    }

    fn spec(image: &str, replicas: u32) -> crate::config::app::AppSpec {
        toml::from_str(&format!("image = {image:?}\nreplicas = {replicas}\n")).unwrap()
    }

    /// F07 part 2: on a cluster every node records its own share of each
    /// deploy, so the merged history holds v2 three times. The version
    /// before the current one is v1, not another copy of v2.
    #[test]
    fn rollback_ignores_the_ordinals_each_node_recorded() {
        // Each node records its share under the ordinals the leader gave it
        // (#398); the spec in Raft has none. Compared as they are, every
        // copy of v2 looked like an older version and v2 was "rolled back"
        // to itself (found by the #459 cluster test).
        let with_ordinals = |image: &str, ordinals: Vec<u32>, secs: u64| {
            let mut entry = rolled_out(image, ordinals.len() as u32, secs);
            entry.spec.as_mut().unwrap().ordinals = Some(ordinals);
            entry
        };
        let history = [
            with_ordinals("web:v1", vec![0], 10),
            with_ordinals("web:v1", vec![1], 11),
            with_ordinals("web:v2", vec![0], 20),
            with_ordinals("web:v2", vec![1], 21),
        ];
        let target = rollback_target(&history, Some(&spec("web:v2", 2))).unwrap();
        assert_eq!(target.image.as_deref(), Some("web:v1"));
        assert_eq!(target.ordinals, None);
        assert_eq!(target.replicas, crate::config::Replicas::Fixed(2));
    }

    /// #692: on a cluster the target comes from the council's record of
    /// fully rolled-out specs, newest first, skipping the current version,
    /// at the app's current scale.
    #[test]
    fn rollback_on_a_cluster_takes_the_newest_released_spec_that_is_not_current() {
        let mut rollouts = crate::meat::deploy_types::AppRollouts::default();
        for image in ["web:v1", "web:v2", "web:v3"] {
            rollouts.release(&spec(image, 2));
        }
        let target = released_rollback_target(&rollouts, &spec("web:v3", 5)).unwrap();
        assert_eq!(target.image.as_deref(), Some("web:v2"));
        assert_eq!(target.replicas, crate::config::Replicas::Fixed(5));
        // A current spec that never rolled out everywhere rolls back to the
        // newest that did.
        let target = released_rollback_target(&rollouts, &spec("web:v4", 2)).unwrap();
        assert_eq!(target.image.as_deref(), Some("web:v3"));
        let only = {
            let mut rollouts = crate::meat::deploy_types::AppRollouts::default();
            rollouts.release(&spec("web:v1", 2));
            rollouts
        };
        assert_eq!(released_rollback_target(&only, &spec("web:v1", 2)), None);
    }

    /// #1682: a restart stamps the spec, but it isn't a version. A
    /// restart replaces its entry in the history instead of pushing a real
    /// version out, and a rollback never picks the same spec restarted at
    /// another time.
    #[test]
    fn a_restart_is_not_a_version_to_roll_back_to() {
        let restarted = |image: &str, at: u64| {
            let mut spec = spec(image, 2);
            spec.restarted_at = Some(at);
            spec
        };
        let mut rollouts = crate::meat::deploy_types::AppRollouts::default();
        rollouts.release(&spec("web:v1", 2));
        rollouts.release(&spec("web:v2", 2));
        rollouts.release(&restarted("web:v2", 100));
        assert_eq!(rollouts.released.len(), 2, "the restart replaced v2");
        assert_eq!(rollouts.released[1].restarted_at, Some(100));
        let target = released_rollback_target(&rollouts, &restarted("web:v2", 200)).unwrap();
        assert_eq!(target.image.as_deref(), Some("web:v1"));
        assert_eq!(target.restarted_at, Some(200), "the stamp stays as it is");

        let mut restarted_entry = rolled_out("web:v2", 2, 30);
        restarted_entry.spec.as_mut().unwrap().restarted_at = Some(100);
        let history = [
            rolled_out("web:v1", 2, 10),
            rolled_out("web:v2", 2, 20),
            restarted_entry,
        ];
        let target = rollback_target(&history, Some(&restarted("web:v2", 100))).unwrap();
        assert_eq!(target.image.as_deref(), Some("web:v1"));
    }

    #[test]
    fn rollback_skips_other_nodes_copies_of_the_current_version() {
        let history = [
            rolled_out("web:v1", 1, 10),
            rolled_out("web:v1", 2, 11),
            rolled_out("web:v2", 1, 20),
            rolled_out("web:v2", 1, 21),
            rolled_out("web:v2", 1, 22),
        ];
        let target = rollback_target(&history, Some(&spec("web:v2", 3))).unwrap();
        assert_eq!(target.image.as_deref(), Some("web:v1"));
    }

    /// A node's record carries its share of the replicas, not the app's.
    /// Rolling back with it would cut a three-replica app to one; rollback
    /// changes the version and keeps the scale.
    #[test]
    fn rollback_keeps_the_apps_replica_count() {
        let history = [rolled_out("web:v1", 1, 10), rolled_out("web:v2", 1, 20)];
        let target = rollback_target(&history, Some(&spec("web:v2", 3))).unwrap();
        assert_eq!(target.replicas, crate::config::Replicas::Fixed(3));
    }

    /// Without a council there's no spec in Raft: the newest record is the
    /// current version.
    #[test]
    fn rollback_without_a_current_spec_takes_the_newest_record_as_current() {
        let history = [rolled_out("web:v1", 2, 10), rolled_out("web:v2", 2, 20)];
        let target = rollback_target(&history, None).unwrap();
        assert_eq!(target.image.as_deref(), Some("web:v1"));
        assert_eq!(target.replicas, crate::config::Replicas::Fixed(2));
    }

    #[test]
    fn rollback_ignores_failed_deploys_and_has_nothing_without_an_earlier_version() {
        let mut failed = rolled_out("web:broken", 1, 15);
        failed.result = DeployResult::Failed;
        let history = [rolled_out("web:v1", 1, 10), failed];
        assert_eq!(rollback_target(&history, Some(&spec("web:v1", 1))), None);
    }

    fn job(name: &str) -> JobStatus {
        JobStatus {
            name: name.into(),
            namespace: "default".into(),
            instance_id: format!("{name}-0"),
            image: "app:v1".into(),
            state: "stopped".into(),
            restart_count: 0,
            age_seconds: 5,
        }
    }

    #[test]
    fn merged_events_interleave_by_time_and_name_their_node() {
        let merged = merge_events(
            vec![
                ("b".into(), vec![event(1, 20, None), event(2, 40, None)]),
                (
                    "a".into(),
                    vec![event(7, 10, None), event(8, 30, Some("c"))],
                ),
            ],
            10,
        );
        let order: Vec<(u64, Option<&str>)> = merged
            .iter()
            .map(|event| (event.timestamp, event.node.as_deref()))
            .collect();
        assert_eq!(
            order,
            [
                (10, Some("a")),
                (20, Some("b")),
                (30, Some("c")),
                (40, Some("b"))
            ]
        );
    }

    #[test]
    fn one_nodes_events_in_one_second_keep_the_order_it_recorded_them() {
        // The leader records a move's end (about the target, "z") and then
        // the drain's end (about the drained node, "b") in one second
        // (#3170). The node an event is about mustn't reorder them.
        let merged = merge_events(
            vec![(
                "a".into(),
                vec![event(1, 50, Some("z")), event(2, 50, Some("b"))],
            )],
            10,
        );
        let sequences: Vec<u64> = merged.iter().map(|event| event.sequence).collect();
        assert_eq!(sequences, [1, 2]);
    }

    #[test]
    fn merged_events_name_the_node_that_recorded_them() {
        let merged = merge_events(
            vec![
                ("a".into(), vec![event(1, 10, Some("z"))]),
                ("b".into(), vec![event(1, 10, None)]),
            ],
            10,
        );
        let named: Vec<(Option<&str>, Option<&str>)> = merged
            .iter()
            .map(|event| (event.recorder.as_deref(), event.node.as_deref()))
            .collect();
        assert_eq!(named, [(Some("a"), Some("z")), (Some("b"), Some("b"))]);
    }

    #[test]
    fn merged_events_keep_only_the_newest_limit() {
        let merged = merge_events(
            vec![
                ("a".into(), vec![event(1, 1, None), event(2, 3, None)]),
                ("b".into(), vec![event(1, 2, None), event(2, 4, None)]),
            ],
            2,
        );
        let times: Vec<u64> = merged.iter().map(|event| event.timestamp).collect();
        assert_eq!(times, [3, 4]);
    }

    #[test]
    fn merged_history_is_oldest_first_with_every_nodes_record() {
        let merged = merge_deploy_history(vec![
            ("b".into(), vec![history_entry(2, 200)]),
            (
                "a".into(),
                vec![history_entry(1, 100), history_entry(2, 200)],
            ),
        ]);
        let rows: Vec<(&str, u64)> = merged
            .iter()
            .map(|entry| (entry.node.as_str(), entry.row.id.0))
            .collect();
        assert_eq!(rows, [("a", 1), ("a", 2), ("b", 2)]);
    }

    #[test]
    fn tagged_rows_serialise_flat_beside_their_node() {
        let json = serde_json::to_value(NodeTagged {
            node: "n2".to_string(),
            row: job("migrate"),
        })
        .unwrap();
        assert_eq!(json["node"], "n2");
        assert_eq!(json["name"], "migrate");
        let back: NodeTagged<JobStatus> = serde_json::from_value(json).unwrap();
        assert_eq!(back.row.name, "migrate");
    }

    #[test]
    fn merged_jobs_sort_by_node_then_name() {
        let merged = merge_jobs(vec![
            ("b".into(), vec![job("seed")]),
            ("a".into(), vec![job("seed"), job("migrate")]),
        ]);
        let rows: Vec<(&str, &str)> = merged
            .iter()
            .map(|job| (job.node.as_str(), job.row.name.as_str()))
            .collect();
        assert_eq!(rows, [("a", "migrate"), ("a", "seed"), ("b", "seed")]);
    }
}
