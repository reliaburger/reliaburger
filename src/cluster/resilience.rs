//! The resilience assessment (#631): for every app, what happens if one
//! node dies, or every node of one failure domain.
//!
//! The leader answers it by running its own placement pass
//! ([`plan_pass`]) over a copy of the cluster with the lost nodes taken
//! out, so the answer is the one the scheduler would give: the same
//! filter, the same fit, the same quotas, the same rule that a volume app
//! waits for the node holding its data. Nothing is reserved or committed.
//! Each imagined loss plans on its own copy of the cache, and the council's
//! state is only read.
//!
//! Four things are reported apart, as #631 asks: whether the app keeps
//! serving (its replicas on the nodes that are left), whether the survivors
//! can take replacements for what ran on the lost nodes (capacity, labels,
//! quota), whether its data was only on a lost node (a managed volume), and
//! whether the council keeps a majority. A goal declared under
//! `[app.NAME.placement]` holds when, for every loss it covers, the app
//! keeps serving and is restored.
//!
//! An app with a `[standby]` (#2114) whose home is lost is judged by the
//! leader's own failover rules ([`crate::standby::failover`]): it comes back
//! on its standby after about [`FAILOVER_AFTER`] and a start, losing up to
//! its `max_loss`, when the standby holds a whole copy it may start from,
//! the leader would fail it over by itself, and the council keeps its
//! majority to commit it (#3305). Otherwise it waits for its home, and the
//! outcome names every reason the standby doesn't take over.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use super::orchestrate::{PassMembers, PassPlan, has_managed_volume, plan_pass};
use crate::config::app::AppSpec;
use crate::config::types::Replicas;
use crate::council::types::DesiredState;
use crate::meat::cluster_state::ClusterStateCache;
use crate::meat::types::{AppId, NodeId, Placement};
use crate::moves::writer_lease::FAILOVER_AFTER;
use crate::standby::evidence::short_duration;
use crate::standby::failover;

/// What the leader knows about the cluster, for one assessment.
pub struct ClusterView<'a> {
    /// The scheduler's cache as the real pass starts from it.
    pub cache: &'a ClusterStateCache,
    /// The council's desired state.
    pub desired: &'a DesiredState,
    /// What gossip and the reports say about each member.
    pub members: &'a PassMembers,
    /// Whether every placement needs live internal DNS.
    pub dns_required: bool,
    /// The council's voters, by node name.
    pub voters: &'a BTreeSet<String>,
    /// Members the leader has no fresh evidence from, each with why. Any at
    /// all makes the whole assessment unknown.
    pub stale: Vec<String>,
    /// Whether everyone who asked has stopped waiting. It's checked before
    /// each app, so an answer nobody will read stops early.
    pub abandoned: &'a dyn Fn() -> bool,
    /// Now, in milliseconds since the Unix epoch, on the leader's clock: a
    /// standby copy's age is counted to here, as if the home died now.
    pub now_unix_ms: u64,
    /// What the leader's reports say of each node's fencing, as its
    /// failover loop reads them ([`failover::fencing_map`]).
    pub fencing: &'a failover::FencingMap,
}

/// The answer to "what happens if a node dies?", for every app the
/// council runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assessment {
    /// Why the leader couldn't assess any app, when it couldn't: missing or
    /// stale evidence about a member gives "unknown", never a guess. One
    /// app's own doubt is on that app instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown: Option<String>,
    /// The council's margin, apart from any app.
    pub council: CouncilMargin,
    /// Every app that isn't stopped, by namespace and name.
    pub apps: Vec<AppAssessment>,
}

/// How many voters the council can lose and still commit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilMargin {
    /// The voters, by node name.
    pub voters: Vec<String>,
    /// The voters gossip lists alive.
    pub answering: Vec<String>,
    /// How many voters must answer to commit.
    pub majority: u32,
}

impl CouncilMargin {
    fn new(voters: &BTreeSet<String>, alive: &HashSet<NodeId>) -> Self {
        let answering = voters
            .iter()
            .filter(|voter| alive.contains(&NodeId::new(voter.as_str())))
            .cloned()
            .collect();
        Self {
            voters: voters.iter().cloned().collect(),
            answering,
            majority: u32::try_from(voters.len() / 2 + 1).unwrap_or(u32::MAX),
        }
    }

    /// Whether a majority still answers once `lost` is gone; `None` when
    /// the voters aren't known.
    pub fn keeps_quorum_without(&self, lost: &BTreeSet<NodeId>) -> Option<bool> {
        if self.voters.is_empty() {
            return None;
        }
        let left = self
            .answering
            .iter()
            .filter(|voter| !lost.contains(&NodeId::new(voter.as_str())))
            .count();
        Some(u32::try_from(left).unwrap_or(u32::MAX) >= self.majority)
    }

    /// The answering voters whose loss alone takes the majority away.
    pub fn critical_voters(&self) -> Vec<String> {
        self.answering
            .iter()
            .filter(|voter| {
                let lost = BTreeSet::from([NodeId::new(voter.as_str())]);
                self.keeps_quorum_without(&lost) == Some(false)
            })
            .cloned()
            .collect()
    }
}

/// One app's assessment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppAssessment {
    /// The app.
    pub app: AppId,
    /// How many replicas the council has placed.
    pub placed: u32,
    /// The distinct nodes they're on.
    pub nodes: Vec<String>,
    /// Whether it's a daemon set, which runs one copy per eligible node.
    pub daemon: bool,
    /// Whether it keeps data in a managed volume on the node it runs on.
    pub volume: bool,
    /// Why the leader couldn't assess this app, when it couldn't: a replica
    /// on a node with no fresh report, by name (#3258). Its `losses` are
    /// then empty and each goal is unknown with the same reason; the other
    /// apps are assessed as usual.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown: Option<String>,
    /// Its declared goals and whether each holds today.
    pub goals: Vec<GoalAssessment>,
    /// What each loss it's exposed to does to it: every node it runs on,
    /// and every value of a `spread_across` label.
    pub losses: Vec<LossOutcome>,
}

impl AppAssessment {
    /// Whether it keeps serving whichever one node dies. An app with no
    /// replica placed serves nothing to begin with, so it doesn't, and an
    /// app the leader couldn't assess isn't counted as one that does.
    pub fn keeps_serving_after_any_node(&self) -> bool {
        self.unknown.is_none()
            && self.placed > 0
            && self
                .losses
                .iter()
                .filter(|outcome| matches!(outcome.loss, Loss::Node { .. }))
                .all(|outcome| outcome.serving != Serving::Stops)
    }

    /// Whether whichever one node dies, it keeps serving or its standby
    /// brings it back (#3305), so a stop is only for the failover's
    /// minutes. An app the leader couldn't assess (#3258) has no losses
    /// to judge, so it isn't counted as one that comes back.
    pub fn back_on_its_standby_after_any_node(&self) -> bool {
        self.unknown.is_none()
            && self.placed > 0
            && self
                .losses
                .iter()
                .filter(|outcome| matches!(outcome.loss, Loss::Node { .. }))
                .all(|outcome| {
                    outcome.serving != Serving::Stops
                        || matches!(outcome.replacement, Replacement::FailsOver { .. })
                })
    }
}

/// A failure the assessment imagines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Loss {
    /// One node dies.
    Node {
        /// The node.
        node: String,
    },
    /// Every node with one value of a label dies at once: a zone, a rack,
    /// a power feed.
    Domain {
        /// The label key, such as `zone`.
        label: String,
        /// The value they share.
        value: String,
        /// The nodes with it.
        nodes: Vec<String>,
    },
}

impl Loss {
    fn lost_nodes(&self) -> BTreeSet<NodeId> {
        match self {
            Loss::Node { node } => BTreeSet::from([NodeId::new(node.as_str())]),
            Loss::Domain { nodes, .. } => nodes
                .iter()
                .map(|node| NodeId::new(node.as_str()))
                .collect(),
        }
    }
}

/// `node-1`, or `zone=a (node-1, node-2)`.
impl fmt::Display for Loss {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Loss::Node { node } => write!(f, "{node}"),
            Loss::Domain {
                label,
                value,
                nodes,
            } => write!(f, "{label}={value} ({})", nodes.join(", ")),
        }
    }
}

/// What one loss does to one app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LossOutcome {
    /// The loss.
    pub loss: Loss,
    /// Whether it keeps serving straight away.
    pub serving: Serving,
    /// Whether the survivors can take replacements for what ran there.
    pub replacement: Replacement,
    /// Whether its data was only on a lost node.
    pub data: DataOutcome,
    /// Whether the council keeps a majority; `None` when the voters aren't
    /// known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub council_keeps_quorum: Option<bool>,
}

impl LossOutcome {
    /// Whether the app comes through it: it keeps serving, and the
    /// survivors take every replacement it needs.
    pub fn survives(&self) -> bool {
        self.serving != Serving::Stops && self.replacement.restores()
    }

    /// The outcome in one sentence, as `relish inspect` and `relish wtf`
    /// print it: `if node-1 dies: it keeps serving on 2 replicas, and
    /// node-3 takes a replacement`.
    pub fn describe(&self) -> String {
        let serving = match self.serving {
            Serving::Keeps { replicas: 1 } => "it keeps serving on 1 replica".to_string(),
            Serving::Keeps { replicas } => format!("it keeps serving on {replicas} replicas"),
            Serving::Stops => "it stops serving: every replica is there".to_string(),
        };
        let replacement = match &self.replacement {
            Replacement::Restored { onto } if onto.is_empty() => {
                "and needs no replacement".to_string()
            }
            Replacement::Restored { onto } => format!(
                "and {} {} the replacement{}",
                onto.join(", "),
                if onto.len() == 1 { "takes" } else { "take" },
                if onto.len() == 1 { "" } else { "s" },
            ),
            Replacement::NotNeeded => "and a daemon set needs no replacement".to_string(),
            Replacement::Short { missing, reason } => format!(
                "but no node can take {missing} replacement{}: {reason}",
                if *missing == 1 { "" } else { "s" }
            ),
            Replacement::QuotaBlocked { reason } => {
                format!("but its namespace quota keeps out the replacements: {reason}")
            }
            Replacement::FailsOver {
                onto,
                after_secs,
                max_loss_secs,
            } => {
                let lost = match &self.loss {
                    Loss::Node { node } => node.as_str(),
                    Loss::Domain { .. } => "its home",
                };
                let mut sentence = format!(
                    "and {onto}, its standby, starts it at least about {} later, once gossip \
                     calls {lost} dead and the leader fails it over, losing up to the last {} \
                     of writes",
                    short_duration(*after_secs),
                    short_duration(*max_loss_secs)
                );
                if let DataOutcome::StandbyCopy { copy_age_secs, .. } = &self.data {
                    sentence.push_str(&format!(
                        " (the copy there is {} old now)",
                        short_duration(*copy_age_secs)
                    ));
                }
                sentence
            }
            Replacement::WaitsForVolume {
                node,
                no_failover,
                by_hand,
            } => self.waits_for_volume(node, no_failover, by_hand.as_ref()),
            Replacement::NoQuorum => "but nothing can be rescheduled until the council has a \
                 majority again, and a minute after the leader goes each node routes only to \
                 the replicas on itself"
                .to_string(),
            Replacement::HeldByMove { node } => {
                format!("and a move in flight holds its replica on {node}")
            }
            Replacement::Unknown { reason } => {
                format!("and whether it's replaced is unknown: {reason}")
            }
        };
        let mut sentence = format!("if {} dies: {serving}, {replacement}", self.loss);
        if self.council_keeps_quorum == Some(false)
            && self.replacement != Replacement::NoQuorum
            && !self.waits_without_quorum()
        {
            sentence.push_str("; the council loses its majority");
        }
        sentence
    }

    /// Whether the replacement already names the lost majority, as a
    /// reason a standby doesn't take over.
    fn waits_without_quorum(&self) -> bool {
        matches!(&self.replacement, Replacement::WaitsForVolume { no_failover, .. }
            if no_failover.iter().any(|reason| reason == NO_MAJORITY))
    }

    /// `and its replica there waits for node-1 to come back: ...`, with why
    /// its standby doesn't take over, if it has one, and who can.
    fn waits_for_volume(
        &self,
        node: &str,
        no_failover: &[String],
        by_hand: Option<&HandFailover>,
    ) -> String {
        if no_failover.is_empty() {
            return format!(
                "and its replica there waits for {node} to come back: the only copy of its \
                 volume is there"
            );
        }
        let mut sentence = format!(
            "and its replica there waits for {node} to come back: its standby doesn't take \
             over, as {}",
            no_failover.join("; ")
        );
        if let Some(hand) = by_hand {
            sentence.push_str(&format!(
                "; `{}` starts it on {} by hand",
                hand.command, hand.onto
            ));
            if let DataOutcome::StandbyCopy { copy_age_secs, .. } = &self.data {
                sentence.push_str(&format!(
                    ", from its {} old copy",
                    short_duration(*copy_age_secs)
                ));
            }
        }
        sentence
    }
}

/// Whether an app keeps serving through a loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Serving {
    /// Some of its placed replicas are on nodes that are left. This counts
    /// placements, not health: `relish wtf`'s other checks report replicas
    /// that are placed but failing.
    Keeps {
        /// How many.
        replicas: u32,
    },
    /// Every replica was on a lost node.
    Stops,
}

/// Whether the survivors can restore an app's replica count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Replacement {
    /// The scheduler places a replacement for every lost replica.
    Restored {
        /// The nodes the replacements go to.
        onto: Vec<String>,
    },
    /// A daemon set runs one copy on every eligible node, so losing one
    /// leaves nothing to replace: the app runs one copy fewer until the
    /// node is back, and that's its full count on the nodes left (#3388).
    NotNeeded,
    /// No node can take some of the replacements.
    Short {
        /// How many replicas would stay unplaced.
        missing: u32,
        /// The scheduler's reason.
        reason: String,
    },
    /// The namespace quota keeps the app from placing more.
    QuotaBlocked {
        /// The quota's reason.
        reason: String,
    },
    /// A replica on a lost node keeps its data in a managed volume there,
    /// so it waits for that node, as it does today (#423).
    WaitsForVolume {
        /// The node it waits for.
        node: String,
        /// Why its standby doesn't take over, every reason, when it has a
        /// `[standby]` (#3305). Empty for an app without one.
        no_failover: Vec<String>,
        /// The failover an operator can still run, when the standby holds a
        /// copy to start from and the council isn't known to have lost its
        /// majority.
        by_hand: Option<HandFailover>,
    },
    /// The app has a standby, and the leader fails it over there by itself
    /// once the home has been dead in gossip for `after_secs` (#3305). It
    /// stops meanwhile, and starts on the standby from its last whole copy.
    FailsOver {
        /// The standby it starts on.
        onto: String,
        /// The least the leader waits before it fails over, in seconds:
        /// gossip has to call the home dead first, and the leader fails
        /// over at most [`failover::MAX_FAILOVERS_AT_ONCE`] apps at a time,
        /// so several apps of one node come back one batch after another.
        /// The app's own start comes on top.
        after_secs: u64,
        /// The app's `max_loss`, in seconds: the most recent writes it can
        /// lose.
        max_loss_secs: u64,
    },
    /// The council loses its majority, so the leader can't commit any
    /// placement until enough voters are back.
    NoQuorum,
    /// A move in flight holds a replica on a lost node (#657); only the
    /// move hands it on.
    HeldByMove {
        /// The node.
        node: String,
    },
    /// The pass couldn't say, such as when it was full and left the app
    /// to the next one.
    Unknown {
        /// Why.
        reason: String,
    },
}

impl Replacement {
    /// Whether the app gets its full count back.
    pub fn restores(&self) -> bool {
        matches!(
            self,
            Replacement::Restored { .. } | Replacement::NotNeeded | Replacement::FailsOver { .. }
        )
    }
}

/// A failover onto a standby that only an operator would start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandFailover {
    /// The standby it would start on.
    pub onto: String,
    /// The command that starts it, such as `relish volumes failover db`.
    pub command: String,
}

/// The reason a standby doesn't take over when the loss takes the council's
/// majority too.
const NO_MAJORITY: &str = "the council loses its majority, so nobody can commit the failover";

/// The reason a standby isn't promised when the council's voters aren't
/// known.
const MAJORITY_UNKNOWN: &str =
    "the council's voters aren't known, so whether a failover could be committed is unknown";

/// A council refusal of the failover, as a clause after "its standby
/// doesn't take over, as".
fn refusal_clause(refusal: &failover::FailoverRefusal) -> String {
    match refusal {
        failover::FailoverRefusal::NotPlaced { replica, .. } => {
            format!("the council doesn't place {replica} on a home a failover could start from")
        }
        other => other.to_string(),
    }
}

/// Whether a loss takes an app's only copy of its data with it.
///
/// Volume archives in the object store aren't read here yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DataOutcome {
    /// No managed volume of the app was on a lost node.
    NotAtRisk,
    /// The only copy of a managed volume was on a lost node.
    OnlyCopy {
        /// The node.
        node: String,
    },
    /// A managed volume's node is lost, and the app's standby (#2114) holds
    /// a whole copy a failover may start from, on a node that's left.
    StandbyCopy {
        /// The lost node.
        node: String,
        /// The node that holds the copy.
        standby: String,
        /// How old the copy is now, on the leader's clock, in seconds: what
        /// starting from it would lose, were the node to die now. The
        /// leader itself counts the age to when it last heard from the
        /// home, so a copy near the edge of its window
        /// ([`failover::within_window`]) can be judged either way by the
        /// two.
        copy_age_secs: u64,
    },
}

/// A declared goal and whether it holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalAssessment {
    /// The goal.
    pub goal: Goal,
    /// Whether it holds today.
    pub verdict: Verdict,
    /// What the verdict takes on trust: a replacement needs the app's image,
    /// and where its copies are isn't checked here (`relish wtf`'s
    /// `registry-redundancy` check covers images with too few copies).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caveat: Option<String>,
}

/// A resilience goal from `[app.NAME.placement]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Goal {
    /// `survive_node_loss = true`.
    SurviveNodeLoss,
    /// `spread_across = "LABEL"`.
    SpreadAcross {
        /// The label key.
        label: String,
    },
}

/// `survive_node_loss` or `spread_across = "zone"`, as the config spells it.
impl fmt::Display for Goal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Goal::SurviveNodeLoss => write!(f, "survive_node_loss"),
            Goal::SpreadAcross { label } => write!(f, "spread_across = {label:?}"),
        }
    }
}

/// Whether a goal holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Verdict {
    /// It holds against what the cluster runs today.
    Met,
    /// It doesn't, and why, one sentence per loss it doesn't come through.
    NotMet {
        /// Why not.
        reasons: Vec<String>,
    },
    /// The evidence can't say: a node without the label, or a pass that
    /// couldn't decide.
    Unknown {
        /// Why.
        reason: String,
    },
}

/// Assess every app that isn't stopped. Reads only: the cache is copied
/// for each imagined loss, and nothing is written anywhere.
///
/// A member with stale evidence makes the whole assessment unknown, since
/// every app's replacements depend on what that member can take. A replica
/// on a node gossip has already reaped makes only its own app unknown
/// (#3258). The other apps' answers stand: each imagined loss runs the
/// leader's own pass, which already moves that replica (or, for a volume
/// app, keeps it waiting) as the next real pass would.
pub fn assess(view: &ClusterView<'_>) -> Assessment {
    let council = CouncilMargin::new(view.voters, &view.members.alive);
    if !view.stale.is_empty() {
        return Assessment {
            unknown: Some(format!(
                "the leader has no fresh evidence from every node ({}), so it can't say what \
                 losing one would do",
                view.stale.join("; ")
            )),
            council,
            apps: Vec::new(),
        };
    }
    let mut passes = Passes {
        view,
        plans: BTreeMap::new(),
    };
    let mut app_ids: Vec<&AppId> = view
        .desired
        .apps
        .keys()
        .filter(|app| !view.desired.stopped_apps.contains(*app))
        .collect();
    app_ids.sort();
    let mut apps = Vec::with_capacity(app_ids.len());
    for app in app_ids {
        if (view.abandoned)() {
            return Assessment {
                unknown: Some("nobody is waiting for this assessment any more".to_string()),
                council,
                apps: Vec::new(),
            };
        }
        if let Some(spec) = view.desired.apps.get(app) {
            apps.push(assess_app(&mut passes, &council, app, spec));
        }
    }
    Assessment {
        unknown: None,
        council,
        apps,
    }
}

/// Why `placements` can't be assessed, when some are on nodes that aren't
/// in the scheduler's cache: gossip may have reaped a dead node while the
/// council still places a replica there. A replica nobody can see may or
/// may not serve, so the app is unknown, naming the nodes.
fn placed_off_the_cluster(cache: &ClusterStateCache, placements: &[Placement]) -> Option<String> {
    let nodes: BTreeSet<&str> = placements
        .iter()
        .filter(|p| cache.get_node(&p.node_id).is_none())
        .map(|p| p.node_id.0.as_str())
        .collect();
    if nodes.is_empty() {
        return None;
    }
    let nodes: Vec<&str> = nodes.into_iter().collect();
    Some(if nodes.len() == 1 {
        format!(
            "{} holds a replica but sent no fresh report, so whether it still runs is unknown",
            nodes[0]
        )
    } else {
        format!(
            "{} hold replicas but sent no fresh report, so whether they still run is unknown",
            nodes.join(", ")
        )
    })
}

/// What the leader's scheduling loop hands an assessment: its own copies,
/// so the work runs off the loop.
pub(crate) struct Inputs {
    pub cache: ClusterStateCache,
    pub desired: DesiredState,
    pub members: PassMembers,
    pub dns_required: bool,
    pub voters: BTreeSet<String>,
    pub stale: Vec<String>,
    pub now_unix_ms: u64,
    pub fencing: failover::FencingMap,
}

/// One assessment at a time (#631): everyone who asks while one runs gets
/// its answer, so an agent polling `relish wtf` can't stack them up.
#[derive(Clone, Default)]
pub(crate) struct InFlight(
    std::sync::Arc<tokio::sync::Mutex<Option<Vec<tokio::sync::oneshot::Sender<Assessment>>>>>,
);

impl InFlight {
    /// Wait for the assessment in flight, or start one: `true` when the
    /// caller has to start it.
    pub async fn join(&self, waiter: tokio::sync::oneshot::Sender<Assessment>) -> bool {
        let mut waiting = self.0.lock().await;
        match waiting.as_mut() {
            Some(waiters) => {
                waiters.push(waiter);
                false
            }
            None => {
                *waiting = Some(vec![waiter]);
                true
            }
        }
    }

    /// Whether everyone waiting has given up. Only from a blocking thread.
    pub fn abandoned(&self) -> bool {
        self.0
            .blocking_lock()
            .as_ref()
            .is_none_or(|waiters| waiters.iter().all(|waiter| waiter.is_closed()))
    }

    /// Hand `assessment` to everyone waiting and end the run. Only from a
    /// blocking thread.
    pub fn finish(&self, assessment: Assessment) {
        let waiters = self.0.blocking_lock().take().unwrap_or_default();
        for waiter in waiters {
            let _ = waiter.send(assessment.clone());
        }
    }
}

/// Ends a run when dropped, whatever happened to it.
struct EndsRun(InFlight);

impl Drop for EndsRun {
    fn drop(&mut self) {
        let _ = (self.0).0.blocking_lock().take();
    }
}

/// Answer `waiter`: it joins the assessment in flight, or this starts one
/// on a blocking thread, which stops early once nobody waits.
pub(crate) async fn answer(
    in_flight: &InFlight,
    waiter: tokio::sync::oneshot::Sender<Assessment>,
    inputs: Inputs,
) -> Option<tokio::task::JoinHandle<()>> {
    if !in_flight.join(waiter).await {
        return None;
    }
    let run = in_flight.clone();
    Some(tokio::task::spawn_blocking(move || {
        // Should the assessment panic, the run still ends: its waiters see
        // their question dropped, and the next one starts afresh.
        let _ends = EndsRun(run.clone());
        let abandoned = || run.abandoned();
        let assessment = assess(&ClusterView {
            cache: &inputs.cache,
            desired: &inputs.desired,
            members: &inputs.members,
            dns_required: inputs.dns_required,
            voters: &inputs.voters,
            stale: inputs.stale,
            abandoned: &abandoned,
            now_unix_ms: inputs.now_unix_ms,
            fencing: &inputs.fencing,
        });
        run.finish(assessment);
    }))
}

/// The placement passes planned so far, one per set of lost nodes, so
/// apps that share a node share its pass.
struct Passes<'a> {
    view: &'a ClusterView<'a>,
    plans: BTreeMap<BTreeSet<NodeId>, PassPlan>,
}

impl Passes<'_> {
    fn plan(&mut self, lost: &BTreeSet<NodeId>) -> &PassPlan {
        let view = self.view;
        self.plans
            .entry(lost.clone())
            .or_insert_with(|| plan_without(view, lost))
    }
}

/// The leader's placement pass as it would run once `lost` had gone: gone
/// from gossip, and with no fresh report.
fn plan_without(view: &ClusterView<'_>, lost: &BTreeSet<NodeId>) -> PassPlan {
    let mut cache = view.cache.clone();
    for node in lost {
        cache.remove_node(node);
    }
    let keep = |nodes: &HashSet<NodeId>| -> HashSet<NodeId> {
        nodes
            .iter()
            .filter(|node| !lost.contains(*node))
            .cloned()
            .collect()
    };
    let members = PassMembers {
        alive: keep(&view.members.alive),
        suspect: keep(&view.members.suspect),
        unheard: keep(&view.members.unheard),
        lapsed: keep(&view.members.lapsed),
    };
    let mut quotas = crate::meat::quota::ledger_from_namespaces(&view.desired.namespaces);
    plan_pass(
        &mut cache,
        view.desired,
        &members,
        &mut quotas,
        view.dns_required,
    )
}

fn assess_app(
    passes: &mut Passes<'_>,
    council: &CouncilMargin,
    app: &AppId,
    spec: &AppSpec,
) -> AppAssessment {
    let view = passes.view;
    let placements = view
        .desired
        .scheduling
        .get(app)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let nodes: BTreeSet<String> = placements.iter().map(|p| p.node_id.0.clone()).collect();
    if let Some(reason) = placed_off_the_cluster(view.cache, placements) {
        return unknown_app(app, spec, placements, nodes, reason);
    }
    let exposure = Exposure {
        app,
        spec,
        placements,
        council,
    };
    let mut losses: Vec<LossOutcome> = nodes
        .iter()
        .map(|node| exposure.outcome(passes, Loss::Node { node: node.clone() }))
        .collect();

    let placement = spec.placement.as_ref();
    let mut goals = Vec::new();
    if placement.is_some_and(|p| p.survive_node_loss) {
        goals.push(GoalAssessment {
            goal: Goal::SurviveNodeLoss,
            verdict: verdict(placements, &losses),
            caveat: image_caveat(spec),
        });
    }
    if let Some(label) = placement.and_then(|p| p.spread_across.as_deref()) {
        let (verdict, domain_losses) = spread_verdict(passes, &exposure, &nodes, label);
        losses.extend(domain_losses);
        goals.push(GoalAssessment {
            goal: Goal::SpreadAcross {
                label: label.to_string(),
            },
            verdict,
            caveat: image_caveat(spec),
        });
    }
    AppAssessment {
        app: app.clone(),
        placed: u32::try_from(placements.len()).unwrap_or(u32::MAX),
        nodes: nodes.into_iter().collect(),
        daemon: spec.replicas == Replicas::DaemonSet,
        volume: has_local_volume(spec),
        unknown: None,
        goals,
        losses,
    }
}

/// An app the leader can't assess: no losses, and each declared goal
/// unknown for `reason`.
fn unknown_app(
    app: &AppId,
    spec: &AppSpec,
    placements: &[Placement],
    nodes: BTreeSet<String>,
    reason: String,
) -> AppAssessment {
    let placement = spec.placement.as_ref();
    let mut declared = Vec::new();
    if placement.is_some_and(|p| p.survive_node_loss) {
        declared.push(Goal::SurviveNodeLoss);
    }
    if let Some(label) = placement.and_then(|p| p.spread_across.as_deref()) {
        declared.push(Goal::SpreadAcross {
            label: label.to_string(),
        });
    }
    let goals = declared
        .into_iter()
        .map(|goal| GoalAssessment {
            goal,
            verdict: Verdict::Unknown {
                reason: reason.clone(),
            },
            caveat: None,
        })
        .collect();
    AppAssessment {
        app: app.clone(),
        placed: u32::try_from(placements.len()).unwrap_or(u32::MAX),
        nodes: nodes.into_iter().collect(),
        daemon: spec.replicas == Replicas::DaemonSet,
        volume: has_local_volume(spec),
        unknown: Some(reason),
        goals,
        losses: Vec::new(),
    }
}

/// Whether every outcome in `losses` comes through.
fn verdict<'a>(
    placements: &[Placement],
    losses: impl IntoIterator<Item = &'a LossOutcome>,
) -> Verdict {
    if placements.is_empty() {
        return Verdict::NotMet {
            reasons: vec!["no replica is placed, so it serves nothing now".to_string()],
        };
    }
    // A loss the app definitely doesn't come through settles the goal,
    // whatever another loss can't decide.
    let mut reasons = Vec::new();
    let mut unknown = None;
    for outcome in losses {
        if let Replacement::Unknown { reason } = &outcome.replacement {
            if outcome.serving == Serving::Stops {
                reasons.push(outcome.describe());
            } else if unknown.is_none() {
                unknown = Some(format!("if {} dies: {reason}", outcome.loss));
            }
        } else if !outcome.survives() {
            reasons.push(outcome.describe());
        }
    }
    match (reasons.is_empty(), unknown) {
        (false, _) => Verdict::NotMet { reasons },
        (true, Some(reason)) => Verdict::Unknown { reason },
        (true, None) => Verdict::Met,
    }
}

/// The `spread_across` goal: the replicas' nodes all carry the label, span
/// at least two of its values, and the app comes through losing every node
/// of any one value.
fn spread_verdict(
    passes: &mut Passes<'_>,
    exposure: &Exposure<'_>,
    nodes: &BTreeSet<String>,
    label: &str,
) -> (Verdict, Vec<LossOutcome>) {
    let cache = passes.view.cache;
    let value_of = |node: &str| {
        cache
            .get_node(&NodeId::new(node))
            .and_then(|state| state.labels.heard()?.get(label))
            .cloned()
    };
    let unheard: Vec<&str> = nodes
        .iter()
        .filter(|node| {
            cache
                .get_node(&NodeId::new(node.as_str()))
                .is_some_and(|state| state.labels.heard().is_none())
        })
        .map(String::as_str)
        .collect();
    if !unheard.is_empty() {
        let (has, is) = if unheard.len() == 1 {
            ("hasn't", "it's")
        } else {
            ("haven't", "they're")
        };
        return (
            Verdict::Unknown {
                reason: format!(
                    "{} {has} said yet what labels {} has, so which {label} {is} in is unknown",
                    unheard.join(", "),
                    if unheard.len() == 1 { "it" } else { "each" },
                ),
            },
            Vec::new(),
        );
    }
    let unlabelled: Vec<&str> = nodes
        .iter()
        .filter(|node| value_of(node).is_none())
        .map(String::as_str)
        .collect();
    if !unlabelled.is_empty() {
        return (
            Verdict::Unknown {
                reason: format!(
                    "{} {} no `{label}` label, so which {label} {} in is unknown",
                    unlabelled.join(", "),
                    if unlabelled.len() == 1 { "has" } else { "have" },
                    if unlabelled.len() == 1 {
                        "it's"
                    } else {
                        "they're"
                    },
                ),
            },
            Vec::new(),
        );
    }
    let values: BTreeSet<String> = nodes.iter().filter_map(|node| value_of(node)).collect();
    if values.len() < 2 {
        let reason = match values.first() {
            Some(value) => format!("every replica is in {label}={value}"),
            None => "no replica is placed, so it serves nothing now".to_string(),
        };
        return (
            Verdict::NotMet {
                reasons: vec![reason],
            },
            Vec::new(),
        );
    }
    let losses: Vec<LossOutcome> = values
        .iter()
        .map(|value| {
            let mut members: Vec<String> = cache
                .nodes()
                .filter(|node| {
                    node.labels.heard().and_then(|labels| labels.get(label)) == Some(value)
                })
                .map(|node| node.node_id.0.clone())
                .collect();
            members.sort();
            exposure.outcome(
                passes,
                Loss::Domain {
                    label: label.to_string(),
                    value: value.clone(),
                    nodes: members,
                },
            )
        })
        .collect();
    (verdict(exposure.placements, &losses), losses)
}

/// One app, as each loss is judged against it.
struct Exposure<'a> {
    app: &'a AppId,
    spec: &'a AppSpec,
    placements: &'a [Placement],
    council: &'a CouncilMargin,
}

impl Exposure<'_> {
    fn outcome(&self, passes: &mut Passes<'_>, loss: Loss) -> LossOutcome {
        let lost = loss.lost_nodes();
        // An app with a replica on a reaped node never gets here, so every
        // replica left is on a node with a fresh report.
        let survivors = self
            .placements
            .iter()
            .filter(|p| !lost.contains(&p.node_id))
            .count();
        let serving = if survivors == 0 {
            Serving::Stops
        } else {
            Serving::Keeps {
                replicas: u32::try_from(survivors).unwrap_or(u32::MAX),
            }
        };
        // A daemon set's copy keeps a managed volume on its node too: it
        // doesn't wait for it, but the data there is lost all the same.
        let data_home = self
            .placements
            .iter()
            .find(|p| lost.contains(&p.node_id))
            .filter(|_| has_local_volume(self.spec))
            .map(|p| p.node_id.0.clone());
        let view = passes.view;
        let data = match &data_home {
            Some(node) => match self.standby_copy(view, node, &lost) {
                Some((standby, copy_age_secs)) => DataOutcome::StandbyCopy {
                    node: node.clone(),
                    standby,
                    copy_age_secs,
                },
                None => DataOutcome::OnlyCopy { node: node.clone() },
            },
            None => DataOutcome::NotAtRisk,
        };
        let volume_home = data_home.filter(|_| has_managed_volume(self.spec));
        let council_keeps_quorum = self.council.keeps_quorum_without(&lost);
        let replacement = if self.spec.replicas == Replicas::DaemonSet {
            Replacement::NotNeeded
        } else if let Some(node) = volume_home {
            self.failover(view, node, &lost, council_keeps_quorum)
        } else if council_keeps_quorum == Some(false) {
            Replacement::NoQuorum
        } else {
            let desired = passes.view.desired;
            self.replacement(desired, passes.plan(&lost), &lost)
        };
        LossOutcome {
            loss,
            serving,
            replacement,
            data,
            council_keeps_quorum,
        }
    }

    /// The standby holding a whole copy of the volume on `home` that a
    /// failover may start from, on a node `lost` leaves, and how old that
    /// copy is now in seconds; `None` when there's none.
    fn standby_copy(
        &self,
        view: &ClusterView<'_>,
        home: &str,
        lost: &BTreeSet<NodeId>,
    ) -> Option<(String, u64)> {
        self.spec.standby.as_ref()?;
        let record = view.desired.standbys.get(self.app)?;
        let replica = crate::moves::Replica {
            app: self.app.clone(),
            ordinal: record.ordinal,
        };
        let epoch = view.desired.moves.epoch(&replica);
        let whole = failover::usable_for(view.desired, record, &NodeId::new(home), epoch)?;
        if lost.contains(&whole.node) {
            return None;
        }
        let age_ms = view.now_unix_ms.saturating_sub(whole.cut.taken_at_unix_ms);
        Some((whole.node.0.clone(), age_ms / 1000))
    }

    /// What happens to the replica whose volume is on `home`, a lost node:
    /// it fails over onto its standby when the leader's own rules would do
    /// that by themselves ([`failover::manual`] finds the copy and checks
    /// what the council checks, [`failover::withheld_all`] what the leader
    /// holds back for), the standby is alive, and the council keeps a
    /// majority to commit it. Otherwise it waits for `home`, with every
    /// reason the standby doesn't take over.
    fn failover(
        &self,
        view: &ClusterView<'_>,
        home: String,
        lost: &BTreeSet<NodeId>,
        council_keeps_quorum: Option<bool>,
    ) -> Replacement {
        let waits =
            |no_failover: Vec<String>, by_hand: Option<HandFailover>| Replacement::WaitsForVolume {
                node: home.clone(),
                no_failover,
                by_hand,
            };
        let Some(standby) = &self.spec.standby else {
            return waits(Vec::new(), None);
        };
        let change = match failover::manual(view.desired, self.app, None) {
            Ok(change) => change,
            Err(refusal) => return waits(vec![refusal_clause(&refusal)], None),
        };
        // The standby copies one replica's volume: the failover starts from
        // that replica's home, which must be the node this loss takes.
        if change.from.0 != home {
            return waits(
                vec![format!(
                    "its standby copies the replica on {}, not the one on {home}",
                    change.from
                )],
                None,
            );
        }
        // The leader's own reading, so a standby whose capability report is
        // overdue is named as one, as the failover loop names it.
        let fences = failover::TargetFencing::of(view.fencing, &change.to);
        // As if the home died this moment: the copy's age is counted to
        // now, where the leader counts it to the home's last renewal.
        let reasons = failover::withheld_all(view.desired, &change, view.now_unix_ms, fences);
        // `relish volumes failover` refuses a standby that can't fence or
        // hasn't said, so it isn't offered then (review of #3363).
        let by_hand_possible = reasons.iter().all(failover::Withheld::by_hand_possible);
        let mut no_failover: Vec<String> = reasons.iter().map(ToString::to_string).collect();
        if lost.contains(&change.to) || !view.members.alive.contains(&change.to) {
            no_failover.push(format!("{}, its standby, isn't alive in gossip", change.to));
        }
        match council_keeps_quorum {
            Some(true) => {}
            Some(false) => no_failover.push(NO_MAJORITY.to_string()),
            None => no_failover.push(MAJORITY_UNKNOWN.to_string()),
        }
        let committable = council_keeps_quorum != Some(false);
        if no_failover.is_empty() {
            return Replacement::FailsOver {
                onto: change.to.0,
                after_secs: FAILOVER_AFTER.as_secs(),
                max_loss_secs: standby.max_loss.as_millis() / 1000,
            };
        }
        let by_hand = (committable && by_hand_possible).then(|| HandFailover {
            onto: change.to.0.clone(),
            command: if self.app.namespace == "default" {
                format!("relish volumes failover {}", self.app.name)
            } else {
                format!(
                    "relish volumes failover {} -n {}",
                    self.app.name, self.app.namespace
                )
            },
        });
        waits(no_failover, by_hand)
    }

    /// What the pass without `lost` did about the app.
    fn replacement(
        &self,
        desired: &DesiredState,
        plan: &PassPlan,
        lost: &BTreeSet<NodeId>,
    ) -> Replacement {
        if let Some(reason) = plan.quota_blocked.get(self.app) {
            return Replacement::QuotaBlocked {
                reason: reason.to_string(),
            };
        }
        let decided = plan
            .decisions
            .iter()
            .find(|decision| &decision.app_id == self.app);
        let after = decided.map_or(self.placements, |decision| decision.placements.as_slice());
        if let Some(short) = plan.unschedulable.get(self.app) {
            // What it was short of before the loss isn't the loss's doing,
            // as a forecast leaves it out (#1682).
            let already = desired
                .unschedulable
                .get(self.app)
                .map_or(0, |before| before.wanted.saturating_sub(before.placed));
            let missing = short
                .wanted
                .saturating_sub(short.placed)
                .saturating_sub(already);
            if missing > 0 {
                return Replacement::Short {
                    missing,
                    reason: short.reason.to_string(),
                };
            }
            return Replacement::Restored {
                onto: self.new_nodes(after, lost),
            };
        }
        if let Some(stuck) = after.iter().find(|p| lost.contains(&p.node_id)) {
            let replica = crate::moves::Replica {
                app: self.app.clone(),
                ordinal: stuck.ordinal,
            };
            if desired.moves.holds(&replica) {
                return Replacement::HeldByMove {
                    node: stuck.node_id.0.clone(),
                };
            }
            return Replacement::Unknown {
                reason: if plan.deferred > 0 {
                    "the placement pass was full and left it to the next one".to_string()
                } else {
                    format!("the pass kept its replica on {}", stuck.node_id)
                },
            };
        }
        Replacement::Restored {
            onto: self.new_nodes(after, lost),
        }
    }

    /// The nodes of the placements in `after` that are new, off the lost
    /// nodes.
    fn new_nodes(&self, after: &[Placement], lost: &BTreeSet<NodeId>) -> Vec<String> {
        let before: HashSet<(&NodeId, u32)> = self
            .placements
            .iter()
            .map(|p| (&p.node_id, p.ordinal))
            .collect();
        let onto: BTreeSet<String> = after
            .iter()
            .filter(|p| !lost.contains(&p.node_id) && !before.contains(&(&p.node_id, p.ordinal)))
            .map(|p| p.node_id.0.clone())
            .collect();
        onto.into_iter().collect()
    }
}

/// The caveat every goal of an image app carries: a replacement has to get
/// the image somewhere.
fn image_caveat(spec: &AppSpec) -> Option<String> {
    spec.image.as_ref().map(|image| {
        format!(
            "if the nodes left can still get {image}: image copies aren't checked (`relish wtf`'s \
             registry-redundancy is)"
        )
    })
}

/// Whether an app keeps any managed volume (one with no host `source`) on
/// the node it runs on, daemon sets included.
fn has_local_volume(spec: &AppSpec) -> bool {
    spec.volumes.iter().any(|volume| volume.source.is_none())
}

#[cfg(test)]
mod tests;
