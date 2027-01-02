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
use crate::bun::volume_retirement::{
    NodeVolumes, VolumeOwnership, VolumeRemoval, stopped_app_note,
};
use crate::grill::volume::ManagedVolumeRecord;
use crate::units::format_bytes;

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
    /// The old copy a move set aside on its source (#657): after a cold
    /// move the node removes it a day after the move completes, and keeps it
    /// while the move didn't complete; a failover's is kept until an
    /// operator removes it (#3353). It may be removed sooner.
    Tombstone,
    /// A cold move or a failover handed the volume to its node and the copy
    /// isn't live yet (#3320): nothing is on disk, and the app doesn't start
    /// there until the copy is switched in.
    Owed,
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
    /// Its app is stopped: the volume is in use, but removing it is
    /// allowed, and the app then starts on an empty volume.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub app_stopped: bool,
    /// Why, in a sentence.
    pub reason: String,
}

impl VolumeRow {
    /// Whether no app claims it: orphaned, or part-way through removal.
    /// `relish volumes --orphaned` and `relish wtf` show these. A move's
    /// tombstone isn't one: its move, not an app, decides when it goes
    /// (`relish wtf` warns about one whose move didn't complete, #3189).
    pub fn is_unclaimed(&self) -> bool {
        matches!(self.state, VolumeState::Orphaned | VolumeState::Removing)
    }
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
                let app_stopped = matches!(ownership, VolumeOwnership::Stopped { .. });
                let tombstone = crate::moves::tombstones::TombstoneName::parse(&volume.path);
                let (state, reason) = match (ownership, tombstone) {
                    _ if volume.retiring => (
                        VolumeState::Removing,
                        "a removal started and didn't finish; run `relish volumes delete` again"
                            .to_string(),
                    ),
                    _ if volume.owed_copy.is_some() => (
                        VolumeState::Owed,
                        owed_note(&volume, volume.owed_copy.as_deref().unwrap_or_default()),
                    ),
                    // Its name is never declared, so it would read as
                    // orphaned; it's the move's safety copy instead.
                    (_, Some(tombstone)) => (
                        VolumeState::Tombstone,
                        tombstone_note(&tombstone, volume.tombstone),
                    ),
                    (VolumeOwnership::Claimed(claim), None) => (
                        VolumeState::InUse,
                        claim.refusal(&volume.namespace, &volume.app, &volume.path),
                    ),
                    // A stopped app still owns its data, so the volume isn't
                    // orphaned and `relish wtf` stays quiet about it.
                    (VolumeOwnership::Stopped { .. }, None) => (
                        VolumeState::InUse,
                        stopped_app_note(&volume.namespace, &volume.app),
                    ),
                    (VolumeOwnership::Unclaimed(why), None) => (
                        VolumeState::Orphaned,
                        match crate::moves::tombstones::MoveOrphanName::parse(&volume.path) {
                            Some(orphan) => {
                                move_orphan_note(&orphan, &why, &volume.namespace, &volume.app)
                            }
                            None => why.describe(&volume.namespace, &volume.app, &volume.path),
                        },
                    ),
                };
                VolumeRow {
                    node: name.clone(),
                    volume,
                    state,
                    app_stopped,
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

/// Why a volume a move still owes its node shows, and what to do (#3320).
fn owed_note(volume: &ManagedVolumeRecord, by: &str) -> String {
    format!(
        "{by} handed {path} of {namespace}/{app} to this node and its copy isn't live yet, so the \
         app doesn't start here: follow it with `relish move status {by}`. If the copy is gone \
         for good, stop the app and remove this volume to start it empty",
        path = volume.path,
        namespace = volume.namespace,
        app = volume.app,
    )
}

/// Why a tombstone is kept and when it goes, by what set it aside
/// (#3353). `origin` comes from the node's ledger; without it (the node
/// hasn't read its ledger yet, or lost it) this says every outcome.
fn tombstone_note(
    tombstone: &crate::moves::tombstones::TombstoneName,
    origin: Option<crate::moves::tombstones::TombstoneOrigin>,
) -> String {
    use crate::moves::tombstones::TombstoneOrigin;
    let (volume, id) = (&tombstone.volume, tombstone.id);
    match origin {
        Some(TombstoneOrigin::Failover) => format!(
            "the old copy of {volume} that failover {id} set aside on this node; it's kept until \
             you remove it with `relish volumes delete`, since it may hold the writes the \
             failover lost (`relish move status {id}`)"
        ),
        Some(TombstoneOrigin::Move) => format!(
            "the old copy of {volume} that move {id} set aside on this node; the node removes it \
             a day after the move completed, and keeps it until you remove it if the move didn't \
             complete, since it may be the only good copy (`relish move status {id}`)"
        ),
        None => format!(
            "the old copy of {volume} that move {id} set aside on this node; after a cold move \
             the node removes it a day after the move completed, and it keeps it until you \
             remove it if the move didn't complete or was a failover, since it may be the only \
             good copy or hold the writes a failover lost (`relish move status {id}`)"
        ),
    }
}

/// Why a copy a move left on its target is there (#3189). Its name is one
/// no app declares, so "no longer declares it" would be true and beside the
/// point; that its app was deleted is still worth saying.
fn move_orphan_note(
    orphan: &crate::moves::tombstones::MoveOrphanName,
    why: &crate::bun::volume_retirement::Unclaimed,
    namespace: &str,
    app: &str,
) -> String {
    let note = format!(
        "the copy of {volume} that move {id} was bringing to this node, set aside when its \
         move ended without using it; nothing removes it by itself. It may be incomplete (an \
         import can stop part-way), so check it before you rely on it",
        volume = orphan.volume,
        id = orphan.id
    );
    match why {
        crate::bun::volume_retirement::Unclaimed::AppDeleted => {
            format!("{note}; {}", why.describe(namespace, app, &orphan.volume))
        }
        _ => note,
    }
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
                && (!args.orphaned || row.is_unclaimed())
        })
        .collect();
    let listing = VolumeListing {
        volumes,
        unanswered,
    };
    print(&listing, output, || render_volumes(&listing))
}

/// What `relish volumes delete` removes, and whether to ask first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteArgs {
    /// The app the volume was made for.
    pub app: String,
    /// The app's namespace.
    pub namespace: String,
    /// The volume's container mount path.
    pub path: String,
    /// The node that holds the copy; `None` finds the one node that does.
    pub node: Option<String>,
    /// Don't ask first. Needed with `-o json` or without a terminal.
    pub yes: bool,
}

/// `relish volumes delete APP VOLUME`: remove one volume no app claims,
/// or one a stopped app keeps, once the operator has said yes.
pub async fn delete(args: &DeleteArgs, output: OutputFormat) -> Result<(), RelishError> {
    use std::io::IsTerminal;
    let DeleteArgs {
        app,
        namespace,
        path,
        ..
    } = args;
    let terminal = std::io::stdin().is_terminal();
    // Refuse before any request when there's no one to ask.
    let ask = must_ask(args.yes, output, terminal, &removal_action(args))?;
    let client = BunClient::default_local();
    let node = match &args.node {
        Some(node) => node.clone(),
        None => {
            let (nodes, unanswered) = node_volumes(&client).await?;
            choose_node(&nodes, &unanswered, app, namespace, path)?
        }
    };
    if ask {
        let desired = client.desired_apps().await?;
        let stopped = matches!(
            crate::bun::volume_retirement::volume_ownership(&desired, &node, namespace, app, path),
            VolumeOwnership::Stopped { .. }
        );
        let prompt = removal_prompt(namespace, app, path, &node, stopped);
        let action = removal_action(args);
        tokio::task::spawn_blocking(move || {
            confirm(&prompt, &action, std::io::stdin().lock(), std::io::stdout())
        })
        .await
        .map_err(|error| RelishError::Io(std::io::Error::other(error)))??;
    }
    let removal = client.volume_delete(app, namespace, path, &node).await?;
    print(&removal, output, || render_removal(&removal))
}

/// What `relish volumes failover` was asked.
#[derive(Debug, Clone)]
pub struct FailoverArgs {
    /// The app.
    pub app: String,
    /// Its namespace.
    pub namespace: String,
    /// The node to start it on; `None` is its standby.
    pub to: Option<String>,
    /// The operator's word that the home is off, and not paused.
    pub yes: bool,
}

/// The failover as the confirmation and its errors name it.
fn failover_action(args: &FailoverArgs) -> String {
    format!("fail {}/{} over to its standby", args.namespace, args.app)
}

/// The question `relish volumes failover` asks: whether the home is really
/// off. The command doesn't wait for its writer lease to run out.
pub fn failover_prompt(namespace: &str, app: &str) -> String {
    format!(
        "Fail {namespace}/{app} over to its standby now? This doesn't wait for its home's writer \
         lease to run out: say yes only if the home is powered off, not paused or cut off, or \
         the app may run on two nodes at once. [y/N] "
    )
}

/// `relish volumes failover APP`: start a standby-protected app on its
/// standby's newest cut now (#2114), on the operator's word that its home
/// is off.
pub async fn failover(args: &FailoverArgs, output: OutputFormat) -> Result<(), RelishError> {
    use std::io::IsTerminal;
    let terminal = std::io::stdin().is_terminal();
    let ask = must_ask(args.yes, output, terminal, &failover_action(args))?;
    if ask {
        let prompt = failover_prompt(&args.namespace, &args.app);
        let action = failover_action(args);
        tokio::task::spawn_blocking(move || {
            confirm(&prompt, &action, std::io::stdin().lock(), std::io::stdout())
        })
        .await
        .map_err(|error| RelishError::Io(std::io::Error::other(error)))??;
    }
    let command = crate::standby::failover::FailoverCommand {
        app: args.app.clone(),
        namespace: args.namespace.clone(),
        to: args.to.clone(),
        yes: true,
    };
    let record = BunClient::default_local().volume_failover(&command).await?;
    print(&record, output, || render_failover(&record))
}

/// What a failover did, in words: where the app went, the cut it started
/// from, and what it lost.
pub fn render_failover(record: &crate::moves::MoveRecord) -> String {
    let mut text = format!(
        "{} failed over from {} to {} ({}, epoch {}).",
        record.replica.app,
        record.source,
        record.target,
        record.id,
        record.target_epoch()
    );
    if let Some(facts) = &record.failover {
        let _ = write!(
            text,
            "\nIt starts from cut {}, taken {} before: the writes {} made in up to {} after it \
             (to its last word to the leader, and under its last lease after) are on its copy, \
             which it keeps aside, not on {}.",
            facts.cut.name,
            crate::relish::apply_wait::human_duration(std::time::Duration::from_millis(
                facts.cut_age_ms
            )),
            record.source,
            crate::relish::apply_wait::human_duration(std::time::Duration::from_millis(
                facts.loss_bound_ms
            )),
            record.target
        );
        if facts.over_window() {
            let _ = write!(
                text,
                "\nThat's more than the app's max_loss of {}.",
                crate::relish::apply_wait::human_duration(std::time::Duration::from_millis(
                    facts.max_loss_ms
                ))
            );
        }
    }
    text.push_str("\nFollow it with `relish move status`.\n");
    text
}

/// The removal as the confirmation and its errors name it.
fn removal_action(args: &DeleteArgs) -> String {
    format!(
        "remove volume {} of {}/{}",
        args.path, args.namespace, args.app
    )
}

/// Whether to ask before removing: not with `--yes`; on a terminal with
/// human output, yes. Otherwise there's no one to ask, and the answer is an
/// error saying to pass `--yes`.
pub fn must_ask(
    yes: bool,
    output: OutputFormat,
    terminal: bool,
    action: &str,
) -> Result<bool, RelishError> {
    if yes {
        return Ok(false);
    }
    let reason = match (output, terminal) {
        (OutputFormat::Human, true) => return Ok(true),
        (OutputFormat::Human, false) => "there's no terminal to ask at",
        (OutputFormat::Json | OutputFormat::Yaml, _) => "-o json and -o yaml ask no questions",
    };
    Err(RelishError::ConfirmationRequired {
        action: action.to_string(),
        reason: reason.to_string(),
    })
}

/// The question `relish volumes delete` asks. A stopped app's volume says
/// the app starts on an empty volume next time.
pub fn removal_prompt(namespace: &str, app: &str, path: &str, node: &str, stopped: bool) -> String {
    let mut prompt =
        format!("Remove volume {path} of {namespace}/{app} on {node}? Its data is gone for good.");
    if stopped {
        let _ = write!(
            prompt,
            " {namespace}/{app} is stopped, and starts on an empty volume next time."
        );
    }
    prompt.push_str(" [y/N] ");
    prompt
}

/// Ask `prompt` on `output` and read the answer from `input`: `y` or `yes`
/// goes ahead, anything else changes nothing.
pub fn confirm(
    prompt: &str,
    action: &str,
    input: impl std::io::BufRead,
    output: impl std::io::Write,
) -> Result<(), RelishError> {
    let mut input = input;
    let mut output = output;
    write!(output, "{prompt}").map_err(RelishError::Io)?;
    output.flush().map_err(RelishError::Io)?;
    let mut answer = String::new();
    input.read_line(&mut answer).map_err(RelishError::Io)?;
    if matches!(answer.trim(), "y" | "Y" | "yes") {
        Ok(())
    } else {
        Err(RelishError::NotConfirmed {
            action: action.to_string(),
        })
    }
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
                    VolumeState::InUse if row.app_stopped => "stopped",
                    VolumeState::InUse => "in use",
                    VolumeState::Orphaned => "orphaned",
                    VolumeState::Removing => "removing",
                    VolumeState::Tombstone => "tombstone",
                    VolumeState::Owed => "owed a moved copy",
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
    // The rows that may be removed: orphaned, part-removed, a move's
    // tombstone or a stopped app's, each with why.
    let orphaned: Vec<&VolumeRow> = listing
        .volumes
        .iter()
        .filter(|row| row.state != VolumeState::InUse || row.app_stopped)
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

/// What `relish volumes delete` prints once the volume is gone.
pub fn render_removal(removal: &VolumeRemoval) -> String {
    let mut out = format!(
        "removed volume {} of {}/{} from {} ({} freed)\n",
        removal.path,
        removal.namespace,
        removal.app,
        removal.node,
        format_bytes(removal.freed_bytes)
    );
    if removal.app_stopped {
        let _ = writeln!(
            out,
            "{}/{} is stopped, and starts on an empty volume next time",
            removal.namespace, removal.app
        );
    }
    out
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
            owed_copy: None,
            tombstone: None,
        }
    }

    /// Review of #3322 (LOW): a volume a move or a failover still owes this
    /// node a copy of is listed, though nothing is on disk, so an operator
    /// sees why the app doesn't start there. It isn't orphaned.
    #[test]
    fn a_volume_owed_a_moved_copy_shows_as_owed() {
        let rows = classify(
            vec![NodeVolumes {
                node: "node-2".into(),
                volumes: vec![ManagedVolumeRecord {
                    owed_copy: Some("m4".into()),
                    ..volume("prod", "db", "/data", 0)
                }],
            }],
            &[desired("db", &["/data"], "node-2")],
        );
        assert_eq!(rows[0].state, VolumeState::Owed);
        assert!(!rows[0].is_unclaimed());
        assert!(
            rows[0].reason.contains("m4") && rows[0].reason.contains("relish move status m4"),
            "{}",
            rows[0].reason
        );
        let table = render_volumes(&VolumeListing {
            volumes: rows,
            unanswered: Vec::new(),
        });
        assert!(table.contains("owed a moved copy"), "{table}");
    }

    fn desired(app: &str, volumes: &[&str], node: &str) -> DesiredAppEvidence {
        DesiredAppEvidence {
            drain_waiting: Vec::new(),
            force_stopped_on: Vec::new(),
            moving_copies: Vec::new(),
            app: app.to_string(),
            namespace: "prod".to_string(),
            desired_replicas: 1,
            scheduled_replicas: 1,
            placements: [(node.to_string(), 1)].into_iter().collect(),
            service_port: None,
            volume_held_on: Vec::new(),
            blocked: None,
            volume_home_problem: crate::cluster::home_problem::VolumeHomeProblem::None,
            unschedulable: None,
            volume_homes: vec![node.to_string()],
            managed_volumes: volumes.iter().map(ToString::to_string).collect(),
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            owner: None,
            stopped: false,
            cpu_autoscale: None,
            standby: None,
            last_rehearsal: None,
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

    /// #2121, the maintainer's call: a stopped app's volume is in use (so
    /// `relish wtf` doesn't call it orphaned) but may be removed, and the
    /// listing says the app starts on an empty volume next time.
    #[test]
    fn a_stopped_apps_volume_is_in_use_and_says_it_may_be_removed() {
        let mut db = desired("db", &["/data"], "node-1");
        db.placements.clear();
        db.stopped = true;
        let rows = classify(
            vec![NodeVolumes {
                node: "node-1".into(),
                volumes: vec![volume("prod", "db", "/data", 3 << 30)],
            }],
            &[db],
        );
        assert_eq!(rows[0].state, VolumeState::InUse);
        assert!(rows[0].app_stopped);
        assert!(
            rows[0].reason.contains("starts on an empty volume"),
            "{}",
            rows[0].reason
        );
        let table = render_volumes(&VolumeListing {
            volumes: rows,
            unanswered: Vec::new(),
        });
        assert!(table.contains("stopped"), "{table}");
        assert!(table.contains("starts on an empty volume"), "{table}");
    }

    /// #3189: a copy a move left half-moved on its target stays until
    /// someone removes it, so it's orphaned, and its line names the move
    /// and says it may be incomplete, not that the app dropped the volume.
    #[test]
    fn a_copy_a_move_left_behind_is_orphaned_and_names_its_move() {
        let rows = classify(
            vec![NodeVolumes {
                node: "node-2".into(),
                volumes: vec![
                    volume("prod", "db", "/data", 3 << 30),
                    volume("prod", "db", "/data.move-orphan-m4", 1 << 30),
                    volume("prod", "gone", "/data.move-orphan-m7", 1),
                ],
            }],
            &[desired("db", &["/data"], "node-2")],
        );
        let orphan = &rows[1];
        assert_eq!(orphan.state, VolumeState::Orphaned);
        assert!(
            orphan.is_unclaimed(),
            "`wtf` and `--orphaned` still take it"
        );
        assert_eq!(
            orphan.reason,
            "the copy of /data that move m4 was bringing to this node, set aside when its move \
             ended without using it; nothing removes it by itself. It may be incomplete (an \
             import can stop part-way), so check it before you rely on it"
        );
        let deleted = &rows[2];
        assert_eq!(deleted.state, VolumeState::Orphaned);
        assert!(
            deleted
                .reason
                .starts_with("the copy of /data that move m7 was bringing")
                && deleted.reason.ends_with("; prod/gone was deleted"),
            "{}",
            deleted.reason
        );
        // A removal that started still reads as one.
        let rows = classify(
            vec![NodeVolumes {
                node: "node-2".into(),
                volumes: vec![ManagedVolumeRecord {
                    retiring: true,
                    ..volume("prod", "db", "/data.move-orphan-m4", 1)
                }],
            }],
            &[desired("db", &["/data"], "node-2")],
        );
        assert_eq!(rows[0].state, VolumeState::Removing);
    }

    /// The old copy a move left on its source is never declared by name,
    /// so it used to read as orphaned, "no longer declares", with a
    /// suggestion to delete it. It's the move's safety copy, which the node
    /// removes once the move is safely done: it shows as a tombstone naming
    /// the move, and `--orphaned` (and so `relish wtf`) leaves it out.
    #[test]
    fn a_moves_tombstone_shows_as_a_tombstone_not_an_orphan() {
        let rows = classify(
            vec![NodeVolumes {
                node: "node-1".into(),
                volumes: vec![
                    volume("prod", "db", "/data", 3 << 30),
                    volume("prod", "db", "/data.move-tombstone-m4-e2", 3 << 30),
                ],
            }],
            &[desired("db", &["/data"], "node-1")],
        );
        let tombstone = &rows[1];
        assert_eq!(tombstone.state, VolumeState::Tombstone);
        assert!(!tombstone.is_unclaimed());
        assert!(
            tombstone.reason.contains("that move m4 set aside")
                && tombstone.reason.contains("a day after the move completed")
                && tombstone.reason.contains("relish move status m4"),
            "{}",
            tombstone.reason
        );
        assert!(
            !tombstone.reason.contains("no longer declares"),
            "{}",
            tombstone.reason
        );
        let table = render_volumes(&VolumeListing {
            volumes: rows,
            unanswered: Vec::new(),
        });
        assert!(
            table.contains("/data.move-tombstone-m4-e2  3.0 GiB  tombstone"),
            "{table}"
        );

        // Its app deleted, it's still the move's copy.
        let rows = classify(
            vec![NodeVolumes {
                node: "node-1".into(),
                volumes: vec![volume("prod", "db", "/data.move-tombstone-m4-e2", 1)],
            }],
            &[],
        );
        assert_eq!(rows[0].state, VolumeState::Tombstone);
    }

    /// #3353: the note says what set the tombstone aside. A failover's is
    /// kept until someone removes it, since it may hold the writes the
    /// failover lost; a cold move's goes a day after the move completed;
    /// one the node's ledger doesn't hold says both.
    #[test]
    fn a_tombstone_says_which_kind_of_move_set_it_aside() {
        use crate::moves::tombstones::TombstoneOrigin;
        let tombstone = |path: &str, origin| ManagedVolumeRecord {
            tombstone: origin,
            ..volume("prod", "db", path, 3 << 30)
        };
        let rows = classify(
            vec![NodeVolumes {
                node: "node-1".into(),
                volumes: vec![
                    volume("prod", "db", "/data", 3 << 30),
                    tombstone(
                        "/data.move-tombstone-m4-e1",
                        Some(TombstoneOrigin::Failover),
                    ),
                    tombstone("/data.move-tombstone-m5-e2", Some(TombstoneOrigin::Move)),
                    tombstone("/data.move-tombstone-m6-e3", None),
                ],
            }],
            &[desired("db", &["/data"], "node-1")],
        );
        let failover = &rows[1].reason;
        assert!(
            failover.contains("failover m4")
                && failover.contains("until you remove it")
                && failover.contains("the writes the failover lost")
                && !failover.contains("a day after"),
            "{failover}"
        );
        assert!(rows[2].reason.contains("a day after the move completed"));
        insta::assert_snapshot!(render_volumes(&VolumeListing {
            volumes: rows,
            unanswered: Vec::new(),
        }));
    }

    const ACTION: &str = "remove volume /data of prod/web";

    /// The maintainer's call on #2121: `--yes` skips the question; a
    /// terminal is asked; `-o json` or no terminal is refused with an
    /// error that says to pass `--yes`.
    #[test]
    fn a_removal_asks_on_a_terminal_and_needs_yes_everywhere_else() {
        for output in [OutputFormat::Human, OutputFormat::Json, OutputFormat::Yaml] {
            for terminal in [true, false] {
                assert!(!must_ask(true, output, terminal, ACTION).unwrap());
            }
        }
        assert!(must_ask(false, OutputFormat::Human, true, ACTION).unwrap());
        for (output, terminal) in [
            (OutputFormat::Json, true),
            (OutputFormat::Json, false),
            (OutputFormat::Yaml, true),
            (OutputFormat::Human, false),
        ] {
            let error = must_ask(false, output, terminal, ACTION).unwrap_err();
            assert!(
                matches!(error, RelishError::ConfirmationRequired { .. }),
                "{output:?}, terminal {terminal}: {error}"
            );
            let message = error.to_string();
            assert!(message.contains("pass --yes"), "{message}");
            assert!(message.contains(ACTION), "{message}");
        }
    }

    #[test]
    fn only_yes_confirms_a_removal() {
        for answer in ["y\n", "Y\n", "yes\n"] {
            let mut asked = Vec::new();
            confirm("Remove? ", ACTION, answer.as_bytes(), &mut asked).unwrap();
            assert_eq!(String::from_utf8(asked).unwrap(), "Remove? ");
        }
        for answer in ["\n", "n\n", "no\n", "yes please\n", ""] {
            let error = confirm("Remove? ", ACTION, answer.as_bytes(), Vec::new()).unwrap_err();
            assert!(
                matches!(error, RelishError::NotConfirmed { .. }),
                "{answer:?}: {error}"
            );
            assert!(error.to_string().contains(ACTION), "{error}");
        }
    }

    #[test]
    fn the_question_names_the_volume_and_warns_when_the_app_is_stopped() {
        let plain = removal_prompt("prod", "web", "/data", "node-2", false);
        assert!(plain.contains("/data of prod/web on node-2"), "{plain}");
        assert!(plain.contains("for good"), "{plain}");
        assert!(plain.ends_with("[y/N] "), "{plain}");
        assert!(!plain.contains("empty volume"), "{plain}");

        let stopped = removal_prompt("prod", "web", "/data", "node-2", true);
        assert!(stopped.contains("prod/web is stopped"), "{stopped}");
        assert!(stopped.contains("starts on an empty volume"), "{stopped}");
    }

    #[test]
    fn removing_a_stopped_apps_volume_says_it_starts_empty() {
        let mut removal = VolumeRemoval {
            node: "node-2".into(),
            namespace: "prod".into(),
            app: "web".into(),
            path: "/data".into(),
            backend: VolumeBackend::Plain,
            freed_bytes: 2048,
            app_stopped: false,
        };
        let plain = render_removal(&removal);
        assert!(!plain.contains("empty volume"), "{plain}");
        removal.app_stopped = true;
        let stopped = render_removal(&removal);
        assert!(stopped.starts_with("removed volume /data"), "{stopped}");
        assert!(stopped.contains("starts on an empty volume"), "{stopped}");
    }
}
