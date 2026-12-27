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

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use super::orchestrate::{PassMembers, PassPlan, has_managed_volume, plan_pass};
use crate::config::app::AppSpec;
use crate::config::types::Replicas;
use crate::council::types::DesiredState;
use crate::meat::cluster_state::ClusterStateCache;
use crate::meat::types::{AppId, NodeId, Placement};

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
            Replacement::WaitsForVolume { node } => format!(
                "and its replica there waits for {node} to come back: the only copy of its volume is there"
            ),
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
        if self.council_keeps_quorum == Some(false) && self.replacement != Replacement::NoQuorum {
            sentence.push_str("; the council loses its majority");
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
    /// leaves nothing to replace.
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
        matches!(self, Replacement::Restored { .. } | Replacement::NotNeeded)
    }
}

/// Whether a loss takes an app's only copy of its data with it.
///
/// Standby copies (#2114) add a variant naming the standby and the age of
/// its last complete copy; until then the only copy of a managed volume is
/// the one on its node. Volume archives in the object store aren't read
/// here yet either.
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
            .and_then(|state| state.labels.get(label))
            .cloned()
    };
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
                .filter(|node| node.labels.get(label) == Some(value))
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
        // TODO(#2114): read the app's standby record here, and report the
        // standby and its copy's age instead of the only copy, once standby
        // copies exist.
        let data = match &data_home {
            Some(node) => DataOutcome::OnlyCopy { node: node.clone() },
            None => DataOutcome::NotAtRisk,
        };
        let volume_home = data_home.filter(|_| has_managed_volume(self.spec));
        let council_keeps_quorum = self.council.keeps_quorum_without(&lost);
        let replacement = if self.spec.replicas == Replicas::DaemonSet {
            Replacement::NotNeeded
        } else if let Some(node) = volume_home {
            Replacement::WaitsForVolume { node }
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
