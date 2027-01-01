//! Deploy orchestration types.
//!
//! Data structures for the deploy state machine: phases, steps,
//! events, config, history, and errors. These are persisted in Raft
//! for leader failover.

use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use super::types::{AppId, NodeId};

/// Unique identifier for a deploy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeployId(pub u64);

/// A request to start a deploy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeployRequest {
    /// Which app to deploy.
    pub app_id: AppId,
    /// The new image to deploy.
    pub new_image: String,
    /// The previous image (for rollback).
    pub previous_image: Option<String>,
    /// Deploy configuration.
    pub config: DeployConfig,
    /// Jobs to run before the rolling phase (`run_before`).
    pub pre_deploy_jobs: Vec<String>,
}

/// Deploy configuration parsed from `DeploySpec`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeployConfig {
    /// Rolling (replace a few at a time) or blue-green (stand up the whole
    /// new fleet, then swap); the agent dispatches its redeploy on this.
    pub strategy: DeployStrategy,
    /// Max instances above target during rollout.
    pub max_surge: u32,
    /// Max instances below target during rollout.
    pub max_unavailable: u32,
    /// How long to wait for connections to drain.
    pub drain_timeout: Duration,
    /// How long to wait for health checks after start.
    pub health_timeout: Duration,
    /// Automatically revert on health check failure.
    pub auto_rollback: bool,
    /// Give up on a replacement after this many failed probes in a row;
    /// `None` waits out the health wait, however many fail (#3375).
    pub max_failed_probes: Option<u32>,
}

impl Default for DeployConfig {
    fn default() -> Self {
        Self {
            strategy: DeployStrategy::Rolling,
            max_surge: 1,
            max_unavailable: 0,
            drain_timeout: Duration::from_secs(30),
            health_timeout: Duration::from_secs(60),
            auto_rollback: true,
            max_failed_probes: None,
        }
    }
}

impl DeployConfig {
    /// Parse a `DeploySpec`, refusing a duration that doesn't parse or is
    /// over its cap, and a surge/unavailable pair that can't make progress.
    ///
    /// `"1m30s"` or `"500ms"` used to fall back to the default without a
    /// word, so an operator who asked for a 90-second drain got 30 seconds.
    /// Like `[autoscale]`, a `[deploy]` table is refused rather than clamped.
    pub fn parse(spec: &crate::config::app::DeploySpec) -> Result<Self, String> {
        // The deploy worker adds each to `Instant::now()`, which panics on
        // overflow, so each has a cap (#2378): a day for health, as for
        // `[health] initial_delay`, and an hour for a drain, as for a stop.
        for (field, value, cap) in [
            (
                "drain_timeout",
                &spec.drain_timeout,
                crate::grill::stop::MAX_STOP_DURATION,
            ),
            (
                "health_timeout",
                &spec.health_timeout,
                Duration::from_secs(crate::bun::health::MAX_HEALTH_DELAY_SECS),
            ),
        ] {
            let Some(value) = value else { continue };
            let Some(duration) = parse_duration(value) else {
                return Err(format!(
                    "{field} {value:?} is not a duration: use a whole number of seconds, \
                     minutes or hours, such as \"90s\", \"5m\" or \"1h\""
                ));
            };
            if duration > cap {
                return Err(format!(
                    "{field} {value:?} is too long: it must be at most {}s",
                    cap.as_secs()
                ));
            }
        }
        if spec.max_failed_probes == Some(0) {
            return Err(
                "max_failed_probes must be at least 1: leave it out to wait the whole \
                 health_timeout"
                    .to_string(),
            );
        }
        let config = Self::from_spec(spec);
        config.validate()?;
        Ok(config)
    }

    /// Parse from a `DeploySpec` (from app config). Missing fields use
    /// defaults. Admission runs [`DeployConfig::parse`] first, so a spec
    /// that reaches a node has durations that parse.
    pub fn from_spec(spec: &crate::config::app::DeploySpec) -> Self {
        let mut cfg = Self::default();
        if let Some(strategy) = spec.strategy {
            cfg.strategy = strategy;
        }
        if let Some(v) = spec.max_surge {
            cfg.max_surge = v;
        }
        if let Some(v) = spec.max_unavailable {
            cfg.max_unavailable = v;
        }
        if let Some(ref s) = spec.drain_timeout
            && let Some(d) = parse_duration(s)
        {
            cfg.drain_timeout = d;
        }
        if let Some(ref s) = spec.health_timeout
            && let Some(d) = parse_duration(s)
        {
            cfg.health_timeout = d;
        }
        if let Some(v) = spec.auto_rollback {
            cfg.auto_rollback = v;
        }
        cfg.max_failed_probes = spec.max_failed_probes;
        cfg
    }

    /// The config a node actually rolls an app out with: its own `[deploy]`
    /// table, except that an app with a managed volume, or a host app with a
    /// port, always rolls stop-first.
    ///
    /// A managed volume is one directory per app on the node, shared by
    /// every instance there. A surge-first rollout (or blue-green, which is
    /// one big surge) starts the replacement while the old instance is
    /// still writing, so for a few seconds two processes write the same
    /// files. That's how the V02 soak's writer got a line twice. Retiring
    /// first costs a moment of unavailability; a database that two
    /// processes append to at once costs rather more. Host-path volumes
    /// are left alone: sharing one is the operator's call.
    ///
    /// A host app (`exec` or `script`) with a `port` rolls stop-first too
    /// (#2599). It runs on the node itself and listens on that port there,
    /// and the health probe asks `127.0.0.1` on it, so a replacement
    /// started beside the old instance can't bind the port and exits. A
    /// surge-first redeploy of it rolled back, or worse, had its health
    /// check answered by the old instance.
    pub fn for_app(spec: &crate::config::app::AppSpec) -> Self {
        let mut cfg = spec
            .deploy
            .as_ref()
            .map(Self::from_spec)
            .unwrap_or_default();
        let managed_volume = spec.volumes.iter().any(|volume| volume.source.is_none());
        let host_port = spec.port.is_some() && spec.runs_on_host();
        if managed_volume || host_port {
            cfg.strategy = DeployStrategy::Rolling;
            cfg.max_surge = 0;
            cfg.max_unavailable = cfg.max_unavailable.max(1);
        }
        cfg
    }

    /// How long a deploy waits for one replacement of `spec` to become
    /// ready before it rolls back (#634, decision 5, and the review of
    /// #2958): `[deploy] health_timeout` when the app (or its defaults)
    /// sets one; else a `startup_timeout` the app's check writes, so a
    /// database with a ten-minute start isn't rolled back at one; else a
    /// bounded wait, the default minute or the time the check needs to
    /// first pass (`initial_delay`, `threshold_healthy` intervals and a
    /// timeout) if that's longer. The default 300 s window is for a
    /// running instance's start, not a rollout's: a broken image would hold
    /// each replica's rollback for five minutes. The exception is an app
    /// with a `port` and no `[health]`: its implicit TCP check waits its
    /// whole startup window, 300 s.
    pub fn health_wait(spec: &crate::config::app::AppSpec) -> Duration {
        let written = spec
            .deploy
            .as_ref()
            .and_then(|deploy| deploy.health_timeout.as_deref())
            .and_then(parse_duration);
        if let Some(written) = written {
            return written;
        }
        let default = Self::default().health_timeout;
        let Some(check) = crate::bun::health::HealthCheckConfig::for_app(spec) else {
            return default;
        };
        // The implicit TCP check of an app with a `port` and no `[health]`
        // (#634, decision 6) waits its whole startup window: the app never
        // opted into a check, so one whose port opens after a minute (a
        // JVM, a model server) mustn't be rolled back on every deploy.
        if spec
            .health
            .as_ref()
            .is_none_or(|health| health.startup_timeout.is_some())
        {
            return check.startup_timeout;
        }
        let first_pass = check
            .initial_delay
            .saturating_add(check.interval.saturating_mul(check.threshold_healthy))
            .saturating_add(check.timeout);
        default.max(first_pass)
    }

    /// The longest a rollout of `spec` may take on one node before it
    /// finishes or rolls back: each replacement's [`Self::health_wait`] and
    /// drain, one replica at a time, or all at once for blue-green.
    /// `relish apply --wait` waits at least this long by default.
    pub fn rollout_bound(spec: &crate::config::app::AppSpec) -> Duration {
        let config = Self::for_app(spec);
        let step = Self::health_wait(spec).saturating_add(config.drain_timeout);
        let steps = match config.strategy {
            DeployStrategy::BlueGreen => 1,
            DeployStrategy::Rolling => u32::try_from(spec.replica_ordinals().len())
                .unwrap_or(u32::MAX)
                .max(1),
        };
        step.saturating_mul(steps)
    }

    /// Reject a surge/unavailable pair that can't make progress (M7).
    ///
    /// With `max_surge = 0` a rollout may not exceed the replica target, and
    /// with `max_unavailable = 0` it may not fall below it. Both at once
    /// leaves no room to move: you can't start a new instance and you can't
    /// retire an old one. Validated at apply time so it fails the deploy with
    /// an explanation, rather than wedging a rollout that looks live.
    pub fn validate(&self) -> Result<(), String> {
        if self.max_surge == 0 && self.max_unavailable == 0 {
            return Err(
                "max_surge and max_unavailable are both 0, so a rolling deploy can never \
                 start a replacement or retire an old instance — set at least one to 1"
                    .to_string(),
            );
        }
        Ok(())
    }
}

/// What a rolling replacement should do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollingStep {
    /// Bring up one more new instance.
    StartNew,
    /// Retire one old instance.
    RetireOld,
    /// A replacement is still owed but surge is exhausted by instances that
    /// haven't gone healthy yet. Wait for one of them, don't act.
    Wait,
    /// Every new instance is healthy and every old one is gone.
    Done,
    /// Neither action is permitted by the configured bounds. Only reachable
    /// with `max_surge = 0 && max_unavailable = 0`, which
    /// [`DeployConfig::validate`] rejects — so this exists to fail loudly
    /// rather than spin, not as an expected state.
    Stuck,
}

/// Decide the next step of a rolling replacement (M7).
///
/// The production rolling deploy used to bring up *every* replacement, then
/// retire *every* old instance. That's a valid rollout, and it's the one
/// `max_surge`/`max_unavailable` exist to let you avoid: on a 3-replica app
/// it doubles peak resource use, and the knobs parsed, validated and changed
/// nothing.
///
/// The two bounds are the whole decision:
///
/// - `max_surge` caps how far *above* the target the total may go, so it
///   decides whether another replacement may start.
/// - `max_unavailable` caps how far *below* the target the serving count may
///   fall, so it decides whether an old instance may retire.
///
/// `new_pending` counts instances started but not yet healthy — they consume
/// surge but don't serve. Kept pure so every combination is unit-testable
/// without a runtime.
pub fn plan_rolling_step(
    target: u32,
    new_healthy: u32,
    new_pending: u32,
    old_remaining: u32,
    max_surge: u32,
    max_unavailable: u32,
) -> RollingStep {
    if new_healthy >= target && old_remaining == 0 {
        return RollingStep::Done;
    }

    let serving = new_healthy + old_remaining;
    let total = new_healthy + new_pending + old_remaining;

    // Start a replacement when one is still owed and surge allows it.
    let owed = new_healthy + new_pending < target;
    if owed && total < target.saturating_add(max_surge) {
        return RollingStep::StartNew;
    }

    // Otherwise retire an old instance, provided serving stays within the
    // unavailable budget. `>` not `>=`: retiring drops `serving` by one, and
    // the floor is what we must not go below.
    if old_remaining > 0 && serving > target.saturating_sub(max_unavailable) {
        return RollingStep::RetireOld;
    }

    // A replacement is owed but surge is exhausted. If instances are still
    // coming up, waiting for one is the answer — never `Done`, which would
    // let a caller looping on "not Done" finish with work outstanding.
    if new_pending > 0 {
        return RollingStep::Wait;
    }

    if owed || old_remaining > 0 {
        RollingStep::Stuck
    } else {
        RollingStep::Done
    }
}

/// The identity of an app spec as a rollout sees it: a hex SHA-256 of the
/// spec with its replica count and ordinals set aside.
///
/// The leader holds an app's whole spec and each node runs its share of it,
/// under its own count and ordinals, so those two fields differ between the
/// two views of the same version. Everything else (image, command, env,
/// health check, `[deploy]` table) is the version. A scale change keeps the
/// fingerprint, so it never waits for a rollout. So does a change of
/// `owner` (#1125): a controller claiming an app restarts nothing. So
/// does `provenance` (#1124), the note of which template made the app, and
/// so do the resilience goals in `[placement]` (#631).
pub fn rollout_fingerprint(spec: &crate::config::app::AppSpec) -> String {
    use sha2::Digest;
    let mut version = spec.clone();
    version.replicas = crate::config::Replicas::default();
    version.ordinals = None;
    version.owner = None;
    version.provenance = None;
    // A standby (#2114): a replica of a protected app is started under the
    // writer lease, so having one is part of the version and declaring or
    // removing it rolls each replica once; its window isn't.
    version.standby = crate::standby::StandbySpec::protection_marker(version.standby.as_ref());
    version.clear_resilience_goals();
    // Serialising a spec can't fail: every field is plain data. An empty
    // string would still be a stable (if useless) fingerprint.
    let bytes = serde_json::to_vec(&version).unwrap_or_default();
    hex::encode(sha2::Sha256::digest(bytes))
}

/// [`rollout_fingerprint`] with the restart stamp set aside too (#1682):
/// two specs that differ only in when they were last restarted are the
/// same version. The rollback history and `relish rollback` compare
/// these, so restarts don't push real versions out of the history, and a
/// rollback never picks "the same spec, restarted earlier".
pub fn version_fingerprint(spec: &crate::config::app::AppSpec) -> String {
    let mut version = spec.clone();
    version.restarted_at = None;
    rollout_fingerprint(&version)
}

/// How many distinct fully rolled-out specs the council keeps per app as
/// `relish rollback` targets.
pub const ROLLBACK_TARGETS_PER_APP: usize = 10;

/// One app's rollout record in the council (#692): the specs it can roll
/// back to, the spec whose rollout failed, if any, and the cluster-wide
/// rollout the leader is running (#1776).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AppRollouts {
    /// The last [`ROLLBACK_TARGETS_PER_APP`] distinct specs that finished
    /// rolling out healthy on every node, oldest first. The newest is the
    /// spec the leader keeps handing to nodes a rollout hasn't reached yet.
    pub released: Vec<crate::config::app::AppSpec>,
    /// The spec whose rollout failed on a node. Nodes aren't handed it until
    /// the operator applies a different spec.
    pub failed: Option<RolloutFailure>,
    /// The rollout in flight (#1776): its plan, its budget and every step
    /// the leader has granted. A new leader reads it here, so it carries on
    /// with the same steps rather than granting the budget a second time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<ClusterRollout>,
    /// The last [`ROLLOUT_HISTORY_PER_APP`] rollouts that ended, oldest
    /// first: completed, superseded by a newer spec, or failed. Each is
    /// kept as a summary, not with its steps (#3077): the council clones
    /// this record every tick, and a daemon app's rollout can have a
    /// thousand steps.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<RolloutSummary>,
    /// Moves by one with every [`RolloutAdvance`] applied, so the leader's
    /// next advance is refused if it was planned from an older record.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub generation: u64,
    /// The replicas the leader has let leave their node outside a rollout
    /// (#3098): a drain's moves, and later a cold move's. Each step spends
    /// the same per-app budget as the rollout's own steps
    /// ([`Self::unavailable_in_flight`]), so a drain and a rolling deploy
    /// can't each spend it. A step is removed when it's released; what a
    /// drain did stays in its own record.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relocating: Vec<ReplicaStep>,
}

/// How many replica steps one app's record holds at once. The planner
/// grants no more, and the council refuses an advance that would.
pub const REPLICA_STEPS_KEPT: usize = 256;

/// Who holds a [`ReplicaStep`], and so who releases it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StepHolder {
    /// A drain of the node the replica leaves (#656). The leader's drain
    /// planner releases it, and the council drops it when the drain ends.
    Drain,
    /// A cold move (#657), by its id.
    Move {
        /// The move's id.
        id: u64,
    },
}

/// The leader's leave for one replica to stop on the node it's on (#3098),
/// held in the app's rollout record until its holder releases it. Where a
/// [`NodeStep`] lets a node roll its share to a version, a replica step
/// lets one replica leave a node: a drain grants one before it stops a
/// replica it's moving off.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicaStep {
    /// The replica's ordinal. An app holds at most one step per ordinal.
    pub ordinal: u32,
    /// The node the replica leaves.
    pub from: String,
    /// Who holds the step.
    pub holder: StepHolder,
    /// How many serving replicas the app is short of its count while the
    /// step is held: 1 when the replica stops before its replacement
    /// serves, 0 when the replacement serves first.
    pub unavailable: u32,
    /// How many replicas the app runs above its count for the move. It's
    /// recorded for people reading the record; nothing counts it against
    /// `max_surge`.
    pub surge: u32,
    /// When the leader granted it, in milliseconds since the Unix epoch.
    pub granted_at_unix_ms: u64,
}

/// How many ended rollouts the council keeps per app for `relish history`.
pub const ROLLOUT_HISTORY_PER_APP: usize = 10;

/// How many steps one rollout record keeps. A daemon app on a thousand
/// nodes takes a thousand steps; the record keeps the newest of them, and
/// says how many it dropped.
pub const ROLLOUT_STEPS_KEPT: usize = 256;

/// The cluster-wide budget of one rollout (#1776), from the app's
/// `[deploy]` table as [`DeployConfig::for_app`] reads it: how many
/// instances the whole app may run above its replica count, and how many
/// may be down, at any moment of the rollout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutBudget {
    /// Instances above the app's replica count, across every node.
    pub max_surge: u32,
    /// Instances below the app's replica count, across every node.
    pub max_unavailable: u32,
}

/// Why a rollout started: a new version, or a version the app ran before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RolloutKind {
    /// A version the app hasn't rolled out before.
    Deploy,
    /// A version that rolled out everywhere before: `relish rollback`, or
    /// the old spec applied again. It spends the same budget as a deploy.
    Rollback,
}

/// How a rollout ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RolloutOutcome {
    /// Every node runs the version healthy.
    Completed,
    /// A newer spec of the app replaced it before it finished. Its steps
    /// still in flight moved to the newer rollout.
    Superseded,
    /// A node's rollout of the version failed, and a newer spec replaced it.
    Failed,
}

/// One node's step of a rollout (#1776): the leader let the node roll its
/// share to `fingerprint`, spending `surge` and `unavailable` of the
/// rollout's budget until the step finishes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeStep {
    /// The node the step rolls.
    pub node: String,
    /// [`rollout_fingerprint`] of the version the step rolls the node to.
    /// A step carried over from a superseded rollout keeps its own.
    pub fingerprint: String,
    /// Instances the step may start above the node's share.
    pub surge: u32,
    /// Instances the step may take down below the node's share.
    pub unavailable: u32,
    /// When the leader granted it, in milliseconds since the Unix epoch.
    pub granted_at_unix_ms: u64,
    /// When the leader saw it finish, or `None` while it's in flight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_unix_ms: Option<u64>,
}

impl NodeStep {
    /// Whether the step still spends its budget.
    pub fn in_flight(&self) -> bool {
        self.finished_at_unix_ms.is_none()
    }
}

/// One cluster-wide rollout of an app (#1776): the version it rolls to,
/// its budget, and its steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterRollout {
    /// Counts the app's rollouts from 1.
    pub id: u64,
    /// [`rollout_fingerprint`] of the version it rolls to.
    pub fingerprint: String,
    /// The version's image, for people reading the history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// A new version, or one the app ran before.
    pub kind: RolloutKind,
    /// What the whole rollout may spend at once.
    pub budget: RolloutBudget,
    /// When the leader started it, in milliseconds since the Unix epoch.
    pub started_at_unix_ms: u64,
    /// The steps, in the order the leader granted them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<NodeStep>,
    /// Finished steps dropped to keep the record within
    /// [`ROLLOUT_STEPS_KEPT`].
    #[serde(default, skip_serializing_if = "is_zero")]
    pub steps_dropped: u64,
    /// How it ended, once it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<RolloutOutcome>,
    /// When it ended, in milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_unix_ms: Option<u64>,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl ClusterRollout {
    /// The steps still spending the budget.
    pub fn in_flight(&self) -> impl Iterator<Item = &NodeStep> {
        self.steps.iter().filter(|step| step.in_flight())
    }

    /// The node's step in flight, if it has one.
    pub fn in_flight_on(&self, node: &str) -> Option<&NodeStep> {
        self.in_flight().find(|step| step.node == node)
    }

    /// Whether a new step that spends `surge` fits the budget: the surge in
    /// flight after it stays within `max_surge`, or it runs alone (a
    /// blue-green node that stands up more than the whole budget).
    pub fn surge_fits(&self, surge: u32) -> bool {
        let in_flight: u32 = self.in_flight().map(|step| step.surge).sum();
        in_flight.saturating_add(surge) <= self.budget.max_surge
            || self.in_flight().next().is_none()
    }

    /// Drop the oldest finished steps beyond [`ROLLOUT_STEPS_KEPT`].
    fn trim_steps(&mut self) {
        while self.steps.len() > ROLLOUT_STEPS_KEPT {
            let Some(oldest) = self.steps.iter().position(|step| !step.in_flight()) else {
                return;
            };
            self.steps.remove(oldest);
            self.steps_dropped += 1;
        }
    }
}

/// An ended rollout as the council keeps it (#3077): what it rolled to,
/// how it ended and how many steps it took, without the steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutSummary {
    /// Counts the app's rollouts from 1.
    pub id: u64,
    /// [`rollout_fingerprint`] of the version it rolled to.
    pub fingerprint: String,
    /// The version's image, for people reading the history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// A new version, or one the app ran before.
    pub kind: RolloutKind,
    /// What the rollout could spend at once.
    pub budget: RolloutBudget,
    /// When the leader started it, in milliseconds since the Unix epoch.
    pub started_at_unix_ms: u64,
    /// When it ended, in milliseconds since the Unix epoch.
    pub finished_at_unix_ms: u64,
    /// How it ended.
    pub outcome: RolloutOutcome,
    /// How many steps it granted, those it handed on to a superseding
    /// rollout included.
    pub steps: u64,
    /// How many distinct nodes it granted a step.
    pub nodes: u32,
}

impl RolloutSummary {
    /// The summary of `rollout`, which ended `outcome` at `at`.
    pub fn of(rollout: &ClusterRollout, outcome: RolloutOutcome, at: u64) -> Self {
        let nodes: std::collections::BTreeSet<&str> = rollout
            .steps
            .iter()
            .map(|step| step.node.as_str())
            .collect();
        Self {
            id: rollout.id,
            fingerprint: rollout.fingerprint.clone(),
            image: rollout.image.clone(),
            kind: rollout.kind,
            budget: rollout.budget,
            started_at_unix_ms: rollout.started_at_unix_ms,
            finished_at_unix_ms: at,
            outcome,
            steps: rollout.steps_dropped + rollout.steps.len() as u64,
            nodes: u32::try_from(nodes.len()).unwrap_or(u32::MAX),
        }
    }
}

/// One app's change to its rollout record, as the leader plans it each
/// tick and commits it (`RaftRequest::RolloutsAdvanced`, #1776).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutAdvance {
    /// The app.
    pub app_id: AppId,
    /// The record's [`AppRollouts::generation`] the leader planned from.
    pub generation: u64,
    /// The leader's clock when it planned, in milliseconds since the Unix
    /// epoch. Every time the advance writes comes from here, so every
    /// replica writes the same.
    pub at_unix_ms: u64,
    /// A new rollout, superseding the one in flight. Its steps are the
    /// superseded rollout's steps still in flight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<ClusterRollout>,
    /// Nodes whose step in flight has finished.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub finish: Vec<String>,
    /// New steps.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grant: Vec<NodeStep>,
    /// Every node runs the version healthy: the rollout ends `Completed`.
    #[serde(default)]
    pub complete: bool,
    /// New replica steps (#3098). They need no rollout in flight.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relocate: Vec<ReplicaStep>,
    /// Ordinals whose replica step is released. Applied before `relocate`,
    /// so one advance can release a step and grant the next.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relocated: Vec<u32>,
}

impl RolloutAdvance {
    /// An advance of `app_id`'s record at `generation` that changes
    /// nothing yet.
    pub fn new(app_id: AppId, generation: u64, at_unix_ms: u64) -> Self {
        Self {
            app_id,
            generation,
            at_unix_ms,
            start: None,
            finish: Vec::new(),
            grant: Vec::new(),
            complete: false,
            relocate: Vec::new(),
            relocated: Vec::new(),
        }
    }

    /// Whether the advance changes nothing.
    pub fn is_empty(&self) -> bool {
        !self.changes_rollout() && self.relocate.is_empty() && self.relocated.is_empty()
    }

    /// Whether the advance changes the rollout in flight, and so needs one:
    /// an advance of replica steps alone doesn't.
    pub fn changes_rollout(&self) -> bool {
        self.start.is_some() || !self.finish.is_empty() || !self.grant.is_empty() || self.complete
    }
}

/// Why the council refused a [`RolloutAdvance`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RolloutAdvanceError {
    #[error(
        "rollout record moved on since the leader planned (generation {expected}, now {current})"
    )]
    Stale { expected: u64, current: u64 },
    #[error("the rollout is not of the app's current spec")]
    NotCurrent,
    #[error("no rollout is in flight")]
    NoRollout,
    #[error("node {node} already has a step in flight")]
    StepInFlight { node: String },
    #[error("the steps in flight would spend more surge than the budget allows")]
    OverBudget,
    #[error("replica {ordinal} already has a step")]
    ReplicaStepHeld { ordinal: u32 },
    #[error("the record holds {REPLICA_STEPS_KEPT} replica steps")]
    TooManyReplicaSteps,
}

impl AppRollouts {
    /// Apply the leader's advance, all or nothing. `current` is
    /// [`rollout_fingerprint`] of the app's current spec.
    pub fn advance(
        &mut self,
        advance: &RolloutAdvance,
        current: &str,
    ) -> Result<(), RolloutAdvanceError> {
        if advance.generation != self.generation {
            return Err(RolloutAdvanceError::Stale {
                expected: advance.generation,
                current: self.generation,
            });
        }
        let mut next = self.clone();
        let at = advance.at_unix_ms;
        if let Some(start) = &advance.start {
            if let Some(ended) = next.active.take() {
                let outcome = if next.failed_for(&ended.fingerprint).is_some() {
                    RolloutOutcome::Failed
                } else {
                    RolloutOutcome::Superseded
                };
                next.end(RolloutSummary::of(&ended, outcome, at));
            }
            next.active = Some(start.clone());
        }
        // Replica steps need no rollout in flight (#3098): a drain usually
        // runs with none. An advance that carries only those skips the
        // rollout's own checks.
        if advance.changes_rollout() {
            next.advance_rollout(advance, current)?;
        }
        next.relocating
            .retain(|step| !advance.relocated.contains(&step.ordinal));
        for step in &advance.relocate {
            if next.replica_step(step.ordinal).is_some() {
                return Err(RolloutAdvanceError::ReplicaStepHeld {
                    ordinal: step.ordinal,
                });
            }
            if next.relocating.len() >= REPLICA_STEPS_KEPT {
                return Err(RolloutAdvanceError::TooManyReplicaSteps);
            }
            next.relocating.push(step.clone());
        }
        next.generation += 1;
        *self = next;
        Ok(())
    }

    /// The part of [`Self::advance`] that changes the rollout in flight:
    /// finish steps, grant steps, complete.
    fn advance_rollout(
        &mut self,
        advance: &RolloutAdvance,
        current: &str,
    ) -> Result<(), RolloutAdvanceError> {
        let at = advance.at_unix_ms;
        let Some(active) = self.active.as_mut() else {
            return Err(RolloutAdvanceError::NoRollout);
        };
        if active.fingerprint != current {
            return Err(RolloutAdvanceError::NotCurrent);
        }
        for node in &advance.finish {
            for step in active.steps.iter_mut() {
                if step.node == *node && step.in_flight() {
                    step.finished_at_unix_ms = Some(at);
                }
            }
        }
        // Only new steps are checked against the budget, one at a time, by
        // the planner's own rule. What steps carried over from a superseded
        // rollout spend never blocks a start, a finish or a completion
        // (the review of #1776, finding 2).
        for step in &advance.grant {
            if active.in_flight_on(&step.node).is_some() {
                return Err(RolloutAdvanceError::StepInFlight {
                    node: step.node.clone(),
                });
            }
            if !active.surge_fits(step.surge) {
                return Err(RolloutAdvanceError::OverBudget);
            }
            let mut step = step.clone();
            step.finished_at_unix_ms = None;
            active.steps.push(step);
        }
        active.trim_steps();
        if advance.complete
            && let Some(ended) = self.active.take()
        {
            self.end(RolloutSummary::of(&ended, RolloutOutcome::Completed, at));
        }
        Ok(())
    }

    /// The replica step held for `ordinal`, if any.
    pub fn replica_step(&self, ordinal: u32) -> Option<&ReplicaStep> {
        self.relocating.iter().find(|step| step.ordinal == ordinal)
    }

    /// What the rollout's steps in flight spend of `max_unavailable`.
    pub fn roll_unavailable_in_flight(&self) -> u32 {
        self.active
            .iter()
            .flat_map(|active| active.in_flight())
            .fold(0, |sum, step| sum.saturating_add(step.unavailable))
    }

    /// What the app's steps spend of `max_unavailable`, whoever holds
    /// them: the rollout's steps in flight and every replica step. It's
    /// the one sum a rollout, a drain and a move each plan against.
    pub fn unavailable_in_flight(&self) -> u32 {
        self.relocating
            .iter()
            .fold(self.roll_unavailable_in_flight(), |sum, step| {
                sum.saturating_add(step.unavailable)
            })
    }

    /// Hold a cold move's step (#657): the move's replica is down from its
    /// stop until its target starts it. One step per ordinal: a step
    /// already held for it is left as it is. The council has already
    /// admitted the move against the budget. Answers whether it was added.
    pub fn hold_move(&mut self, step: ReplicaStep) -> bool {
        if self.replica_step(step.ordinal).is_some() {
            return false;
        }
        self.relocating.push(step);
        self.generation += 1;
        true
    }

    /// Release move `id`'s step, once the move has ended. Answers whether
    /// it held one.
    pub fn release_move(&mut self, id: u64) -> bool {
        let before = self.relocating.len();
        self.relocating
            .retain(|step| step.holder != StepHolder::Move { id });
        let released = self.relocating.len() != before;
        if released {
            self.generation += 1;
        }
        released
    }

    /// Drop the steps of drains that have ended: every drain-held step
    /// whose node `still_draining` no longer answers for. Answers whether
    /// any was dropped. The record's generation then moves, so an advance
    /// the leader planned while the drain ran is refused as stale.
    pub fn drop_ended_drains(&mut self, still_draining: impl Fn(&str) -> bool) -> bool {
        let before = self.relocating.len();
        self.relocating
            .retain(|step| step.holder != StepHolder::Drain || still_draining(&step.from));
        let dropped = self.relocating.len() != before;
        if dropped {
            self.generation += 1;
        }
        dropped
    }

    /// Keep an ended rollout in the history, dropping the oldest.
    fn end(&mut self, ended: RolloutSummary) {
        self.history.push(ended);
        let excess = self.history.len().saturating_sub(ROLLOUT_HISTORY_PER_APP);
        self.history.drain(..excess);
    }

    /// The id the app's next rollout takes.
    pub fn next_rollout_id(&self) -> u64 {
        let last = self
            .active
            .iter()
            .map(|rollout| rollout.id)
            .chain(self.history.iter().map(|ended| ended.id))
            .max()
            .unwrap_or(0);
        last + 1
    }
}

impl AppRollouts {
    /// The newest fully rolled-out spec, if any.
    pub fn last_released(&self) -> Option<&crate::config::app::AppSpec> {
        self.released.last()
    }

    /// Record `spec` as fully rolled out: it becomes the newest target, and
    /// an older entry of the same version moves up rather than repeating.
    /// A restart is the same version ([`version_fingerprint`]), so it
    /// replaces its entry rather than taking a second one.
    pub fn release(&mut self, spec: &crate::config::app::AppSpec) {
        let fingerprint = version_fingerprint(spec);
        self.released
            .retain(|released| version_fingerprint(released) != fingerprint);
        self.released.push(spec.clone());
        let excess = self.released.len().saturating_sub(ROLLBACK_TARGETS_PER_APP);
        self.released.drain(..excess);
    }

    /// Whether the rollout of the spec with this fingerprint failed.
    pub fn failed_for(&self, fingerprint: &str) -> Option<&RolloutFailure> {
        self.failed
            .as_ref()
            .filter(|failure| failure.fingerprint == fingerprint)
    }
}

/// A rollout a node aborted, as the leader commits it (`RolloutFailed`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutFailure {
    /// [`rollout_fingerprint`] of the spec that failed.
    pub fingerprint: String,
    /// The node whose rollout failed.
    pub node: String,
    /// What the node said went wrong.
    pub reason: String,
    /// When the leader committed it, in milliseconds since the Unix epoch.
    pub at_unix_ms: u64,
}

/// Deploy strategy, from `[app.NAME.deploy] strategy` (`"rolling"` or `"blue-green"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DeployStrategy {
    Rolling,
    BlueGreen,
}

// ---------------------------------------------------------------------------
// Deploy phase state machine
// ---------------------------------------------------------------------------

/// The current phase of a deploy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeployPhase {
    /// Waiting to start.
    Pending,
    /// Running pre-deploy jobs (`run_before`).
    RunningPreDeps,
    /// Rolling out new instances one at a time.
    Rolling,
    /// Blue-green: starting all green instances.
    StartingGreen,
    /// Blue-green: health checking all green instances.
    HealthCheckingGreen,
    /// Blue-green: performing atomic routing swap.
    RoutingSwitching,
    /// Stopped due to failure (auto_rollback=false).
    Halted,
    /// Actively reverting upgraded instances.
    Reverting,
    /// Successfully reverted all instances.
    RolledBack,
    /// All instances upgraded successfully.
    Completed,
    /// Pre-deploy dependency failed.
    Failed,
    /// Manually cancelled.
    Cancelled,
}

impl DeployPhase {
    /// Whether this phase is terminal (no further transitions possible).
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            DeployPhase::Halted
                | DeployPhase::RolledBack
                | DeployPhase::Completed
                | DeployPhase::Failed
                | DeployPhase::Cancelled
        )
    }
}

/// Events that drive deploy phase transitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeployEvent {
    /// Start the deploy (rolling strategy).
    Start,
    /// All pre-deploy jobs completed successfully.
    PreDepsComplete,
    /// A pre-deploy job failed.
    PreDepsFailed,
    /// A rollout step completed successfully.
    StepCompleted(usize),
    /// A rollout step failed (e.g. health check timeout).
    StepFailed(usize),
    /// All rollout steps completed.
    AllStepsComplete,
    /// Rollback completed successfully.
    RollbackComplete,
    /// Rollback itself failed.
    RollbackFailed,
    /// Deploy was cancelled.
    Cancel,
    /// Blue-green: begin starting green instances.
    GreenStarting,
    /// Blue-green: all green instances started successfully.
    GreenAllStarted,
    /// Blue-green: all green instances passed health checks.
    GreenAllHealthy,
    /// Blue-green: a green instance failed (health or start).
    GreenHealthFailed,
}

// ---------------------------------------------------------------------------
// Rollout steps
// ---------------------------------------------------------------------------

/// A single step in a rolling deploy (one instance replacement).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RolloutStep {
    /// Which node this step targets.
    pub node_id: NodeId,
    /// The old instance being replaced.
    pub old_instance: Option<String>,
    /// The new instance being created.
    pub new_instance: Option<String>,
    /// Current phase of this step.
    pub phase: StepPhase,
}

/// Phase of a single rollout step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StepPhase {
    /// Not started yet.
    Pending,
    /// New instance is being started.
    Starting,
    /// Waiting for health check to pass.
    HealthChecking,
    /// Updating routing (add new, remove old).
    RoutingUpdate,
    /// Draining connections from old instance.
    Draining,
    /// Step completed: old instance stopped, new is live.
    Completed,
    /// Step failed (health check timeout, start error, etc.).
    Failed,
}

impl StepPhase {
    /// Whether this step is terminal.
    pub fn is_terminal(&self) -> bool {
        matches!(self, StepPhase::Completed | StepPhase::Failed)
    }
}

// ---------------------------------------------------------------------------
// Deploy state (the full mutable deploy)
// ---------------------------------------------------------------------------

/// The full state of a deploy operation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeployState {
    /// Unique deploy identifier.
    pub id: DeployId,
    /// The deploy request that started this.
    pub request: DeployRequest,
    /// Current phase.
    pub phase: DeployPhase,
    /// Rollout steps (one per instance being replaced).
    pub steps: Vec<RolloutStep>,
    /// When the deploy was created.
    pub created_at: SystemTime,
    /// When the deploy entered its current phase.
    pub phase_changed_at: SystemTime,
    /// Index of the current step being executed.
    pub current_step: usize,
}

/// Errors from deploy operations.
#[derive(Debug, thiserror::Error)]
pub enum DeployError {
    #[error("invalid transition: {from:?} cannot handle {event:?}")]
    InvalidTransition {
        from: DeployPhase,
        event: DeployEvent,
    },
    #[error("deploy already active for {0}")]
    AlreadyActive(AppId),
    #[error("health check timed out for instance {0}")]
    HealthTimeout(String),
    #[error("instance start failed: {0}")]
    StartFailed(String),
    #[error("routing update failed: {0}")]
    RoutingFailed(String),
    #[error("drain failed: {0}")]
    DrainFailed(String),
    #[error("dependency job failed: {0}")]
    DependencyFailed(String),
    #[error("deploy cancelled")]
    Cancelled,
}

impl DeployState {
    /// Create a new deploy in the Pending phase.
    pub fn new(id: DeployId, request: DeployRequest) -> Self {
        let now = SystemTime::now();
        Self {
            id,
            request,
            phase: DeployPhase::Pending,
            steps: Vec::new(),
            created_at: now,
            phase_changed_at: now,
            current_step: 0,
        }
    }

    /// Transition the deploy phase based on an event.
    pub fn transition(&mut self, event: DeployEvent) -> Result<(), DeployError> {
        let new_phase = match (&self.phase, &event) {
            // Pending → start (rolling)
            (DeployPhase::Pending, DeployEvent::Start) => {
                if self.request.pre_deploy_jobs.is_empty() {
                    DeployPhase::Rolling
                } else {
                    DeployPhase::RunningPreDeps
                }
            }
            // Pending → blue-green start
            (DeployPhase::Pending, DeployEvent::GreenStarting) => DeployPhase::StartingGreen,
            (DeployPhase::Pending, DeployEvent::Cancel) => DeployPhase::Cancelled,

            // RunningPreDeps → deps done or failed
            (DeployPhase::RunningPreDeps, DeployEvent::PreDepsComplete) => DeployPhase::Rolling,
            (DeployPhase::RunningPreDeps, DeployEvent::PreDepsFailed) => DeployPhase::Failed,
            (DeployPhase::RunningPreDeps, DeployEvent::Cancel) => DeployPhase::Cancelled,

            // Rolling → step events
            (DeployPhase::Rolling, DeployEvent::StepCompleted(_)) => DeployPhase::Rolling,
            (DeployPhase::Rolling, DeployEvent::AllStepsComplete) => DeployPhase::Completed,
            (DeployPhase::Rolling, DeployEvent::StepFailed(_)) => {
                if self.request.config.auto_rollback {
                    DeployPhase::Reverting
                } else {
                    DeployPhase::Halted
                }
            }
            (DeployPhase::Rolling, DeployEvent::Cancel) => DeployPhase::Cancelled,

            // Blue-green: StartingGreen → health check or failure
            (DeployPhase::StartingGreen, DeployEvent::GreenAllStarted) => {
                DeployPhase::HealthCheckingGreen
            }
            (DeployPhase::StartingGreen, DeployEvent::GreenHealthFailed) => {
                if self.request.config.auto_rollback {
                    DeployPhase::Reverting
                } else {
                    DeployPhase::Halted
                }
            }
            (DeployPhase::StartingGreen, DeployEvent::Cancel) => DeployPhase::Cancelled,

            // Blue-green: HealthCheckingGreen → routing swap or failure
            (DeployPhase::HealthCheckingGreen, DeployEvent::GreenAllHealthy) => {
                DeployPhase::RoutingSwitching
            }
            (DeployPhase::HealthCheckingGreen, DeployEvent::GreenHealthFailed) => {
                if self.request.config.auto_rollback {
                    DeployPhase::Reverting
                } else {
                    DeployPhase::Halted
                }
            }
            (DeployPhase::HealthCheckingGreen, DeployEvent::Cancel) => DeployPhase::Cancelled,

            // Blue-green: RoutingSwitching → completed
            (DeployPhase::RoutingSwitching, DeployEvent::AllStepsComplete) => {
                DeployPhase::Completed
            }
            (DeployPhase::RoutingSwitching, DeployEvent::Cancel) => DeployPhase::Cancelled,

            // Reverting → done
            (DeployPhase::Reverting, DeployEvent::RollbackComplete) => DeployPhase::RolledBack,
            (DeployPhase::Reverting, DeployEvent::RollbackFailed) => DeployPhase::Failed,

            // Invalid transitions
            _ => {
                return Err(DeployError::InvalidTransition {
                    from: self.phase,
                    event,
                });
            }
        };

        self.phase = new_phase;
        self.phase_changed_at = SystemTime::now();
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Deploy result and history
// ---------------------------------------------------------------------------

/// Terminal outcome of a deploy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeployResult {
    Completed,
    RolledBack,
    Halted,
    Failed,
    Cancelled,
}

/// A summary entry for deploy history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeployHistoryEntry {
    pub id: DeployId,
    pub app_id: AppId,
    pub image: String,
    pub result: DeployResult,
    pub created_at: SystemTime,
    pub completed_at: SystemTime,
    pub steps_completed: usize,
    pub steps_total: usize,
    /// The full app spec deployed, so `relish rollback` can re-apply a
    /// previous version. `None` for entries from paths that don't carry
    /// the spec (e.g. `from_state`, and pre-X3 history).
    #[serde(default)]
    pub spec: Option<Box<crate::config::app::AppSpec>>,
}

impl DeployHistoryEntry {
    /// Create a history entry from a completed deploy state.
    pub fn from_state(state: &DeployState) -> Self {
        let result = match state.phase {
            DeployPhase::Completed => DeployResult::Completed,
            DeployPhase::RolledBack => DeployResult::RolledBack,
            DeployPhase::Halted => DeployResult::Halted,
            DeployPhase::Failed => DeployResult::Failed,
            DeployPhase::Cancelled => DeployResult::Cancelled,
            _ => DeployResult::Failed, // shouldn't happen for terminal states
        };
        let completed = state
            .steps
            .iter()
            .filter(|s| s.phase == StepPhase::Completed)
            .count();
        Self {
            id: state.id,
            app_id: state.request.app_id.clone(),
            image: state.request.new_image.clone(),
            result,
            created_at: state.created_at,
            completed_at: state.phase_changed_at,
            steps_completed: completed,
            steps_total: state.steps.len(),
            spec: None,
        }
    }

    /// The entry for a node's deploy of `spec` that began at `started_at`
    /// and has just ended with `result`.
    ///
    /// `completed_at` is now, so `completed_at - created_at` is how long
    /// the deploy took: what `relish history` and the soak's app start
    /// read (#1640). The id is the completion time in seconds.
    pub fn finished(
        app_id: AppId,
        spec: &crate::config::app::AppSpec,
        result: DeployResult,
        started_at: SystemTime,
        steps_completed: usize,
        steps_total: usize,
    ) -> Self {
        let completed_at = SystemTime::now();
        Self {
            id: DeployId(
                completed_at
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
            ),
            app_id,
            image: spec.image.clone().unwrap_or_default(),
            result,
            created_at: started_at,
            completed_at,
            steps_completed,
            steps_total,
            spec: Some(Box::new(spec.clone())),
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Parse a duration string like "30s", "5m", "1h". `None` when it doesn't
/// parse, or when it is more seconds than a `u64` holds.
pub fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    if let Some(secs) = s.strip_suffix('s') {
        secs.parse::<u64>().ok().map(Duration::from_secs)
    } else if let Some(mins) = s.strip_suffix('m') {
        // `checked_mul` is `None` on overflow, where `*` panics in a debug
        // build and wraps in a release one (#2480).
        mins.parse::<u64>()
            .ok()
            .and_then(|m| m.checked_mul(60))
            .map(Duration::from_secs)
    } else if let Some(hours) = s.strip_suffix('h') {
        hours
            .parse::<u64>()
            .ok()
            .and_then(|h| h.checked_mul(3600))
            .map(Duration::from_secs)
    } else {
        s.parse::<u64>().ok().map(Duration::from_secs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_request() -> DeployRequest {
        DeployRequest {
            app_id: AppId::new("web", "default"),
            new_image: "myapp:v2".to_string(),
            previous_image: Some("myapp:v1".to_string()),
            config: DeployConfig::default(),
            pre_deploy_jobs: Vec::new(),
        }
    }

    fn test_request_with_deps() -> DeployRequest {
        DeployRequest {
            app_id: AppId::new("web", "default"),
            new_image: "myapp:v2".to_string(),
            previous_image: Some("myapp:v1".to_string()),
            config: DeployConfig::default(),
            pre_deploy_jobs: vec!["migrate".to_string()],
        }
    }

    fn test_state() -> DeployState {
        DeployState::new(DeployId(1), test_request())
    }

    // -- Phase transitions (happy path) ---

    #[test]
    fn pending_start_goes_to_rolling_without_deps() {
        let mut s = test_state();
        s.transition(DeployEvent::Start).unwrap();
        assert_eq!(s.phase, DeployPhase::Rolling);
    }

    #[test]
    fn pending_start_goes_to_pre_deps_with_deps() {
        let mut s = DeployState::new(DeployId(1), test_request_with_deps());
        s.transition(DeployEvent::Start).unwrap();
        assert_eq!(s.phase, DeployPhase::RunningPreDeps);
    }

    #[test]
    fn pre_deps_complete_goes_to_rolling() {
        let mut s = DeployState::new(DeployId(1), test_request_with_deps());
        s.transition(DeployEvent::Start).unwrap();
        s.transition(DeployEvent::PreDepsComplete).unwrap();
        assert_eq!(s.phase, DeployPhase::Rolling);
    }

    #[test]
    fn rolling_step_complete_stays_rolling() {
        let mut s = test_state();
        s.transition(DeployEvent::Start).unwrap();
        s.transition(DeployEvent::StepCompleted(0)).unwrap();
        assert_eq!(s.phase, DeployPhase::Rolling);
    }

    #[test]
    fn rolling_all_steps_complete_goes_to_completed() {
        let mut s = test_state();
        s.transition(DeployEvent::Start).unwrap();
        s.transition(DeployEvent::AllStepsComplete).unwrap();
        assert_eq!(s.phase, DeployPhase::Completed);
    }

    // -- Failure paths ---

    #[test]
    fn pre_deps_failed_goes_to_failed() {
        let mut s = DeployState::new(DeployId(1), test_request_with_deps());
        s.transition(DeployEvent::Start).unwrap();
        s.transition(DeployEvent::PreDepsFailed).unwrap();
        assert_eq!(s.phase, DeployPhase::Failed);
    }

    #[test]
    fn step_failed_with_auto_rollback_goes_to_reverting() {
        let mut s = test_state();
        s.transition(DeployEvent::Start).unwrap();
        s.transition(DeployEvent::StepFailed(1)).unwrap();
        assert_eq!(s.phase, DeployPhase::Reverting);
    }

    #[test]
    fn step_failed_without_auto_rollback_goes_to_halted() {
        let mut req = test_request();
        req.config.auto_rollback = false;
        let mut s = DeployState::new(DeployId(1), req);
        s.transition(DeployEvent::Start).unwrap();
        s.transition(DeployEvent::StepFailed(1)).unwrap();
        assert_eq!(s.phase, DeployPhase::Halted);
    }

    #[test]
    fn reverting_complete_goes_to_rolled_back() {
        let mut s = test_state();
        s.transition(DeployEvent::Start).unwrap();
        s.transition(DeployEvent::StepFailed(0)).unwrap();
        s.transition(DeployEvent::RollbackComplete).unwrap();
        assert_eq!(s.phase, DeployPhase::RolledBack);
    }

    #[test]
    fn reverting_failed_goes_to_failed() {
        let mut s = test_state();
        s.transition(DeployEvent::Start).unwrap();
        s.transition(DeployEvent::StepFailed(0)).unwrap();
        s.transition(DeployEvent::RollbackFailed).unwrap();
        assert_eq!(s.phase, DeployPhase::Failed);
    }

    // -- Cancel ---

    #[test]
    fn pending_cancel() {
        let mut s = test_state();
        s.transition(DeployEvent::Cancel).unwrap();
        assert_eq!(s.phase, DeployPhase::Cancelled);
    }

    #[test]
    fn rolling_cancel() {
        let mut s = test_state();
        s.transition(DeployEvent::Start).unwrap();
        s.transition(DeployEvent::Cancel).unwrap();
        assert_eq!(s.phase, DeployPhase::Cancelled);
    }

    // -- Blue-green phase transitions ---

    #[test]
    fn pending_green_starting_goes_to_starting_green() {
        let mut s = test_state();
        s.transition(DeployEvent::GreenStarting).unwrap();
        assert_eq!(s.phase, DeployPhase::StartingGreen);
    }

    #[test]
    fn starting_green_all_started_goes_to_health_checking() {
        let mut s = test_state();
        s.transition(DeployEvent::GreenStarting).unwrap();
        s.transition(DeployEvent::GreenAllStarted).unwrap();
        assert_eq!(s.phase, DeployPhase::HealthCheckingGreen);
    }

    #[test]
    fn health_checking_green_all_healthy_goes_to_routing() {
        let mut s = test_state();
        s.transition(DeployEvent::GreenStarting).unwrap();
        s.transition(DeployEvent::GreenAllStarted).unwrap();
        s.transition(DeployEvent::GreenAllHealthy).unwrap();
        assert_eq!(s.phase, DeployPhase::RoutingSwitching);
    }

    #[test]
    fn routing_switching_all_steps_complete_goes_to_completed() {
        let mut s = test_state();
        s.transition(DeployEvent::GreenStarting).unwrap();
        s.transition(DeployEvent::GreenAllStarted).unwrap();
        s.transition(DeployEvent::GreenAllHealthy).unwrap();
        s.transition(DeployEvent::AllStepsComplete).unwrap();
        assert_eq!(s.phase, DeployPhase::Completed);
    }

    #[test]
    fn starting_green_failure_with_auto_rollback_goes_to_reverting() {
        let mut s = test_state();
        s.transition(DeployEvent::GreenStarting).unwrap();
        s.transition(DeployEvent::GreenHealthFailed).unwrap();
        assert_eq!(s.phase, DeployPhase::Reverting);
    }

    #[test]
    fn health_checking_green_failure_without_auto_rollback_goes_to_halted() {
        let mut req = test_request();
        req.config.auto_rollback = false;
        let mut s = DeployState::new(DeployId(1), req);
        s.transition(DeployEvent::GreenStarting).unwrap();
        s.transition(DeployEvent::GreenAllStarted).unwrap();
        s.transition(DeployEvent::GreenHealthFailed).unwrap();
        assert_eq!(s.phase, DeployPhase::Halted);
    }

    #[test]
    fn blue_green_phases_not_terminal() {
        assert!(!DeployPhase::StartingGreen.is_terminal());
        assert!(!DeployPhase::HealthCheckingGreen.is_terminal());
        assert!(!DeployPhase::RoutingSwitching.is_terminal());
    }

    // -- Invalid transitions ---

    #[test]
    fn completed_cannot_transition() {
        let mut s = test_state();
        s.transition(DeployEvent::Start).unwrap();
        s.transition(DeployEvent::AllStepsComplete).unwrap();
        let err = s.transition(DeployEvent::Start).unwrap_err();
        assert!(matches!(err, DeployError::InvalidTransition { .. }));
    }

    #[test]
    fn halted_cannot_transition() {
        let mut req = test_request();
        req.config.auto_rollback = false;
        let mut s = DeployState::new(DeployId(1), req);
        s.transition(DeployEvent::Start).unwrap();
        s.transition(DeployEvent::StepFailed(0)).unwrap();
        assert!(s.transition(DeployEvent::Start).is_err());
    }

    #[test]
    fn rolling_cannot_handle_pre_deps() {
        let mut s = test_state();
        s.transition(DeployEvent::Start).unwrap();
        assert!(s.transition(DeployEvent::PreDepsComplete).is_err());
    }

    // -- Terminal state checks ---

    #[test]
    fn terminal_phases() {
        assert!(DeployPhase::Completed.is_terminal());
        assert!(DeployPhase::RolledBack.is_terminal());
        assert!(DeployPhase::Halted.is_terminal());
        assert!(DeployPhase::Failed.is_terminal());
        assert!(DeployPhase::Cancelled.is_terminal());
        assert!(!DeployPhase::Pending.is_terminal());
        assert!(!DeployPhase::Rolling.is_terminal());
    }

    #[test]
    fn step_phase_terminal() {
        assert!(StepPhase::Completed.is_terminal());
        assert!(StepPhase::Failed.is_terminal());
        assert!(!StepPhase::Pending.is_terminal());
        assert!(!StepPhase::HealthChecking.is_terminal());
    }

    // -- DeployConfig ---

    #[test]
    fn deploy_config_defaults() {
        let cfg = DeployConfig::default();
        assert_eq!(cfg.strategy, DeployStrategy::Rolling);
        assert_eq!(cfg.max_surge, 1);
        assert_eq!(cfg.max_unavailable, 0);
        assert!(cfg.auto_rollback);
    }

    fn app_from_toml(toml: &str) -> crate::config::app::AppSpec {
        let config = crate::config::Config::parse(toml).unwrap();
        config.app.into_values().next().unwrap()
    }

    /// #2599: a host app listens on its `port` on the node itself, so a
    /// replacement started beside the old instance can't bind it. Surge
    /// never succeeds; the app rolls stop-first, blue-green included.
    #[test]
    fn host_app_with_a_port_rolls_stop_first() {
        for deploy in [
            "",
            "\n[app.web.deploy]\nstrategy = \"blue-green\"\nmax_surge = 3\n",
        ] {
            let spec = app_from_toml(&format!(
                "[app.web]\nexec = \"/bin/testapp\"\nport = 8080\n{deploy}"
            ));
            let cfg = DeployConfig::for_app(&spec);
            assert_eq!(cfg.strategy, DeployStrategy::Rolling, "{deploy}");
            assert_eq!(cfg.max_surge, 0, "{deploy}");
            assert_eq!(cfg.max_unavailable, 1, "{deploy}");
        }
        let script = app_from_toml("[app.web]\nscript = \"exec sleep 60\"\nport = 8080\n");
        assert_eq!(DeployConfig::for_app(&script).max_surge, 0);
    }

    /// Only the shared port forces it: a host app with no port, and an
    /// image app (its own address), keep the surge-first default.
    #[test]
    fn host_app_without_a_port_and_image_app_keep_surge_first() {
        let no_port = app_from_toml("[app.worker]\nexec = \"/bin/worker\"\n");
        assert_eq!(DeployConfig::for_app(&no_port).max_surge, 1);
        let image = app_from_toml("[app.web]\nimage = \"web:v1\"\nport = 8080\n");
        let cfg = DeployConfig::for_app(&image);
        assert_eq!(cfg.max_surge, 1);
        assert_eq!(cfg.max_unavailable, 0);
    }

    fn app(toml: &str) -> crate::config::app::AppSpec {
        toml::from_str(toml).unwrap()
    }

    /// #634, decision 5: a deploy waits up to a `startup_timeout` the app
    /// wrote, so a database with ten minutes to start isn't rolled back at
    /// one.
    #[test]
    fn a_deploy_waits_for_readiness_up_to_a_written_startup_timeout() {
        let database = app(
            "image = \"postgres:17\"\nport = 5432\n[health]\nprotocol = \"tcp\"\n\
             startup_timeout = 600",
        );
        assert_eq!(
            DeployConfig::health_wait(&database),
            Duration::from_secs(600)
        );
    }

    /// Review of #2958: with no `startup_timeout` written, the default
    /// 300 s window isn't the deploy's wait. A broken image would hold
    /// each replica's rollback for five minutes, past `apply --wait`'s own
    /// default. The deploy keeps a bounded wait: a minute, or the time its
    /// check needs to pass at the defaults if that's longer.
    #[test]
    fn without_a_written_startup_timeout_the_deploy_keeps_a_bounded_wait() {
        let defaulted = app("image = \"web:1\"\nport = 8080\n[health]\npath = \"/healthz\"");
        assert_eq!(
            DeployConfig::health_wait(&defaulted),
            Duration::from_secs(60)
        );
        let slow = app(
            "image = \"web:1\"\nport = 8080\n[health]\npath = \"/healthz\"\ninterval = 30\n\
             threshold_healthy = 3\ninitial_delay = 20",
        );
        assert_eq!(
            DeployConfig::health_wait(&slow),
            Duration::from_secs(20 + 3 * 30 + 5)
        );
    }

    /// `apply --wait` outlives the rollout it waits for: one replica at a
    /// time, each with its health wait and drain, plus a minute.
    #[test]
    fn a_rollout_is_bounded_by_its_replicas_waits_and_drains() {
        let web = app(
            "image = \"web:1\"\nport = 8080\nreplicas = 3\n[health]\npath = \"/\"\n\
             startup_timeout = 300\n[deploy]\ndrain_timeout = \"10s\"",
        );
        assert_eq!(
            DeployConfig::rollout_bound(&web),
            Duration::from_secs(3 * (300 + 10))
        );
        let green = app(
            "image = \"web:1\"\nport = 8080\nreplicas = 3\n[health]\npath = \"/\"\n\
             startup_timeout = 300\n[deploy]\nstrategy = \"blue-green\"\ndrain_timeout = \"10s\"",
        );
        assert_eq!(
            DeployConfig::rollout_bound(&green),
            Duration::from_secs(300 + 10)
        );
    }

    /// #634, decision 6: an app with a `port` and no `[health]` never opted
    /// into a check, so a replacement whose port opens after 90 s (a JVM, a
    /// model server) must not be rolled back at a minute, as it would have
    /// been with the explicit-check rule. Its deploy waits the implicit
    /// check's own 300 s window, one replica at a time or all at once.
    #[test]
    fn a_deploy_waits_for_an_implicit_check_up_to_its_startup_window() {
        let jvm = app("image = \"shop:1\"\nport = 8080\nreplicas = 3");
        let wait = DeployConfig::health_wait(&jvm);
        assert_eq!(wait, Duration::from_secs(300));
        assert!(wait > Duration::from_secs(90), "a 90 s start rolls back");
        let drain = DeployConfig::for_app(&jvm).drain_timeout;
        assert_eq!(
            DeployConfig::rollout_bound(&jvm),
            (Duration::from_secs(300) + drain) * 3
        );
        let green = app(
            "image = \"shop:1\"\nport = 8080\nreplicas = 3\n[deploy]\nstrategy = \"blue-green\"",
        );
        assert_eq!(DeployConfig::health_wait(&green), Duration::from_secs(300));
        assert_eq!(
            DeployConfig::rollout_bound(&green),
            Duration::from_secs(300) + DeployConfig::for_app(&green).drain_timeout
        );
        // `[deploy] health_timeout` still wins.
        let written = app("image = \"shop:1\"\nport = 8080\n[deploy]\nhealth_timeout = \"90s\"");
        assert_eq!(DeployConfig::health_wait(&written), Duration::from_secs(90));
    }

    #[test]
    fn health_timeout_overrides_the_startup_timeout_for_a_deploy() {
        let database = app(
            "image = \"postgres:17\"\nport = 5432\n[health]\nprotocol = \"tcp\"\n\
             startup_timeout = 600\n[deploy]\nhealth_timeout = \"90s\"",
        );
        assert_eq!(
            DeployConfig::health_wait(&database),
            Duration::from_secs(90)
        );
    }

    /// An app with nothing to probe waits only for its process, so it keeps
    /// the old one-minute bound.
    #[test]
    fn an_app_with_nothing_to_probe_keeps_the_one_minute_wait() {
        let worker = app("image = \"worker:1\"");
        assert_eq!(DeployConfig::health_wait(&worker), Duration::from_secs(60));
    }

    #[test]
    fn deploy_config_from_spec() {
        let spec = crate::config::app::DeploySpec {
            strategy: Some(DeployStrategy::Rolling),
            max_surge: Some(2),
            max_unavailable: Some(1),
            drain_timeout: Some("60s".to_string()),
            health_timeout: Some("2m".to_string()),
            auto_rollback: Some(false),
            max_failed_probes: Some(5),
        };
        let cfg = DeployConfig::from_spec(&spec);
        assert_eq!(cfg.max_surge, 2);
        assert_eq!(cfg.max_unavailable, 1);
        assert_eq!(cfg.drain_timeout, Duration::from_secs(60));
        assert_eq!(cfg.health_timeout, Duration::from_secs(120));
        assert!(!cfg.auto_rollback);
        assert_eq!(cfg.max_failed_probes, Some(5));
        // A slow starter's first probes fail too, so it's off by default.
        assert_eq!(DeployConfig::default().max_failed_probes, None);
    }

    // -- Duration parsing ---

    #[test]
    fn parse_duration_seconds() {
        assert_eq!(parse_duration("30s"), Some(Duration::from_secs(30)));
    }

    #[test]
    fn parse_duration_minutes() {
        assert_eq!(parse_duration("5m"), Some(Duration::from_secs(300)));
    }

    #[test]
    fn parse_duration_hours() {
        assert_eq!(parse_duration("1h"), Some(Duration::from_secs(3600)));
    }

    #[test]
    fn parse_duration_bare_number() {
        assert_eq!(parse_duration("42"), Some(Duration::from_secs(42)));
    }

    #[test]
    fn parse_duration_invalid() {
        assert_eq!(parse_duration("abc"), None);
    }

    #[test]
    fn parse_duration_refuses_a_value_that_overflows() {
        // `m * 60` used to panic in a test build and wrap in a release
        // build: "307445734561825861m" became 44 seconds (#2480, #2378).
        assert_eq!(parse_duration("400000000000000000m"), None);
        assert_eq!(parse_duration("307445734561825861m"), None);
        assert_eq!(parse_duration("5124095576030432h"), None);
        assert_eq!(parse_duration("18446744073709551615h"), None);
        assert_eq!(
            parse_duration("18446744073709551615s"),
            Some(Duration::from_secs(u64::MAX))
        );
    }

    // -- History entry ---

    #[test]
    fn history_entry_from_completed_state() {
        let mut s = test_state();
        s.steps = vec![
            RolloutStep {
                node_id: NodeId::new("n1"),
                old_instance: None,
                new_instance: None,
                phase: StepPhase::Completed,
            },
            RolloutStep {
                node_id: NodeId::new("n2"),
                old_instance: None,
                new_instance: None,
                phase: StepPhase::Completed,
            },
        ];
        s.transition(DeployEvent::Start).unwrap();
        s.transition(DeployEvent::AllStepsComplete).unwrap();

        let entry = DeployHistoryEntry::from_state(&s);
        assert_eq!(entry.result, DeployResult::Completed);
        assert_eq!(entry.steps_completed, 2);
        assert_eq!(entry.steps_total, 2);
    }

    // -- Serde round-trips ---

    #[test]
    fn deploy_state_serde_round_trip() {
        let s = test_state();
        let json = serde_json::to_string(&s).unwrap();
        let decoded: DeployState = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.id, s.id);
        assert_eq!(decoded.phase, s.phase);
    }

    #[test]
    fn deploy_history_serde_round_trip() {
        let mut s = test_state();
        s.transition(DeployEvent::Start).unwrap();
        s.transition(DeployEvent::AllStepsComplete).unwrap();
        let entry = DeployHistoryEntry::from_state(&s);
        let json = serde_json::to_string(&entry).unwrap();
        let decoded: DeployHistoryEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.result, DeployResult::Completed);
    }

    // -- plan_rolling_step (M7) ----------------------------------------------

    /// Drive a whole rollout through the planner, tracking the counts the
    /// production loop tracks, and return (peak total, minimum serving).
    ///
    /// This is the property that matters: `max_surge` bounds the peak and
    /// `max_unavailable` bounds the trough. Asserting on individual steps
    /// would pin an implementation; asserting on the envelope pins the
    /// contract.
    fn run_rollout(target: u32, existing: u32, max_surge: u32, max_unavailable: u32) -> (u32, u32) {
        let (mut healthy, mut old) = (0u32, existing);
        let mut peak_total = healthy + old;
        let mut min_serving = healthy + old;

        for _ in 0..1000 {
            match plan_rolling_step(target, healthy, 0, old, max_surge, max_unavailable) {
                RollingStep::StartNew => healthy += 1,
                RollingStep::RetireOld => old -= 1,
                RollingStep::Done => {
                    return (peak_total, min_serving);
                }
                other => panic!("unexpected {other:?} at healthy={healthy} old={old}"),
            }
            peak_total = peak_total.max(healthy + old);
            min_serving = min_serving.min(healthy + old);
        }
        panic!("rollout did not converge");
    }

    /// The default (surge 1, unavailable 0) must never exceed one extra
    /// instance and never drop below the target. The old code brought up all
    /// three replacements before retiring anything — peak 6, not 4.
    #[test]
    fn default_surge_keeps_one_spare_and_never_dips() {
        let (peak, min) = run_rollout(3, 3, 1, 0);
        assert_eq!(peak, 4, "default max_surge=1 allows exactly one extra");
        assert_eq!(
            min, 3,
            "default max_unavailable=0 must never dip below target"
        );
    }

    /// The resource-frugal setting: no surge, one instance may be missing. It
    /// retires first, then replaces, so total never exceeds the target.
    #[test]
    fn zero_surge_replaces_in_place() {
        let (peak, min) = run_rollout(3, 3, 0, 1);
        assert_eq!(peak, 3, "max_surge=0 must never exceed the target");
        assert_eq!(min, 2, "max_unavailable=1 permits exactly one gap");
    }

    /// A wide surge is allowed to go fast, which is the old behaviour — now
    /// as an explicit choice rather than the only option.
    #[test]
    fn full_surge_matches_the_old_all_at_once_behaviour() {
        let (peak, min) = run_rollout(3, 3, 3, 0);
        assert_eq!(peak, 6);
        assert_eq!(min, 3);
    }

    #[test]
    fn a_rollout_onto_an_empty_app_just_starts_replicas() {
        let (peak, min) = run_rollout(2, 0, 1, 0);
        assert_eq!(peak, 2);
        assert_eq!(min, 0);
    }

    /// Scaling down mid-rollout: more old instances than the new target.
    #[test]
    fn extra_old_instances_are_retired() {
        let (peak, _) = run_rollout(2, 5, 1, 0);
        assert!(peak >= 5);
        // Convergence (not panicking) is the assertion: every old instance
        // must be retired even when there are more of them than the target.
    }

    #[test]
    fn both_bounds_zero_is_stuck_and_rejected_by_validation() {
        assert_eq!(
            plan_rolling_step(3, 0, 0, 3, 0, 0),
            RollingStep::Stuck,
            "with no surge and no unavailable budget there is no legal move"
        );
        let config = DeployConfig {
            max_surge: 0,
            max_unavailable: 0,
            ..DeployConfig::default()
        };
        assert!(config.validate().is_err());
        assert!(DeployConfig::default().validate().is_ok());
    }

    #[test]
    fn surge_exhausted_by_pending_instances_waits() {
        // One replacement is up but not yet healthy, surge is 1, so there is
        // no room to start another and nothing safe to retire.
        assert_eq!(
            plan_rolling_step(3, 0, 1, 3, 1, 0),
            RollingStep::Wait,
            "waiting is not the same as done — work is still owed"
        );
    }

    proptest::proptest! {
        /// For any target and any bounds that validation permits, a rollout
        /// converges and stays inside both envelopes. This is the invariant
        /// the whole feature exists to provide.
        #[test]
        fn rollouts_respect_both_bounds(
            target in 1u32..6,
            existing in 0u32..6,
            surge in 0u32..4,
            unavailable in 0u32..4,
        ) {
            proptest::prop_assume!(surge > 0 || unavailable > 0);
            let (peak, min) = run_rollout(target, existing, surge, unavailable);
            let ceiling = target + surge;
            proptest::prop_assert!(
                peak <= ceiling.max(existing),
                "peak {peak} exceeded target+surge {ceiling} (existing {existing})"
            );
            let floor = target.saturating_sub(unavailable);
            // A rollout that starts below the floor (scaling up from fewer
            // instances) can't be blamed for starting there.
            let start = existing.min(floor);
            proptest::prop_assert!(
                min >= floor.min(start),
                "serving dropped to {min}, below the floor {floor}"
            );
        }
    }

    /// #1125: who manages an app isn't part of its version, so a
    /// controller claiming or releasing it starts no rollout.
    #[test]
    fn the_owner_is_not_part_of_the_version() {
        let spec: crate::config::app::AppSpec = toml::from_str("image = 'db:v1'").unwrap();
        let mut claimed = spec.clone();
        claimed.owner = Some("pg-failover".into());
        assert_eq!(rollout_fingerprint(&spec), rollout_fingerprint(&claimed));
    }

    /// #2114: declaring or removing a standby is a new version (a replica
    /// of a protected app starts under the writer lease), and changing its
    /// window isn't.
    #[test]
    fn having_a_standby_is_part_of_the_version_and_its_window_isnt() {
        let spec: crate::config::app::AppSpec =
            toml::from_str("image = 'db:v1'\n[[volumes]]\npath = '/data'").unwrap();
        let with = |window: &str| {
            let mut standby = spec.clone();
            standby.standby = Some(crate::standby::StandbySpec {
                max_loss: window.parse().unwrap(),
                failover: crate::standby::spec::FailoverMode::Auto,
            });
            standby
        };
        assert_ne!(rollout_fingerprint(&spec), rollout_fingerprint(&with("5m")));
        assert_eq!(
            rollout_fingerprint(&with("5m")),
            rollout_fingerprint(&with("1h"))
        );
    }

    /// #631: a resilience goal is something the assessment checks, not
    /// something a replica runs with, so declaring one restarts nothing:
    /// not on an app with other placement settings, and not on one whose
    /// `[placement]` table holds only the goal.
    #[test]
    fn a_resilience_goal_is_not_part_of_the_version() {
        let spec: crate::config::app::AppSpec = toml::from_str("image = 'web:v1'").unwrap();
        let mut goal = spec.clone();
        goal.placement = Some(crate::config::app::PlacementSpec {
            survive_node_loss: true,
            spread_across: Some("zone".into()),
            ..Default::default()
        });
        assert_eq!(rollout_fingerprint(&spec), rollout_fingerprint(&goal));

        let pinned: crate::config::app::AppSpec =
            toml::from_str("image = 'web:v1'\n[placement]\nrequired = ['zone=a']").unwrap();
        let mut pinned_goal = pinned.clone();
        if let Some(placement) = &mut pinned_goal.placement {
            placement.survive_node_loss = true;
        }
        assert_eq!(
            rollout_fingerprint(&pinned),
            rollout_fingerprint(&pinned_goal)
        );
        assert_ne!(rollout_fingerprint(&spec), rollout_fingerprint(&pinned));
    }

    /// #1124: which template made an app isn't part of its version either,
    /// so moving an app into a template (or out of one) restarts nothing
    /// when the expanded spec is the same.
    #[test]
    fn the_provenance_is_not_part_of_the_version() {
        let spec: crate::config::app::AppSpec = toml::from_str("image = 'db:v1'").unwrap();
        let mut templated = spec.clone();
        templated.provenance = Some(crate::config::Provenance {
            template: "postgres".into(),
            instance: "orders-db".into(),
        });
        assert_eq!(rollout_fingerprint(&spec), rollout_fingerprint(&templated));
    }

    /// #1640: a finished entry starts when the caller says the deploy
    /// began, ends when it was built, and takes its id from the end.
    #[test]
    fn a_finished_entry_spans_from_the_given_start_to_now() {
        let spec: crate::config::app::AppSpec = toml::from_str("image = 'web:v2'").unwrap();
        let started_at = SystemTime::now() - Duration::from_secs(90);
        let entry = DeployHistoryEntry::finished(
            AppId::new("web", "default"),
            &spec,
            DeployResult::Completed,
            started_at,
            2,
            3,
        );
        assert_eq!(entry.created_at, started_at);
        assert!(entry.completed_at >= started_at);
        let completed_second = entry
            .completed_at
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert_eq!(entry.id, DeployId(completed_second));
        assert_eq!(entry.image, "web:v2");
        assert_eq!((entry.steps_completed, entry.steps_total), (2, 3));
        assert_eq!(entry.spec.as_deref(), Some(&spec));
    }

    fn replica_step(ordinal: u32, from: &str, holder: StepHolder, unavailable: u32) -> ReplicaStep {
        ReplicaStep {
            ordinal,
            from: from.to_string(),
            holder,
            unavailable,
            surge: 1,
            granted_at_unix_ms: 7,
        }
    }

    fn relocating(
        generation: u64,
        relocate: Vec<ReplicaStep>,
        relocated: Vec<u32>,
    ) -> RolloutAdvance {
        RolloutAdvance {
            relocate,
            relocated,
            ..RolloutAdvance::new(AppId::new("web", "default"), generation, 9)
        }
    }

    /// A rollout of `image` with one step in flight on `node`.
    fn rollout_with_step(image: &str, node: &str, unavailable: u32) -> ClusterRollout {
        let spec: crate::config::app::AppSpec =
            toml::from_str(&format!("image = {image:?}")).unwrap();
        ClusterRollout {
            id: 1,
            fingerprint: rollout_fingerprint(&spec),
            image: spec.image.clone(),
            kind: RolloutKind::Deploy,
            budget: RolloutBudget {
                max_surge: 1,
                max_unavailable: 1,
            },
            started_at_unix_ms: 1,
            steps: vec![NodeStep {
                node: node.to_string(),
                fingerprint: rollout_fingerprint(&spec),
                surge: 0,
                unavailable,
                granted_at_unix_ms: 1,
                finished_at_unix_ms: None,
            }],
            steps_dropped: 0,
            outcome: None,
            finished_at_unix_ms: None,
        }
    }

    /// #3098: a drain usually runs with no rollout in flight, so a replica
    /// step applies without one, and nothing about a rollout is checked.
    #[test]
    fn a_replica_step_applies_with_no_rollout_in_flight() {
        let mut rollouts = AppRollouts::default();
        let step = replica_step(2, "node-1", StepHolder::Drain, 0);
        rollouts
            .advance(&relocating(0, vec![step.clone()], vec![]), "not-checked")
            .unwrap();
        assert_eq!(rollouts.relocating, vec![step.clone()]);
        assert_eq!(rollouts.replica_step(2), Some(&step));
        assert_eq!(rollouts.active, None);
        assert_eq!(rollouts.generation, 1);

        // Released: removed, and the generation moves again.
        rollouts
            .advance(&relocating(1, vec![], vec![2]), "not-checked")
            .unwrap();
        assert!(rollouts.relocating.is_empty());
        assert_eq!(rollouts.generation, 2);
    }

    #[test]
    fn a_replica_step_planned_from_an_older_record_is_refused() {
        let mut rollouts = AppRollouts::default();
        rollouts
            .advance(
                &relocating(
                    0,
                    vec![replica_step(0, "node-1", StepHolder::Drain, 1)],
                    vec![],
                ),
                "x",
            )
            .unwrap();
        let stale = relocating(
            0,
            vec![replica_step(1, "node-1", StepHolder::Drain, 1)],
            vec![],
        );
        assert_eq!(
            rollouts.advance(&stale, "x"),
            Err(RolloutAdvanceError::Stale {
                expected: 0,
                current: 1
            })
        );
        assert_eq!(rollouts.relocating.len(), 1, "nothing of it applied");
    }

    #[test]
    fn a_second_step_for_the_same_replica_is_refused() {
        let mut rollouts = AppRollouts::default();
        rollouts
            .advance(
                &relocating(
                    0,
                    vec![replica_step(0, "node-1", StepHolder::Drain, 1)],
                    vec![],
                ),
                "x",
            )
            .unwrap();
        // Whoever asks: a move can't take a replica a drain is moving.
        let again = relocating(
            1,
            vec![
                replica_step(1, "node-1", StepHolder::Drain, 0),
                replica_step(0, "node-2", StepHolder::Move { id: 4 }, 0),
            ],
            vec![],
        );
        assert_eq!(
            rollouts.advance(&again, "x"),
            Err(RolloutAdvanceError::ReplicaStepHeld { ordinal: 0 })
        );
        assert_eq!(rollouts.relocating.len(), 1, "all or nothing");
        assert_eq!(rollouts.generation, 1);

        // One advance may release a replica's step and grant its next.
        let swap = relocating(
            1,
            vec![replica_step(0, "node-2", StepHolder::Move { id: 4 }, 0)],
            vec![0],
        );
        rollouts.advance(&swap, "x").unwrap();
        assert_eq!(rollouts.relocating[0].holder, StepHolder::Move { id: 4 });
    }

    #[test]
    fn the_record_holds_a_bounded_number_of_replica_steps() {
        let mut rollouts = AppRollouts::default();
        let full: Vec<ReplicaStep> = (0..REPLICA_STEPS_KEPT as u32)
            .map(|ordinal| replica_step(ordinal, "node-1", StepHolder::Drain, 0))
            .collect();
        rollouts.advance(&relocating(0, full, vec![]), "x").unwrap();
        let one_more = relocating(
            1,
            vec![replica_step(9999, "node-1", StepHolder::Drain, 0)],
            vec![],
        );
        assert_eq!(
            rollouts.advance(&one_more, "x"),
            Err(RolloutAdvanceError::TooManyReplicaSteps)
        );
    }

    /// A newer spec supersedes the rollout in flight; the replicas a drain
    /// is moving are still moving, so their steps stay.
    #[test]
    fn a_superseding_rollout_keeps_the_replica_steps() {
        let mut rollouts = AppRollouts {
            active: Some(rollout_with_step("web:v2", "node-3", 1)),
            ..AppRollouts::default()
        };
        rollouts
            .advance(
                &relocating(
                    0,
                    vec![replica_step(0, "node-1", StepHolder::Drain, 1)],
                    vec![],
                ),
                "x",
            )
            .unwrap();
        let mut newer = rollout_with_step("web:v3", "node-3", 1);
        newer.id = 2;
        let supersede = RolloutAdvance {
            start: Some(newer.clone()),
            ..RolloutAdvance::new(AppId::new("web", "default"), 1, 20)
        };
        rollouts.advance(&supersede, &newer.fingerprint).unwrap();
        assert_eq!(rollouts.active.as_ref().map(|active| active.id), Some(2));
        assert_eq!(rollouts.history.len(), 1);
        assert_eq!(rollouts.relocating.len(), 1);
    }

    /// The one sum every planner reads: the rollout's steps in flight and
    /// the replica steps of every holder, a move's as much as a drain's.
    #[test]
    fn every_holders_steps_count_in_the_unavailable_in_flight() {
        let mut rollouts = AppRollouts {
            active: Some(rollout_with_step("web:v2", "node-3", 1)),
            ..AppRollouts::default()
        };
        assert_eq!(rollouts.unavailable_in_flight(), 1);
        rollouts
            .advance(
                &relocating(
                    0,
                    vec![
                        replica_step(0, "node-1", StepHolder::Drain, 1),
                        replica_step(1, "node-2", StepHolder::Move { id: 4 }, 1),
                        replica_step(2, "node-1", StepHolder::Drain, 0),
                    ],
                    vec![],
                ),
                "x",
            )
            .unwrap();
        assert_eq!(rollouts.roll_unavailable_in_flight(), 1);
        assert_eq!(rollouts.unavailable_in_flight(), 3);

        // A finished rollout step stops counting; the replica steps don't.
        rollouts.active.as_mut().unwrap().steps[0].finished_at_unix_ms = Some(30);
        assert_eq!(rollouts.unavailable_in_flight(), 2);
    }

    #[test]
    fn an_ended_drain_takes_its_steps_and_leaves_a_moves() {
        let mut rollouts = AppRollouts::default();
        rollouts
            .advance(
                &relocating(
                    0,
                    vec![
                        replica_step(0, "node-1", StepHolder::Drain, 1),
                        replica_step(1, "node-1", StepHolder::Move { id: 4 }, 1),
                        replica_step(2, "node-2", StepHolder::Drain, 0),
                    ],
                    vec![],
                ),
                "x",
            )
            .unwrap();
        assert!(rollouts.drop_ended_drains(|node| node == "node-2"));
        let left: Vec<u32> = rollouts
            .relocating
            .iter()
            .map(|step| step.ordinal)
            .collect();
        assert_eq!(left, [1, 2]);
        assert_eq!(rollouts.generation, 2, "an advance planned before is stale");
        // Nothing to drop: the record doesn't move.
        assert!(!rollouts.drop_ended_drains(|node| node == "node-2"));
        assert_eq!(rollouts.generation, 2);
    }

    #[test]
    fn a_record_with_no_replica_step_serialises_as_before() {
        let mut rollouts = AppRollouts::default();
        let json = serde_json::to_value(&rollouts).unwrap();
        assert!(json.get("relocating").is_none(), "{json}");
        rollouts.relocating = vec![
            replica_step(0, "node-1", StepHolder::Drain, 1),
            replica_step(1, "node-2", StepHolder::Move { id: 4 }, 0),
        ];
        let json = serde_json::to_value(&rollouts).unwrap();
        assert_eq!(json["relocating"][0]["holder"], "drain");
        assert_eq!(json["relocating"][1]["holder"]["move"]["id"], 4);
        let back: AppRollouts = serde_json::from_value(json).unwrap();
        assert_eq!(back, rollouts);
    }
}
