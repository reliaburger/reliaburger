//! Draining a node (#656): cordon it, move what can move, name the rest.
//!
//! `relish drain <node>` writes a [`DrainRecord`] through
//! `RaftRequest::DrainStart`. In the same entry the state machine sets the
//! node's [`CordonReason::Drain`](crate::cluster::cordon::CordonReason)
//! mark, so the node takes no new work, and that reason moves work. From
//! then on the leader's scheduling pass does the moving, one rule per kind
//! of workload ([`AppDrain`]):
//!
//! - A replica of an app that can restart elsewhere **moves**. The pass
//!   places its replacement on another node first and keeps the old one
//!   running until the app has enough serving replicas without it
//!   ([`releasable`]), so a drain never takes an app below its availability
//!   budget: its replica count less the deploy's `max_unavailable`.
//! - A replica whose data lives on the node (a managed volume or a host
//!   path) **blocks** the drain, named with its [`Blocker`]. The drain never
//!   stops it by itself, however long it waits. `--force` stops it, leaves
//!   its data where it is, and records it as a [`ForcedStop`], never as a
//!   move.
//! - A daemon set's copy **stays**: it runs on every node by design.
//! - Job work isn't moved. Job grants already skip a cordoned node. Chunks
//!   of a run that replays at least once (a bulk task array, or a job with
//!   `replay_unknown`) go back to the queue; the task-array leader requeues
//!   them. Chunks of a single-attempt run are waited for, named, until they
//!   finish.
//!
//! [`status`] reads all of it from the council's desired state, and checks
//! it against what the drained node itself last said it runs
//! ([`NodeActivity`]): a replica the drain moved off stops with its grace
//! and its `pre_stop` hook, so the node isn't drained until its own fresh
//! report shows it gone. A requeued chunk is the same: the council's state
//! takes it from the node at once, but the node only hears at the leader's
//! next task sync, and then stops the chunk's tasks with their grace. Job
//! tasks aren't in a node's report, so the node counts the chunks it still
//! runs in its answer to that sync, and it isn't drained until the count
//! is zero (#3098). The leader holds the reports and the sync answers, so
//! the API answers a drain's status there. A drain whose deadline passes with work left is timed out: the
//! node stays cordoned and the status lists what's left. Nothing is torn
//! down because a clock ran out.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::config::AppSpec;
use crate::config::types::Replicas;
use crate::meat::types::AppId;

/// How long `relish drain` waits for a node to empty when no `--timeout`
/// is given.
pub const DEFAULT_TIMEOUT_SECS: u64 = 30 * 60;

/// The longest timeout a drain may ask for. A day is far beyond any stop
/// hook; anything longer is a typo, not a plan.
pub const MAX_TIMEOUT_SECS: u64 = 24 * 60 * 60;

/// One drain, as the council holds it: who started it, when, how long it
/// may take, and whether it may stop what can't move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainRecord {
    /// Who started it: the operator's principal.
    pub set_by: String,
    /// When it started, on the clock of the node that took the request.
    pub started_at_unix_secs: u64,
    /// How long it may take before its status says it timed out.
    pub timeout_secs: u64,
    /// Whether it stops the workloads that block it (`--force`).
    pub force: bool,
    /// What a forced drain stopped instead of moving, written in the same
    /// entry that forced it. Each stays stopped until the node is
    /// uncordoned.
    pub forced_stops: Vec<ForcedStop>,
}

impl DrainRecord {
    /// When its status turns to timed out.
    pub fn deadline_unix_secs(&self) -> u64 {
        self.started_at_unix_secs.saturating_add(self.timeout_secs)
    }
}

/// A replica a forced drain stopped rather than moved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForcedStop {
    /// The app.
    pub app: AppId,
    /// The replica's ordinal.
    pub ordinal: u32,
    /// Why it couldn't move.
    pub blocker: Blocker,
}

/// Why a workload can't move off a draining node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Blocker {
    /// It keeps data in a managed volume on the node. Moving it cold is
    /// #657; until then it waits for the node.
    ManagedVolume,
    /// It bind-mounts a path from the node's own disk.
    HostPath,
}

impl fmt::Display for Blocker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Blocker::ManagedVolume => "keeps its data in a managed volume on this node",
            Blocker::HostPath => "keeps its data in a host path on this node",
        })
    }
}

/// What a drain does with an app's replica on the draining node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppDrain {
    /// It restarts elsewhere: surge a replacement, then stop it.
    Moves,
    /// A daemon set's copy: it stays.
    Stays,
    /// Its data is on the node: the drain waits for it, by name.
    Blocked(Blocker),
}

/// How a drain treats `spec`'s replicas.
// TODO(#659): an app's `[app.x.move]` policy decides this once it exists.
pub fn classify(spec: &AppSpec) -> AppDrain {
    if matches!(spec.replicas, Replicas::DaemonSet) {
        return AppDrain::Stays;
    }
    if crate::cluster::orchestrate::has_managed_volume(spec) {
        return AppDrain::Blocked(Blocker::ManagedVolume);
    }
    if crate::cluster::orchestrate::has_host_path_volume(spec) {
        return AppDrain::Blocked(Blocker::HostPath);
    }
    AppDrain::Moves
}

/// One replica of a moving app still on the draining node, and whether
/// its node reports it serving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Leaving {
    /// The replica's ordinal.
    pub ordinal: u32,
    /// Whether it's serving (running and healthy).
    pub serving: bool,
}

/// Which leaving replicas may stop this pass.
///
/// `serving_staying` counts the app's other replicas that are serving now;
/// a replacement placed this pass hasn't started, so it isn't one.
/// `floor` is the app's availability budget: the fewest serving replicas
/// it may have. `must_keep` is how many leaving replicas have no
/// replacement placed at all (no room elsewhere): that many stay whatever
/// the budget says, as the scheduler keeps a stranded replica.
///
/// A leaving replica that isn't serving adds nothing, so it may stop. A
/// serving one may stop only while the app keeps at least `floor` serving
/// replicas without it. So the serving count after the stops is never
/// below `floor`, or below what it was, whichever is lower.
pub fn releasable(
    leaving: &[Leaving],
    serving_staying: usize,
    floor: usize,
    must_keep: usize,
) -> BTreeSet<u32> {
    let mut order: Vec<Leaving> = leaving.to_vec();
    // Stop the ones that serve nothing first, then the highest ordinals.
    order.sort_by_key(|leaving| (leaving.serving, std::cmp::Reverse(leaving.ordinal)));
    let mut serving = serving_staying + leaving.iter().filter(|leaving| leaving.serving).count();
    let may_stop = leaving.len().saturating_sub(must_keep);
    let mut released = BTreeSet::new();
    for candidate in order {
        if released.len() >= may_stop {
            break;
        }
        if candidate.serving {
            if serving <= floor {
                break;
            }
            serving -= 1;
        }
        released.insert(candidate.ordinal);
    }
    released
}

/// Where a drain stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DrainPhase {
    /// Work is still moving or blocked, within the timeout.
    Draining,
    /// Nothing that a drain waits for is left. The node stays cordoned
    /// until `relish uncordon`.
    Drained,
    /// The timeout passed with work left. The node stays cordoned, the
    /// moves carry on, and nothing blocked was stopped.
    TimedOut,
}

impl fmt::Display for DrainPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DrainPhase::Draining => "draining",
            DrainPhase::Drained => "drained",
            DrainPhase::TimedOut => "timed out",
        })
    }
}

/// One replica a drain still waits for, or one it leaves alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainWorkload {
    /// The app.
    pub app: AppId,
    /// The replica's ordinal.
    pub ordinal: u32,
}

/// A replica that blocks the drain, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedWorkload {
    /// The app.
    pub app: AppId,
    /// The replica's ordinal.
    pub ordinal: u32,
    /// Why it can't move.
    pub blocker: Blocker,
}

/// Job work still held on the draining node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldJobWork {
    /// The run (`relish batch-status <id>`).
    pub batch_id: u64,
    /// The job's name, when the run belongs to one.
    pub job: Option<String>,
    /// How many chunks the node holds.
    pub chunks: u64,
    /// Whether the run replays at least once, so its chunks go back to the
    /// queue; a single-attempt run's are waited for.
    pub requeued: bool,
}

/// What `relish drain status` shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainStatus {
    /// The node.
    pub node: String,
    /// Where it stands.
    pub phase: DrainPhase,
    /// Who started it.
    pub set_by: String,
    /// When it started.
    pub started_at_unix_secs: u64,
    /// When it times out.
    pub deadline_unix_secs: u64,
    /// Whether it stops what blocks it.
    pub force: bool,
    /// Replicas still on the node that will move: each has a replacement
    /// starting, or is waiting for room or for the app's budget.
    pub moving: Vec<DrainWorkload>,
    /// Replicas that block the drain.
    pub blocked: Vec<BlockedWorkload>,
    /// Replicas the drain stopped because it was forced. Not moved: their
    /// data is still on the node.
    pub stopped: Vec<ForcedStop>,
    /// Daemon set copies, which stay.
    pub stays: Vec<DrainWorkload>,
    /// Job work still held on the node.
    pub jobs: Vec<HeldJobWork>,
    /// Replicas the drain moved or stopped that haven't finished stopping:
    /// ones the node still reports running (the grace, a `pre_stop` hook),
    /// and ones a forced drain has recorded as stopped whose placement the
    /// leader's next scheduling pass hasn't dropped yet.
    pub stopping: Vec<DrainWorkload>,
    /// The chunks of job work the node says it still runs, by run: ones
    /// it holds, and ones the drain took back whose tasks it hasn't
    /// finished stopping (#3098). Empty when it runs none; when the leader
    /// can't say, it's empty too and `awaiting_report` is set.
    pub job_chunks_running: Vec<RunningChunks>,
    /// Whether the answer lacks a fresh report from the node, or its
    /// answer to the leader's last task sync, so it can't say yet that the
    /// node stopped what the drain moved off it. A new leader has neither
    /// for a few seconds.
    pub awaiting_report: bool,
}

/// One run's chunks a draining node still runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningChunks {
    /// The run (`relish batch-status <id>`).
    pub batch_id: u64,
    /// The job's name, when the run belongs to one the cluster still
    /// lists.
    pub job: Option<String>,
    /// How many of its chunks the node still runs.
    pub chunks: u64,
}

/// What a draining node itself last said it runs, which [`status`] checks
/// the council's state against.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeActivity {
    /// The replicas in its fresh report, as app and ordinal. Job tasks
    /// aren't among them: a node reports its supervisor's instances, and
    /// tasks run outside the supervisor.
    pub replicas: Vec<DrainWorkload>,
    /// The job chunks it still runs, by run (batch id), by its answer to
    /// the leader's last task sync.
    pub job_chunks: BTreeMap<u64, u64>,
}

/// What `node` itself last said it runs, for [`status`], from the two
/// things a leader holds about it: its state report in `reports`, the
/// leader's aggregated reports, and `job_chunks`, its answer to the
/// leader's last task sync (`TaskArrayService::live_chunks_on`).
///
/// `None` when either is missing for a node that is still
/// [`NodePresence::Present`]: a report that isn't fresh counts as missing,
/// and so does a chunk count the leader can't vouch for, which is never
/// read as zero. A node that is [`NodePresence::Gone`] runs nothing, so it
/// gets an empty activity whatever is missing.
///
/// The drain's API route and anything else that waits for a node to empty
/// (an OS rollout before its reboot) build the activity here, so they
/// can't come to different answers about the same node.
pub fn node_activity(
    reports: &crate::reporting::aggregator::AggregatedState,
    node: &crate::meat::NodeId,
    job_chunks: Option<BTreeMap<u64, u64>>,
    presence: NodePresence,
) -> Option<NodeActivity> {
    let replicas = reports
        .reports
        .get(node)
        .filter(|_| reports.report_is_fresh(node))
        .map(|report| {
            report
                .running_apps
                .iter()
                .map(|instance| DrainWorkload {
                    app: AppId::new(&instance.app_name, &instance.namespace),
                    ordinal: instance.instance_id,
                })
                .collect::<Vec<_>>()
        });
    match (replicas, job_chunks) {
        (Some(replicas), Some(job_chunks)) => Some(NodeActivity {
            replicas,
            job_chunks,
        }),
        _ => (presence == NodePresence::Gone).then(NodeActivity::default),
    }
}

/// Whether a draining node could still be running what the drain moved
/// off it, when the leader has nothing fresh from it to judge by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodePresence {
    /// It may still be running its work: no evidence says it has stopped.
    /// Missing reports are waited for.
    Present,
    /// It has gone and runs nothing: gossip confirmed it dead or saw it
    /// leave, or an operator retired it.
    Gone,
}

impl NodePresence {
    /// A node's presence from `gossip`, its SWIM state as this node last
    /// saw it (`None` when the roster doesn't know the node), and
    /// `retired`, whether an operator decommissioned it.
    ///
    /// Only proof that it has gone makes a node `Gone`: `Dead`, `Left` or
    /// retired. A `Suspect` node has missed a probe, which a busy node
    /// does while it runs everything it ran before, so it is `Present`. A
    /// node the roster doesn't know is `Present` too. That is a node this
    /// leader has never heard of (it has just started, or the name is a
    /// node dead for so long the roster forgot it), and not knowing isn't
    /// proof. Its drain then waits until the node reports, or until it is
    /// decommissioned, which is the operator saying it has stopped.
    ///
    /// Every caller of [`node_activity`] gets its presence here, so no two
    /// of them can disagree about which nodes have gone.
    pub fn of(gossip: Option<crate::mustard::state::NodeState>, retired: bool) -> Self {
        use crate::mustard::state::NodeState;
        match gossip {
            _ if retired => NodePresence::Gone,
            Some(NodeState::Dead | NodeState::Left) => NodePresence::Gone,
            Some(NodeState::Alive | NodeState::Suspect) | None => NodePresence::Present,
        }
    }
}

impl DrainStatus {
    /// Whether anything is left that the drain waits for.
    pub fn has_work_left(&self) -> bool {
        !self.moving.is_empty()
            || !self.blocked.is_empty()
            || !self.jobs.is_empty()
            || !self.stopping.is_empty()
            || !self.job_chunks_running.is_empty()
            || self.awaiting_report
    }
}

/// The drain on `node` as the council's desired state has it at `now`, or
/// `None` when the node isn't draining.
///
/// `activity` is what the node itself last said it runs (nothing, for a
/// node that has gone, see [`NodePresence`]), or `None` when the leader lacks its
/// fresh report or its answer to the last task sync. A replica it runs
/// that isn't committed there any more is still stopping, and so is a
/// chunk it still runs; the drain isn't done until both have stopped.
pub fn status(
    desired: &crate::council::types::DesiredState,
    node: &str,
    now_unix_secs: u64,
    activity: Option<NodeActivity>,
) -> Option<DrainStatus> {
    let record = desired.drains.get(node)?;
    let mut moving = Vec::new();
    let mut blocked = Vec::new();
    let mut stays = Vec::new();
    let mut stopping = Vec::new();
    let mut apps: Vec<&AppId> = desired.scheduling.keys().collect();
    apps.sort();
    for app in apps {
        let Some(spec) = desired.apps.get(app) else {
            continue;
        };
        let mut here: Vec<u32> = desired.scheduling[app]
            .iter()
            .filter(|placement| placement.node_id.0 == node)
            .map(|placement| placement.ordinal)
            .collect();
        here.sort_unstable();
        for ordinal in here {
            let workload = DrainWorkload {
                app: app.clone(),
                ordinal,
            };
            match classify(spec) {
                AppDrain::Moves => moving.push(workload),
                AppDrain::Stays => stays.push(workload),
                // A forced drain records its stops in the entry that forces
                // it, a pass before the leader drops the placements. Until
                // then the replica isn't blocked any more, and it hasn't
                // stopped: it's stopping.
                AppDrain::Blocked(_)
                    if record
                        .forced_stops
                        .iter()
                        .any(|stop| stop.app == *app && stop.ordinal == ordinal) =>
                {
                    stopping.push(workload);
                }
                AppDrain::Blocked(blocker) => blocked.push(BlockedWorkload {
                    app: app.clone(),
                    ordinal,
                    blocker,
                }),
            }
        }
    }
    let node_id = crate::meat::NodeId::new(node);
    let jobs = desired
        .task_arrays
        .iter()
        .filter_map(|(batch_id, array)| {
            let held = array.state.held_by(&node_id)?;
            let run = desired.task_arrays.jobs().run(batch_id);
            Some(HeldJobWork {
                batch_id,
                job: run.map(|run| run.name.clone()),
                chunks: held.len(),
                requeued: run.is_none_or(|run| run.replay_unknown),
            })
        })
        .collect();
    let awaiting_report = activity.is_none();
    let activity = activity.unwrap_or_default();
    stopping.extend(activity.replicas.into_iter().filter(|running| {
        !desired
            .scheduling
            .get(&running.app)
            .is_some_and(|placements| {
                placements
                    .iter()
                    .any(|p| p.node_id.0 == node && p.ordinal == running.ordinal)
            })
    }));
    stopping.sort_by(|a, b| (&a.app, a.ordinal).cmp(&(&b.app, b.ordinal)));
    stopping.dedup();
    let mut status = DrainStatus {
        node: node.to_string(),
        phase: DrainPhase::Draining,
        set_by: record.set_by.clone(),
        started_at_unix_secs: record.started_at_unix_secs,
        deadline_unix_secs: record.deadline_unix_secs(),
        force: record.force,
        moving,
        blocked,
        stopped: record.forced_stops.clone(),
        stays,
        jobs,
        stopping,
        job_chunks_running: activity
            .job_chunks
            .into_iter()
            .filter(|(_, chunks)| *chunks > 0)
            .map(|(batch_id, chunks)| RunningChunks {
                batch_id,
                job: desired
                    .task_arrays
                    .jobs()
                    .run(batch_id)
                    .map(|run| run.name.clone()),
                chunks,
            })
            .collect(),
        awaiting_report,
    };
    status.phase = if !status.has_work_left() {
        DrainPhase::Drained
    } else if now_unix_secs >= status.deadline_unix_secs {
        DrainPhase::TimedOut
    } else {
        DrainPhase::Draining
    };
    Some(status)
}

/// The replicas a forced drain of `node` stops: every replica there whose
/// app blocks a drain. Called by the state machine when it applies the
/// drain, so every replica records the same list.
pub fn forced_stops(desired: &crate::council::types::DesiredState, node: &str) -> Vec<ForcedStop> {
    let mut stops: Vec<ForcedStop> = desired
        .scheduling
        .iter()
        .filter_map(|(app, placements)| {
            let AppDrain::Blocked(blocker) = classify(desired.apps.get(app)?) else {
                return None;
            };
            Some(
                placements
                    .iter()
                    .filter(|placement| placement.node_id.0 == node)
                    .map(move |placement| ForcedStop {
                        app: app.clone(),
                        ordinal: placement.ordinal,
                        blocker,
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .flatten()
        .collect();
    stops.sort_by(|a, b| (&a.app, a.ordinal).cmp(&(&b.app, b.ordinal)));
    stops
}

/// How many of `app`'s replicas forced drains hold stopped, across every
/// draining node. The scheduler runs the app with that many fewer until
/// the node is uncordoned, so it doesn't start them again elsewhere on an
/// empty volume.
pub fn forced_stop_count(desired: &crate::council::types::DesiredState, app: &AppId) -> usize {
    desired
        .drains
        .values()
        .flat_map(|record| &record.forced_stops)
        .filter(|stop| &stop.app == app)
        .count()
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::meat::types::{NodeId, Placement};

    fn spec(toml_text: &str) -> AppSpec {
        toml::from_str(toml_text).unwrap()
    }

    /// An app with one volume: managed with no `source`, a host path with.
    fn with_volume(image: &str, source: Option<&str>) -> AppSpec {
        let mut spec = spec(&format!("image = \"{image}\""));
        spec.volumes.push(crate::config::types::VolumeSpec {
            path: "/data".into(),
            source: source.map(Into::into),
            size: None,
        });
        spec
    }

    fn placed(node: &str, ordinal: u32) -> Placement {
        Placement {
            node_id: NodeId::new(node),
            resources: Default::default(),
            ordinal,
        }
    }

    fn draining(desired: &mut crate::council::types::DesiredState, node: &str, force: bool) {
        desired.drains.insert(
            node.to_string(),
            DrainRecord {
                set_by: "alice".into(),
                started_at_unix_secs: 100,
                timeout_secs: 60,
                force,
                forced_stops: Vec::new(),
            },
        );
    }

    #[test]
    fn a_stateless_app_moves_a_volume_app_blocks_and_a_daemon_stays() {
        assert_eq!(classify(&spec(r#"image = "web:1""#)), AppDrain::Moves);
        assert_eq!(
            classify(&with_volume("db:1", None)),
            AppDrain::Blocked(Blocker::ManagedVolume)
        );
        assert_eq!(
            classify(&with_volume("cache:1", Some("/srv/cache"))),
            AppDrain::Blocked(Blocker::HostPath)
        );
        assert_eq!(
            classify(&spec("image = \"ship:1\"\nreplicas = \"*\"\n")),
            AppDrain::Stays
        );
    }

    #[test]
    fn the_old_replica_stays_until_its_replacement_serves() {
        let leaving = [Leaving {
            ordinal: 0,
            serving: true,
        }];
        // Three replicas, budget three: two others serve, the replacement
        // is still starting.
        assert!(releasable(&leaving, 2, 3, 0).is_empty());
        // The replacement serves.
        assert_eq!(releasable(&leaving, 3, 3, 0), BTreeSet::from([0]));
    }

    #[test]
    fn a_replica_that_serves_nothing_stops_at_once() {
        let leaving = [Leaving {
            ordinal: 4,
            serving: false,
        }];
        assert_eq!(releasable(&leaving, 0, 3, 0), BTreeSet::from([4]));
    }

    #[test]
    fn a_replica_with_no_replacement_stays_whatever_the_budget() {
        let leaving = [
            Leaving {
                ordinal: 0,
                serving: true,
            },
            Leaving {
                ordinal: 1,
                serving: false,
            },
        ];
        assert_eq!(releasable(&leaving, 5, 0, 1), BTreeSet::from([1]));
        assert!(releasable(&leaving, 5, 0, 2).is_empty());
    }

    #[test]
    fn max_unavailable_lets_a_replica_stop_before_its_replacement_serves() {
        let leaving = [
            Leaving {
                ordinal: 0,
                serving: true,
            },
            Leaving {
                ordinal: 1,
                serving: true,
            },
        ];
        // Four replicas, two here, max_unavailable = 1: one may stop now.
        assert_eq!(releasable(&leaving, 2, 3, 0), BTreeSet::from([1]));
    }

    #[test]
    fn status_sorts_the_node_into_moving_blocked_stays_and_jobs() {
        let mut desired = crate::council::types::DesiredState::default();
        let apps = [
            (
                "web",
                spec(r#"image = "web:1""#),
                vec![placed("n1", 0), placed("n2", 1)],
            ),
            ("db", with_volume("db:1", None), vec![placed("n1", 0)]),
            (
                "ship",
                spec("image = \"ship:1\"\nreplicas = \"*\"\n"),
                vec![placed("n1", 0), placed("n2", 1)],
            ),
            ("api", spec(r#"image = "api:1""#), vec![placed("n2", 0)]),
        ];
        for (name, app_spec, placements) in apps {
            let app = AppId::new(name, "default");
            desired.apps.insert(app.clone(), app_spec);
            desired.scheduling.insert(app, placements);
        }
        assert!(
            status(&desired, "n1", 0, Some(NodeActivity::default())).is_none(),
            "not draining"
        );
        draining(&mut desired, "n1", false);

        let drain = status(&desired, "n1", 120, Some(NodeActivity::default())).unwrap();
        assert_eq!(drain.phase, DrainPhase::Draining);
        assert_eq!(drain.deadline_unix_secs, 160);
        assert_eq!(
            drain.moving,
            vec![DrainWorkload {
                app: AppId::new("web", "default"),
                ordinal: 0
            }]
        );
        assert_eq!(
            drain.blocked,
            vec![BlockedWorkload {
                app: AppId::new("db", "default"),
                ordinal: 0,
                blocker: Blocker::ManagedVolume,
            }]
        );
        assert_eq!(drain.stays.len(), 1);
        assert!(drain.jobs.is_empty());

        // Past the deadline with work left: timed out, nothing dropped.
        let late = status(&desired, "n1", 160, Some(NodeActivity::default())).unwrap();
        assert_eq!(late.phase, DrainPhase::TimedOut);
        assert_eq!(late.blocked.len(), 1);

        // The web replica moved and the db was forced off: drained, with
        // the daemon still there.
        let web = AppId::new("web", "default");
        desired
            .scheduling
            .insert(web, vec![placed("n2", 1), placed("n3", 2)]);
        let db = AppId::new("db", "default");
        let stops = forced_stops(&desired, "n1");
        assert_eq!(
            stops,
            vec![ForcedStop {
                app: db.clone(),
                ordinal: 0,
                blocker: Blocker::ManagedVolume,
            }]
        );
        desired.scheduling.insert(db.clone(), Vec::new());
        desired.drains.get_mut("n1").unwrap().forced_stops = stops;
        let done = status(&desired, "n1", 500, Some(NodeActivity::default())).unwrap();
        assert_eq!(done.phase, DrainPhase::Drained, "{done:?}");
        assert_eq!(done.stopped.len(), 1);
        assert_eq!(done.stays.len(), 1);
        assert_eq!(forced_stop_count(&desired, &db), 1);
        assert_eq!(
            forced_stop_count(&desired, &AppId::new("api", "default")),
            0
        );
    }

    /// The review of #3090 (M2): the node isn't drained while it still runs
    /// a replica the drain moved off it, or while there's no fresh report
    /// from it to say it doesn't.
    #[test]
    fn a_node_is_drained_only_once_its_own_report_shows_the_moved_replica_gone() {
        let mut desired = crate::council::types::DesiredState::default();
        let web = AppId::new("web", "default");
        let ship = AppId::new("ship", "default");
        desired.apps.insert(web.clone(), spec(r#"image = "web:1""#));
        desired
            .apps
            .insert(ship.clone(), spec("image = \"ship:1\"\nreplicas = \"*\"\n"));
        // The web replica has moved to n2; the daemon's copy stays on n1.
        desired
            .scheduling
            .insert(web.clone(), vec![placed("n2", 1)]);
        desired
            .scheduling
            .insert(ship.clone(), vec![placed("n1", 0)]);
        draining(&mut desired, "n1", false);
        let runs = |workloads: &[(&AppId, u32)]| {
            Some(NodeActivity {
                replicas: workloads
                    .iter()
                    .map(|(app, ordinal)| DrainWorkload {
                        app: (*app).clone(),
                        ordinal: *ordinal,
                    })
                    .collect(),
                job_chunks: BTreeMap::new(),
            })
        };

        let stopping = status(&desired, "n1", 120, runs(&[(&web, 0), (&ship, 0)])).unwrap();
        assert_eq!(stopping.phase, DrainPhase::Draining);
        assert_eq!(
            stopping.stopping,
            vec![DrainWorkload {
                app: web.clone(),
                ordinal: 0
            }]
        );
        let unheard = status(&desired, "n1", 120, None).unwrap();
        assert_eq!(unheard.phase, DrainPhase::Draining);
        assert!(unheard.awaiting_report);

        let done = status(&desired, "n1", 120, runs(&[(&ship, 0)])).unwrap();
        assert_eq!(done.phase, DrainPhase::Drained, "{done:?}");
        assert!(done.stopping.is_empty() && !done.awaiting_report);
    }

    /// #3098, found by #656's exit test on the quickstart cluster: a forced
    /// drain records its stops in the entry that forces it, and the leader
    /// drops their placements a pass later. In between, the first answer
    /// listed the replica as both blocked and stopped. It is neither
    /// blocked nor gone: it's stopping, and the node isn't drained.
    #[test]
    fn a_forced_stop_still_placed_is_stopping_not_blocked_and_not_drained() {
        let mut desired = crate::council::types::DesiredState::default();
        let db = AppId::new("db", "default");
        desired.apps.insert(db.clone(), with_volume("db:1", None));
        desired.scheduling.insert(db.clone(), vec![placed("n1", 0)]);
        draining(&mut desired, "n1", true);
        desired.drains.get_mut("n1").unwrap().forced_stops = forced_stops(&desired, "n1");
        let replica = DrainWorkload {
            app: db.clone(),
            ordinal: 0,
        };
        let runs = |replicas: Vec<DrainWorkload>| {
            Some(NodeActivity {
                replicas,
                job_chunks: BTreeMap::new(),
            })
        };

        // The first answer: the placement is still there, and the node
        // still runs the replica.
        let first = status(&desired, "n1", 120, runs(vec![replica.clone()])).unwrap();
        assert!(first.blocked.is_empty(), "{first:?}");
        assert_eq!(first.stopping, vec![replica.clone()]);
        assert_eq!(first.stopped.len(), 1);
        assert_eq!(first.phase, DrainPhase::Draining);
        // What `relish drain --force --no-wait -o json` prints.
        let json = serde_json::to_value(&first).unwrap();
        assert_eq!(json["phase"], "draining");
        assert_eq!(json["blocked"], serde_json::json!([]));
        assert_eq!(json["stopping"].as_array().map(Vec::len), Some(1));
        assert_eq!(json["stopping"][0]["ordinal"], 0);
        assert_eq!(json["stopped"][0]["blocker"], "managed_volume");

        // Still placed, whatever the node's report says: not drained.
        let unreported = status(&desired, "n1", 120, runs(Vec::new())).unwrap();
        assert_eq!(unreported.stopping, vec![replica.clone()]);
        assert_eq!(unreported.phase, DrainPhase::Draining);

        // The pass dropped the placement and the node hasn't stopped it.
        desired.scheduling.insert(db.clone(), Vec::new());
        let dropped = status(&desired, "n1", 120, runs(vec![replica.clone()])).unwrap();
        assert_eq!(dropped.stopping, vec![replica]);
        assert_eq!(dropped.phase, DrainPhase::Draining);

        // Gone from the node: drained, and listed as a forced stop.
        let done = status(&desired, "n1", 120, runs(Vec::new())).unwrap();
        assert!(done.stopping.is_empty() && done.blocked.is_empty());
        assert_eq!(done.stopped.len(), 1);
        assert_eq!(done.phase, DrainPhase::Drained, "{done:?}");
    }

    /// The leader's reports with a fresh one from `node` that lists
    /// `default/web` replica 3.
    fn reports_with(node: &NodeId) -> crate::reporting::aggregator::AggregatedState {
        use crate::reporting::types::{
            AppResourceUsage, ReportHealthStatus, ResourceUsage, RunningApp, StateReport,
        };
        let report = StateReport {
            has_buildah: false,
            node_id: node.clone(),
            timestamp: std::time::SystemTime::now(),
            running_apps: vec![RunningApp {
                execution: None,
                app_name: "web".into(),
                namespace: "default".into(),
                instance_id: 3,
                image: "web:1".into(),
                port: None,
                health_status: ReportHealthStatus::Healthy,
                uptime: std::time::Duration::from_secs(1),
                resource_usage: AppResourceUsage::default(),
            }],
            cached_specs: vec![],
            rollouts: Vec::new(),
            resource_usage: ResourceUsage {
                cpu_used_millicores: 0,
                memory_used_mb: 0,
                disk_used_mb: 0,
                gpu_used: 0,
                gpu_total: 0,
                allocated_ports: vec![],
                cpu_total_millicores: 1000,
                memory_total_mb: 1024,
            },
            event_log: vec![],
            job_reservations: Default::default(),
            capacity_refusals: Vec::new(),
        };
        let mut reports = crate::reporting::aggregator::AggregatedState::default();
        reports.reports.insert(node.clone(), report);
        reports.receive_deadlines.insert(
            node.clone(),
            tokio::time::Instant::now() + std::time::Duration::from_secs(60),
        );
        reports
    }

    /// #3098: the drain's API and the OS rollout build a node's activity
    /// from the same two sources with this one function. A chunk count the
    /// leader can't vouch for stays unknown, and so does a stale report;
    /// only a node that has gone is taken to run nothing.
    #[test]
    fn a_nodes_activity_is_unknown_unless_its_report_and_its_chunk_count_are_both_fresh() {
        let node = NodeId::new("n1");
        let reports = reports_with(&node);
        let web = DrainWorkload {
            app: AppId::new("web", "default"),
            ordinal: 3,
        };

        assert_eq!(
            node_activity(
                &reports,
                &node,
                Some(BTreeMap::from([(7, 2)])),
                NodePresence::Present
            ),
            Some(NodeActivity {
                replicas: vec![web],
                job_chunks: BTreeMap::from([(7, 2)]),
            })
        );
        assert_eq!(
            node_activity(&reports, &node, None, NodePresence::Present),
            None,
            "an unknown chunk count is not zero"
        );
        let mut stale = reports.clone();
        stale.stale_nodes.insert(node.clone());
        assert_eq!(
            node_activity(&stale, &node, Some(BTreeMap::new()), NodePresence::Present),
            None
        );
        let unheard = crate::reporting::aggregator::AggregatedState::default();
        assert_eq!(
            node_activity(
                &unheard,
                &node,
                Some(BTreeMap::new()),
                NodePresence::Present
            ),
            None
        );

        // A node that has gone runs nothing, whatever is missing.
        assert_eq!(
            node_activity(&unheard, &node, None, NodePresence::Gone),
            Some(NodeActivity::default())
        );
    }

    /// The review of #3134: the API took "not among the live members" for
    /// "gone", and its live members are the `Alive` ones only. A draining
    /// node that missed one probe (`Suspect`) then had an empty activity,
    /// and its drain read `drained` while it still ran everything. Only a
    /// node gossip confirmed dead or saw leave, or one an operator
    /// retired, has gone.
    #[test]
    fn a_suspect_node_is_not_gone_and_its_drain_is_not_drained() {
        use crate::mustard::state::NodeState;
        let node = NodeId::new("n1");
        let unheard = crate::reporting::aggregator::AggregatedState::default();
        let mut desired = crate::council::types::DesiredState::default();
        draining(&mut desired, "n1", false);
        let status_for = |presence| {
            let activity = node_activity(&unheard, &node, None, presence);
            status(&desired, "n1", 120, activity).unwrap()
        };

        for (gossip, retired) in [
            (Some(NodeState::Suspect), false),
            (Some(NodeState::Alive), false),
            // Unknown to the roster isn't proof it has stopped.
            (None, false),
        ] {
            let presence = NodePresence::of(gossip, retired);
            assert_eq!(presence, NodePresence::Present, "{gossip:?}");
            assert_eq!(node_activity(&unheard, &node, None, presence), None);
            let waiting = status_for(presence);
            assert!(waiting.awaiting_report, "{gossip:?}");
            assert_eq!(waiting.phase, DrainPhase::Draining, "{gossip:?}");
        }

        for (gossip, retired) in [
            (Some(NodeState::Dead), false),
            (Some(NodeState::Left), false),
            // Retired: an operator said it has stopped, whatever gossip
            // last saw, and a retired node isn't in the roster at all.
            (None, true),
            (Some(NodeState::Suspect), true),
        ] {
            let presence = NodePresence::of(gossip, retired);
            assert_eq!(presence, NodePresence::Gone, "{gossip:?} {retired}");
            assert_eq!(
                node_activity(&unheard, &node, None, presence),
                Some(NodeActivity::default())
            );
            assert_eq!(status_for(presence).phase, DrainPhase::Drained);
        }
    }

    /// The integration check of #3134: once a node is drained, its status
    /// stays `drained` while the leader keeps calling it, round after
    /// round, with a call out or not. Before, every call made the node's
    /// chunk count unknown until it answered, and the phase flapped to
    /// `draining`. A requeue in between still makes it wait.
    #[test]
    fn a_drained_node_stays_drained_while_the_leader_keeps_calling_it() {
        use crate::bun::task_array_leader::{HeldSet, LiveChunkCounts};
        use crate::meat::task_array::ChunkId;
        let node = NodeId::new("n1");
        let mut reports = reports_with(&node);
        reports.reports.get_mut(&node).unwrap().running_apps.clear();
        let mut desired = crate::council::types::DesiredState::default();
        draining(&mut desired, "n1", false);
        let phase = |live: &LiveChunkCounts| {
            let activity = node_activity(
                &reports,
                &node,
                live.of(&node).cloned(),
                NodePresence::Present,
            );
            status(&desired, "n1", 120, activity).unwrap().phase
        };
        let nothing = HeldSet::new();
        let held: HeldSet = [(7, ChunkId(0), 1)].into_iter().collect();

        let mut live = LiveChunkCounts::default();
        assert_eq!(phase(&live), DrainPhase::Draining, "not heard from yet");
        // The drain takes its chunk back, and the node stops it.
        live.asked(&node, &held);
        live.answered(&node, BTreeMap::from([(7, 1)]));
        assert_eq!(phase(&live), DrainPhase::Draining);
        // A call that names a chunk leaves the count unknown while it is
        // out, even one naming the same chunk again (the review of #3153).
        live.asked(&node, &held);
        assert_eq!(phase(&live), DrainPhase::Draining);
        live.answered(&node, BTreeMap::from([(7, 1)]));
        live.asked(&node, &nothing);
        assert_eq!(phase(&live), DrainPhase::Draining, "told, not answered");
        live.answered(&node, BTreeMap::new());
        assert_eq!(phase(&live), DrainPhase::Drained);

        // Sync rounds go on, for the runs other nodes still work on.
        for _round in 0..5 {
            live.asked(&node, &nothing);
            assert_eq!(phase(&live), DrainPhase::Drained, "a call is out");
            live.answered(&node, BTreeMap::new());
            assert_eq!(phase(&live), DrainPhase::Drained);
        }
    }

    /// #3098: a requeued chunk leaves the node in the council's state the
    /// moment it's requeued, while the node still runs its tasks. The node
    /// isn't drained until it says it runs no chunk.
    #[test]
    fn a_node_is_drained_only_once_it_has_stopped_the_chunks_the_drain_took_back() {
        let mut desired = crate::council::types::DesiredState::default();
        draining(&mut desired, "n1", false);
        let running = |job_chunks: &[(u64, u64)]| {
            Some(NodeActivity {
                replicas: Vec::new(),
                job_chunks: job_chunks.iter().copied().collect(),
            })
        };

        // The review of #3125 (F2): the status names each run, so an
        // operator can tell which one the node is stuck on.
        let stopping = status(&desired, "n1", 120, running(&[(9, 2), (7, 1)])).unwrap();
        assert!(stopping.jobs.is_empty(), "the council holds none there");
        assert_eq!(
            stopping.job_chunks_running,
            vec![
                RunningChunks {
                    batch_id: 7,
                    job: None,
                    chunks: 1,
                },
                RunningChunks {
                    batch_id: 9,
                    job: None,
                    chunks: 2,
                },
            ]
        );
        assert_eq!(stopping.phase, DrainPhase::Draining);
        let json = serde_json::to_value(&stopping).unwrap();
        assert_eq!(
            json["job_chunks_running"],
            serde_json::json!([
                { "batch_id": 7, "job": null, "chunks": 1 },
                { "batch_id": 9, "job": null, "chunks": 2 },
            ])
        );
        let late = status(&desired, "n1", 160, running(&[(9, 2)])).unwrap();
        assert_eq!(late.phase, DrainPhase::TimedOut);

        // Unknown is not "none": no list, and the status says it waits.
        let unknown = status(&desired, "n1", 120, None).unwrap();
        assert!(unknown.job_chunks_running.is_empty() && unknown.awaiting_report);
        assert_eq!(unknown.phase, DrainPhase::Draining);

        // A run listed with no chunk left doesn't hold the drain.
        let done = status(&desired, "n1", 120, running(&[(9, 0)])).unwrap();
        assert!(done.job_chunks_running.is_empty());
        assert_eq!(done.phase, DrainPhase::Drained, "{done:?}");
        let done = status(&desired, "n1", 120, running(&[])).unwrap();
        assert_eq!(done.phase, DrainPhase::Drained, "{done:?}");
    }

    #[test]
    fn the_record_serialises_with_its_forced_stops() {
        let record = DrainRecord {
            set_by: "alice".into(),
            started_at_unix_secs: 1,
            timeout_secs: 2,
            force: true,
            forced_stops: vec![ForcedStop {
                app: AppId::new("db", "default"),
                ordinal: 0,
                blocker: Blocker::HostPath,
            }],
        };
        let json = serde_json::to_value(&record).unwrap();
        assert_eq!(json["forced_stops"][0]["blocker"], "host_path");
        let back: DrainRecord = serde_json::from_value(json).unwrap();
        assert_eq!(back, record);
    }

    fn leaving() -> impl Strategy<Value = Vec<Leaving>> {
        prop::collection::btree_map(0u32..32, any::<bool>(), 0..8).prop_map(|replicas| {
            replicas
                .into_iter()
                .map(|(ordinal, serving)| Leaving { ordinal, serving })
                .collect()
        })
    }

    proptest! {
        /// #656's property: whatever is serving, whatever the budget and
        /// however few replacements found room, the stops a pass makes
        /// never leave the app with fewer serving replicas than its budget,
        /// unless it already had fewer, and then it loses none.
        #[test]
        fn a_drain_never_takes_an_app_below_its_budget(
            leaving in leaving(),
            serving_staying in 0usize..8,
            floor in 0usize..12,
            must_keep in 0usize..8,
        ) {
            let released = releasable(&leaving, serving_staying, floor, must_keep);
            let serving_before =
                serving_staying + leaving.iter().filter(|l| l.serving).count();
            let serving_after = serving_before
                - leaving
                    .iter()
                    .filter(|l| l.serving && released.contains(&l.ordinal))
                    .count();
            prop_assert!(serving_after >= floor.min(serving_before));
            prop_assert!(leaving.len() - released.len() >= must_keep.min(leaving.len()));
            for ordinal in &released {
                prop_assert!(leaving.iter().any(|l| l.ordinal == *ordinal));
            }
        }

        /// Stopping is never held back without cause: a replica that serves
        /// nothing always stops when the room allows.
        #[test]
        fn a_replica_serving_nothing_is_never_held_by_the_budget(
            leaving in leaving(),
            serving_staying in 0usize..8,
            floor in 0usize..12,
        ) {
            let released = releasable(&leaving, serving_staying, floor, 0);
            for replica in leaving.iter().filter(|l| !l.serving) {
                prop_assert!(released.contains(&replica.ordinal));
            }
        }
    }
}
