//! What a move leaves in the incident timeline (#659).
//!
//! A cold move (#657) is a record in the council that walks through its
//! phases. `relish move status` shows where it stands now; this module
//! records that it got there, so `relish timeline` can tell the story
//! afterwards: who asked for it, that it activated, and how it ended.
//!
//! Nothing here is stored. Like [`DrainObserver`](super::drain_events::DrainObserver),
//! [`MoveObserver`] lives in the leader's scheduling loop and compares the
//! council's [`Moves`] with what it saw a tick before. Each difference
//! becomes a [`MoveEvent`] in the leader's events ring.
//!
//! A move only ever goes forwards, and its record says how far it has got,
//! so the observer can catch up without guessing: a move it first sees
//! already activated was requested and did activate, and it says both. What
//! it never does is repeat itself or speak for another leader:
//!
//! - A new leader's first look only remembers what it finds. The moves
//!   already there were recorded by the leader before it, as far as they
//!   had got; from then on this leader records what changes.
//! - The phases between the ones named here (`prepared`, `source-fenced`,
//!   `state-ready`, `active`, `source-independent`) leave no event. `relish
//!   move status` shows them while they last.
//! - The council keeps the last [`FINISHED_MOVES_KEPT`](crate::moves::types::FINISHED_MOVES_KEPT)
//!   moves that completed, were cancelled or were released (never one
//!   that waits for recovery). One that ended and was forgotten between
//!   two ticks leaves no ending here; that takes fifty moves ending in one
//!   second. A record that has gone is dropped from the observer's memory
//!   without a word.
//! - The events live in the leader's ring, in memory, like a drain's.
//! - That holds within one leader. A deposed leader that hasn't noticed
//!   yet can record a change the new leader records too, as with a drain's
//!   events ([`super::drain_events`]).
//!
//! Two decisions are recorded beside the phases, because the leader makes
//! them and a reader may ask why: the target it chose for a drain's move
//! (`placement.move_target`), and that it found none
//! (`placement.move_no_target`). An operator's `relish move --to` names its
//! own target, so it has no decision to explain.
//!
//! Every sentence a person reads about a move in the timeline is written in
//! this file. The phases are named as `relish move status` names them
//! ([`MovePhase::as_str`]), here, in a drain's events and in `relish wtf`.

use std::collections::{BTreeMap, BTreeSet};

use super::drain::{ColdMoveWait, TargetChoice};
use super::drain_events::{CHANGE_KEY, capped, capped_words, count, duration_words, instance};
use crate::bun::decisions::Decision;
use crate::bun::events::{EventKind, EventSeverity};
use crate::meat::types::AppId;
use crate::moves::{MoveCause, MoveId, MovePhase, MoveRecord, Moves, Replica};

/// The longest reason a move event quotes, in bytes: what a timeline
/// entry's detail may hold. A reason can come from a node's report, so it
/// isn't trusted to be short.
const REASON_BYTES_MAX: usize = crate::bun::decisions::EVIDENCE_VALUE_BYTES_MAX;

/// One thing to record about a move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveEvent {
    /// `Move` for the move's own life, `Placement` for the leader's choice
    /// of a target.
    pub kind: EventKind,
    /// The move's source, for every event of its life, so they read in
    /// order beside its drain's. For a decision, the draining node.
    pub node: String,
    /// The app whose replica moves.
    pub app: AppId,
    /// How much it matters.
    pub severity: EventSeverity,
    /// What happened, in words.
    pub message: String,
    /// The machine-readable facts, and the decision's rule when it's one.
    pub details: BTreeMap<String, String>,
}

/// What the leader last saw of one move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seen {
    phase: MovePhase,
    /// Whether its activation has been recorded. A move that needs
    /// recovery or was released got past activation too, and by then its
    /// phase no longer says whether this leader recorded that.
    said_activated: bool,
    /// Whether its wait for its home's writer lease has been recorded
    /// (#2114).
    said_lease_wait: bool,
}

/// The leader's memory of the cluster's moves between two ticks.
#[derive(Debug, Default)]
pub struct MoveObserver {
    /// `None` until this leader first looks.
    seen: Option<BTreeMap<MoveId, Seen>>,
    /// The replicas a drain wants to move that had no node to go to, by
    /// draining node; `None` until this leader first plans.
    waiting: Option<BTreeSet<(String, Replica)>>,
}

impl MoveObserver {
    /// Forget everything: this node no longer leads.
    pub fn forget(&mut self) {
        self.seen = None;
        self.waiting = None;
    }

    /// What changed in `moves` since the last look, and remember it.
    pub fn observe(&mut self, moves: &Moves) -> Vec<MoveEvent> {
        let Some(seen) = self.seen.as_mut() else {
            // The first look as leader: the previous leader recorded how
            // each move got to where it is.
            let seeded = moves
                .records
                .values()
                .map(|record| {
                    let seen = Seen {
                        phase: record.phase,
                        said_activated: record.phase.past_activation(),
                        said_lease_wait: lease_until(record).is_some(),
                    };
                    (record.id, seen)
                })
                .collect();
            self.seen = Some(seeded);
            return Vec::new();
        };
        let mut events = Vec::new();
        let mut next = BTreeMap::new();
        for record in moves.records.values() {
            let before = seen.get(&record.id).copied();
            let mut said_activated = before.is_some_and(|before| before.said_activated);
            if before.is_none() && record.mode == crate::moves::MoveMode::Failover {
                // A failover is requested and activated in one entry: one
                // event says both, with what it lost.
                said_activated = true;
                events.push(failover_event(record));
            } else if before.is_none() {
                events.push(requested_event(record));
            }
            if !said_activated && record.phase.past_activation() {
                said_activated = true;
                events.push(activated_event(record));
            }
            let mut said_lease_wait = before.is_some_and(|before| before.said_lease_wait);
            if !said_lease_wait && let Some(until) = lease_until(record) {
                said_lease_wait = true;
                events.push(lease_wait_event(record, until));
            }
            if before.is_none_or(|before| before.phase != record.phase) {
                events.extend(ending_event(record));
            }
            next.insert(
                record.id,
                Seen {
                    phase: record.phase,
                    said_activated,
                    said_lease_wait,
                },
            );
        }
        // A move the council has forgotten is forgotten here too.
        *seen = next;
        events
    }

    /// Record each replica in `waiting`, the replicas a drain should move
    /// cold that wait this pass, that has no node to go to and hadn't the
    /// last time this leader planned. One decision per wait: a replica
    /// that keeps waiting says so once. The first plan as leader only
    /// remembers.
    ///
    /// A replica that has a node to go to and waits because the council
    /// would refuse its move ([`ColdMoveWait::target`] is a node) isn't a
    /// "no target" decision, and nothing is recorded for it: the leader's
    /// log has the reason.
    pub fn observe_waiting(&mut self, waiting: &[ColdMoveWait]) -> Vec<MoveEvent> {
        let no_target = || waiting.iter().filter(|wait| wait.target.is_none());
        let now: BTreeSet<(String, Replica)> = no_target()
            .map(|wait| (wait.draining.clone(), wait.replica.clone()))
            .collect();
        let Some(before) = self.waiting.replace(now) else {
            return Vec::new();
        };
        no_target()
            .filter(|wait| !before.contains(&(wait.draining.clone(), wait.replica.clone())))
            .map(no_target_event)
            .collect()
    }
}

/// `reason`, cut at a character boundary to fit [`REASON_BYTES_MAX`] with
/// the `…` that marks the cut.
fn clipped(reason: &str) -> String {
    if reason.len() <= REASON_BYTES_MAX {
        return reason.to_string();
    }
    let mut end = REASON_BYTES_MAX - '…'.len_utf8();
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &reason[..end])
}

/// Who asked for a move, in words: the name it was requested under, or
/// `the drain of node-2` for one the leader requested for a drain.
fn asked_by(record: &MoveRecord) -> String {
    match &record.cause {
        MoveCause::Drain { node } => format!("the drain of {node}"),
        MoveCause::Failover { automatic: true } => "the leader".to_string(),
        MoveCause::Operator | MoveCause::Failover { automatic: false } => {
            record.requested_by.clone()
        }
    }
}

/// The replica a move carries, by its instance name.
fn replica_name(replica: &Replica) -> String {
    instance(&replica.app, replica.ordinal)
}

/// The details every event of a move's own life carries.
fn life_details(change: &str, record: &MoveRecord) -> BTreeMap<String, String> {
    let app = &record.replica.app;
    let mut details = BTreeMap::from([
        (CHANGE_KEY.to_string(), change.to_string()),
        ("move".to_string(), record.id.to_string()),
        ("replica".to_string(), replica_name(&record.replica)),
        ("source".to_string(), record.source.0.clone()),
        ("target".to_string(), record.target.0.clone()),
        ("phase".to_string(), record.phase.as_str().to_string()),
        ("requested_by".to_string(), record.requested_by.clone()),
        (
            "workloads".to_string(),
            crate::bun::decisions::workload(&app.name, &app.namespace),
        ),
    ]);
    if let MoveCause::Drain { node } = &record.cause {
        details.insert("drain".to_string(), node.clone());
    }
    if let Some(reason) = &record.reason {
        details.insert("reason".to_string(), clipped(reason));
    }
    if let Some(phase) = record.stopped_in {
        details.insert("stopped_in".to_string(), phase.as_str().to_string());
    }
    if let Some(restore) = &record.restore {
        details.insert("mode".to_string(), "restore".to_string());
        details.insert("from".to_string(), clipped(&restore.from));
        if let Some(failure) = &restore.failure {
            details.insert("failure".to_string(), failure.clone());
        }
        if let Some(off) = &restore.home_off {
            details.insert("node_is_off".to_string(), off.clone());
        }
        if restore.app_stopped {
            details.insert("app_stopped".to_string(), "true".to_string());
        }
    }
    details
}

/// What a move is called in its events: a restore is one too (#2115).
fn noun(record: &MoveRecord) -> &'static str {
    if record.is_restore() {
        "restore"
    } else {
        "move"
    }
}

fn life_event(
    change: &str,
    record: &MoveRecord,
    severity: EventSeverity,
    message: String,
) -> MoveEvent {
    // Always the source: the merged timeline orders one second's events by
    // node and then by sequence, and a drain's events are under the node it
    // drains, so its move's events sort among them in the order they
    // happened. The target is in the message and the details.
    let node = &record.source;
    MoveEvent {
        kind: EventKind::Move,
        node: node.0.clone(),
        app: record.replica.app.clone(),
        severity,
        message,
        details: life_details(change, record),
    }
}

/// The request: who asked, and where the replica goes from and to.
fn requested_event(record: &MoveRecord) -> MoveEvent {
    let volumes = match (record.carries_volumes, record.volumes.len()) {
        (false, _) => String::new(),
        (true, 0 | 1) => ", with its volume".to_string(),
        (true, several) => format!(", with its {several} volumes"),
    };
    // TODO(#3475): a scoped token reads the store's URL here, and in `from`, in its own events.
    let message = match &record.restore {
        Some(restore) => format!(
            "restore {} requested by {}: {} from the archives in {} to {}{volumes}, replacing \
             its copy on {}{}",
            record.id,
            asked_by(record),
            replica_name(&record.replica),
            clipped(&restore.from),
            record.target,
            record.source,
            restore
                .home_off
                .as_ref()
                .map_or_else(String::new, |off| format!(
                    ", on {}'s word that {off} is powered off",
                    asked_by(record)
                )),
        ),
        None => format!(
            "move {} requested by {}: {} from {} to {}, cold{volumes}",
            record.id,
            asked_by(record),
            replica_name(&record.replica),
            record.source,
            record.target,
        ),
    };
    let mut event = life_event("requested", record, EventSeverity::Info, message);
    event.details.insert(
        "phase".to_string(),
        MovePhase::Requested.as_str().to_string(),
    );
    if record.carries_volumes {
        event.details.insert(
            "volumes".to_string(),
            capped(record.volumes.clone()).join(", "),
        );
    }
    event
}

/// A failover (#2114): who decided it, where the replica went, the cut it
/// started from, how old that was, and the window the app stated, so the
/// timeline says how much was lost and whether the promise held.
fn failover_event(record: &MoveRecord) -> MoveEvent {
    let mut message = format!(
        "move {} failed {} over from {} to {}, decided by {}",
        record.id,
        replica_name(&record.replica),
        record.source,
        record.target,
        asked_by(record),
    );
    let mut details = BTreeMap::new();
    let mut severity = EventSeverity::Warning;
    if let Some(facts) = &record.failover {
        let age = facts.cut_age_ms / 1000;
        let lost = facts.loss_bound_ms / 1000;
        let window = facts.max_loss_ms / 1000;
        message.push_str(&format!(
            ": it starts from cut {}, taken {} before; the writes {} took in up to {} after \
             that cut (to its last word to the leader, and under its last lease after) are on \
             its copy, kept aside, and not on {}; the app's max_loss is {}",
            facts.cut.name,
            duration_words(age),
            record.source,
            duration_words(lost),
            record.target,
            duration_words(window),
        ));
        if facts.over_window() {
            message.push_str(", and the loss is past it");
            severity = EventSeverity::Critical;
        }
        details.insert("cut".to_string(), facts.cut.name.clone());
        details.insert(
            "cut_taken_at_unix_ms".to_string(),
            facts.cut.taken_at_unix_ms.to_string(),
        );
        details.insert("lost_ms".to_string(), facts.loss_bound_ms.to_string());
        details.insert("cut_age_ms".to_string(), facts.cut_age_ms.to_string());
        details.insert("max_loss_ms".to_string(), facts.max_loss_ms.to_string());
        if let Some(dead) = facts.home_dead_for_ms {
            details.insert("home_dead_for_ms".to_string(), dead.to_string());
        }
    }
    let mut event = life_event("failed_over", record, severity, message);
    event.details.extend(details);
    event.details.insert(
        "phase".to_string(),
        MovePhase::ActivationAuthorised.as_str().to_string(),
    );
    event
}

/// The one-way door: the replica is the target's.
fn activated_event(record: &MoveRecord) -> MoveEvent {
    let message = if record.is_restore() {
        format!(
            "restore {} activated: {} is {}'s now, on the archive's data, which starts it; the \
             restore can't be cancelled any more",
            record.id,
            replica_name(&record.replica),
            record.target,
        )
    } else {
        format!(
            "move {} activated: {} is {}'s now, which starts it; {} stopped and fenced it, and \
             the move can't be cancelled any more",
            record.id,
            replica_name(&record.replica),
            record.target,
            record.source,
        )
    };
    let mut event = life_event("activated", record, EventSeverity::Info, message);
    event.details.insert(
        "phase".to_string(),
        MovePhase::ActivationAuthorised.as_str().to_string(),
    );
    // How it ended is the ending's to say.
    event.details.remove("reason");
    event.details.remove("stopped_in");
    event
}

/// When a restore's wait for its home's writer lease ends, if the leader
/// has noted one (#2114).
fn lease_until(record: &MoveRecord) -> Option<u64> {
    record.restore.as_ref()?.writer_lease_until_unix_ms
}

/// A restore that skips its home's fence waits for the home's writer
/// lease before it activates (#2114).
fn lease_wait_event(record: &MoveRecord, until_unix_ms: u64) -> MoveEvent {
    let message = format!(
        "restore {} waits for {home}'s writer lease to run out before it activates: {home} was \
         stated off, and a node that's only cut off runs {} until its lease does",
        record.id,
        replica_name(&record.replica),
        home = record.source,
    );
    let mut event = life_event("lease_wait", record, EventSeverity::Info, message);
    event
        .details
        .insert("lease_until_unix_ms".to_string(), until_unix_ms.to_string());
    event
}

/// How a move ended, when `record` is in a phase that ends one.
fn ending_event(record: &MoveRecord) -> Option<MoveEvent> {
    let id = record.id;
    let replica = replica_name(&record.replica);
    let reason = clipped(record.reason.as_deref().unwrap_or("no reason recorded"));
    let stopped = record
        .stopped_in
        .map(|phase| format!(" while {phase}"))
        .unwrap_or_default();
    let held = record
        .stopped_in
        .map(|phase| format!(", held while {phase}"))
        .unwrap_or_default();
    match record.phase {
        MovePhase::Completed => {
            let took = record
                .changed_at_unix_ms
                .saturating_sub(record.requested_at_unix_ms)
                / 1000;
            let message = if record.restore.as_ref().is_some_and(|r| r.app_stopped) {
                format!(
                    "restore {id} completed after {}: {replica}'s volumes are the archive's on \
                     {}, its home; the app stays stopped until you apply it again (`relish \
                     apply`)",
                    duration_words(took),
                    record.target
                )
            } else {
                format!(
                    "{} {id} completed after {}: {replica} runs healthy on {}",
                    noun(record),
                    duration_words(took),
                    record.target
                )
            };
            let mut event = life_event("completed", record, EventSeverity::Info, message);
            event
                .details
                .insert("duration_secs".to_string(), took.to_string());
            Some(event)
        }
        MovePhase::Cancelled => Some(life_event(
            "cancelled",
            record,
            EventSeverity::Warning,
            if record.is_restore() {
                format!(
                    "restore {id} cancelled{stopped}: {reason}; {replica}'s volumes stay as they \
                     were"
                )
            } else {
                format!(
                    "move {id} cancelled{stopped}: {reason}; {replica} stays on {}",
                    record.source
                )
            },
        )),
        MovePhase::RecoveryRequired => Some(life_event(
            "recovery_required",
            record,
            EventSeverity::Warning,
            format!(
                "move {id} is {}{held}: {reason}; relish move status {id} shows it, relish \
                 move resolve {id} releases {replica} to ordinary scheduling",
                MovePhase::RecoveryRequired
            ),
        )),
        MovePhase::Released => Some(life_event(
            "released",
            record,
            EventSeverity::Warning,
            format!(
                "move {id} released{stopped}: {reason}; {replica} is scheduled like any other \
                 replica again"
            ),
        )),
        _ => None,
    }
}

/// The leader's choice of a target for a drain's cold move, once the
/// council has recorded the move as `id` (`None` when the leader can't
/// tell which record it became).
pub fn target_chosen_event(choice: &TargetChoice, id: Option<MoveId>) -> MoveEvent {
    let app = &choice.replica.app;
    let replica = replica_name(&choice.replica);
    let why = if choice.admissible == 1 {
        "the only node that can take it".to_string()
    } else {
        format!(
            "which holds the fewest placements of the {} nodes that can take it",
            choice.admissible
        )
    };
    let mut evidence = format!(
        "{}: {} there, the fewest of {} that could take it",
        choice.target,
        count(choice.placements, "placement", "placements"),
        count(choice.admissible, "node", "nodes"),
    );
    if let Some(runner_up) = &choice.runner_up {
        evidence.push_str(&format!("; runner-up {runner_up}"));
    }
    let mut decision = Decision::new("placement.move_target")
        .with(replica.clone(), evidence)
        .with("draining", &choice.draining);
    if let Some(id) = id {
        decision = decision.with("move", id);
    }
    if !choice.sat_out.is_empty() {
        let sat_out: Vec<String> = choice.sat_out.iter().map(|node| node.0.clone()).collect();
        decision = decision.with("sat_out", sat_out.join(", "));
    }
    // The node the replica's last move was cancelled to could take it too,
    // and wasn't asked again while another could.
    let sat_out: Vec<String> = choice.sat_out.iter().map(|node| node.0.clone()).collect();
    let sat_out = if sat_out.is_empty() {
        String::new()
    } else {
        format!(
            ", {} sitting out after the last move to it was cancelled",
            capped_words(sat_out)
        )
    };
    let named = id.map(|id| format!(" (move {id})")).unwrap_or_default();
    MoveEvent {
        kind: EventKind::Placement,
        node: choice.draining.clone(),
        app: app.clone(),
        severity: EventSeverity::Info,
        message: format!(
            "moving {app} cold off {}, which is draining: {replica} goes to {}, \
             {why}{sat_out}{named}",
            choice.draining, choice.target
        ),
        details: decision.into_details(),
    }
}

/// A replica a drain wants to move cold that no node can take, with the
/// leader's own reason ([`ColdMoveWait::reason`]).
fn no_target_event(wait: &ColdMoveWait) -> MoveEvent {
    let app = &wait.replica.app;
    let replica = replica_name(&wait.replica);
    let decision = Decision::new("placement.move_no_target")
        .with(replica.clone(), clipped(&wait.reason))
        .with("draining", &wait.draining);
    MoveEvent {
        kind: EventKind::Placement,
        node: wait.draining.clone(),
        app: app.clone(),
        severity: EventSeverity::Warning,
        message: format!(
            "{app} can't move cold off {} yet, which is draining: for {replica}, {}; the drain \
             waits for one",
            wait.draining,
            clipped(&wait.reason)
        ),
        details: decision.into_details(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::NodeId;
    use crate::moves::MoveMode;

    fn record(id: u64, phase: MovePhase) -> MoveRecord {
        MoveRecord {
            id: MoveId(id),
            replica: Replica {
                app: AppId::new("db", "default"),
                ordinal: 0,
            },
            source: NodeId::new("n1"),
            target: NodeId::new("n3"),
            mode: MoveMode::Cold,
            epoch: 0,
            spec_fingerprint: "v1".into(),
            phase,
            carries_volumes: true,
            volumes: vec!["/data".into()],
            sized_volumes: false,
            requested_by: "drain n1".into(),
            cause: crate::moves::MoveCause::Drain { node: "n1".into() },
            requested_at_unix_ms: 200_000,
            changed_at_unix_ms: 242_500,
            imported_bytes: 0,
            imported_entries: 0,
            transfer: None,
            reason: None,
            stopped_in: None,
            failover: None,
            restore: None,
        }
    }

    fn moves(records: &[MoveRecord]) -> Moves {
        Moves {
            last_id: records.iter().map(|record| record.id.0).max().unwrap_or(0),
            records: records
                .iter()
                .map(|record| (record.id, record.clone()))
                .collect(),
            epochs: BTreeMap::new(),
            council_id: None,
            failed_over: BTreeMap::new(),
        }
    }

    /// An observer that has already looked at a cluster with no moves.
    fn leading() -> MoveObserver {
        let mut observer = MoveObserver::default();
        assert!(observer.observe(&Moves::default()).is_empty());
        observer
    }

    fn changes(events: &[MoveEvent]) -> Vec<&str> {
        events
            .iter()
            .map(|event| event.details[CHANGE_KEY].as_str())
            .collect()
    }

    /// #2114: a failover is one event, a warning, that says the cut it
    /// started from, what that lost and the window; past the window it's
    /// critical. It then completes like any move.
    #[test]
    fn a_failover_is_one_event_that_says_what_it_lost() {
        let mut failover = record(4, MovePhase::ActivationAuthorised);
        failover.mode = MoveMode::Failover;
        failover.cause = MoveCause::Failover { automatic: true };
        failover.failover = Some(crate::moves::types::FailoverFacts {
            cut: crate::standby::StandbyCut {
                name: "g3-7".into(),
                sequence: 7,
                taken_at_unix_ms: 1_000,
                recorded_at_unix_ms: 1_500,
                epoch: 0,
                bytes: 1,
                volume_ids: Default::default(),
            },
            generation: 3,
            automatic: true,
            max_loss_ms: 300_000,
            // Activated past the window, but the home stopped writing
            // well inside it: the loss is judged up to its last contact.
            cut_age_ms: 330_000,
            loss_bound_ms: 130_000,
            home_dead_for_ms: Some(125_000),
        });
        let mut observer = leading();
        let events = observer.observe(&moves(std::slice::from_ref(&failover)));
        assert_eq!(changes(&events), vec!["failed_over"]);
        let event = &events[0];
        assert_eq!(event.severity, EventSeverity::Warning);
        assert!(
            event.message.contains("decided by the leader"),
            "{}",
            event.message
        );
        assert!(
            event.message.contains("cut g3-7, taken 5m30s before")
                && event.message.contains("in up to 2m10s after"),
            "{}",
            event.message
        );
        assert!(
            event.message.contains("max_loss is 5m"),
            "{}",
            event.message
        );
        assert_eq!(event.details["lost_ms"], "130000");
        assert_eq!(event.details["cut"], "g3-7");
        failover.phase = MovePhase::Completed;
        assert_eq!(
            changes(&observer.observe(&moves(std::slice::from_ref(&failover)))),
            vec!["completed"]
        );

        let mut late = failover.clone();
        late.id = MoveId(5);
        late.phase = MovePhase::ActivationAuthorised;
        late.failover.as_mut().unwrap().loss_bound_ms = 400_000;
        let events = leading().observe(&moves(&[late]));
        assert_eq!(events[0].severity, EventSeverity::Critical);
        assert!(
            events[0].message.contains("past it"),
            "{}",
            events[0].message
        );
    }

    /// #2115: a restore reads back in the timeline as one: its request
    /// names the archive's store and the home it replaces, and a failed
    /// archive's cancel carries the reader's code.
    #[test]
    fn a_restore_reads_back_as_a_restore_with_its_store_and_failure_code() {
        let restore = |phase| MoveRecord {
            mode: MoveMode::Restore,
            cause: crate::moves::MoveCause::Operator,
            requested_by: "alice".into(),
            restore: Some(crate::moves::RestoreSource {
                from: "s3://backups/volumes".into(),
                archives: Vec::new(),
                failure: (phase == MovePhase::Cancelled).then(|| "corrupted".to_string()),
                home_off: None,
                app_stopped: false,
                writer_lease_until_unix_ms: None,
            }),
            reason: (phase == MovePhase::Cancelled)
                .then(|| "n3 couldn't restore the archive (corrupted): digest".to_string()),
            stopped_in: (phase == MovePhase::Cancelled).then_some(MovePhase::SourceFenced),
            ..record(4, phase)
        };
        let mut observer = leading();
        let requested = observer.observe(&moves(&[restore(MovePhase::Requested)]));
        assert_eq!(changes(&requested), ["requested"]);
        assert!(
            requested[0]
                .message
                .contains("from the archives in s3://backups/volumes to n3"),
            "{}",
            requested[0].message
        );
        assert!(requested[0].message.contains("replacing its copy on n1"));
        assert_eq!(requested[0].details["mode"], "restore");
        let cancelled = observer.observe(&moves(&[restore(MovePhase::Cancelled)]));
        assert_eq!(changes(&cancelled), ["cancelled"]);
        assert!(
            cancelled[0].message.starts_with("restore m4 cancelled"),
            "{}",
            cancelled[0].message
        );
        assert_eq!(cancelled[0].details["failure"], "corrupted");
    }

    /// #3265 review: the timeline names the operator's statement that the
    /// home is powered off, and a stopped app's completed restore says the
    /// app stays stopped and how to start it.
    #[test]
    fn a_restore_names_the_off_statement_and_a_stopped_apps_next_step() {
        let restore = |phase| MoveRecord {
            mode: MoveMode::Restore,
            cause: crate::moves::MoveCause::Operator,
            requested_by: "alice".into(),
            restore: Some(crate::moves::RestoreSource {
                from: "s3://backups/volumes".into(),
                archives: Vec::new(),
                failure: None,
                home_off: Some("n1".into()),
                app_stopped: true,
                writer_lease_until_unix_ms: None,
            }),
            ..record(4, phase)
        };
        let mut observer = leading();
        let requested = observer.observe(&moves(&[restore(MovePhase::Requested)]));
        assert!(
            requested[0]
                .message
                .contains("on alice's word that n1 is powered off"),
            "{}",
            requested[0].message
        );
        assert_eq!(requested[0].details["node_is_off"], "n1");
        let done = observer.observe(&moves(&[restore(MovePhase::Completed)]));
        let completed = done
            .iter()
            .find(|event| event.details[CHANGE_KEY] == "completed")
            .unwrap();
        assert!(
            completed
                .message
                .contains("stays stopped until you apply it again"),
            "{}",
            completed.message
        );
    }

    /// #2114: a restore that skips its home's fence says once, in the
    /// timeline, that it waits for the home's writer lease before it
    /// activates, and when the lease runs out by the leader's count.
    #[test]
    fn a_restore_waiting_for_the_homes_writer_lease_says_so_once() {
        let restore = |until| MoveRecord {
            mode: MoveMode::Restore,
            cause: crate::moves::MoveCause::Operator,
            requested_by: "alice".into(),
            restore: Some(crate::moves::RestoreSource {
                from: "s3://backups/volumes".into(),
                archives: Vec::new(),
                failure: None,
                home_off: Some("n1".into()),
                app_stopped: false,
                writer_lease_until_unix_ms: until,
            }),
            ..record(4, MovePhase::StateReady)
        };
        let mut observer = leading();
        assert_eq!(
            changes(&observer.observe(&moves(&[restore(None)]))),
            ["requested"]
        );
        let waiting = observer.observe(&moves(&[restore(Some(81_000))]));
        assert_eq!(changes(&waiting), ["lease_wait"]);
        assert!(
            waiting[0].message.starts_with(
                "restore m4 waits for n1's writer lease to run out before it activates"
            ),
            "{}",
            waiting[0].message
        );
        assert_eq!(waiting[0].details["lease_until_unix_ms"], "81000");
        assert!(
            observer
                .observe(&moves(&[restore(Some(95_000))]))
                .is_empty(),
            "a longer wait is the same wait"
        );
        let mut seeded = MoveObserver::default();
        assert!(seeded.observe(&moves(&[restore(Some(81_000))])).is_empty());
        assert!(
            seeded.observe(&moves(&[restore(Some(81_000))])).is_empty(),
            "a new leader doesn't say it again"
        );
    }

    /// A new leader finds moves its predecessor already recorded. It seeds
    /// its memory and says nothing, then records only what changes.
    #[test]
    fn a_new_leaders_first_look_records_nothing_and_then_only_what_changes() {
        let mut observer = MoveObserver::default();
        let found = moves(&[
            record(1, MovePhase::Completed),
            record(2, MovePhase::SourceFenced),
            record(3, MovePhase::Active),
        ]);
        assert!(observer.observe(&found).is_empty());
        assert!(observer.observe(&found).is_empty());
        // m2 activates and m3 completes under this leader. m3's activation
        // was the old leader's to record.
        let later = moves(&[
            record(1, MovePhase::Completed),
            record(2, MovePhase::ActivationAuthorised),
            record(3, MovePhase::Completed),
        ]);
        let events = observer.observe(&later);
        assert_eq!(changes(&events), ["activated", "completed"]);
        assert_eq!(events[0].details["move"], "m2");
        assert_eq!(events[1].details["move"], "m3");
    }

    #[test]
    fn a_node_that_stops_leading_forgets_what_it_saw() {
        let mut observer = leading();
        observer.forget();
        let found = moves(&[record(1, MovePhase::Requested)]);
        assert!(observer.observe(&found).is_empty());
    }

    /// The request names who asked: a drain's move says which drain, in
    /// words, and keeps `requested_by` as `relish move status` shows it.
    #[test]
    fn a_drains_move_is_requested_by_the_drain_and_names_source_and_target() {
        let mut observer = leading();
        let events = observer.observe(&moves(&[record(4, MovePhase::Requested)]));
        assert_eq!(changes(&events), ["requested"]);
        let requested = &events[0];
        assert_eq!(requested.kind, EventKind::Move);
        assert_eq!(requested.severity, EventSeverity::Info);
        assert_eq!(requested.node, "n1");
        assert_eq!(requested.app, AppId::new("db", "default"));
        assert_eq!(
            requested.message,
            "move m4 requested by the drain of n1: default__db-0 from n1 to n3, cold, with its \
             volume"
        );
        assert_eq!(requested.details["move"], "m4");
        assert_eq!(requested.details["replica"], "default__db-0");
        assert_eq!(requested.details["source"], "n1");
        assert_eq!(requested.details["target"], "n3");
        assert_eq!(requested.details["phase"], "requested");
        assert_eq!(requested.details["requested_by"], "drain n1");
        assert_eq!(requested.details["drain"], "n1");
        assert_eq!(requested.details["volumes"], "/data");
        // An app's own timeline (`--app db`) finds it.
        assert_eq!(requested.details["workloads"], "db@default");
        assert!(crate::bun::audit::touched_app(
            None,
            &requested.details,
            "db"
        ));
        // Nothing changed: nothing more is said.
        assert!(
            observer
                .observe(&moves(&[record(4, MovePhase::Requested)]))
                .is_empty()
        );
    }

    #[test]
    fn an_operators_move_is_requested_by_their_name() {
        let mut observer = leading();
        let mut asked = record(5, MovePhase::Requested);
        asked.requested_by = "alice".into();
        asked.cause = crate::moves::MoveCause::Operator;
        asked.carries_volumes = false;
        asked.volumes.clear();
        let events = observer.observe(&moves(&[asked]));
        assert_eq!(
            events[0].message,
            "move m5 requested by alice: default__db-0 from n1 to n3, cold"
        );
        assert!(!events[0].details.contains_key("drain"));
        assert!(!events[0].details.contains_key("volumes"));
    }

    /// Whether a move is a drain's is read from its `cause`, never from
    /// the text of `requested_by`, which is for people: a token may be
    /// named anything.
    #[test]
    fn a_drains_move_is_told_by_its_cause_not_by_who_asked() {
        let mut observer = leading();
        let mut operators = record(5, MovePhase::Requested);
        operators.requested_by = "drain n9".into();
        operators.cause = crate::moves::MoveCause::Operator;
        let mut drains = record(6, MovePhase::Requested);
        drains.requested_by = "the leader".into();
        drains.cause = crate::moves::MoveCause::Drain { node: "n1".into() };
        let events = observer.observe(&moves(&[operators, drains]));
        assert_eq!(
            events[0].message,
            "move m5 requested by drain n9: default__db-0 from n1 to n3, cold, with its volume"
        );
        assert!(!events[0].details.contains_key("drain"));
        assert_eq!(events[0].details["requested_by"], "drain n9");
        assert_eq!(
            events[1].message,
            "move m6 requested by the drain of n1: default__db-0 from n1 to n3, cold, with its \
             volume"
        );
        assert_eq!(events[1].details["drain"], "n1");
    }

    /// The phases between the request and activation leave no event;
    /// activation is said once, and so is completion.
    #[test]
    fn a_move_is_recorded_activating_and_completing_once_each() {
        let mut observer = leading();
        observer.observe(&moves(&[record(4, MovePhase::Requested)]));
        for quiet in [
            MovePhase::Prepared,
            MovePhase::SourceFenced,
            MovePhase::StateReady,
        ] {
            assert!(observer.observe(&moves(&[record(4, quiet)])).is_empty());
        }
        let events = observer.observe(&moves(&[record(4, MovePhase::ActivationAuthorised)]));
        assert_eq!(changes(&events), ["activated"]);
        assert_eq!(events[0].node, "n1");
        assert_eq!(
            events[0].message,
            "move m4 activated: default__db-0 is n3's now, which starts it; n1 stopped and \
             fenced it, and the move can't be cancelled any more"
        );
        for quiet in [MovePhase::Active, MovePhase::SourceIndependent] {
            assert!(observer.observe(&moves(&[record(4, quiet)])).is_empty());
        }
        let events = observer.observe(&moves(&[record(4, MovePhase::Completed)]));
        assert_eq!(changes(&events), ["completed"]);
        assert_eq!(events[0].node, "n1");
        assert_eq!(events[0].severity, EventSeverity::Info);
        assert_eq!(
            events[0].message,
            "move m4 completed after 42s: default__db-0 runs healthy on n3"
        );
        assert_eq!(events[0].details["duration_secs"], "42");
        assert_eq!(events[0].details["phase"], "completed");
        assert!(
            observer
                .observe(&moves(&[record(4, MovePhase::Completed)]))
                .is_empty()
        );
    }

    /// A move that goes through several phases within one tick is caught
    /// up on from its record: what it says happened did happen, in order.
    #[test]
    fn a_move_that_outruns_the_tick_is_caught_up_on_in_order() {
        let mut observer = leading();
        let events = observer.observe(&moves(&[record(4, MovePhase::Completed)]));
        assert_eq!(changes(&events), ["requested", "activated", "completed"]);
        // All under the source, so they sort in order beside its drain's.
        let nodes: Vec<&str> = events.iter().map(|event| event.node.as_str()).collect();
        assert_eq!(nodes, ["n1", "n1", "n1"]);
        assert_eq!(events[0].details["phase"], "requested");
        assert_eq!(events[1].details["phase"], "activation-authorised");
    }

    #[test]
    fn a_cancelled_move_says_why_and_that_the_replica_stays() {
        let mut observer = leading();
        observer.observe(&moves(&[record(4, MovePhase::Prepared)]));
        let mut cancelled = record(4, MovePhase::Cancelled);
        cancelled.reason = Some("target n3 is cordoned".into());
        cancelled.stopped_in = Some(MovePhase::Prepared);
        let events = observer.observe(&moves(&[cancelled]));
        assert_eq!(changes(&events), ["cancelled"]);
        assert_eq!(events[0].severity, EventSeverity::Warning);
        assert_eq!(events[0].node, "n1");
        assert_eq!(
            events[0].message,
            "move m4 cancelled while prepared: target n3 is cordoned; default__db-0 stays on n1"
        );
        assert_eq!(events[0].details["reason"], "target n3 is cordoned");
        assert_eq!(events[0].details["stopped_in"], "prepared");
    }

    /// A move that needs recovery is a warning that names the two commands
    /// the moves chapter gives for it, and its release is recorded when it
    /// comes. Its activation is said first if this leader never said it.
    #[test]
    fn a_move_that_needs_recovery_is_a_warning_and_its_release_is_recorded() {
        let mut observer = leading();
        observer.observe(&moves(&[record(4, MovePhase::StateReady)]));
        let mut held = record(4, MovePhase::RecoveryRequired);
        held.reason = Some("n3 hasn't said it started default/db-0 within 10 minutes".into());
        held.stopped_in = Some(MovePhase::ActivationAuthorised);
        let events = observer.observe(&moves(&[held.clone()]));
        assert_eq!(changes(&events), ["activated", "recovery_required"]);
        let recovery = &events[1];
        assert_eq!(recovery.severity, EventSeverity::Warning);
        assert_eq!(recovery.node, "n1");
        assert_eq!(
            recovery.message,
            "move m4 is recovery-required, held while activation-authorised: n3 hasn't said it \
             started default/db-0 within 10 minutes; relish move status m4 shows it, relish \
             move resolve m4 releases default__db-0 to ordinary scheduling"
        );
        assert_eq!(recovery.details["phase"], "recovery-required");
        assert!(observer.observe(&moves(&[held])).is_empty());

        let mut released = record(4, MovePhase::Released);
        released.reason = Some("resolved by alice".into());
        released.stopped_in = Some(MovePhase::RecoveryRequired);
        let events = observer.observe(&moves(&[released]));
        assert_eq!(changes(&events), ["released"]);
        assert_eq!(
            events[0].message,
            "move m4 released while recovery-required: resolved by alice; default__db-0 is \
             scheduled like any other replica again"
        );
    }

    #[test]
    fn a_long_reason_is_cut() {
        let mut observer = leading();
        let mut cancelled = record(4, MovePhase::Cancelled);
        cancelled.reason = Some("é".repeat(400));
        let events = observer.observe(&moves(&[cancelled]));
        let reason = &events[1].details["reason"];
        assert!(reason.len() <= REASON_BYTES_MAX, "{reason}");
        assert!(reason.ends_with('…'));
    }

    /// A move the council has forgotten (it keeps the last fifty that
    /// completed, were cancelled or were released, and never forgets one
    /// that waits for recovery) is forgotten here without a word, while
    /// the ones it keeps are still followed.
    #[test]
    fn a_move_the_council_forgot_leaves_no_event() {
        let mut observer = leading();
        observer.observe(&moves(&[
            record(3, MovePhase::Released),
            record(4, MovePhase::Completed),
            record(5, MovePhase::RecoveryRequired),
            record(6, MovePhase::Cancelled),
        ]));
        let kept = moves(&[record(5, MovePhase::RecoveryRequired)]);
        assert!(observer.observe(&kept).is_empty());
        assert_eq!(observer.seen.as_ref().map(BTreeMap::len), Some(1));
        // The one it kept is released later, and that is said once.
        let events = observer.observe(&moves(&[record(5, MovePhase::Released)]));
        assert_eq!(changes(&events), ["released"]);
        assert!(observer.observe(&Moves::default()).is_empty());
        assert_eq!(observer.seen.as_ref().map(BTreeMap::len), Some(0));
    }

    fn choice() -> TargetChoice {
        TargetChoice {
            draining: "n1".into(),
            replica: Replica {
                app: AppId::new("db", "default"),
                ordinal: 0,
            },
            target: NodeId::new("n3"),
            placements: 2,
            admissible: 2,
            runner_up: Some(NodeId::new("n2")),
            sat_out: vec![NodeId::new("n4")],
        }
    }

    /// The target of a drain's move is the leader's decision, so it's a
    /// placement decision with a rule `relish agent explain` reads back.
    #[test]
    fn the_target_chosen_for_a_drains_move_is_a_decision_with_its_evidence() {
        let event = target_chosen_event(&choice(), Some(MoveId(4)));
        assert_eq!(event.kind, EventKind::Placement);
        assert_eq!(event.node, "n1");
        assert_eq!(event.severity, EventSeverity::Info);
        assert_eq!(
            event.message,
            "moving default/db cold off n1, which is draining: default__db-0 goes to n3, which \
             holds the fewest placements of the 2 nodes that can take it, n4 sitting out after \
             the last move to it was cancelled (move m4)"
        );
        assert_eq!(event.details["rule"], "placement.move_target");
        assert_eq!(
            event.details["default__db-0"],
            "n3: 2 placements there, the fewest of 2 nodes that could take it; runner-up n2"
        );
        assert_eq!(event.details["draining"], "n1");
        assert_eq!(event.details["move"], "m4");
        assert_eq!(event.details["sat_out"], "n4");

        let mut only = choice();
        only.admissible = 1;
        only.runner_up = None;
        only.sat_out.clear();
        let event = target_chosen_event(&only, None);
        assert_eq!(
            event.message,
            "moving default/db cold off n1, which is draining: default__db-0 goes to n3, the \
             only node that can take it"
        );
        assert!(!event.details.contains_key("sat_out"));
        assert!(!event.details.contains_key("move"));
    }

    /// M1 of the review of #3169: `details.volumes` and the nodes sitting
    /// out are lists built by hand, so each names twelve and counts the
    /// rest, as a drain's own events do.
    #[test]
    fn a_long_list_in_a_moves_event_names_twelve_and_counts_the_rest() {
        let mut observer = leading();
        let mut asked = record(4, MovePhase::Requested);
        asked.volumes = (0..300).map(|n| format!("/data-{n}")).collect();
        let events = observer.observe(&moves(&[asked]));
        let volumes = &events[0].details["volumes"];
        assert_eq!(volumes.matches("/data-").count(), 12, "{volumes}");
        assert!(volumes.ends_with("/data-11, +288 more"), "{volumes}");

        let mut crowded = choice();
        crowded.sat_out = (0..300).map(|n| NodeId::new(format!("n{n}"))).collect();
        let event = target_chosen_event(&crowded, Some(MoveId(4)));
        assert!(
            event.message.ends_with(
                "n10, n11 and 288 more sitting out after the last move to it was cancelled \
                 (move m4)"
            ),
            "{}",
            event.message
        );
        assert!(event.message.len() < 1_024, "{}", event.message.len());
    }

    fn wait() -> ColdMoveWait {
        ColdMoveWait {
            draining: "n1".into(),
            replica: Replica {
                app: AppId::new("db", "default"),
                ordinal: 0,
            },
            target: None,
            reason: "no node can take it: every other node is down, draining, cordoned, \
                     retired, full or already holds the app"
                .into(),
        }
    }

    /// A replica with no node to move to is a warning, said once for as
    /// long as it waits, and again if it waits a second time.
    #[test]
    fn a_replica_with_no_node_to_move_to_is_a_decision_said_once_per_wait() {
        let mut observer = MoveObserver::default();
        // The first plan as leader only seeds.
        assert!(observer.observe_waiting(&[]).is_empty());
        let events = observer.observe_waiting(&[wait()]);
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.kind, EventKind::Placement);
        assert_eq!(event.severity, EventSeverity::Warning);
        assert_eq!(event.node, "n1");
        assert_eq!(
            event.message,
            "default/db can't move cold off n1 yet, which is draining: for default__db-0, no \
             node can take it: every other node is down, draining, cordoned, retired, full or \
             already holds the app; the drain waits for one"
        );
        assert_eq!(event.details["rule"], "placement.move_no_target");
        assert_eq!(event.details["draining"], "n1");
        assert_eq!(
            event.details["default__db-0"],
            "no node can take it: every other node is down, draining, cordoned, retired, full \
             or already holds the app"
        );
        assert!(observer.observe_waiting(&[wait()]).is_empty());
        assert!(observer.observe_waiting(&[]).is_empty());
        assert_eq!(observer.observe_waiting(&[wait()]).len(), 1);
    }

    /// A replica the council would refuse to move (its app's budget is
    /// spent, a rollout is in flight, something else relocates it) has a
    /// node to go to: that isn't "no target", and no decision is recorded
    /// under that rule. When the refusal passes and no node is left, the
    /// wait is said.
    #[test]
    fn a_replica_the_council_would_refuse_to_move_is_not_a_no_target_decision() {
        let mut observer = MoveObserver::default();
        assert!(observer.observe_waiting(&[]).is_empty());
        let mut refused = wait();
        refused.target = Some(NodeId::new("n3"));
        refused.reason = "default/db may have 1 down at once, and 1 is".into();
        assert!(observer.observe_waiting(&[refused.clone()]).is_empty());
        assert!(observer.observe_waiting(&[refused]).is_empty());
        assert_eq!(observer.observe_waiting(&[wait()]).len(), 1);
    }

    #[test]
    fn a_new_leader_says_nothing_about_a_replica_it_finds_waiting() {
        let mut observer = MoveObserver::default();
        assert!(observer.observe_waiting(&[wait()]).is_empty());
        assert!(observer.observe_waiting(&[wait()]).is_empty());
    }
}
