//! The standby record in council state, and the changes that move it
//! (#2114).
//!
//! One [`StandbyRecord`] per app with `[app.x.standby]`: which node holds
//! the copy, which node it's copied from (the app's home), the newest
//! complete cut the leader has recorded, and where it stands. The leader
//! writes every change, from what it sees of the placements, gossip and the
//! nodes' reports; the home and standby nodes do the copying.
//!
//! ```text
//!            Assign             Cut              Cut ...
//!   (none) ─────────► Seeding ──────► Current ──────► Current
//!      │                 ▲                │
//!      │ Lose            │ Assign         │ Lose
//!      ▼                 │ (a new node,   ▼
//!    Lost ───────────────┘  or home)    Lost
//! ```
//!
//! `Stale` isn't stored: it's a `Current` record whose cut is older than
//! the app's `max_loss` now ([`StandbyRecord::state`]). Time moves on
//! without a Raft entry, and every reader should see the same verdict as
//! the clock it reads, so it's computed on read, never written.
//!
//! Each assignment has a **generation**, counted per app from 1. A new
//! node, or a new home, starts a new generation, and every later change
//! names the generation it was decided at: a cut reported for an older
//! assignment (a slow node's late report, a node that was replaced) never
//! lands on a newer one. A cut also names the replica's ownership
//! **epoch** (from [`crate::moves::Moves::epochs`]) when the home took it,
//! so a failover (group 4) can tell a cut of the current owner's data from
//! one taken before the replica last moved.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::meat::NodeId;
use crate::meat::types::AppId;

/// The most standby records the council keeps: one per app that has a
/// standby, so this is a bound on bad input, not a limit anyone meets.
pub const MAX_STANDBYS: usize = 4096;

/// The longest reason a record keeps.
pub const MAX_REASON_BYTES: usize = 512;

/// What the council stores about where a standby stands. `Stale` is a
/// [`StandbyState`], computed from a `Current` record's age.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StandbyPhase {
    /// A node is assigned, and holds no complete cut of this generation
    /// yet: the first send is a full one.
    Seeding,
    /// The node holds a complete cut, recorded by the leader.
    Current,
    /// There's no usable standby: no node can hold one, or the node that
    /// did is gone and none can replace it. `reason` says which.
    Lost,
}

/// Where a standby stands, as a reader sees it now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StandbyState {
    /// Being seeded: no complete cut yet.
    Seeding,
    /// Holds a cut no older than the app's `max_loss`.
    Current,
    /// Holds a cut older than the app's `max_loss`: a failover now would
    /// lose more than the app said it accepts.
    Stale,
    /// No usable standby.
    Lost,
}

impl StandbyState {
    /// The word `relish` prints.
    pub fn as_str(self) -> &'static str {
        match self {
            StandbyState::Seeding => "seeding",
            StandbyState::Current => "current",
            StandbyState::Stale => "stale",
            StandbyState::Lost => "lost",
        }
    }
}

impl fmt::Display for StandbyState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One complete cut on the standby: every managed volume of the app,
/// snapshotted on the home under one name and received whole on the
/// standby. The volumes' cuts are taken one after the other, not
/// atomically together (decided question 6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandbyCut {
    /// The snapshot's name, the same for every volume of the cut. The next
    /// incremental send is against it, so both sides keep it until a newer
    /// cut is recorded.
    pub name: String,
    /// When the home took it, in milliseconds since the Unix epoch, on the
    /// home's clock. The copy's age, and so the data a failover would lose,
    /// is counted from here.
    pub taken_at_unix_ms: u64,
    /// The replica's ownership epoch on the home when it took the cut.
    pub epoch: u64,
    /// The bytes the standby received for it: the whole volume for a seed,
    /// the difference for an incremental send.
    #[serde(default)]
    pub bytes: u64,
}

/// One app's standby.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandbyRecord {
    /// The app.
    pub app: AppId,
    /// The node the copy is taken from: where the app's replica was placed
    /// when this generation was assigned.
    pub home: NodeId,
    /// The node that holds the copy, or `None` when there's none
    /// ([`StandbyPhase::Lost`] with no node ever found).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodeId>,
    /// The assignment's generation: one more for each new node or home.
    pub generation: u64,
    /// Where it stands.
    pub phase: StandbyPhase,
    /// The newest complete cut the leader has recorded for this generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_cut: Option<StandbyCut>,
    /// When this generation was assigned (or the record lost), in
    /// milliseconds since the Unix epoch, on the leader's clock.
    pub assigned_at_unix_ms: u64,
    /// When it last changed.
    pub changed_at_unix_ms: u64,
    /// Why it's lost, or why the last node was replaced, in words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl StandbyRecord {
    /// How old the newest cut is at `now_unix_ms`, in milliseconds, or
    /// `None` without one. A home clock ahead of `now` reads as zero.
    pub fn cut_age_ms(&self, now_unix_ms: u64) -> Option<u64> {
        self.last_cut
            .as_ref()
            .map(|cut| now_unix_ms.saturating_sub(cut.taken_at_unix_ms))
    }

    /// Where it stands at `now_unix_ms`, for an app whose window is
    /// `max_loss_ms`.
    pub fn state(&self, now_unix_ms: u64, max_loss_ms: u64) -> StandbyState {
        match self.phase {
            StandbyPhase::Seeding => StandbyState::Seeding,
            StandbyPhase::Lost => StandbyState::Lost,
            StandbyPhase::Current => match self.cut_age_ms(now_unix_ms) {
                Some(age) if age <= max_loss_ms => StandbyState::Current,
                _ => StandbyState::Stale,
            },
        }
    }

    /// The cut a failover could start the app from, and the node holding
    /// it: the newest cut recorded for this generation. A failover adds its
    /// own conditions (the writer lease, quorum, the cut's epoch against
    /// the replica's); this is only "a standby holding a complete cut".
    pub fn usable_cut(&self) -> Option<(&NodeId, &StandbyCut)> {
        if self.phase != StandbyPhase::Current {
            return None;
        }
        Some((self.node.as_ref()?, self.last_cut.as_ref()?))
    }
}

/// One change to the cluster's standbys: a Raft entry. Every change but
/// [`StandbyChange::Clear`] is the leader's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "change")]
pub enum StandbyChange {
    /// Give the app's standby to `node`, copied from `home`. A node or a
    /// home other than the record's starts a new generation, seeding from
    /// nothing; the same pair changes nothing.
    Assign {
        /// The app.
        app: AppId,
        /// Where the app's replica is placed.
        home: NodeId,
        /// The node that's to hold the copy.
        node: NodeId,
        /// Why the last node was replaced, when one was.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// When, on the leader's clock.
        at_unix_ms: u64,
    },
    /// Record that the standby of `generation` holds `cut` complete: it
    /// received it whole, checked it and wrote its durable receipt. Applies
    /// only to that generation's node, and only to a cut newer than the one
    /// recorded.
    Cut {
        /// The app.
        app: AppId,
        /// The generation the standby received it for.
        generation: u64,
        /// The node that received it.
        node: NodeId,
        /// The cut.
        cut: StandbyCut,
        /// When the leader recorded it.
        at_unix_ms: u64,
    },
    /// There's no usable standby, and no node can hold one now: say why.
    /// The record forgets its node and its cut, which are no use without
    /// each other, and keeps its generation, so a late report of the old
    /// node's cut changes nothing.
    Lose {
        /// The app.
        app: AppId,
        /// Where the app's replica is placed.
        home: NodeId,
        /// Why, in words.
        reason: String,
        /// When.
        at_unix_ms: u64,
    },
    /// Forget the app's standby: its spec no longer has one, or the app is
    /// gone. What the nodes hold is theirs to clear.
    Clear {
        /// The app.
        app: AppId,
    },
}

impl StandbyChange {
    /// The app the change is about.
    pub fn app(&self) -> &AppId {
        match self {
            StandbyChange::Assign { app, .. }
            | StandbyChange::Cut { app, .. }
            | StandbyChange::Lose { app, .. }
            | StandbyChange::Clear { app } => app,
        }
    }
}

/// Why the council refused a standby change.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StandbyRefusal {
    /// The app has no `[standby]`, or doesn't exist.
    #[error("app {0} has no [standby]")]
    NoStandby(String),
    /// The standby would be on its own home.
    #[error("{node} is {app}'s home, so it can't also hold its standby")]
    OnItsHome {
        /// The app.
        app: String,
        /// The node.
        node: String,
    },
    /// No record for a cut.
    #[error("app {0} has no standby record")]
    NoRecord(String),
    /// The change was decided against another assignment.
    #[error("{app}'s standby is at generation {current} on {node}, not {named}")]
    Superseded {
        /// The app.
        app: String,
        /// The generation the change named.
        named: u64,
        /// The record's.
        current: u64,
        /// The record's node, or `nowhere`.
        node: String,
    },
    /// A cut that isn't newer than the one recorded.
    #[error("{app}'s standby already holds a cut taken at or after {taken_at_unix_ms}")]
    NotNewer {
        /// The app.
        app: String,
        /// The recorded cut's time.
        taken_at_unix_ms: u64,
    },
    /// Too many records.
    #[error("{0} apps already have a standby")]
    TooMany(usize),
}

/// What the council knows about the app when it applies a change. The
/// state machine reads it from desired state, so every replica of the log
/// decides the same way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandbyAdmission {
    /// Whether the app exists with a `[standby]`.
    pub has_standby: bool,
}

/// What an applied change did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StandbyApplied {
    /// Nothing changed: a repeat.
    Unchanged,
    /// The record changed.
    Recorded,
    /// The record is gone.
    Cleared,
}

/// Every app's standby.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Standbys {
    /// The records, by app.
    #[serde(with = "record_entries")]
    pub records: BTreeMap<AppId, StandbyRecord>,
}

fn bounded(reason: &str) -> String {
    if reason.len() <= MAX_REASON_BYTES {
        return reason.to_string();
    }
    let mut end = MAX_REASON_BYTES;
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    reason[..end].to_string()
}

impl Standbys {
    /// The app's record, if it has one.
    pub fn get(&self, app: &AppId) -> Option<&StandbyRecord> {
        self.records.get(app)
    }

    /// The records whose standby is `node`.
    pub fn held_by<'a>(&'a self, node: &'a NodeId) -> impl Iterator<Item = &'a StandbyRecord> {
        self.records
            .values()
            .filter(move |record| record.node.as_ref() == Some(node))
    }

    /// Apply one change. A refused change leaves the state as it was.
    pub fn apply(
        &mut self,
        change: &StandbyChange,
        admission: &StandbyAdmission,
    ) -> Result<StandbyApplied, StandbyRefusal> {
        match change {
            StandbyChange::Assign {
                app,
                home,
                node,
                reason,
                at_unix_ms,
            } => self.assign(app, home, node, reason.as_deref(), *at_unix_ms, admission),
            StandbyChange::Cut {
                app,
                generation,
                node,
                cut,
                at_unix_ms,
            } => self.cut(app, *generation, node, cut, *at_unix_ms),
            StandbyChange::Lose {
                app,
                home,
                reason,
                at_unix_ms,
            } => self.lose(app, home, reason, *at_unix_ms, admission),
            StandbyChange::Clear { app } => Ok(match self.records.remove(app) {
                Some(_) => StandbyApplied::Cleared,
                None => StandbyApplied::Unchanged,
            }),
        }
    }

    fn room_for(&self, app: &AppId) -> Result<(), StandbyRefusal> {
        if !self.records.contains_key(app) && self.records.len() >= MAX_STANDBYS {
            return Err(StandbyRefusal::TooMany(self.records.len()));
        }
        Ok(())
    }

    fn assign(
        &mut self,
        app: &AppId,
        home: &NodeId,
        node: &NodeId,
        reason: Option<&str>,
        at_unix_ms: u64,
        admission: &StandbyAdmission,
    ) -> Result<StandbyApplied, StandbyRefusal> {
        if !admission.has_standby {
            return Err(StandbyRefusal::NoStandby(app.to_string()));
        }
        if node == home {
            return Err(StandbyRefusal::OnItsHome {
                app: app.to_string(),
                node: node.to_string(),
            });
        }
        if let Some(record) = self.records.get(app)
            && &record.home == home
            && record.node.as_ref() == Some(node)
        {
            return Ok(StandbyApplied::Unchanged);
        }
        self.room_for(app)?;
        let generation = self
            .records
            .get(app)
            .map_or(1, |record| record.generation + 1);
        self.records.insert(
            app.clone(),
            StandbyRecord {
                app: app.clone(),
                home: home.clone(),
                node: Some(node.clone()),
                generation,
                phase: StandbyPhase::Seeding,
                last_cut: None,
                assigned_at_unix_ms: at_unix_ms,
                changed_at_unix_ms: at_unix_ms,
                reason: reason.map(bounded),
            },
        );
        Ok(StandbyApplied::Recorded)
    }

    fn cut(
        &mut self,
        app: &AppId,
        generation: u64,
        node: &NodeId,
        cut: &StandbyCut,
        at_unix_ms: u64,
    ) -> Result<StandbyApplied, StandbyRefusal> {
        let record = self
            .records
            .get_mut(app)
            .ok_or_else(|| StandbyRefusal::NoRecord(app.to_string()))?;
        if record.generation != generation
            || record.node.as_ref() != Some(node)
            || record.phase == StandbyPhase::Lost
        {
            return Err(StandbyRefusal::Superseded {
                app: app.to_string(),
                named: generation,
                current: record.generation,
                node: record
                    .node
                    .as_ref()
                    .map_or_else(|| "nowhere".to_string(), ToString::to_string),
            });
        }
        if let Some(last) = &record.last_cut {
            if last == cut {
                return Ok(StandbyApplied::Unchanged);
            }
            if cut.taken_at_unix_ms <= last.taken_at_unix_ms {
                return Err(StandbyRefusal::NotNewer {
                    app: app.to_string(),
                    taken_at_unix_ms: last.taken_at_unix_ms,
                });
            }
        }
        record.last_cut = Some(cut.clone());
        record.phase = StandbyPhase::Current;
        record.changed_at_unix_ms = at_unix_ms;
        Ok(StandbyApplied::Recorded)
    }

    fn lose(
        &mut self,
        app: &AppId,
        home: &NodeId,
        reason: &str,
        at_unix_ms: u64,
        admission: &StandbyAdmission,
    ) -> Result<StandbyApplied, StandbyRefusal> {
        if !admission.has_standby {
            return Err(StandbyRefusal::NoStandby(app.to_string()));
        }
        let reason = bounded(reason);
        if let Some(record) = self.records.get(app)
            && record.phase == StandbyPhase::Lost
            && &record.home == home
            && record.reason.as_deref() == Some(reason.as_str())
        {
            return Ok(StandbyApplied::Unchanged);
        }
        self.room_for(app)?;
        let generation = self.records.get(app).map_or(0, |record| record.generation);
        self.records.insert(
            app.clone(),
            StandbyRecord {
                app: app.clone(),
                home: home.clone(),
                node: None,
                generation,
                phase: StandbyPhase::Lost,
                last_cut: None,
                assigned_at_unix_ms: at_unix_ms,
                changed_at_unix_ms: at_unix_ms,
                reason: Some(reason),
            },
        );
        Ok(StandbyApplied::Recorded)
    }
}

/// `records` as a list: JSON object keys must be strings, and each record
/// names its app.
mod record_entries {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::StandbyRecord;
    use crate::meat::types::AppId;

    pub fn serialize<S: Serializer>(
        records: &BTreeMap<AppId, StandbyRecord>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let entries: Vec<&StandbyRecord> = records.values().collect();
        entries.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<AppId, StandbyRecord>, D::Error> {
        let entries = Vec::<StandbyRecord>::deserialize(deserializer)?;
        Ok(entries
            .into_iter()
            .map(|record| (record.app.clone(), record))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> AppId {
        AppId::new("db", "default")
    }

    fn node(name: &str) -> NodeId {
        NodeId(name.into())
    }

    const ADMITTED: StandbyAdmission = StandbyAdmission { has_standby: true };

    fn assign(home: &str, standby: &str, at: u64) -> StandbyChange {
        StandbyChange::Assign {
            app: db(),
            home: node(home),
            node: node(standby),
            reason: None,
            at_unix_ms: at,
        }
    }

    fn cut(generation: u64, standby: &str, taken_at: u64) -> StandbyChange {
        StandbyChange::Cut {
            app: db(),
            generation,
            node: node(standby),
            cut: StandbyCut {
                name: format!("standby-{taken_at}"),
                taken_at_unix_ms: taken_at,
                epoch: 0,
                bytes: 10,
            },
            at_unix_ms: taken_at + 5,
        }
    }

    fn seeded() -> Standbys {
        let mut standbys = Standbys::default();
        standbys.apply(&assign("a", "b", 100), &ADMITTED).unwrap();
        standbys
    }

    #[test]
    fn a_first_assignment_seeds_generation_one() {
        let standbys = seeded();
        let record = standbys.get(&db()).unwrap();
        assert_eq!(record.generation, 1);
        assert_eq!(record.phase, StandbyPhase::Seeding);
        assert_eq!(record.node, Some(node("b")));
        assert_eq!(record.home, node("a"));
        assert_eq!(record.state(1_000_000, 300_000), StandbyState::Seeding);
        assert_eq!(record.usable_cut(), None);
    }

    #[test]
    fn the_same_assignment_again_changes_nothing() {
        let mut standbys = seeded();
        standbys.apply(&cut(1, "b", 1_000), &ADMITTED).unwrap();
        let before = standbys.clone();
        assert_eq!(
            standbys.apply(&assign("a", "b", 9_999), &ADMITTED),
            Ok(StandbyApplied::Unchanged)
        );
        assert_eq!(standbys, before);
    }

    #[test]
    fn a_cut_makes_it_current_and_ages_into_stale_past_the_window() {
        let mut standbys = seeded();
        assert_eq!(
            standbys.apply(&cut(1, "b", 1_000), &ADMITTED),
            Ok(StandbyApplied::Recorded)
        );
        let record = standbys.get(&db()).unwrap();
        assert_eq!(record.phase, StandbyPhase::Current);
        assert_eq!(record.cut_age_ms(61_000), Some(60_000));
        assert_eq!(record.state(301_000, 300_000), StandbyState::Current);
        assert_eq!(record.state(301_001, 300_000), StandbyState::Stale);
        // A home clock ahead of the reader's reads as a fresh cut.
        assert_eq!(record.cut_age_ms(500), Some(0));
        let (holder, usable) = record.usable_cut().unwrap();
        assert_eq!(holder, &node("b"));
        assert_eq!(usable.taken_at_unix_ms, 1_000);
    }

    #[test]
    fn a_new_node_or_a_new_home_starts_a_new_generation_from_nothing() {
        for (home, standby) in [("a", "c"), ("c", "b")] {
            let mut standbys = seeded();
            standbys.apply(&cut(1, "b", 1_000), &ADMITTED).unwrap();
            standbys
                .apply(&assign(home, standby, 2_000), &ADMITTED)
                .unwrap();
            let record = standbys.get(&db()).unwrap();
            assert_eq!(record.generation, 2, "{home} {standby}");
            assert_eq!(record.phase, StandbyPhase::Seeding);
            assert_eq!(record.last_cut, None);
        }
    }

    #[test]
    fn a_cut_for_an_older_generation_or_another_node_is_refused() {
        let mut standbys = seeded();
        standbys.apply(&assign("a", "c", 200), &ADMITTED).unwrap();
        let before = standbys.clone();
        for late in [cut(1, "b", 1_000), cut(2, "b", 1_000), cut(1, "c", 1_000)] {
            assert!(
                matches!(
                    standbys.apply(&late, &ADMITTED),
                    Err(StandbyRefusal::Superseded { .. })
                ),
                "{late:?}"
            );
        }
        assert_eq!(standbys, before);
        assert!(standbys.apply(&cut(2, "c", 1_000), &ADMITTED).is_ok());
    }

    #[test]
    fn a_cut_no_newer_than_the_recorded_one_is_refused_and_a_repeat_is_a_no_op() {
        let mut standbys = seeded();
        standbys.apply(&cut(1, "b", 1_000), &ADMITTED).unwrap();
        assert_eq!(
            standbys.apply(&cut(1, "b", 1_000), &ADMITTED),
            Ok(StandbyApplied::Unchanged)
        );
        assert!(matches!(
            standbys.apply(&cut(1, "b", 900), &ADMITTED),
            Err(StandbyRefusal::NotNewer { .. })
        ));
        let mut other = cut(1, "b", 1_000);
        if let StandbyChange::Cut { cut, .. } = &mut other {
            cut.name = "another".into();
        }
        assert!(matches!(
            standbys.apply(&other, &ADMITTED),
            Err(StandbyRefusal::NotNewer { .. })
        ));
        assert!(standbys.apply(&cut(1, "b", 1_001), &ADMITTED).is_ok());
    }

    #[test]
    fn a_standby_is_never_assigned_to_its_home_or_to_an_app_without_one() {
        let mut standbys = Standbys::default();
        assert!(matches!(
            standbys.apply(&assign("a", "a", 1), &ADMITTED),
            Err(StandbyRefusal::OnItsHome { .. })
        ));
        let refused = StandbyAdmission { has_standby: false };
        assert!(matches!(
            standbys.apply(&assign("a", "b", 1), &refused),
            Err(StandbyRefusal::NoStandby(_))
        ));
        assert!(standbys.records.is_empty());
    }

    #[test]
    fn losing_forgets_the_node_and_cut_and_keeps_the_generation() {
        let mut standbys = seeded();
        standbys.apply(&cut(1, "b", 1_000), &ADMITTED).unwrap();
        let lose = StandbyChange::Lose {
            app: db(),
            home: node("a"),
            reason: "b is dead, and no other node can hold it".into(),
            at_unix_ms: 3_000,
        };
        standbys.apply(&lose, &ADMITTED).unwrap();
        let record = standbys.get(&db()).unwrap();
        assert_eq!(record.phase, StandbyPhase::Lost);
        assert_eq!(record.node, None);
        assert_eq!(record.last_cut, None);
        assert_eq!(record.generation, 1);
        assert_eq!(record.state(3_000, 1), StandbyState::Lost);
        assert_eq!(
            standbys.apply(&lose, &ADMITTED),
            Ok(StandbyApplied::Unchanged)
        );
        // The old node's late cut lands nowhere.
        assert!(standbys.apply(&cut(1, "b", 2_000), &ADMITTED).is_err());
        // A node that fits again starts generation 2.
        standbys.apply(&assign("a", "c", 4_000), &ADMITTED).unwrap();
        assert_eq!(standbys.get(&db()).unwrap().generation, 2);
    }

    #[test]
    fn an_app_that_never_had_a_node_is_lost_at_generation_zero() {
        let mut standbys = Standbys::default();
        standbys
            .apply(
                &StandbyChange::Lose {
                    app: db(),
                    home: node("a"),
                    reason: "no other node".into(),
                    at_unix_ms: 1,
                },
                &ADMITTED,
            )
            .unwrap();
        assert_eq!(standbys.get(&db()).unwrap().generation, 0);
        standbys.apply(&assign("a", "b", 2), &ADMITTED).unwrap();
        assert_eq!(standbys.get(&db()).unwrap().generation, 1);
    }

    #[test]
    fn clear_forgets_the_record_and_a_repeat_changes_nothing() {
        let mut standbys = seeded();
        let clear = StandbyChange::Clear { app: db() };
        assert_eq!(
            standbys.apply(&clear, &ADMITTED),
            Ok(StandbyApplied::Cleared)
        );
        assert_eq!(
            standbys.apply(&clear, &ADMITTED),
            Ok(StandbyApplied::Unchanged)
        );
    }

    #[test]
    fn a_long_reason_is_cut_at_a_character_boundary() {
        let mut standbys = Standbys::default();
        let reason = "é".repeat(MAX_REASON_BYTES);
        standbys
            .apply(
                &StandbyChange::Lose {
                    app: db(),
                    home: node("a"),
                    reason,
                    at_unix_ms: 1,
                },
                &ADMITTED,
            )
            .unwrap();
        let kept = standbys.get(&db()).unwrap().reason.clone().unwrap();
        assert!(kept.len() <= MAX_REASON_BYTES);
    }

    #[test]
    fn records_survive_a_json_round_trip_as_a_list() {
        let mut standbys = seeded();
        standbys.apply(&cut(1, "b", 1_000), &ADMITTED).unwrap();
        let json = serde_json::to_value(&standbys).unwrap();
        assert!(json["records"].is_array(), "{json}");
        let back: Standbys = serde_json::from_value(json).unwrap();
        assert_eq!(back, standbys);
    }

    #[test]
    fn too_many_records_are_refused() {
        let mut standbys = Standbys::default();
        for index in 0..MAX_STANDBYS {
            let app = AppId::new(format!("db{index}"), "default");
            standbys.records.insert(
                app.clone(),
                StandbyRecord {
                    app,
                    home: node("a"),
                    node: None,
                    generation: 0,
                    phase: StandbyPhase::Lost,
                    last_cut: None,
                    assigned_at_unix_ms: 0,
                    changed_at_unix_ms: 0,
                    reason: None,
                },
            );
        }
        assert!(matches!(
            standbys.apply(&assign("a", "b", 1), &ADMITTED),
            Err(StandbyRefusal::TooMany(_))
        ));
    }
}
