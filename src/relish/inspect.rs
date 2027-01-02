//! `relish inspect`: every instance of an app across the cluster.
//!
//! Collection asks each node for its own instances through the entry node's
//! relay (the same path `relish wtf` uses), so a node that doesn't answer
//! becomes a visible gap rather than silently shrinking the list. Rendering
//! is a pure function of what was collected.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::time::Duration;

use crate::bun::agent::{InstanceStatus, NodeStatus};
use crate::bun::diagnostics::DesiredAppEvidence;
use crate::bun::summary::{UnseenReplicas, unseen_replicas};
use crate::relish::RelishError;
use crate::relish::client::BunClient;

/// How long one node may take to list its instances.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Name used for the node of a standalone agent, matching `/v1/status?cluster=true`.
const STANDALONE_NODE: &str = "local";

/// What one node said when asked for its instances.
#[derive(Debug, Clone)]
pub enum NodeAnswer {
    /// The node listed its instances.
    Answered(Vec<InstanceStatus>),
    /// The node should have answered but didn't.
    Silent {
        /// Why the request failed.
        reason: String,
    },
    /// Gossip has given up on the node (dead or left), so it wasn't asked.
    Down {
        /// Membership state as gossip reports it.
        state: String,
    },
}

/// One node's contribution to an inspection.
#[derive(Debug, Clone)]
pub struct NodeReport {
    /// Cluster node name, or `local` for a standalone agent.
    pub node: String,
    /// What the node said.
    pub answer: NodeAnswer,
}

/// Everything `relish inspect` knows about one app name.
#[derive(Debug, Clone)]
pub struct Inspection {
    /// The app name the operator asked about.
    pub name: String,
    /// Desired replicas for every namespace holding an app of that name, or
    /// why they couldn't be read.
    pub desired: Result<Vec<DesiredAppEvidence>, String>,
    /// One entry per node, in node order.
    pub nodes: Vec<NodeReport>,
    /// The members gossip calls suspect or dead, each with since when it has
    /// been unreachable: replicas placed there are unknown, not unplaced
    /// (#2835).
    pub unreachable: BTreeMap<String, Option<u64>>,
    /// What losing a node would do to the app (#631), from the leader, or
    /// why that's unknown. `None` on a standalone agent, which has no other
    /// node.
    pub resilience: Option<Result<Resilience, String>>,
}

/// The leader's resilience assessment, cut down to one app name.
#[derive(Debug, Clone)]
pub struct Resilience {
    /// One entry per namespace holding an app of that name.
    pub apps: Vec<crate::cluster::resilience::AppAssessment>,
    /// The council's margin, which every app shares.
    pub council: crate::cluster::resilience::CouncilMargin,
}

fn resilience_for(
    assessment: Result<crate::cluster::resilience::Assessment, RelishError>,
    name: &str,
) -> Result<Resilience, String> {
    let assessment = assessment.map_err(|error| describe_failure(&error))?;
    if let Some(reason) = assessment.unknown {
        return Err(reason);
    }
    Ok(Resilience {
        apps: assessment
            .apps
            .into_iter()
            .filter(|app| app.app.name == name)
            .collect(),
        council: assessment.council,
    })
}

/// Ask every node for its instances of `name`, plus the council for how many
/// there should be.
///
/// Only an unreachable entry node is an error; any other failure becomes part
/// of the returned [`Inspection`].
pub async fn collect(client: &BunClient, name: &str) -> Result<Inspection, RelishError> {
    let members = match bounded(client.nodes()).await {
        Ok(members) => members,
        Err(error @ RelishError::AgentUnreachable { .. }) => return Err(error),
        // An agent without cluster membership (or one too old to list it)
        // can still describe its own instances.
        Err(_) => Vec::new(),
    };

    if members.is_empty() {
        let (desired, local) = tokio::join!(bounded(client.desired_apps()), async {
            bounded(client.status()).await
        });
        let answer = match local {
            Ok(instances) => NodeAnswer::Answered(instances),
            Err(error @ RelishError::AgentUnreachable { .. }) => return Err(error),
            Err(error) => NodeAnswer::Silent {
                reason: describe_failure(&error),
            },
        };
        return Ok(Inspection {
            name: name.to_string(),
            unreachable: BTreeMap::new(),
            resilience: None,
            desired: desired_for(desired, name),
            nodes: vec![NodeReport {
                node: STANDALONE_NODE.to_string(),
                answer,
            }],
        });
    }

    // The entry node forwards the assessment to the leader, whose
    // scheduler works it out.
    let (desired, nodes, resilience) = tokio::join!(
        desired_from_leader(client, &members),
        futures_util::future::join_all(members.iter().map(|member| ask_node(client, member))),
        bounded(client.resilience()),
    );
    Ok(Inspection {
        name: name.to_string(),
        unreachable: crate::bun::summary::unreachable_nodes(&members),
        desired: desired_for(desired, name),
        nodes,
        resilience: Some(resilience_for(resilience, name)),
    })
}

/// Desired state lives with the council, so ask the leader when gossip names
/// one, and the entry node otherwise.
async fn desired_from_leader(
    client: &BunClient,
    members: &[NodeStatus],
) -> Result<Vec<DesiredAppEvidence>, RelishError> {
    let leader = members
        .iter()
        .find(|member| member.is_leader && !member.is_down())
        .and_then(|member| client.via_node(&member.node_id).ok());
    match leader {
        Some(leader) => bounded(leader.desired_apps()).await,
        None => bounded(client.desired_apps()).await,
    }
}

async fn ask_node(entry: &BunClient, member: &NodeStatus) -> NodeReport {
    let node = member.node_id.clone();
    if member.is_down() {
        return NodeReport {
            node,
            answer: NodeAnswer::Down {
                state: member.state.clone(),
            },
        };
    }
    let answer = match entry.via_node(&member.node_id) {
        Ok(relayed) => match bounded(relayed.status()).await {
            Ok(instances) => NodeAnswer::Answered(instances),
            Err(error) => NodeAnswer::Silent {
                reason: describe_failure(&error),
            },
        },
        Err(error) => NodeAnswer::Silent {
            reason: describe_failure(&error),
        },
    };
    NodeReport { node, answer }
}

async fn bounded<T>(
    future: impl Future<Output = Result<T, RelishError>>,
) -> Result<T, RelishError> {
    tokio::time::timeout(REQUEST_TIMEOUT, future)
        .await
        .unwrap_or(Err(RelishError::RequestTimeout))
}

fn desired_for(
    desired: Result<Vec<DesiredAppEvidence>, RelishError>,
    name: &str,
) -> Result<Vec<DesiredAppEvidence>, String> {
    desired
        .map(|apps| apps.into_iter().filter(|app| app.app == name).collect())
        .map_err(|error| describe_failure(&error))
}

/// A short reason for one failed request. A timeout here is ours, not the
/// agent's, so the generic "may still be running" wording would mislead.
fn describe_failure(error: &RelishError) -> String {
    match error {
        RelishError::RequestTimeout => format!("timed out after {}s", REQUEST_TIMEOUT.as_secs()),
        other => other.to_string(),
    }
}

impl std::fmt::Display for Inspection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&render(self))
    }
}

/// An inspection as `relish inspect -o json` prints it: what the council
/// wants, then each node with its instances of the app or why it has none
/// listed. Instances of other apps on the same node are left out.
#[derive(serde::Serialize)]
struct InspectionJson<'a> {
    name: &'a str,
    /// One entry per namespace holding an app of that name; `null` when the
    /// council couldn't be asked, with `desired_error` saying why.
    desired: Option<&'a [DesiredAppEvidence]>,
    desired_error: Option<&'a str>,
    nodes: Vec<NodeJson<'a>>,
    /// Replicas placed on a suspect or dead node, by namespace: they may
    /// still run, but nobody can see them (#2835).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unseen: Vec<UnseenJson<'a>>,
    /// What losing a node would do, one entry per namespace (#631); left
    /// out on a standalone agent, and `null` with `resilience_error` when
    /// the leader couldn't say.
    #[serde(skip_serializing_if = "Option::is_none")]
    resilience: Option<Option<&'a [crate::cluster::resilience::AppAssessment]>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resilience_error: Option<&'a str>,
    /// The council's margin, apart from the app's placement.
    #[serde(skip_serializing_if = "Option::is_none")]
    council: Option<&'a crate::cluster::resilience::CouncilMargin>,
}

/// One node's unseen replicas of the app in one namespace.
#[derive(serde::Serialize)]
struct UnseenJson<'a> {
    namespace: &'a str,
    #[serde(flatten)]
    replicas: UnseenReplicas,
}

/// One node in [`InspectionJson`], tagged by whether it answered.
#[derive(serde::Serialize)]
#[serde(tag = "answer", rename_all = "snake_case")]
enum NodeJson<'a> {
    Answered {
        node: &'a str,
        instances: Vec<&'a InstanceStatus>,
    },
    Silent {
        node: &'a str,
        reason: &'a str,
    },
    Down {
        node: &'a str,
        state: &'a str,
    },
}

impl serde::Serialize for Inspection {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let nodes = self
            .nodes
            .iter()
            .map(|report| {
                let node = report.node.as_str();
                match &report.answer {
                    NodeAnswer::Answered(instances) => NodeJson::Answered {
                        node,
                        instances: instances
                            .iter()
                            .filter(|instance| instance.app_name == self.name)
                            .collect(),
                    },
                    NodeAnswer::Silent { reason } => NodeJson::Silent { node, reason },
                    NodeAnswer::Down { state } => NodeJson::Down { node, state },
                }
            })
            .collect();
        InspectionJson {
            name: &self.name,
            desired: self.desired.as_deref().ok(),
            desired_error: self.desired.as_ref().err().map(String::as_str),
            nodes,
            unseen: self
                .desired
                .as_deref()
                .unwrap_or_default()
                .iter()
                .flat_map(|app| {
                    unseen_replicas(&app.placements, &self.unreachable)
                        .into_iter()
                        .map(|replicas| UnseenJson {
                            namespace: &app.namespace,
                            replicas,
                        })
                })
                .collect(),
            resilience: self
                .resilience
                .as_ref()
                .map(|answer| answer.as_ref().ok().map(|r| r.apps.as_slice())),
            resilience_error: self
                .resilience
                .as_ref()
                .and_then(|answer| answer.as_ref().err())
                .map(String::as_str),
            council: self
                .resilience
                .as_ref()
                .and_then(|answer| answer.as_ref().ok())
                .map(|r| &r.council),
        }
        .serialize(serializer)
    }
}

/// One line for an app's last recovery rehearsal (#632): how it went,
/// when, the recovery point it restored and whether its copy is gone.
pub fn describe_rehearsal(last: &crate::rehearsal::LastRehearsal) -> String {
    let when = |ms: u64| {
        crate::relish::commands::rfc3339(ms / 1000).unwrap_or_else(|| "an unknown time".into())
    };
    let outcome = match &last.outcome {
        crate::rehearsal::LastOutcome::Running => "running".to_string(),
        crate::rehearsal::LastOutcome::Passed => "passed".to_string(),
        crate::rehearsal::LastOutcome::Failed { code, .. } => format!("failed ({code})"),
        crate::rehearsal::LastOutcome::Unknown => {
            "ended in a way this `relish` can't read".to_string()
        }
    };
    let point = last
        .recovery_point_unix_ms
        .map(|ms| format!(", recovery point {}", when(ms)))
        .unwrap_or_default();
    let cleanup = match &last.cleanup {
        crate::rehearsal::LastCleanup::Confirmed => "scratch copy removed",
        crate::rehearsal::LastCleanup::Pending => "scratch copy not yet removed",
        crate::rehearsal::LastCleanup::Unconfirmed { .. } => "scratch copy not confirmed removed",
        crate::rehearsal::LastCleanup::Unknown => "unknown whether its scratch copy is removed",
    };
    format!(
        "{outcome}, started {}{point}; {cleanup} (rehearsal {})",
        when(last.started_at_unix_ms),
        last.id
    )
}

/// Render an inspection for people: a replica summary per namespace, a line
/// for every node that didn't answer, then every instance with its node.
pub fn render(inspection: &Inspection) -> String {
    let name = &inspection.name;
    let instances: Vec<(&str, &InstanceStatus)> = inspection
        .nodes
        .iter()
        .filter_map(|report| match &report.answer {
            NodeAnswer::Answered(instances) => Some((report.node.as_str(), instances)),
            NodeAnswer::Silent { .. } | NodeAnswer::Down { .. } => None,
        })
        .flat_map(|(node, instances)| {
            instances
                .iter()
                .filter(|instance| instance.app_name == *name)
                .map(move |instance| (node, instance))
        })
        .collect();
    let gaps: Vec<String> = inspection
        .nodes
        .iter()
        .filter_map(|report| match &report.answer {
            NodeAnswer::Answered(_) => None,
            NodeAnswer::Silent { reason } => Some(format!(
                "node {} did not answer ({reason}); its instances are not listed",
                report.node
            )),
            NodeAnswer::Down { state } => Some(format!(
                "node {} is {state}; its instances are not listed",
                report.node
            )),
        })
        .collect();
    let desired = inspection.desired.as_deref().unwrap_or_default();

    let mut out = String::new();
    if instances.is_empty() && desired.is_empty() && gaps.is_empty() {
        let _ = writeln!(out, "no instances found for {name}");
        if let Err(reason) = &inspection.desired {
            let _ = writeln!(out, "desired replicas unknown: {reason}");
        }
        return out;
    }

    let namespaces: BTreeSet<&str> = desired
        .iter()
        .map(|app| app.namespace.as_str())
        .chain(
            instances
                .iter()
                .map(|(_, instance)| instance.namespace.as_str()),
        )
        .collect();
    for namespace in namespaces {
        let running = instances
            .iter()
            .filter(|(_, instance)| instance.namespace == namespace && instance.is_ready())
            .count();
        let _ = writeln!(out, "App: {name} (namespace {namespace})");
        let wanted = desired.iter().find(|app| app.namespace == namespace);
        match (wanted, &inspection.desired) {
            (Some(app), _) => {
                // Replicas on a suspect or dead node may still run; nobody
                // can see them, so they're unknown, not missing (#2835).
                let unseen = unseen_replicas(&app.placements, &inspection.unreachable);
                let unseen_count: u32 = unseen.iter().map(|u| u.replicas).sum();
                let unknown = if unseen_count > 0 {
                    format!(", {unseen_count} unknown")
                } else {
                    String::new()
                };
                let _ = writeln!(
                    out,
                    "  Replicas:  {} desired, {running} running{unknown}",
                    app.desired_replicas
                );
                if !app.placements.is_empty() {
                    let placed: Vec<String> = app
                        .placements
                        .iter()
                        .map(|(node, count)| format!("{node} {count}"))
                        .collect();
                    let _ = writeln!(out, "  Placed:    {}", placed.join(", "));
                }
                // An over-quota app has nothing to list below; say why.
                if let Some(reason) = &app.blocked {
                    let _ = writeln!(out, "  Blocked:   {reason}");
                }
                let short = running < usize::try_from(app.desired_replicas).unwrap_or(usize::MAX);
                if let Some(waits) = app.volume_home_problem.explain(short) {
                    // `Waiting:   for node-2, ...`, not `waits for`.
                    let why = waits.strip_prefix("waits ").unwrap_or(&waits);
                    let _ = writeln!(out, "  Waiting:   {why}");
                }
                if let Some(standby) = &app.standby {
                    let _ = writeln!(out, "  Standby:   {}", standby.describe());
                    // Review of #3292: say when the leader wouldn't fail
                    // the app over by itself, and a failover that's stuck.
                    if let Some(why) = &standby.withheld {
                        let _ = match &standby.no_failover {
                            None => writeln!(out, "  Failover:  by hand only now: {why}"),
                            Some(refused) => writeln!(
                                out,
                                "  Failover:  not now, by itself or by hand: {refused}"
                            ),
                        };
                    }
                    if let Some(stuck) = &standby.failover_stuck {
                        let _ = writeln!(
                            out,
                            "  Failover:  {} to {} needs recovery (`relish move status {}`)",
                            stuck.move_id, stuck.target, stuck.move_id
                        );
                    }
                }
                // #3309: a recovered council's hold, while it keeps the app
                // from starting.
                if !app.volume_held_on.is_empty()
                    && running < usize::try_from(app.desired_replicas).unwrap_or(usize::MAX)
                {
                    let _ = writeln!(out, "  Held:      {}", held_after_recovery(app));
                }
                for replicas in &unseen {
                    let _ = writeln!(out, "  Unknown:   {}", replicas.describe());
                }
                if let Some(last) = &app.last_rehearsal {
                    let _ = writeln!(out, "  Rehearsed: {}", describe_rehearsal(last));
                }
                // #702: some replicas found no node; say how many and why.
                // The scheduler records an app pinned to a lost node as
                // short, since it can't move it; when the replicas it keeps
                // there cover the shortfall, nothing is unplaced (#2835).
                let running = u32::try_from(running).unwrap_or(u32::MAX);
                if let Some(short) = &app.unschedulable
                    && running.saturating_add(unseen_count) < app.desired_replicas
                {
                    let _ = writeln!(out, "  Unplaced:  {short}");
                }
                render_resilience(&mut out, inspection.resilience.as_ref(), namespace);
            }
            (None, Err(reason)) => {
                let _ = writeln!(
                    out,
                    "  Replicas:  {running} running; desired unknown ({reason})"
                );
            }
            (None, Ok(_)) => {
                let _ = writeln!(
                    out,
                    "  Replicas:  {running} running; not in the desired state"
                );
            }
        }
    }
    for gap in &gaps {
        let _ = writeln!(out, "warning: {gap}");
    }
    out.push('\n');

    if instances.is_empty() {
        let _ = writeln!(out, "no instances found for {name}");
    }
    for (node, instance) in &instances {
        let _ = writeln!(out, "Instance: {}", instance.id);
        let _ = writeln!(out, "  Node:      {node}");
        let _ = writeln!(out, "  Namespace: {}", instance.namespace);
        let _ = writeln!(out, "  State:     {}", instance.state);
        let _ = writeln!(out, "  Restarts:  {}", instance.restart_count);
        if let Some(pid) = instance.pid {
            let _ = writeln!(out, "  PID:       {pid}");
        } else if instance.runtime_unknown {
            let _ = writeln!(out, "  PID:       unknown (the runtime was busy)");
        }
        if let Some(port) = instance.host_port {
            let _ = writeln!(out, "  Port:      {port}");
        }
        out.push('\n');
    }
    out
}

/// What `relish inspect` says of an app a council recovery holds (#3309),
/// with the two ways to start it.
fn held_after_recovery(app: &DesiredAppEvidence) -> String {
    let nodes = app.volume_held_on.join(", ");
    let target = app.volume_held_on.first().map_or("NODE", String::as_str);
    let (stop_ns, restore_ns) = if app.namespace == "default" {
        (String::new(), String::new())
    } else {
        (
            format!(" --namespace {}", app.namespace),
            format!(" -n {}", app.namespace),
        )
    };
    let name = &app.app;
    format!(
        "after the council recovery, {nodes} starts it only on the volume it had there; \
         restore it (relish stop {name}{stop_ns}, then relish snapshot restore \
         {name}{restore_ns} --from URL --to {target}, then relish apply), or start it empty \
         (relish stop {name}{stop_ns}, then relish apply)"
    )
}

/// What losing a node would do to the app in `namespace` (#631): a line
/// per node it runs on (and per value of a `spread_across` label), whether
/// each declared goal holds, and the council's margin when it's at risk.
fn render_resilience(
    out: &mut String,
    resilience: Option<&Result<Resilience, String>>,
    namespace: &str,
) {
    let Some(resilience) = resilience else {
        return;
    };
    let resilience = match resilience {
        Ok(resilience) => resilience,
        Err(reason) => {
            let _ = writeln!(out, "  Node loss: unknown ({reason})");
            return;
        }
    };
    let Some(app) = resilience
        .apps
        .iter()
        .find(|app| app.app.namespace == namespace)
    else {
        return;
    };
    match &app.unknown {
        Some(reason) => render_unknown_app(out, app, reason),
        None => render_losses_and_goals(out, app),
    }
    let critical = resilience.council.critical_voters();
    let exposed: Vec<&String> = critical
        .iter()
        .filter(|voter| app.nodes.contains(voter))
        .collect();
    if !exposed.is_empty() {
        let _ = writeln!(
            out,
            "  Council:   losing {} takes the council's majority (it needs {} of its {} {}): \
             nothing can be rescheduled until it's back",
            exposed
                .iter()
                .map(|voter| voter.as_str())
                .collect::<Vec<_>>()
                .join(" or "),
            resilience.council.majority,
            resilience.council.voters.len(),
            if resilience.council.voters.len() == 1 {
                "voter"
            } else {
                "voters"
            },
        );
    }
}

/// An app the leader couldn't assess (#3258): why, and its goals unknown.
fn render_unknown_app(
    out: &mut String,
    app: &crate::cluster::resilience::AppAssessment,
    reason: &str,
) {
    let _ = writeln!(out, "  Node loss: unknown ({reason})");
    for goal in &app.goals {
        let _ = writeln!(out, "  Goal:      {}: unknown", goal.goal);
    }
}

/// What each loss does to an assessed app, and whether each goal holds.
fn render_losses_and_goals(out: &mut String, app: &crate::cluster::resilience::AppAssessment) {
    use crate::cluster::resilience::Verdict;
    if app.losses.is_empty() {
        let _ = writeln!(
            out,
            "  Node loss: no replica is placed, so it serves nothing to lose yet"
        );
    }
    for (index, outcome) in app.losses.iter().enumerate() {
        let label = if index == 0 { "Node loss:" } else { "" };
        let _ = writeln!(out, "  {label:<10} {}", outcome.describe());
    }
    for goal in &app.goals {
        let verdict = match &goal.verdict {
            Verdict::Met => match &goal.caveat {
                Some(caveat) => format!("met, {caveat}"),
                None => "met".to_string(),
            },
            Verdict::NotMet { reasons } => format!("not met: {}", reasons.join("; ")),
            Verdict::Unknown { reason } => format!("unknown: {reason}"),
        };
        let _ = writeln!(out, "  Goal:      {}: {verdict}", goal.goal);
    }
}

#[cfg(test)]
mod tests {
    use axum::extract::Path;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use axum::{Json, Router};

    use super::*;
    use crate::cluster::home_problem::{HomeProblem, HomeProblemCode, VolumeHomeProblem};

    fn instance(id: &str, namespace: &str) -> InstanceStatus {
        InstanceStatus {
            id: id.to_string(),
            app_name: "hello".to_string(),
            namespace: namespace.to_string(),
            state: "ready".to_string(),
            restart_count: 0,
            host_port: None,
            exit_code: None,
            pid: Some(100),
            runtime_unknown: false,
            status_age_ms: None,
            age_seconds: None,
            image: None,
            data_on_node: false,
            sidecars: Vec::new(),
            reason: None,
            health: None,
            runtime_state: None,
        }
    }

    fn member(node_id: &str, state: &str, is_leader: bool) -> NodeStatus {
        NodeStatus {
            unreachable_since_unix_ms: None,
            labels_unheard: false,
            node_id: node_id.to_string(),
            address: "127.0.0.1:7946".to_string(),
            api_address: None,
            state: state.to_string(),
            incarnation: 1,
            is_council: true,
            is_leader,
            labels: BTreeMap::new(),
        }
    }

    fn desired(replicas: u32, placements: &[(&str, u32)]) -> DesiredAppEvidence {
        DesiredAppEvidence {
            drain_waiting: Vec::new(),
            force_stopped_on: Vec::new(),
            moving_copies: Vec::new(),
            owner: None,
            app: "hello".to_string(),
            namespace: "default".to_string(),
            desired_replicas: replicas,
            scheduled_replicas: replicas,
            placements: placements
                .iter()
                .map(|(node, count)| (node.to_string(), *count))
                .collect(),
            service_port: None,
            volume_held_on: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            unschedulable: None,
            volume_homes: Vec::new(),
            managed_volumes: Vec::new(),
            stopped: false,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            last_rehearsal: None,
        }
    }

    /// The leader's assessment for the three-node cluster below: hello runs
    /// two replicas on node-1 and one on node-2, and node-1 is the lone
    /// voter. Another app's entry is there too, and is left out.
    fn hello_assessment() -> crate::cluster::resilience::Assessment {
        use crate::cluster::resilience::{
            AppAssessment, Assessment, CouncilMargin, DataOutcome, Goal, GoalAssessment, Loss,
            LossOutcome, Replacement, Serving, Verdict,
        };
        let lose_node_1 = LossOutcome {
            loss: Loss::Node {
                node: "node-1".into(),
            },
            serving: Serving::Keeps { replicas: 1 },
            replacement: Replacement::NoQuorum,
            data: DataOutcome::NotAtRisk,
            council_keeps_quorum: Some(false),
        };
        let lose_node_2 = LossOutcome {
            loss: Loss::Node {
                node: "node-2".into(),
            },
            serving: Serving::Keeps { replicas: 2 },
            replacement: Replacement::Restored {
                onto: vec!["node-3".into()],
            },
            data: DataOutcome::NotAtRisk,
            council_keeps_quorum: Some(true),
        };
        let hello = AppAssessment {
            app: crate::meat::types::AppId::new("hello", "default"),
            placed: 3,
            nodes: vec!["node-1".into(), "node-2".into()],
            daemon: false,
            volume: false,
            unknown: None,
            goals: vec![GoalAssessment {
                goal: Goal::SurviveNodeLoss,
                verdict: Verdict::NotMet {
                    reasons: vec![lose_node_1.describe()],
                },
                caveat: None,
            }],
            losses: vec![lose_node_1, lose_node_2],
        };
        let mut other = hello.clone();
        other.app = crate::meat::types::AppId::new("other", "default");
        Assessment {
            unknown: None,
            council: CouncilMargin {
                voters: vec!["node-1".into()],
                answering: vec!["node-1".into()],
                majority: 1,
            },
            apps: vec![hello, other],
        }
    }

    /// #631: `relish inspect` says what losing each node the app runs on
    /// would do, whether its goal holds, and that its node-1 is the
    /// council's lone voter, from the leader's assessment.
    #[tokio::test]
    async fn an_inspection_says_what_losing_each_node_would_do() {
        let (url, server) = three_node_entry("alive").await;
        let inspection = collect(&BunClient::new(&url), "hello").await.unwrap();
        server.abort();

        let output = render(&inspection);
        assert!(
            output.contains(
                "  Node loss: if node-1 dies: it keeps serving on 1 replica, but nothing can be \
                 rescheduled until the council has a majority again, and a minute after the \
                 leader goes each node routes only to the replicas on itself\n"
            ),
            "{output}"
        );
        assert!(
            output.contains(
                "             if node-2 dies: it keeps serving on 2 replicas, and node-3 takes \
                 the replacement\n"
            ),
            "{output}"
        );
        assert!(
            output.contains("  Goal:      survive_node_loss: not met: if node-1 dies"),
            "{output}"
        );
        assert!(
            output.contains(
                "  Council:   losing node-1 takes the council's majority (it needs 1 of its 1 \
                 voter): nothing can be rescheduled until it's back"
            ),
            "{output}"
        );
        let json = serde_json::to_value(&inspection).unwrap();
        let apps = json["resilience"].as_array().unwrap();
        assert_eq!(apps.len(), 1, "{json}");
        assert_eq!(apps[0]["app"]["name"], "hello");
        assert_eq!(json["council"]["majority"], 1);
    }

    /// #631: an assessment the leader couldn't make says why, never a
    /// silent "nothing at risk".
    #[test]
    fn an_unknown_assessment_says_why() {
        let mut inspection = hello_on_a_dead_node(1);
        inspection.resilience = Some(Err(
            "the leader has no fresh evidence from every node (node-3 is dead)".into(),
        ));
        let output = render(&inspection);
        assert!(
            output.contains("  Node loss: unknown (the leader has no fresh evidence from every node (node-3 is dead))"),
            "{output}"
        );
        let json = serde_json::to_value(&inspection).unwrap();
        assert!(json["resilience"].is_null(), "{json}");
        assert!(
            json["resilience_error"]
                .as_str()
                .unwrap()
                .contains("node-3 is dead")
        );
    }

    /// #3258: an app with a replica on a node gossip has reaped is unknown
    /// on its own, naming the node; its goals are unknown with it.
    #[test]
    fn an_app_the_leader_couldnt_assess_says_why() {
        let mut inspection = hello_on_a_dead_node(1);
        let mut assessment = hello_assessment();
        let reason = "node-4 holds a replica but sent no fresh report, so whether it still \
                      runs is unknown";
        assessment.apps[0].unknown = Some(reason.into());
        assessment.apps[0].losses.clear();
        inspection.resilience = Some(Ok(Resilience {
            apps: vec![assessment.apps[0].clone()],
            council: assessment.council,
        }));
        let output = render(&inspection);
        assert!(
            output.contains(&format!("  Node loss: unknown ({reason})\n")),
            "{output}"
        );
        assert!(
            output.contains("  Goal:      survive_node_loss: unknown\n"),
            "{output}"
        );
        assert!(!output.contains("no replica is placed"), "{output}");
        let json = serde_json::to_value(&inspection).unwrap();
        assert_eq!(json["resilience"][0]["unknown"], reason, "{json}");
        assert!(json["resilience_error"].is_null(), "{json}");
    }

    /// A three-node cluster's entry node (node-1). Its own `/v1/status`
    /// holds two of the three replicas, which is all the old `inspect` saw;
    /// node-2 holds the third, and node-3 answers every relay with 502.
    async fn three_node_entry(node_3_state: &'static str) -> (String, tokio::task::JoinHandle<()>) {
        let node_1 = vec![
            instance("default__hello-0", "default"),
            instance("default__hello-1", "default"),
        ];
        let node_2 = vec![instance("default__hello-2", "default")];
        let local = node_1.clone();
        let app = Router::new()
            .route(
                "/v1/status",
                get(move || async move { Json(local.clone()) }),
            )
            .route(
                "/v1/cluster/nodes",
                get(move || async move {
                    Json(vec![
                        member("node-1", "alive", true),
                        member("node-2", "alive", false),
                        member("node-3", node_3_state, false),
                    ])
                }),
            )
            .route("/v1/resilience", get(|| async { Json(hello_assessment()) }))
            .route(
                "/v1/nodes/{node}/relay/v1/diagnostics/apps",
                get(|Path(node): Path<String>| async move {
                    assert_eq!(node, "node-1", "desired state comes from the leader");
                    Json(vec![desired(3, &[("node-1", 2), ("node-2", 1)])])
                }),
            )
            .route(
                "/v1/nodes/{node}/relay/v1/status",
                get(move |Path(node): Path<String>| {
                    let node_1 = node_1.clone();
                    let node_2 = node_2.clone();
                    async move {
                        match node.as_str() {
                            "node-1" => Json(node_1).into_response(),
                            "node-2" => Json(node_2).into_response(),
                            _ => (StatusCode::BAD_GATEWAY, "no answer").into_response(),
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{address}"), server)
    }

    #[tokio::test]
    async fn every_replica_is_listed_with_its_node_not_just_the_local_ones() {
        let (url, server) = three_node_entry("alive").await;
        let inspection = collect(&BunClient::new(&url), "hello").await.unwrap();
        server.abort();

        let output = render(&inspection);
        assert!(
            output.contains("Replicas:  3 desired, 3 running"),
            "{output}"
        );
        for (id, node) in [
            ("default__hello-0", "node-1"),
            ("default__hello-1", "node-1"),
            ("default__hello-2", "node-2"),
        ] {
            assert!(
                output.contains(&format!("Instance: {id}\n  Node:      {node}\n")),
                "{id} on {node} missing:\n{output}"
            );
        }
    }

    #[tokio::test]
    async fn a_node_that_does_not_answer_is_named_instead_of_omitted() {
        let (url, server) = three_node_entry("alive").await;
        let inspection = collect(&BunClient::new(&url), "hello").await.unwrap();
        server.abort();

        let output = render(&inspection);
        assert!(
            output.contains("warning: node node-3 did not answer"),
            "{output}"
        );
        assert!(!output.contains("node node-1 did not answer"), "{output}");
    }

    #[tokio::test]
    async fn a_dead_node_is_marked_and_not_asked() {
        let (url, server) = three_node_entry("dead").await;
        let inspection = collect(&BunClient::new(&url), "hello").await.unwrap();
        server.abort();

        assert!(matches!(
            &inspection.nodes[2].answer,
            NodeAnswer::Down { state } if state == "dead"
        ));
        let output = render(&inspection);
        assert!(
            output.contains("warning: node node-3 is dead; its instances are not listed"),
            "{output}"
        );
        assert_eq!(
            inspection.unreachable,
            BTreeMap::from([("node-3".to_string(), None)]),
            "what's placed on node-3 is unknown"
        );
    }

    /// #2835: `hello` is pinned to node-3, which gossip has declared dead,
    /// so the scheduler records it as short. Its replica may still run
    /// there: it's unknown on its last-known node, not unplaced.
    fn hello_on_a_dead_node(replicas: u32) -> Inspection {
        Inspection {
            name: "hello".to_string(),
            unreachable: BTreeMap::from([("node-3".to_string(), Some(1_800_000_000_000))]),
            resilience: None,
            desired: Ok(vec![DesiredAppEvidence {
                unschedulable: Some(crate::bun::diagnostics::ReportedShortfall {
                    placed: 1,
                    wanted: replicas,
                    reason: crate::meat::types::UnplacedReason::NoLabelMatch.into(),
                }),
                ..desired(replicas, &[("node-3", 1)])
            }]),
            nodes: vec![
                NodeReport {
                    node: "node-1".to_string(),
                    answer: NodeAnswer::Answered(Vec::new()),
                },
                NodeReport {
                    node: "node-3".to_string(),
                    answer: NodeAnswer::Down {
                        state: "dead".to_string(),
                    },
                },
            ],
        }
    }

    #[test]
    fn a_replica_on_a_dead_node_is_unknown_there_not_unplaced() {
        let output = render(&hello_on_a_dead_node(1));
        assert!(
            output.contains("  Replicas:  1 desired, 0 running, 1 unknown\n"),
            "{output}"
        );
        assert!(
            output.contains(
                "  Unknown:   1 replica on node-3, state unknown since 2027-01-15T08:00:00Z \
                 (node unreachable)\n"
            ),
            "{output}"
        );
        assert!(!output.contains("Unplaced:"), "{output}");
    }

    /// What's on node-3 doesn't cover a second replica that has no node,
    /// so the app is still short of a place for that one.
    #[test]
    fn an_app_short_beyond_its_unknown_replicas_is_still_unplaced() {
        let output = render(&hello_on_a_dead_node(2));
        assert!(
            output.contains("  Unknown:   1 replica on node-3"),
            "{output}"
        );
        assert!(
            output.contains("  Unplaced:  placed 1 of 2 replicas"),
            "{output}"
        );
    }

    #[test]
    fn an_inspection_as_json_names_its_unknown_replicas() {
        let json: serde_json::Value = serde_json::from_str(
            &crate::relish::output::format_output(
                &hello_on_a_dead_node(1),
                crate::relish::OutputFormat::Json,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            json["unseen"],
            serde_json::json!([{
                "namespace": "default",
                "node": "node-3",
                "replicas": 1,
                "since_unix_ms": 1_800_000_000_000_u64,
            }])
        );
    }

    #[test]
    fn missing_replicas_show_as_fewer_running_than_desired() {
        let inspection = Inspection {
            name: "hello".to_string(),
            unreachable: BTreeMap::new(),
            resilience: None,
            desired: Ok(vec![desired(3, &[("node-1", 3)])]),
            nodes: vec![NodeReport {
                node: "node-1".to_string(),
                answer: NodeAnswer::Answered(vec![
                    instance("default__hello-0", "default"),
                    InstanceStatus {
                        state: "failed".to_string(),
                        ..instance("default__hello-1", "default")
                    },
                ]),
            }],
        };

        let output = render(&inspection);
        assert!(
            output.contains("Replicas:  3 desired, 1 running"),
            "{output}"
        );
        assert!(output.contains("Placed:    node-1 3"), "{output}");
    }

    /// #326: an app its namespace quota keeps off every node says so,
    /// instead of just showing nothing running.
    #[test]
    fn an_over_quota_app_says_why_it_is_not_placed() {
        let inspection = Inspection {
            name: "hello".to_string(),
            unreachable: BTreeMap::new(),
            resilience: None,
            desired: Ok(vec![DesiredAppEvidence {
                blocked: Some(
                    crate::meat::quota::QuotaError::CpuExceeded {
                        namespace: "default".to_string(),
                        current: 0,
                        requested: 1600,
                        limit: 1000,
                    }
                    .into(),
                ),
                scheduled_replicas: 0,
                ..desired(2, &[])
            }]),
            nodes: vec![NodeReport {
                node: "node-1".to_string(),
                answer: NodeAnswer::Answered(Vec::new()),
            }],
        };

        let output = render(&inspection);
        assert!(
            output.contains("Replicas:  2 desired, 0 running"),
            "{output}"
        );
        assert!(
            output.contains(
                "  Blocked:   namespace \"default\" would exceed CPU quota: 0+1600 > 1000m\n"
            ),
            "{output}"
        );
    }

    /// #702: a short app says how much of it is placed and why.
    #[test]
    fn a_short_app_says_how_much_is_placed_and_why() {
        let inspection = Inspection {
            name: "hello".to_string(),
            unreachable: BTreeMap::new(),
            resilience: None,
            desired: Ok(vec![DesiredAppEvidence {
                unschedulable: Some(crate::bun::diagnostics::ReportedShortfall {
                    placed: 1,
                    wanted: 3,
                    reason: crate::meat::types::UnplacedReason::NoLabelMatch.into(),
                }),
                ..desired(3, &[("node-1", 1)])
            }]),
            nodes: vec![NodeReport {
                node: "node-1".to_string(),
                answer: NodeAnswer::Answered(Vec::new()),
            }],
        };

        let output = render(&inspection);
        assert!(
            output.contains(
                "  Unplaced:  placed 1 of 3 replicas: no ready node has its required labels\n"
            ),
            "{output}"
        );
    }

    /// #423: a volume app waiting for its home node says which node.
    #[test]
    fn a_volume_app_waiting_for_its_home_node_says_so() {
        let inspection = Inspection {
            name: "hello".to_string(),
            unreachable: BTreeMap::new(),
            resilience: None,
            desired: Ok(vec![DesiredAppEvidence {
                volume_home_problem: VolumeHomeProblem::Problem(HomeProblem::new(
                    0,
                    "node-2",
                    HomeProblemCode::Away,
                )),
                ..desired(1, &[("node-2", 1)])
            }]),
            nodes: vec![NodeReport {
                node: "node-1".to_string(),
                answer: NodeAnswer::Answered(Vec::new()),
            }],
        };

        let output = render(&inspection);
        assert!(
            output.contains(
                "  Waiting:   for node-2, which holds its volume: it is out of the cluster\n"
            ),
            "{output}"
        );
    }

    /// #3485: every reason, the one this release doesn't know, and a leader
    /// that can't say yet.
    #[test]
    fn inspect_gives_every_reason_an_app_waits_for_its_volumes_node() {
        let waiting = |problem| {
            render(&Inspection {
                name: "hello".to_string(),
                unreachable: BTreeMap::new(),
                resilience: None,
                desired: Ok(vec![DesiredAppEvidence {
                    volume_home_problem: problem,
                    ..desired(1, &[])
                }]),
                nodes: vec![NodeReport {
                    node: "node-1".to_string(),
                    answer: NodeAnswer::Answered(Vec::new()),
                }],
            })
        };
        for code in [
            HomeProblemCode::Away,
            HomeProblemCode::LabelsUnheard,
            HomeProblemCode::LabelsDiffer,
            HomeProblemCode::Unreported,
            HomeProblemCode::NotReady,
            HomeProblemCode::Cordoned,
            HomeProblemCode::NoRoom,
            HomeProblemCode::Other("disk_failing".to_string()),
        ] {
            let problem = HomeProblem::new(0, "node-2", code);
            let line = format!(
                "  Waiting:   for node-2, which holds its volume: {}\n",
                problem.message
            );
            let output = waiting(VolumeHomeProblem::Problem(problem));
            assert!(output.contains(&line), "{output}");
        }
        let output = waiting(VolumeHomeProblem::Unknown);
        assert!(
            output.contains("  Waiting:   may wait for the node that holds its volume"),
            "{output}"
        );
        assert!(!waiting(VolumeHomeProblem::None).contains("Waiting:"));
    }

    /// #3454: one waiting to hear its home's labels says that.
    #[test]
    fn a_volume_app_waiting_for_its_homes_labels_says_so() {
        let inspection = Inspection {
            name: "hello".to_string(),
            unreachable: BTreeMap::new(),
            resilience: None,
            desired: Ok(vec![DesiredAppEvidence {
                volume_home_problem: VolumeHomeProblem::Problem(HomeProblem {
                    for_secs: 4,
                    ..HomeProblem::new(0, "node-2", HomeProblemCode::LabelsUnheard)
                }),
                ..desired(1, &[])
            }]),
            nodes: vec![NodeReport {
                node: "node-1".to_string(),
                answer: NodeAnswer::Answered(Vec::new()),
            }],
        };
        let output = render(&inspection);
        assert!(
            output.contains(
                "  Waiting:   for node-2, which holds its volume: it hasn't said yet which labels \
                 it has (for at least 4s)\n"
            ),
            "{output}"
        );
    }

    /// A failover the leader leaves to a person is "by hand only"; one
    /// `relish volumes failover` would refuse as well says that instead.
    #[test]
    fn a_failover_refused_by_hand_too_is_not_called_by_hand_only() {
        let with = |no_failover: Option<&str>| {
            render(&Inspection {
                name: "hello".to_string(),
                unreachable: BTreeMap::new(),
                desired: Ok(vec![DesiredAppEvidence {
                    standby: Some(crate::standby::evidence::StandbyEvidence {
                        node: Some("node-2".to_string()),
                        state: crate::standby::StandbyState::Current,
                        max_loss_secs: 300,
                        copy_age_secs: Some(130),
                        reason: None,
                        fits: true,
                        seeding_for_secs: None,
                        new_volume: None,
                        withheld: Some("node-1 is cordoned".to_string()),
                        failover_stuck: None,
                        home_silent_secs: Some(90),
                        whole_copy: None,
                        no_failover: no_failover.map(str::to_string),
                    }),
                    ..desired(1, &[("node-1", 1)])
                }]),
                nodes: Vec::new(),
                resilience: None,
            })
        };
        let by_hand = with(None);
        assert!(
            by_hand.contains("Failover:  by hand only now: node-1 is cordoned"),
            "{by_hand}"
        );
        assert!(
            by_hand.contains("copy 2m 10s old when its node was last heard from"),
            "{by_hand}"
        );
        let refused = with(Some("node-2 can't stop the app"));
        assert!(
            refused.contains("Failover:  not now, by itself or by hand: node-2 can't stop the app"),
            "{refused}"
        );
        assert!(!refused.contains("by hand only"), "{refused}");
    }

    /// #2114: an app with a standby says where its copy is and how old,
    /// against the window it states.
    #[test]
    fn a_standby_app_says_where_its_copy_is_and_how_old() {
        let inspection = Inspection {
            name: "hello".to_string(),
            unreachable: BTreeMap::new(),
            desired: Ok(vec![DesiredAppEvidence {
                standby: Some(crate::standby::evidence::StandbyEvidence {
                    node: Some("node-2".to_string()),
                    state: crate::standby::StandbyState::Current,
                    max_loss_secs: 300,
                    copy_age_secs: Some(130),
                    reason: None,
                    fits: false,
                    seeding_for_secs: None,
                    new_volume: None,
                    withheld: None,
                    failover_stuck: None,
                    home_silent_secs: None,
                    whole_copy: None,
                    no_failover: None,
                }),
                ..desired(1, &[("node-1", 1)])
            }]),
            nodes: vec![NodeReport {
                node: "node-1".to_string(),
                answer: NodeAnswer::Answered(Vec::new()),
            }],
            resilience: None,
        };

        let output = render(&inspection);
        assert!(
            output.contains(
                "  Standby:   standby on node-2, copy 2m 10s old (max_loss 5m); the app wouldn't \
                 fit there today\n"
            ),
            "{output}"
        );
    }

    /// #3309: a volume app a council recovery holds says why it isn't
    /// running, and the two ways out.
    #[test]
    fn a_volume_app_held_after_a_recovery_says_why_and_how_to_start_it() {
        let inspection = Inspection {
            name: "hello".to_string(),
            unreachable: BTreeMap::new(),
            desired: Ok(vec![DesiredAppEvidence {
                volume_held_on: vec!["node-01".to_string()],
                ..desired(1, &[("node-01", 1)])
            }]),
            nodes: vec![NodeReport {
                node: "node-01".to_string(),
                answer: NodeAnswer::Answered(Vec::new()),
            }],
            resilience: None,
        };

        let output = render(&inspection);
        assert!(
            output.contains(
                "  Held:      after the council recovery, node-01 starts it only on the volume \
                 it had there; restore it (relish stop hello, then relish snapshot restore \
                 hello --from URL --to node-01, then relish apply), or start it empty \
                 (relish stop hello, then relish apply)\n"
            ),
            "{output}"
        );
    }

    #[test]
    fn unknown_desired_state_is_said_not_guessed() {
        let inspection = Inspection {
            name: "hello".to_string(),
            unreachable: BTreeMap::new(),
            resilience: None,
            desired: Err("council unavailable".to_string()),
            nodes: vec![NodeReport {
                node: STANDALONE_NODE.to_string(),
                answer: NodeAnswer::Answered(vec![instance("default__hello-0", "default")]),
            }],
        };

        let output = render(&inspection);
        assert!(
            output.contains("Replicas:  1 running; desired unknown (council unavailable)"),
            "{output}"
        );
        assert!(output.contains("  Node:      local\n"), "{output}");
    }

    #[test]
    fn an_app_nobody_runs_or_wants_says_so() {
        let inspection = Inspection {
            name: "hello".to_string(),
            unreachable: BTreeMap::new(),
            resilience: None,
            desired: Ok(Vec::new()),
            nodes: vec![NodeReport {
                node: "node-1".to_string(),
                answer: NodeAnswer::Answered(Vec::new()),
            }],
        };

        assert_eq!(render(&inspection), "no instances found for hello\n");
    }

    #[tokio::test]
    async fn a_standalone_agent_answers_for_itself() {
        let app = Router::new()
            .route(
                "/v1/status",
                get(|| async { Json(vec![instance("default__hello-0", "default")]) }),
            )
            .route(
                "/v1/cluster/nodes",
                get(|| async { Json(Vec::<NodeStatus>::new()) }),
            )
            .route(
                "/v1/diagnostics/apps",
                get(|| async { Json(vec![desired(1, &[])]) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let inspection = collect(&BunClient::new(&format!("http://{address}")), "hello")
            .await
            .unwrap();
        server.abort();

        let output = render(&inspection);
        assert!(
            output.contains("Replicas:  1 desired, 1 running"),
            "{output}"
        );
        assert!(output.contains("  Node:      local\n"), "{output}");
    }

    /// `-o json` gives each node's answer: its instances of the app (not the
    /// other apps it runs), or why it has none listed.
    #[test]
    fn an_inspection_as_json_lists_each_nodes_answer() {
        let mut other = instance("default__other-0", "default");
        other.app_name = "other".to_string();
        let inspection = Inspection {
            name: "hello".to_string(),
            unreachable: BTreeMap::new(),
            resilience: None,
            desired: Ok(vec![desired(3, &[("node-1", 2), ("node-2", 1)])]),
            nodes: vec![
                NodeReport {
                    node: "node-1".to_string(),
                    answer: NodeAnswer::Answered(vec![
                        instance("default__hello-0", "default"),
                        other,
                    ]),
                },
                NodeReport {
                    node: "node-2".to_string(),
                    answer: NodeAnswer::Silent {
                        reason: "timed out after 10s".to_string(),
                    },
                },
                NodeReport {
                    node: "node-3".to_string(),
                    answer: NodeAnswer::Down {
                        state: "dead".to_string(),
                    },
                },
            ],
        };
        insta::assert_snapshot!(
            crate::relish::output::format_output(&inspection, crate::relish::OutputFormat::Json)
                .unwrap()
        );
    }

    #[test]
    fn an_inspection_without_desired_state_says_why_in_json() {
        let inspection = Inspection {
            name: "hello".to_string(),
            unreachable: BTreeMap::new(),
            resilience: None,
            desired: Err("council unreachable".to_string()),
            nodes: Vec::new(),
        };
        let json: serde_json::Value = serde_json::from_str(
            &crate::relish::output::format_output(&inspection, crate::relish::OutputFormat::Json)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(json["desired"], serde_json::Value::Null);
        assert_eq!(json["desired_error"], "council unreachable");
    }

    /// #632: an app's last rehearsal is one line under its replicas.
    #[test]
    fn an_apps_last_rehearsal_is_one_line() {
        let line = super::describe_rehearsal(&crate::rehearsal::LastRehearsal {
            id: "5f0c2a9d".into(),
            started_at_unix_ms: 1_766_829_731_000,
            finished_at_unix_ms: None,
            recovery_point_unix_ms: Some(1_766_804_400_000),
            outcome: crate::rehearsal::LastOutcome::Failed {
                code: "wrong_key".into(),
                reason: "sealed under another key".into(),
            },
            cleanup: crate::rehearsal::LastCleanup::Confirmed,
        });
        assert_eq!(
            line,
            "failed (wrong_key), started 2025-12-27T10:02:11Z, recovery point \
             2025-12-27T03:00:00Z; scratch copy removed (rehearsal 5f0c2a9d)"
        );
    }
}
