//! The move record in council state, and the changes that move it (#657).
//!
//! A move hands one logical replica (an app's ordinal) from a source node to
//! a target node. Who may run that replica is an **ownership epoch**, kept
//! per replica in [`Moves::epochs`]. Every move that hands the replica to a
//! node bumps it: activation hands it to the target, a cancel before
//! activation hands it back to the source. A node that gave a replica up
//! keeps a durable fence at the epoch it gave up ([`super::fence`]), and it
//! runs the replica again only when the council hands it a higher epoch. So
//! a delayed or duplicated message, or a Bun that restarts, can never bring
//! back an execution the council has moved on from.
//!
//! The record follows the research's state machine (section 5.6 of
//! `docs/plans/2026-09-28-research-container-migration.md`):
//!
//! ```text
//! Requested -> Prepared -> SourceFenced -> StateReady -> ActivationAuthorised
//!           -> Active -> SourceIndependent -> Completed
//! ```
//!
//! with `Cancelled` before activation and `RecoveryRequired` from any phase.
//! [`MovePhase::ActivationAuthorised`] is a one-way door: it commits with
//! the replica's placement on the target, and nothing after it can put the
//! source's older state back.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::meat::NodeId;
use crate::meat::types::AppId;

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// How many finished moves the council keeps for `relish move status`.
pub const FINISHED_MOVES_KEPT: usize = 50;

/// The most moves that may be in flight across the cluster at once.
pub const MAX_LIVE_MOVES: usize = 64;

/// A move's id, counted from 1 across the cluster.
#[derive(
    Debug, Clone, Copy, Hash, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default,
)]
#[serde(transparent)]
pub struct MoveId(pub u64);

impl fmt::Display for MoveId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "m{}", self.0)
    }
}

impl std::str::FromStr for MoveId {
    type Err = String;

    /// Reads `m12` or `12`.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let digits = text.strip_prefix('m').unwrap_or(text);
        digits
            .parse::<u64>()
            .ok()
            .filter(|id| *id > 0)
            .map(MoveId)
            .ok_or_else(|| format!("{text:?} is not a move id (such as m12)"))
    }
}

/// One logical replica: an app and the ordinal its instance is named after
/// (`{app}-{ordinal}`). A move keeps it; the replica's service name and DNS
/// don't change.
#[derive(Debug, Clone, Hash, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Replica {
    /// The app.
    pub app: AppId,
    /// Its ordinal, unique within the app across the cluster.
    pub ordinal: u32,
}

impl fmt::Display for Replica {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}/{}-{}",
            self.app.namespace, self.app.name, self.ordinal
        )
    }
}

/// What a move preserves. A cold move stops the replica on the source and
/// starts it fresh on the target, carrying its managed volumes; a restore is
/// a cold move whose data comes from an archive in an object store instead
/// (#2115); a failover starts it on its standby from the standby's newest
/// cut, with the source gone (#2114). Checkpoint moves are Later (#658)
/// and live moves come after 1.0.0 (#1185).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum MoveMode {
    /// Stop, carry managed data, start.
    #[default]
    Cold,
    /// The source is dead (or an operator says it's off): start from the
    /// standby's cut (#2114). Written only by the council's failover entry
    /// ([`crate::standby::failover`]), already activated.
    Failover,
    /// Unpack archives into the target's staging, switch them in, start
    /// (#2115). The source is the volumes' old home, whose copy becomes a
    /// tombstone; nothing is read from it.
    Restore,
}

impl MoveMode {
    /// The word `relish move status` prints.
    pub fn as_str(self) -> &'static str {
        match self {
            MoveMode::Cold => "cold",
            MoveMode::Failover => "failover",
            MoveMode::Restore => "restore",
        }
    }
}

/// Where a restore's data comes from (#2115): an object store, and one
/// archive for each of the app's managed volumes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestoreSource {
    /// The object store, as `[storage.snapshots] upload_url` names it
    /// (`file://`, `s3://`, `gs://`). The target opens it with the
    /// credentials in its own environment.
    pub from: String,
    /// The archive for each volume, in the app's volume order.
    pub archives: Vec<RestoreArchive>,
    /// Why the target couldn't restore, as the archive reader's stable code
    /// (`corrupted`, `wrong_key`, ...), once it has failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// The node the operator stated is powered off: the app's home, whose
    /// fence the restore then goes on without (`--node-is-off`, #3265
    /// review). Gossip alone can't tell a dead node from a cut-off one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_off: Option<String>,
    /// Whether the app was stopped when the restore was requested. A
    /// stopped app stays stopped after its restore; the operator starts it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub app_stopped: bool,
    /// When the home's writer lease has run out by the leader's count, in
    /// milliseconds since the Unix epoch on the leader's clock, while a
    /// restore of a standby-protected app that skips its home's fence
    /// waits for it before activating (#2114): a home that's cut off
    /// rather than powered off runs the app until then. For people to
    /// read (`relish move status`); the leader decides from its own count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer_lease_until_unix_ms: Option<u64>,
}

/// One volume of a restore, and the archive it comes back from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestoreArchive {
    /// The volume's mount path in the app's spec.
    pub volume: String,
    /// The archive's manifest key in the object store, as `relish snapshot
    /// list --from` shows it.
    pub manifest: String,
    /// The size the app's spec gives the volume now, which the target's new
    /// subvolume or loop image gets; `None` for an unsized volume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
}

/// Where a move stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MovePhase {
    /// Committed; the target is getting ready. The source still runs.
    Requested,
    /// The target holds the incoming replica and has what it needs to start
    /// it (its image). The source is told to stop.
    Prepared,
    /// The source has written its retirement fence and stopped the replica.
    SourceFenced,
    /// The target holds the replica's state (its volumes, once they move).
    StateReady,
    /// The one-way door: the replica's placement is the target's, at a new
    /// epoch, and the target may start it.
    ActivationAuthorised,
    /// The target has tried to start the replica. It may be running even if
    /// the start reported an error, so it's never treated as not started.
    Active,
    /// Nothing on the source is needed any more.
    SourceIndependent,
    /// The replica runs healthy on the target.
    Completed,
    /// Stopped before activation; the replica stays with the source, at a
    /// new epoch, and the source runs it again.
    Cancelled,
    /// After activation, the move couldn't confirm the replica started or
    /// turned healthy on the target. The replica stays placed on the target,
    /// which keeps running or retrying it; the move holds it there (no other
    /// node gets it) until an operator resolves the move, or the leader
    /// releases it because the target is down or retired.
    RecoveryRequired,
    /// Ended after activation without completing: an operator resolved it,
    /// or the leader released it because its target went down or was
    /// retired. The replica is ordinary again, and the scheduler places it
    /// as it would any other.
    Released,
}

impl MovePhase {
    /// The phase after this one on the way to `Completed`, if there is one.
    pub fn next(self) -> Option<MovePhase> {
        use MovePhase::*;
        match self {
            Requested => Some(Prepared),
            Prepared => Some(SourceFenced),
            SourceFenced => Some(StateReady),
            StateReady => Some(ActivationAuthorised),
            ActivationAuthorised => Some(Active),
            Active => Some(SourceIndependent),
            SourceIndependent => Some(Completed),
            Completed | Cancelled | RecoveryRequired | Released => None,
        }
    }

    /// Whether the move has ended.
    pub fn is_finished(self) -> bool {
        matches!(
            self,
            MovePhase::Completed
                | MovePhase::Cancelled
                | MovePhase::RecoveryRequired
                | MovePhase::Released
        )
    }

    /// Whether activation has been authorised: from here the target's
    /// execution is the replica's current one, whatever happens next.
    pub fn activated(self) -> bool {
        matches!(
            self,
            MovePhase::ActivationAuthorised
                | MovePhase::Active
                | MovePhase::SourceIndependent
                | MovePhase::Completed
        )
    }

    /// Whether the move got past activation, ended or not: the target's copy
    /// became the replica's (a move is held for recovery, or released, only
    /// after activation).
    pub fn past_activation(self) -> bool {
        self.activated() || matches!(self, MovePhase::RecoveryRequired | MovePhase::Released)
    }

    /// Whether the source has been asked to give the replica up.
    pub fn source_told_to_stop(self) -> bool {
        !matches!(self, MovePhase::Requested | MovePhase::Cancelled)
    }

    /// The name `relish move status` prints.
    pub fn as_str(self) -> &'static str {
        use MovePhase::*;
        match self {
            Requested => "requested",
            Prepared => "prepared",
            SourceFenced => "source-fenced",
            StateReady => "state-ready",
            ActivationAuthorised => "activation-authorised",
            Active => "active",
            SourceIndependent => "source-independent",
            Completed => "completed",
            Cancelled => "cancelled",
            RecoveryRequired => "recovery-required",
            Released => "released",
        }
    }
}

impl fmt::Display for MovePhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One move of one replica.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoveRecord {
    /// Its id.
    pub id: MoveId,
    /// The replica it moves.
    pub replica: Replica,
    /// Where the replica runs before the move.
    pub source: NodeId,
    /// Where it runs after.
    pub target: NodeId,
    /// What the move preserves.
    pub mode: MoveMode,
    /// The replica's ownership epoch when the move was requested: the
    /// source owns the replica at this epoch, and fences it at this epoch.
    /// Activation hands the target `epoch + 1`.
    pub epoch: u64,
    /// [`crate::meat::deploy_types::rollout_fingerprint`] of the app's spec
    /// when the move was requested. A new spec before activation cancels
    /// the move: the target would start a version the source never ran.
    pub spec_fingerprint: String,
    /// Where it stands.
    pub phase: MovePhase,
    /// Whether the replica's managed volumes travel with it: the target must
    /// hold their copy before activation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub carries_volumes: bool,
    /// The mount paths of the volumes it carries, from the app's spec when
    /// it was requested.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<String>,
    /// Whether one of them has a size (loop-ext4 or a Btrfs quota), which
    /// the target must be able to enforce (#657 step 3).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sized_volumes: bool,
    /// Who asked for it: a person's or token's name, or `drain`.
    pub requested_by: String,
    /// Why it was asked for: an operator's `relish move`, or a drain of
    /// its source (`relish drain --move-volumes`). `requested_by` is for
    /// people; this is for readers that must tell the two apart.
    pub cause: MoveCause,
    /// When it was requested, in milliseconds since the Unix epoch.
    pub requested_at_unix_ms: u64,
    /// When it last changed phase.
    pub changed_at_unix_ms: u64,
    /// How many bytes of the move's volumes the target had written, the
    /// last time the leader committed its progress.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub imported_bytes: u64,
    /// How many files, directories and links the target had made by then
    /// (#3176).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub imported_entries: u64,
    /// How far the move's volumes have got as the leader last noted it, for
    /// people to read (#3178): the source's hashing, then the target's
    /// copy. `None` before the leader has heard of either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer: Option<Transfer>,
    /// Why it was cancelled or needs recovery, in words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The phase it was in when it was cancelled or needed recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_in: Option<MovePhase>,
    /// What a failover started from, and what it lost: only for
    /// [`MoveMode::Failover`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failover: Option<FailoverFacts>,
    /// For a restore, the archives it unpacks (#2115).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore: Option<RestoreSource>,
}

/// What a failover started the replica from, and how much it lost (#2114):
/// the promise the app's `max_loss` made, kept or not, in numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailoverFacts {
    /// The standby's cut the target started from.
    pub cut: crate::standby::StandbyCut,
    /// The standby assignment's generation it was recorded for.
    pub generation: u64,
    /// Whether the leader decided it (the home dead and silent), or an
    /// operator did (`relish volumes failover`).
    pub automatic: bool,
    /// The app's window when it failed over, in milliseconds.
    pub max_loss_ms: u64,
    /// How old the cut was when the failover activated, in milliseconds:
    /// the writes the home took after the cut, up to this long's worth, are
    /// on the old home's copy and not on the new one. Both ends are leader
    /// wall clocks: the failover's leader's now, and the cut's time, which
    /// the leader that recorded it clamped to its own clock. Two leaders'
    /// clocks, kept close by NTP; it's an estimate shown to people, and no
    /// decision rests on it. If the new home activated a newer cut than
    /// this one (the named one pruned), it lost less: this is the bound.
    pub cut_age_ms: u64,
    /// The most the failover lost, in milliseconds: from the cut to the
    /// home's last contact with the leader, both on the leader's clock
    /// (the cut's time clamped to the leader that recorded it). The time
    /// spent waiting for the home to be called dead isn't in it: nothing
    /// was written then. What the home could still write under its last
    /// lease after that word is (`standby::failover::lease_tail_ms`), so
    /// it's "up to". Judged against `max_loss_ms`.
    pub loss_bound_ms: u64,
    /// How long this leader had seen the home dead when it decided, in
    /// milliseconds; `None` for an operator's failover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_dead_for_ms: Option<u64>,
}

impl FailoverFacts {
    /// Whether the cut was older than the app's window: the failover lost
    /// more than the app said it accepts.
    pub fn over_window(&self) -> bool {
        self.loss_bound_ms > self.max_loss_ms
    }
}

/// Which stage of carrying a move's volumes a [`Transfer`] describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TransferStage {
    /// The source is hashing the volumes for their manifests.
    Hashing,
    /// The source has built the manifests; the target hasn't copied
    /// anything yet.
    Hashed,
    /// The target is copying the volumes.
    Copying,
}

/// How far a move's volumes have got, as the leader saw it (#3178).
/// `relish move status` and `relish drain status` show it; the leader's
/// decisions read its own watch and `imported_bytes`, never this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transfer {
    /// The stage.
    pub stage: TransferStage,
    /// Bytes the source has read (hashing) or the target has written
    /// (copying).
    pub bytes: u64,
    /// Files, directories and links described or made.
    pub entries: u64,
    /// Which attempt this is, from 1: the transfer starts again when the
    /// target's copy or the source's hashing fails and starts over, or a
    /// node's Bun restarts (#3175).
    pub attempt: u32,
    /// When the attempt's stage started, in milliseconds since the Unix
    /// epoch by the clock of the node doing it (the source while it hashes,
    /// the target while it copies). Only ever compared for equality with a
    /// start by the same node: clocks go back.
    pub started_at_unix_ms: u64,
    /// When the source's hashing this stage builds on started, by the
    /// source's clock: the hashing's own start, and for the copy the
    /// hashing whose manifests it copies, when the leader knows it. A
    /// hashing seen after the copy started again only if its start differs
    /// from this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hashing_started_at_unix_ms: Option<u64>,
    /// When the leader last saw the counts grow, in milliseconds since the
    /// Unix epoch by the leader's clock.
    pub grew_at_unix_ms: u64,
}

impl Transfer {
    /// Whether `next` is a new attempt: the copy started again (another
    /// start), the hashing did, or the source hashes again after a copy,
    /// which means the copy will start over. Its counts start from zero.
    ///
    /// A hashing seen after a copy is a new attempt only when it isn't the
    /// hashing the copy was built on: a new leader whose first sight is the
    /// source's finished hash, before the target's report has reached it,
    /// sees the same copy, not a new one (#3175 review).
    pub fn restarted_by(&self, next: &Transfer) -> bool {
        match (self.stage, next.stage) {
            (TransferStage::Copying, TransferStage::Copying) => {
                next.started_at_unix_ms != self.started_at_unix_ms
            }
            (TransferStage::Copying, _) => self
                .hashing_started_at_unix_ms
                .is_some_and(|built_on| built_on != next.started_at_unix_ms),
            (_, TransferStage::Copying) => false,
            _ => next.started_at_unix_ms != self.started_at_unix_ms,
        }
    }

    /// Whether `next` may replace this note: a new attempt numbered one
    /// more, or the same attempt further on (a later stage, or the same
    /// stage with more counted). Within an attempt a note never goes back,
    /// so what people read only grows, and a new attempt says so.
    pub fn followed_by(&self, next: &Transfer) -> bool {
        if self.restarted_by(next) {
            return next.attempt == self.attempt.saturating_add(1);
        }
        if next.attempt != self.attempt {
            return false;
        }
        match (self.stage, next.stage) {
            (TransferStage::Hashing | TransferStage::Hashed, TransferStage::Copying) => true,
            (TransferStage::Hashing, TransferStage::Hashed) => {
                next.started_at_unix_ms == self.started_at_unix_ms
            }
            (old, new) if old == new => {
                next.started_at_unix_ms == self.started_at_unix_ms
                    && next.bytes >= self.bytes
                    && next.entries >= self.entries
                    && (next.bytes, next.entries) != (self.bytes, self.entries)
            }
            _ => false,
        }
    }

    /// This note as the next one after `noted`: numbered as the attempt
    /// it belongs to, and for a copy whose hashing the leader didn't see,
    /// built on the hashing `noted` names.
    pub fn numbered_after(mut self, noted: Option<&Transfer>) -> Transfer {
        if self.stage == TransferStage::Copying && self.hashing_started_at_unix_ms.is_none() {
            self.hashing_started_at_unix_ms = noted.and_then(|noted| match noted.stage {
                TransferStage::Copying => noted.hashing_started_at_unix_ms,
                TransferStage::Hashing | TransferStage::Hashed => Some(noted.started_at_unix_ms),
            });
        }
        self.attempt = match noted {
            None => 1,
            Some(noted) if noted.restarted_by(&self) => noted.attempt.saturating_add(1),
            Some(noted) => noted.attempt,
        };
        self
    }

    /// The transfer in words: `the source is hashing the volumes: 5.0 GiB
    /// and 340 entries read`. `relish move status` and `relish drain
    /// status` print it.
    pub fn describe(&self) -> String {
        let bytes = crate::units::format_bytes(self.bytes);
        let entries = match self.entries {
            1 => "1 entry".to_string(),
            count => format!("{count} entries"),
        };
        let again = if self.attempt > 1 {
            format!(" (attempt {}, from zero)", self.attempt)
        } else {
            String::new()
        };
        match self.stage {
            TransferStage::Hashing => {
                format!("the source is hashing the volumes{again}: {bytes} and {entries} read")
            }
            TransferStage::Hashed => format!(
                "the source has hashed the volumes{again} ({bytes} in {entries}); the copy \
                 hasn't started"
            ),
            TransferStage::Copying => {
                format!("the target is copying the volumes{again}: {bytes} and {entries} written")
            }
        }
    }
}

impl MoveRecord {
    /// The epoch the target runs the replica at once activation commits.
    pub fn target_epoch(&self) -> u64 {
        self.epoch + 1
    }

    /// Whether it restores from an archive rather than carrying data from
    /// its source.
    pub fn is_restore(&self) -> bool {
        self.restore.is_some()
    }
}

/// What `relish move` sends to `POST /v1/moves`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveCommand {
    /// The app.
    pub app: String,
    /// Its namespace.
    pub namespace: String,
    /// The replica's ordinal; may be left out when the app has one replica.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replica: Option<u32>,
    /// The node to move it to.
    pub to: String,
    /// What the move preserves.
    #[serde(default)]
    pub mode: MoveMode,
}

/// What `relish snapshot restore --from` sends to `POST /v1/moves/restore`
/// (#2115).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreCommand {
    /// The app.
    pub app: String,
    /// Its namespace.
    pub namespace: String,
    /// The object store the archives are in.
    pub from: String,
    /// The archive for each volume: its mount path and its manifest key.
    pub archives: Vec<RestoreChoice>,
    /// The node to restore onto; `None` lets the leader pick one the app
    /// fits on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// The operator's statement that the app's home is powered off
    /// (`--node-is-off NODE`): needed whenever gossip can't see the home.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_is_off: Option<String>,
}

/// One volume's archive in a [`RestoreCommand`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreChoice {
    /// The volume's mount path.
    pub volume: String,
    /// The archive's manifest key.
    pub manifest: String,
}

/// What `GET /v1/moves` answers: the moves in flight and the last ones that
/// ended, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveListing {
    /// The moves.
    pub moves: Vec<MoveRecord>,
}

/// Why a move was asked for (#657 step 4 review): an operator's `relish
/// move`, or a drain of the source node with `--move-volumes`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "kind")]
#[serde(deny_unknown_fields)]
pub enum MoveCause {
    /// `relish move`, by whoever `requested_by` names.
    #[default]
    Operator,
    /// A drain of `node` that moves volumes.
    Drain {
        /// The node being drained.
        node: String,
    },
    /// A failover of the replica onto its standby (#2114), decided by the
    /// leader or asked for by `requested_by` with `relish volumes failover`.
    Failover {
        /// The leader decided it.
        automatic: bool,
    },
}

/// How a target pulls a moved replica's volumes from the source's API, as
/// the leader that admits the move sees its cluster. A volume is app data,
/// so it may only go to a peer the source can prove is the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VolumeTransport {
    /// The cluster has node certificates: the source checks the target's.
    NodeCertificates,
    /// No node certificates, and the leader's node config sets
    /// `[security] allow_insecure_volume_transfer` (development only).
    InsecureOptIn,
    /// No node certificates and no opt-in: a volume move is refused.
    Unauthenticated,
}

/// One change to the cluster's moves: a Raft entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "change")]
#[serde(deny_unknown_fields)]
pub enum MoveChange {
    /// Start a move. The council gives it the next id.
    Request {
        /// The replica.
        replica: Replica,
        /// Where it runs now.
        source: NodeId,
        /// Where it should run.
        target: NodeId,
        /// What it preserves.
        mode: MoveMode,
        /// Who asked.
        requested_by: String,
        /// Why: an operator, or a drain.
        cause: MoveCause,
        /// How the target could pull the replica's volumes, as the leader
        /// that took the request saw it.
        transport: VolumeTransport,
        /// When.
        at_unix_ms: u64,
        /// A fresh random id the proposer drew. The council keeps the first
        /// one it admits as [`Moves::council_id`] and ignores the rest.
        #[serde(default)]
        council_id: String,
        /// For a restore (`mode` is [`MoveMode::Restore`]), where its data
        /// comes from (#2115). Boxed: the other changes are small.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restore: Option<Box<RestoreSource>>,
    },
    /// Note that the target's import of the move's volumes has reached
    /// `bytes` and `entries` (#657 step 2 review round 2, R2S-1; #3176).
    /// Applies only while the move at `epoch` is `SourceFenced`, and only
    /// to counts further than the record holds; it moves `changed_at`, so
    /// a clock read from the record sees a copy that keeps going as alive.
    Progress {
        /// The move.
        id: MoveId,
        /// The epoch the leader saw it at.
        epoch: u64,
        /// Bytes the target has written.
        bytes: u64,
        /// Files, directories and links the target has made.
        entries: u64,
        /// When the import attempt started, by the target's clock: counts
        /// of an attempt the record's note doesn't name are refused
        /// (#3175).
        started_at_unix_ms: u64,
        /// When.
        at_unix_ms: u64,
    },
    /// Note that the move was alive at `at_unix_ms` though no byte was
    /// copied: its source was hashing the volumes at the floor's pace or
    /// better, or had just finished (#3138). It only moves `changed_at`,
    /// and only forward, while the move at `epoch` is `SourceFenced`.
    /// [`MoveChange::Progress`] keeps its one meaning, that the copy grew.
    Alive {
        /// The move.
        id: MoveId,
        /// The epoch the leader saw it at.
        epoch: u64,
        /// When the leader last had proof of it.
        at_unix_ms: u64,
    },
    /// Note how far the move's volumes have got (#3178), for people to
    /// read. Applies only while the move at `epoch` is `SourceFenced`, and
    /// only when the note follows the record's
    /// ([`Transfer::followed_by`]). It doesn't move `changed_at`: only
    /// [`MoveChange::Progress`] and [`MoveChange::Alive`], which the leader
    /// sends on proof of pace, may.
    Counted {
        /// The move.
        id: MoveId,
        /// The epoch the leader saw it at.
        epoch: u64,
        /// How far it is.
        transfer: Transfer,
    },
    /// Note that a restore waits, before activating, for its home's writer
    /// lease to run out, at `until_unix_ms` by the leader's clock (#2114),
    /// for people to read. Applies only to a restore at `epoch` that
    /// hasn't activated, and doesn't move `changed_at`.
    WriterLeaseWait {
        /// The move.
        id: MoveId,
        /// The epoch the leader saw it at.
        epoch: u64,
        /// When the lease has run out, by the leader's count.
        until_unix_ms: u64,
    },
    /// Take a move one phase further, on evidence the leader holds. Applies
    /// only to the move at `epoch`, and only from the phase before `to`;
    /// a repeat of a change already applied changes nothing.
    Advance {
        /// The move.
        id: MoveId,
        /// The epoch the leader saw it at.
        epoch: u64,
        /// The phase it goes to.
        to: MovePhase,
        /// When.
        at_unix_ms: u64,
    },
    /// Stop a move before activation. The replica stays with the source.
    Cancel {
        /// The move.
        id: MoveId,
        /// Why, in words.
        reason: String,
        /// When.
        at_unix_ms: u64,
    },
    /// Release a move's hold on its replica after activation (#657 review,
    /// H2): an operator resolving a move that needs recovery, or the leader
    /// releasing one whose target is down or retired. The replica stays
    /// where it's placed, and ordinary scheduling takes it from there.
    Resolve {
        /// The move.
        id: MoveId,
        /// Why, in words.
        reason: String,
        /// When.
        at_unix_ms: u64,
    },
    /// Cancel a restore whose target couldn't unpack its archive, keeping
    /// the archive reader's stable `code` on the record (#2115). Only
    /// before activation, as any cancel.
    RestoreFailed {
        /// The move.
        id: MoveId,
        /// The archive reader's code, such as `corrupted` or `wrong_key`.
        code: String,
        /// Why, in words.
        reason: String,
        /// When.
        at_unix_ms: u64,
    },
    /// Hold a move as recovery-required. Only after activation: before it,
    /// a move that can't go on is cancelled instead.
    RecoveryRequired {
        /// The move.
        id: MoveId,
        /// Why, in words.
        reason: String,
        /// When.
        at_unix_ms: u64,
    },
}

/// What the council knows about the app when it admits a move. The state
/// machine reads it from desired state, so every node admits the same way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admission {
    /// The node the replica's ordinal is placed on, or `None` when the app
    /// or the ordinal isn't placed.
    pub placed_on: Option<NodeId>,
    /// [`crate::meat::deploy_types::rollout_fingerprint`] of the app's
    /// current spec, or `None` when the app doesn't exist.
    pub spec_fingerprint: Option<String>,
    /// Whether the app has a managed volume (a volume with no `source`).
    pub managed_volumes: bool,
    /// Whether another replica of the app is placed on the source or the
    /// target. A managed volume is per app per node, so moving one replica's
    /// volume would split or overwrite another's.
    pub volume_sharers: bool,
    /// The mount paths of the app's managed volumes.
    pub volumes: Vec<String>,
    /// Whether any managed volume has a `size`: a loop-ext4 or Btrfs quota
    /// volume, which step 3 carries, not this one.
    pub sized_volumes: bool,
    /// Whether the app's spec reads a host path.
    pub host_paths: bool,
    /// Whether the app runs one copy per node rather than a replica count.
    pub daemon_set: bool,
    /// Whether the target node is retired.
    pub target_retired: bool,
    /// Whether the target node is cordoned, for any reason (#2106).
    pub target_cordoned: bool,
    /// Whether the app has a rollout in flight (#1776).
    pub rollout_in_flight: bool,
    /// How many of the app's replicas may be down at once: its `[deploy]`
    /// table's `max_unavailable`, never less than one, since a cold move
    /// always takes its replica down.
    pub max_unavailable: u32,
    /// What the app's other steps (a rollout's, a drain's) already spend
    /// of `max_unavailable` (#3124): a cold move spends one more.
    pub others_unavailable: u32,
    /// Whether the replica already holds a step of its app's ledger for
    /// something else: a drain surging it off its node, or a rollout.
    pub step_held: bool,
    /// Whether the app is stopped (`relish stop`): a restore may replace
    /// its volumes while nothing runs it (#2115).
    pub stopped: bool,
    /// The app's replica count, or `None` for a daemon set.
    pub replicas: Option<u32>,
}

/// What an applied change did beyond the record itself, for the state
/// machine to finish in the same entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    /// Nothing changed: a repeat of a change already applied.
    Unchanged,
    /// The record changed; nothing else needs to.
    Recorded(MoveId),
    /// Activation committed: place the replica on `target`.
    Activated {
        /// The replica.
        replica: Replica,
        /// Its new node.
        target: NodeId,
    },
}

/// Why the council refused a move change.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MoveRefusal {
    /// No such app.
    #[error("app {0} doesn't exist")]
    NoApp(String),
    /// The ordinal isn't placed where the move says.
    #[error("{replica} runs on {actual}, not {named}")]
    NotOnSource {
        /// The replica.
        replica: String,
        /// The node the move named as its source.
        named: String,
        /// Where the replica is placed, or `nowhere`.
        actual: String,
    },
    /// Source and target are one node.
    #[error("{0} is already on {1}")]
    SameNode(String, String),
    /// The target is retired.
    #[error("node {0} is retired")]
    TargetRetired(String),
    /// The replica is moving already.
    #[error("{replica} is already moving in {id}")]
    AlreadyMoving {
        /// The replica.
        replica: String,
        /// The move in flight.
        id: MoveId,
    },
    /// The app has as many replicas moving as its budget allows.
    #[error("app {app} already has {moving} replica(s) moving, and may have {budget} down at once")]
    OverBudget {
        /// The app.
        app: String,
        /// Its moves in flight.
        moving: u32,
        /// Its `max_unavailable`.
        budget: u32,
    },
    /// The replica's last move needs recovery.
    #[error("{replica} needs recovery after move {id}; resolve that first")]
    NeedsRecovery {
        /// The replica.
        replica: String,
        /// The move that needs it.
        id: MoveId,
    },
    /// A rollout of the app is in flight.
    #[error("app {0} is rolling out a new version; move it when the rollout ends")]
    RolloutInFlight(String),
    /// The app has a managed volume, and another of its replicas shares
    /// that volume on the source or the target.
    #[error(
        "app {0} has a managed volume and another replica on the source or the target node; \
         a volume belongs to its app on each node, so this replica can't move its copy alone"
    )]
    SharedVolume(String),
    /// A drain or a rollout is already relocating the replica (#657 step 4
    /// review, D2): two mechanisms acting on one replica at once would
    /// spend its app's budget once for two.
    #[error(
        "{0} is already being relocated by a drain or a rollout; move it once that has finished"
    )]
    Relocating(String),
    /// The cluster has no node certificates, so nothing proves which node
    /// pulls the volume, and the leader hasn't opted in.
    #[error(
        "app {0} has a managed volume, and this cluster has no node certificates to prove \
         which node pulls it; give the cluster node certificates (`relish init`), or on a \
         development cluster set `[security] allow_insecure_volume_transfer = true` on every \
         node"
    )]
    InsecureVolumeTransfer(String),
    /// The target is cordoned: it takes no new work.
    #[error("node {0} is cordoned, so it takes no new work; uncordon it or move elsewhere")]
    TargetCordoned(String),
    /// A daemon set runs one copy on every node it fits; there's nowhere to
    /// move one to.
    #[error("app {0} runs one copy per node, so its replicas don't move")]
    DaemonSet(String),
    /// The app reads a host path, whose data can't move.
    #[error("app {0} uses a host path, whose data stays on its node; it can't move")]
    HostPath(String),
    /// Too many moves in flight across the cluster.
    #[error("{0} moves are in flight already; wait for one to finish")]
    TooManyMoves(usize),
    /// No such move.
    #[error("no move {0}")]
    NoMove(MoveId),
    /// The change was decided against another epoch.
    #[error("move {id} is at epoch {current}, not {expected}")]
    EpochMoved {
        /// The move.
        id: MoveId,
        /// The epoch the change named.
        expected: u64,
        /// The move's epoch.
        current: u64,
    },
    /// The change doesn't follow from the move's phase.
    #[error("move {id} is {phase}; it can't go to {to}")]
    NotNext {
        /// The move.
        id: MoveId,
        /// Its phase.
        phase: MovePhase,
        /// The phase the change asked for.
        to: MovePhase,
    },
    /// Cancel after the one-way door.
    #[error(
        "move {0} is past activation: the target's copy is the current one, so the move can't be undone; \
         move the replica back instead"
    )]
    PastActivation(MoveId),
    /// The move has ended.
    #[error("move {0} has ended")]
    Finished(MoveId),
    /// Resolve or recovery-required before activation.
    #[error("move {0} hasn't activated; cancel it instead")]
    NotActivated(MoveId),
    /// A restore of an app with no managed volume (#2115).
    #[error("app {0} has no managed volume to restore")]
    NothingToRestore(String),
    /// A restore of an app with more than one replica, each with its own
    /// copy of the volumes (#2115).
    #[error(
        "app {app} runs {replicas} replicas, each with its own copy of its volumes; a restore \
         puts one copy back, so it needs an app with one replica"
    )]
    RestoreReplicas {
        /// The app.
        app: String,
        /// Its replica count.
        replicas: u32,
    },
    /// A restore whose archives don't name each of the app's managed
    /// volumes exactly once (#2115).
    #[error(
        "a restore of app {app} needs one archive for each of its volumes ({expected}), not for {named}"
    )]
    RestoreVolumes {
        /// The app.
        app: String,
        /// Its managed volumes.
        expected: String,
        /// The volumes the archives name.
        named: String,
    },
    /// A restore while the app runs on a node other than the home the
    /// leader found dead (#2115).
    #[error(
        "app {app} runs on {node}; stop it first (`relish stop {app}`), so nothing writes to \
         the volume the restore replaces"
    )]
    AppRunning {
        /// The app.
        app: String,
        /// Where it's placed.
        node: String,
    },
    /// A restore whose source the council won't store (#3265 review).
    #[error("{0}")]
    InvalidSource(String),
    /// A restore of a running app with no statement that its home is off.
    #[error(
        "app {app} is placed on {node}, which may still run it; a restore goes on without \
         {node}'s fence only on your word that it's powered off ({flag} {node})"
    )]
    NeedsNodeIsOff {
        /// The app.
        app: String,
        /// Its home.
        node: String,
        /// The flag that states it.
        flag: String,
    },
    /// A statement that names a node other than the app's home.
    #[error("{flag} names {named}, but the app's home is {home}")]
    WrongNodeIsOff {
        /// The node named.
        named: String,
        /// The home.
        home: String,
        /// The flag.
        flag: String,
    },
    /// A restore request with no archive to restore from, or archives on a
    /// cold move (#2115).
    #[error("a restore names its archives, and only a restore does")]
    RestoreMismatch,
}

/// Every move the cluster knows of, and each replica's ownership epoch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Moves {
    /// The last id handed out.
    pub last_id: u64,
    /// The moves in flight and the last [`FINISHED_MOVES_KEPT`] that ended.
    pub records: BTreeMap<MoveId, MoveRecord>,
    /// Each replica's ownership epoch, for the replicas a move has touched.
    /// A replica that never moved is at epoch 0.
    #[serde(with = "epoch_entries")]
    pub epochs: BTreeMap<Replica, u64>,
    /// A random id this council took with its first move, part of its
    /// [`crate::moves::council_generation`]. A cluster with no CA has
    /// nothing else that tells it apart from another, so without it a data
    /// directory reused across two such clusters would keep the first
    /// one's fence (#3099).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub council_id: Option<String>,
    /// The epoch the latest failover of each replica handed it to its new
    /// home at (#2114). The leader refuses a writer lease asked at an
    /// earlier epoch as `FailedOver`, which kills the old home's copy at
    /// once. Kept for good, unlike the move records, which go after
    /// [`FINISHED_MOVES_KEPT`].
    #[serde(
        default,
        with = "epoch_entries",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub failed_over: BTreeMap<Replica, u64>,
}

impl Moves {
    /// A replica's ownership epoch.
    pub fn epoch(&self, replica: &Replica) -> u64 {
        self.epochs.get(replica).copied().unwrap_or(0)
    }

    /// The epoch the latest failover of `replica` handed it on at, if one
    /// has.
    pub fn failed_over_at(&self, replica: &Replica) -> Option<u64> {
        self.failed_over.get(replica).copied()
    }

    /// Record a failover of `replica` from `source` at its current epoch
    /// `epoch` to `target`, already activated: the record starts at
    /// [`MovePhase::ActivationAuthorised`], the replica moves to
    /// `epoch + 1`, and [`Moves::failed_over_at`] says so. The caller has
    /// checked the failover against the standby record and the placement;
    /// this only writes it. Returns the move's id.
    #[allow(clippy::too_many_arguments)]
    pub fn record_failover(
        &mut self,
        replica: &Replica,
        source: &NodeId,
        target: &NodeId,
        epoch: u64,
        spec_fingerprint: String,
        volumes: Vec<String>,
        sized_volumes: bool,
        requested_by: &str,
        facts: FailoverFacts,
        at_unix_ms: u64,
    ) -> MoveId {
        self.last_id += 1;
        let id = MoveId(self.last_id);
        let automatic = facts.automatic;
        self.records.insert(
            id,
            MoveRecord {
                id,
                replica: replica.clone(),
                source: source.clone(),
                target: target.clone(),
                mode: MoveMode::Failover,
                epoch,
                spec_fingerprint,
                phase: MovePhase::ActivationAuthorised,
                carries_volumes: true,
                volumes,
                sized_volumes,
                requested_by: requested_by.to_string(),
                cause: MoveCause::Failover { automatic },
                requested_at_unix_ms: at_unix_ms,
                changed_at_unix_ms: at_unix_ms,
                imported_bytes: 0,
                imported_entries: 0,
                transfer: None,
                reason: None,
                stopped_in: None,
                failover: Some(facts),
                restore: None,
            },
        );
        self.epochs.insert(replica.clone(), epoch + 1);
        self.failed_over.insert(replica.clone(), epoch + 1);
        self.forget_finished();
        id
    }

    /// The moves in flight.
    pub fn live(&self) -> impl Iterator<Item = &MoveRecord> {
        self.records
            .values()
            .filter(|record| !record.phase.is_finished())
    }

    /// The replica's move in flight, if it has one.
    pub fn live_for(&self, replica: &Replica) -> Option<&MoveRecord> {
        self.live().find(|record| &record.replica == replica)
    }

    /// The replica's most recent move, live or ended.
    pub fn latest_for(&self, replica: &Replica) -> Option<&MoveRecord> {
        self.records
            .values()
            .rev()
            .find(|record| &record.replica == replica)
    }

    /// Whether the replica's placement must stay as it is: a move owns it,
    /// or its last move needs recovery.
    pub fn holds(&self, replica: &Replica) -> bool {
        self.latest_for(replica).is_some_and(|record| {
            !record.phase.is_finished() || record.phase == MovePhase::RecoveryRequired
        })
    }

    /// The app's replicas that moves hold (see [`Moves::holds`]).
    pub fn held_of<'a>(&'a self, app: &'a AppId) -> impl Iterator<Item = &'a Replica> + 'a {
        self.records
            .values()
            .map(|record| &record.replica)
            .filter(move |replica| &replica.app == app)
            .filter(|replica| self.holds(replica))
    }

    /// Apply one change. A refused change leaves the state as it was.
    /// `admission` is read only for [`MoveChange::Request`].
    pub fn apply(
        &mut self,
        change: &MoveChange,
        admission: &Admission,
    ) -> Result<Applied, MoveRefusal> {
        match change {
            MoveChange::Request {
                replica,
                source,
                target,
                mode,
                requested_by,
                cause,
                transport,
                at_unix_ms,
                council_id,
                restore,
            } => {
                let fingerprint = match (mode, restore) {
                    (MoveMode::Restore, Some(restore)) => {
                        self.admit_restore(replica, source, target, restore, admission)?
                    }
                    (MoveMode::Cold, None) => {
                        self.admit(replica, source, target, *transport, admission)?
                    }
                    _ => return Err(MoveRefusal::RestoreMismatch),
                };
                if self.council_id.is_none() && !council_id.is_empty() {
                    self.council_id = Some(council_id.clone());
                }
                self.last_id += 1;
                let id = MoveId(self.last_id);
                self.records.insert(
                    id,
                    MoveRecord {
                        id,
                        replica: replica.clone(),
                        source: source.clone(),
                        target: target.clone(),
                        mode: *mode,
                        epoch: self.epoch(replica),
                        spec_fingerprint: fingerprint,
                        phase: MovePhase::Requested,
                        carries_volumes: admission.managed_volumes,
                        volumes: if admission.managed_volumes {
                            admission.volumes.clone()
                        } else {
                            Vec::new()
                        },
                        sized_volumes: admission.managed_volumes && admission.sized_volumes,
                        requested_by: requested_by.clone(),
                        cause: cause.clone(),
                        requested_at_unix_ms: *at_unix_ms,
                        changed_at_unix_ms: *at_unix_ms,
                        imported_bytes: 0,
                        imported_entries: 0,
                        transfer: None,
                        reason: None,
                        stopped_in: None,
                        failover: None,
                        restore: restore.as_deref().map(|restore| RestoreSource {
                            app_stopped: admission.stopped,
                            ..restore.clone()
                        }),
                    },
                );
                Ok(Applied::Recorded(id))
            }
            MoveChange::Advance {
                id,
                epoch,
                to,
                at_unix_ms,
            } => self.advance(*id, *epoch, *to, *at_unix_ms),
            MoveChange::Cancel {
                id,
                reason,
                at_unix_ms,
            } => self.cancel(*id, reason, *at_unix_ms),
            MoveChange::RestoreFailed {
                id,
                code,
                reason,
                at_unix_ms,
            } => {
                let applied = self.cancel(*id, reason, *at_unix_ms)?;
                if let Some(restore) = self
                    .records
                    .get_mut(id)
                    .and_then(|record| record.restore.as_mut())
                    && restore.failure.is_none()
                {
                    restore.failure = Some(code.clone());
                }
                Ok(applied)
            }
            MoveChange::Progress {
                id,
                epoch,
                bytes,
                entries,
                started_at_unix_ms,
                at_unix_ms,
            } => {
                let record = self.records.get_mut(id).ok_or(MoveRefusal::NoMove(*id))?;
                let further = *bytes >= record.imported_bytes
                    && *entries >= record.imported_entries
                    && (*bytes, *entries) != (record.imported_bytes, record.imported_entries);
                let noted_attempt = record
                    .transfer
                    .filter(|noted| noted.stage == TransferStage::Copying)
                    .is_none_or(|noted| noted.started_at_unix_ms == *started_at_unix_ms);
                if record.epoch != *epoch
                    || record.phase != MovePhase::SourceFenced
                    || !further
                    || !noted_attempt
                {
                    return Ok(Applied::Unchanged);
                }
                record.imported_bytes = *bytes;
                record.imported_entries = *entries;
                record.changed_at_unix_ms = record.changed_at_unix_ms.max(*at_unix_ms);
                Ok(Applied::Recorded(*id))
            }
            MoveChange::Counted {
                id,
                epoch,
                transfer,
            } => {
                let record = self.records.get_mut(id).ok_or(MoveRefusal::NoMove(*id))?;
                let follows = match &record.transfer {
                    None => transfer.attempt == 1,
                    Some(noted) => noted.followed_by(transfer),
                };
                if record.epoch != *epoch || record.phase != MovePhase::SourceFenced || !follows {
                    return Ok(Applied::Unchanged);
                }
                // A copy that starts again counts from zero, so what the
                // last attempt had imported is no proof for this one.
                if record.transfer.is_some_and(|noted| {
                    noted.stage == TransferStage::Copying && noted.restarted_by(transfer)
                }) {
                    record.imported_bytes = 0;
                    record.imported_entries = 0;
                }
                record.transfer = Some(*transfer);
                Ok(Applied::Recorded(*id))
            }
            MoveChange::WriterLeaseWait {
                id,
                epoch,
                until_unix_ms,
            } => {
                let record = self.records.get_mut(id).ok_or(MoveRefusal::NoMove(*id))?;
                if record.epoch != *epoch || record.phase.activated() || record.phase.is_finished()
                {
                    return Ok(Applied::Unchanged);
                }
                let Some(restore) = record.restore.as_mut() else {
                    return Ok(Applied::Unchanged);
                };
                if restore.writer_lease_until_unix_ms == Some(*until_unix_ms) {
                    return Ok(Applied::Unchanged);
                }
                restore.writer_lease_until_unix_ms = Some(*until_unix_ms);
                Ok(Applied::Recorded(*id))
            }
            MoveChange::Alive {
                id,
                epoch,
                at_unix_ms,
            } => {
                let record = self.records.get_mut(id).ok_or(MoveRefusal::NoMove(*id))?;
                if record.epoch != *epoch
                    || record.phase != MovePhase::SourceFenced
                    || *at_unix_ms <= record.changed_at_unix_ms
                {
                    return Ok(Applied::Unchanged);
                }
                record.changed_at_unix_ms = *at_unix_ms;
                Ok(Applied::Recorded(*id))
            }
            MoveChange::Resolve {
                id,
                reason,
                at_unix_ms,
            } => {
                let record = self.records.get_mut(id).ok_or(MoveRefusal::NoMove(*id))?;
                match record.phase {
                    MovePhase::Released => return Ok(Applied::Unchanged),
                    MovePhase::Completed | MovePhase::Cancelled => {
                        return Err(MoveRefusal::Finished(*id));
                    }
                    MovePhase::RecoveryRequired => {}
                    phase if phase.activated() => {}
                    _ => return Err(MoveRefusal::NotActivated(*id)),
                }
                record.stopped_in = Some(record.phase);
                record.phase = MovePhase::Released;
                record.reason = Some(reason.clone());
                record.changed_at_unix_ms = *at_unix_ms;
                self.forget_finished();
                Ok(Applied::Recorded(*id))
            }
            MoveChange::RecoveryRequired {
                id,
                reason,
                at_unix_ms,
            } => {
                let record = self.records.get_mut(id).ok_or(MoveRefusal::NoMove(*id))?;
                if record.phase == MovePhase::RecoveryRequired {
                    return Ok(Applied::Unchanged);
                }
                if record.phase.is_finished() {
                    return Err(MoveRefusal::Finished(*id));
                }
                // Before activation the source holds the replica's fence at
                // the move's epoch; holding the move there would leave the
                // replica running nowhere for good. A cancel hands it back.
                if !record.phase.activated() {
                    return Err(MoveRefusal::NotActivated(*id));
                }
                record.stopped_in = Some(record.phase);
                record.phase = MovePhase::RecoveryRequired;
                record.reason = Some(reason.clone());
                record.changed_at_unix_ms = *at_unix_ms;
                Ok(Applied::Recorded(*id))
            }
        }
    }

    /// Whether the council would admit `change`, without changing
    /// anything: the leader asks before it writes a request (#657 step 4
    /// review), so a refusal costs no Raft entry. Only a request is ever
    /// refused for its admission.
    pub fn admissible(
        &self,
        change: &MoveChange,
        admission: &Admission,
    ) -> Result<(), MoveRefusal> {
        match change {
            MoveChange::Request {
                replica,
                source,
                target,
                mode,
                transport,
                restore,
                ..
            } => match (mode, restore) {
                (MoveMode::Restore, Some(restore)) => self
                    .admit_restore(replica, source, target, restore, admission)
                    .map(|_| ()),
                (MoveMode::Cold, None) => self
                    .admit(replica, source, target, *transport, admission)
                    .map(|_| ()),
                _ => Err(MoveRefusal::RestoreMismatch),
            },
            _ => Ok(()),
        }
    }

    fn admit(
        &self,
        replica: &Replica,
        source: &NodeId,
        target: &NodeId,
        transport: VolumeTransport,
        admission: &Admission,
    ) -> Result<String, MoveRefusal> {
        let app = replica.app.to_string();
        let fingerprint = admission
            .spec_fingerprint
            .clone()
            .ok_or_else(|| MoveRefusal::NoApp(app.clone()))?;
        if admission.placed_on.as_ref() != Some(source) {
            return Err(MoveRefusal::NotOnSource {
                replica: replica.to_string(),
                named: source.to_string(),
                actual: admission
                    .placed_on
                    .as_ref()
                    .map_or_else(|| "nowhere".to_string(), ToString::to_string),
            });
        }
        if source == target {
            return Err(MoveRefusal::SameNode(
                replica.to_string(),
                target.to_string(),
            ));
        }
        if admission.target_retired {
            return Err(MoveRefusal::TargetRetired(target.to_string()));
        }
        if admission.target_cordoned {
            return Err(MoveRefusal::TargetCordoned(target.to_string()));
        }
        if admission.daemon_set {
            return Err(MoveRefusal::DaemonSet(app));
        }
        if admission.host_paths {
            return Err(MoveRefusal::HostPath(app));
        }
        if admission.step_held {
            return Err(MoveRefusal::Relocating(replica.to_string()));
        }
        if admission.managed_volumes && transport == VolumeTransport::Unauthenticated {
            return Err(MoveRefusal::InsecureVolumeTransfer(app));
        }
        if admission.managed_volumes && admission.volume_sharers {
            return Err(MoveRefusal::SharedVolume(app));
        }
        if admission.rollout_in_flight {
            return Err(MoveRefusal::RolloutInFlight(app));
        }
        if let Some(live) = self.live_for(replica) {
            return Err(MoveRefusal::AlreadyMoving {
                replica: replica.to_string(),
                id: live.id,
            });
        }
        if let Some(held) = self
            .latest_for(replica)
            .filter(|record| record.phase == MovePhase::RecoveryRequired)
        {
            return Err(MoveRefusal::NeedsRecovery {
                replica: replica.to_string(),
                id: held.id,
            });
        }
        let moving = (self
            .live()
            .filter(|record| record.replica.app == replica.app)
            .count() as u32)
            .saturating_add(admission.others_unavailable);
        let budget = admission.max_unavailable.max(1);
        if moving >= budget {
            return Err(MoveRefusal::OverBudget {
                app,
                moving,
                budget,
            });
        }
        let live = self.live().count();
        if live >= MAX_LIVE_MOVES {
            return Err(MoveRefusal::TooManyMoves(live));
        }
        Ok(fingerprint)
    }

    /// Admit a restore (#2115): a cold move whose data comes from archives,
    /// so nothing is read from the source. It needs an app with managed
    /// volumes and one replica, an archive for each volume, and nothing
    /// running the app: it's stopped, or placed only on the source, whose
    /// death the leader checked before it proposed. The source may be the
    /// target (a restore in place), and no node transport is needed.
    fn admit_restore(
        &self,
        replica: &Replica,
        source: &NodeId,
        target: &NodeId,
        restore: &RestoreSource,
        admission: &Admission,
    ) -> Result<String, MoveRefusal> {
        let app = replica.app.to_string();
        let fingerprint = admission
            .spec_fingerprint
            .clone()
            .ok_or_else(|| MoveRefusal::NoApp(app.clone()))?;
        crate::moves::restore::check_source(restore).map_err(MoveRefusal::InvalidSource)?;
        let flag = crate::moves::restore::node_is_off_flag;
        if let Some(named) = restore
            .home_off
            .as_ref()
            .filter(|named| *named != &source.0)
        {
            return Err(MoveRefusal::WrongNodeIsOff {
                named: named.clone(),
                home: source.to_string(),
                flag: flag(),
            });
        }
        if admission.daemon_set {
            return Err(MoveRefusal::DaemonSet(app));
        }
        if admission.host_paths {
            return Err(MoveRefusal::HostPath(app));
        }
        if !admission.managed_volumes {
            return Err(MoveRefusal::NothingToRestore(app));
        }
        if let Some(replicas) = admission.replicas.filter(|replicas| *replicas != 1) {
            return Err(MoveRefusal::RestoreReplicas { app, replicas });
        }
        let mut expected = admission.volumes.clone();
        expected.sort();
        let mut named: Vec<String> = restore
            .archives
            .iter()
            .map(|archive| archive.volume.clone())
            .collect();
        named.sort();
        if named != expected {
            return Err(MoveRefusal::RestoreVolumes {
                app,
                expected: expected.join(", "),
                named: if named.is_empty() {
                    "none".to_string()
                } else {
                    named.join(", ")
                },
            });
        }
        if !admission.stopped
            && let Some(node) = admission.placed_on.as_ref().filter(|node| *node != source)
        {
            return Err(MoveRefusal::AppRunning {
                app,
                node: node.to_string(),
            });
        }
        // A running app's restore never waits for its home's fence, so it
        // needs the operator's word that the home is off.
        if !admission.stopped && admission.placed_on.is_some() && restore.home_off.is_none() {
            return Err(MoveRefusal::NeedsNodeIsOff {
                app,
                node: source.to_string(),
                flag: flag(),
            });
        }
        if admission.target_retired {
            return Err(MoveRefusal::TargetRetired(target.to_string()));
        }
        if admission.target_cordoned {
            return Err(MoveRefusal::TargetCordoned(target.to_string()));
        }
        if admission.rollout_in_flight {
            return Err(MoveRefusal::RolloutInFlight(app));
        }
        if admission.step_held {
            return Err(MoveRefusal::Relocating(replica.to_string()));
        }
        if let Some(live) = self.live().find(|record| record.replica.app == replica.app) {
            return Err(MoveRefusal::AlreadyMoving {
                replica: live.replica.to_string(),
                id: live.id,
            });
        }
        if let Some(held) = self
            .latest_for(replica)
            .filter(|record| record.phase == MovePhase::RecoveryRequired)
        {
            return Err(MoveRefusal::NeedsRecovery {
                replica: replica.to_string(),
                id: held.id,
            });
        }
        let live = self.live().count();
        if live >= MAX_LIVE_MOVES {
            return Err(MoveRefusal::TooManyMoves(live));
        }
        Ok(fingerprint)
    }

    fn advance(
        &mut self,
        id: MoveId,
        epoch: u64,
        to: MovePhase,
        at_unix_ms: u64,
    ) -> Result<Applied, MoveRefusal> {
        let record = self.records.get_mut(&id).ok_or(MoveRefusal::NoMove(id))?;
        if record.epoch != epoch {
            return Err(MoveRefusal::EpochMoved {
                id,
                expected: epoch,
                current: record.epoch,
            });
        }
        if record.phase == to {
            return Ok(Applied::Unchanged);
        }
        if record.phase.is_finished() {
            return Err(MoveRefusal::Finished(id));
        }
        if record.phase.next() != Some(to) {
            return Err(MoveRefusal::NotNext {
                id,
                phase: record.phase,
                to,
            });
        }
        record.phase = to;
        record.changed_at_unix_ms = at_unix_ms;
        let applied = if to == MovePhase::ActivationAuthorised {
            let replica = record.replica.clone();
            let target = record.target.clone();
            let target_epoch = record.target_epoch();
            self.epochs.insert(replica.clone(), target_epoch);
            Applied::Activated { replica, target }
        } else {
            Applied::Recorded(id)
        };
        if to.is_finished() {
            self.forget_finished();
        }
        Ok(applied)
    }

    fn cancel(
        &mut self,
        id: MoveId,
        reason: &str,
        at_unix_ms: u64,
    ) -> Result<Applied, MoveRefusal> {
        let record = self.records.get_mut(&id).ok_or(MoveRefusal::NoMove(id))?;
        match record.phase {
            MovePhase::Cancelled => return Ok(Applied::Unchanged),
            phase if phase.activated() => return Err(MoveRefusal::PastActivation(id)),
            phase if phase.is_finished() => return Err(MoveRefusal::Finished(id)),
            _ => {}
        }
        record.stopped_in = Some(record.phase);
        record.phase = MovePhase::Cancelled;
        record.reason = Some(reason.to_string());
        record.changed_at_unix_ms = at_unix_ms;
        // The source may have fenced the replica at the move's epoch already
        // (its report can be lost in flight), so it gets the replica back at
        // a new one, which its fence lets it run.
        let replica = record.replica.clone();
        let next = record.target_epoch();
        self.epochs.insert(replica, next);
        self.forget_finished();
        Ok(Applied::Recorded(id))
    }

    /// Drop the oldest finished moves beyond [`FINISHED_MOVES_KEPT`]. A
    /// move that needs recovery is never dropped: it holds its replica.
    /// Nor is a released move that carried volumes while it's still its
    /// replica's latest move (#3169 review H1): its tombstone may be the
    /// replica's last good copy, and a drain's status names it from this
    /// record. A later move of the replica supersedes it. There's at most
    /// one such record per replica, so what this keeps beyond the bound
    /// grows with replicas released, never with moves.
    fn forget_finished(&mut self) {
        let finished: Vec<MoveId> = self
            .records
            .values()
            .filter(|record| {
                matches!(
                    record.phase,
                    MovePhase::Completed | MovePhase::Cancelled | MovePhase::Released
                )
            })
            .filter(|record| {
                // A failover's record stays while it's the replica's latest
                // move, however it ended: its old home hears of it from
                // this record, and keeps its diverged copy aside (#2114).
                let kept_while_latest = record.mode == MoveMode::Failover
                    || (record.phase == MovePhase::Released && record.carries_volumes);
                !(kept_while_latest
                    && self
                        .latest_for(&record.replica)
                        .is_some_and(|latest| latest.id == record.id))
            })
            .map(|record| record.id)
            .collect();
        let excess = finished.len().saturating_sub(FINISHED_MOVES_KEPT);
        for id in finished.into_iter().take(excess) {
            self.records.remove(&id);
        }
    }
}

/// An admission for changes that read none (every change but a
/// request), for tests elsewhere in the crate.
#[cfg(test)]
pub(crate) fn tests_admission() -> Admission {
    Admission {
        placed_on: None,
        spec_fingerprint: None,
        managed_volumes: false,
        volume_sharers: false,
        volumes: Vec::new(),
        sized_volumes: false,
        host_paths: false,
        daemon_set: false,
        target_retired: false,
        target_cordoned: false,
        rollout_in_flight: false,
        max_unavailable: 1,
        others_unavailable: 0,
        step_held: false,
        stopped: false,
        replicas: Some(1),
    }
}

/// `epochs` as a list of entries: JSON object keys must be strings.
mod epoch_entries {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::Replica;

    #[derive(Serialize, Deserialize)]
    struct Entry {
        replica: Replica,
        epoch: u64,
    }

    pub fn serialize<S: Serializer>(
        epochs: &BTreeMap<Replica, u64>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let entries: Vec<Entry> = epochs
            .iter()
            .map(|(replica, epoch)| Entry {
                replica: replica.clone(),
                epoch: *epoch,
            })
            .collect();
        entries.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<Replica, u64>, D::Error> {
        let entries = Vec::<Entry>::deserialize(deserializer)?;
        Ok(entries
            .into_iter()
            .map(|entry| (entry.replica, entry.epoch))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn web(ordinal: u32) -> Replica {
        Replica {
            app: AppId::new("web", "default"),
            ordinal,
        }
    }

    fn node(name: &str) -> NodeId {
        NodeId(name.into())
    }

    fn admission() -> Admission {
        Admission {
            placed_on: Some(node("a")),
            spec_fingerprint: Some("v1".into()),
            managed_volumes: false,
            volume_sharers: false,
            volumes: Vec::new(),
            sized_volumes: false,
            host_paths: false,
            daemon_set: false,
            target_retired: false,
            target_cordoned: false,
            rollout_in_flight: false,
            max_unavailable: 1,
            others_unavailable: 0,
            step_held: false,
            replicas: Some(1),
            stopped: false,
        }
    }

    fn request(ordinal: u32, target: &str) -> MoveChange {
        MoveChange::Request {
            replica: web(ordinal),
            source: node("a"),
            target: node(target),
            mode: MoveMode::Cold,
            requested_by: "alice".into(),
            cause: MoveCause::Operator,
            transport: VolumeTransport::NodeCertificates,
            at_unix_ms: 1,
            council_id: "c1".into(),
            restore: None,
        }
    }

    /// #657 step 3: a sized volume (loop-ext4 or a Btrfs quota) moves; the
    /// record says so, for the target to check it can enforce the size.
    #[test]
    fn a_sized_volume_moves_and_its_record_says_so() {
        let mut moves = Moves::default();
        let sized = Admission {
            managed_volumes: true,
            sized_volumes: true,
            volumes: vec!["/data".into()],
            ..admission()
        };
        moves.apply(&request(0, "b"), &sized).unwrap();
        assert!(moves.records[&MoveId(1)].sized_volumes);
        assert!(moves.records[&MoveId(1)].carries_volumes);
    }

    #[test]
    fn progress_moves_the_record_only_forward_and_only_while_importing() {
        let mut moves = Moves::default();
        moves.apply(&request(0, "b"), &admission()).unwrap();
        let id = MoveId(1);
        let progress = |bytes, at| MoveChange::Progress {
            id,
            epoch: 0,
            bytes,
            entries: 0,
            at_unix_ms: at,
            started_at_unix_ms: 1,
        };
        assert_eq!(
            moves.apply(&progress(10, 50), &admission()),
            Ok(Applied::Unchanged),
            "not before the source has fenced"
        );
        advance(&mut moves, id, MovePhase::Prepared).unwrap();
        advance(&mut moves, id, MovePhase::SourceFenced).unwrap();
        assert_eq!(
            moves.apply(&progress(10, 50), &admission()),
            Ok(Applied::Recorded(id))
        );
        assert_eq!(moves.records[&id].imported_bytes, 10);
        assert_eq!(moves.records[&id].changed_at_unix_ms, 50);
        assert_eq!(
            moves.apply(&progress(10, 90), &admission()),
            Ok(Applied::Unchanged),
            "no progress, no change"
        );
        assert_eq!(moves.records[&id].changed_at_unix_ms, 50);
        let stale_epoch = MoveChange::Progress {
            id,
            epoch: 9,
            bytes: 99,
            entries: 0,
            at_unix_ms: 99,
            started_at_unix_ms: 1,
        };
        assert_eq!(
            moves.apply(&stale_epoch, &admission()),
            Ok(Applied::Unchanged)
        );
    }

    /// #3178: the leader notes how far the transfer is, for people. A note
    /// only goes forward (a later stage, or more counts in the same one),
    /// only while the move is source-fenced at its epoch, and never moves
    /// the record's clock, which only proof of pace may.
    #[test]
    fn a_transfer_note_goes_only_forward_and_leaves_the_clock_alone() {
        let mut moves = Moves::default();
        moves.apply(&request(0, "b"), &admission()).unwrap();
        let id = MoveId(1);
        let counted = |stage, bytes, entries, at| MoveChange::Counted {
            id,
            epoch: 0,
            transfer: Transfer {
                stage,
                bytes,
                entries,
                attempt: 1,
                started_at_unix_ms: 1,
                hashing_started_at_unix_ms: None,
                grew_at_unix_ms: at,
            },
        };
        let hashing = counted(TransferStage::Hashing, 5 << 30, 340, 50);
        assert_eq!(
            moves.apply(&hashing, &admission()),
            Ok(Applied::Unchanged),
            "not before the source has fenced"
        );
        advance(&mut moves, id, MovePhase::Prepared).unwrap();
        advance(&mut moves, id, MovePhase::SourceFenced).unwrap();
        let clock = moves.records[&id].changed_at_unix_ms;
        assert_eq!(
            moves.apply(&hashing, &admission()),
            Ok(Applied::Recorded(id))
        );
        assert_eq!(moves.records[&id].changed_at_unix_ms, clock);
        for (stale, why) in [
            (
                counted(TransferStage::Hashing, 5 << 30, 340, 90),
                "no further",
            ),
            (
                counted(TransferStage::Hashing, 4 << 30, 400, 90),
                "fewer bytes",
            ),
            (
                MoveChange::Counted {
                    id,
                    epoch: 9,
                    transfer: Transfer {
                        stage: TransferStage::Hashing,
                        bytes: 6 << 30,
                        entries: 400,
                        attempt: 1,
                        started_at_unix_ms: 1,
                        hashing_started_at_unix_ms: None,
                        grew_at_unix_ms: 90,
                    },
                },
                "another epoch",
            ),
        ] {
            assert_eq!(
                moves.apply(&stale, &admission()),
                Ok(Applied::Unchanged),
                "{why}"
            );
        }
        let copying = counted(TransferStage::Copying, 4096, 2, 99);
        assert_eq!(
            moves.apply(&copying, &admission()),
            Ok(Applied::Recorded(id)),
            "a later stage starts its own counts"
        );
        assert_eq!(
            moves.apply(
                &counted(TransferStage::Hashed, 5 << 30, 340, 120),
                &admission()
            ),
            Ok(Applied::Unchanged),
            "a stage never goes back"
        );
        assert_eq!(
            moves.records[&id]
                .transfer
                .as_ref()
                .map(|noted| noted.stage),
            Some(TransferStage::Copying)
        );
    }

    /// #3175: a copy that starts again is the next attempt: its note may
    /// count less, and clears what the last attempt had imported, so the
    /// retry's own progress can be committed. Only the next number is
    /// taken, and any other start counts, an earlier one too (a clock can
    /// go back across a restart); the last attempt's counts are no proof
    /// for this one.
    #[test]
    fn a_copy_that_starts_again_is_a_new_attempt_from_zero() {
        let mut moves = Moves::default();
        moves.apply(&request(0, "b"), &admission()).unwrap();
        let id = MoveId(1);
        advance(&mut moves, id, MovePhase::Prepared).unwrap();
        advance(&mut moves, id, MovePhase::SourceFenced).unwrap();
        let counted = |attempt, started, bytes| MoveChange::Counted {
            id,
            epoch: 0,
            transfer: Transfer {
                stage: TransferStage::Copying,
                bytes,
                entries: 0,
                attempt,
                started_at_unix_ms: started,
                hashing_started_at_unix_ms: None,
                grew_at_unix_ms: 50,
            },
        };
        let progress = |started, bytes| MoveChange::Progress {
            id,
            epoch: 0,
            bytes,
            entries: 0,
            started_at_unix_ms: started,
            at_unix_ms: 60,
        };
        moves.apply(&counted(1, 10, 5 << 30), &admission()).unwrap();
        moves.apply(&progress(10, 5 << 30), &admission()).unwrap();
        assert_eq!(moves.records[&id].imported_bytes, 5 << 30);
        for (stale, why) in [
            (counted(3, 20, 1 << 20), "skips an attempt"),
            (counted(1, 20, 1 << 20), "a retry under the same number"),
        ] {
            assert_eq!(
                moves.apply(&stale, &admission()),
                Ok(Applied::Unchanged),
                "{why}"
            );
        }
        assert_eq!(
            moves.apply(&counted(2, 20, 1 << 20), &admission()),
            Ok(Applied::Recorded(id))
        );
        assert_eq!(moves.records[&id].imported_bytes, 0, "cleared");
        assert_eq!(
            moves.apply(&progress(10, 6 << 30), &admission()),
            Ok(Applied::Unchanged),
            "the last attempt's progress"
        );
        assert_eq!(
            moves.apply(&progress(20, 1 << 30), &admission()),
            Ok(Applied::Recorded(id))
        );
        assert_eq!(moves.records[&id].imported_bytes, 1 << 30);
    }

    /// #3176: a run of empty files adds entries and no bytes. That's
    /// progress, and the record keeps both counts; a count that went back
    /// isn't.
    #[test]
    fn progress_in_entries_alone_moves_the_record() {
        let mut moves = Moves::default();
        moves.apply(&request(0, "b"), &admission()).unwrap();
        let id = MoveId(1);
        advance(&mut moves, id, MovePhase::Prepared).unwrap();
        advance(&mut moves, id, MovePhase::SourceFenced).unwrap();
        let progress = |bytes, entries, at| MoveChange::Progress {
            id,
            epoch: 0,
            bytes,
            entries,
            at_unix_ms: at,
            started_at_unix_ms: 1,
        };
        moves.apply(&progress(10, 5, 50), &admission()).unwrap();
        assert_eq!(
            moves.apply(&progress(10, 900, 60), &admission()),
            Ok(Applied::Recorded(id))
        );
        assert_eq!(moves.records[&id].imported_entries, 900);
        assert_eq!(moves.records[&id].changed_at_unix_ms, 60);
        assert_eq!(
            moves.apply(&progress(20, 800, 70), &admission()),
            Ok(Applied::Unchanged),
            "fewer entries than the record holds"
        );
    }

    /// #3138: `Alive` says the move was alive at a moment though no byte
    /// was copied (its source was hashing). It moves the record's clock and
    /// nothing else, only forward, and only for the move the leader saw.
    #[test]
    fn alive_moves_only_the_records_clock_and_only_forward_while_source_fenced() {
        let mut moves = Moves::default();
        moves.apply(&request(0, "b"), &admission()).unwrap();
        let id = MoveId(1);
        let alive = |epoch, at| MoveChange::Alive {
            id,
            epoch,
            at_unix_ms: at,
        };
        assert_eq!(
            moves.apply(&alive(0, 50), &admission()),
            Ok(Applied::Unchanged),
            "not before the source has fenced"
        );
        advance(&mut moves, id, MovePhase::Prepared).unwrap();
        advance(&mut moves, id, MovePhase::SourceFenced).unwrap();
        moves
            .apply(
                &MoveChange::Progress {
                    id,
                    epoch: 0,
                    bytes: 10,
                    entries: 0,
                    at_unix_ms: 40,
                    started_at_unix_ms: 1,
                },
                &admission(),
            )
            .unwrap();
        assert_eq!(
            moves.apply(&alive(9, 50), &admission()),
            Ok(Applied::Unchanged),
            "another epoch"
        );
        assert_eq!(
            moves.apply(&alive(0, 40), &admission()),
            Ok(Applied::Unchanged),
            "no newer than the record's clock"
        );
        assert_eq!(
            moves.apply(&alive(0, 39), &admission()),
            Ok(Applied::Unchanged),
            "older than the record's clock"
        );
        assert_eq!(moves.records[&id].changed_at_unix_ms, 40);
        let before = moves.records[&id].clone();
        assert_eq!(
            moves.apply(&alive(0, 50), &admission()),
            Ok(Applied::Recorded(id))
        );
        assert_eq!(
            moves.records[&id],
            MoveRecord {
                changed_at_unix_ms: 50,
                ..before
            },
            "the clock moves, and nothing else: the bytes stay"
        );
        assert_eq!(moves.records[&id].imported_bytes, 10);
        assert_eq!(
            moves.apply(&alive(0, 50), &admission()),
            Ok(Applied::Unchanged),
            "a repeat changes nothing"
        );
        advance(&mut moves, id, MovePhase::StateReady).unwrap();
        assert_eq!(
            moves.apply(&alive(0, 90), &admission()),
            Ok(Applied::Unchanged),
            "not once the copy is in"
        );
        assert_eq!(
            moves.apply(
                &MoveChange::Alive {
                    id: MoveId(7),
                    epoch: 0,
                    at_unix_ms: 90
                },
                &admission()
            ),
            Err(MoveRefusal::NoMove(MoveId(7)))
        );
    }

    /// The change is a Raft entry: its wire form is part of the protocol.
    #[test]
    fn alive_serialises_with_its_tag() {
        let alive = MoveChange::Alive {
            id: MoveId(3),
            epoch: 2,
            at_unix_ms: 77,
        };
        let json = serde_json::to_string(&alive).unwrap();
        assert!(json.contains(r#""change":"alive""#), "{json}");
        assert_eq!(serde_json::from_str::<MoveChange>(&json).unwrap(), alive);
    }

    /// #657 step 2 review, S2-4: a volume is pulled by the target over the
    /// source's API. Without node certificates nothing proves which node
    /// pulls it, so a volume move is refused before it starts unless the
    /// leader's node config opts in for development.
    #[test]
    fn a_volume_move_without_node_certificates_is_refused_unless_opted_in() {
        let volumes = Admission {
            managed_volumes: true,
            ..admission()
        };
        let over = |transport| MoveChange::Request {
            replica: web(0),
            source: node("a"),
            target: node("b"),
            mode: MoveMode::Cold,
            requested_by: "alice".into(),
            cause: MoveCause::Operator,
            transport,
            at_unix_ms: 1,
            council_id: String::new(),
            restore: None,
        };
        let mut moves = Moves::default();
        assert_eq!(
            moves.apply(&over(VolumeTransport::Unauthenticated), &volumes),
            Err(MoveRefusal::InsecureVolumeTransfer("default/web".into()))
        );
        assert_eq!(moves, Moves::default(), "a refusal changes nothing");
        let message = MoveRefusal::InsecureVolumeTransfer("default/web".into()).to_string();
        assert!(
            message.contains("allow_insecure_volume_transfer"),
            "{message}"
        );

        for transport in [
            VolumeTransport::NodeCertificates,
            VolumeTransport::InsecureOptIn,
        ] {
            let mut moves = Moves::default();
            assert!(
                moves.apply(&over(transport), &volumes).is_ok(),
                "{transport:?}"
            );
        }
        let mut moves = Moves::default();
        assert!(
            moves
                .apply(&over(VolumeTransport::Unauthenticated), &admission())
                .is_ok(),
            "an app with no managed volume moves no data, so it needs no opt-in"
        );
    }

    fn advance(moves: &mut Moves, id: MoveId, to: MovePhase) -> Result<Applied, MoveRefusal> {
        let epoch = moves.records[&id].epoch;
        moves.apply(
            &MoveChange::Advance {
                id,
                epoch,
                to,
                at_unix_ms: 2,
            },
            &admission(),
        )
    }

    fn walk_to(moves: &mut Moves, id: MoveId, last: MovePhase) {
        let mut phase = moves.records[&id].phase;
        while phase != last {
            phase = phase.next().unwrap();
            advance(moves, id, phase).unwrap();
        }
    }

    #[test]
    fn a_request_records_the_move_at_the_replicas_epoch() {
        let mut moves = Moves::default();
        let applied = moves.apply(&request(0, "b"), &admission()).unwrap();
        assert_eq!(applied, Applied::Recorded(MoveId(1)));
        let record = &moves.records[&MoveId(1)];
        assert_eq!(record.phase, MovePhase::Requested);
        assert_eq!(record.epoch, 0);
        assert_eq!(record.spec_fingerprint, "v1");
        assert!(moves.holds(&web(0)));
        assert!(!moves.holds(&web(1)));
    }

    #[test]
    fn admission_refuses_each_case_by_name() {
        let cases: Vec<(Admission, &str, MoveRefusal)> = vec![
            (
                Admission {
                    spec_fingerprint: None,
                    ..admission()
                },
                "b",
                MoveRefusal::NoApp("default/web".into()),
            ),
            (
                Admission {
                    placed_on: Some(node("c")),
                    ..admission()
                },
                "b",
                MoveRefusal::NotOnSource {
                    replica: "default/web-0".into(),
                    named: "a".into(),
                    actual: "c".into(),
                },
            ),
            (
                admission(),
                "a",
                MoveRefusal::SameNode("default/web-0".into(), "a".into()),
            ),
            (
                Admission {
                    target_retired: true,
                    ..admission()
                },
                "b",
                MoveRefusal::TargetRetired("b".into()),
            ),
            (
                Admission {
                    target_cordoned: true,
                    ..admission()
                },
                "b",
                MoveRefusal::TargetCordoned("b".into()),
            ),
            (
                Admission {
                    host_paths: true,
                    ..admission()
                },
                "b",
                MoveRefusal::HostPath("default/web".into()),
            ),
            (
                Admission {
                    managed_volumes: true,
                    volume_sharers: true,
                    ..admission()
                },
                "b",
                MoveRefusal::SharedVolume("default/web".into()),
            ),
            (
                Admission {
                    rollout_in_flight: true,
                    ..admission()
                },
                "b",
                MoveRefusal::RolloutInFlight("default/web".into()),
            ),
        ];
        for (admission, target, refusal) in cases {
            let mut moves = Moves::default();
            assert_eq!(moves.apply(&request(0, target), &admission), Err(refusal));
            assert_eq!(moves, Moves::default(), "a refusal changes nothing");
        }
    }

    #[test]
    fn one_replica_moves_once_at_a_time_and_an_app_within_its_budget() {
        let mut moves = Moves::default();
        moves.apply(&request(0, "b"), &admission()).unwrap();
        assert_eq!(
            moves.apply(&request(0, "c"), &admission()),
            Err(MoveRefusal::AlreadyMoving {
                replica: "default/web-0".into(),
                id: MoveId(1)
            })
        );
        assert!(matches!(
            moves.apply(&request(1, "c"), &admission()),
            Err(MoveRefusal::OverBudget { .. })
        ));
        let roomy = Admission {
            max_unavailable: 2,
            ..admission()
        };
        moves.apply(&request(1, "c"), &roomy).unwrap();
    }

    #[test]
    fn a_move_walks_its_phases_in_order_only() {
        let mut moves = Moves::default();
        moves.apply(&request(0, "b"), &admission()).unwrap();
        let id = MoveId(1);
        assert_eq!(
            advance(&mut moves, id, MovePhase::SourceFenced),
            Err(MoveRefusal::NotNext {
                id,
                phase: MovePhase::Requested,
                to: MovePhase::SourceFenced
            })
        );
        advance(&mut moves, id, MovePhase::Prepared).unwrap();
        assert_eq!(
            advance(&mut moves, id, MovePhase::Prepared),
            Ok(Applied::Unchanged),
            "a duplicate changes nothing"
        );
        assert!(
            advance(&mut moves, id, MovePhase::Requested).is_err(),
            "a late change can't take it back"
        );
    }

    #[test]
    fn a_change_decided_at_another_epoch_is_refused() {
        let mut moves = Moves::default();
        moves.apply(&request(0, "b"), &admission()).unwrap();
        let stale = MoveChange::Advance {
            id: MoveId(1),
            epoch: 7,
            to: MovePhase::Prepared,
            at_unix_ms: 2,
        };
        assert_eq!(
            moves.apply(&stale, &admission()),
            Err(MoveRefusal::EpochMoved {
                id: MoveId(1),
                expected: 7,
                current: 0
            })
        );
    }

    #[test]
    fn activation_hands_the_target_the_next_epoch() {
        let mut moves = Moves::default();
        moves.apply(&request(0, "b"), &admission()).unwrap();
        walk_to(&mut moves, MoveId(1), MovePhase::StateReady);
        let applied = advance(&mut moves, MoveId(1), MovePhase::ActivationAuthorised).unwrap();
        assert_eq!(
            applied,
            Applied::Activated {
                replica: web(0),
                target: node("b")
            }
        );
        assert_eq!(moves.epoch(&web(0)), 1);
    }

    #[test]
    fn cancel_before_activation_hands_the_source_a_new_epoch() {
        for phase in [
            MovePhase::Requested,
            MovePhase::Prepared,
            MovePhase::SourceFenced,
            MovePhase::StateReady,
        ] {
            let mut moves = Moves::default();
            moves.apply(&request(0, "b"), &admission()).unwrap();
            walk_to(&mut moves, MoveId(1), phase);
            let cancel = MoveChange::Cancel {
                id: MoveId(1),
                reason: "changed my mind".into(),
                at_unix_ms: 3,
            };
            moves.apply(&cancel, &admission()).unwrap();
            let record = &moves.records[&MoveId(1)];
            assert_eq!(record.phase, MovePhase::Cancelled);
            assert_eq!(record.stopped_in, Some(phase));
            assert_eq!(moves.epoch(&web(0)), 1, "the source gets epoch 1");
            assert!(!moves.holds(&web(0)));
            assert_eq!(moves.apply(&cancel, &admission()), Ok(Applied::Unchanged));
        }
    }

    #[test]
    fn nothing_undoes_activation() {
        let mut moves = Moves::default();
        moves.apply(&request(0, "b"), &admission()).unwrap();
        walk_to(&mut moves, MoveId(1), MovePhase::ActivationAuthorised);
        let cancel = MoveChange::Cancel {
            id: MoveId(1),
            reason: "too late".into(),
            at_unix_ms: 3,
        };
        assert_eq!(
            moves.apply(&cancel, &admission()),
            Err(MoveRefusal::PastActivation(MoveId(1)))
        );
        assert_eq!(moves.epoch(&web(0)), 1);
    }

    /// #3099: the council keeps the id its first admitted move drew, and
    /// no later one changes it.
    #[test]
    fn the_council_keeps_the_id_of_its_first_admitted_move() {
        let mut moves = Moves::default();
        let refused = Admission {
            spec_fingerprint: None,
            ..admission()
        };
        assert!(moves.apply(&request(0, "b"), &refused).is_err());
        assert_eq!(moves.council_id, None, "a refused request changes nothing");
        moves.apply(&request(0, "b"), &admission()).unwrap();
        assert_eq!(moves.council_id.as_deref(), Some("c1"));
        let later = MoveChange::Request {
            replica: web(1),
            source: node("a"),
            target: node("b"),
            mode: MoveMode::Cold,
            requested_by: "alice".into(),
            cause: MoveCause::Operator,
            transport: VolumeTransport::NodeCertificates,
            at_unix_ms: 2,
            council_id: "c9".into(),
            restore: None,
        };
        let room = Admission {
            max_unavailable: 2,
            ..admission()
        };
        moves.apply(&later, &room).unwrap();
        assert_eq!(moves.council_id.as_deref(), Some("c1"));
    }

    #[test]
    fn a_move_that_needs_recovery_holds_its_replica() {
        let mut moves = Moves::default();
        moves.apply(&request(0, "b"), &admission()).unwrap();
        walk_to(&mut moves, MoveId(1), MovePhase::ActivationAuthorised);
        moves
            .apply(
                &MoveChange::RecoveryRequired {
                    id: MoveId(1),
                    reason: "target silent".into(),
                    at_unix_ms: 4,
                },
                &admission(),
            )
            .unwrap();
        assert!(moves.holds(&web(0)));
        let again = MoveChange::Request {
            replica: web(0),
            source: node("b"),
            target: node("c"),
            mode: MoveMode::Cold,
            requested_by: "alice".into(),
            cause: MoveCause::Operator,
            transport: VolumeTransport::NodeCertificates,
            at_unix_ms: 5,
            council_id: "c2".into(),
            restore: None,
        };
        let on_b = Admission {
            placed_on: Some(node("b")),
            ..admission()
        };
        assert_eq!(
            moves.apply(&again, &on_b),
            Err(MoveRefusal::NeedsRecovery {
                replica: "default/web-0".into(),
                id: MoveId(1)
            })
        );
    }

    #[test]
    fn resolving_a_move_releases_its_replica_to_ordinary_scheduling() {
        let mut moves = Moves::default();
        moves.apply(&request(0, "b"), &admission()).unwrap();
        walk_to(&mut moves, MoveId(1), MovePhase::ActivationAuthorised);
        moves
            .apply(
                &MoveChange::RecoveryRequired {
                    id: MoveId(1),
                    reason: "target silent".into(),
                    at_unix_ms: 4,
                },
                &admission(),
            )
            .unwrap();
        let resolve = MoveChange::Resolve {
            id: MoveId(1),
            reason: "resolved by alice".into(),
            at_unix_ms: 5,
        };
        moves.apply(&resolve, &admission()).unwrap();
        assert_eq!(moves.records[&MoveId(1)].phase, MovePhase::Released);
        assert!(!moves.holds(&web(0)));
        assert_eq!(moves.apply(&resolve, &admission()), Ok(Applied::Unchanged));
        assert_eq!(moves.epoch(&web(0)), 1, "the target's epoch stands");
        let on_b = Admission {
            placed_on: Some(node("b")),
            ..admission()
        };
        let again = MoveChange::Request {
            replica: web(0),
            source: node("b"),
            target: node("c"),
            mode: MoveMode::Cold,
            requested_by: "alice".into(),
            cause: MoveCause::Operator,
            transport: VolumeTransport::NodeCertificates,
            at_unix_ms: 6,
            council_id: "c2".into(),
            restore: None,
        };
        moves.apply(&again, &on_b).unwrap();
    }

    #[test]
    fn nothing_holds_a_move_for_recovery_or_resolves_it_before_activation() {
        for phase in [
            MovePhase::Requested,
            MovePhase::Prepared,
            MovePhase::SourceFenced,
            MovePhase::StateReady,
        ] {
            let mut moves = Moves::default();
            moves.apply(&request(0, "b"), &admission()).unwrap();
            walk_to(&mut moves, MoveId(1), phase);
            let hold = MoveChange::RecoveryRequired {
                id: MoveId(1),
                reason: "x".into(),
                at_unix_ms: 4,
            };
            assert_eq!(
                moves.apply(&hold, &admission()),
                Err(MoveRefusal::NotActivated(MoveId(1)))
            );
            let resolve = MoveChange::Resolve {
                id: MoveId(1),
                reason: "x".into(),
                at_unix_ms: 4,
            };
            assert_eq!(
                moves.apply(&resolve, &admission()),
                Err(MoveRefusal::NotActivated(MoveId(1)))
            );
        }
    }

    #[test]
    fn finished_moves_are_kept_up_to_a_bound() {
        let mut moves = Moves::default();
        for _ in 0..FINISHED_MOVES_KEPT + 5 {
            moves.apply(&request(0, "b"), &admission()).unwrap();
            let id = MoveId(moves.last_id);
            moves
                .apply(
                    &MoveChange::Cancel {
                        id,
                        reason: "test".into(),
                        at_unix_ms: 1,
                    },
                    &admission(),
                )
                .unwrap();
        }
        assert_eq!(moves.records.len(), FINISHED_MOVES_KEPT);
        assert_eq!(moves.last_id, (FINISHED_MOVES_KEPT + 5) as u64);
    }

    /// #3169 review H1: a released move that carried volumes may be all
    /// that says where the replica's last good copy is (its tombstone), and
    /// a drain's status lists it from the record. However many moves finish
    /// after it, it's kept while it's still its replica's latest move; a
    /// later move of that replica supersedes it, and then it may go.
    #[test]
    fn a_released_volume_move_outlives_the_finished_bound_until_superseded() {
        let volumes = Admission {
            managed_volumes: true,
            volumes: vec!["/data".into()],
            ..admission()
        };
        let mut moves = Moves::default();
        moves.apply(&request(0, "b"), &volumes).unwrap();
        walk_to(&mut moves, MoveId(1), MovePhase::ActivationAuthorised);
        moves
            .apply(
                &MoveChange::RecoveryRequired {
                    id: MoveId(1),
                    reason: "target silent".into(),
                    at_unix_ms: 4,
                },
                &volumes,
            )
            .unwrap();
        moves
            .apply(
                &MoveChange::Resolve {
                    id: MoveId(1),
                    reason: "resolved by alice".into(),
                    at_unix_ms: 5,
                },
                &volumes,
            )
            .unwrap();
        let complete = |moves: &mut Moves, ordinal: u32| {
            moves.apply(&request(ordinal, "b"), &admission()).unwrap();
            let id = MoveId(moves.last_id);
            walk_to(moves, id, MovePhase::Completed);
        };
        for _ in 0..=FINISHED_MOVES_KEPT {
            complete(&mut moves, 1);
        }
        let released = moves.records.get(&MoveId(1)).expect("the released move");
        assert_eq!(released.phase, MovePhase::Released);
        assert_eq!(moves.latest_for(&web(0)).map(|r| r.id), Some(MoveId(1)));

        // A later move of the replica supersedes it: then it ages out.
        complete(&mut moves, 0);
        for _ in 0..=FINISHED_MOVES_KEPT {
            complete(&mut moves, 1);
        }
        assert!(!moves.records.contains_key(&MoveId(1)));
        assert_eq!(moves.records.len(), FINISHED_MOVES_KEPT);
    }

    #[test]
    fn moves_survive_a_snapshot_round_trip() {
        let mut moves = Moves::default();
        moves.apply(&request(0, "b"), &admission()).unwrap();
        walk_to(&mut moves, MoveId(1), MovePhase::Active);
        let json = serde_json::to_string(&moves).unwrap();
        let back: Moves = serde_json::from_str(&json).unwrap();
        assert_eq!(back, moves);
    }

    #[test]
    fn a_move_id_reads_with_or_without_its_prefix() {
        assert_eq!("m12".parse::<MoveId>(), Ok(MoveId(12)));
        assert_eq!("12".parse::<MoveId>(), Ok(MoveId(12)));
        assert!("m0".parse::<MoveId>().is_err());
        assert!("x".parse::<MoveId>().is_err());
        assert_eq!(MoveId(3).to_string(), "m3");
    }
}
