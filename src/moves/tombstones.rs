//! The source's ledger of the volumes it set aside in moves (#657).
//!
//! When a move carrying volumes activates, the source renames its old copy
//! to a tombstone, `<volume>.move-tombstone-<id>-e<epoch>`, rather than
//! deleting it: if anything is wrong with the moved copy, the old one is
//! still there. A day later the node removes it.
//!
//! The day is counted from when this node set the copy aside, recorded
//! here, not from the council's record of the move: the council keeps only
//! the last [`crate::moves::types::FINISHED_MOVES_KEPT`] finished moves, and
//! a busy day (a drain, say) could push a move out of that window before its
//! tombstone was due, leaving it on disk for ever. The ledger is a small
//! JSON file in the node's state directory, written whole through a synced
//! temporary file and a rename, like the move fence.

use std::io::Write;
use std::path::{Path, PathBuf};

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
    /// When this node renamed the copy aside.
    pub set_aside_at_unix_ms: u64,
}

impl Tombstone {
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
    /// Note a tombstone. Noting one already there changes nothing, so its
    /// clock isn't restarted; returns whether the ledger changed.
    pub fn note(&mut self, tombstone: Tombstone) -> bool {
        if self.entries.iter().any(|entry| entry.same(&tombstone)) {
            return false;
        }
        self.entries.push(tombstone);
        true
    }

    /// The tombstones whose retention has passed at `now_unix_ms`, except
    /// those whose move `held` says still needs them (a move still in
    /// flight, or one waiting for an operator's recovery).
    pub fn due(&self, now_unix_ms: u64, held: impl Fn(MoveId) -> bool) -> Vec<Tombstone> {
        self.entries
            .iter()
            .filter(|entry| now_unix_ms.saturating_sub(entry.set_aside_at_unix_ms) >= RETENTION_MS)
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

    fn tombstone(id: u64, at: u64) -> Tombstone {
        Tombstone {
            replica: Replica {
                app: AppId::new("db", "default"),
                ordinal: 0,
            },
            id: MoveId(id),
            epoch: 2,
            volume: "/data".into(),
            set_aside_at_unix_ms: at,
        }
    }

    #[test]
    fn a_tombstone_answers_to_its_volumes_path_with_the_moves_suffix() {
        assert_eq!(tombstone(4, 0).mount_path(), "/data.move-tombstone-m4-e2");
    }

    #[test]
    fn a_tombstone_is_due_a_day_after_it_was_set_aside_and_not_before() {
        let mut ledger = TombstoneLedger::default();
        assert!(ledger.note(tombstone(4, 1_000)));
        let free = |_| false;
        assert!(ledger.due(1_000 + RETENTION_MS - 1, free).is_empty());
        assert_eq!(
            ledger.due(1_000 + RETENTION_MS, free),
            vec![tombstone(4, 1_000)]
        );
    }

    #[test]
    fn noting_a_tombstone_again_keeps_its_first_time() {
        let mut ledger = TombstoneLedger::default();
        assert!(ledger.note(tombstone(4, 1_000)));
        assert!(!ledger.note(tombstone(4, 9_000)), "a pass repeats the note");
        assert_eq!(ledger.due(1_000 + RETENTION_MS, |_| false).len(), 1);
    }

    #[test]
    fn a_tombstone_whose_move_still_needs_it_is_never_due() {
        let mut ledger = TombstoneLedger::default();
        ledger.note(tombstone(4, 0));
        ledger.note(tombstone(5, 0));
        let due = ledger.due(10 * RETENTION_MS, |id| id == MoveId(4));
        assert_eq!(due, vec![tombstone(5, 0)]);
    }

    #[test]
    fn a_removed_tombstone_is_forgotten() {
        let mut ledger = TombstoneLedger::default();
        ledger.note(tombstone(4, 0));
        assert!(
            ledger.forget(&tombstone(4, 77)),
            "matched by name, not time"
        );
        assert!(ledger.is_empty());
        assert!(!ledger.forget(&tombstone(4, 0)));
    }

    #[test]
    fn the_ledger_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = path(dir.path());
        assert_eq!(load(&path).unwrap(), TombstoneLedger::default());
        let mut ledger = TombstoneLedger::default();
        ledger.note(tombstone(4, 1_000));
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
