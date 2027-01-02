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
//! Each assignment has a **generation**, counted across the cluster from 1
//! ([`Standbys::last_generation`]), so it never repeats, not even for an
//! app deleted and re-created, or whose `[standby]` was dropped and
//! declared again. A new node, a new home or a new ownership epoch starts
//! a new generation, and every later change names the generation it was
//! decided at: a cut reported for an older assignment (a slow node's late
//! report, a node that was replaced) never lands on a newer one.
//!
//! An assignment is tied to the replica it copies: its ordinal, the node
//! it's placed on and the replica's ownership **epoch**
//! ([`crate::moves::Moves::epochs`]). The council admits an assignment, and
//! every cut for it, only while desired state still places that ordinal on
//! that home at that epoch ([`StandbyAdmission`]). Any change of epoch
//! re-seeds, even with the home unchanged (a cancelled move hands the
//! replica back to its source at a new epoch): the leader can't tell a
//! volume that came back untouched from one that didn't, and a full send is
//! the price of never building on a cut of someone else's data. A failover
//! rewrites the record in the same entry as its activation
//! ([`Standbys::hand_over`]), with the old home as the new standby and the
//! activated cut as its `base`.
//!
//! Cuts are ordered by a **sequence** the home numbers within a generation,
//! never by a clock. The home's clock only says when a cut was taken, for
//! the copy's age, and the council clamps it to the leader's clock when it
//! records the cut: a home clock running ahead can't make a copy look
//! fresher than the moment the leader heard of it.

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

/// How long a first copy may take beyond the app's `max_loss` before
/// `relish wtf` and the `standby_seeding_slow` alert call it slow. A first
/// copy sends the whole volume, which on a 1 Gb/s link is about 7 minutes
/// per 50 GB, so the window alone would flag every large volume.
pub const SEED_ALLOWANCE_SECS: u64 = 60 * 60;

/// How long a standby may seed its first copy, for an app whose window is
/// `max_loss_ms`, before it counts as slow.
pub fn seed_deadline_ms(max_loss_ms: u64) -> u64 {
    max_loss_ms.saturating_add(SEED_ALLOWANCE_SECS * 1000)
}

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
    /// Holds a cut young enough for the leader to fail over onto by itself.
    Current,
    /// Holds a cut the next one should have replaced
    /// ([`super::spec::late_copy_ms`]): it's too old for the leader to fail
    /// over onto by itself, or soon will be.
    Stale,
    /// No usable standby.
    Lost,
    /// A state this release doesn't know, from a leader on a later one:
    /// nothing says that the copy is good.
    #[serde(other)]
    Unknown,
}

impl StandbyState {
    /// The word `relish` prints.
    pub fn as_str(self) -> &'static str {
        match self {
            StandbyState::Seeding => "seeding",
            StandbyState::Current => "current",
            StandbyState::Stale => "stale",
            StandbyState::Lost => "lost",
            StandbyState::Unknown => "unknown",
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
    /// Its place among the generation's cuts, from 1: what orders them.
    pub sequence: u64,
    /// When the home took it, in milliseconds since the Unix epoch, on the
    /// home's clock, clamped to the leader's when recorded. The copy's age,
    /// and so the data a failover would lose, is counted from here.
    pub taken_at_unix_ms: u64,
    /// When the leader recorded it, on the leader's clock. 0 in a report,
    /// before it's recorded.
    pub recorded_at_unix_ms: u64,
    /// The replica's ownership epoch on the home when it took the cut.
    pub epoch: u64,
    /// The bytes the standby received for it: the whole volume for a seed,
    /// the difference for an incremental send.
    pub bytes: u64,
    /// Each volume's identity on the home, by mount path: the random id its
    /// provisioning record keeps from creation
    /// ([`crate::grill::volume::VolumeManager::identity_of`]). A volume
    /// recreated at the same path has another, so the council can tell it
    /// from the one it copied (review of #3288).
    pub volume_ids: BTreeMap<String, String>,
}

/// A volume made again in place on an app's home, which the council
/// refused to copy over the last whole cut of the old one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewVolumeInPlace {
    /// The node whose volume was made again.
    pub node: NodeId,
    /// The volume's mount path.
    pub volume: String,
    /// When the council refused the first cut of it, on the leader's clock.
    pub at_unix_ms: u64,
}

/// The newest whole cut any standby of an app holds, and where: kept
/// across a re-seed and a loss, so the copy a failover needs is never
/// forgotten while a new standby seeds, or while none can.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WholeCut {
    /// The node that holds it.
    pub node: NodeId,
    /// The generation it was received for.
    pub generation: u64,
    /// The cut.
    pub cut: StandbyCut,
}

/// One app's standby.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandbyRecord {
    /// The app.
    pub app: AppId,
    /// The node the copy is taken from: where the replica was placed when
    /// this generation was assigned.
    pub home: NodeId,
    /// The replica's ordinal.
    pub ordinal: u32,
    /// The replica's ownership epoch when this generation was assigned.
    pub epoch: u64,
    /// The node that holds the copy, or `None` when there's none
    /// ([`StandbyPhase::Lost`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodeId>,
    /// The assignment's generation, unique across the cluster.
    pub generation: u64,
    /// Where it stands.
    pub phase: StandbyPhase,
    /// The newest complete cut the leader has recorded for this generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_cut: Option<StandbyCut>,
    /// Set when a cut was refused because the home's volume was made again
    /// in place (a replaced disk, a wiped volumes directory): the copy of
    /// the old one is kept, and no node copies until the operator drops
    /// `[standby]` and applies it again. Never cleared but with the record.
    pub new_volume_in_place: Option<NewVolumeInPlace>,
    /// The node the app was first started afresh on, with a new volume,
    /// after its home was written off ([`Standbys::note_placement`]): the
    /// standby keeps the old volume's last copy from then on, wherever the
    /// app goes next, and back on its old home too (#3453). Never cleared
    /// but with the record: only dropping `[standby]` or deleting the app
    /// ends it.
    // `deserialize_with` turns off serde's "a missing Option is None": a
    // record without it would have let go of the copy.
    #[serde(deserialize_with = "Option::deserialize")]
    pub new_volume_on: Option<NodeId>,
    /// The newest complete cut recorded for any generation, and the node
    /// holding it (review of #3288). Unlike `last_cut`, a new assignment or
    /// a loss keeps it: until a newer whole cut of the same volume is
    /// recorded, it's the only copy there is. Replaced only by a newer
    /// cut, never cleared but with the record.
    pub last_whole_cut: Option<WholeCut>,
    /// A cut both the home and the standby of this generation already hold
    /// from an earlier one, which its first send may go against instead of
    /// a full seed. A failover sets it ([`Standbys::hand_over`]): the cut it
    /// activated, which the old home, now the standby, took itself; `None`
    /// means seed in full.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<StandbyCut>,
    /// Whether the standby node had room for the app's requests when it was
    /// assigned. It reserves nothing (decided question 7), so `false` says
    /// a failover there may wait for room.
    pub fits: bool,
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
    /// `None` without one.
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
                Some(age) if age <= super::spec::late_copy_ms(max_loss_ms) => StandbyState::Current,
                _ => StandbyState::Stale,
            },
        }
    }

    /// Whether the replica, just placed on `home` at `epoch`, starts on a
    /// volume that isn't the one this record copies (review of #3288): it's
    /// on another node, and no move carried it there. That happens only when
    /// an operator writes the home off (decommissions it) and the scheduler
    /// starts the replica afresh. The standby then holds the last copy of the old
    /// volume, which nothing else does.
    ///
    /// What carries the volume here is the last move that wasn't cancelled,
    /// at an epoch since the record's, if `home` was its target: a stopped
    /// app restored onto a node that's then written off starts empty on
    /// another one. (A failover rewrites the record itself,
    /// [`Standbys::hand_over`].) A later epoch alone says nothing: a
    /// cancelled move leaves one too, also with the app placed nowhere, its
    /// home retired or the app stopped under the move (#3453). And where the
    /// council has forgotten the move, it can't tell, so it keeps the copy
    /// (#3473); [`super::failover::bridged_by_cancels`], which lets a
    /// failover start from a copy, takes that the other way.
    ///
    /// Whatever the record's phase: a standby still seeding, or none at
    /// all, leaves [`Self::last_whole_cut`] as the only copy.
    ///
    /// The next move that does carry the volume makes the answer no, so the
    /// council asks once, as it places the replica, and stores it
    /// ([`Self::new_volume_on`]).
    fn starts_afresh(&self, home: &NodeId, epoch: u64, moves: &crate::moves::Moves) -> bool {
        let replica = crate::moves::Replica {
            app: self.app.clone(),
            ordinal: self.ordinal,
        };
        &self.home != home
            && self.last_whole_cut.is_some()
            && !moves
                .records
                .values()
                .rev()
                .find(|record| {
                    record.replica == replica
                        && (self.epoch..epoch).contains(&record.epoch)
                        && record.phase != crate::moves::MovePhase::Cancelled
                })
                .is_some_and(|last| &last.target == home)
    }

    /// Whether the record is held where it is, its copy kept for the old
    /// volume: the app runs on a new one, elsewhere or in place. Nothing
    /// copies, and the leader changes nothing, until the operator drops
    /// `[standby]`.
    pub fn held_back(&self) -> bool {
        self.new_volume_in_place.is_some() || self.new_volume_on.is_some()
    }

    /// Whether the current generation's standby holds a recorded whole cut
    /// of it: until then, an older copy may be the only one.
    pub fn settled(&self) -> bool {
        self.last_whole_cut.as_ref().is_some_and(|whole| {
            whole.generation == self.generation && Some(&whole.node) == self.node.as_ref()
        })
    }

    /// The cut a failover could start the app from, and the node holding
    /// it: [`Self::last_whole_cut`], whether or not a new standby is
    /// seeding or none can hold one. A failover adds its own conditions
    /// (the writer lease, quorum, the epoch against the replica's); this
    /// is only "a node holding a complete cut".
    pub fn usable_cut(&self) -> Option<(&NodeId, &StandbyCut)> {
        self.last_whole_cut
            .as_ref()
            .map(|whole| (&whole.node, &whole.cut))
    }
}

/// One change to the cluster's standbys: a Raft entry. Every change but
/// [`StandbyChange::Clear`] is the leader's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "change")]
pub enum StandbyChange {
    /// Give the app's standby to `node`, copied from the replica `ordinal`
    /// on `home` at ownership `epoch`. A node, home, ordinal or epoch other
    /// than the record's starts a new generation, seeding from nothing (or
    /// from `base`); the same assignment only refreshes `fits`.
    Assign {
        /// The app.
        app: AppId,
        /// Where the replica is placed.
        home: NodeId,
        /// The replica's ordinal.
        ordinal: u32,
        /// The replica's ownership epoch.
        epoch: u64,
        /// The node that's to hold the copy.
        node: NodeId,
        /// Whether it has room for the app's requests today.
        fits: bool,
        /// A cut it and the home both hold already, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<StandbyCut>,
        /// Why the last node was replaced, when one was.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// When, on the leader's clock.
        at_unix_ms: u64,
    },
    /// Record that the standby of `generation` holds `cut` complete: it
    /// received it whole, checked it and wrote its durable receipt. Applies
    /// only to that generation's node, at the record's epoch, while the
    /// replica is still placed on its home, and only to a cut later in the
    /// sequence than the one recorded.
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
    /// each other.
    Lose {
        /// The app.
        app: AppId,
        /// Where the replica is placed.
        home: NodeId,
        /// The replica's ordinal.
        ordinal: u32,
        /// The replica's ownership epoch.
        epoch: u64,
        /// Why, in words.
        reason: String,
        /// When.
        at_unix_ms: u64,
    },
    /// Forget the app's standby. The council also forgets it by itself when
    /// the app is deleted or its spec drops `[standby]`.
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
    /// Desired state doesn't place the replica where the change says, at
    /// that epoch.
    #[error(
        "{app}'s replica {ordinal} is on {actual} at epoch {actual_epoch}, not {named} at {epoch}"
    )]
    NotPlaced {
        /// The app.
        app: String,
        /// The ordinal.
        ordinal: u32,
        /// The home the change named.
        named: String,
        /// The epoch the change named.
        epoch: u64,
        /// Where it is, or `nowhere`.
        actual: String,
        /// Its epoch.
        actual_epoch: u64,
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
    /// A cut taken at another epoch than the assignment's.
    #[error("{app}'s cut {name} was taken at epoch {cut}, and its standby is at {record}")]
    OtherEpoch {
        /// The app.
        app: String,
        /// The cut.
        name: String,
        /// Its epoch.
        cut: u64,
        /// The record's.
        record: u64,
    },
    /// A cut of another volume than the whole cut recorded, at the same
    /// ownership epoch: the home's volume was recreated in place (a
    /// replaced disk, a wiped volumes directory, a reinstalled node).
    #[error(
        "{app}'s cut {name} is of a new volume at {volume} on its node, and its standby keeps \
         the last copy of the old one; to copy the new volume, first copy the old one's files \
         out on the standby's node, then drop [standby] from the app, which deletes that \
         copy, and apply it again"
    )]
    OtherVolume {
        /// The app.
        app: String,
        /// The cut.
        name: String,
        /// The mount path whose identity changed.
        volume: String,
    },
    /// A cut that leaves out a volume the last whole cut has and the spec
    /// still declares.
    #[error("{app}'s cut {name} has no copy of {volume}, which its last whole cut has")]
    MissingVolume {
        /// The app.
        app: String,
        /// The cut.
        name: String,
        /// The mount path left out.
        volume: String,
    },
    /// A cut for a standby held back since a volume was made again in
    /// place.
    #[error(
        "{app}'s volume {volume} was made again on {node}, and its standby keeps the last copy \
         of the old one; to copy the new volume, first copy the old one's files out on the \
         standby's node, then drop [standby] from the app, which deletes that copy, and apply \
         it again"
    )]
    HeldBack {
        /// The app.
        app: String,
        /// The node whose volume was made again.
        node: String,
        /// The volume.
        volume: String,
    },
    /// A cut for a standby held back since the app was started afresh on
    /// another node (#3453).
    #[error(
        "{app} was started afresh on {node} with a new volume, and its standby keeps the last \
         copy of the old one; to copy the new volume, {}",
        super::advice::start_over("the node holding it")
    )]
    StartedAfresh {
        /// The app.
        app: String,
        /// The node it was first started afresh on.
        node: String,
    },
    /// A cut no later in the sequence than the one recorded.
    #[error("{app}'s standby already holds cut {sequence} of its generation or a later one")]
    NotNewer {
        /// The app.
        app: String,
        /// The recorded cut's sequence.
        sequence: u64,
    },
    /// Too many records.
    #[error("{0} apps already have a standby")]
    TooMany(usize),
}

/// What desired state says about the app when the council applies a
/// change. Read from desired state, so every replica of the log decides the
/// same way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandbyAdmission {
    /// Whether the app exists with a `[standby]`.
    pub has_standby: bool,
    /// The node the change's replica ordinal is placed on, if it is.
    pub placed_on: Option<NodeId>,
    /// That replica's ownership epoch now.
    pub epoch: u64,
    /// The mount paths of the app's managed volumes in its spec now.
    pub volumes: Vec<String>,
}

impl StandbyAdmission {
    /// What `state` says about the app and replica `change` is about. A cut
    /// names no ordinal, so it's read for the record's.
    pub fn of(state: &crate::council::types::DesiredState, change: &StandbyChange) -> Self {
        let app = change.app();
        let ordinal = match change {
            StandbyChange::Assign { ordinal, .. } | StandbyChange::Lose { ordinal, .. } => {
                Some(*ordinal)
            }
            StandbyChange::Cut { .. } => state.standbys.get(app).map(|record| record.ordinal),
            StandbyChange::Clear { .. } => None,
        };
        let placed_on = ordinal.and_then(|ordinal| {
            state
                .scheduling
                .get(app)?
                .iter()
                .find(|placement| placement.ordinal == ordinal)
                .map(|placement| placement.node_id.clone())
        });
        let epoch = ordinal.map_or(0, |ordinal| {
            state.moves.epoch(&crate::moves::Replica {
                app: app.clone(),
                ordinal,
            })
        });
        Self {
            has_standby: state
                .apps
                .get(app)
                .is_some_and(|spec| spec.standby.is_some()),
            placed_on,
            epoch,
            volumes: state
                .apps
                .get(app)
                .map(|spec| {
                    spec.volumes
                        .iter()
                        .filter(|volume| volume.source.is_none())
                        .map(|volume| volume.path.display().to_string())
                        .collect()
                })
                .unwrap_or_default(),
        }
    }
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
    /// The cut wasn't recorded, and the record now says why: it's of a
    /// volume made again in place ([`StandbyRecord::new_volume_in_place`]).
    /// The council answers it as the refusal it carries, but keeps the
    /// note, so the standby stops copying (follow-up to #3288).
    HeldBack(StandbyRefusal),
}

/// Every app's standby.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Standbys {
    /// The last generation handed out, across the cluster.
    pub last_generation: u64,
    /// The records, by app.
    #[serde(with = "record_entries")]
    pub records: BTreeMap<AppId, StandbyRecord>,
}

/// `reason` cut to [`MAX_REASON_BYTES`] at a character boundary, as a
/// record keeps it.
pub fn bounded(reason: &str) -> String {
    if reason.len() <= MAX_REASON_BYTES {
        return reason.to_string();
    }
    let mut end = MAX_REASON_BYTES;
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    reason[..end].to_string()
}

fn placed(
    app: &AppId,
    home: &NodeId,
    ordinal: u32,
    epoch: u64,
    admission: &StandbyAdmission,
) -> Result<(), StandbyRefusal> {
    if admission.placed_on.as_ref() == Some(home) && admission.epoch == epoch {
        return Ok(());
    }
    Err(StandbyRefusal::NotPlaced {
        app: app.to_string(),
        ordinal,
        named: home.to_string(),
        epoch,
        actual: admission
            .placed_on
            .as_ref()
            .map_or_else(|| "nowhere".to_string(), ToString::to_string),
        actual_epoch: admission.epoch,
    })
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

    /// The apps whose old volume's last copy is on `node`, and lost with it:
    /// the record holds it back, or is about to, since `homeless` says the
    /// app waits for a node with its home gone for good.
    pub fn held_copies_on(
        &self,
        node: &str,
        homeless: impl Fn(&StandbyRecord) -> bool,
    ) -> Vec<AppId> {
        self.records
            .values()
            .filter(|record| record.held_back() || homeless(record))
            .filter(|record| {
                record
                    .last_whole_cut
                    .as_ref()
                    .is_some_and(|whole| whole.node.0 == node)
            })
            .map(|record| record.app.clone())
            .collect()
    }

    /// Forget `app`'s record: the app is gone, or its spec has no
    /// `[standby]`. The generation counter keeps counting.
    pub fn forget(&mut self, app: &AppId) -> bool {
        self.records.remove(app).is_some()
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
                ordinal,
                epoch,
                node,
                fits,
                base,
                reason,
                at_unix_ms,
            } => {
                if !admission.has_standby {
                    return Err(StandbyRefusal::NoStandby(app.to_string()));
                }
                if node == home {
                    return Err(StandbyRefusal::OnItsHome {
                        app: app.to_string(),
                        node: node.to_string(),
                    });
                }
                placed(app, home, *ordinal, *epoch, admission)?;
                if let Some(record) = self.records.get_mut(app)
                    && &record.home == home
                    && record.ordinal == *ordinal
                    && record.epoch == *epoch
                    && record.node.as_ref() == Some(node)
                {
                    if record.fits == *fits {
                        return Ok(StandbyApplied::Unchanged);
                    }
                    record.fits = *fits;
                    record.changed_at_unix_ms = *at_unix_ms;
                    return Ok(StandbyApplied::Recorded);
                }
                self.room_for(app)?;
                self.last_generation += 1;
                let last_whole_cut = self.last_whole_cut(app);
                let (new_volume_in_place, new_volume_on) = self.holds(app);
                self.records.insert(
                    app.clone(),
                    StandbyRecord {
                        app: app.clone(),
                        home: home.clone(),
                        ordinal: *ordinal,
                        epoch: *epoch,
                        node: Some(node.clone()),
                        generation: self.last_generation,
                        phase: StandbyPhase::Seeding,
                        last_cut: None,
                        new_volume_in_place,
                        new_volume_on,
                        last_whole_cut,
                        base: base.clone(),
                        fits: *fits,
                        assigned_at_unix_ms: *at_unix_ms,
                        changed_at_unix_ms: *at_unix_ms,
                        reason: reason.as_deref().map(bounded),
                    },
                );
                Ok(StandbyApplied::Recorded)
            }
            StandbyChange::Cut {
                app,
                generation,
                node,
                cut,
                at_unix_ms,
            } => self.cut(app, *generation, node, cut, *at_unix_ms, admission),
            StandbyChange::Lose {
                app,
                home,
                ordinal,
                epoch,
                reason,
                at_unix_ms,
            } => {
                if !admission.has_standby {
                    return Err(StandbyRefusal::NoStandby(app.to_string()));
                }
                placed(app, home, *ordinal, *epoch, admission)?;
                let reason = bounded(reason);
                if let Some(record) = self.records.get(app)
                    && record.phase == StandbyPhase::Lost
                    && &record.home == home
                    && record.ordinal == *ordinal
                    && record.epoch == *epoch
                    && record.reason.as_deref() == Some(reason.as_str())
                {
                    return Ok(StandbyApplied::Unchanged);
                }
                self.room_for(app)?;
                // A new generation: whatever an earlier one's node reports
                // late lands nowhere.
                self.last_generation += 1;
                let last_whole_cut = self.last_whole_cut(app);
                let (new_volume_in_place, new_volume_on) = self.holds(app);
                self.records.insert(
                    app.clone(),
                    StandbyRecord {
                        app: app.clone(),
                        home: home.clone(),
                        ordinal: *ordinal,
                        epoch: *epoch,
                        node: None,
                        generation: self.last_generation,
                        phase: StandbyPhase::Lost,
                        last_cut: None,
                        new_volume_in_place,
                        new_volume_on,
                        last_whole_cut,
                        base: None,
                        fits: false,
                        assigned_at_unix_ms: *at_unix_ms,
                        changed_at_unix_ms: *at_unix_ms,
                        reason: Some(reason),
                    },
                );
                Ok(StandbyApplied::Recorded)
            }
            StandbyChange::Clear { app } => Ok(if self.forget(app) {
                StandbyApplied::Cleared
            } else {
                StandbyApplied::Unchanged
            }),
        }
    }

    /// Rewrite `app`'s record for a failover (#2114), in the failover's own
    /// entry: the replica's new home is `home`, at `epoch`; its standby is
    /// the old home, `node`, in a new generation that starts from `base`,
    /// the cut the failover activated, which both nodes hold. The old home
    /// may never come back: then the leader hands the standby on, as for
    /// any standby node that's gone.
    pub fn hand_over(
        &mut self,
        app: &AppId,
        home: &NodeId,
        node: &NodeId,
        epoch: u64,
        base: StandbyCut,
        at_unix_ms: u64,
    ) {
        let ordinal = self.records.get(app).map_or(0, |record| record.ordinal);
        self.last_generation += 1;
        self.records.insert(
            app.clone(),
            StandbyRecord {
                app: app.clone(),
                home: home.clone(),
                ordinal,
                epoch,
                node: Some(node.clone()),
                generation: self.last_generation,
                phase: StandbyPhase::Seeding,
                last_cut: None,
                base: Some(base),
                // It ran the app until now.
                fits: true,
                assigned_at_unix_ms: at_unix_ms,
                changed_at_unix_ms: at_unix_ms,
                reason: Some(bounded(&format!(
                    "{app} failed over from {node} to {home}; {node} becomes its standby once it's \
                     back"
                ))),
                // An operator who failed a held-back app over chose the
                // copy over the new volume: the new generation copies it.
                new_volume_in_place: None,
                // Refused while the app is started afresh
                // ([`super::failover::usable_for`]).
                new_volume_on: None,
                // The cut it activated is the newest whole one of this
                // volume, now the new home's.
                last_whole_cut: self
                    .records
                    .get(app)
                    .and_then(|record| record.last_whole_cut.clone()),
            },
        );
    }

    /// Note that the council placed `app`'s replica on `home` at `epoch`. The
    /// first time that starts it afresh, with the old volume's last copy
    /// left on its standby, the record holds that copy from then on.
    pub fn note_placement(
        &mut self,
        app: &AppId,
        home: &NodeId,
        epoch: u64,
        moves: &crate::moves::Moves,
    ) {
        if let Some(record) = self.records.get_mut(app)
            && record.new_volume_on.is_none()
            && record.starts_afresh(home, epoch, moves)
        {
            record.new_volume_on = Some(home.clone());
        }
    }

    /// What holds the app's record back so far, which a new assignment or a
    /// loss keeps.
    fn holds(&self, app: &AppId) -> (Option<NewVolumeInPlace>, Option<NodeId>) {
        self.records.get(app).map_or((None, None), |record| {
            (
                record.new_volume_in_place.clone(),
                record.new_volume_on.clone(),
            )
        })
    }

    /// The app's newest whole cut so far, which a new assignment or a loss
    /// keeps.
    fn last_whole_cut(&self, app: &AppId) -> Option<WholeCut> {
        self.records
            .get(app)
            .and_then(|record| record.last_whole_cut.clone())
    }

    fn room_for(&self, app: &AppId) -> Result<(), StandbyRefusal> {
        if !self.records.contains_key(app) && self.records.len() >= MAX_STANDBYS {
            return Err(StandbyRefusal::TooMany(self.records.len()));
        }
        Ok(())
    }

    fn cut(
        &mut self,
        app: &AppId,
        generation: u64,
        node: &NodeId,
        cut: &StandbyCut,
        at_unix_ms: u64,
        admission: &StandbyAdmission,
    ) -> Result<StandbyApplied, StandbyRefusal> {
        let record = self
            .records
            .get_mut(app)
            .ok_or_else(|| StandbyRefusal::NoRecord(app.to_string()))?;
        if let Some(first) = &record.new_volume_on {
            return Err(StandbyRefusal::StartedAfresh {
                app: app.to_string(),
                node: first.to_string(),
            });
        }
        if let Some(held) = &record.new_volume_in_place {
            return Err(StandbyRefusal::HeldBack {
                app: app.to_string(),
                node: held.node.to_string(),
                volume: held.volume.clone(),
            });
        }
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
        placed(app, &record.home, record.ordinal, record.epoch, admission)?;
        if cut.epoch != record.epoch {
            return Err(StandbyRefusal::OtherEpoch {
                app: app.to_string(),
                name: cut.name.clone(),
                cut: cut.epoch,
                record: record.epoch,
            });
        }
        if let Some(last) = &record.last_cut {
            if last.name == cut.name && last.sequence == cut.sequence {
                return Ok(StandbyApplied::Unchanged);
            }
            if cut.sequence <= last.sequence {
                return Err(StandbyRefusal::NotNewer {
                    app: app.to_string(),
                    sequence: last.sequence,
                });
            }
        }
        if let Some(whole) = &record.last_whole_cut
            && let Some(volume) = missing_volume(&whole.cut, cut, &admission.volumes)
        {
            return Err(StandbyRefusal::MissingVolume {
                app: app.to_string(),
                name: cut.name.clone(),
                volume,
            });
        }
        if let Some(volume) = record
            .last_whole_cut
            .as_ref()
            .and_then(|whole| other_volume(&whole.cut, cut))
        {
            let refusal = StandbyRefusal::OtherVolume {
                app: app.to_string(),
                name: cut.name.clone(),
                volume: volume.clone(),
            };
            record.new_volume_in_place = Some(NewVolumeInPlace {
                node: record.home.clone(),
                volume,
                at_unix_ms,
            });
            record.changed_at_unix_ms = at_unix_ms;
            return Ok(StandbyApplied::HeldBack(refusal));
        }
        let recorded = StandbyCut {
            taken_at_unix_ms: cut.taken_at_unix_ms.min(at_unix_ms),
            recorded_at_unix_ms: at_unix_ms,
            ..cut.clone()
        };
        record.last_whole_cut = Some(WholeCut {
            node: node.clone(),
            generation,
            cut: recorded.clone(),
        });
        record.last_cut = Some(recorded);
        record.phase = StandbyPhase::Current;
        record.changed_at_unix_ms = at_unix_ms;
        Ok(StandbyApplied::Recorded)
    }
}

/// The mount path of a volume `cut` copies from another volume than
/// `whole` did, at the same ownership epoch, if there is one. A move
/// hands the replica a new epoch and carries the volume, so a new epoch
/// is the same data, whatever the identity on its new node.
fn other_volume(whole: &StandbyCut, cut: &StandbyCut) -> Option<String> {
    if whole.epoch != cut.epoch {
        return None;
    }
    cut.volume_ids
        .iter()
        .find(|(volume, id)| {
            whole
                .volume_ids
                .get(*volume)
                .is_some_and(|whole_id| whole_id != *id)
        })
        .map(|(volume, _)| volume.clone())
}

/// A volume `whole` copied, which the spec still declares (`declared`), and
/// that `cut` has no copy of: a cut missing a volume isn't the app's data.
fn missing_volume(whole: &StandbyCut, cut: &StandbyCut, declared: &[String]) -> Option<String> {
    whole
        .volume_ids
        .keys()
        .find(|volume| declared.contains(volume) && !cut.volume_ids.contains_key(*volume))
        .cloned()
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
mod tests;
