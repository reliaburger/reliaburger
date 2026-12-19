//! Who owns each of the eBPF pin directories under `/sys/fs/bpf` (#3033).
//!
//! A runc Bun keeps its Onion maps and cgroup hooks pinned in
//! `/sys/fs/bpf/reliaburger-<hash>`, named by a one-way hash of its data
//! directory, and keeps them there when it stops, so its workloads stay
//! isolated until the next Bun adopts them. The hash alone can't say whose
//! pins they are. So each owner also keeps a record in
//! `/run/reliaburger/kernel-owners/<pin directory name>` naming its state
//! directory, and holds an exclusive lock on that record while it runs. The
//! record lives on a tmpfs, so a reboot clears it along with the pins.
//!
//! With the record, a pin directory is one of:
//!
//! - **live**: a running Bun holds the record's lock;
//! - **stopped**: nobody holds it, and the data directory it names still
//!   says it owns these pins. They're kept on purpose: leave them;
//! - **orphaned**: nobody holds it, and the data directory is gone or no
//!   longer claims these pins. No Bun can ever adopt them again;
//! - **unrecorded**: there's no readable record, so they can't be told from
//!   a live Bun's. They're only reported.
//!
//! `bun cleanup --orphans` removes only orphaned ones. Everything here is
//! ordinary file work, so it is tested on any Unix with temporary
//! directories standing in for bpffs and `/run`.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::file_lock::{FileLock, FileLockError};

/// Where owner records live on a real host: a tmpfs, cleared on reboot.
pub const RECORD_DIRECTORY: &str = "/run/reliaburger/kernel-owners";

/// Where the kernel's BPF filesystem is mounted.
pub const BPFFS_ROOT: &str = "/sys/fs/bpf";

/// The name every Bun's pin directory starts with.
pub const PIN_PREFIX: &str = "reliaburger-";

/// The format of a record. Before 1.0 a change bumps this and nothing reads
/// the old one: an unreadable record is reported, never acted on.
const RECORD_VERSION: u32 = 1;

/// Records and manifests are a few hundred bytes; refuse anything larger.
const MAX_FILE_BYTES: u64 = 16384;

/// The pin directory a Bun uses for a data directory, which must already be
/// canonical (`std::fs::canonicalize`), as Bun's own start-up makes it.
pub fn pin_directory_for(canonical_data_directory: &Path) -> PathBuf {
    let identity = Sha256::digest(canonical_data_directory.as_os_str().as_encoded_bytes());
    Path::new(BPFFS_ROOT).join(format!("{PIN_PREFIX}{}", hex::encode(identity)))
}

/// What an owner record holds.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    pin_directory: PathBuf,
    state_directory: PathBuf,
}

/// A held owner record. Dropping it releases the lock and keeps the file,
/// so a stopped owner's pins stay recorded; [`OwnerRecord::remove`] deletes
/// it, once the pins are gone.
#[derive(Debug)]
pub struct OwnerRecord {
    lock: FileLock,
    path: PathBuf,
}

impl OwnerRecord {
    /// Delete the record while still holding it, then release it.
    pub fn remove(self) -> io::Result<()> {
        self.lock.remove(&self.path)
    }
}

/// The record file for a pin directory: one per pin directory name, which
/// is unique within bpffs.
fn record_path(records: &Path, pin_directory: &Path) -> io::Result<PathBuf> {
    let name = pin_directory
        .file_name()
        .ok_or_else(|| io::Error::other("kernel pin directory has no name"))?;
    Ok(records.join(name))
}

fn busy(error: FileLockError) -> io::Error {
    match error {
        FileLockError::Busy => io::Error::new(
            io::ErrorKind::WouldBlock,
            "another process holds this kernel owner record",
        ),
        FileLockError::Io(error) => error,
    }
}

/// Take and write the record for `pin_directory`, owned by
/// `state_directory`. Fails if another process holds it: a running Bun, or
/// a `bun cleanup` deciding about these pins.
///
/// The caller holds the returned record for as long as it owns the pins.
/// A failure must stop the caller from pinning anything, or pins appear
/// that nothing can attribute.
pub fn claim_record(
    records: &Path,
    pin_directory: &Path,
    state_directory: &Path,
) -> io::Result<OwnerRecord> {
    if let Some(parent) = records.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(records) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let path = record_path(records, pin_directory)?;
    let bytes = serde_json::to_vec(&Record {
        version: RECORD_VERSION,
        pin_directory: pin_directory.to_owned(),
        state_directory: state_directory.to_owned(),
    })?;
    // A cleanup may delete the file between our open and our lock; then we
    // hold a lock nobody else can find, so open it again.
    for _ in 0..3 {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(&path)?;
        let lock = FileLock::try_lock(file).map_err(busy)?;
        if !lock.still_names(&path)? {
            continue;
        }
        // Readers lock before they read, so writing in place is never seen
        // half done, and keeps the inode the lock is on.
        lock.file().set_len(0)?;
        lock.file().write_all_at(&bytes, 0)?;
        lock.file().sync_all()?;
        return Ok(OwnerRecord { lock, path });
    }
    Err(io::Error::other(
        "kernel owner record kept being replaced while it was claimed",
    ))
}

/// Who owns a pin directory, as [`classify`] finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinOwner {
    /// A running Bun holds the record.
    Live,
    /// Its Bun is stopped and its data directory still claims these pins.
    /// They're kept so the next Bun adopts them with no gap.
    Stopped {
        /// The owner's data directory.
        data_directory: PathBuf,
    },
    /// No Bun can adopt these pins again.
    Orphaned {
        /// The data directory that owned them.
        data_directory: PathBuf,
        /// What shows they're orphaned.
        reason: OrphanReason,
    },
    /// No readable record: they can't be told from a live Bun's.
    Unrecorded,
}

/// Why a pin directory counts as orphaned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrphanReason {
    /// The owner's kernel-policy directory is gone.
    DataDirectoryGone,
    /// The kernel-policy directory is there, its `owner.json` isn't.
    ManifestMissing,
    /// The owner's `owner.json` names another pin directory.
    ManifestNamesAnotherPinDirectory,
}

impl std::fmt::Display for PinOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PinOwner::Live => f.write_str("live: a running Bun owns these pins"),
            PinOwner::Stopped { data_directory } => write!(
                f,
                "stopped: kept for the Bun whose data is in {}; `bun retire` there removes them",
                data_directory.display()
            ),
            PinOwner::Orphaned {
                data_directory,
                reason,
            } => {
                let why = match reason {
                    OrphanReason::DataDirectoryGone => "its data directory is gone",
                    OrphanReason::ManifestMissing => "its ownership manifest is gone",
                    OrphanReason::ManifestNamesAnotherPinDirectory => {
                        "its data directory now owns other pins"
                    }
                };
                write!(f, "orphaned: {why} ({})", data_directory.display())
            }
            PinOwner::Unrecorded => {
                f.write_str("unrecorded: no owner record, so these can't be told from a live Bun's")
            }
        }
    }
}

/// Read at most [`MAX_FILE_BYTES`] of a file.
fn read_bounded(mut file: &File) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(io::Error::other("oversized kernel ownership file"));
    }
    Ok(bytes)
}

/// Classify `pin_directory`, keeping the record's lock when it isn't live,
/// so nothing can claim it while the caller acts on the answer.
fn inspect(
    records: &Path,
    pin_directory: &Path,
) -> io::Result<(PinOwner, Option<(FileLock, PathBuf)>)> {
    let path = record_path(records, pin_directory)?;
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((PinOwner::Unrecorded, None));
        }
        Err(error) => return Err(error),
    };
    let lock = match FileLock::try_lock(file) {
        Ok(lock) => lock,
        Err(FileLockError::Busy) => return Ok((PinOwner::Live, None)),
        Err(FileLockError::Io(error)) => return Err(error),
    };
    // Replaced or removed since we opened it: an owner is retiring or
    // claiming right now. Leave it alone.
    if !lock.still_names(&path)? {
        return Ok((PinOwner::Live, None));
    }
    let record: Record = match read_bounded(lock.file())
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    {
        Some(record) => record,
        None => return Ok((PinOwner::Unrecorded, None)),
    };
    if record.version != RECORD_VERSION || record.pin_directory != pin_directory {
        return Ok((PinOwner::Unrecorded, None));
    }
    let data_directory = record
        .state_directory
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| record.state_directory.clone());
    let orphaned = |reason| PinOwner::Orphaned {
        data_directory: data_directory.clone(),
        reason,
    };
    let owner = match std::fs::symlink_metadata(&record.state_directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            orphaned(OrphanReason::DataDirectoryGone)
        }
        Err(error) => return Err(error),
        Ok(_) => match File::open(record.state_directory.join("owner.json")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                orphaned(OrphanReason::ManifestMissing)
            }
            Err(error) => return Err(error),
            Ok(manifest) => {
                let named = read_bounded(&manifest)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                    .and_then(|value| {
                        value
                            .get("pin_directory")
                            .and_then(|path| path.as_str().map(PathBuf::from))
                    });
                match named {
                    Some(named) if named != pin_directory => {
                        orphaned(OrphanReason::ManifestNamesAnotherPinDirectory)
                    }
                    // An unreadable manifest is left alone: only a manifest
                    // we can read proves the pins are someone else's.
                    _ => PinOwner::Stopped { data_directory },
                }
            }
        },
    };
    Ok((owner, Some((lock, path))))
}

/// Who owns `pin_directory`, by its record in `records`.
pub fn classify(records: &Path, pin_directory: &Path) -> io::Result<PinOwner> {
    inspect(records, pin_directory).map(|(owner, _)| owner)
}

/// Every pin directory under `bpffs_root` whose name starts with `prefix`,
/// in name order.
pub fn list_pin_directories(bpffs_root: &Path, prefix: &str) -> io::Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(bpffs_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut directories = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() && entry.file_name().to_string_lossy().starts_with(prefix) {
            directories.push(entry.path());
        }
    }
    directories.sort();
    Ok(directories)
}

/// Every pin directory under `bpffs_root` starting with `prefix`, and who
/// owns it.
pub fn survey(
    bpffs_root: &Path,
    prefix: &str,
    records: &Path,
) -> io::Result<Vec<(PathBuf, PinOwner)>> {
    list_pin_directories(bpffs_root, prefix)?
        .into_iter()
        .map(|directory| classify(records, &directory).map(|owner| (directory, owner)))
        .collect()
}

/// Remove `pin_directory` and its record if, checked again under the
/// record's lock, it is orphaned. Returns what it found; anything but
/// [`PinOwner::Orphaned`] means nothing was touched.
///
/// Removing a link's last pin detaches the hook from its cgroup, and
/// removing a map's last pin frees it once no program uses it.
pub fn remove_orphan(records: &Path, pin_directory: &Path) -> io::Result<PinOwner> {
    let (owner, held) = inspect(records, pin_directory)?;
    let (PinOwner::Orphaned { .. }, Some((lock, path))) = (&owner, held) else {
        return Ok(owner);
    };
    remove_pins(pin_directory)?;
    lock.remove(&path)?;
    Ok(owner)
}

/// Unpin every entry of a pin directory, then remove it. Pins are files on
/// bpffs; a directory inside isn't ours, so it stops the removal.
pub fn remove_pins(pin_directory: &Path) -> io::Result<()> {
    let entries = match std::fs::read_dir(pin_directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            return Err(io::Error::other(format!(
                "unexpected directory {} among kernel pins",
                entry.path().display()
            )));
        }
        match std::fs::remove_file(entry.path()) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    match std::fs::remove_dir(pin_directory) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests;
