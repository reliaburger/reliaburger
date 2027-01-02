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
//! - **orphaned**: nobody holds it, and the data directory is provably gone
//!   or no longer claims these pins. No Bun can ever adopt them again;
//! - **unverifiable**: the data directory can't be seen, but nothing proves
//!   it was deleted: its filesystem may just be unmounted. Kept;
//! - **unrecorded**: there's no trustworthy record, so they can't be told
//!   from a live Bun's. They're only reported.
//!
//! `bun cleanup --orphans` removes only orphaned ones. Everything here is
//! ordinary file work, so it is tested on any Unix with temporary
//! directories standing in for bpffs and `/run`.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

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
const RECORD_VERSION: u32 = 3;

/// What the pinned maps hold, as each ownership manifest records it. 4 names
/// namespaces and sources with a [`crate::onion::identity::KernelIdentity`],
/// where 3 had 32-bit numbers.
pub const MAPS_VERSION: u32 = 4;

/// Records and manifests are a few hundred bytes; refuse anything larger.
const MAX_FILE_BYTES: u64 = 16384;

/// How long a claim waits for a record someone else holds. A cleanup holds
/// one only to classify it, or to unpin about fourteen files, so a Bun that
/// starts during a cleanup waits instead of failing its start.
const CLAIM_PATIENCE: Duration = Duration::from_secs(5);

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
    /// The filesystem device of the data directory's parent, the data
    /// directory and the state directory, when the claim was made. A missing
    /// directory counts as deleted only if what's left of the path is still
    /// on the device it was on, and nothing missing was a mount point.
    devices: [u64; 3],
    /// The same three paths' mount IDs, where the kernel reports them
    /// (`statx`, Linux 5.8+). A bind mount from the same filesystem has its
    /// source's device but a mount of its own, so only this tells that it
    /// was a mount point (#3055).
    mounts: Option<[u64; 3]>,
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

    /// Where the record is.
    pub fn path(&self) -> &Path {
        &self.path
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

fn euid() -> u32 {
    nix::unistd::geteuid().as_raw()
}

/// The record directory must be a real directory only we can write, as the
/// ownership state directory must: anyone else who could write a record
/// could make cleanup unpin a stopped node.
fn check_records_directory(records: &Path) -> io::Result<()> {
    let metadata = std::fs::symlink_metadata(records)?;
    if !metadata.is_dir() || metadata.uid() != euid() || metadata.mode() & 0o777 != 0o700 {
        return Err(io::Error::other(format!(
            "{} must be a directory owned by this user with mode 0700",
            records.display()
        )));
    }
    Ok(())
}

/// A record is a regular file only we own and can write, with one name: a
/// hard link would let a claim truncate some other file.
fn check_record_file(file: &File, path: &Path) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != euid()
        || metadata.mode() & 0o777 != 0o600
        || metadata.nlink() != 1
    {
        return Err(io::Error::other(format!(
            "kernel owner record {} must be a private regular file with one link; \
             remove it if no Bun is running",
            path.display()
        )));
    }
    Ok(())
}

/// Open a small file without following a symlink or blocking on a FIFO,
/// and refuse anything but a regular file.
fn open_regular(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    Ok(file)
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

/// The ownership manifest in a state directory, as JSON.
fn read_manifest(state_directory: &Path) -> io::Result<serde_json::Value> {
    let file = open_regular(&state_directory.join("owner.json"))?;
    serde_json::from_slice(&read_bounded(&file)?).map_err(io::Error::other)
}

/// Refuse to start over firewall rules this Bun can't take over: another
/// release's, or ones whose data directory was emptied without a reboot.
///
/// It only reads, so the caller can ask before it changes anything. Nothing
/// else notices the second case in time: claiming the pins creates the state
/// directory, and a start after the reboot would find that directory without
/// a manifest and refuse for good.
pub fn refuse_foreign_rules(state_directory: &Path, pin_directory: &Path) -> io::Result<()> {
    match read_manifest(state_directory) {
        Ok(manifest) => match manifest.get("version").and_then(|version| version.as_u64()) {
            Some(version) if version != u64::from(MAPS_VERSION) => Err(io::Error::other(format!(
                "another release of Bun left its firewall rules here (format {version}, \
                     this one uses {MAPS_VERSION}), and this one can't take them over: reboot \
                     this machine and set it up in a new cluster"
            ))),
            // The claim checks the rest of the manifest.
            _ => Ok(()),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let pinned = match std::fs::read_dir(pin_directory) {
                Ok(mut entries) => entries.next().transpose()?.is_some(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                Err(error) => return Err(error),
            };
            if pinned {
                return Err(io::Error::other(format!(
                    "an earlier Bun left its firewall rules in the kernel ({}), and its data \
                     directory is gone: reboot this machine to clear them, then start Bun again",
                    pin_directory.display()
                )));
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// The cgroup a state directory's manifest says its hooks are attached to,
/// for retiring without the node's config.
pub fn recorded_cgroup(state_directory: &Path) -> io::Result<PathBuf> {
    read_manifest(state_directory)?
        .get("cgroup_path")
        .and_then(|path| path.as_str().map(PathBuf::from))
        .ok_or_else(|| io::Error::other("ownership manifest names no cgroup"))
}

/// Whether a state directory's manifest says retirement finished, so its
/// pins are gone and its empty pin directory can go too.
pub fn retirement_finished(state_directory: &Path) -> bool {
    read_manifest(state_directory)
        .ok()
        .and_then(|manifest| {
            manifest
                .get("phase")
                .and_then(|phase| phase.as_str().map(str::to_owned))
        })
        .is_some_and(|phase| phase == "Retired")
}

/// Whether a running Bun holds the state directory's ownership lock.
pub fn owner_lock_held(state_directory: &Path) -> io::Result<bool> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(state_directory.join("owner.lock"))
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    match FileLock::try_lock(file) {
        Ok(_released_on_drop) => Ok(false),
        Err(FileLockError::Busy) => Ok(true),
        Err(FileLockError::Io(error)) => Err(error),
    }
}

/// A state directory's grandparent, parent and itself.
fn lineage(state_directory: &Path) -> io::Result<[&Path; 3]> {
    let data = state_directory
        .parent()
        .ok_or_else(|| io::Error::other("state directory has no data directory"))?;
    let anchor = data
        .parent()
        .ok_or_else(|| io::Error::other("data directory has no parent"))?;
    Ok([anchor, data, state_directory])
}

/// The devices of a state directory's grandparent, parent and itself.
fn devices_of(state_directory: &Path) -> io::Result<[u64; 3]> {
    let [anchor, data, state] = lineage(state_directory)?;
    Ok([
        std::fs::metadata(anchor)?.dev(),
        std::fs::metadata(data)?.dev(),
        std::fs::metadata(state)?.dev(),
    ])
}

/// Their mount IDs, if the kernel reports every one.
fn mounts_of(state_directory: &Path) -> io::Result<Option<[u64; 3]>> {
    let [anchor, data, state] = lineage(state_directory)?;
    Ok(match (mount_id(anchor), mount_id(data), mount_id(state)) {
        (Some(anchor), Some(data), Some(state)) => Some([anchor, data, state]),
        _ => None,
    })
}

/// The ID of the mount `path` is on, from `statx`. `None` where the kernel
/// can't say (before Linux 5.8) or off Linux.
#[cfg(target_os = "linux")]
pub fn mount_id(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // Ask for the 64-bit unique ID (Linux 6.8+), which is never reused, and
    // the older one; a kernel answers with one and says which.
    let wanted = nix::libc::STATX_MNT_ID | nix::libc::STATX_MNT_ID_UNIQUE;
    let mut answer = std::mem::MaybeUninit::<nix::libc::statx>::zeroed();
    // SAFETY: `path` is a NUL-terminated C string that outlives the call, and
    // `answer` points to writable memory the size of `struct statx`, which
    // the kernel fills on success; we read it only after a zero return.
    let result = unsafe {
        nix::libc::statx(
            nix::libc::AT_FDCWD,
            path.as_ptr(),
            0,
            wanted,
            answer.as_mut_ptr(),
        )
    };
    if result != 0 {
        return None;
    }
    // SAFETY: statx returned 0, so the kernel wrote the struct, and it was
    // zero-initialised before that anyway.
    let answer = unsafe { answer.assume_init() };
    (answer.stx_mask & wanted != 0).then_some(answer.stx_mnt_id)
}

/// Off Linux there are no mount IDs to compare.
#[cfg(not(target_os = "linux"))]
pub fn mount_id(_path: &Path) -> Option<u64> {
    None
}

/// Take and write the record for `pin_directory`, owned by
/// `state_directory`, which must exist. Waits a few seconds for another
/// holder (a `bun cleanup` deciding about these pins), then fails: a
/// running Bun holds it.
///
/// The caller holds the returned record for as long as it owns the pins.
/// A failure must stop the caller from pinning anything, or pins appear
/// that nothing can attribute.
pub fn claim_record(
    records: &Path,
    pin_directory: &Path,
    state_directory: &Path,
) -> io::Result<OwnerRecord> {
    claim_record_within(records, pin_directory, state_directory, CLAIM_PATIENCE)
}

fn claim_record_within(
    records: &Path,
    pin_directory: &Path,
    state_directory: &Path,
    patience: Duration,
) -> io::Result<OwnerRecord> {
    if let Some(parent) = records.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(records) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    check_records_directory(records)?;
    let path = record_path(records, pin_directory)?;
    let bytes = serde_json::to_vec(&Record {
        version: RECORD_VERSION,
        pin_directory: pin_directory.to_owned(),
        state_directory: state_directory.to_owned(),
        devices: devices_of(state_directory)?,
        mounts: mounts_of(state_directory)?,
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
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(&path)?;
        check_record_file(&file, &path)?;
        let lock = FileLock::lock_within(file, patience).map_err(|error| match error {
            FileLockError::Busy => io::Error::new(
                io::ErrorKind::WouldBlock,
                format!(
                    "another process holds the kernel owner record {}",
                    path.display()
                ),
            ),
            FileLockError::Io(error) => error,
        })?;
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
    /// The data directory isn't visible where it was, but that doesn't
    /// prove it was deleted: its filesystem may be unmounted, or this
    /// process may not see the mount. Kept.
    Unverifiable {
        /// The owner's data directory.
        data_directory: PathBuf,
    },
    /// No trustworthy record: they can't be told from a live Bun's.
    Unrecorded,
    /// Classifying failed; kept, and the error said.
    Unreadable {
        /// What went wrong.
        error: String,
    },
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
            PinOwner::Unverifiable { data_directory } => write!(
                f,
                "unverifiable: {} can't be seen on the filesystem it was on, which may just be unmounted; kept",
                data_directory.display()
            ),
            PinOwner::Unrecorded => {
                f.write_str("unrecorded: no owner record, so these can't be told from a live Bun's")
            }
            PinOwner::Unreadable { error } => write!(f, "unknown, kept: {error}"),
        }
    }
}

/// Whether a missing state directory was deleted, rather than hidden.
///
/// `deepest` is the last of (data directory's parent, data directory) that
/// still exists, and `device` its device now. The rest of the path was
/// deleted only if that part is on the device it was on, and nothing below
/// it was a mount point when the claim was made (each had its parent's
/// device). Otherwise an unmount would look like a deletion.
fn provably_deleted(recorded: [u64; 3], deepest: usize, device: u64) -> bool {
    device == recorded[deepest]
        && (deepest + 1..3).all(|index| recorded[index] == recorded[index - 1])
}

/// Whether a missing state directory was deleted, by devices and, where
/// they were recorded, mount IDs. Recorded mount IDs that can't be read now
/// prove nothing.
fn deletion_proven(record: &Record, deepest: usize, device: u64, mount: Option<u64>) -> bool {
    provably_deleted(record.devices, deepest, device)
        && match (record.mounts, mount) {
            (Some(recorded), Some(mount)) => provably_deleted(recorded, deepest, mount),
            (Some(_), None) => false,
            (None, _) => true,
        }
}

/// Classify a record whose state directory is missing.
fn missing_state(record: &Record, data_directory: &Path) -> io::Result<PinOwner> {
    let anchor = data_directory.parent().unwrap_or(data_directory);
    let mut deepest = None;
    for (index, path) in [anchor, data_directory].into_iter().enumerate() {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() => {
                deepest = Some((index, metadata.dev(), mount_id(path)));
            }
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error),
        }
    }
    Ok(match deepest {
        Some((index, device, mount)) if deletion_proven(record, index, device, mount) => {
            PinOwner::Orphaned {
                data_directory: data_directory.to_owned(),
                reason: OrphanReason::DataDirectoryGone,
            }
        }
        _ => PinOwner::Unverifiable {
            data_directory: data_directory.to_owned(),
        },
    })
}

/// Classify `pin_directory`, keeping the record's lock when it isn't live,
/// so nothing can claim it while the caller acts on the answer.
fn inspect(
    records: &Path,
    pin_directory: &Path,
) -> io::Result<(PinOwner, Option<(FileLock, PathBuf)>)> {
    if check_records_directory(records).is_err() {
        return Ok((PinOwner::Unrecorded, None));
    }
    let path = record_path(records, pin_directory)?;
    // A symlink, a FIFO or a file someone else could have written is no
    // record of ours.
    let Ok(file) = open_regular(&path) else {
        return Ok((PinOwner::Unrecorded, None));
    };
    if check_record_file(&file, &path).is_err() {
        return Ok((PinOwner::Unrecorded, None));
    }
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
    let owner = match std::fs::symlink_metadata(&record.state_directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            missing_state(&record, &data_directory)?
        }
        Err(error) => return Err(error),
        Ok(metadata) if !metadata.is_dir() => {
            return Err(io::Error::other(format!(
                "{} is not a directory",
                record.state_directory.display()
            )));
        }
        // Another filesystem now sits where the state directory was.
        Ok(metadata) if metadata.dev() != record.devices[2] => {
            PinOwner::Unverifiable { data_directory }
        }
        Ok(_) => match read_manifest(&record.state_directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => PinOwner::Orphaned {
                data_directory,
                reason: OrphanReason::ManifestMissing,
            },
            Err(error) => return Err(error),
            Ok(manifest) => match manifest.get("pin_directory").and_then(|path| path.as_str()) {
                Some(named) if Path::new(named) != pin_directory => PinOwner::Orphaned {
                    data_directory,
                    reason: OrphanReason::ManifestNamesAnotherPinDirectory,
                },
                // Only a manifest naming other pins proves these are no
                // longer its own.
                _ => PinOwner::Stopped { data_directory },
            },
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

/// Who owns each of `directories`. One that can't be classified is
/// [`PinOwner::Unreadable`]: one bad record mustn't hide the others.
pub fn survey_directories(records: &Path, directories: Vec<PathBuf>) -> Vec<(PathBuf, PinOwner)> {
    directories
        .into_iter()
        .map(|directory| {
            let owner =
                classify(records, &directory).unwrap_or_else(|error| PinOwner::Unreadable {
                    error: error.to_string(),
                });
            (directory, owner)
        })
        .collect()
}

/// Every pin directory under `bpffs_root` starting with `prefix`, and who
/// owns it.
pub fn survey(
    bpffs_root: &Path,
    prefix: &str,
    records: &Path,
) -> io::Result<Vec<(PathBuf, PinOwner)>> {
    Ok(survey_directories(
        records,
        list_pin_directories(bpffs_root, prefix)?,
    ))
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
/// bpffs; a directory inside isn't ours, so it stops the removal, and so
/// does a pin directory that is a symlink.
pub fn remove_pins(pin_directory: &Path) -> io::Result<()> {
    // A symlink here would make `read_dir` unlink the files it points at.
    match std::fs::symlink_metadata(pin_directory) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(io::Error::other(format!(
                "{} is not a directory",
                pin_directory.display()
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    let entries = std::fs::read_dir(pin_directory)?;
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
