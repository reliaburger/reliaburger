//! The source's ledger of the volumes it set aside in moves (#657).
//!
//! When a move carrying volumes activates, the source renames its old copy
//! to a tombstone, `<volume>.move-tombstone-<id>-e<epoch>`, rather than
//! deleting it: if anything is wrong with the moved copy, the old one is
//! still there. A day after the move completed the node removes it; a move
//! that never completed (released after its target was lost, or waiting
//! for an operator's recovery) keeps its tombstone until an operator
//! removes it, since it may be the only good copy left.
//!
//! The day is counted here, in monotonic time this node has kept the
//! tombstone since it saw the move complete, not from the council's record
//! of the move (which keeps only the last
//! [`crate::moves::types::FINISHED_MOVES_KEPT`] finished moves) and not from
//! the wall clock (which an appliance may correct forwards by years at its
//! first time sync). The ledger is a small
//! JSON file in the node's state directory, written whole through a synced
//! temporary file and a rename, like the move fence.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

use super::types::{MoveId, Replica};

/// The ledger's file name in the node's state directory.
pub const FILE_NAME: &str = "move-tombstones.json";

const SCHEMA: u32 = 1;
const MAX_LEDGER_BYTES: u64 = 16 * 1024 * 1024;

/// How long a source keeps a tombstone after setting it aside, in
/// milliseconds: a day to notice anything wrong with the moved copy (an
/// operator can remove it sooner with `relish volumes delete`).
pub const RETENTION_MS: u64 = 24 * 60 * 60 * 1000;

/// One volume a move set aside on this node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tombstone {
    /// The replica that moved away.
    pub replica: Replica,
    /// The move.
    pub id: MoveId,
    /// The move's epoch, part of the tombstone's name.
    pub epoch: u64,
    /// The volume's mount path in the app.
    pub volume: String,
    /// Whether this node has seen the move complete (the target reported
    /// the replica healthy). Until then the tombstone may be the only good
    /// copy left, and it is kept (#657 step 3 review, T1).
    #[serde(default)]
    pub completed: bool,
    /// How long this node has kept it since the move completed, in
    /// milliseconds of monotonic time: a wall clock that jumps forward (an
    /// appliance before its first time sync) can't make it due early
    /// (T2).
    #[serde(default)]
    pub retained_ms: u64,
    /// A failover set it aside, rather than a cold move or a restore. A
    /// failover's old copy may hold the writes the failover lost, so its
    /// day never starts: it's kept until an operator removes it (#2114,
    /// #3353).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub failover: bool,
}

impl Tombstone {
    /// A tombstone just set aside for `volume` of the move `order`
    /// describes.
    pub fn set_aside(replica: Replica, id: MoveId, epoch: u64, volume: String) -> Self {
        Self {
            replica,
            id,
            epoch,
            volume,
            completed: false,
            retained_ms: 0,
            failover: false,
        }
    }

    /// Which kind of move set it aside.
    pub fn origin(&self) -> TombstoneOrigin {
        if self.failover {
            TombstoneOrigin::Failover
        } else {
            TombstoneOrigin::Move
        }
    }

    /// The mount path the tombstone answers to in `relish volumes` and
    /// `relish volumes delete`: the volume's own, with the tombstone's
    /// suffix.
    pub fn mount_path(&self) -> String {
        format!("{}.move-tombstone-{}-e{}", self.volume, self.id, self.epoch)
    }

    fn same(&self, other: &Tombstone) -> bool {
        self.replica == other.replica
            && self.id == other.id
            && self.epoch == other.epoch
            && self.volume == other.volume
    }
}

/// What set a tombstone aside, which decides when it goes (#3353).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TombstoneOrigin {
    /// A cold move or a restore: the node removes it a day after the move
    /// completed, and keeps it if the move didn't complete.
    Move,
    /// A failover: kept until an operator removes it, since it may hold the
    /// writes the failover lost.
    Failover,
}

/// Every node's tombstones, as its move guard last recorded them, so the
/// node's `GET /v1/volumes` can say what set each one aside. Keyed by node
/// name: a test process runs several nodes.
static HELD: LazyLock<Mutex<BTreeMap<String, Vec<Tombstone>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn held() -> MutexGuard<'static, BTreeMap<String, Vec<Tombstone>>> {
    // Short synchronous critical sections only, never held across an
    // await: a std mutex is the simplest lock for a plain map.
    HELD.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Record `node`'s tombstones, replacing what it recorded before.
pub fn record_held(node: &str, ledger: &TombstoneLedger) {
    let mut held = held();
    if ledger.is_empty() {
        held.remove(node);
    } else {
        held.insert(node.to_string(), ledger.entries.clone());
    }
}

/// What set aside the tombstone at `mount_path` of `namespace/app` on
/// `node`, if its ledger holds it; `None` for any other volume, or before
/// the node has read its ledger.
pub fn origin_of(
    node: &str,
    namespace: &str,
    app: &str,
    mount_path: &str,
) -> Option<TombstoneOrigin> {
    held().get(node)?.iter().find_map(|entry| {
        (entry.replica.app.namespace == namespace
            && entry.replica.app.name == app
            && entry.mount_path() == mount_path)
            .then(|| entry.origin())
    })
}

/// What a tombstone's mount path says: the volume it was, and the move
/// that set it aside. A client reads this from `relish volumes`' listing,
/// which carries no ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TombstoneName {
    /// The volume's own mount path.
    pub volume: String,
    /// The move that set it aside.
    pub id: MoveId,
    /// The move's epoch.
    pub epoch: u64,
}

impl TombstoneName {
    /// Read a mount path written by [`Tombstone::mount_path`], or `None` for
    /// any other path.
    pub fn parse(path: &str) -> Option<Self> {
        let (volume, suffix) = path.rsplit_once(".move-tombstone-")?;
        let (id, epoch) = suffix.split_once("-e")?;
        if !volume.starts_with('/') || volume.len() < 2 || !id.starts_with('m') {
            return None;
        }
        Some(Self {
            volume: volume.to_string(),
            id: id.parse().ok()?,
            epoch: epoch.parse().ok()?,
        })
    }
}

/// What the mount path of a copy a move left on its target says: the
/// volume it was meant to become, and the move that staged it. The volume
/// layer sets such a copy aside as `<volume>.move-orphan-<id>` once no move
/// owes it any more (`grill::volume`); `relish volumes` reads the move back
/// from the name (#3189).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveOrphanName {
    /// The volume's own mount path.
    pub volume: String,
    /// The move that staged the copy.
    pub id: MoveId,
}

impl MoveOrphanName {
    /// Read a mount path like `/data.move-orphan-m4`, or `None` for any
    /// other path.
    pub fn parse(path: &str) -> Option<Self> {
        let (volume, id) = path.rsplit_once(".move-orphan-")?;
        if !volume.starts_with('/') || volume.len() < 2 || !id.starts_with('m') {
            return None;
        }
        Some(Self {
            volume: volume.to_string(),
            id: id.parse().ok()?,
        })
    }
}

/// Every tombstone this node still holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TombstoneLedger {
    entries: Vec<Tombstone>,
}

#[derive(Serialize, Deserialize)]
struct LedgerFile {
    schema: u32,
    entries: Vec<Tombstone>,
}

impl TombstoneLedger {
    /// Note a tombstone. Noting one already there changes nothing; returns
    /// whether the ledger changed.
    pub fn note(&mut self, tombstone: Tombstone) -> bool {
        if self.entries.iter().any(|entry| entry.same(&tombstone)) {
            return false;
        }
        self.entries.push(tombstone);
        true
    }

    /// The move `id` completed: its tombstones start their day. Returns
    /// whether the ledger changed.
    pub fn complete(&mut self, id: MoveId) -> bool {
        let mut changed = false;
        for entry in self.entries.iter_mut().filter(|entry| entry.id == id) {
            changed |= !entry.completed;
            entry.completed = true;
        }
        changed
    }

    /// Count `elapsed_ms` of monotonic time against every tombstone whose
    /// move has completed.
    pub fn age(&mut self, elapsed_ms: u64) {
        for entry in self.entries.iter_mut().filter(|entry| entry.completed) {
            entry.retained_ms = entry.retained_ms.saturating_add(elapsed_ms);
        }
    }

    /// The tombstones kept a day since their move completed, except those
    /// whose move `held` says still needs them. A move that never
    /// completed (released after its target was lost, or waiting for an
    /// operator's recovery) keeps its tombstone until an operator removes
    /// it.
    pub fn due(&self, held: impl Fn(MoveId) -> bool) -> Vec<Tombstone> {
        self.entries
            .iter()
            .filter(|entry| entry.completed && entry.retained_ms >= RETENTION_MS)
            .filter(|entry| !held(entry.id))
            .cloned()
            .collect()
    }

    /// Forget a tombstone once it's gone; returns whether the ledger
    /// changed.
    pub fn forget(&mut self, tombstone: &Tombstone) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| !entry.same(tombstone));
        self.entries.len() != before
    }

    /// The tombstones held, oldest first.
    pub fn entries(&self) -> &[Tombstone] {
        &self.entries
    }

    /// Whether the ledger holds nothing.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// The ledger's path in a node's state directory.
pub fn path(state_dir: &Path) -> PathBuf {
    state_dir.join(FILE_NAME)
}

/// Read the ledger; a missing file is an empty one. Blocking I/O.
pub fn load(path: &Path) -> std::io::Result<TombstoneLedger> {
    let Some(file) = crate::durable::read_json_if_exists::<LedgerFile>(
        path,
        MAX_LEDGER_BYTES,
        crate::durable::Access::Regular,
    )?
    else {
        return Ok(TombstoneLedger::default());
    };
    if file.schema != SCHEMA {
        return Err(std::io::Error::other(format!(
            "move tombstone ledger {} has schema {}, not {SCHEMA}",
            path.display(),
            file.schema
        )));
    }
    Ok(TombstoneLedger {
        entries: file.entries,
    })
}

/// Write the ledger whole and durably. Blocking I/O.
pub fn save(path: &Path, ledger: &TombstoneLedger) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(&LedgerFile {
        schema: SCHEMA,
        entries: ledger.entries.clone(),
    })?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(&bytes)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    std::fs::File::open(parent)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::types::AppId;

    fn tombstone(id: u64) -> Tombstone {
        Tombstone::set_aside(
            Replica {
                app: AppId::new("db", "default"),
                ordinal: 0,
            },
            MoveId(id),
            2,
            "/data".into(),
        )
    }

    /// #3353: the node says what set each tombstone aside, from its
    /// ledger, so `relish volumes` can say when it goes. A ledger written
    /// before the field reads as a move's.
    #[test]
    fn the_ledger_says_which_tombstones_a_failover_set_aside() {
        let mut ledger = TombstoneLedger::default();
        ledger.note(tombstone(4));
        let mut failover = tombstone(5);
        failover.failover = true;
        ledger.note(failover);
        record_held("tombstone-origin-node", &ledger);
        let origin = |path: &str| origin_of("tombstone-origin-node", "default", "db", path);
        assert_eq!(
            origin("/data.move-tombstone-m4-e2"),
            Some(TombstoneOrigin::Move)
        );
        assert_eq!(
            origin("/data.move-tombstone-m5-e2"),
            Some(TombstoneOrigin::Failover)
        );
        assert_eq!(origin("/data"), None);
        assert_eq!(
            origin_of(
                "another-node",
                "default",
                "db",
                "/data.move-tombstone-m5-e2"
            ),
            None
        );
        record_held("tombstone-origin-node", &TombstoneLedger::default());
        assert_eq!(origin("/data.move-tombstone-m5-e2"), None);

        let old: Tombstone = serde_json::from_str(
            r#"{"replica":{"app":{"name":"db","namespace":"default"},"ordinal":0},
                "id":4,"epoch":2,"volume":"/data"}"#,
        )
        .unwrap();
        assert_eq!(old.origin(), TombstoneOrigin::Move);
    }

    #[test]
    fn a_tombstone_answers_to_its_volumes_path_with_the_moves_suffix() {
        assert_eq!(tombstone(4).mount_path(), "/data.move-tombstone-m4-e2");
    }

    #[test]
    fn a_tombstones_mount_path_reads_back_and_nothing_else_does() {
        let read = TombstoneName::parse(&tombstone(4).mount_path()).unwrap();
        assert_eq!(
            read,
            TombstoneName {
                volume: "/data".into(),
                id: MoveId(4),
                epoch: 2,
            }
        );
        for path in [
            "/data",
            "/data.move-orphan-m4",
            ".move-tombstone-m4-e2",
            "/.move-tombstone-m4-e2",
            "/data.move-tombstone-4-e2",
            "/data.move-tombstone-m0-e2",
            "/data.move-tombstone-m4-e",
            "/data.move-tombstone-m4-e2x",
            "/data.move-tombstone-m4",
        ] {
            assert_eq!(TombstoneName::parse(path), None, "{path}");
        }
    }

    /// #3189: the copy a move left on its target names its move too.
    #[test]
    fn a_move_orphans_mount_path_reads_back_and_nothing_else_does() {
        assert_eq!(
            MoveOrphanName::parse("/data.move-orphan-m4"),
            Some(MoveOrphanName {
                volume: "/data".into(),
                id: MoveId(4),
            })
        );
        assert_eq!(
            MoveOrphanName::parse("/var/lib/db.move-orphan-m12")
                .unwrap()
                .volume,
            "/var/lib/db"
        );
        for not_one in [
            "/data",
            "/data.move-tombstone-m4-e2",
            ".move-orphan-m4",
            "/.move-orphan-m4",
            "/data.move-orphan-4",
            "/data.move-orphan-m0",
            "/data.move-orphan-m4.img",
            "/data.move-orphan-",
        ] {
            assert_eq!(MoveOrphanName::parse(not_one), None, "{not_one}");
        }
    }

    /// #657 step 3 review, T1: the day starts when the move completes; a
    /// move that never completes keeps its tombstone however long.
    #[test]
    fn a_tombstone_is_due_a_day_after_its_move_completed_and_never_before() {
        let mut ledger = TombstoneLedger::default();
        assert!(ledger.note(tombstone(4)));
        ledger.age(10 * RETENTION_MS);
        assert!(ledger.due(|_| false).is_empty(), "not completed: kept");
        assert!(ledger.complete(MoveId(4)));
        assert!(
            !ledger.complete(MoveId(4)),
            "completing again changes nothing"
        );
        ledger.age(RETENTION_MS - 1);
        assert!(ledger.due(|_| false).is_empty());
        ledger.age(1);
        assert_eq!(ledger.due(|_| false).len(), 1);
    }

    #[test]
    fn noting_a_tombstone_again_keeps_its_age() {
        let mut ledger = TombstoneLedger::default();
        ledger.note(tombstone(4));
        ledger.complete(MoveId(4));
        ledger.age(RETENTION_MS);
        assert!(!ledger.note(tombstone(4)), "a pass repeats the note");
        assert_eq!(ledger.due(|_| false).len(), 1);
    }

    #[test]
    fn a_tombstone_whose_move_still_needs_it_is_never_due() {
        let mut ledger = TombstoneLedger::default();
        for id in [4, 5] {
            ledger.note(tombstone(id));
            ledger.complete(MoveId(id));
        }
        ledger.age(10 * RETENTION_MS);
        let due = ledger.due(|id| id == MoveId(4));
        assert_eq!(
            due.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            vec![MoveId(5)]
        );
    }

    #[test]
    fn a_removed_tombstone_is_forgotten() {
        let mut ledger = TombstoneLedger::default();
        ledger.note(tombstone(4));
        let mut aged = tombstone(4);
        aged.retained_ms = 77;
        assert!(ledger.forget(&aged), "matched by name, not age");
        assert!(ledger.is_empty());
        assert!(!ledger.forget(&tombstone(4)));
    }

    #[test]
    fn the_ledger_survives_a_restart_with_its_ages() {
        let dir = tempfile::tempdir().unwrap();
        let path = path(dir.path());
        assert_eq!(load(&path).unwrap(), TombstoneLedger::default());
        let mut ledger = TombstoneLedger::default();
        ledger.note(tombstone(4));
        ledger.note(tombstone(5));
        ledger.complete(MoveId(4));
        ledger.age(1_000);
        save(&path, &ledger).unwrap();
        assert_eq!(load(&path).unwrap(), ledger);
    }

    #[test]
    fn a_ledger_of_another_schema_is_refused_not_read_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = path(dir.path());
        std::fs::write(&path, br#"{"schema":99,"entries":[]}"#).unwrap();
        assert!(load(&path).is_err());
    }
}
