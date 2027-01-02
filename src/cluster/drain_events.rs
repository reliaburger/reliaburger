//! What a drain leaves in the incident timeline (#659).
//!
//! The API's audit layer already records who asked for a cordon, a drain
//! or an uncordon. This module records what no request can say, because it
//! happens afterwards: what the drain found on the node, which replicas
//! block it and why, which a forced drain stopped, that it timed out, that
//! the node is drained, and how things stood when the drain ended.
//!
//! Nothing here is stored. The leader's scheduling loop reads each drain's
//! [`DrainStatus`] every tick (built from the same
//! [`node_activity`](super::drain::node_activity) the API's status route
//! uses, so the two agree on when a node is drained), and
//! [`DrainObserver`] compares it with the one it saw the tick before,
//! exactly as the loop does for the cordon record. Each difference becomes a [`DrainEvent`], which the loop puts in
//! its node's events ring, where `relish timeline` finds it. A new leader
//! starts from what it first sees and says nothing about it: the previous
//! leader already did.
//!
//! Every sentence a person reads about a drain in the timeline is written
//! in this file, so its wording has one place.
//!
//! What it can miss. The observer sees the cluster once a tick and keeps
//! its memory in one process, so:
//!
//! - A drain that starts and ends between two ticks leaves no `drain`
//!   event, only its audited requests. So does a timeout or a "drained"
//!   that comes and goes within a tick.
//! - A leader change loses whatever happened between the old leader's last
//!   tick and the new leader's first look: the new leader seeds from what
//!   it finds. If the drain started in that gap there is no `started`; if
//!   it became drained or timed out in it, there is no `drained` or
//!   `timed_out` (the new leader takes them as already said); if it ended
//!   in it, there is no `ended`. One leader never says a thing twice.
//! - Two leaders can. A deposed leader that hasn't noticed yet (cut off in
//!   a partition, say) can record a transition the new leader records too.
//!   The loop skips a tick whose reports aren't from its own term, which
//!   narrows that window and doesn't close it.
//! - The events live in the leader's ring, the newest 1,024, in memory.
//!   The old leader's ring is still read by the timeline while that node
//!   is up; a leader that restarts takes its events with it.
//!
//! A tick's delay must not turn into a false statement, though. When a
//! drain's record goes, the loop takes a last look at the node
//! ([`DrainObserver::observe_with_ends`]) and the end is described from
//! that, not from the status a tick old: a node that finished emptying and
//! was uncordoned within one tick is recorded as drained, then as ended.
//!
//! The requests themselves are in the durable audit log whatever happens
//! here, and `relish drain status` always says where a drain stands now.
//!
//! The details key `change` names what happened (`started`, `timed_out`,
//! `stalled`, `drained`, `ended`). A move records its own life the same
//! way, as `move` events beside these ([`super::move_events`]); a drain
//! counts and names here the cold moves it waits on, with each one's phase
//! as `relish move status` names it, and who asked for one the drain
//! didn't. A move that needs recovery holds the drain (`stalled`). A
//! released one doesn't, but the node may hold its replica's last good
//! copy, so `drained` and `ended` say so, as warnings.
//!
//! The details key `owner` says whose drain it is (#661). An operator's
//! drain ends with `relish uncordon` and can be forced. An OS rollout's
//! can't: the rollout pauses on a drain that runs out of time with work it
//! waits for, never waits for what's blocked, and stops holding the node
//! itself after the reboot (`os::rollout::step`). So every sentence here is
//! worded by owner, and a rollout's never sends the operator to `relish
//! uncordon` or `--force`.
//!
//! What the rollout is doing with the node isn't something a drain's own
//! fields can say: its pause is latched in the rollout's record and
//! outlives the work that caused it, and a node that's rebooting reads, to
//! its drain, as one that stopped reporting. So the status carries the
//! rollout's hold ([`RolloutHold`]: draining, stalled, updating), and a
//! rollout's `timed_out` and `drained` are worded by it. A `timed_out` is
//! held back while the rollout still reads as waiting
//! ([`rollout_still_deciding`]); the details key `rollout_hold` says which
//! hold an event was worded by.
//!
//! The details of a drain's own life are built here by hand, not through
//! [`Decision`], so nothing clips them but this module: every list names
//! its first [`NAMES_LISTED`] and counts the rest ([`capped`]).

use std::collections::{BTreeMap, BTreeSet};

use super::drain::{
    BlockedWorkload, Blocker, ColdMoveWorkload, DrainOwner, DrainPhase, DrainStatus, DrainWorkload,
    ForcedStop, WaitingWorkload,
};
use crate::bun::decisions::Decision;
use crate::bun::events::{EventKind, EventSeverity};
use crate::meat::types::AppId;
use crate::moves::{MoveId, MovePhase};
use crate::os::rollout::RolloutHold;

/// The `details` key that says which change a `drain` event records.
pub const CHANGE_KEY: &str = "change";

/// The `details` key that says whose drain it is: `operator`, or
/// `os_rollout` with the rollout's id under `rollout_id` (#661).
pub const OWNER_KEY: &str = "owner";

/// How many names an event lists under one `details` key, or in a sentence
/// that names everything it's about, before it counts the rest as `+N
/// more`. A decision's evidence is clipped by [`Decision`]; the details of a
/// drain's or a move's own life are built here by hand, so this is what
/// bounds them. A node can hold hundreds of replicas and job runs, and
/// every event sits in a ring of 1,024 (#3004).
pub(super) const NAMES_LISTED: usize = 12;

/// How many released moves a drain's sentence warns about in full before
/// it counts the rest: each warning is a sentence of its own.
const RELEASED_SAID: usize = 3;

/// How many job runs a drain event names in its sentence before it counts
/// them.
const RUNS_NAMED: usize = 2;

/// How many of an app's replicas a decision names before it counts the
/// rest: evidence costs room in the events ring (#3004).
const REPLICAS_LISTED: usize = 4;

/// One thing to record about a drain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainEvent {
    /// `Drain` for the drain's own life, `Placement` for a decision about
    /// one app's replicas.
    pub kind: EventKind,
    /// The node being drained.
    pub node: String,
    /// The app it's about, when it's about one.
    pub app: Option<AppId>,
    /// How much it matters.
    pub severity: EventSeverity,
    /// What happened, in words.
    pub message: String,
    /// The machine-readable facts, and the decision's rule when it's one.
    pub details: BTreeMap<String, String>,
}

/// What the leader last saw of one node's drain.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    status: DrainStatus,
    /// Whether this drain's timeout has been recorded. A drain times out
    /// once, however long it then stays timed out.
    said_timed_out: bool,
    /// Whether the node has been recorded as drained. A report that goes
    /// missing for a tick takes the status back to draining, and its return
    /// mustn't say "drained" twice.
    said_drained: bool,
    /// The moves this drain has been recorded as stalled on: each waits
    /// for recovery, and is said once.
    said_stalled: BTreeSet<MoveId>,
    /// Every app the drain has touched since this leader first saw it, so
    /// an app that has already moved still finds the drain's later events.
    apps: BTreeSet<AppId>,
}

/// The leader's memory of the cluster's drains between two ticks.
#[derive(Debug, Default)]
pub struct DrainObserver {
    /// `None` until this leader first looks.
    seen: Option<BTreeMap<String, Seen>>,
}

impl DrainObserver {
    /// Forget everything: this node no longer leads.
    pub fn forget(&mut self) {
        self.seen = None;
    }

    /// The drains this leader remembers, each with the status it last saw.
    /// The loop reads it to take a last look at a drain whose record has
    /// gone ([`DrainObserver::observe_with_ends`]).
    pub fn remembered(&self) -> impl Iterator<Item = (&String, &DrainStatus)> {
        self.seen
            .iter()
            .flatten()
            .map(|(node, seen)| (node, &seen.status))
    }

    /// [`DrainObserver::observe_with_ends`] with no last look at the drains
    /// that ended: each is described from the status seen a tick before.
    pub fn observe(
        &mut self,
        now: &BTreeMap<String, DrainStatus>,
        now_unix_secs: u64,
    ) -> Vec<DrainEvent> {
        self.observe_with_ends(now, &BTreeMap::new(), now_unix_secs)
    }

    /// What changed since the last look, given every drain's status `now`
    /// (by node) at `now_unix_secs`, and remember `now`.
    ///
    /// `ended` is a last look at each drain whose record has gone since:
    /// how it would stand now if it were still on. A tick is long enough
    /// for a node to finish emptying and be uncordoned, and then the status
    /// from the tick before describes work that has since stopped. With a
    /// last look, such a drain is recorded as drained and then as ended.
    pub fn observe_with_ends(
        &mut self,
        now: &BTreeMap<String, DrainStatus>,
        ended: &BTreeMap<String, DrainStatus>,
        now_unix_secs: u64,
    ) -> Vec<DrainEvent> {
        let Some(seen) = self.seen.as_mut() else {
            // The first look as leader: the previous leader recorded how
            // things got here.
            let seeded = now
                .iter()
                .map(|(node, status)| {
                    let seen = Seen {
                        status: status.clone(),
                        // Not one the previous leader was holding back:
                        // nobody has said it yet.
                        said_timed_out: status.phase == DrainPhase::TimedOut
                            && !rollout_still_deciding(status),
                        said_drained: status.phase == DrainPhase::Drained,
                        said_stalled: needing_someone(status)
                            .filter_map(|cold| cold.move_id)
                            .collect(),
                        apps: apps_of(status),
                    };
                    (node.clone(), seen)
                })
                .collect();
            self.seen = Some(seeded);
            return Vec::new();
        };
        let mut events = Vec::new();
        let gone: Vec<String> = seen
            .keys()
            .filter(|node| !now.contains_key(*node))
            .cloned()
            .collect();
        for node in gone {
            let Some(before) = seen.remove(&node) else {
                continue;
            };
            let Some(last_look) = ended.get(&node) else {
                events.push(ended_event(&before.status, &before.apps));
                continue;
            };
            let mut apps = before.apps.clone();
            apps.extend(apps_of(last_look));
            // A rollout's drain ends after the reboot its `drained` event
            // announces, so a late one would announce a reboot that has
            // happened; its end says the node was drained.
            if last_look.phase == DrainPhase::Drained
                && !before.said_drained
                && last_look.os_rollout_id().is_none()
            {
                events.push(drained_event(last_look, now_unix_secs, &apps));
            }
            events.push(ended_event(last_look, &apps));
        }
        for (node, status) in now {
            let before = seen.get(node);
            // `relish drain` on a node already draining writes a new
            // record: a new start, with its own timeout.
            let same = before.is_some_and(|before| same_drain(&before.status, status));
            let mut next = Seen {
                status: status.clone(),
                said_timed_out: same && before.is_some_and(|before| before.said_timed_out),
                said_drained: same && before.is_some_and(|before| before.said_drained),
                said_stalled: before
                    .filter(|_| same)
                    .map(|before| before.said_stalled.clone())
                    .unwrap_or_default(),
                apps: before.map(|before| before.apps.clone()).unwrap_or_default(),
            };
            next.apps.extend(apps_of(status));
            let no_blocked = Vec::new();
            let no_stopped = Vec::new();
            let was_blocked = before.map_or(&no_blocked, |before| &before.status.blocked);
            let was_stopped = before.map_or(&no_stopped, |before| &before.status.stopped);
            let newly_stopped: Vec<&ForcedStop> = status
                .stopped
                .iter()
                .filter(|stop| !was_stopped.contains(stop))
                .collect();
            let newly_blocked: Vec<&BlockedWorkload> = still_blocked(status)
                .filter(|blocked| !was_blocked.contains(blocked))
                .collect();
            if !same {
                events.push(started_event(
                    status,
                    before.is_some(),
                    newly_stopped.len(),
                    &next.apps,
                ));
            }
            events.extend(blocked_events(status, &newly_blocked));
            let newly_waiting: Vec<&WaitingWorkload> =
                status
                    .waiting
                    .iter()
                    // By replica, not by reason: a verdict that changes (no
                    // room, then no label) is the same wait, said once.
                    .filter(|waiting| {
                        !before.is_some_and(|before| {
                            before.status.waiting.iter().any(|was| {
                                (&was.app, was.ordinal) == (&waiting.app, waiting.ordinal)
                            })
                        })
                    })
                    .collect();
            events.extend(waiting_events(status, &newly_waiting));
            events.extend(forced_stop_events(node, &newly_stopped));
            let newly_stalled: Vec<&ColdMoveWorkload> = needing_someone(status)
                .filter(|cold| cold.move_id.is_some_and(|id| next.said_stalled.insert(id)))
                .collect();
            if !newly_stalled.is_empty() {
                events.push(stalled_event(status, &newly_stalled, &next.apps));
            }
            match status.phase {
                // A rollout's drain says "timed out" once the rollout has
                // acted on it, as what's true to say depends on which way
                // it went: paused, or told the node to update.
                DrainPhase::TimedOut if !next.said_timed_out && !rollout_still_deciding(status) => {
                    next.said_timed_out = true;
                    events.push(timed_out_event(status, &next.apps));
                }
                DrainPhase::Drained if !next.said_drained => {
                    next.said_drained = true;
                    events.push(drained_event(status, now_unix_secs, &next.apps));
                }
                _ => {}
            }
            seen.insert(node.clone(), next);
        }
        events
    }
}

/// Whether an OS rollout's drain is past its timeout while the rollout
/// still reads as draining the node and waiting on it. The rollout's loop
/// then pauses or tells the node to update within a tick (unless the
/// council can't spare the node yet), and the timeline waits for that
/// rather than guess which.
fn rollout_still_deciding(status: &DrainStatus) -> bool {
    status.rollout_hold == Some(RolloutHold::Draining { waits: true })
}

/// Whether two statuses are of the same drain record, not of a drain
/// started again on the same node. The owner is part of the key (#661): an
/// OS rollout's drain and an operator's on the same node are two drains
/// even when they start in the same second under the same name.
fn same_drain(before: &DrainStatus, now: &DrainStatus) -> bool {
    before.owner == now.owner
        && before.started_at_unix_secs == now.started_at_unix_secs
        && before.deadline_unix_secs == now.deadline_unix_secs
        && before.force == now.force
        && before.set_by == now.set_by
}

/// The replicas that block the drain and that it hasn't been forced to
/// stop. A forced stop is recorded a pass before the leader drops its
/// placement, and for that pass the replica is listed as both.
fn still_blocked(status: &DrainStatus) -> impl Iterator<Item = &BlockedWorkload> {
    status.blocked.iter().filter(|blocked| {
        !status
            .stopped
            .iter()
            .any(|stop| stop.app == blocked.app && stop.ordinal == blocked.ordinal)
    })
}

/// The moves a drain waits on that won't complete by themselves: one that
/// needs recovery waits for `relish move resolve`, and holds the drain
/// until then. A released move doesn't hold it (#657): the drain names it
/// under [`DrainStatus::released`], and says so when it's drained and when
/// it ends ([`released_words`]).
fn needing_someone(status: &DrainStatus) -> impl Iterator<Item = &ColdMoveWorkload> {
    status
        .moving_cold
        .iter()
        .filter(|cold| cold.phase == Some(MovePhase::RecoveryRequired))
}

/// What a drained or ended drain says about the released moves off its
/// node, in the words `relish drain status` uses
/// ([`ReleasedMove::warning`](super::drain::ReleasedMove::warning)): the
/// node may hold each replica's last good copy. Empty when there are none.
/// The same facts go into `details` under `released`.
///
/// Only the first [`RELEASED_SAID`] warnings are written out, and `details`
/// names the first [`NAMES_LISTED`]; `relish drain status` lists them all.
fn released_words(status: &DrainStatus, details: &mut BTreeMap<String, String>) -> String {
    if status.released.is_empty() {
        return String::new();
    }
    let named: Vec<String> = status
        .released
        .iter()
        .map(|released| {
            let copies: Vec<String> = released
                .tombstones
                .iter()
                .map(|tombstone| format!("{} on {}", tombstone.path, tombstone.node))
                .collect();
            format!(
                "{} ({}; {})",
                released.move_id,
                instance(&released.app, released.ordinal),
                copies.join(", ")
            )
        })
        .collect();
    details.insert("released".to_string(), capped(named).join(", "));
    let mut words: String = status
        .released
        .iter()
        .take(RELEASED_SAID)
        .map(|released| format!("; {}", released.warning(&status.node)))
        .collect();
    let more = status.released.len().saturating_sub(RELEASED_SAID);
    if more > 0 {
        words.push_str(&format!(
            "; {} (see `relish drain status`)",
            count(more, "more released move", "more released moves")
        ));
    }
    words
}

/// A cold move as a drain's sentences name it: `default__db-0 to node-3,
/// source-fenced` (and `, requested by alice` when the drain didn't ask
/// for it), or `default__db-0, no move yet: <why>` before its move is
/// requested, with the reason `relish drain status` gives
/// ([`ColdMoveWorkload::no_move_yet`]). The phase is
/// [`MovePhase::as_str`], the name `relish move status` prints.
fn cold_move_words(cold: &ColdMoveWorkload) -> String {
    let name = instance(&cold.app, cold.ordinal);
    match (&cold.target, cold.phase) {
        (Some(target), Some(phase)) => {
            format!("{name} to {target}, {phase}{}", cold.asked())
        }
        _ => format!("{name}, {}", cold.no_move_yet()),
    }
}

/// The same for `details`, with the move's id: `default__db-0 (m4 to
/// node-3, source-fenced)`.
fn cold_move_detail(cold: &ColdMoveWorkload) -> String {
    let name = instance(&cold.app, cold.ordinal);
    match (cold.move_id, &cold.target, cold.phase) {
        (Some(id), Some(target), Some(phase)) => {
            format!("{name} ({id} to {target}, {phase}{})", cold.asked())
        }
        _ => format!("{name} ({})", cold.no_move_yet()),
    }
}

/// Every app with a replica the drain names.
fn apps_of(status: &DrainStatus) -> BTreeSet<AppId> {
    let workloads = status
        .moving
        .iter()
        .chain(&status.stays)
        .chain(&status.stopping)
        .map(|workload| &workload.app);
    workloads
        .chain(status.waiting.iter().map(|waiting| &waiting.app))
        .chain(status.moving_cold.iter().map(|cold| &cold.app))
        .chain(status.released.iter().map(|released| &released.app))
        .chain(status.blocked.iter().map(|blocked| &blocked.app))
        .chain(status.stopped.iter().map(|stop| &stop.app))
        .cloned()
        .collect()
}

/// The instance name of replica `ordinal` of `app`, as events name it.
pub(super) fn instance(app: &AppId, ordinal: u32) -> String {
    crate::grill::InstanceIdentity::new(&app.namespace, &app.name, ordinal)
        .instance_id()
        .0
}

/// `1 replica` or `3 replicas`.
pub(super) fn count(number: usize, one: &str, many: &str) -> String {
    format!("{number} {}", if number == 1 { one } else { many })
}

/// `a`, `a and b` or `a, b and c`.
pub(super) fn list_words(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [only] => only.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// The first [`NAMES_LISTED`] of `names`, then `+N more` for the rest, as
/// [`workloads`] lists apps.
pub(super) fn capped(mut names: Vec<String>) -> Vec<String> {
    let more = names.len().saturating_sub(NAMES_LISTED);
    names.truncate(NAMES_LISTED);
    if more > 0 {
        names.push(format!("+{more} more"));
    }
    names
}

/// [`capped`] for a sentence: the first [`NAMES_LISTED`] of `names`, then
/// `N more`, with no plus sign, as prose elsewhere counts what it leaves out
/// ("a, b and 288 more").
pub(super) fn capped_words(mut names: Vec<String>) -> String {
    let more = names.len().saturating_sub(NAMES_LISTED);
    names.truncate(NAMES_LISTED);
    if more > 0 {
        names.push(format!("{more} more"));
    }
    list_words(&names)
}

/// The first [`REPLICAS_LISTED`] of `names`, then `N more` for the rest.
fn listed(names: &[String]) -> Vec<String> {
    let mut listed: Vec<String> = names.iter().take(REPLICAS_LISTED).cloned().collect();
    if names.len() > REPLICAS_LISTED {
        listed.push(format!("{} more", names.len() - REPLICAS_LISTED));
    }
    listed
}

/// A duration as people write it: `45s`, `30m`, `1h30m`.
pub(crate) fn duration_words(seconds: u64) -> String {
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    let mut words = String::new();
    if hours > 0 {
        words.push_str(&format!("{hours}h"));
    }
    if minutes > 0 {
        words.push_str(&format!("{minutes}m"));
    }
    if seconds > 0 || words.is_empty() {
        words.push_str(&format!("{seconds}s"));
    }
    words
}

/// The blocker as the drain's JSON spells it.
fn blocker_word(blocker: Blocker) -> &'static str {
    match blocker {
        Blocker::ManagedVolume => "managed_volume",
        Blocker::HostPath => "host_path",
        Blocker::NoNode => "no_node",
    }
}

/// Where a blocked replica's data is, or `None` for one that keeps none
/// on the node: it's blocked only because no other node can take it.
fn data_home(blocker: Blocker) -> Option<&'static str> {
    match blocker {
        Blocker::ManagedVolume => Some("a managed volume"),
        Blocker::HostPath => Some("a host path"),
        Blocker::NoNode => None,
    }
}

/// The apps as `details.workloads` lists them, which is how an app's own
/// timeline (`--app`) finds an event that names no single app.
fn workloads(apps: &BTreeSet<AppId>) -> String {
    let mut listed: Vec<String> = apps
        .iter()
        .take(NAMES_LISTED)
        .map(|app| crate::bun::decisions::workload(&app.name, &app.namespace))
        .collect();
    if apps.len() > NAMES_LISTED {
        listed.push(format!("+{} more", apps.len() - NAMES_LISTED));
    }
    listed.join(",")
}

/// The drain as its sentences name it: `drain of n1`, or `drain of n1 for
/// OS rollout os-3` when a rollout owns it. `match` on an enum reaches into
/// the variant that matched: `OsRollout { rollout_id }` binds the field to
/// a name for that arm, which is the only way to read it.
fn drain_of(status: &DrainStatus) -> String {
    match &status.owner {
        DrainOwner::Operator => format!("drain of {}", status.node),
        DrainOwner::OsRollout { rollout_id } => {
            format!("drain of {} for OS rollout {rollout_id}", status.node)
        }
    }
}

/// The details every event of a drain's own life carries.
fn life_details(
    change: &str,
    status: &DrainStatus,
    apps: &BTreeSet<AppId>,
) -> BTreeMap<String, String> {
    let mut details = BTreeMap::from([
        (CHANGE_KEY.to_string(), change.to_string()),
        ("set_by".to_string(), status.set_by.clone()),
        (
            "timeout_secs".to_string(),
            status
                .deadline_unix_secs
                .saturating_sub(status.started_at_unix_secs)
                .to_string(),
        ),
        ("force".to_string(), status.force.to_string()),
        (
            OWNER_KEY.to_string(),
            match status.owner {
                DrainOwner::Operator => "operator",
                DrainOwner::OsRollout { .. } => "os_rollout",
            }
            .to_string(),
        ),
    ]);
    if let Some(rollout_id) = status.os_rollout_id() {
        details.insert("rollout_id".to_string(), rollout_id.to_string());
    }
    // Not on `ended`: the rollout holds the node no more, and a status
    // from the tick before would say it does.
    if let Some(hold) = status.rollout_hold.filter(|_| change != "ended") {
        let hold = match hold {
            RolloutHold::Draining { .. } => "draining",
            RolloutHold::Stalled => "stalled",
            RolloutHold::Updating => "updating",
        };
        details.insert("rollout_hold".to_string(), hold.to_string());
    }
    if !apps.is_empty() {
        details.insert("workloads".to_string(), workloads(apps));
    }
    details
}

fn life_event(
    status: &DrainStatus,
    severity: EventSeverity,
    message: String,
    details: BTreeMap<String, String>,
) -> DrainEvent {
    DrainEvent {
        kind: EventKind::Drain,
        node: status.node.clone(),
        app: None,
        severity,
        message,
        details,
    }
}

/// The start: what the drain found on the node. `again` when the node was
/// already draining; `to_stop` is how many replicas this start forces.
fn started_event(
    status: &DrainStatus,
    again: bool,
    to_stop: usize,
    apps: &BTreeSet<AppId>,
) -> DrainEvent {
    let blocked = still_blocked(status).count();
    let mut found = Vec::new();
    if !status.moving.is_empty() {
        // A drain usually starts before the scheduler's pass has recorded
        // which of its replicas no node can take (#3218), and until then
        // a replica that will wait is listed as moving. With nothing
        // waiting yet, the start can't say which it is.
        found.push(format!(
            "{} to move{}",
            count(status.moving.len(), "replica", "replicas"),
            if status.waiting.is_empty() {
                " or wait"
            } else {
                ""
            }
        ));
    }
    if !status.waiting.is_empty() {
        found.push(no_node_words(status.waiting.len()));
    }
    if !status.moving_cold.is_empty() {
        found.push(format!(
            "{} to move cold",
            count(status.moving_cold.len(), "replica", "replicas")
        ));
    }
    if blocked > 0 {
        found.push(format!("{} blocked", count(blocked, "replica", "replicas")));
    }
    if to_stop > 0 {
        found.push(format!(
            "{} to stop where {}",
            count(to_stop, "replica", "replicas"),
            if to_stop == 1 { "it is" } else { "they are" }
        ));
    }
    if !status.stays.is_empty() {
        found.push(format!(
            "{} {}",
            count(status.stays.len(), "daemon set copy", "daemon set copies"),
            if status.stays.len() == 1 {
                "stays"
            } else {
                "stay"
            }
        ));
    }
    if !status.jobs.is_empty() {
        found.push(format!(
            "{} work there",
            count(status.jobs.len(), "job run holds", "job runs hold")
        ));
    }
    if found.is_empty() {
        found.push("nothing to move".to_string());
    }
    let message = format!(
        "{} started{}{}: {}",
        drain_of(status),
        if again { " again" } else { "" },
        if status.force { ", forced" } else { "" },
        found.join(", ")
    );
    let mut details = life_details("started", status, apps);
    details.insert("moving".to_string(), status.moving.len().to_string());
    if !status.waiting.is_empty() {
        details.insert("waiting".to_string(), status.waiting.len().to_string());
    }
    if !status.moving_cold.is_empty() {
        details.insert(
            "moving_cold".to_string(),
            status.moving_cold.len().to_string(),
        );
    }
    details.insert("blocked".to_string(), blocked.to_string());
    details.insert("stays".to_string(), status.stays.len().to_string());
    details.insert("jobs".to_string(), status.jobs.len().to_string());
    life_event(status, EventSeverity::Info, message, details)
}

/// What a drain still waits for.
struct Left {
    /// In words: `1 replica still to move and 1 replica blocked`.
    words: String,
    /// Replicas that hadn't moved or are blocked: when the drain ends they
    /// stay where they are.
    staying: usize,
    /// Replicas the node is still stopping: they stop whether or not the
    /// drain goes on.
    stopping: usize,
    /// Cold moves under way: a move is the council's own record, and it
    /// carries on when the drain that asked for it ends.
    cold_moving: usize,
    /// Cold moves that need recovery: they wait for a person, drain or
    /// no drain.
    cold_held: usize,
    /// Job runs holding work there and chunks still running.
    job_work: usize,
}

impl Left {
    fn total(&self) -> usize {
        self.staying + self.stopping + self.cold_moving + self.cold_held + self.job_work
    }
}

/// What a drain still waits for, in words and by kind; the same facts go
/// into `details` by name, the first [`NAMES_LISTED`] of each kind. The
/// sentence counts every one.
fn work_left(status: &DrainStatus, details: &mut BTreeMap<String, String>) -> Left {
    let names = |workloads: &[DrainWorkload]| {
        let named = workloads
            .iter()
            .map(|workload| instance(&workload.app, workload.ordinal))
            .collect();
        capped(named).join(", ")
    };
    let blocked: Vec<&BlockedWorkload> = still_blocked(status).collect();
    // A replica the drain was forced to stop is stopping from the moment
    // the stop is recorded, a pass before the leader drops its placement.
    let mut stopping = status.stopping.clone();
    for blocked in &status.blocked {
        let workload = DrainWorkload {
            app: blocked.app.clone(),
            ordinal: blocked.ordinal,
        };
        let forced = status
            .stopped
            .iter()
            .any(|stop| stop.app == blocked.app && stop.ordinal == blocked.ordinal);
        if forced && !stopping.contains(&workload) {
            stopping.push(workload);
        }
    }
    let mut left = Vec::new();
    // A replica the leader hasn't requested a move for stays put, like one
    // that hadn't moved.
    let cold_waiting = status
        .moving_cold
        .iter()
        .filter(|cold| cold.move_id.is_none())
        .count();
    let cold_held = needing_someone(status).count();
    let staying = status.moving.len() + status.waiting.len() + blocked.len() + cold_waiting;
    let mut job_work = status.jobs.len();
    if !status.moving.is_empty() {
        left.push(format!(
            "{} still to move",
            count(status.moving.len(), "replica", "replicas")
        ));
        details.insert("moving".to_string(), names(&status.moving));
    }
    if !status.waiting.is_empty() {
        left.push(no_node_words(status.waiting.len()));
        details.insert("waiting".to_string(), waiting_names(&status.waiting));
    }
    if !status.moving_cold.is_empty() {
        let named: Vec<String> = status.moving_cold.iter().map(cold_move_words).collect();
        left.push(format!(
            "{} still moving cold ({})",
            count(status.moving_cold.len(), "replica", "replicas"),
            listed(&named).join("; ")
        ));
        let detailed: Vec<String> = status.moving_cold.iter().map(cold_move_detail).collect();
        details.insert("moving_cold".to_string(), capped(detailed).join(", "));
    }
    if !blocked.is_empty() {
        left.push(format!(
            "{} blocked",
            count(blocked.len(), "replica", "replicas")
        ));
        let named: Vec<String> = blocked
            .iter()
            .map(|blocked| {
                format!(
                    "{} ({})",
                    instance(&blocked.app, blocked.ordinal),
                    blocker_word(blocked.blocker)
                )
            })
            .collect();
        details.insert("blocked".to_string(), capped(named).join(", "));
    }
    if !stopping.is_empty() {
        left.push(format!(
            "{} still stopping",
            count(stopping.len(), "replica", "replicas")
        ));
        details.insert("stopping".to_string(), names(&stopping));
    }
    if !status.jobs.is_empty() {
        left.push(format!(
            "{} still holding work",
            count(status.jobs.len(), "job run", "job runs")
        ));
        let named: Vec<String> = status
            .jobs
            .iter()
            .map(|held| {
                let job = held.job.as_deref().map(|job| format!(" {job}"));
                format!(
                    "{}{} ({})",
                    held.batch_id,
                    job.unwrap_or_default(),
                    count(held.chunks as usize, "chunk", "chunks")
                )
            })
            .collect();
        details.insert("jobs".to_string(), capped(named).join(", "));
    }
    if !status.job_chunks_running.is_empty() {
        let runs = &status.job_chunks_running;
        let chunks = |number: u64| {
            count(
                usize::try_from(number).unwrap_or(usize::MAX),
                "chunk",
                "chunks",
            )
        };
        let all: u64 = runs.iter().map(|run| run.chunks).sum();
        job_work = job_work.saturating_add(usize::try_from(all).unwrap_or(usize::MAX));
        // One or two runs are named; more would outgrow the line.
        let running = if runs.len() <= RUNS_NAMED {
            let named: Vec<String> = runs
                .iter()
                .map(|run| {
                    let job = run.job.as_deref().map(|job| format!(" ({job})"));
                    format!(
                        "{} of run {}{}",
                        chunks(run.chunks),
                        run.batch_id,
                        job.unwrap_or_default()
                    )
                })
                .collect();
            list_words(&named)
        } else {
            format!("{} of {} job runs", chunks(all), runs.len())
        };
        left.push(format!("{running} still running"));
        let named: Vec<String> = runs
            .iter()
            .map(|run| {
                let job = run.job.as_deref().map(|job| format!(" {job}"));
                format!(
                    "{}{} ({})",
                    run.batch_id,
                    job.unwrap_or_default(),
                    chunks(run.chunks)
                )
            })
            .collect();
        details.insert("job_chunks_running".to_string(), capped(named).join(", "));
    }
    if status.awaiting_report {
        details.insert("awaiting_report".to_string(), "true".to_string());
        if left.is_empty() {
            left.push("no fresh report from the node".to_string());
        }
    }
    if left.is_empty() {
        left.push("work left".to_string());
    }
    Left {
        words: list_words(&left),
        staying,
        stopping: stopping.len(),
        cold_moving: status.moving_cold.len() - cold_waiting - cold_held,
        cold_held,
        job_work,
    }
}

/// The timeout passing with work left.
fn timed_out_event(status: &DrainStatus, apps: &BTreeSet<AppId>) -> DrainEvent {
    let mut details = life_details("timed_out", status, apps);
    let left = work_left(status, &mut details).words;
    let timeout = status
        .deadline_unix_secs
        .saturating_sub(status.started_at_unix_secs);
    let after = duration_words(timeout);
    let drain = drain_of(status);
    // What a rollout did about its own drain's timeout is in its record
    // (`os::rollout::step`), which the status carries as the hold: it
    // paused, or it had told the node to update, or it was told not to
    // wait. Only the pause needs a person.
    let (severity, message) = match (status.os_rollout_id(), status.rollout_hold) {
        (None, _) => (
            EventSeverity::Warning,
            format!(
                "{drain} timed out after {after} with {left}: the node stays cordoned, the \
                 moves carry on and nothing blocked was stopped"
            ),
        ),
        (Some(_), Some(RolloutHold::Stalled)) => (
            EventSeverity::Warning,
            format!(
                "{drain} timed out after {after} with {left}: the rollout paused on it; the \
                 node stays cordoned and its drain carries on (relish os status)"
            ),
        ),
        (Some(_), Some(RolloutHold::Updating)) => (
            EventSeverity::Info,
            format!(
                "{drain} timed out after {after} with {left}: the rollout is updating the \
                 node and no longer waits on its drain (relish os status)"
            ),
        ),
        (Some(_), Some(RolloutHold::Draining { waits: false })) => (
            EventSeverity::Info,
            format!(
                "{drain} timed out after {after} with {left}: the rollout was told not to \
                 wait on this drain (--skip-drain) and reboots the node with what's left \
                 (relish os status)"
            ),
        ),
        // Not said while the rollout still waits (`rollout_still_deciding`),
        // and a drain its rollout doesn't hold promises nothing.
        (Some(_), Some(RolloutHold::Draining { waits: true }) | None) => (
            EventSeverity::Info,
            format!("{drain} timed out after {after} with {left} (relish os status)"),
        ),
    };
    life_event(status, severity, message, details)
}

/// A move the drain waits on that needs recovery: it won't complete by
/// itself, so neither will the drain. `stalled` are the ones not said
/// before.
fn stalled_event(
    status: &DrainStatus,
    stalled: &[&ColdMoveWorkload],
    apps: &BTreeSet<AppId>,
) -> DrainEvent {
    let moves: Vec<String> = stalled
        .iter()
        .filter_map(|cold| {
            let by = cold
                .asked_by_someone_else()
                .map(|by| format!(", requested by {by},"))
                .unwrap_or_default();
            Some(format!(
                "move {} of {} to {}{by} is {}",
                cold.move_id?,
                instance(&cold.app, cold.ordinal),
                cold.target.as_deref()?,
                cold.phase?
            ))
        })
        .collect();
    let look = match stalled {
        [only] => only
            .move_id
            .map(|id| format!("relish move status {id}"))
            .unwrap_or_default(),
        _ => "relish move status".to_string(),
    };
    let message = format!(
        "{} can't finish by itself: {} ({look})",
        drain_of(status),
        capped_words(moves)
    );
    let mut details = life_details("stalled", status, apps);
    let named: Vec<String> = stalled
        .iter()
        .filter_map(|cold| {
            Some(format!(
                "{} ({} to {}, {})",
                cold.move_id?,
                instance(&cold.app, cold.ordinal),
                cold.target.as_deref()?,
                cold.phase?
            ))
        })
        .collect();
    details.insert("moves".to_string(), capped(named).join(", "));
    life_event(status, EventSeverity::Warning, message, details)
}

/// How much a drained or ended drain matters: a warning when a released
/// move left what may be a replica's last good copy on the node, which
/// whoever does the maintenance must not wipe.
fn released_severity(status: &DrainStatus) -> EventSeverity {
    if status.released.is_empty() {
        EventSeverity::Info
    } else {
        EventSeverity::Warning
    }
}

/// The node running nothing a drain waits for.
fn drained_event(status: &DrainStatus, now_unix_secs: u64, apps: &BTreeSet<AppId>) -> DrainEvent {
    let took = now_unix_secs.saturating_sub(status.started_at_unix_secs);
    let stopped = status.stopped.len();
    // Those no other node could take leave no data behind (#3227).
    let short = status
        .stopped
        .iter()
        .filter(|stop| stop.runs_short())
        .count();
    let with_data = stopped - short;
    let data_left = format!(
        "with {} data left in place",
        if with_data == 1 { "its" } else { "their" }
    );
    let no_node = format!(
        "with no node to take {}",
        if short == 1 { "it" } else { "them" }
    );
    let forced = match (with_data, short) {
        (0, 0) => String::new(),
        (_, 0) => format!(
            "{} stopped by --force {data_left}; ",
            count(with_data, "replica", "replicas")
        ),
        (0, _) => format!(
            "{} stopped by --force {no_node}; ",
            count(short, "replica", "replicas")
        ),
        _ => format!(
            "{} stopped by --force {data_left} and {short} {no_node}; ",
            count(with_data, "replica", "replicas")
        ),
    };
    let mut details = life_details("drained", status, apps);
    let released = released_words(status, &mut details);
    let node = &status.node;
    let took_words = duration_words(took);
    let rollout = format!(
        "{node} is drained after {took_words} for OS rollout {}",
        status.os_rollout_id().unwrap_or_default()
    );
    // What the rollout does with a drained node is in its record
    // (`os::rollout::step`), read as the hold. `relish uncordon` is never
    // the way on, and a rollout that paused on this drain stays paused.
    let (severity, message) = match (status.os_rollout_id(), status.rollout_hold) {
        (None, _) => (
            released_severity(status),
            format!(
                "{node} is drained after {took_words}: {forced}it stays cordoned until relish \
                 uncordon {node}{released}"
            ),
        ),
        (Some(_), Some(RolloutHold::Stalled)) => (
            EventSeverity::Warning,
            format!(
                "{rollout}, but the rollout paused on it when its drain timed out and stays \
                 paused: relish os resume carries on with the update (relish os \
                 status){released}"
            ),
        ),
        (Some(_), Some(RolloutHold::Updating)) => (
            released_severity(status),
            format!(
                "{rollout}: the rollout is updating it, and uncordons it after (relish os \
                 status){released}"
            ),
        ),
        (Some(_), Some(RolloutHold::Draining { .. })) => (
            released_severity(status),
            format!(
                "{rollout}: the rollout updates and reboots it, and uncordons it after \
                 (relish os status){released}"
            ),
        ),
        (Some(_), None) => (
            released_severity(status),
            format!("{rollout} (relish os status){released}"),
        ),
    };
    details.insert("duration_secs".to_string(), took.to_string());
    details.insert("forced_stops".to_string(), stopped.to_string());
    details.insert("stays".to_string(), status.stays.len().to_string());
    life_event(status, severity, message, details)
}

/// The drain's record going away, with how things stood: `status` is the
/// last look at it, or the status seen a tick before when there's none.
/// What hadn't moved stays where it is; what the node was already stopping
/// stops all the same, so the end never says that "stays".
fn ended_event(status: &DrainStatus, apps: &BTreeSet<AppId>) -> DrainEvent {
    let mut details = life_details("ended", status, apps);
    details.insert(
        "phase".to_string(),
        match status.phase {
            DrainPhase::Draining => "draining",
            DrainPhase::Drained => "drained",
            DrainPhase::TimedOut => "timed_out",
        }
        .to_string(),
    );
    let mut message = if status.phase == DrainPhase::Drained {
        format!("{} ended: the node was drained", drain_of(status))
    } else {
        let left = work_left(status, &mut details);
        let mut after = Vec::new();
        if left.staying > 0 {
            after.push("what hadn't moved stays where it is");
        }
        if left.stopping > 0 {
            after.push("what was stopping still stops");
        }
        if left.cold_moving == 1 {
            after.push("a cold move under way carries on (relish move status)");
        } else if left.cold_moving > 1 {
            after.push("cold moves under way carry on (relish move status)");
        }
        if left.cold_held > 0 {
            after.push("a move that needs recovery still needs a look (relish move status)");
        }
        if left.job_work > 0 {
            after.push("job work there carries on");
        }
        let after = match after.as_slice() {
            [] => String::new(),
            [only] => (*only).to_string(),
            [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
        };
        if left.total() == 0 {
            format!(
                "{} ended before the node reported it had stopped everything",
                drain_of(status)
            )
        } else {
            format!("{} ended with {}: {after}", drain_of(status), left.words)
        }
    };
    // A rollout's drain ends when the rollout stops holding the node: it
    // updated, failed its update, or the rollout was aborted. Which, the
    // rollout's own status says.
    if status.os_rollout_id().is_some() {
        message.push_str("; the rollout no longer holds the node (relish os status)");
    }
    let stopped = status.stopped.len();
    if stopped > 0 {
        details.insert("forced_stops".to_string(), stopped.to_string());
        // "There" is where a stopped replica's data is. One that no other
        // node could take starts wherever the scheduler finds it a node.
        let all_have_data = !status.stopped.iter().any(|stop| stop.runs_short());
        message.push_str(&format!(
            "; the {} it stopped by --force {}{} again",
            count(stopped, "replica", "replicas"),
            if stopped == 1 { "starts" } else { "start" },
            if all_have_data { " there" } else { "" }
        ));
    }
    // Last, as it's what outlives the drain: uncordoned or not, the node
    // may hold a replica's last good copy.
    message.push_str(&released_words(status, &mut details));
    life_event(status, released_severity(status), message, details)
}

/// `2 replicas with no node to move to`: replicas whose replacement no
/// node can take (#3218). Never counted as moving.
fn no_node_words(waiting: usize) -> String {
    format!(
        "{} with no node to move to",
        count(waiting, "replica", "replicas")
    )
}

/// The instances that wait for a node, the first [`NAMES_LISTED`] of them.
fn waiting_names<'a>(waiting: impl IntoIterator<Item = &'a WaitingWorkload>) -> String {
    let named = waiting
        .into_iter()
        .map(|waiting| instance(&waiting.app, waiting.ordinal))
        .collect();
    capped(named).join(", ")
}

/// One decision per app whose replicas newly wait on `status`' drain for a
/// replacement no node can take (#3218), with the scheduler's reason. The
/// replicas keep running where they are, so the drain can't finish until a
/// node can take one. An OS rollout's drain gets no operator's way on.
///
/// Said once per replica while it waits: a replica that starts moving and
/// then waits again is a new wait and is said again, and so is another
/// replica of the app that joins the list.
fn waiting_events(status: &DrainStatus, waiting: &[&WaitingWorkload]) -> Vec<DrainEvent> {
    let node = status.node.as_str();
    let mut by_app: BTreeMap<&AppId, Vec<&WaitingWorkload>> = BTreeMap::new();
    for workload in waiting {
        by_app.entry(&workload.app).or_default().push(workload);
    }
    by_app
        .into_iter()
        .filter_map(|(app, replicas)| {
            // One app, so one reason for every replica of it.
            let first = *replicas.first()?;
            let names: Vec<String> = replicas
                .iter()
                .map(|replica| instance(app, replica.ordinal))
                .collect();
            let reason = serde_json::to_value(&first.reason).ok()?;
            let mut decision = Decision::new("placement.drain_waiting")
                .with("draining", node)
                .with("reason", reason.as_str()?)
                .with("waiting", waiting_names(replicas.iter().copied()));
            if !first.required.is_empty() {
                decision = decision.with("required", first.required.join(", "));
            }
            let one = names.len() == 1;
            let stay = if one { "it stays" } else { "they stay" };
            // `--force` stops what waits when it runs (#3227), so on a
            // drain already forced it has to be run again.
            let way_on = match status.os_rollout_id() {
                None if status.force => ", or until --force is run again or uncordon",
                None => ", or until --force or uncordon",
                Some(_) => " (relish os status)",
            };
            Some(DrainEvent {
                kind: EventKind::Placement,
                node: node.to_string(),
                app: Some(app.clone()),
                severity: match status.os_rollout_id() {
                    None => EventSeverity::Warning,
                    Some(_) => EventSeverity::Info,
                },
                message: format!(
                    "{app} holds the {}: no node can take a replacement for {} ({}), so \
                     {stay} until a node can{way_on}",
                    drain_of(status),
                    list_words(&listed(&names)),
                    first.why(),
                ),
                details: decision.into_details(),
            })
        })
        .collect()
}

/// One decision per app whose replicas newly block `status`' drain. For an
/// OS rollout's drain it isn't a warning and offers no way on: the rollout
/// never moves a volume app and doesn't wait for one, so the replica stays
/// on the node through its reboot (`os::rollout`).
fn blocked_events(status: &DrainStatus, blocked: &[&BlockedWorkload]) -> Vec<DrainEvent> {
    let node = status.node.as_str();
    let mut by_app: BTreeMap<&AppId, Vec<&BlockedWorkload>> = BTreeMap::new();
    for workload in blocked {
        by_app.entry(&workload.app).or_default().push(workload);
    }
    by_app
        .into_iter()
        .filter_map(|(app, replicas)| {
            // One spec, so one blocker for every replica of the app.
            let blocker = replicas.first()?.blocker;
            let names: Vec<String> = replicas
                .iter()
                .map(|replica| instance(app, replica.ordinal))
                .collect();
            let one = names.len() == 1;
            let mut decision = Decision::new("placement.drain_blocked")
                .with("blocker", blocker_word(blocker))
                .with("draining", node);
            for name in names.iter().take(REPLICAS_LISTED) {
                decision = decision.with(name.clone(), format!("{node}: {blocker}"));
            }
            if names.len() > REPLICAS_LISTED {
                decision = decision.with("more", names.len() - REPLICAS_LISTED);
            }
            let named = list_words(&listed(&names));
            let keeps = if one { "keeps its" } else { "keep their" };
            // A replica with no data here isn't blocked: it waits
            // ([`waiting_events`]).
            let home = data_home(blocker)?;
            let (severity, message) = match status.os_rollout_id() {
                None => (
                    EventSeverity::Warning,
                    format!(
                        "{app} blocks the drain of {node}: {named} {keeps} data in {home} \
                         there, and {} until --force or uncordon",
                        if one { "stays" } else { "stay" },
                    ),
                ),
                Some(rollout_id) => (
                    EventSeverity::Info,
                    format!(
                        "{app} stays on {node} through the reboot of OS rollout {rollout_id}: \
                         {named} {keeps} data in {home} there, so the drain doesn't move \
                         {them} and the rollout doesn't wait for {them}",
                        them = if one { "it" } else { "them" },
                    ),
                ),
            };
            Some(DrainEvent {
                kind: EventKind::Placement,
                node: node.to_string(),
                app: Some(app.clone()),
                severity,
                message,
                details: decision.into_details(),
            })
        })
        .collect()
}

/// One decision per app whose replicas a forced drain of `node` newly
/// stops. A stop, never a move: the data stays where it is, or for a
/// replica no other node could take (#3227), the app runs short.
fn forced_stop_events(node: &str, stops: &[&ForcedStop]) -> Vec<DrainEvent> {
    let mut by_app: BTreeMap<&AppId, Vec<&ForcedStop>> = BTreeMap::new();
    for stop in stops {
        by_app.entry(&stop.app).or_default().push(stop);
    }
    by_app
        .into_iter()
        .filter_map(|(app, replicas)| {
            let blocker = replicas.first()?.blocker;
            let names: Vec<String> = replicas
                .iter()
                .map(|replica| instance(app, replica.ordinal))
                .collect();
            let one = names.len() == 1;
            let stopped: Vec<String> = names
                .iter()
                .map(|name| format!("{name} on {node}"))
                .collect();
            let mut decision = Decision::new("placement.drain_forced")
                .with("blocker", blocker_word(blocker))
                .with("draining", node)
                .with("stopped", stopped.join(", "));
            let named = list_words(&listed(&names));
            let message = match data_home(blocker) {
                Some(home) => format!(
                    "forced drain of {node} stops {named}, not moved: {} data stays in \
                     {home} there, and {} there again after uncordon",
                    if one { "its" } else { "their" },
                    if one { "it starts" } else { "they start" },
                ),
                // One app, so one reason for every replica of it.
                None => {
                    let reason = replicas.first()?.reason;
                    if let Some(word) = reason
                        .and_then(|reason| serde_json::to_value(reason).ok())
                        .as_ref()
                        .and_then(|word| word.as_str())
                    {
                        decision = decision.with("reason", word);
                    }
                    let why = reason
                        .map(|reason| format!(" ({reason})"))
                        .unwrap_or_default();
                    format!(
                        "forced drain of {node} stops {named}, which no other node can \
                         take{why}: {app} runs {} short until uncordon",
                        count(names.len(), "replica", "replicas"),
                    )
                }
            };
            Some(DrainEvent {
                kind: EventKind::Placement,
                node: node.to_string(),
                app: Some(app.clone()),
                severity: EventSeverity::Warning,
                message,
                details: decision.into_details(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(node: &str) -> DrainStatus {
        DrainStatus {
            node: node.to_string(),
            phase: DrainPhase::Draining,
            set_by: "alice".to_string(),
            owner: crate::cluster::drain::DrainOwner::Operator,
            rollout_hold: None,
            started_at_unix_secs: 1_000,
            deadline_unix_secs: 1_000 + 1_800,
            force: false,
            move_volumes: false,
            moving: Vec::new(),
            waiting: Vec::new(),
            moving_cold: Vec::new(),
            released: Vec::new(),
            blocked: Vec::new(),
            stopped: Vec::new(),
            stays: Vec::new(),
            jobs: Vec::new(),
            stopping: Vec::new(),
            job_chunks_running: Vec::new(),
            awaiting_report: false,
        }
    }

    fn workload(app: &str, ordinal: u32) -> DrainWorkload {
        DrainWorkload {
            app: AppId::new(app, "default"),
            ordinal,
        }
    }

    fn blocked(app: &str, ordinal: u32, blocker: Blocker) -> BlockedWorkload {
        BlockedWorkload {
            app: AppId::new(app, "default"),
            ordinal,
            blocker,
        }
    }

    fn one(status: DrainStatus) -> BTreeMap<String, DrainStatus> {
        BTreeMap::from([(status.node.clone(), status)])
    }

    /// An observer that has already looked at a cluster with no drains, as
    /// a leader that has been leading for a while has.
    fn leading() -> DrainObserver {
        let mut observer = DrainObserver::default();
        assert!(observer.observe(&BTreeMap::new(), 0).is_empty());
        observer
    }

    fn changes(events: &[DrainEvent]) -> Vec<&str> {
        events
            .iter()
            .map(|event| {
                event
                    .details
                    .get(CHANGE_KEY)
                    .or_else(|| event.details.get("rule"))
                    .map(String::as_str)
                    .unwrap_or("?")
            })
            .collect()
    }

    /// A new leader reads drains its predecessor already recorded. It
    /// seeds its memory and says nothing, as it does for the cordon record.
    #[test]
    fn a_new_leaders_first_look_records_nothing() {
        let mut observer = DrainObserver::default();
        let mut draining = status("n1");
        draining.blocked = vec![blocked("db", 0, Blocker::ManagedVolume)];
        assert!(observer.observe(&one(draining.clone()), 1_010).is_empty());
        // And nothing on the next tick either: nothing changed.
        assert!(observer.observe(&one(draining), 1_011).is_empty());
    }

    #[test]
    fn a_node_that_stops_leading_forgets_what_it_saw() {
        let mut observer = leading();
        observer.forget();
        // Leading again, its first look only seeds.
        assert!(observer.observe(&one(status("n1")), 1_010).is_empty());
    }

    /// The start says what the drain found on the node, which the audit
    /// record of the request can't: that's written before anything moves.
    #[test]
    fn a_drain_that_starts_says_what_it_found_on_the_node() {
        let mut observer = leading();
        let mut draining = status("n1");
        draining.moving = vec![workload("web", 0), workload("web", 2)];
        draining.stays = vec![workload("logs", 4)];
        let events = observer.observe(&one(draining), 1_001);
        assert_eq!(changes(&events), ["started"]);
        let started = &events[0];
        assert_eq!(started.kind, EventKind::Drain);
        assert_eq!(started.node, "n1");
        assert_eq!(started.app, None);
        assert_eq!(started.severity, EventSeverity::Info);
        assert_eq!(
            started.message,
            "drain of n1 started: 2 replicas to move or wait, 1 daemon set copy stays"
        );
        assert_eq!(started.details["set_by"], "alice");
        assert_eq!(started.details["timeout_secs"], "1800");
        assert_eq!(started.details["force"], "false");
        assert_eq!(started.details["moving"], "2");
        assert_eq!(started.details["blocked"], "0");
        assert_eq!(started.details["stays"], "1");
        // An app's own timeline (`--app web`) finds the drain through the
        // same key an apply lists its workloads under.
        assert_eq!(started.details["workloads"], "logs@default,web@default");
        assert!(crate::bun::audit::touched_app(
            None,
            &started.details,
            "web"
        ));
    }

    /// Every event of a drain's life names the apps it has touched, so an
    /// app that has already moved still sees the drain end.
    #[test]
    fn a_drains_later_events_still_name_the_apps_that_moved() {
        let mut observer = leading();
        let mut draining = status("n1");
        draining.moving = vec![workload("web", 0)];
        observer.observe(&one(draining.clone()), 1_001);
        draining.moving.clear();
        draining.phase = DrainPhase::Drained;
        let drained = observer.observe(&one(draining), 1_100);
        assert_eq!(drained[0].details["workloads"], "web@default");
        let ended = observer.observe(&BTreeMap::new(), 1_200);
        assert_eq!(ended[0].details["workloads"], "web@default");
    }

    #[test]
    fn a_drain_of_a_node_with_nothing_to_move_says_so() {
        let mut observer = leading();
        let mut empty = status("n1");
        empty.phase = DrainPhase::Drained;
        let events = observer.observe(&one(empty), 1_001);
        assert_eq!(changes(&events), ["started", "drained"]);
        assert_eq!(events[0].message, "drain of n1 started: nothing to move");
    }

    /// A replica whose data is on the node blocks the drain. That's a
    /// decision about the app, so it carries a rule, names the app (the
    /// app's own timeline shows it) and says why.
    #[test]
    fn a_blocked_replica_is_a_decision_that_names_its_blocker() {
        let mut observer = leading();
        let mut draining = status("n1");
        draining.blocked = vec![
            blocked("db", 0, Blocker::ManagedVolume),
            blocked("db", 1, Blocker::ManagedVolume),
            blocked("cache", 0, Blocker::HostPath),
        ];
        let events = observer.observe(&one(draining.clone()), 1_001);
        assert_eq!(
            changes(&events),
            [
                "started",
                "placement.drain_blocked",
                "placement.drain_blocked"
            ]
        );
        assert_eq!(events[0].message, "drain of n1 started: 3 replicas blocked");
        let cache = &events[1];
        assert_eq!(cache.kind, EventKind::Placement);
        assert_eq!(cache.app, Some(AppId::new("cache", "default")));
        assert_eq!(cache.severity, EventSeverity::Warning);
        assert_eq!(
            cache.message,
            "default/cache blocks the drain of n1: default__cache-0 keeps its data in a host \
             path there, and stays until --force or uncordon"
        );
        assert_eq!(
            cache.details,
            BTreeMap::from([
                ("rule".to_string(), "placement.drain_blocked".to_string()),
                ("blocker".to_string(), "host_path".to_string()),
                ("draining".to_string(), "n1".to_string()),
                (
                    "default__cache-0".to_string(),
                    "n1: keeps its data in a host path on this node".to_string()
                ),
            ])
        );
        let db = &events[2];
        assert_eq!(db.app, Some(AppId::new("db", "default")));
        assert_eq!(
            db.message,
            "default/db blocks the drain of n1: default__db-0 and default__db-1 keep their \
             data in a managed volume there, and stay until --force or uncordon"
        );
        assert_eq!(db.details["blocker"], "managed_volume");
        assert!(db.details.contains_key("default__db-0"));
        assert!(db.details.contains_key("default__db-1"));

        // Still blocked a tick later: said once.
        assert!(observer.observe(&one(draining), 1_002).is_empty());
    }

    /// #3004: an app with many replicas on the node mustn't put a key per
    /// replica in the ring. The decision names four and counts the rest,
    /// in its evidence and in its sentence.
    #[test]
    fn a_blocked_app_with_many_replicas_names_four_and_counts_the_rest() {
        let mut observer = leading();
        let mut draining = status("n1");
        draining.blocked = (0..7)
            .map(|ordinal| blocked("db", ordinal, Blocker::ManagedVolume))
            .collect();
        let events = observer.observe(&one(draining), 1_001);
        let db = &events[1];
        assert_eq!(
            db.message,
            "default/db blocks the drain of n1: default__db-0, default__db-1, default__db-2, \
             default__db-3 and 3 more keep their data in a managed volume there, and stay \
             until --force or uncordon"
        );
        let replicas: Vec<&String> = db
            .details
            .keys()
            .filter(|key| key.starts_with("default__db-"))
            .collect();
        assert_eq!(replicas.len(), 4, "{:?}", db.details);
        assert_eq!(db.details["more"], "3");
    }

    /// Job chunks the node still runs keep it from being drained, and a
    /// timeout names the runs they belong to: one or two by name, more as
    /// a count.
    #[test]
    fn job_chunks_still_running_are_work_left_named_by_run() {
        use super::super::drain::RunningChunks;
        let run = |batch_id: u64, job: Option<&str>, chunks: u64| RunningChunks {
            batch_id,
            job: job.map(str::to_string),
            chunks,
        };
        let timed_out_with = |running: Vec<RunningChunks>| {
            let mut observer = leading();
            let mut draining = status("n1");
            draining.job_chunks_running = running;
            observer.observe(&one(draining.clone()), 1_001);
            draining.phase = DrainPhase::TimedOut;
            observer.observe(&one(draining), 2_800).remove(0)
        };
        let one_run = timed_out_with(vec![run(12, Some("nightly"), 1)]);
        assert_eq!(
            one_run.message,
            "drain of n1 timed out after 30m with 1 chunk of run 12 (nightly) still running: \
             the node stays cordoned, the moves carry on and nothing blocked was stopped"
        );
        assert_eq!(
            one_run.details["job_chunks_running"],
            "12 nightly (1 chunk)"
        );
        let two_runs = timed_out_with(vec![run(12, Some("nightly"), 3), run(14, None, 2)]);
        assert!(
            two_runs.message.contains(
                " with 3 chunks of run 12 (nightly) and 2 chunks of run 14 still running: "
            ),
            "{}",
            two_runs.message
        );
        let many = timed_out_with(vec![run(1, None, 3), run(2, None, 2), run(3, None, 2)]);
        assert!(
            many.message
                .contains(" with 7 chunks of 3 job runs still running: "),
            "{}",
            many.message
        );
        assert_eq!(
            many.details["job_chunks_running"],
            "1 (3 chunks), 2 (2 chunks), 3 (2 chunks)"
        );
    }

    /// The timeout is recorded once, when it passes, with what's left.
    #[test]
    fn a_timeout_is_recorded_once_with_what_is_left() {
        let mut observer = leading();
        let mut draining = status("n1");
        draining.moving = vec![workload("web", 2)];
        draining.blocked = vec![blocked("db", 0, Blocker::ManagedVolume)];
        observer.observe(&one(draining.clone()), 1_001);

        draining.phase = DrainPhase::TimedOut;
        let events = observer.observe(&one(draining.clone()), 2_800);
        assert_eq!(changes(&events), ["timed_out"]);
        let timed_out = &events[0];
        assert_eq!(timed_out.kind, EventKind::Drain);
        assert_eq!(timed_out.severity, EventSeverity::Warning);
        assert_eq!(
            timed_out.message,
            "drain of n1 timed out after 30m with 1 replica still to move and 1 replica \
             blocked: the node stays cordoned, the moves carry on and nothing blocked was stopped"
        );
        assert_eq!(timed_out.details["moving"], "default__web-2");
        assert_eq!(
            timed_out.details["blocked"],
            "default__db-0 (managed_volume)"
        );
        assert_eq!(timed_out.details["timeout_secs"], "1800");

        assert!(observer.observe(&one(draining), 2_801).is_empty());
    }

    /// `relish drain --force` on a draining node starts the drain again
    /// with the stops recorded. Each stopped replica is a decision, and
    /// it's never called a move.
    #[test]
    fn forcing_a_drain_records_each_stop_and_why_it_could_not_move() {
        let mut observer = leading();
        let mut draining = status("n1");
        draining.blocked = vec![blocked("db", 0, Blocker::ManagedVolume)];
        observer.observe(&one(draining.clone()), 1_001);
        draining.phase = DrainPhase::TimedOut;
        observer.observe(&one(draining.clone()), 2_800);

        // Forced: a new start, the stop recorded, the placement not yet
        // dropped by the leader's pass.
        let mut forced = draining.clone();
        forced.phase = DrainPhase::Draining;
        forced.set_by = "bob".to_string();
        forced.started_at_unix_secs = 2_900;
        forced.deadline_unix_secs = 2_900 + 600;
        forced.force = true;
        forced.stopped = vec![ForcedStop {
            app: AppId::new("db", "default"),
            ordinal: 0,
            blocker: Blocker::ManagedVolume,
            reason: None,
            replicas_at_stop: 1,
        }];
        let events = observer.observe(&one(forced.clone()), 2_901);
        assert_eq!(changes(&events), ["started", "placement.drain_forced"]);
        assert_eq!(
            events[0].message,
            "drain of n1 started again, forced: 1 replica to stop where it is"
        );
        assert_eq!(events[0].details["force"], "true");
        assert_eq!(events[0].details["set_by"], "bob");
        let stop = &events[1];
        assert_eq!(stop.kind, EventKind::Placement);
        assert_eq!(stop.app, Some(AppId::new("db", "default")));
        assert_eq!(stop.severity, EventSeverity::Warning);
        assert_eq!(
            stop.message,
            "forced drain of n1 stops default__db-0, not moved: its data stays in a managed \
             volume there, and it starts there again after uncordon"
        );
        assert_eq!(
            stop.details,
            BTreeMap::from([
                ("rule".to_string(), "placement.drain_forced".to_string()),
                ("blocker".to_string(), "managed_volume".to_string()),
                ("draining".to_string(), "n1".to_string()),
                ("stopped".to_string(), "default__db-0 on n1".to_string()),
            ])
        );

        // The pass drops the placement and the node reports it gone.
        forced.blocked.clear();
        forced.phase = DrainPhase::Drained;
        let events = observer.observe(&one(forced.clone()), 2_960);
        assert_eq!(changes(&events), ["drained"]);
        assert_eq!(
            events[0].message,
            "n1 is drained after 1m: 1 replica stopped by --force with its data left in place; \
             it stays cordoned until relish uncordon n1"
        );
        assert_eq!(events[0].details["duration_secs"], "60");
        assert_eq!(events[0].details["forced_stops"], "1");
    }

    /// A forced drain whose timeout passes before the node has stopped
    /// what it was told to stop says that's what is left.
    #[test]
    fn a_forced_stop_the_node_has_not_finished_is_still_stopping() {
        let mut observer = leading();
        let mut forced = status("n1");
        forced.force = true;
        forced.blocked = vec![blocked("db", 0, Blocker::ManagedVolume)];
        forced.stopped = vec![ForcedStop {
            app: AppId::new("db", "default"),
            ordinal: 0,
            blocker: Blocker::ManagedVolume,
            reason: None,
            replicas_at_stop: 1,
        }];
        observer.observe(&one(forced.clone()), 1_001);
        forced.phase = DrainPhase::TimedOut;
        let events = observer.observe(&one(forced), 2_800);
        assert_eq!(
            events[0].message,
            "drain of n1 timed out after 30m with 1 replica still stopping: the node stays \
             cordoned, the moves carry on and nothing blocked was stopped"
        );
        assert_eq!(events[0].details["stopping"], "default__db-0");
        assert!(!events[0].details.contains_key("blocked"));
    }

    /// A report that goes missing takes a drained node's status back to
    /// draining for a tick. Its return doesn't announce "drained" again.
    #[test]
    fn drained_is_said_once_even_when_a_report_goes_missing() {
        let mut observer = leading();
        let mut draining = status("n1");
        draining.moving = vec![workload("web", 0)];
        observer.observe(&one(draining.clone()), 1_001);
        draining.moving.clear();
        draining.phase = DrainPhase::Drained;
        let events = observer.observe(&one(draining.clone()), 1_100);
        assert_eq!(changes(&events), ["drained"]);
        assert_eq!(
            events[0].message,
            "n1 is drained after 1m40s: it stays cordoned until relish uncordon n1"
        );

        let mut waiting = draining.clone();
        waiting.phase = DrainPhase::Draining;
        waiting.awaiting_report = true;
        assert!(observer.observe(&one(waiting), 1_101).is_empty());
        assert!(observer.observe(&one(draining), 1_102).is_empty());
    }

    /// The record going away is the drain ending, however that was asked
    /// for: `relish uncordon` today, the OS rollout that owns the drain
    /// once #661 lands. The event says how things stood.
    #[test]
    fn a_drain_that_ends_says_how_things_stood() {
        let mut observer = leading();
        let mut draining = status("n1");
        draining.moving = vec![workload("web", 0)];
        draining.blocked = vec![blocked("db", 0, Blocker::ManagedVolume)];
        observer.observe(&one(draining), 1_001);
        let events = observer.observe(&BTreeMap::new(), 1_050);
        assert_eq!(changes(&events), ["ended"]);
        assert_eq!(events[0].kind, EventKind::Drain);
        assert_eq!(events[0].severity, EventSeverity::Info);
        assert_eq!(
            events[0].message,
            "drain of n1 ended with 1 replica still to move and 1 replica blocked: what \
             hadn't moved stays where it is"
        );
        assert_eq!(events[0].details["phase"], "draining");
        assert_eq!(events[0].details["set_by"], "alice");

        let mut drained = status("n2");
        drained.phase = DrainPhase::Drained;
        drained.stopped = vec![ForcedStop {
            app: AppId::new("db", "default"),
            ordinal: 0,
            blocker: Blocker::ManagedVolume,
            reason: None,
            replicas_at_stop: 1,
        }];
        observer.observe(&one(drained), 1_060);
        let events = observer.observe(&BTreeMap::new(), 1_070);
        assert_eq!(changes(&events), ["ended"]);
        assert_eq!(
            events[0].message,
            "drain of n2 ended: the node was drained; the 1 replica it stopped by --force \
             starts there again"
        );
        assert_eq!(events[0].details["phase"], "drained");
    }

    /// The bug an integration run found: `relish uncordon` straight after
    /// `relish drain status` says "drained" beats the leader's next tick.
    /// The observer last saw a replica still stopping, and said the drain
    /// "ended with 1 replica still stopping: it stays where it is", which
    /// was untrue twice over. With a last look at the node it records the
    /// node drained, and then the end.
    #[test]
    fn a_drain_uncordoned_before_the_next_tick_is_recorded_drained_and_then_ended() {
        let mut observer = leading();
        let mut draining = status("n1");
        draining.stopping = vec![workload("web", 0)];
        observer.observe(&one(draining.clone()), 1_001);

        let mut last_look = draining.clone();
        last_look.stopping.clear();
        last_look.phase = DrainPhase::Drained;
        let events = observer.observe_with_ends(&BTreeMap::new(), &one(last_look), 1_003);
        assert_eq!(changes(&events), ["drained", "ended"]);
        assert_eq!(
            events[0].message,
            "n1 is drained after 3s: it stays cordoned until relish uncordon n1"
        );
        assert_eq!(events[1].message, "drain of n1 ended: the node was drained");
        assert_eq!(events[1].details["phase"], "drained");
    }

    /// The last look decides what the end says, not the status a tick old.
    /// What was only stopping isn't said to "stay": it stops. What hadn't
    /// moved, or is blocked, does stay.
    #[test]
    fn an_end_says_what_stays_and_what_still_stops() {
        let end_with = |last_look: DrainStatus| {
            let mut observer = leading();
            observer.observe(&one(status("n1")), 1_001);
            observer
                .observe_with_ends(&BTreeMap::new(), &one(last_look), 1_003)
                .pop()
                .unwrap()
                .message
        };
        let mut stopping = status("n1");
        stopping.stopping = vec![workload("web", 0), workload("web", 1)];
        assert_eq!(
            end_with(stopping),
            "drain of n1 ended with 2 replicas still stopping: what was stopping still stops"
        );
        let mut mixed = status("n1");
        mixed.moving = vec![workload("api", 0)];
        mixed.blocked = vec![blocked("db", 0, Blocker::ManagedVolume)];
        mixed.stopping = vec![workload("web", 0)];
        assert_eq!(
            end_with(mixed),
            "drain of n1 ended with 1 replica still to move, 1 replica blocked and 1 replica \
             still stopping: what hadn't moved stays where it is, and what was stopping still \
             stops"
        );
        // A drained node said so already: the end doesn't say it twice.
        let mut observer = leading();
        let mut drained = status("n1");
        drained.phase = DrainPhase::Drained;
        observer.observe(&one(drained.clone()), 1_001);
        let events = observer.observe_with_ends(&BTreeMap::new(), &one(drained), 1_003);
        assert_eq!(changes(&events), ["ended"]);
    }

    /// Job work a drain waits for is counted at the start and named when
    /// it's what's left.
    #[test]
    fn held_job_work_is_counted_and_named() {
        let mut observer = leading();
        let mut draining = status("n1");
        draining.jobs = vec![super::super::drain::HeldJobWork {
            batch_id: 12,
            job: Some("nightly".to_string()),
            chunks: 3,
            requeued: false,
        }];
        let events = observer.observe(&one(draining.clone()), 1_001);
        assert_eq!(
            events[0].message,
            "drain of n1 started: 1 job run holds work there"
        );
        draining.phase = DrainPhase::TimedOut;
        let events = observer.observe(&one(draining), 2_800);
        assert_eq!(
            events[0].message,
            "drain of n1 timed out after 30m with 1 job run still holding work: the node stays \
             cordoned, the moves carry on and nothing blocked was stopped"
        );
        assert_eq!(events[0].details["jobs"], "12 nightly (3 chunks)");
    }

    /// A replica a drain moves cold (`--move-volumes`, #657): waiting for a
    /// move when `at` is `None`, or on move `id` to `target` in `phase`.
    fn cold(
        app: &str,
        ordinal: u32,
        at: Option<(u64, crate::moves::MovePhase, &str)>,
    ) -> ColdMoveWorkload {
        ColdMoveWorkload {
            app: AppId::new(app, "default"),
            ordinal,
            move_id: at.map(|(id, _, _)| crate::moves::MoveId(id)),
            phase: at.map(|(_, phase, _)| phase),
            target: at.map(|(_, _, target)| target.to_string()),
            since_unix_ms: at.map(|_| 1_000_000),
            requested_by: at.map(|_| "drain n1".to_string()),
            cause: at.map(|_| crate::moves::MoveCause::Drain { node: "n1".into() }),
            waiting: at
                .is_none()
                .then(|| crate::cluster::drain::COLD_MOVE_FINDING_A_NODE.to_string()),
            transfer: None,
        }
    }

    /// A replica with no move yet because the council would refuse one,
    /// with the council's reason.
    fn held(app: &str, ordinal: u32, why: &str) -> ColdMoveWorkload {
        ColdMoveWorkload {
            waiting: Some(why.to_string()),
            ..cold(app, ordinal, None)
        }
    }

    /// A move off `n1` that was released: it carried `/data`, and its
    /// tombstone is on the node.
    fn released_move(app: &str, ordinal: u32, id: u64) -> crate::cluster::drain::ReleasedMove {
        crate::cluster::drain::ReleasedMove {
            app: AppId::new(app, "default"),
            ordinal,
            move_id: crate::moves::MoveId(id),
            tombstones: vec![crate::cluster::drain::TombstoneRef {
                node: "n1".into(),
                path: format!("/data.move-tombstone-m{id}-e1"),
            }],
        }
    }

    /// A drain started with `--move-volumes` counts the volume replicas it
    /// will move cold apart from the ones that restart elsewhere, and an
    /// app's own timeline finds the drain through them.
    #[test]
    fn a_drain_that_moves_volumes_says_how_many_replicas_move_cold() {
        let mut observer = leading();
        let mut draining = status("n1");
        draining.moving = vec![workload("web", 0)];
        draining.moving_cold = vec![cold("db", 0, None), cold("db", 1, None)];
        let events = observer.observe(&one(draining), 1_001);
        assert_eq!(changes(&events), ["started"]);
        assert_eq!(
            events[0].message,
            "drain of n1 started: 1 replica to move or wait, 2 replicas to move cold"
        );
        assert_eq!(events[0].details["moving_cold"], "2");
        assert_eq!(events[0].details["workloads"], "db@default,web@default");
    }

    /// What's left when a drain times out names each cold move with its
    /// phase, in the words `relish move status` uses, and says why a
    /// replica has no move yet, in the words `relish drain status` uses:
    /// the council's refusal, or that the leader is finding a node.
    #[test]
    fn a_timeout_names_each_cold_move_left_with_its_phase() {
        use crate::moves::MovePhase;
        let mut observer = leading();
        let mut draining = status("n1");
        draining.moving_cold = vec![
            cold("db", 0, Some((4, MovePhase::SourceFenced, "n3"))),
            cold("queue", 0, None),
            held(
                "web",
                1,
                "app default/web already has 1 replica(s) moving, and may have 1 down at once",
            ),
        ];
        observer.observe(&one(draining.clone()), 1_001);
        draining.phase = DrainPhase::TimedOut;
        let events = observer.observe(&one(draining), 2_800);
        assert_eq!(changes(&events), ["timed_out"]);
        assert_eq!(
            events[0].message,
            "drain of n1 timed out after 30m with 3 replicas still moving cold \
             (default__db-0 to n3, source-fenced; default__queue-0, no move yet: the leader is \
             finding a node to move it to; default__web-1, no move yet: app default/web \
             already has 1 replica(s) moving, and may have 1 down at once): the node stays \
             cordoned, the moves carry on and nothing blocked was stopped"
        );
        assert_eq!(
            events[0].details["moving_cold"],
            "default__db-0 (m4 to n3, source-fenced), default__queue-0 (no move yet: the \
             leader is finding a node to move it to), default__web-1 (no move yet: app \
             default/web already has 1 replica(s) moving, and may have 1 down at once)"
        );
    }

    /// A node isn't drained while a cold move is under way, after its
    /// activation too: only its completion takes it off the drain's list.
    #[test]
    fn a_node_is_drained_only_once_its_cold_moves_completed() {
        use crate::moves::MovePhase;
        let mut observer = leading();
        let mut draining = status("n1");
        draining.moving_cold = vec![cold("db", 0, Some((4, MovePhase::Requested, "n3")))];
        observer.observe(&one(draining.clone()), 1_001);
        for phase in [
            MovePhase::ActivationAuthorised,
            MovePhase::SourceIndependent,
        ] {
            draining.moving_cold = vec![cold("db", 0, Some((4, phase, "n3")))];
            assert!(observer.observe(&one(draining.clone()), 1_010).is_empty());
        }
        draining.moving_cold.clear();
        draining.phase = DrainPhase::Drained;
        let events = observer.observe(&one(draining), 1_042);
        assert_eq!(changes(&events), ["drained"]);
        // The app that moved cold still finds the drain's later events.
        assert_eq!(events[0].details["workloads"], "db@default");
    }

    /// A move that needs recovery never completes by itself, so the drain
    /// can't finish: it says so once, as a warning, with the move to look
    /// at. Once the move is released it no longer holds the drain, and the
    /// drain says nothing more about being stalled.
    #[test]
    fn a_drain_whose_move_needs_recovery_says_it_cannot_finish_once() {
        use crate::moves::MovePhase;
        let mut observer = leading();
        let mut draining = status("n1");
        draining.moving = vec![workload("web", 0)];
        draining.moving_cold = vec![cold(
            "db",
            0,
            Some((4, MovePhase::ActivationAuthorised, "n3")),
        )];
        observer.observe(&one(draining.clone()), 1_001);
        draining.moving_cold = vec![cold("db", 0, Some((4, MovePhase::RecoveryRequired, "n3")))];
        let events = observer.observe(&one(draining.clone()), 1_700);
        assert_eq!(changes(&events), ["stalled"]);
        assert_eq!(events[0].kind, EventKind::Drain);
        assert_eq!(events[0].severity, EventSeverity::Warning);
        assert_eq!(
            events[0].message,
            "drain of n1 can't finish by itself: move m4 of default__db-0 to n3 is \
             recovery-required (relish move status m4)"
        );
        assert_eq!(
            events[0].details["moves"],
            "m4 (default__db-0 to n3, recovery-required)"
        );
        assert!(observer.observe(&one(draining.clone()), 1_701).is_empty());
        // Resolved by hand, it's released: it leaves the drain's cold moves
        // for its `released` list, and the drain, with other work left,
        // has nothing to say.
        draining.moving_cold.clear();
        draining.released = vec![released_move("db", 0, 4)];
        assert!(observer.observe(&one(draining), 1_800).is_empty());
    }

    /// A move off the node that was released doesn't hold the drain, but
    /// the node may hold the replica's last good copy: the drain says so
    /// when the node is drained, as a warning, in the words `relish drain
    /// status` uses, and again when it ends.
    #[test]
    fn a_drained_node_with_a_released_move_says_not_to_wipe_it() {
        use crate::moves::MovePhase;
        let mut observer = leading();
        let mut draining = status("n1");
        draining.moving_cold = vec![cold("db", 0, Some((4, MovePhase::RecoveryRequired, "n3")))];
        observer.observe(&one(draining.clone()), 1_001);
        draining.moving_cold.clear();
        draining.released = vec![released_move("db", 0, 4)];
        draining.phase = DrainPhase::Drained;
        let events = observer.observe(&one(draining.clone()), 1_042);
        assert_eq!(changes(&events), ["drained"]);
        assert_eq!(events[0].severity, EventSeverity::Warning);
        assert_eq!(
            events[0].message,
            "n1 is drained after 42s: it stays cordoned until relish uncordon n1; released \
             default/db replica 0 (move m4): don't wipe n1 until you've checked db#0 has its data \
             elsewhere; its last good copy was set aside as /data.move-tombstone-m4-e1 on n1; \
             `relish volumes` lists it if it's still there"
        );
        assert_eq!(
            events[0].details["released"],
            "m4 (default__db-0; /data.move-tombstone-m4-e1 on n1)"
        );
        assert_eq!(events[0].details["workloads"], "db@default");

        // The record goes with no last look: the end is described from the
        // status seen before it, which still has the released move.
        let events = observer.observe(&BTreeMap::new(), 1_100);
        assert_eq!(changes(&events), ["ended"]);
        assert_eq!(events[0].severity, EventSeverity::Warning);
        assert_eq!(
            events[0].message,
            "drain of n1 ended: the node was drained; released default/db replica 0 (move m4): \
             don't wipe n1 until you've checked db#0 has its data elsewhere; its last good \
             copy was set aside as /data.move-tombstone-m4-e1 on n1; `relish volumes` lists \
             it if it's still there"
        );
        assert_eq!(
            events[0].details["released"],
            "m4 (default__db-0; /data.move-tombstone-m4-e1 on n1)"
        );

        // A node drained with nothing released reads as before.
        let mut observer = leading();
        let mut plain = status("n1");
        observer.observe(&one(plain.clone()), 1_001);
        plain.phase = DrainPhase::Drained;
        let events = observer.observe(&one(plain), 1_042);
        assert_eq!(events[0].severity, EventSeverity::Info);
        assert_eq!(
            events[0].message,
            "n1 is drained after 42s: it stays cordoned until relish uncordon n1"
        );
    }

    /// A drain holds every activated move off its node, whoever asked: a
    /// move the drain didn't ask for says who did, here and in `details`.
    #[test]
    fn a_move_the_drain_did_not_ask_for_says_who_did() {
        use crate::moves::MovePhase;
        let mut observer = leading();
        let mut draining = status("n1");
        let mut alices = cold("web", 0, Some((5, MovePhase::Active, "n2")));
        alices.requested_by = Some("alice".into());
        alices.cause = Some(crate::moves::MoveCause::Operator);
        draining.moving_cold = vec![
            cold("db", 0, Some((4, MovePhase::SourceFenced, "n3"))),
            alices,
        ];
        observer.observe(&one(draining.clone()), 1_001);
        draining.phase = DrainPhase::TimedOut;
        let events = observer.observe(&one(draining.clone()), 2_800);
        assert_eq!(
            events[0].message,
            "drain of n1 timed out after 30m with 2 replicas still moving cold (default__db-0 \
             to n3, source-fenced; default__web-0 to n2, active, requested by alice): the node \
             stays cordoned, the moves carry on and nothing blocked was stopped"
        );
        assert_eq!(
            events[0].details["moving_cold"],
            "default__db-0 (m4 to n3, source-fenced), default__web-0 (m5 to n2, active, \
             requested by alice)"
        );
        // One that needs recovery stalls the drain whoever asked for it.
        draining.moving_cold[1].phase = Some(MovePhase::RecoveryRequired);
        let events = observer.observe(&one(draining), 2_801);
        assert_eq!(changes(&events), ["stalled"]);
        assert_eq!(
            events[0].message,
            "drain of n1 can't finish by itself: move m5 of default__web-0 to n2, requested by \
             alice, is recovery-required (relish move status m5)"
        );
    }

    /// An end with a move waiting for recovery says what it waits for.
    #[test]
    fn an_end_with_a_move_that_needs_recovery_names_the_command() {
        use crate::moves::MovePhase;
        let mut observer = leading();
        let mut draining = status("n1");
        draining.moving_cold = vec![cold("db", 0, Some((4, MovePhase::RecoveryRequired, "n3")))];
        observer.observe(&one(draining.clone()), 1_001);
        let events = observer.observe_with_ends(&BTreeMap::new(), &one(draining), 1_003);
        assert_eq!(
            events.last().unwrap().message,
            "drain of n1 ended with 1 replica still moving cold (default__db-0 to n3, \
             recovery-required): a move that needs recovery still needs a look (relish move \
             status)"
        );
    }

    /// A new leader that finds a drain already stalled doesn't say it again.
    #[test]
    fn a_new_leader_does_not_repeat_that_a_drain_cannot_finish() {
        use crate::moves::MovePhase;
        let mut observer = DrainObserver::default();
        let mut draining = status("n1");
        draining.moving_cold = vec![cold("db", 0, Some((4, MovePhase::RecoveryRequired, "n3")))];
        assert!(observer.observe(&one(draining.clone()), 1_700).is_empty());
        assert!(observer.observe(&one(draining), 1_701).is_empty());
    }

    /// A drain that ends with a cold move under way says the move carries
    /// on: uncordoning a node doesn't cancel it. A replica that never got
    /// a move stays where it is.
    #[test]
    fn an_end_says_cold_moves_under_way_carry_on() {
        use crate::moves::MovePhase;
        let mut observer = leading();
        let mut draining = status("n1");
        draining.moving_cold = vec![cold("db", 0, Some((4, MovePhase::Prepared, "n3")))];
        observer.observe(&one(draining.clone()), 1_001);
        let events = observer.observe_with_ends(&BTreeMap::new(), &one(draining), 1_003);
        assert_eq!(changes(&events), ["ended"]);
        assert_eq!(
            events[0].message,
            "drain of n1 ended with 1 replica still moving cold (default__db-0 to n3, \
             prepared): a cold move under way carries on (relish move status)"
        );

        let mut observer = leading();
        let mut waiting = status("n1");
        waiting.moving_cold = vec![cold("db", 0, None)];
        observer.observe(&one(waiting.clone()), 1_001);
        let events = observer.observe_with_ends(&BTreeMap::new(), &one(waiting), 1_003);
        assert_eq!(
            events[0].message,
            "drain of n1 ended with 1 replica still moving cold (default__db-0, no move yet: \
             the leader is finding a node to move it to): what hadn't moved stays where it is"
        );

        // One the council would refuse to move says why, at the end too.
        let mut observer = leading();
        let mut refused = status("n1");
        refused.moving_cold = vec![held(
            "db",
            0,
            "app default/db is rolling out a new version; move it when the rollout ends",
        )];
        observer.observe(&one(refused.clone()), 1_001);
        let events = observer.observe_with_ends(&BTreeMap::new(), &one(refused), 1_003);
        assert_eq!(
            events[0].message,
            "drain of n1 ended with 1 replica still moving cold (default__db-0, no move yet: \
             app default/db is rolling out a new version; move it when the rollout ends): \
             what hadn't moved stays where it is"
        );
        assert_eq!(
            events[0].details["moving_cold"],
            "default__db-0 (no move yet: app default/db is rolling out a new version; move it \
             when the rollout ends)"
        );
    }

    /// How many of each thing the crowded node below holds.
    const CROWD: u32 = 300;

    /// A draining node with [`CROWD`] of everything a drain waits for, as a
    /// node under the million-jobs load can be.
    fn crowded(node: &str) -> DrainStatus {
        use crate::cluster::drain::{HeldJobWork, RunningChunks};
        let mut crowded = status(node);
        crowded.moving = (0..CROWD).map(|n| workload("web", n)).collect();
        crowded.moving_cold = (0..CROWD)
            .map(|n| {
                cold(
                    "db",
                    n,
                    Some((u64::from(n), crate::moves::MovePhase::Prepared, "n3")),
                )
            })
            .collect();
        crowded.blocked = (0..CROWD)
            .map(|n| blocked("pg", n, Blocker::ManagedVolume))
            .collect();
        crowded.stopping = (0..CROWD).map(|n| workload("old", n)).collect();
        crowded.jobs = (0..CROWD)
            .map(|n| HeldJobWork {
                batch_id: u64::from(n),
                job: Some("nightly".to_string()),
                chunks: 3,
                requeued: false,
            })
            .collect();
        crowded.job_chunks_running = (0..CROWD)
            .map(|n| RunningChunks {
                batch_id: u64::from(n),
                job: Some("hourly".to_string()),
                chunks: 2,
            })
            .collect();
        crowded
    }

    /// `value` names twelve items that contain `item` and then counts the
    /// other 288, in a few hundred bytes.
    #[track_caller]
    fn assert_twelve_and_the_rest(key: &str, value: &str, item: &str) {
        assert_eq!(value.matches(item).count(), 12, "{key}: {value}");
        assert!(value.ends_with(", +288 more"), "{key}: {value}");
        assert!(value.len() < 1_024, "{key} is {} bytes", value.len());
    }

    /// M1 of the review of #3169: the details of a drain's own events are
    /// built by hand, so nothing clipped them. A node with hundreds of
    /// replicas and job runs put every one of them in the events ring. Each
    /// list names twelve and counts the rest, as `workloads` does.
    #[test]
    fn a_crowded_nodes_timeout_and_end_name_twelve_of_each_and_count_the_rest() {
        let mut observer = leading();
        let mut draining = crowded("n1");
        observer.observe(&one(draining.clone()), 1_001);
        draining.phase = DrainPhase::TimedOut;
        let timed_out = observer.observe(&one(draining), 2_800);
        assert_eq!(changes(&timed_out), ["timed_out"]);
        let ended = observer.observe(&BTreeMap::new(), 2_900);
        assert_eq!(changes(&ended), ["ended"]);
        for event in [&timed_out[0], &ended[0]] {
            for (key, item) in [
                ("moving", "default__web-"),
                ("moving_cold", "default__db-"),
                ("blocked", "default__pg-"),
                ("stopping", "default__old-"),
                ("jobs", " nightly (3 chunks)"),
                ("job_chunks_running", " hourly (2 chunks)"),
            ] {
                assert_twelve_and_the_rest(key, &event.details[key], item);
            }
            assert!(
                event.message.len() < 1_024,
                "{} bytes: {}",
                event.message.len(),
                event.message
            );
        }
        // The count is in the sentence, so nothing is lost by the cap.
        assert!(
            timed_out[0].message.contains("300 replicas still to move"),
            "{}",
            timed_out[0].message
        );
    }

    /// The cap is the twelfth name: twelve are all named, and a thirteenth
    /// is counted.
    #[test]
    fn twelve_replicas_are_all_named_and_a_thirteenth_is_counted() {
        for (replicas, last) in [(12, "default__web-11"), (13, "default__web-11, +1 more")] {
            let mut observer = leading();
            let mut draining = status("n1");
            draining.moving = (0..replicas).map(|n| workload("web", n)).collect();
            observer.observe(&one(draining.clone()), 1_001);
            draining.phase = DrainPhase::TimedOut;
            let events = observer.observe(&one(draining), 2_800);
            let moving = &events[0].details["moving"];
            assert!(moving.ends_with(last), "{replicas}: {moving}");
            assert_eq!(moving.matches("default__web-").count(), 12, "{moving}");
        }
    }

    /// M1: a drain stalled on hundreds of moves names twelve, in its
    /// sentence and in `details.moves`.
    #[test]
    fn a_drain_stalled_on_many_moves_names_twelve_and_counts_the_rest() {
        let mut observer = leading();
        let mut draining = status("n1");
        draining.moving_cold = (0..CROWD)
            .map(|n| {
                cold(
                    "db",
                    n,
                    Some((
                        u64::from(n),
                        crate::moves::MovePhase::RecoveryRequired,
                        "n3",
                    )),
                )
            })
            .collect();
        let events = observer.observe(&one(draining), 1_001);
        assert_eq!(changes(&events), ["started", "stalled"]);
        let stalled = &events[1];
        assert_twelve_and_the_rest("moves", &stalled.details["moves"], "default__db-");
        assert_eq!(
            stalled.message.matches(" of default__db-").count(),
            12,
            "{}",
            stalled.message
        );
        assert!(
            stalled
                .message
                .ends_with("is recovery-required and 288 more (relish move status)"),
            "{}",
            stalled.message
        );
        assert!(stalled.message.len() < 1_024, "{}", stalled.message.len());
    }

    /// M1: a drained node with hundreds of released moves says the first
    /// three warnings in full, as `relish drain status` words them, and
    /// counts the rest; `details.released` names twelve.
    #[test]
    fn a_drained_node_with_many_released_moves_says_three_and_counts_the_rest() {
        let mut observer = leading();
        let mut draining = status("n1");
        observer.observe(&one(draining.clone()), 1_001);
        draining.released = (0..CROWD)
            .map(|n| released_move("db", n, u64::from(n)))
            .collect();
        draining.phase = DrainPhase::Drained;
        let drained = observer.observe(&one(draining.clone()), 1_042);
        assert_eq!(changes(&drained), ["drained"]);
        let ended = observer.observe(&BTreeMap::new(), 1_100);
        assert_eq!(changes(&ended), ["ended"]);
        for event in [&drained[0], &ended[0]] {
            assert_twelve_and_the_rest("released", &event.details["released"], "default__db-");
            assert_eq!(
                event
                    .message
                    .matches("; released default/db replica ")
                    .count(),
                3,
                "{}",
                event.message
            );
            assert!(
                event
                    .message
                    .ends_with("; 297 more released moves (see `relish drain status`)"),
                "{}",
                event.message
            );
            assert!(event.message.len() < 1_024, "{}", event.message.len());
        }

        // Three are all said; a fourth is counted, as one move.
        for (released, tail) in [
            (3, "`relish volumes` lists it if it's still there"),
            (4, "; 1 more released move (see `relish drain status`)"),
        ] {
            let mut observer = leading();
            let mut draining = status("n1");
            observer.observe(&one(draining.clone()), 1_001);
            draining.released = (0..released)
                .map(|n| released_move("db", n, u64::from(n)))
                .collect();
            draining.phase = DrainPhase::Drained;
            let events = observer.observe(&one(draining), 1_042);
            assert!(events[0].message.ends_with(tail), "{}", events[0].message);
            assert_eq!(
                events[0]
                    .message
                    .matches("; released default/db replica ")
                    .count(),
                3,
                "{}",
                events[0].message
            );
        }
    }

    // A drain an OS rollout owns (#661). The operator didn't start it and
    // `relish uncordon` doesn't end it, so none of its sentences may send
    // them there.

    /// The drain of `node` that OS rollout `os-3` started, with the
    /// rollout's own half-hour timeout.
    fn rollouts(node: &str) -> DrainStatus {
        let mut status = status(node);
        status.set_by = "OS rollout os-3".to_string();
        status.owner = crate::cluster::drain::DrainOwner::OsRollout {
            rollout_id: "os-3".to_string(),
        };
        status.rollout_hold = Some(RolloutHold::Draining { waits: true });
        status
    }

    /// What an operator would do about their own drain, which is wrong
    /// for a rollout's.
    fn assert_no_operator_advice(events: &[DrainEvent]) {
        for event in events {
            for advice in ["uncordon", "--force"] {
                assert!(!event.message.contains(advice), "{}", event.message);
            }
        }
    }

    #[test]
    fn every_drain_event_says_whose_drain_it_is() {
        let mut observer = leading();
        let started = observer.observe(&one(status("n1")), 1_001);
        assert_eq!(started[0].details["owner"], "operator");
        assert!(!started[0].details.contains_key("rollout_id"));

        let mut observer = leading();
        let mut draining = rollouts("n1");
        draining.moving = vec![workload("web", 0)];
        let started = observer.observe(&one(draining.clone()), 1_001);
        draining.phase = DrainPhase::TimedOut;
        draining.rollout_hold = Some(RolloutHold::Stalled);
        let timed_out = observer.observe(&one(draining.clone()), 2_800);
        draining.rollout_hold = None;
        let ended = observer.observe_with_ends(&BTreeMap::new(), &one(draining), 2_900);
        for event in [&started[0], &timed_out[0], &ended[0]] {
            assert_eq!(event.details["owner"], "os_rollout", "{}", event.message);
            assert_eq!(event.details["rollout_id"], "os-3");
            assert_eq!(event.details["set_by"], "OS rollout os-3");
        }
        // How the rollout holds the node, for a program: the pause is in
        // the rollout's record, and the event says it was read.
        assert_eq!(started[0].details["rollout_hold"], "draining");
        assert_eq!(timed_out[0].details["rollout_hold"], "stalled");
        assert!(!ended[0].details.contains_key("rollout_hold"));
    }

    fn waiting(app: &str, ordinal: u32) -> crate::cluster::drain::WaitingWorkload {
        crate::cluster::drain::WaitingWorkload {
            app: AppId::new(app, "default"),
            ordinal,
            reason: crate::meat::types::UnplacedReason::NoLabelMatch.into(),
            required: vec!["x=yes".to_string()],
        }
    }

    /// #3218: the scheduler's verdict comes a pass after the drain starts,
    /// so the replicas read as moving first. Once no node can take their
    /// replacement, one decision says so, with why, and it's said once.
    #[test]
    fn replicas_no_node_can_take_are_one_decision_said_once() {
        let mut observer = leading();
        let mut draining = status("n1");
        draining.moving = vec![workload("web", 0), workload("web", 1)];
        observer.observe(&one(draining.clone()), 1_001);
        draining.moving.clear();
        draining.waiting = vec![waiting("web", 0), waiting("web", 1)];
        let events = observer.observe(&one(draining.clone()), 1_002);
        assert_eq!(changes(&events), ["placement.drain_waiting"]);
        let decision = &events[0];
        assert_eq!(decision.severity, EventSeverity::Warning);
        assert_eq!(decision.app, Some(AppId::new("web", "default")));
        assert_eq!(
            decision.message,
            "default/web holds the drain of n1: no node can take a replacement for \
             default__web-0 and default__web-1 (no ready node has its required labels \
             (x=yes)), so they stay until a node can, or until --force or uncordon"
        );
        assert_eq!(decision.details["draining"], "n1");
        assert_eq!(decision.details["reason"], "no_label_match");
        assert_eq!(decision.details["required"], "x=yes");
        assert_eq!(
            decision.details["waiting"],
            "default__web-0, default__web-1"
        );
        assert!(observer.observe(&one(draining.clone()), 1_003).is_empty());

        // What's left when it times out counts them as what they are.
        draining.phase = DrainPhase::TimedOut;
        let timed_out = observer.observe(&one(draining), 2_800);
        assert!(
            timed_out[0]
                .message
                .contains("2 replicas with no node to move to"),
            "{}",
            timed_out[0].message
        );
        assert!(
            !timed_out[0].message.contains("--force"),
            "{}",
            timed_out[0].message
        );
        assert_eq!(
            timed_out[0].details["waiting"],
            "default__web-0, default__web-1"
        );
    }

    /// #3227: forcing the drain once the replicas wait stops them. The
    /// decision says they were stopped for want of a node, with the
    /// scheduler's reason, and that their app now runs short; the drain's
    /// own lines never say their data was left anywhere.
    #[test]
    fn forcing_a_drain_stops_the_replicas_no_node_can_take_and_says_the_app_runs_short() {
        let mut observer = leading();
        let mut draining = status("n1");
        draining.waiting = vec![waiting("web", 0), waiting("web", 1)];
        observer.observe(&one(draining.clone()), 1_001);

        let mut forced = draining.clone();
        forced.set_by = "bob".to_string();
        forced.started_at_unix_secs = 1_100;
        forced.deadline_unix_secs = 1_100 + 600;
        forced.force = true;
        forced.waiting.clear();
        forced.stopping = vec![workload("web", 0), workload("web", 1)];
        forced.stopped = [0, 1]
            .into_iter()
            .map(|ordinal| ForcedStop {
                app: AppId::new("web", "default"),
                ordinal,
                blocker: Blocker::NoNode,
                reason: Some(crate::meat::types::UnplacedReason::NoLabelMatch),
                replicas_at_stop: 1,
            })
            .collect();
        let events = observer.observe(&one(forced.clone()), 1_101);
        assert_eq!(changes(&events), ["started", "placement.drain_forced"]);
        assert_eq!(
            events[0].message,
            "drain of n1 started again, forced: 2 replicas to stop where they are"
        );
        let stop = &events[1];
        assert_eq!(stop.severity, EventSeverity::Warning);
        assert_eq!(stop.app, Some(AppId::new("web", "default")));
        assert_eq!(
            stop.message,
            "forced drain of n1 stops default__web-0 and default__web-1, which no other \
             node can take (no ready node has its required labels): default/web runs 2 \
             replicas short until uncordon"
        );
        assert_eq!(
            stop.details,
            BTreeMap::from([
                ("rule".to_string(), "placement.drain_forced".to_string()),
                ("blocker".to_string(), "no_node".to_string()),
                ("reason".to_string(), "no_label_match".to_string()),
                ("draining".to_string(), "n1".to_string()),
                (
                    "stopped".to_string(),
                    "default__web-0 on n1, default__web-1 on n1".to_string()
                ),
            ])
        );

        forced.stopping.clear();
        forced.phase = DrainPhase::Drained;
        // One replica of a volume app was stopped too.
        forced.stopped.push(ForcedStop {
            app: AppId::new("db", "default"),
            ordinal: 0,
            blocker: Blocker::ManagedVolume,
            reason: None,
            replicas_at_stop: 1,
        });
        let events = observer.observe(&one(forced.clone()), 1_160);
        let drained = events
            .iter()
            .find(|event| event.details.get("change").map(String::as_str) == Some("drained"));
        assert_eq!(
            drained.unwrap().message,
            "n1 is drained after 1m: 1 replica stopped by --force with its data left in \
             place and 2 with no node to take them; it stays cordoned until relish uncordon n1"
        );
        let ended = observer.observe(&BTreeMap::new(), 1_170);
        assert_eq!(
            ended[0].message,
            "drain of n1 ended: the node was drained; the 3 replicas it stopped by --force \
             start again"
        );
    }

    /// #3227: with only replicas no node could take stopped, the drained
    /// line says so and nothing about data.
    #[test]
    fn a_drained_node_says_what_force_stopped_for_want_of_a_node() {
        let mut observer = leading();
        let mut drained = status("n1");
        drained.force = true;
        drained.phase = DrainPhase::Drained;
        drained.stopped = vec![ForcedStop {
            app: AppId::new("web", "default"),
            ordinal: 0,
            blocker: Blocker::NoNode,
            reason: Some(crate::meat::types::UnplacedReason::NoRoom),
            replicas_at_stop: 1,
        }];
        let events = observer.observe(&one(drained), 1_060);
        let said = events
            .iter()
            .find(|event| event.details.get("change").map(String::as_str) == Some("drained"));
        assert_eq!(
            said.unwrap().message,
            "n1 is drained after 1m: 1 replica stopped by --force with no node to take it; \
             it stays cordoned until relish uncordon n1"
        );
    }

    /// #3227: `--force` stops what waits when it runs. A replica that
    /// comes to wait on a drain already forced isn't stopped, and its
    /// decision says what would stop it.
    #[test]
    fn a_replica_that_waits_on_a_forced_drain_says_to_force_again() {
        let mut observer = leading();
        let mut forced = status("n1");
        forced.force = true;
        forced.moving = vec![workload("web", 0)];
        observer.observe(&one(forced.clone()), 1_001);
        forced.moving.clear();
        forced.waiting = vec![waiting("web", 0)];
        let events = observer.observe(&one(forced), 1_002);
        assert_eq!(changes(&events), ["placement.drain_waiting"]);
        assert_eq!(
            events[0].message,
            "default/web holds the drain of n1: no node can take a replacement for \
             default__web-0 (no ready node has its required labels (x=yes)), so it stays \
             until a node can, or until --force is run again or uncordon"
        );
    }

    /// Before the scheduler's first pass has recorded which replicas no
    /// node can take, the start can't tell moving from waiting, so it says
    /// "to move or wait". Once the pass has sorted them, it says which.
    #[test]
    fn a_start_after_the_pass_sorted_its_replicas_says_which_move_and_which_wait() {
        let mut observer = leading();
        let mut draining = status("n1");
        draining.moving = vec![workload("api", 0)];
        draining.waiting = vec![waiting("web", 0)];
        let events = observer.observe(&one(draining), 1_001);
        assert_eq!(
            events[0].message,
            "drain of n1 started: 1 replica to move, 1 replica with no node to move to"
        );
    }

    /// #3218: an OS rollout's drain says the same, without an operator's
    /// ways on.
    #[test]
    fn a_rollouts_drain_with_a_replica_no_node_can_take_offers_no_operator_advice() {
        let mut observer = leading();
        let mut draining = rollouts("n1");
        draining.waiting = vec![waiting("web", 0)];
        let events = observer.observe(&one(draining), 1_001);
        assert_eq!(changes(&events), ["started", "placement.drain_waiting"]);
        assert_eq!(
            events[0].message,
            "drain of n1 for OS rollout os-3 started: 1 replica with no node to move to"
        );
        assert_eq!(
            events[1].message,
            "default/web holds the drain of n1 for OS rollout os-3: no node can take a \
             replacement for default__web-0 (no ready node has its required labels \
             (x=yes)), so it stays until a node can (relish os status)"
        );
        assert_eq!(
            events[1].severity,
            EventSeverity::Info,
            "the rollout decides"
        );
        assert_no_operator_advice(&events);
    }

    /// The review of #3236 (L3): the decision is said once per replica
    /// while it waits. A verdict that changes is the same wait; a replica
    /// that starts moving and then waits again is a new one.
    #[test]
    fn a_wait_is_said_again_only_after_the_replica_moved_in_between() {
        let mut observer = leading();
        let mut draining = status("n1");
        draining.waiting = vec![waiting("web", 0)];
        let first = observer.observe(&one(draining.clone()), 1_001);
        assert_eq!(changes(&first), ["started", "placement.drain_waiting"]);

        // The scheduler's verdict changes: still the same wait.
        draining.waiting[0].reason = crate::meat::types::UnplacedReason::NoRoom.into();
        draining.waiting[0].required.clear();
        assert!(observer.observe(&one(draining.clone()), 1_002).is_empty());

        // A node that can take it turns up, and the replica moves.
        draining.moving = vec![workload("web", 0)];
        draining.waiting.clear();
        let moving = observer.observe(&one(draining.clone()), 1_003);
        assert!(
            !changes(&moving).contains(&"placement.drain_waiting"),
            "{:?}",
            changes(&moving)
        );

        // That node goes again before the move finishes: a new wait.
        draining.moving.clear();
        draining.waiting = vec![waiting("web", 0)];
        let again = observer.observe(&one(draining), 1_004);
        assert_eq!(changes(&again), ["placement.drain_waiting"]);
    }

    #[test]
    fn a_rollouts_drain_says_which_rollout_started_it() {
        let mut observer = leading();
        let mut draining = rollouts("n1");
        draining.moving = vec![workload("web", 0), workload("web", 2)];
        draining.blocked = vec![blocked("db", 0, Blocker::ManagedVolume)];
        let events = observer.observe(&one(draining), 1_001);
        assert_eq!(changes(&events), ["started", "placement.drain_blocked"]);
        assert_eq!(
            events[0].message,
            "drain of n1 for OS rollout os-3 started: 2 replicas to move or wait, 1 replica blocked"
        );
        assert_no_operator_advice(&events);
    }

    /// A rollout never moves a volume app and never waits for one
    /// (`os::rollout`): the replica rides the reboot. Its decision says
    /// that, not "until --force or uncordon".
    #[test]
    fn a_replica_a_rollouts_drain_cannot_move_stays_through_the_reboot() {
        let mut observer = leading();
        let mut draining = rollouts("n1");
        draining.blocked = vec![
            blocked("db", 0, Blocker::ManagedVolume),
            blocked("db", 1, Blocker::ManagedVolume),
        ];
        let events = observer.observe(&one(draining), 1_001);
        let decision = &events[1];
        assert_eq!(decision.details["rule"], "placement.drain_blocked");
        assert_eq!(decision.severity, EventSeverity::Info);
        assert_eq!(
            decision.message,
            "default/db stays on n1 through the reboot of OS rollout os-3: default__db-0 and \
             default__db-1 keep their data in a managed volume there, so the drain doesn't \
             move them and the rollout doesn't wait for them"
        );
        assert_no_operator_advice(&events);
    }

    #[test]
    fn a_node_drained_for_a_rollout_says_the_rollout_reboots_and_uncordons_it() {
        let mut observer = leading();
        let mut draining = rollouts("n1");
        draining.moving = vec![workload("web", 0)];
        observer.observe(&one(draining.clone()), 1_001);
        draining.moving.clear();
        draining.phase = DrainPhase::Drained;
        let events = observer.observe(&one(draining), 1_120);
        assert_eq!(changes(&events), ["drained"]);
        assert_eq!(
            events[0].message,
            "n1 is drained after 2m for OS rollout os-3: the rollout updates and reboots it, \
             and uncordons it after (relish os status)"
        );
        assert!(!events[0].message.contains("relish uncordon"));
        assert_eq!(events[0].severity, EventSeverity::Info);
    }

    /// The rollout pauses on a node whose drain runs out of time with work
    /// it waits for (`os::rollout::step`), and the pause is in the
    /// rollout's record. The timeline says "paused" once the record does,
    /// not when the drain's own clock runs out: until then the rollout may
    /// still tell the node to update instead.
    #[test]
    fn a_rollouts_drain_that_times_out_says_paused_once_the_rollout_has() {
        let mut observer = leading();
        let mut draining = rollouts("n1");
        draining.moving = vec![workload("web", 0)];
        observer.observe(&one(draining.clone()), 1_001);
        draining.phase = DrainPhase::TimedOut;
        assert!(
            observer.observe(&one(draining.clone()), 2_800).is_empty(),
            "the rollout hasn't acted on the timeout yet"
        );
        draining.rollout_hold = Some(RolloutHold::Stalled);
        let events = observer.observe(&one(draining.clone()), 2_801);
        assert_eq!(changes(&events), ["timed_out"]);
        assert_eq!(events[0].severity, EventSeverity::Warning);
        assert_eq!(
            events[0].message,
            "drain of n1 for OS rollout os-3 timed out after 30m with 1 replica still to move: \
             the rollout paused on it; the node stays cordoned and its drain carries on \
             (relish os status)"
        );
        assert_no_operator_advice(&events);
        assert!(observer.observe(&one(draining), 2_802).is_empty(), "once");
    }

    /// Review round 2, F1: a leader that takes over while the rollout
    /// hasn't acted on the timeout yet (which lasts as long as the council
    /// can't spare the node) finds a timed-out drain nobody has recorded.
    /// It mustn't take that as said: when the rollout pauses, it says so.
    #[test]
    fn a_new_leader_still_records_a_timeout_its_predecessor_held_back() {
        let mut observer = DrainObserver::default();
        let mut draining = rollouts("n1");
        draining.moving = vec![workload("web", 0)];
        draining.phase = DrainPhase::TimedOut;
        assert!(observer.observe(&one(draining.clone()), 2_800).is_empty());
        draining.rollout_hold = Some(RolloutHold::Stalled);
        let events = observer.observe(&one(draining.clone()), 2_801);
        assert_eq!(changes(&events), ["timed_out"]);
        assert!(observer.observe(&one(draining), 2_802).is_empty(), "once");

        // One the predecessor did record (the rollout had paused) is
        // still taken as said.
        let mut observer = DrainObserver::default();
        let mut stalled = rollouts("n1");
        stalled.phase = DrainPhase::TimedOut;
        stalled.rollout_hold = Some(RolloutHold::Stalled);
        assert!(observer.observe(&one(stalled.clone()), 2_800).is_empty());
        assert!(observer.observe(&one(stalled), 2_801).is_empty());
    }

    /// Review of #3196, H1: the move finishes at minute 31, and the
    /// rollout stays paused until someone resumes it. The node reading as
    /// drained mustn't say the rollout reboots it: nothing happens until
    /// `relish os resume`.
    #[test]
    fn a_node_that_drains_after_the_rollout_paused_on_it_says_the_rollout_is_still_paused() {
        let mut observer = leading();
        let mut draining = rollouts("n1");
        draining.moving = vec![workload("web", 0)];
        observer.observe(&one(draining.clone()), 1_001);
        draining.phase = DrainPhase::TimedOut;
        draining.rollout_hold = Some(RolloutHold::Stalled);
        observer.observe(&one(draining.clone()), 2_800);
        draining.moving.clear();
        draining.phase = DrainPhase::Drained;
        let events = observer.observe(&one(draining), 2_860);
        assert_eq!(changes(&events), ["drained"]);
        assert_eq!(events[0].severity, EventSeverity::Warning);
        assert_eq!(
            events[0].message,
            "n1 is drained after 31m for OS rollout os-3, but the rollout paused on it when \
             its drain timed out and stays paused: relish os resume carries on with the \
             update (relish os status)"
        );
        assert!(
            !events[0].message.contains("reboots"),
            "{}",
            events[0].message
        );
        assert_no_operator_advice(&events);
    }

    /// Review of #3196, M1: a node that's updating stops reporting, so its
    /// drain reads as waiting for a report, and the reboot can outlast the
    /// drain's timeout. The rollout is running, not paused: an info line.
    #[test]
    fn a_rollouts_drain_that_times_out_while_the_node_updates_is_no_warning() {
        let mut observer = leading();
        let mut draining = rollouts("n1");
        draining.blocked = vec![blocked("db", 0, Blocker::ManagedVolume)];
        observer.observe(&one(draining.clone()), 1_001);
        draining.rollout_hold = Some(RolloutHold::Updating);
        draining.awaiting_report = true;
        assert!(observer.observe(&one(draining.clone()), 1_100).is_empty());
        draining.phase = DrainPhase::TimedOut;
        let events = observer.observe(&one(draining), 2_800);
        assert_eq!(changes(&events), ["timed_out"]);
        assert_eq!(events[0].severity, EventSeverity::Info);
        assert_eq!(
            events[0].message,
            "drain of n1 for OS rollout os-3 timed out after 30m with 1 replica blocked: the \
             rollout is updating the node and no longer waits on its drain (relish os status)"
        );
        assert!(
            !events[0].message.contains("pause"),
            "{}",
            events[0].message
        );
    }

    /// `relish os resume --skip-drain`: the rollout reboots the node
    /// without waiting, so its drain's timeout pauses nothing.
    #[test]
    fn a_skipped_drain_that_times_out_says_the_rollout_was_told_not_to_wait() {
        let mut observer = leading();
        let mut draining = rollouts("n1");
        draining.rollout_hold = Some(RolloutHold::Draining { waits: false });
        draining.moving = vec![workload("web", 0)];
        observer.observe(&one(draining.clone()), 1_001);
        draining.phase = DrainPhase::TimedOut;
        let events = observer.observe(&one(draining), 2_800);
        assert_eq!(changes(&events), ["timed_out"]);
        assert_eq!(events[0].severity, EventSeverity::Info);
        assert_eq!(
            events[0].message,
            "drain of n1 for OS rollout os-3 timed out after 30m with 1 replica still to move: \
             the rollout was told not to wait on this drain (--skip-drain) and reboots the \
             node with what's left (relish os status)"
        );
    }

    /// A node that turns out drained while it's updating (its last replica
    /// stopped as it went down) isn't about to be rebooted: it is being.
    #[test]
    fn a_node_that_reads_drained_while_it_updates_says_the_rollout_is_updating_it() {
        let mut observer = leading();
        let mut draining = rollouts("n1");
        draining.stopping = vec![workload("web", 0)];
        observer.observe(&one(draining.clone()), 1_001);
        draining.stopping.clear();
        draining.phase = DrainPhase::Drained;
        draining.rollout_hold = Some(RolloutHold::Updating);
        let events = observer.observe(&one(draining), 1_120);
        assert_eq!(
            events[0].message,
            "n1 is drained after 2m for OS rollout os-3: the rollout is updating it, and \
             uncordons it after (relish os status)"
        );
    }

    /// Review of #3196, L1, checked: `relish os resume` gives the stalled
    /// node's drain to the new run in one council entry, so the record is
    /// replaced, never gone. The timeline says "started again" under the
    /// new id, and no `ended` at all.
    #[test]
    fn a_resumed_rollouts_drain_starts_again_and_the_old_one_records_no_end() {
        let mut observer = leading();
        let mut stalled = rollouts("n1");
        stalled.moving = vec![workload("web", 0)];
        stalled.phase = DrainPhase::TimedOut;
        stalled.rollout_hold = Some(RolloutHold::Stalled);
        observer.observe(&one(stalled.clone()), 2_800);
        let mut resumed = stalled;
        resumed.owner = crate::cluster::drain::DrainOwner::OsRollout {
            rollout_id: "os-3-retry".to_string(),
        };
        resumed.set_by = "OS rollout os-3-retry".to_string();
        resumed.started_at_unix_secs = 5_000;
        resumed.deadline_unix_secs = 6_800;
        resumed.phase = DrainPhase::Draining;
        resumed.rollout_hold = Some(RolloutHold::Draining { waits: true });
        let events = observer.observe(&one(resumed), 5_001);
        assert_eq!(changes(&events), ["started"]);
        assert_eq!(
            events[0].message,
            "drain of n1 for OS rollout os-3-retry started again: 1 replica to move or wait"
        );
    }

    #[test]
    fn a_rollouts_drain_that_ends_says_the_rollout_let_go_of_the_node() {
        let mut observer = leading();
        let mut draining = rollouts("n1");
        draining.blocked = vec![blocked("db", 0, Blocker::ManagedVolume)];
        observer.observe(&one(draining), 1_001);
        let ended = observer.observe(&BTreeMap::new(), 1_300);
        assert_eq!(changes(&ended), ["ended"]);
        assert_eq!(
            ended[0].message,
            "drain of n1 for OS rollout os-3 ended with 1 replica blocked: what hadn't moved \
             stays where it is; the rollout no longer holds the node (relish os status)"
        );

        let mut observer = leading();
        let mut drained = rollouts("n1");
        drained.phase = DrainPhase::Drained;
        observer.observe(&one(drained), 1_001);
        let ended = observer.observe(&BTreeMap::new(), 1_300);
        assert_eq!(
            ended[0].message,
            "drain of n1 for OS rollout os-3 ended: the node was drained; the rollout no \
             longer holds the node (relish os status)"
        );
        assert_no_operator_advice(&ended);
    }

    /// A rollout's drain ends after the node's reboot. A last look that
    /// finds the node empty then mustn't say the rollout "reboots it": the
    /// end says the node was drained.
    #[test]
    fn a_rollouts_drain_found_drained_only_at_its_end_is_not_announced_late() {
        let mut observer = leading();
        let mut draining = rollouts("n1");
        draining.moving = vec![workload("web", 0)];
        observer.observe(&one(draining.clone()), 1_001);
        draining.moving.clear();
        draining.phase = DrainPhase::Drained;
        let events = observer.observe_with_ends(&BTreeMap::new(), &one(draining), 1_300);
        assert_eq!(changes(&events), ["ended"]);
        assert!(
            events[0].message.contains("the node was drained"),
            "{}",
            events[0].message
        );
    }

    /// `relish drain` on a node a rollout is draining makes the drain the
    /// operator's, and a rollout takes a node whose operator drain ended.
    /// Either way it's another drain, even with the same start, timeout
    /// and name: an operator's principal can be any text.
    #[test]
    fn an_operators_drain_and_a_rollouts_on_one_node_are_two_drains() {
        let mut observer = leading();
        let rollout = rollouts("n1");
        observer.observe(&one(rollout.clone()), 1_001);
        let mut operator = rollout.clone();
        operator.owner = crate::cluster::drain::DrainOwner::Operator;
        let events = observer.observe(&one(operator), 1_002);
        assert_eq!(changes(&events), ["started"]);
        assert_eq!(
            events[0].message,
            "drain of n1 started again: nothing to move"
        );
        assert_eq!(events[0].details["owner"], "operator");

        // The same rollout's drain, seen again, is one drain.
        let mut observer = leading();
        observer.observe(&one(rollout.clone()), 1_001);
        assert!(observer.observe(&one(rollout), 1_002).is_empty());
    }
}
