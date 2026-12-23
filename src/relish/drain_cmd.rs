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
    status.phase != DrainPhase::Draining
        || (status.moving.is_empty()
            && status.moving_cold.len() == stuck
            && status.jobs.is_empty()
            && status.stopping.is_empty()
            && status.job_chunks_running.is_empty()
            && !status.awaiting_report
            && (!status.blocked.is_empty() || stuck > 0))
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
fn chunks_stopping(status: &DrainStatus) -> Vec<&RunningChunks> {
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
fn run_label(batch_id: u64, job: Option<&str>) -> String {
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
    let mut parts = Vec::new();
    if !status.moving.is_empty() {
        parts.push(count(status.moving.len(), "replica", "still moving"));
    }
    if !status.moving_cold.is_empty() {
        parts.push(count(status.moving_cold.len(), "replica", "moving cold"));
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
    let what = parts.join(", ");
    match status.phase {
        DrainPhase::TimedOut => format!(
            "its timeout passed with {what}; it stays cordoned (relish drain status {})",
            status.node
        ),
        _ => format!(
            "{what}; `relish drain {} --force` stops them and leaves their data, \
             `relish uncordon {}` gives up",
            status.node, status.node
        ),
    }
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
    format!(
        "{}: {}, {} moving{cold}, {} stopping, {} blocked, {} job run{} holding work, \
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
        let copies: Vec<String> = released
            .tombstones
            .iter()
            .map(|tombstone| format!("{} on {}", tombstone.path, tombstone.node))
            .collect();
        let _ = writeln!(
            text,
            "  released {}/{} replica {} (move {}): don't wipe {} until {}#{} runs healthy \
             elsewhere; its last good copy was set aside as {}; `relish volumes` lists it if \
             it's still there",
            released.app.namespace,
            released.app.name,
            released.ordinal,
            released.move_id,
            status.node,
            released.app.name,
            released.ordinal,
            copies.join(", ")
        );
    }
    if status.force {
        let _ = writeln!(
            text,
            "  forced: what can't move is stopped, its data left in place"
        );
    }
    for workload in &status.moving {
        let _ = writeln!(
            text,
            "  moving   {}/{} replica {}: its replacement starts elsewhere first",
            workload.app.namespace, workload.app.name, workload.ordinal
        );
    }
    for cold in &status.moving_cold {
        let how = match (cold.move_id, cold.phase, &cold.target) {
            (Some(id), Some(phase), Some(target)) => {
                // A move the drain didn't ask for says who did.
                let asked = match (&cold.cause, &cold.requested_by) {
                    (Some(crate::moves::MoveCause::Operator), Some(who)) => {
                        format!(", requested by {who}")
                    }
                    _ => String::new(),
                };
                format!("move {id} to {target} is {phase}{asked}")
            }
            _ => format!(
                "no move yet: {}",
                cold.waiting
                    .as_deref()
                    .unwrap_or("the leader is finding a node to move it to")
            ),
        };
        let _ = writeln!(
            text,
            "  cold     {}/{} replica {}: {how}",
            cold.app.namespace, cold.app.name, cold.ordinal
        );
    }
    // A forced stop that hasn't finished is named once, as stopping.
    let forced = |app: &crate::meat::types::AppId, ordinal: u32| {
        status
            .stopped
            .iter()
            .any(|stop| stop.app == *app && stop.ordinal == ordinal)
    };
    for workload in &status.stopping {
        let why = if forced(&workload.app, workload.ordinal) {
            "forced, its data left in place"
        } else {
            "moved off"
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
            stop.app.namespace, stop.app.name, stop.ordinal, stop.blocker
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

/// What the operator does next.
fn next_step(status: &DrainStatus) -> String {
    let node = &status.node;
    match status.phase {
        DrainPhase::Drained => format!(
            "{node} is drained and stays cordoned: do the maintenance, then `relish uncordon {node}`"
        ),
        DrainPhase::TimedOut => format!(
            "the timeout passed with work left; {node} stays cordoned and nothing blocked was \
             stopped. `relish drain {node} --force` stops what can't move, or \
             `relish uncordon {node}` gives up"
        ),
        DrainPhase::Draining if waiting_is_over(status) => format!(
            "only work that can't move is left: `relish drain {node} --force` stops it and \
             leaves its data, or `relish uncordon {node}` gives up"
        ),
        DrainPhase::Draining => format!("follow it with `relish drain status {node}`"),
    }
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
            started_at_unix_secs: 1_000,
            deadline_unix_secs: 2_800,
            force: false,
            move_volumes: false,
            moving: vec![DrainWorkload {
                app: AppId::new("web", "default"),
                ordinal: 1,
            }],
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
            second.contains("don't wipe node-2 until db#0 runs healthy elsewhere")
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
