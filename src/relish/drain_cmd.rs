//! `relish cordon`, `relish drain` and `relish uncordon` (#656).
//!
//! The three maintenance verbs. `cordon` keeps new work off a node and
//! leaves what it runs. `drain` cordons it and moves what can move: each
//! replica's replacement starts elsewhere before the old one stops, and
//! anything whose data lives on the node is named instead of moved.
//! `uncordon` ends the drain and clears the operator's cordon. The leader
//! does the moving; `drain` just follows the status until the node is
//! empty, its timeout passes, or only blocked work is left.

use std::fmt::Write as _;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::client::BunClient;
use super::{OutputFormat, RelishError};
use crate::cluster::cordon::NodeCordon;
use crate::cluster::drain::{DrainPhase, DrainStatus, RunningChunks};
use crate::os::rollout::RolloutHold;

/// How often `relish drain` reads the status while it waits.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// What the cordon and uncordon routes answer: the node's marks after the
/// change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CordonAnswer {
    /// The node.
    pub node: String,
    /// Whether it's still cordoned, for any reason.
    pub cordoned: bool,
    /// Every reason it's cordoned for, with who set each.
    pub cordoned_by: Vec<NodeCordon>,
}

/// The options `relish drain <node>` takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainOptions {
    /// How long the drain may take.
    pub timeout: Duration,
    /// Stop what can't move, leaving its data in place.
    pub force: bool,
    /// Start the drain and return at once, without following it.
    pub no_wait: bool,
    /// Move volume apps cold (#657).
    pub move_volumes: bool,
}

fn print<T: Serialize>(value: &T, output: OutputFormat) -> Result<(), RelishError> {
    match output {
        OutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(value).map_err(RelishError::SerialiseJson)?
        ),
        OutputFormat::Yaml => print!(
            "{}",
            yaml_serde::to_string(value).map_err(RelishError::SerialiseYaml)?
        ),
        OutputFormat::Human => {}
    }
    Ok(())
}

/// `relish cordon <node>`.
pub async fn cordon(node: &str, output: OutputFormat) -> Result<(), RelishError> {
    let answer = BunClient::default_local().cordon_node(node).await?;
    if output == OutputFormat::Human {
        println!("{}", render_cordoned(&answer));
    }
    print(&answer, output)
}

/// `relish uncordon <node>`.
pub async fn uncordon(node: &str, output: OutputFormat) -> Result<(), RelishError> {
    let answer = BunClient::default_local().uncordon_node(node).await?;
    if output == OutputFormat::Human {
        println!("{}", render_uncordoned(&answer));
    }
    print(&answer, output)
}

/// `relish drain status <node>`.
pub async fn status(node: &str, output: OutputFormat) -> Result<(), RelishError> {
    let status = BunClient::default_local().drain_status(node).await?;
    if output == OutputFormat::Human {
        print!("{}", render_status(&status));
    }
    print(&status, output)
}

/// `relish drain <node>`: start the drain, then follow it until the node
/// is drained, the timeout passes, or only blocked work is left. Only a
/// drained node exits 0.
pub async fn drain(
    node: &str,
    options: &DrainOptions,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let client = BunClient::default_local();
    let request = crate::bun::api::DrainRequest {
        timeout_secs: Some(options.timeout.as_secs().max(1)),
        force: options.force,
        move_volumes: options.move_volumes,
    };
    let mut status = client.drain_node(node, &request).await?;
    let mut last = String::new();
    loop {
        if output == OutputFormat::Human {
            let progress = render_progress(&status);
            if progress != last {
                println!("{progress}");
                last = progress;
            }
        }
        if options.no_wait || waiting_is_over(&status) {
            break;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
        status = client.drain_status(node).await?;
    }
    if output == OutputFormat::Human {
        print!("{}", render_status(&status));
    }
    print(&status, output)?;
    if options.no_wait || status.phase == DrainPhase::Drained {
        return Ok(());
    }
    Err(RelishError::DrainUnfinished {
        node: node.to_string(),
        left: unfinished_reason(&status),
    })
}

/// Whether `relish drain` should stop following: the drain finished or
/// timed out, or nothing is left that will finish on its own (only
/// blocked workloads, which wait for `--force` or `uncordon`).
fn waiting_is_over(status: &DrainStatus) -> bool {
    let stuck = status
        .moving_cold
        .iter()
        .filter(|cold| cold_move_needs_you(cold))
        .count();
    // A replica no node can take moves once one can (#3218), so an
    // unforced drain is followed while one waits. A forced drain was asked
    // to empty the node now: once only waiting replicas are left, the next
    // step is the operator's, to run `--force` again (#3227).
    let forced_and_waiting = status.force && !status.waiting.is_empty();
    status.phase != DrainPhase::Draining
        || (status.moving.is_empty()
            && (status.waiting.is_empty() || status.force)
            && status.moving_cold.len() == stuck
            && status.jobs.is_empty()
            && status.stopping.is_empty()
            && status.job_chunks_running.is_empty()
            && !status.awaiting_report
            && (!status.blocked.is_empty() || stuck > 0 || forced_and_waiting))
}

/// Whether a drain's cold move won't finish on its own: it needs
/// recovery, or it was released (`relish move status`, `relish move
/// resolve`).
fn cold_move_needs_you(cold: &crate::cluster::drain::ColdMoveWorkload) -> bool {
    matches!(
        cold.phase,
        Some(crate::moves::MovePhase::RecoveryRequired | crate::moves::MovePhase::Released)
    )
}

/// The runs whose chunks the node is still stopping: it runs them though
/// the run holds no work there any more, because the drain took them back.
/// A run that still holds work there has its own line for what runs.
pub(crate) fn chunks_stopping(status: &DrainStatus) -> Vec<&RunningChunks> {
    status
        .job_chunks_running
        .iter()
        .filter(|running| {
            !status
                .jobs
                .iter()
                .any(|held| held.batch_id == running.batch_id)
        })
        .collect()
}

/// A run, as every line names it: `run 9 (backup)`, or `run 9 (task
/// array)` when it belongs to no job.
pub(crate) fn run_label(batch_id: u64, job: Option<&str>) -> String {
    format!("run {batch_id} ({})", job.unwrap_or("task array"))
}

/// `chunks`' runs, in a line: `run 7 (backup), run 9 (task array)`.
fn run_labels<'a>(chunks: impl IntoIterator<Item = &'a RunningChunks>) -> String {
    chunks
        .into_iter()
        .map(|running| run_label(running.batch_id, running.job.as_deref()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn chunk_total<'a>(chunks: impl IntoIterator<Item = &'a RunningChunks>) -> u64 {
    chunks.into_iter().map(|running| running.chunks).sum()
}

/// Why a drain that stopped being followed isn't done, in one line.
fn unfinished_reason(status: &DrainStatus) -> String {
    let what = work_left(status);
    match status.phase {
        DrainPhase::TimedOut => format!(
            "its timeout passed with {what}; it stays cordoned (relish drain status {})",
            status.node
        ),
        _ if status.blocked.is_empty() && !status.waiting.is_empty() => {
            format!(
                "{what}; {}, or cancel the drain with `relish uncordon {}`",
                force_stops_waiting(status),
                status.node
            )
        }
        _ => format!(
            "{what}; {}`relish drain {} --force` stops them and leaves their data, \
             `relish uncordon {}` gives up",
            move_volumes_offer(status),
            status.node,
            status.node
        ),
    }
}

/// What a drain still waits for, counted: `1 replica still moving, 2
/// workloads that can't move`. `relish wtf` says it in the same words.
pub(crate) fn work_left(status: &DrainStatus) -> String {
    let mut parts = Vec::new();
    if !status.moving.is_empty() {
        parts.push(count(status.moving.len(), "replica", "still moving"));
    }
    if !status.waiting.is_empty() {
        // Never "moving": no replacement is on its way (#3218).
        let n = status.waiting.len();
        parts.push(count(
            n,
            "replica",
            if n == 1 {
                "waiting for a node that can take its replacement"
            } else {
                "waiting for a node that can take their replacements"
            },
        ));
    }
    if !status.moving_cold.is_empty() {
        // Not "volume replica": a drain waits on every activated move off
        // its node, and an operator's move may carry no volume (#657).
        let mut cold = count(status.moving_cold.len(), "replica", "moving cold");
        // One cold move says where it's going and how far it has got; more
        // are counted, and `drain status` lists each.
        if let [only] = status.moving_cold.as_slice() {
            cold.push_str(&match (&only.target, only.phase) {
                (Some(target), Some(phase)) => format!(" to {target} ({phase})"),
                _ => format!(" ({})", only.no_move_yet()),
            });
        }
        parts.push(cold);
    }
    if !status.stopping.is_empty() {
        parts.push(count(status.stopping.len(), "replica", "still stopping"));
    }
    if !status.jobs.is_empty() {
        parts.push(count(status.jobs.len(), "job run", "holding work there"));
    }
    let stopping = chunks_stopping(status);
    if let Ok(chunks @ 1..) = usize::try_from(chunk_total(stopping.iter().copied())) {
        parts.push(format!(
            "{} of {}",
            count(chunks, "requeued job chunk", "still stopping"),
            run_labels(stopping)
        ));
    }
    if status.awaiting_report {
        parts.push(format!("no fresh report from {} yet", status.node));
    }
    if !status.blocked.is_empty() {
        parts.push(count(status.blocked.len(), "workload", "that can't move"));
    }
    parts.join(", ")
}

fn count(n: usize, noun: &str, rest: &str) -> String {
    let plural = if n == 1 { "" } else { "s" };
    format!("{n} {noun}{plural} {rest}")
}

/// One line of progress while `relish drain` waits.
fn render_progress(status: &DrainStatus) -> String {
    let chunks = chunk_total(&status.job_chunks_running);
    // The follow line names the runs, so a drain stuck on one says which.
    let runs = if status.job_chunks_running.is_empty() {
        String::new()
    } else {
        format!(" of {}", run_labels(&status.job_chunks_running))
    };
    // Named only when a drain moves volumes, so other drains read as before.
    let cold = if status.moving_cold.is_empty() {
        String::new()
    } else {
        format!(", {} moving cold", status.moving_cold.len())
    };
    // Named only when a replica waits, so other drains read as before.
    let waiting = if status.waiting.is_empty() {
        String::new()
    } else {
        format!(", {} waiting", status.waiting.len())
    };
    format!(
        "{}: {}, {} moving{waiting}{cold}, {} stopping, {} blocked, {} job run{} holding work, \
         {} job chunk{} running{runs}, {} stopped",
        status.node,
        status.phase,
        status.moving.len(),
        status.stopping.len(),
        status.blocked.len(),
        status.jobs.len(),
        if status.jobs.len() == 1 { "" } else { "s" },
        chunks,
        if chunks == 1 { "" } else { "s" },
        status.stopped.len(),
    )
}

/// A cordon's reasons, in words: `by an operator (set by alice) and by
/// the OS rollout (set by OS rollout os-1)`.
fn reasons(cordoned_by: &[NodeCordon]) -> String {
    cordoned_by
        .iter()
        .map(|mark| {
            let (what, _) = mark.reason.describe();
            format!("by {what} (set by {})", mark.set_by)
        })
        .collect::<Vec<_>>()
        .join(" and ")
}

fn render_cordoned(answer: &CordonAnswer) -> String {
    format!(
        "{} cordoned {}: it takes no new work, and what it runs stays \
         (relish drain {} moves it)",
        answer.node,
        reasons(&answer.cordoned_by),
        answer.node
    )
}

fn render_uncordoned(answer: &CordonAnswer) -> String {
    if !answer.cordoned {
        return format!("{} uncordoned: it takes new work again", answer.node);
    }
    let commands: Vec<&str> = answer
        .cordoned_by
        .iter()
        .map(|mark| mark.reason.describe().1)
        .collect();
    format!(
        "{}: your cordon and drain are cleared, but it's still cordoned {} ({})",
        answer.node,
        reasons(&answer.cordoned_by),
        commands.join(", ")
    )
}

/// The full status, as `relish drain status` prints it.
pub fn render_status(status: &DrainStatus) -> String {
    let mut text = String::new();
    let deadline = super::commands::rfc3339(status.deadline_unix_secs)
        .unwrap_or_else(|| format!("unix {}", status.deadline_unix_secs));
    let when = match status.phase {
        DrainPhase::Draining => format!(", times out {deadline}"),
        DrainPhase::TimedOut => format!(", timed out {deadline}"),
        DrainPhase::Drained => String::new(),
    };
    let _ = writeln!(
        text,
        "{}: {} (started by {}{when})",
        status.node, status.phase, status.set_by,
    );
    // First: what the operator must not lose by wiping the node.
    for released in &status.released {
        let _ = writeln!(text, "  {}", released.warning(&status.node));
    }
    if status.force {
        let _ = writeln!(
            text,
            "  forced: what can't move is stopped, its data left in place, and so is what was waiting for a node"
        );
    }
    for workload in &status.moving {
        let _ = writeln!(
            text,
            "  moving   {}/{} replica {}: its replacement starts elsewhere first",
            workload.app.namespace, workload.app.name, workload.ordinal
        );
    }
    for waiting in &status.waiting {
        let _ = writeln!(
            text,
            "  waiting  {}/{} replica {}: {waiting}",
            waiting.app.namespace, waiting.app.name, waiting.ordinal
        );
    }
    for cold in &status.moving_cold {
        let _ = writeln!(
            text,
            "  cold     {}/{} replica {}: {}",
            cold.app.namespace,
            cold.app.name,
            cold.ordinal,
            cold.progress()
        );
    }
    // A forced stop that hasn't finished is named once, as stopping.
    let forced = |app: &crate::meat::types::AppId, ordinal: u32| {
        status
            .stopped
            .iter()
            .find(|stop| stop.app == *app && stop.ordinal == ordinal)
    };
    for workload in &status.stopping {
        let why = match forced(&workload.app, workload.ordinal) {
            Some(stop) if stop.runs_short() => "forced, no other node could take it",
            Some(_) => "forced, its data left in place",
            None => "moved off",
        };
        let _ = writeln!(
            text,
            "  stopping {}/{} replica {}: {why}, and {} is still stopping it",
            workload.app.namespace, workload.app.name, workload.ordinal, status.node
        );
    }
    if status.awaiting_report {
        let _ = writeln!(
            text,
            "  waiting  for a fresh report from {}, to see it stopped what moved",
            status.node
        );
    }
    for workload in &status.blocked {
        let _ = writeln!(
            text,
            "  blocked  {}/{} replica {}: {}",
            workload.app.namespace, workload.app.name, workload.ordinal, workload.blocker
        );
    }
    let in_progress = |stop: &&crate::cluster::drain::ForcedStop| {
        !status
            .stopping
            .iter()
            .any(|workload| workload.app == stop.app && workload.ordinal == stop.ordinal)
    };
    for stop in status.stopped.iter().filter(in_progress) {
        let _ = writeln!(
            text,
            "  stopped  {}/{} replica {}: forced; it {}, and stays stopped until uncordon",
            stop.app.namespace,
            stop.app.name,
            stop.ordinal,
            stop.why()
        );
    }
    // What the stops for want of a node cost: each app's count (#3227).
    for (app, short) in running_short(status) {
        let _ = writeln!(
            text,
            "  short    {}/{} runs {} short until uncordon: --force stopped what no other \
             node could take",
            app.namespace,
            app.name,
            replicas(short)
        );
    }
    for job in &status.jobs {
        let what = if job.requeued {
            "going back to the queue"
        } else {
            "a single-attempt run, waited for until it finishes"
        };
        let _ = writeln!(
            text,
            "  job      {}: {} chunk{} held, {what}",
            run_label(job.batch_id, job.job.as_deref()),
            job.chunks,
            if job.chunks == 1 { "" } else { "s" },
        );
    }
    for running in chunks_stopping(status) {
        let _ = writeln!(
            text,
            "  stopping {}: {} chunk{} back in the queue for another node, and {} is still \
             stopping {}",
            run_label(running.batch_id, running.job.as_deref()),
            running.chunks,
            if running.chunks == 1 { "" } else { "s" },
            status.node,
            if running.chunks == 1 {
                "its tasks"
            } else {
                "their tasks"
            },
        );
    }
    for workload in &status.stays {
        let _ = writeln!(
            text,
            "  stays    {}/{} replica {}: a daemon set runs on every node",
            workload.app.namespace, workload.app.name, workload.ordinal
        );
    }
    let _ = writeln!(text, "{}", next_step(status));
    text
}

/// What happens next to a drain OS rollout `rollout_id` owns, which is the
/// rollout's doing, not the operator's (#661). It's worded by how the
/// rollout holds the node ([`RolloutHold`], from the rollout's record), not
/// by what the drain has left: a rollout that paused on the drain stays
/// paused after the work has gone, and one that's updating the node is
/// past waiting. `relish wtf` says it in the same words.
pub(crate) fn rollout_way_on(status: &DrainStatus, rollout_id: &str) -> String {
    let node = &status.node;
    match status.rollout_hold {
        Some(RolloutHold::Stalled) => format!(
            "OS rollout {rollout_id} paused on {node} when its drain ran out of time, and \
             stays paused until you resume or abort it: `relish os status` shows the \
             rollout; `relish os resume` carries on and gives the drain a fresh timeout, \
             `relish os resume --skip-drain {node}` reboots the node without waiting on the \
             drain (what still runs there goes down with the node), and `relish os abort` \
             ends the rollout and its hold on the node"
        ),
        Some(RolloutHold::Updating) => format!(
            "OS rollout {rollout_id} is updating {node}, and uncordons it once it's back \
             (`relish os status`)"
        ),
        Some(RolloutHold::Draining { waits: false }) => format!(
            "OS rollout {rollout_id} was told not to wait on this drain (`--skip-drain`): it \
             reboots {node} with what's left on it, and uncordons it after (`relish os status`)"
        ),
        Some(RolloutHold::Draining { waits: true }) if status.phase == DrainPhase::Drained => {
            format!(
                "OS rollout {rollout_id} updates and reboots {node}, and uncordons it after \
                 (`relish os status`)"
            )
        }
        // "Everything it waits for", not "everything that can move": on a
        // cluster's only live node the rollout waits for nothing, which
        // gossip knows and the council's record doesn't.
        Some(RolloutHold::Draining { waits: true }) => format!(
            "OS rollout {rollout_id} reboots {node} once everything it waits for is off \
             it,{} and uncordons it after (`relish os status`)",
            if status.blocked.is_empty() {
                ""
            } else {
                " with what can't move still on it,"
            }
        ),
        // Read between two council entries: promise nothing.
        None => format!("`relish os status` says where OS rollout {rollout_id} stands"),
    }
}

/// What the operator does next, or for an OS rollout's drain, what the
/// rollout does.
fn next_step(status: &DrainStatus) -> String {
    let node = &status.node;
    if let Some(rollout_id) = status.os_rollout_id() {
        let way_on = rollout_way_on(status, rollout_id);
        let waiting = matches!(status.rollout_hold, Some(RolloutHold::Draining { .. }));
        return if waiting && status.phase == DrainPhase::Drained {
            format!("{node} is drained: {way_on}")
        } else {
            way_on
        };
    }
    match status.phase {
        DrainPhase::Drained => format!(
            "{node} is drained and stays cordoned: do the maintenance, then `relish uncordon {node}`"
        ),
        DrainPhase::TimedOut if status.blocked.is_empty() && !status.waiting.is_empty() => {
            format!(
                "the timeout passed with work left; {node} stays cordoned; {}",
                waiting_way_on(status)
            )
        }
        DrainPhase::TimedOut => format!(
            "the timeout passed with work left; {node} stays cordoned and nothing blocked was \
             stopped. {}`relish drain {node} --force` stops what can't move, or \
             `relish uncordon {node}` gives up",
            move_volumes_offer(status)
        ),
        // Before the blocked-only line: a forced drain left with waiting
        // replicas has stopped being followed too (#3227).
        DrainPhase::Draining if !status.waiting.is_empty() => waiting_way_on(status),
        DrainPhase::Draining if waiting_is_over(status) => format!(
            "only blocked work is left: {}`relish drain {node} --force` stops it and \
             leaves its data, or `relish uncordon {node}` gives up",
            move_volumes_offer(status)
        ),
        DrainPhase::Draining => format!("follow it with `relish drain status {node}`"),
    }
}

/// What `--move-volumes` would do about the apps that block the drain with a
/// managed volume, before the ways on that stop them or give up. Empty when
/// none does, or the drain already moves volumes.
fn move_volumes_offer(status: &DrainStatus) -> String {
    let holds_volume = status
        .blocked
        .iter()
        .any(|workload| workload.blocker == crate::cluster::drain::Blocker::ManagedVolume);
    if status.move_volumes || !holds_volume {
        return String::new();
    }
    format!(
        "`relish drain {} --move-volumes` moves each app with a managed volume to another node, \
         data and all, and stops it meanwhile; ",
        status.node
    )
}

/// What ends a drain that waits on a replica no other node can take
/// (#3218): the replica moves by itself once a node can take it, `--force`
/// stops it (#3227), and `relish uncordon` gives the drain up.
fn waiting_way_on(status: &DrainStatus) -> String {
    let node = &status.node;
    let which = if status.force {
        "a replica that came to wait after `--force` ran"
    } else {
        "a waiting replica"
    };
    format!(
        "{which} keeps running on {node} and moves once another node can take it. Give \
         one what the reason names; or {}; or cancel the drain with `relish uncordon {node}`",
        force_stops_waiting(status)
    )
}

/// What `--force` does about the replicas that wait for a node, and what
/// it costs (#3227): `` `relish drain node-2 --force` stops the 1 waiting
/// replica, and default/web runs 1 replica short until uncordon``. One app
/// is named; several are counted together.
///
/// `--force` stops what waits when it runs, and a replica comes to wait a
/// scheduler's pass or two after its drain starts. So on a drain that's
/// already forced, the words say to run it again. `relish wtf` uses them
/// too.
pub(crate) fn force_stops_waiting(status: &DrainStatus) -> String {
    let node = &status.node;
    let waiting = status.waiting.len();
    let apps: std::collections::BTreeSet<&crate::meat::types::AppId> =
        status.waiting.iter().map(|waiting| &waiting.app).collect();
    let short = match apps.iter().next() {
        Some(app) if apps.len() == 1 => format!(
            "{}/{} runs {} short",
            app.namespace,
            app.name,
            replicas(waiting)
        ),
        _ => format!("their apps run {} short in all", replicas(waiting)),
    };
    let command = if status.force {
        format!("run `relish drain {node} --force` again: it stops")
    } else {
        format!("`relish drain {node} --force` stops")
    };
    format!(
        "{command} the {waiting} waiting {}, and {short} until uncordon",
        if waiting == 1 { "replica" } else { "replicas" }
    )
}

/// The apps that run short because a forced drain stopped replicas no
/// other node could take, each with how many (#3227).
pub(crate) fn running_short(
    status: &DrainStatus,
) -> std::collections::BTreeMap<&crate::meat::types::AppId, usize> {
    let mut short = std::collections::BTreeMap::new();
    for stop in status.stopped.iter().filter(|stop| stop.runs_short()) {
        *short.entry(&stop.app).or_insert(0) += 1;
    }
    short
}

/// `1 replica`, `2 replicas`.
fn replicas(n: usize) -> String {
    format!("{n} replica{}", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::cordon::CordonReason;
    use crate::cluster::drain::{BlockedWorkload, Blocker, DrainWorkload, ForcedStop, HeldJobWork};
    use crate::meat::types::AppId;

    fn draining() -> DrainStatus {
        DrainStatus {
            node: "node-2".into(),
            phase: DrainPhase::Draining,
            set_by: "alice".into(),
            owner: crate::cluster::drain::DrainOwner::Operator,
            rollout_hold: None,
            started_at_unix_secs: 1_000,
            deadline_unix_secs: 2_800,
            force: false,
            move_volumes: false,
            moving: vec![DrainWorkload {
                app: AppId::new("web", "default"),
                ordinal: 1,
            }],
            waiting: Vec::new(),
            moving_cold: Vec::new(),
            released: Vec::new(),
            blocked: vec![BlockedWorkload {
                app: AppId::new("db", "default"),
                ordinal: 0,
                blocker: Blocker::ManagedVolume,
            }],
            stopped: Vec::new(),
            stays: vec![DrainWorkload {
                app: AppId::new("ship", "system"),
                ordinal: 2,
            }],
            jobs: vec![
                HeldJobWork {
                    batch_id: 7,
                    job: Some("backup".into()),
                    chunks: 1,
                    requeued: false,
                },
                HeldJobWork {
                    batch_id: 9,
                    job: None,
                    chunks: 3,
                    requeued: true,
                },
            ],
            stopping: Vec::new(),
            job_chunks_running: Vec::new(),
            awaiting_report: false,
        }
    }

    fn running(batch_id: u64, job: Option<&str>, chunks: u64) -> RunningChunks {
        RunningChunks {
            batch_id,
            job: job.map(str::to_string),
            chunks,
        }
    }

    /// #3098: a requeued chunk is off the node in the council's state
    /// while the node still stops its tasks. `relish drain` keeps
    /// following, and the status says which run it waits for (the review
    /// of #3125, F2).
    #[test]
    fn following_waits_for_the_node_to_stop_requeued_chunks_and_names_their_runs() {
        let mut status = draining();
        status.moving.clear();
        status.jobs.clear();
        status.job_chunks_running = vec![running(9, None, 2), running(12, Some("backup"), 1)];
        assert!(!waiting_is_over(&status), "three chunks still stopping");
        let text = render_status(&status);
        assert!(
            text.contains(
                "stopping run 9 (task array): 2 chunks back in the queue for another node, and \
                 node-2 is still stopping their tasks"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "stopping run 12 (backup): 1 chunk back in the queue for another node, and \
                 node-2 is still stopping its tasks"
            ),
            "{text}"
        );
        assert!(
            unfinished_reason(&status).contains(
                "3 requeued job chunks still stopping of run 9 (task array), run 12 (backup)"
            ),
            "{}",
            unfinished_reason(&status)
        );
        assert_eq!(
            render_progress(&status),
            "node-2: draining, 0 moving, 0 stopping, 1 blocked, 0 job runs holding work, \
             3 job chunks running of run 9 (task array), run 12 (backup), 0 stopped"
        );
        // A run that still holds work there has its own line, and gets no
        // second one for the chunks it runs; the follow line still names it.
        let mut held = draining();
        held.job_chunks_running = vec![running(9, None, 3)];
        assert!(!render_status(&held).contains("stopping run 9"));
        assert!(render_progress(&held).contains("3 job chunks running of run 9 (task array)"));
        status.job_chunks_running.clear();
        assert!(waiting_is_over(&status), "only the volume app is left");
    }

    /// What `relish drain status` prints while a drained node still stops
    /// two runs' chunks: each run on its own line.
    #[test]
    fn the_status_names_each_run_whose_chunks_are_still_stopping() {
        let mut status = draining();
        status.moving.clear();
        status.blocked.clear();
        status.jobs.truncate(1);
        status.job_chunks_running = vec![
            running(7, Some("backup"), 1),
            running(9, None, 2),
            running(12, Some("reindex"), 1),
        ];
        insta::assert_snapshot!(render_status(&status));
    }

    /// The review of #3090 (M2): `relish drain` doesn't stop following, or
    /// call the node drained, while the node still stops what moved off it
    /// or hasn't reported since.
    #[test]
    fn following_waits_for_the_node_to_stop_what_moved() {
        let mut status = draining();
        status.moving.clear();
        status.jobs.clear();
        status.stopping = vec![DrainWorkload {
            app: AppId::new("web", "default"),
            ordinal: 1,
        }];
        assert!(!waiting_is_over(&status), "web is still stopping");
        let text = render_status(&status);
        assert!(text.contains("stopping default/web replica 1"), "{text}");
        assert!(unfinished_reason(&status).contains("1 replica still stopping"));
        status.stopping.clear();
        status.awaiting_report = true;
        assert!(!waiting_is_over(&status), "no report from the node yet");
        assert!(render_status(&status).contains("a fresh report from node-2"));
        status.awaiting_report = false;
        assert!(waiting_is_over(&status), "only the volume app is left");
    }

    #[test]
    fn the_status_names_every_workload_and_the_next_step() {
        insta::assert_snapshot!(render_status(&draining()));
    }

    /// A drain whose one stateless replica no other node can take (#3218).
    fn stranded() -> DrainStatus {
        let mut status = draining();
        status.moving.clear();
        status.blocked.clear();
        status.jobs.clear();
        status.waiting = vec![crate::cluster::drain::WaitingWorkload {
            app: AppId::new("web", "default"),
            ordinal: 1,
            reason: crate::meat::types::UnplacedReason::NoLabelMatch.into(),
            required: vec!["soak-bluegreen=yes".into()],
        }];
        status
    }

    /// #3218: a replica no other node can take is never called moving, and
    /// nothing promises a replacement. The status says why it waits, and
    /// the next step offers what ends such a drain. #3227: `--force` is
    /// one of them, and the step says what it costs: the app runs short.
    #[test]
    fn a_replica_nothing_can_take_is_waiting_with_its_reason() {
        let status = stranded();
        let text = render_status(&status);
        insta::assert_snapshot!(text);
        assert!(!text.contains("starts elsewhere first"), "{text}");
        assert_eq!(
            next_step(&status),
            "a waiting replica keeps running on node-2 and moves once another node can take \
             it. Give one what the reason names; or `relish drain node-2 --force` stops the \
             1 waiting replica, and default/web runs 1 replica short until uncordon; or \
             cancel the drain with `relish uncordon node-2`"
        );
        assert_eq!(
            unfinished_reason(&status),
            "1 replica waiting for a node that can take its replacement; `relish drain \
             node-2 --force` stops the 1 waiting replica, and default/web runs 1 replica \
             short until uncordon, or cancel the drain with `relish uncordon node-2`"
        );
        assert_eq!(
            work_left(&status),
            "1 replica waiting for a node that can take its replacement"
        );
        assert!(render_progress(&status).contains("0 moving, 1 waiting,"));
        assert!(
            !waiting_is_over(&status),
            "a node that gains the label lets it move, so the drain is still followed"
        );
    }

    /// #3227: the next step counts what `--force` would stop and how short
    /// it leaves the apps: one app by name, several as a total.
    #[test]
    fn the_next_step_counts_the_replicas_force_would_stop() {
        let mut status = stranded();
        let mut second = status.waiting[0].clone();
        second.ordinal = 2;
        status.waiting.push(second.clone());
        assert!(
            next_step(&status).contains(
                "`relish drain node-2 --force` stops the 2 waiting replicas, and default/web \
                 runs 2 replicas short until uncordon;"
            ),
            "{}",
            next_step(&status)
        );
        second.app = AppId::new("api", "default");
        status.waiting.push(second);
        assert!(
            next_step(&status).contains(
                "`relish drain node-2 --force` stops the 3 waiting replicas, and their apps \
                 run 3 replicas short in all until uncordon;"
            ),
            "{}",
            next_step(&status)
        );

        // Timed out, the same ways on.
        status.phase = DrainPhase::TimedOut;
        let late = next_step(&status);
        assert!(
            late.starts_with(
                "the timeout passed with work left; node-2 stays cordoned; a waiting replica"
            ),
            "{late}"
        );
        assert!(
            late.contains("`relish drain node-2 --force` stops the 3 waiting"),
            "{late}"
        );
    }

    /// #3227: `--force` stops what waits when it runs, and the scheduler
    /// finds a replica has nowhere to go a pass or two after the drain
    /// starts. So a forced drain can come to hold a waiting replica. Then
    /// `relish drain` stops following, since nothing else will change, and
    /// says to run `--force` again.
    #[test]
    fn a_forced_drain_that_finds_a_replica_waiting_says_to_force_again() {
        let mut status = stranded();
        status.force = true;
        assert!(waiting_is_over(&status), "nothing more happens by itself");
        assert_eq!(
            next_step(&status),
            "a replica that came to wait after `--force` ran keeps running on node-2 and \
             moves once another node can take it. Give one what the reason names; or run \
             `relish drain node-2 --force` again: it stops the 1 waiting replica, and \
             default/web runs 1 replica short until uncordon; or cancel the drain with \
             `relish uncordon node-2`"
        );
        assert_eq!(
            unfinished_reason(&status),
            "1 replica waiting for a node that can take its replacement; run `relish drain \
             node-2 --force` again: it stops the 1 waiting replica, and default/web runs 1 \
             replica short until uncordon, or cancel the drain with `relish uncordon node-2`"
        );
        // While anything else is still on its way, it's followed.
        status.stopping = vec![DrainWorkload {
            app: AppId::new("api", "default"),
            ordinal: 0,
        }];
        assert!(!waiting_is_over(&status));
    }

    /// The stop a forced drain records for a replica no node could take.
    fn stopped_for_want_of_a_node(ordinal: u32) -> ForcedStop {
        ForcedStop {
            app: AppId::new("web", "default"),
            ordinal,
            blocker: Blocker::NoNode,
            reason: Some(crate::meat::types::UnplacedReason::NoLabelMatch),
            replicas_at_stop: 1,
        }
    }

    /// #3227: a replica a forced drain stopped because no node could take
    /// it leaves no data behind. The status says its app runs short, by
    /// how many and until when, and why the replica was stopped.
    #[test]
    fn a_replica_force_stopped_for_want_of_a_node_says_its_app_runs_short() {
        let mut status = stranded();
        status.force = true;
        status.waiting.clear();
        status.stopped = vec![stopped_for_want_of_a_node(1)];
        status.stopping = vec![DrainWorkload {
            app: AppId::new("web", "default"),
            ordinal: 1,
        }];
        let text = render_status(&status);
        assert!(
            text.contains(
                "  stopping default/web replica 1: forced, no other node could take it, and \
                 node-2 is still stopping it\n"
            ),
            "{text}"
        );
        assert!(!text.contains("forced, its data left in place"), "{text}");

        status.stopping.clear();
        status.phase = DrainPhase::Drained;
        insta::assert_snapshot!(render_status(&status));

        status.stopped.push(stopped_for_want_of_a_node(2));
        assert!(
            render_status(&status).contains(
                "  short    default/web runs 2 replicas short until uncordon: --force stopped \
                 what no other node could take\n"
            ),
            "{}",
            render_status(&status)
        );
    }

    /// The review of #3236 (L4), as #3227 changed it: past its timeout, a
    /// drain that only waits on a replica says what `--force` would stop,
    /// never that it stops what can't move and leaves data.
    #[test]
    fn a_timed_out_drain_that_only_waits_says_what_force_would_stop() {
        let mut status = stranded();
        status.phase = DrainPhase::TimedOut;
        assert_eq!(
            next_step(&status),
            format!(
                "the timeout passed with work left; {node} stays cordoned; a waiting replica \
                 keeps running on {node} and moves once another node can take it. Give one \
                 what the reason names; or `relish drain {node} --force` stops the 1 waiting \
                 replica, and default/web runs 1 replica short until uncordon; or cancel the \
                 drain with `relish uncordon {node}`",
                node = status.node
            )
        );
        let left = unfinished_reason(&status);
        assert!(
            left.contains("its timeout passed with 1 replica waiting"),
            "{left}"
        );
        assert!(!left.contains("leaves their data"), "{left}");
    }

    #[test]
    fn a_timed_out_drain_says_the_node_stays_cordoned() {
        let mut status = draining();
        status.phase = DrainPhase::TimedOut;
        status.moving.clear();
        status.jobs.clear();
        insta::assert_snapshot!(render_status(&status));
        assert!(unfinished_reason(&status).contains("its timeout passed with 1 workload"));
    }

    #[test]
    fn a_forced_drain_says_what_it_stopped_and_never_calls_it_a_move() {
        let mut status = draining();
        status.phase = DrainPhase::Drained;
        status.force = true;
        status.moving.clear();
        status.blocked.clear();
        status.jobs.clear();
        status.stopped = vec![ForcedStop {
            app: AppId::new("db", "default"),
            ordinal: 0,
            blocker: Blocker::HostPath,
            reason: None,
            replicas_at_stop: 1,
        }];
        let text = render_status(&status);
        insta::assert_snapshot!(text);
        assert!(!text.contains("moved"));
    }

    /// #3098: a forced stop the node hasn't finished is named once, as
    /// stopping, and `relish drain` keeps following.
    #[test]
    fn a_forced_stop_in_progress_is_named_once_as_stopping() {
        let mut status = draining();
        status.force = true;
        status.moving.clear();
        status.blocked.clear();
        status.jobs.clear();
        status.stopped = vec![ForcedStop {
            app: AppId::new("db", "default"),
            ordinal: 0,
            blocker: Blocker::ManagedVolume,
            reason: None,
            replicas_at_stop: 1,
        }];
        status.stopping = vec![DrainWorkload {
            app: AppId::new("db", "default"),
            ordinal: 0,
        }];
        assert!(!waiting_is_over(&status));
        let text = render_status(&status);
        assert!(
            text.contains(
                "stopping default/db replica 0: forced, its data left in place, and node-2 is \
                 still stopping it"
            ),
            "{text}"
        );
        assert!(!text.contains("  stopped "), "{text}");
        assert_eq!(
            render_progress(&status),
            "node-2: draining, 0 moving, 1 stopping, 0 blocked, 0 job runs holding work, \
             0 job chunks running, 1 stopped"
        );
        // Once the node has stopped it, it's listed as stopped.
        status.stopping.clear();
        assert!(render_status(&status).contains("  stopped  default/db replica 0"));
    }

    /// An app with a managed volume needn't be stopped or keep the node:
    /// every line that says how to end a blocked drain names
    /// `--move-volumes` first (review of #3457). It isn't offered for a host
    /// path, which it can't move, or by a drain that already moves volumes.
    #[test]
    fn a_drain_blocked_by_a_managed_volume_offers_to_move_it() {
        const OFFER: &str = "`relish drain node-2 --move-volumes` moves each app with a managed \
            volume to another node, data and all, and stops it meanwhile; ";
        let mut status = draining();
        status.moving.clear();
        status.jobs.clear();
        let lines = |status: &DrainStatus| {
            let mut late = status.clone();
            late.phase = DrainPhase::TimedOut;
            [
                next_step(status),
                next_step(&late),
                unfinished_reason(status),
            ]
        };
        for line in lines(&status) {
            let offer = line.find(OFFER).unwrap_or_else(|| panic!("{line}"));
            assert!(offer < line.find("--force").unwrap(), "{line}");
        }
        status.move_volumes = true;
        status.blocked[0].blocker = Blocker::HostPath;
        for line in lines(&status) {
            assert!(!line.contains("--move-volumes"), "{line}");
        }
        status.move_volumes = false;
        for line in lines(&status) {
            assert!(!line.contains("--move-volumes"), "{line}");
        }
    }

    #[test]
    fn following_stops_when_only_blocked_work_is_left() {
        let mut status = draining();
        assert!(!waiting_is_over(&status), "a replica is still moving");
        status.moving.clear();
        assert!(!waiting_is_over(&status), "a job still holds work");
        status.jobs.clear();
        assert!(waiting_is_over(&status), "only the volume app is left");
        assert!(unfinished_reason(&status).contains("--force"));
        status.blocked.clear();
        status.phase = DrainPhase::Drained;
        assert!(waiting_is_over(&status));
    }

    // A drain an OS rollout owns (#661): `relish uncordon` doesn't end it
    // and nothing forces it, so the next step is the rollout's.

    /// `draining()` as OS rollout `os-3` would have started it.
    fn rollouts() -> DrainStatus {
        let mut status = draining();
        status.set_by = "OS rollout os-3".into();
        status.owner = crate::cluster::drain::DrainOwner::OsRollout {
            rollout_id: "os-3".into(),
        };
        status.rollout_hold = Some(RolloutHold::Draining { waits: true });
        status
    }

    fn last_line(status: &DrainStatus) -> String {
        let text = render_status(status);
        for advice in ["relish uncordon", "--force"] {
            assert!(!text.contains(advice), "{text}");
        }
        text.lines().last().unwrap_or_default().to_string()
    }

    #[test]
    fn a_rollouts_drain_says_whose_it_is_and_what_the_rollout_does_next() {
        let status = rollouts();
        let text = render_status(&status);
        assert!(
            text.starts_with("node-2: draining (started by OS rollout os-3, times out "),
            "{text}"
        );
        assert_eq!(
            last_line(&status),
            "OS rollout os-3 reboots node-2 once everything it waits for is off it, with what \
             can't move still on it, and uncordons it after (`relish os status`)"
        );

        let mut nothing_blocked = rollouts();
        nothing_blocked.blocked.clear();
        assert_eq!(
            last_line(&nothing_blocked),
            "OS rollout os-3 reboots node-2 once everything it waits for is off it, and \
             uncordons it after (`relish os status`)"
        );
    }

    #[test]
    fn a_node_drained_for_a_rollout_is_not_the_operators_to_uncordon() {
        let mut status = rollouts();
        status.phase = DrainPhase::Drained;
        status.moving.clear();
        status.blocked.clear();
        status.jobs.clear();
        assert_eq!(
            last_line(&status),
            "node-2 is drained: OS rollout os-3 updates and reboots node-2, and uncordons it \
             after (`relish os status`)"
        );
    }

    const PAUSED: &str = "OS rollout os-3 paused on node-2 when its drain ran out of time, and \
        stays paused until you resume or abort it: `relish os status` shows the rollout; \
        `relish os resume` carries on and gives the drain a fresh timeout, `relish os resume \
        --skip-drain node-2` reboots the node without waiting on the drain (what still runs \
        there goes down with the node), and `relish os abort` ends the rollout and its hold on \
        the node";

    /// Review of #3196, H1: the pause is in the rollout's record, and it
    /// outlives the work the drain timed out on. With a move left, with
    /// only blocked work left and with the node drained, the last line is
    /// the paused rollout's ways on, and never that the rollout reboots it.
    #[test]
    fn a_rollout_paused_on_the_drain_gives_its_ways_on_whatever_is_left() {
        let mut status = rollouts();
        status.rollout_hold = Some(RolloutHold::Stalled);
        status.phase = DrainPhase::TimedOut;
        assert_eq!(last_line(&status), PAUSED);

        status.moving.clear();
        status.jobs.clear();
        assert_eq!(last_line(&status), PAUSED, "only blocked work left");

        status.blocked.clear();
        status.phase = DrainPhase::Drained;
        assert_eq!(last_line(&status), PAUSED, "drained since");
    }

    /// Review of #3196, M1: past the drain's timeout while the node
    /// updates, the rollout is running, and resuming it would be refused.
    #[test]
    fn a_node_the_rollout_is_updating_says_so_past_the_drains_timeout() {
        let mut status = rollouts();
        status.rollout_hold = Some(RolloutHold::Updating);
        status.phase = DrainPhase::TimedOut;
        status.awaiting_report = true;
        assert_eq!(
            last_line(&status),
            "OS rollout os-3 is updating node-2, and uncordons it once it's back (`relish os \
             status`)"
        );
    }

    /// `relish os resume --skip-drain`: nothing is waited for. A cluster's
    /// only live node isn't waited for either; the council's record can't
    /// say so, and that node reads as updating within a tick.
    #[test]
    fn a_skipped_drain_does_not_say_the_rollout_waits() {
        let mut status = rollouts();
        status.rollout_hold = Some(RolloutHold::Draining { waits: false });
        assert_eq!(
            last_line(&status),
            "OS rollout os-3 was told not to wait on this drain (`--skip-drain`): it reboots \
             node-2 with what's left on it, and uncordons it after (`relish os status`)"
        );
    }

    /// A rollout's drain the rollout doesn't hold just now (read between
    /// two council entries) promises nothing.
    #[test]
    fn a_rollouts_drain_with_no_hold_points_at_the_rollout() {
        let mut status = rollouts();
        status.rollout_hold = None;
        assert_eq!(
            last_line(&status),
            "`relish os status` says where OS rollout os-3 stands"
        );
    }

    #[test]
    fn uncordon_says_which_cordon_is_left() {
        let free = CordonAnswer {
            node: "node-2".into(),
            cordoned: false,
            cordoned_by: Vec::new(),
        };
        assert_eq!(
            render_uncordoned(&free),
            "node-2 uncordoned: it takes new work again"
        );
        let held = CordonAnswer {
            node: "node-2".into(),
            cordoned: true,
            cordoned_by: vec![NodeCordon {
                reason: CordonReason::OsRollout,
                set_by: "OS rollout os-1".into(),
                set_at_unix_ms: 1,
            }],
        };
        assert_eq!(
            render_uncordoned(&held),
            "node-2: your cordon and drain are cleared, but it's still cordoned by the OS \
             rollout (set by OS rollout os-1) (relish os status)"
        );
    }

    #[test]
    fn cordon_names_who_set_it_and_how_to_drain() {
        let answer = CordonAnswer {
            node: "node-2".into(),
            cordoned: true,
            cordoned_by: vec![NodeCordon {
                reason: CordonReason::Operator,
                set_by: "alice".into(),
                set_at_unix_ms: 1,
            }],
        };
        assert_eq!(
            render_cordoned(&answer),
            "node-2 cordoned by an operator (set by alice): it takes no new work, and what it \
             runs stays (relish drain node-2 moves it)"
        );
    }

    /// What's left names cold moves as replicas: under D1 a listed move
    /// may carry no volume.
    #[test]
    fn what_is_left_counts_replicas_moving_cold() {
        let mut status = draining();
        status.moving_cold = vec![crate::cluster::drain::ColdMoveWorkload {
            app: AppId::new("web", "default"),
            ordinal: 0,
            move_id: Some(crate::moves::MoveId(4)),
            phase: Some(crate::moves::MovePhase::Active),
            target: Some("node-3".into()),
            since_unix_ms: Some(1),
            requested_by: Some("alice".into()),
            cause: Some(crate::moves::MoveCause::Operator),
            waiting: None,
            transfer: None,
        }];
        let left = unfinished_reason(&status);
        assert!(left.contains("1 replica moving cold"), "{left}");
        assert!(!left.contains("volume replica"), "{left}");
    }

    /// A cold move the drain didn't ask for says who did; one not requested
    /// yet says why, in the council's words.
    #[test]
    fn a_cold_move_says_who_asked_and_why_one_waits() {
        let mut status = draining();
        let cold = |move_id: Option<u64>, cause, waiting: Option<&str>| {
            crate::cluster::drain::ColdMoveWorkload {
                app: AppId::new("db", "default"),
                ordinal: 0,
                move_id: move_id.map(crate::moves::MoveId),
                phase: move_id.map(|_| crate::moves::MovePhase::SourceFenced),
                target: move_id.map(|_| "node-3".to_string()),
                since_unix_ms: move_id.map(|_| 1),
                requested_by: move_id.map(|_| "alice".to_string()),
                cause,
                waiting: waiting.map(str::to_string),
                transfer: None,
            }
        };
        status.moving_cold = vec![
            cold(Some(4), Some(crate::moves::MoveCause::Operator), None),
            cold(
                None,
                None,
                Some("app default/db already has 1 replica(s) moving"),
            ),
        ];
        let text = render_status(&status);
        assert!(
            text.contains("move m4 to node-3 is source-fenced, requested by alice"),
            "{text}"
        );
        assert!(
            text.contains("no move yet: app default/db already has 1"),
            "{text}"
        );
    }

    /// #3178: a cold move whose volumes are being carried says how far
    /// they are, on its line.
    #[test]
    fn a_cold_move_says_how_far_its_volumes_are() {
        let mut status = draining();
        status.moving_cold = vec![crate::cluster::drain::ColdMoveWorkload {
            app: AppId::new("db", "default"),
            ordinal: 0,
            move_id: Some(crate::moves::MoveId(4)),
            phase: Some(crate::moves::MovePhase::SourceFenced),
            target: Some("node-3".into()),
            since_unix_ms: Some(1),
            requested_by: Some("drain node-1".into()),
            cause: Some(crate::moves::MoveCause::Drain {
                node: "node-1".into(),
            }),
            waiting: None,
            transfer: Some(crate::moves::Transfer {
                stage: crate::moves::TransferStage::Hashing,
                bytes: 5 << 30,
                entries: 340,
                attempt: 1,
                started_at_unix_ms: 1,
                hashing_started_at_unix_ms: None,
                grew_at_unix_ms: 1,
            }),
        }];
        let text = render_status(&status);
        assert!(
            text.contains(
                "move m4 to node-3 is source-fenced; the source is hashing the volumes: 5.0 GiB \
                 and 340 entries read"
            ),
            "{text}"
        );
    }

    /// #657 step 4 review: a released move off the node comes first, with
    /// where its replica's last good copy is.
    #[test]
    fn a_released_move_is_named_first_with_its_tombstone() {
        let mut status = draining();
        status.released = vec![crate::cluster::drain::ReleasedMove {
            app: AppId::new("db", "default"),
            ordinal: 0,
            move_id: crate::moves::MoveId(4),
            tombstones: vec![crate::cluster::drain::TombstoneRef {
                node: "node-2".into(),
                path: "/data.move-tombstone-m4-e1".into(),
            }],
        }];
        let text = render_status(&status);
        let second = text.lines().nth(1).unwrap();
        assert!(
            second.contains("don't wipe node-2 until you've checked db#0 has its data elsewhere")
                && second.contains("set aside as /data.move-tombstone-m4-e1 on node-2")
                && second.contains("if it's still there"),
            "{text}"
        );
    }

    #[test]
    fn progress_is_one_line() {
        assert_eq!(
            render_progress(&draining()),
            "node-2: draining, 1 moving, 0 stopping, 1 blocked, 2 job runs holding work, \
             0 job chunks running, 0 stopped"
        );
    }
}
