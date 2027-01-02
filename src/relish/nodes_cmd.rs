//! `relish nodes`: one row per node, problems first.
//!
//! Gossip's view of each node (its state, whether it votes or leads), what
//! the node says about itself (`/v1/cluster/summary/node`: the version it
//! runs, its CPU, memory and fullest data disk) and what the scheduler has
//! committed on it (`/v1/cluster/capacity`).

use std::fmt::Write as _;

use serde::Serialize;

use super::apps_cmd::ask_each_node;
use super::client::BunClient;
use super::{OutputFormat, RelishError};
use crate::bun::agent::NodeStatus;
use crate::bun::summary::{ClusterCapacity, DISK_PRESSURE_PERCENT, NodeCapacity, NodeSummary};
use crate::cluster::cordon::NodeCordon;

/// One node, as `relish nodes` lists it.
#[derive(Debug, Clone, Serialize)]
pub struct NodeRow {
    /// Gossip's view: name, addresses, state, council seat, labels.
    #[serde(flatten)]
    pub status: NodeStatus,
    /// The version the node runs, when it answered.
    pub version: Option<String>,
    /// The node's CPU use, percent.
    pub cpu_percent: Option<f64>,
    /// The node's memory use, percent.
    pub memory_percent: Option<f64>,
    /// Its fullest data path, percent.
    pub disk_percent: Option<f64>,
    /// What the scheduler has committed on it, when the leader said.
    pub allocated: Option<NodeCapacity>,
    /// Whether the cordon record holds it, for any reason (#2106).
    pub cordoned: bool,
    /// Every reason it's cordoned for, with who set each.
    pub cordoned_by: Vec<NodeCordon>,
    /// Whether a data path is at or above the disk-pressure threshold.
    pub disk_pressure: bool,
    /// Why the node's own answer is missing, when it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unanswered: Option<String>,
}

impl NodeRow {
    /// Whether the row needs looking at: not alive, cordoned, under disk
    /// pressure, or silent.
    pub fn is_unhealthy(&self) -> bool {
        self.status.state != "alive"
            || self.cordoned
            || self.disk_pressure
            || self.unanswered.is_some()
    }
}

/// Run `relish nodes` against the configured endpoint.
pub async fn run(unhealthy: bool, output: OutputFormat) -> Result<(), RelishError> {
    run_with_client(unhealthy, output, &BunClient::default_local()).await
}

/// Run `relish nodes` with an explicit client.
pub async fn run_with_client(
    unhealthy: bool,
    output: OutputFormat,
    client: &BunClient,
) -> Result<(), RelishError> {
    let nodes = client.nodes().await?;
    // A standalone node has no cluster nodes: say so to a person, and hand
    // a script the empty list it can parse (#2012).
    if nodes.is_empty() {
        if output == OutputFormat::Human {
            println!("no cluster nodes (single-node mode)");
            return Ok(());
        }
        return print_rows(&[], output);
    }
    let (mut rows, allocations_error) = rows_for(client, nodes).await;
    if let Some(error) = allocations_error {
        eprintln!("warning: allocations unavailable: {error}");
    }
    if unhealthy {
        rows.retain(NodeRow::is_unhealthy);
    }
    print_rows(&rows, output)
}

/// Every node's row, as `relish nodes` and the terminal UI's nodes view
/// show it: gossip's `nodes`, each node's own summary and the leader's
/// allocations. The second value says why the allocations are missing,
/// when they are; the rows then show `-` for them.
pub async fn fetch_rows(client: &BunClient) -> Result<(Vec<NodeRow>, Option<String>), RelishError> {
    let nodes = client.nodes().await?;
    if nodes.is_empty() {
        return Ok((Vec::new(), None));
    }
    Ok(rows_for(client, nodes).await)
}

async fn rows_for(client: &BunClient, nodes: Vec<NodeStatus>) -> (Vec<NodeRow>, Option<String>) {
    let (capacity, (shares, unanswered)) = tokio::join!(
        client.cluster_capacity(),
        ask_each_node(
            client,
            &nodes,
            |node| async move { node.node_summary().await }
        ),
    );
    let (capacity, allocations_error) = match capacity {
        Ok(capacity) => (Some(capacity), None),
        Err(error) => (None, Some(error.to_string())),
    };
    let shares: Vec<NodeSummary> = shares.into_iter().map(|(_, share)| share).collect();
    (
        node_rows(nodes, &shares, &unanswered, capacity.as_ref()),
        allocations_error,
    )
}

fn print_rows(rows: &[NodeRow], output: OutputFormat) -> Result<(), RelishError> {
    match output {
        OutputFormat::Human => print!("{}", render_nodes(rows)),
        OutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(rows).map_err(RelishError::SerialiseJson)?
        ),
        OutputFormat::Yaml => print!(
            "{}",
            yaml_serde::to_string(rows).map_err(RelishError::SerialiseYaml)?
        ),
    }
    Ok(())
}

/// One row per node, problems first, then by name.
pub fn node_rows(
    nodes: Vec<NodeStatus>,
    shares: &[NodeSummary],
    unanswered: &[(String, String)],
    capacity: Option<&ClusterCapacity>,
) -> Vec<NodeRow> {
    let mut rows: Vec<NodeRow> = nodes
        .into_iter()
        .map(|status| {
            let share = shares.iter().find(|s| s.node == status.node_id);
            let allocated = capacity
                .and_then(|c| c.nodes.iter().find(|n| n.node == status.node_id))
                .cloned();
            let usage = share.map(|s| &s.usage);
            let disk_percent = share.and_then(|s| s.data_disk_percent);
            let unanswered = unanswered
                .iter()
                .find(|(node, _)| *node == status.node_id)
                .map(|(_, why)| why.clone());
            NodeRow {
                version: share.map(|s| s.version.clone()),
                cpu_percent: usage.and_then(|u| u.cpu_percent),
                memory_percent: usage
                    .and_then(|u| ratio(u.memory_used_bytes, u.memory_total_bytes)),
                disk_percent,
                // #3215: from the record, reporting or not. A node the OS
                // rollout holds through its reboot may not have reported
                // since, and it's still cordoned.
                cordoned: capacity.is_some_and(|c| !c.cordons_of(&status.node_id).is_empty()),
                cordoned_by: capacity
                    .map(|c| c.cordons_of(&status.node_id).to_vec())
                    .unwrap_or_default(),
                disk_pressure: disk_percent.is_some_and(|p| p >= DISK_PRESSURE_PERCENT),
                allocated,
                unanswered,
                status,
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        b.is_unhealthy()
            .cmp(&a.is_unhealthy())
            .then_with(|| a.status.node_id.cmp(&b.status.node_id))
    });
    rows
}

fn ratio(used: Option<f64>, total: Option<f64>) -> Option<f64> {
    match (used, total) {
        (Some(used), Some(total)) if total > 0.0 => Some(used / total * 100.0),
        _ => None,
    }
}

fn percent(value: Option<f64>) -> String {
    match value {
        Some(value) => format!("{value:.0}%"),
        None => "-".to_string(),
    }
}

fn allocated_cell(allocated: Option<&NodeCapacity>) -> String {
    let Some(a) = allocated else {
        return "-".to_string();
    };
    let share = |used: u64, total: u64| {
        if total == 0 {
            "-".to_string()
        } else {
            format!("{:.0}%", used as f64 / total as f64 * 100.0)
        }
    };
    format!(
        "cpu {} mem {}",
        share(a.cpu_allocated_millicores, a.cpu_total_millicores),
        share(a.memory_allocated_mb, a.memory_total_mb)
    )
}

/// The state column: gossip's word, with a cordon or disk pressure after it.
fn state_cell(row: &NodeRow) -> String {
    let mut state = row.status.state.clone();
    if row.cordoned {
        state.push_str(",cordoned");
    }
    if row.disk_pressure {
        state.push_str(",disk");
    }
    state
}

/// The `relish nodes` column headings, which the terminal UI's nodes view
/// shares. CPU, MEM and DISK (indexes 6 to 8) are right-aligned numbers.
pub const COLUMNS: [&str; 10] = [
    "NODE",
    "ADDRESS",
    "STATE",
    "COUNCIL",
    "LEADER",
    "VERSION",
    "CPU",
    "MEM",
    "DISK",
    "ALLOCATED",
];

/// One row's cells, in [`COLUMNS`] order.
pub fn row_cells(row: &NodeRow) -> [String; 10] {
    [
        row.status.node_id.clone(),
        row.status.address.clone(),
        state_cell(row),
        if row.status.is_council { "yes" } else { "-" }.to_string(),
        if row.status.is_leader { "yes" } else { "-" }.to_string(),
        row.version.clone().unwrap_or_else(|| "-".to_string()),
        percent(row.cpu_percent),
        percent(row.memory_percent),
        percent(row.disk_percent),
        allocated_cell(row.allocated.as_ref()),
    ]
}

/// Lay out a heading or a row of cells in the `relish nodes` table.
fn format_line<S: AsRef<str>>(cells: &[S; 10]) -> String {
    let [
        node,
        address,
        state,
        council,
        leader,
        version,
        cpu,
        memory,
        disk,
        allocated,
    ] = cells.each_ref().map(AsRef::as_ref);
    format!(
        "{node:<20} {address:<22} {state:<16} {council:<8} {leader:<7} {version:<10} {cpu:>5} {memory:>5} {disk:>5}  {allocated}"
    )
}

/// The `relish nodes` table, then a line for each node a rollout cordoned
/// and each node that didn't answer.
pub fn render_nodes(rows: &[NodeRow]) -> String {
    if rows.is_empty() {
        return "no nodes match\n".to_string();
    }
    let mut out = format_line(&COLUMNS);
    out.push('\n');
    for row in rows {
        let _ = writeln!(out, "{}", format_line(&row_cells(row)));
    }
    let cordoned: Vec<&NodeRow> = rows.iter().filter(|r| !r.cordoned_by.is_empty()).collect();
    if !cordoned.is_empty() {
        out.push('\n');
        for row in cordoned {
            let _ = writeln!(
                out,
                "{}",
                cordon_line(&row.status.node_id, &row.cordoned_by)
            );
        }
    }
    let silent: Vec<&NodeRow> = rows.iter().filter(|r| r.unanswered.is_some()).collect();
    if !silent.is_empty() {
        out.push('\n');
        for row in silent {
            let _ = writeln!(
                out,
                "{} didn't answer: {}",
                row.status.node_id,
                row.unanswered.as_deref().unwrap_or_default()
            );
        }
    }
    let unheard: Vec<&NodeRow> = rows.iter().filter(|r| r.status.labels_unheard).collect();
    if !unheard.is_empty() {
        out.push('\n');
        for row in unheard {
            let _ = writeln!(
                out,
                "{} hasn't said yet which labels it has, so no app that requires one starts there",
                row.status.node_id
            );
        }
    }
    out
}

/// One line for a cordoned node: every reason, who set each and when, and
/// the commands that say more.
pub(crate) fn cordon_line(node: &str, marks: &[NodeCordon]) -> String {
    let mut commands: Vec<&str> = marks.iter().map(|mark| mark.reason.describe().1).collect();
    commands.dedup();
    format!(
        "{node} is cordoned by {}: it takes no new work ({})",
        cordon_reasons(marks),
        commands.join(", ")
    )
}

/// A cordon's reasons with who set each and when: `an operator (set by
/// alice at 2026-12-19T10:00:00Z) and by the OS rollout (set by OS rollout
/// os-1 at ...)`. `relish wtf` names them in the same words (#656).
pub(crate) fn cordon_reasons(marks: &[NodeCordon]) -> String {
    let reasons: Vec<String> = marks
        .iter()
        .map(|mark| {
            let (what, _) = mark.reason.describe();
            let seconds = mark.set_at_unix_ms / 1000;
            let when = super::commands::rfc3339(seconds).unwrap_or_else(|| seconds.to_string());
            format!("{what} (set by {} at {when})", mark.set_by)
        })
        .collect();
    reasons.join(" and by ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bun::summary::{NodeCouncilView, NodeUsage};
    use crate::cluster::cordon::CordonReason;

    fn member(name: &str, state: &str, leader: bool) -> NodeStatus {
        NodeStatus {
            unreachable_since_unix_ms: None,
            labels_unheard: false,
            node_id: name.to_string(),
            address: format!("10.0.0.{}:7946", name.trim_start_matches("node-")),
            api_address: None,
            state: state.to_string(),
            incarnation: 1,
            is_council: true,
            is_leader: leader,
            labels: Default::default(),
        }
    }

    fn share(name: &str, cpu: f64, disk: f64) -> NodeSummary {
        NodeSummary {
            node: name.to_string(),
            version: "0.2.8".to_string(),
            profile: crate::config::node::NodeProfile::Standard,
            council: NodeCouncilView::default(),
            apps: Vec::new(),
            newest_log_unix_ms: None,
            usage: NodeUsage {
                newest_sample_unix_ms: Some(1),
                cpu_percent: Some(cpu),
                memory_used_bytes: Some(4.0),
                memory_total_bytes: Some(16.0),
                disk_used_bytes: None,
                disk_total_bytes: None,
            },
            data_disk_percent: Some(disk),
            faults: Vec::new(),
            alerts: Vec::new(),
            certificate_not_after: None,
        }
    }

    fn mark(reason: CordonReason, set_by: &str) -> NodeCordon {
        NodeCordon {
            reason,
            set_by: set_by.to_string(),
            // 19 December 2026, 10:00 UTC.
            set_at_unix_ms: 1_797_674_400_000,
        }
    }

    /// #2106: a node cordoned for two reasons names both, with who set
    /// each, on one line.
    #[test]
    fn a_node_cordoned_for_two_reasons_names_both() {
        let line = cordon_line(
            "node-2",
            &[
                mark(CordonReason::Operator, "alice"),
                mark(CordonReason::Fault, "node-drain fault 3"),
            ],
        );
        assert_eq!(
            line,
            "node-2 is cordoned by an operator (set by alice at 2026-12-19T10:00:00Z) and by \
             a node-drain fault (set by node-drain fault 3 at 2026-12-19T10:00:00Z): it takes no \
             new work (relish nodes, relish fault list)"
        );
    }

    fn capacity(name: &str, cordoned_by: Vec<NodeCordon>) -> NodeCapacity {
        NodeCapacity {
            node: name.to_string(),
            cpu_allocated_millicores: 3_000,
            cpu_total_millicores: 4_000,
            memory_allocated_mb: 2_048,
            memory_total_mb: 8_192,
            gpu_allocated: 0,
            gpu_total: 0,
            cordoned: !cordoned_by.is_empty(),
            cordoned_by,
            report_age_ms: None,
        }
    }

    fn fixture() -> Vec<NodeRow> {
        node_rows(
            vec![
                member("node-1", "alive", true),
                member("node-2", "alive", false),
                member("node-3", "suspect", false),
                member("node-4", "alive", false),
            ],
            &[
                share("node-1", 34.0, 40.0),
                share("node-2", 81.0, 91.0),
                share("node-4", 12.0, 20.0),
            ],
            &[("node-3".to_string(), "no answer in 3 s".to_string())],
            Some(&ClusterCapacity {
                nodes: vec![
                    capacity("node-1", Vec::new()),
                    capacity("node-2", Vec::new()),
                    capacity("node-4", vec![mark(CordonReason::Upgrade, "upgrade up-1")]),
                ],
                not_reporting: vec!["node-3".to_string()],
                not_reporting_cordons: Default::default(),
            }),
        )
    }

    #[test]
    fn nodes_show_version_usage_and_allocation_with_problems_first() {
        let rows = fixture();
        let order: Vec<&str> = rows.iter().map(|r| r.status.node_id.as_str()).collect();
        assert_eq!(order, ["node-2", "node-3", "node-4", "node-1"]);
        insta::assert_snapshot!(render_nodes(&rows));
    }

    /// #3454: a node that hasn't said which labels it has isn't shown as one
    /// without any, in the table or to a script.
    #[test]
    fn a_node_whose_labels_are_unheard_says_so() {
        let mut silent = member("node-2", "alive", false);
        silent.labels_unheard = true;
        let members = vec![member("node-1", "alive", true), silent];
        let rows = node_rows(members, &[], &[], None);
        let table = render_nodes(&rows);
        assert!(
            table.contains("node-2 hasn't said yet which labels it has"),
            "{table}"
        );
        assert!(!table.contains("node-1 hasn't said"), "{table}");
        let value = serde_json::to_value(&rows).unwrap();
        let of = |name: &str| {
            let rows = value.as_array().unwrap();
            rows.iter()
                .find(|row| row["node_id"] == name)
                .unwrap()
                .clone()
        };
        assert_eq!(of("node-2")["labels_unheard"], true);
        assert!(of("node-1").get("labels_unheard").is_none());
    }

    #[test]
    fn unhealthy_means_not_alive_cordoned_under_disk_pressure_or_silent() {
        let rows: Vec<NodeRow> = fixture()
            .into_iter()
            .filter(NodeRow::is_unhealthy)
            .collect();
        let names: Vec<&str> = rows.iter().map(|r| r.status.node_id.as_str()).collect();
        assert_eq!(names, ["node-2", "node-3", "node-4"]);
    }

    #[test]
    fn json_keeps_gossips_fields_and_adds_the_new_ones() {
        let rows = fixture();
        let value = serde_json::to_value(&rows).unwrap();
        assert_eq!(value[0]["node_id"], "node-2");
        assert_eq!(value[0]["state"], "alive");
        assert_eq!(value[0]["version"], "0.2.8");
        assert_eq!(value[0]["disk_pressure"], true);
        assert_eq!(value[0]["memory_percent"], 25.0);
        assert_eq!(value[1]["unanswered"], "no answer in 3 s");
    }

    /// #2119: a node an OS rollout is draining says so, in the table and
    /// in what a script reads.
    fn os_rollout_fixture() -> Vec<NodeRow> {
        node_rows(
            vec![
                member("node-1", "alive", true),
                member("node-2", "alive", false),
            ],
            &[share("node-1", 34.0, 40.0), share("node-2", 12.0, 20.0)],
            &[],
            Some(&ClusterCapacity {
                nodes: vec![
                    capacity("node-1", Vec::new()),
                    capacity(
                        "node-2",
                        vec![mark(CordonReason::OsRollout, "OS rollout os-1")],
                    ),
                ],
                not_reporting: Vec::new(),
                not_reporting_cordons: Default::default(),
            }),
        )
    }

    #[test]
    fn a_node_the_os_rollout_cordoned_says_so() {
        let rows = os_rollout_fixture();
        assert!(rows[0].is_unhealthy(), "a cordoned node needs looking at");
        assert_eq!(
            rows[0].cordoned_by,
            [mark(CordonReason::OsRollout, "OS rollout os-1")]
        );
        insta::assert_snapshot!(render_nodes(&rows));
    }

    /// #3215: a node the OS rollout is updating, back in gossip after its
    /// reboot but with no fresh report yet, is still cordoned, and the
    /// table says so: the capacity view lists its marks beside
    /// `not_reporting`. It used to read as a plain `alive` node.
    #[test]
    fn a_node_the_os_rollout_holds_reads_cordoned_before_it_reports_again() {
        let rows = node_rows(
            vec![
                member("node-1", "alive", true),
                member("node-2", "alive", false),
            ],
            &[share("node-1", 34.0, 40.0), share("node-2", 12.0, 20.0)],
            &[],
            Some(&ClusterCapacity {
                nodes: vec![capacity("node-1", Vec::new())],
                not_reporting: vec!["node-2".to_string()],
                not_reporting_cordons: std::collections::BTreeMap::from([(
                    "node-2".to_string(),
                    vec![mark(CordonReason::OsRollout, "OS rollout os-1")],
                )]),
            }),
        );
        assert_eq!(rows[0].status.node_id, "node-2");
        assert!(rows[0].cordoned);
        assert_eq!(
            rows[0].cordoned_by,
            [mark(CordonReason::OsRollout, "OS rollout os-1")]
        );
        assert_eq!(rows[0].allocated, None, "no fresh report, no allocation");
        let table = render_nodes(&rows);
        assert!(table.contains("alive,cordoned"), "{table}");
        assert!(
            table.contains("node-2 is cordoned by the OS rollout"),
            "{table}"
        );
    }

    #[test]
    fn json_and_yaml_name_the_os_rollout_cordon() {
        let rows = os_rollout_fixture();
        let value = serde_json::to_value(&rows).unwrap();
        assert_eq!(value[0]["node_id"], "node-2");
        assert_eq!(value[0]["cordoned"], true);
        let marks = serde_json::json!([{
            "reason": "os_rollout",
            "set_by": "OS rollout os-1",
            "set_at_unix_ms": 1_797_674_400_000_u64,
        }]);
        assert_eq!(value[0]["cordoned_by"], marks);
        assert_eq!(value[0]["allocated"]["cordoned_by"], marks);
        assert_eq!(value[1]["cordoned_by"], serde_json::json!([]));
        insta::assert_snapshot!(yaml_serde::to_string(&rows).unwrap());
    }

    #[tokio::test]
    async fn nodes_returns_agent_unreachable() {
        let err = run_with_client(
            false,
            OutputFormat::Human,
            &BunClient::new("http://127.0.0.1:1"),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, RelishError::AgentUnreachable { .. }),
            "got: {err:?}"
        );
    }
}
