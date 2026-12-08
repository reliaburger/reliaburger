//! `relish volumes`: every managed volume on every node, and whether an app
//! still claims it; `relish volumes delete` removes one that no app does
//! (#2121).
//!
//! `relish stop` and `relish delete` keep an app's managed volumes on
//! purpose. This is the one way to remove one: by app, mount path and node,
//! one volume at a time. The node that holds the volume makes the final
//! call: it refuses while any app still claims the copy.

use std::fmt::Write as _;
use std::time::Duration;

use serde::Serialize;

use super::client::BunClient;
use super::{OutputFormat, RelishError};
use crate::bun::diagnostics::DesiredAppEvidence;
use crate::bun::volume_retirement::{NodeVolumes, VolumeOwnership, VolumeRemoval};
use crate::grill::volume::ManagedVolumeRecord;

/// How long each node gets to list its volumes. Sizing a volume walks its
/// files, so this is longer than a status read.
const NODE_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether an app still claims a volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VolumeState {
    /// An app uses it, or may: removal is refused.
    InUse,
    /// No app claims it: `relish volumes delete` may remove it.
    Orphaned,
    /// A removal started and didn't finish: run it again.
    Removing,
}

/// One managed volume on one node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VolumeRow {
    /// The node that holds it.
    pub node: String,
    /// What the node records about it.
    #[serde(flatten)]
    pub volume: ManagedVolumeRecord,
    /// Whether an app still claims it.
    pub state: VolumeState,
    /// Why, in a sentence.
    pub reason: String,
}

/// The rows, and the nodes that didn't answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct VolumeListing {
    /// One row per volume, by node, namespace, app and mount path.
    pub volumes: Vec<VolumeRow>,
    /// Nodes that didn't list their volumes, with why.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unanswered: Vec<NodeUnanswered>,
}

/// A node that didn't list its volumes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeUnanswered {
    /// The node.
    pub node: String,
    /// Why not.
    pub reason: String,
}

/// Classify each node's volumes against the desired state.
pub fn classify(nodes: Vec<NodeVolumes>, desired: &[DesiredAppEvidence]) -> Vec<VolumeRow> {
    let mut rows: Vec<VolumeRow> = nodes
        .into_iter()
        .flat_map(|node| {
            let name = node.node;
            node.volumes.into_iter().map(move |volume| {
                let ownership = crate::bun::volume_retirement::volume_ownership(
                    desired,
                    &name,
                    &volume.namespace,
                    &volume.app,
                    &volume.path,
                );
                let (state, reason) = match ownership {
                    _ if volume.retiring => (
                        VolumeState::Removing,
                        "a removal started and didn't finish; run `relish volumes delete` again"
                            .to_string(),
                    ),
                    VolumeOwnership::Claimed(claim) => (
                        VolumeState::InUse,
                        claim.refusal(&volume.namespace, &volume.app, &volume.path),
                    ),
                    VolumeOwnership::Unclaimed(why) => (
                        VolumeState::Orphaned,
                        why.describe(&volume.namespace, &volume.app, &volume.path),
                    ),
                };
                VolumeRow {
                    node: name.clone(),
                    volume,
                    state,
                    reason,
                }
            })
        })
        .collect();
    rows.sort_by(|left, right| {
        (
            &left.node,
            &left.volume.namespace,
            &left.volume.app,
            &left.volume.path,
        )
            .cmp(&(
                &right.node,
                &right.volume.namespace,
                &right.volume.app,
                &right.volume.path,
            ))
    });
    rows
}

/// Every node's volumes, through the entry node's relay. A standalone node
/// answers for itself.
async fn node_volumes(
    client: &BunClient,
) -> Result<(Vec<NodeVolumes>, Vec<NodeUnanswered>), RelishError> {
    let nodes = client.nodes().await?;
    if nodes.is_empty() {
        return Ok((vec![client.volumes().await?], Vec::new()));
    }
    let (answered, unanswered) =
        super::apps_cmd::ask_each_node_within(client, &nodes, NODE_TIMEOUT, |node| async move {
            node.volumes().await
        })
        .await;
    Ok((
        answered.into_iter().map(|(_, volumes)| volumes).collect(),
        unanswered
            .into_iter()
            .map(|(node, reason)| NodeUnanswered { node, reason })
            .collect(),
    ))
}

/// The flags `relish volumes` takes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VolumesArgs {
    /// Only this namespace.
    pub namespace: Option<String>,
    /// Only volumes no app claims.
    pub orphaned: bool,
}

/// `relish volumes`.
pub async fn list(args: &VolumesArgs, output: OutputFormat) -> Result<(), RelishError> {
    let client = BunClient::default_local();
    let (nodes, unanswered) = node_volumes(&client).await?;
    // Without the desired state nothing says which volumes are in use.
    let desired = client.desired_apps().await?;
    let volumes = classify(nodes, &desired)
        .into_iter()
        .filter(|row| {
            args.namespace
                .as_deref()
                .is_none_or(|namespace| row.volume.namespace == namespace)
                && (!args.orphaned || row.state != VolumeState::InUse)
        })
        .collect();
    let listing = VolumeListing {
        volumes,
        unanswered,
    };
    print(&listing, output, || render_volumes(&listing))
}

/// `relish volumes delete APP VOLUME`: remove one volume no app claims.
pub async fn delete(
    app: &str,
    namespace: &str,
    path: &str,
    node: Option<&str>,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let client = BunClient::default_local();
    let node = match node {
        Some(node) => node.to_string(),
        None => {
            let (nodes, unanswered) = node_volumes(&client).await?;
            choose_node(&nodes, &unanswered, app, namespace, path)?
        }
    };
    let removal = client.volume_delete(app, namespace, path, &node).await?;
    print(&removal, output, || render_removal(&removal))
}

/// The one node that holds `namespace/app`'s volume `path`. None, or more
/// than one, is an error that says what to do: a removal names its node
/// rather than pick one.
pub fn choose_node(
    nodes: &[NodeVolumes],
    unanswered: &[NodeUnanswered],
    app: &str,
    namespace: &str,
    path: &str,
) -> Result<String, RelishError> {
    let holders: Vec<&str> = nodes
        .iter()
        .filter(|node| {
            node.volumes.iter().any(|volume| {
                volume.namespace == namespace && volume.app == app && volume.path == path
            })
        })
        .map(|node| node.node.as_str())
        .collect();
    let silent = if unanswered.is_empty() {
        String::new()
    } else {
        let names: Vec<&str> = unanswered.iter().map(|node| node.node.as_str()).collect();
        format!(
            " ({} didn't answer; name its node with --node if the volume is there)",
            names.join(", ")
        )
    };
    match holders.as_slice() {
        [node] => Ok((*node).to_string()),
        [] => Err(RelishError::InvalidArgument {
            argument: "volume".to_string(),
            reason: format!(
                "no node holds a managed volume {path} of {namespace}/{app}{silent}; \
                 `relish volumes` lists them"
            ),
        }),
        several => Err(RelishError::InvalidArgument {
            argument: "volume".to_string(),
            reason: format!(
                "{namespace}/{app} keeps a volume {path} on each of {}; say which copy to \
                 remove with --node",
                several.join(", ")
            ),
        }),
    }
}

fn print<T: Serialize>(
    value: &T,
    output: OutputFormat,
    human: impl FnOnce() -> String,
) -> Result<(), RelishError> {
    match output {
        OutputFormat::Human => print!("{}", human()),
        OutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(value).map_err(RelishError::SerialiseJson)?
        ),
        OutputFormat::Yaml => print!(
            "{}",
            yaml_serde::to_string(value).map_err(RelishError::SerialiseYaml)?
        ),
    }
    Ok(())
}

/// Bytes as a short human size, in powers of 1,024 like `size = "10Gi"`.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// The table `relish volumes` prints.
pub fn render_volumes(listing: &VolumeListing) -> String {
    let mut out = String::new();
    for node in &listing.unanswered {
        let _ = writeln!(
            out,
            "warning: node {} didn't list its volumes ({}); they aren't shown",
            node.node, node.reason
        );
    }
    if listing.volumes.is_empty() {
        out.push_str("no managed volumes\n");
        return out;
    }
    let header = ["NODE", "NAMESPACE", "APP", "VOLUME", "DISK", "STATE"];
    let rows: Vec<[String; 6]> = listing
        .volumes
        .iter()
        .map(|row| {
            [
                row.node.clone(),
                row.volume.namespace.clone(),
                row.volume.app.clone(),
                row.volume.path.clone(),
                format_bytes(row.volume.disk_bytes),
                match row.state {
                    VolumeState::InUse => "in use",
                    VolumeState::Orphaned => "orphaned",
                    VolumeState::Removing => "removing",
                }
                .to_string(),
            ]
        })
        .collect();
    let mut widths = header.map(str::len);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.len());
        }
    }
    let mut line = |cells: [&str; 6]| {
        let mut text = String::new();
        for (index, (cell, width)) in cells.iter().zip(widths).enumerate() {
            if index + 1 == cells.len() {
                text.push_str(cell);
            } else {
                let _ = write!(text, "{cell:<width$}  ");
            }
        }
        out.push_str(text.trim_end());
        out.push('\n');
    };
    line(header);
    for row in &rows {
        line(row.each_ref().map(String::as_str));
    }
    let orphaned: Vec<&VolumeRow> = listing
        .volumes
        .iter()
        .filter(|row| row.state != VolumeState::InUse)
        .collect();
    if !orphaned.is_empty() {
        out.push('\n');
        for row in orphaned {
            let _ = writeln!(
                out,
                "{}/{} {} on {}: {}",
                row.volume.namespace, row.volume.app, row.volume.path, row.node, row.reason
            );
        }
        out.push_str(
            "remove one with `relish volumes delete APP VOLUME -n NAMESPACE --node NODE`; \
             the data is gone for good\n",
        );
    }
    out
}

fn render_removal(removal: &VolumeRemoval) -> String {
    format!(
        "removed volume {} of {}/{} from {} ({} freed)\n",
        removal.path,
        removal.namespace,
        removal.app,
        removal.node,
        format_bytes(removal.freed_bytes)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grill::btrfs::VolumeBackend;

    fn volume(namespace: &str, app: &str, path: &str, disk_bytes: u64) -> ManagedVolumeRecord {
        ManagedVolumeRecord {
            namespace: namespace.to_string(),
            app: app.to_string(),
            path: path.to_string(),
            backend: VolumeBackend::Plain,
            size_limit_bytes: None,
            disk_bytes,
            retiring: false,
        }
    }

    fn desired(app: &str, volumes: &[&str], node: &str) -> DesiredAppEvidence {
        DesiredAppEvidence {
            app: app.to_string(),
            namespace: "prod".to_string(),
            desired_replicas: 1,
            scheduled_replicas: 1,
            placements: [(node.to_string(), 1)].into_iter().collect(),
            service_port: None,
            blocked: None,
            volume_home_away: None,
            unschedulable: None,
            volume_homes: vec![node.to_string()],
            managed_volumes: volumes.iter().map(ToString::to_string).collect(),
            rollout_failed: None,
            owner: None,
        }
    }

    fn cluster() -> Vec<NodeVolumes> {
        vec![
            NodeVolumes {
                node: "node-1".into(),
                volumes: vec![
                    volume("prod", "db", "/data", 3 << 30),
                    volume("prod", "old", "/data", 512 << 20),
                ],
            },
            NodeVolumes {
                node: "node-2".into(),
                volumes: vec![volume("prod", "db", "/data", 1 << 20)],
            },
        ]
    }

    #[test]
    fn volumes_no_app_claims_are_orphaned_with_the_reason() {
        let rows = classify(cluster(), &[desired("db", &["/data"], "node-1")]);

        let states: Vec<_> = rows
            .iter()
            .map(|row| (row.node.as_str(), row.volume.app.as_str(), row.state))
            .collect();
        assert_eq!(
            states,
            [
                ("node-1", "db", VolumeState::InUse),
                ("node-1", "old", VolumeState::Orphaned),
                ("node-2", "db", VolumeState::Orphaned),
            ]
        );
        assert!(rows[1].reason.contains("was deleted"), "{}", rows[1].reason);
        assert!(rows[2].reason.contains("left behind"), "{}", rows[2].reason);
        insta::assert_snapshot!(render_volumes(&VolumeListing {
            volumes: rows,
            unanswered: Vec::new(),
        }));
    }

    #[test]
    fn a_removal_without_a_node_needs_exactly_one_holder() {
        let nodes = cluster();
        assert_eq!(
            choose_node(&nodes, &[], "old", "prod", "/data").unwrap(),
            "node-1"
        );
        let several = choose_node(&nodes, &[], "db", "prod", "/data")
            .unwrap_err()
            .to_string();
        assert!(several.contains("node-1, node-2"), "{several}");
        assert!(several.contains("--node"), "{several}");
        let none = choose_node(
            &nodes,
            &[NodeUnanswered {
                node: "node-3".into(),
                reason: "no answer".into(),
            }],
            "web",
            "prod",
            "/data",
        )
        .unwrap_err()
        .to_string();
        assert!(none.contains("node-3 didn't answer"), "{none}");
        // A prefix or a pattern names no volume.
        for path in ["/dat", "/*", "/data/"] {
            assert!(
                choose_node(&nodes, &[], "old", "prod", path).is_err(),
                "{path}"
            );
        }
    }

    #[test]
    fn sizes_read_in_powers_of_two() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(3 << 30), "3.0 GiB");
        assert_eq!(format_bytes(1536), "1.5 KiB");
    }
}
