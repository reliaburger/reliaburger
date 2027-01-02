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
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use crate::grill::archive::{ArchiveError, ArchiveSeal};

/// The code a target reports when it has no master key to open archives.
pub const NO_MASTER_KEY: &str = "no_master_key";

/// The code a target reports for a restore source it won't open: a URL
/// with credentials in it, or one too long (#3265 review).
pub const INVALID_SOURCE: &str = "invalid_source";

/// The long name of the flag by which an operator states that a restore's
/// home node is powered off: `relish snapshot restore --node-is-off NODE`.
/// Gossip can't tell a dead node from a cut-off one that still runs the
/// app, so a restore that skips the home's fence needs this statement
/// (#3265 review). Kept in one place so it can be renamed in one place.
pub const NODE_IS_OFF: &str = "node-is-off";

/// The flag as an operator types it.
pub fn node_is_off_flag() -> String {
    format!("--{NODE_IS_OFF}")
}

/// The longest `from` URL, manifest key or volume path a restore takes.
pub const MAX_SOURCE_BYTES: usize = 1024;

/// The most archives one restore takes: one per volume.
pub const MAX_ARCHIVES: usize = 32;

/// Check a restore's source before it goes into the council, which any
/// unscoped token may read (`GET /v1/moves`): a `file://`, `s3://` or `gs://` URL
/// with no user, password, query or fragment, so no credential or
/// presigned URL is ever stored, and bounded lengths and count. The target
/// checks the same before it opens anything.
pub fn check_source(source: &crate::moves::RestoreSource) -> Result<(), String> {
    if source.from.len() > MAX_SOURCE_BYTES {
        return Err(format!(
            "the store URL is longer than {MAX_SOURCE_BYTES} bytes"
        ));
    }
    let url = url::Url::parse(&source.from)
        .map_err(|error| format!("{:?} isn't a URL: {error}", source.from))?;
    if !matches!(url.scheme(), "file" | "s3" | "gs") {
        return Err(format!(
            "the store must be file://, s3:// or gs://, not {}://",
            url.scheme()
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(
            "the store URL carries a user or password; give the nodes credentials in their \
             environment instead, as the snapshot schedule takes them"
                .to_string(),
        );
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(
            "the store URL has a query or fragment (a presigned URL?); name the bucket and \
             prefix only"
                .to_string(),
        );
    }
    if source.archives.is_empty() || source.archives.len() > MAX_ARCHIVES {
        return Err(format!(
            "a restore takes 1 to {MAX_ARCHIVES} archives, not {}",
            source.archives.len()
        ));
    }
    for archive in &source.archives {
        if archive.manifest.len() > MAX_SOURCE_BYTES || archive.volume.len() > MAX_SOURCE_BYTES {
            return Err(format!(
                "a manifest key or volume path is longer than {MAX_SOURCE_BYTES} bytes"
            ));
        }
        if archive.manifest.is_empty() || archive.manifest.chars().any(char::is_control) {
            return Err("a manifest key is empty or holds control characters".to_string());
        }
    }
    if let Some(node) = &source.home_off
        && (node.is_empty() || node.len() > MAX_SOURCE_BYTES)
    {
        return Err("the node named as powered off is empty or too long".to_string());
    }
    Ok(())
}

/// Whether `code` is one a restore's target may report: the archive
/// reader's, or this module's own.
pub fn known_code(code: &str) -> bool {
    ArchiveError::CODES.contains(&code) || code == NO_MASTER_KEY || code == INVALID_SOURCE
}

/// What an operator can do about a restore that failed with `code`, if
/// there's more to say than the reason.
pub fn hint(code: &str) -> Option<&'static str> {
    match code {
        "manifest_mismatch" | "corrupted" | "truncated" | "archive_missing" => Some(
            "name another (older) archive with --archive; `relish snapshot list --from` lists them",
        ),
        _ => None,
    }
}

// A std mutex: every use is a short synchronous read or write, never held
// across an `.await`, as `serving`'s registries are.
fn seals() -> MutexGuard<'static, BTreeMap<String, Arc<ArchiveSeal>>> {
    static SEALS: OnceLock<Mutex<BTreeMap<String, Arc<ArchiveSeal>>>> = OnceLock::new();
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
pub fn set_archive_seal(node: &str, seal: Option<Arc<ArchiveSeal>>) {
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
pub fn archive_seal(node: &str) -> Option<Arc<ArchiveSeal>> {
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
        let seal = Arc::new(ArchiveSeal::new([1; 32], "sha256:aa".into()));
        set_archive_seal("restore-test-a", Some(seal));
        assert!(archive_seal("restore-test-a").is_some());
        assert!(archive_seal("restore-test-b").is_none());
        set_archive_seal("restore-test-a", None);
        assert!(archive_seal("restore-test-a").is_none());
    }
}
