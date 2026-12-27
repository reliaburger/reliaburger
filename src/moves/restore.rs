//! Restores: cold moves whose data comes from an archive in an object store
//! (#2115, the 0.4.2 plan's work group 2).
//!
//! A restore walks a move's phases. Its target unpacks each volume's archive
//! into the move's private staging, made as the node makes a volume (a
//! Btrfs subvolume with the app's quota, a mounted loop image, or a plain
//! directory), syncs it, and writes the move's receipt; activation then
//! switches the staged copy in by rename, as for any move. So a restore
//! killed at any point leaves either the old volume or the new one at the
//! live path, never a partial one.
//!
//! This module holds what the target needs that a move doesn't: the
//! cluster's archive seal, which Bun registers once it has the master key,
//! and which archive failures are worth another try.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, OnceLock};

use crate::grill::archive::{ArchiveError, ArchiveSeal};

/// The code a target reports when it has no master key to open archives.
pub const NO_MASTER_KEY: &str = "no_master_key";

// A std mutex: every use is a short synchronous read or write, never held
// across an `.await`, as `serving`'s registries are.
fn seals() -> MutexGuard<'static, BTreeMap<String, ArchiveSeal>> {
    static SEALS: OnceLock<Mutex<BTreeMap<String, ArchiveSeal>>> = OnceLock::new();
    // A poisoned lock only means a panic elsewhere while holding it; the
    // map itself is still whole.
    SEALS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Register the seal `node` opens archives with, or forget it with `None`.
/// Keyed by node name, so the nodes of an in-process test cluster each
/// have their own.
pub fn set_archive_seal(node: &str, seal: Option<ArchiveSeal>) {
    match seal {
        Some(seal) => {
            seals().insert(node.to_string(), seal);
        }
        None => {
            seals().remove(node);
        }
    }
}

/// The seal `node` opens archives with, if it has the master key.
pub fn archive_seal(node: &str) -> Option<ArchiveSeal> {
    seals().get(node).cloned()
}

/// Whether a restore that failed with `error` may succeed on another try:
/// the object store didn't answer, or the disk failed for a moment. Every
/// other failure is the archive's own (missing, corrupted, truncated,
/// sealed under another key or by another cluster, for another volume) and
/// ends the restore with its code.
pub fn worth_retrying(error: &ArchiveError) -> bool {
    matches!(
        error,
        ArchiveError::Store(_) | ArchiveError::Io(_) | ArchiveError::DestinationExists { .. }
    )
}

/// `reason`, cut to fit a report the leader takes
/// ([`crate::bun::moves::MAX_REFUSAL_BYTES`]), on a character boundary.
pub fn clipped(reason: &str) -> String {
    const ELLIPSIS: &str = "...";
    let limit = crate::bun::moves::MAX_REFUSAL_BYTES;
    if reason.len() <= limit {
        return reason.to_string();
    }
    let mut end = limit - ELLIPSIS.len();
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ELLIPSIS}", &reason[..end])
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_long_reason_is_clipped_to_what_the_leader_takes() {
        let long = "é".repeat(600);
        let clipped = super::clipped(&long);
        assert!(clipped.len() <= crate::bun::moves::MAX_REFUSAL_BYTES);
        assert!(clipped.ends_with("..."));
        assert_eq!(super::clipped("short"), "short");
    }

    use super::*;

    #[test]
    fn only_a_store_or_disk_failure_is_tried_again() {
        assert!(worth_retrying(&ArchiveError::Store("timeout".into())));
        assert!(worth_retrying(&ArchiveError::Io("EIO".into())));
        assert!(!worth_retrying(&ArchiveError::WrongKey {
            archive: "a".into()
        }));
        assert!(!worth_retrying(&ArchiveError::Corrupted {
            archive: "a".into(),
            reason: "digest".into()
        }));
        assert!(!worth_retrying(&ArchiveError::ArchiveMissing {
            archive: "a".into()
        }));
    }

    #[test]
    fn each_node_has_its_own_seal() {
        let seal = ArchiveSeal {
            master_key: [1; 32],
            cluster: "sha256:aa".into(),
        };
        set_archive_seal("restore-test-a", Some(seal));
        assert!(archive_seal("restore-test-a").is_some());
        assert!(archive_seal("restore-test-b").is_none());
        set_archive_seal("restore-test-a", None);
        assert!(archive_seal("restore-test-a").is_none());
    }
}
