//! Carrying a plain-directory volume from the source to the target (#657,
//! step 2).
//!
//! The source has stopped the replica and fenced it, so its copy of the
//! volume is the frozen cut. It describes that copy in a [`VolumeManifest`]:
//! every directory, file and symlink, with its mode, owner, size and
//! SHA-256, and which files are hard links of each other. The manifest names
//! the move and its epoch, and its own digest covers every entry.
//!
//! The target refuses a manifest before it writes anything if any path
//! could leave the staging directory: an absolute path, a `..`, or a path
//! through a symlink; it also refuses a symlink whose target, read on its
//! own, leaves the volume (a chain of links can still point outside it, but
//! the importer never follows a link, and inside the container a link
//! resolves in the container's root)
//! ([`VolumeManifest::validate`]). It then imports into a private staging
//! directory beside the volume ([`import`]), fetching each file in chunks,
//! checking every file's digest (never size and mtime alone), syncing every
//! file and directory, and only then writing a durable receipt. Without a
//! receipt the staging is nothing, and the source's copy stays the
//! authority. With one, the target reports the state ready, and the leader
//! may commit activation.
//!
//! After activation the target makes the staged copy the live volume
//! ([`switch`]): an earlier copy at the live path moves aside, labelled with
//! the move, and the staging takes its name. Every step is a rename, and
//! [`switch`] can run again after a crash at any point and finish the job.
//! The source never deletes its copy straight away: it renames it to a
//! tombstone labelled with the move and its epoch ([`tombstone`]), kept until
//! retention lets it go.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::types::MoveId;

/// The manifest's format.
pub const MANIFEST_SCHEMA: u32 = 1;

/// How many bytes a target asks for at a time.
pub const CHUNK_BYTES: u64 = 1 << 20;

/// The most entries one volume's manifest may hold.
pub const MAX_ENTRIES: usize = 1_000_000;

/// What a manifest entry is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum EntryKind {
    /// A directory.
    Dir,
    /// A regular file.
    File {
        /// Its length.
        size: u64,
        /// The SHA-256 of its contents, hex.
        sha256: String,
        /// The path of an earlier file entry this one is a hard link of.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link_of: Option<String>,
        /// The bytes it takes on disk (its allocated blocks): less than its
        /// length when it has holes, which the import keeps.
        #[serde(default)]
        allocated: u64,
    },
    /// A symbolic link.
    Symlink {
        /// What it points at, relative to its own directory.
        target: String,
    },
}

/// One entry of a volume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Its path inside the volume, `/`-separated, never empty.
    pub path: String,
    /// What it is.
    #[serde(flatten)]
    pub kind: EntryKind,
    /// Its permission bits (and setuid, setgid and sticky).
    pub mode: u32,
    /// Its owner.
    pub uid: u32,
    /// Its group.
    pub gid: u32,
}

/// A volume's frozen cut, as the source describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeManifest {
    /// The format.
    pub schema: u32,
    /// The move it belongs to.
    pub move_id: MoveId,
    /// The move's epoch: the cut belongs to the source's execution at it.
    pub epoch: u64,
    /// The volume's mount path in the app's spec.
    pub volume: String,
    /// The volume root's own mode and owner.
    pub root: RootMeta,
    /// Every entry, parents before children.
    pub entries: Vec<Entry>,
    /// The volume's size limit, from its provisioning record (loop-ext4 or
    /// a Btrfs quota); `None` for an unsized volume (#657 step 3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// The container user the source's record says the volume was last
    /// handed to; `None` for one never handed over (#3329). The target's
    /// record takes it at the switch, so the first start keeps the files'
    /// owners instead of handing the whole tree to the container user. It
    /// comes from the record, not the root's owner: an entrypoint may give
    /// the root to a service user (Postgres's 999).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<crate::grill::volume::VolumeOwner>,
    /// The SHA-256 of the move, the epoch, the volume, its size, its owner
    /// and every entry.
    pub digest: String,
}

/// The volume root's mode and owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootMeta {
    /// Its permission bits.
    pub mode: u32,
    /// Its owner.
    pub uid: u32,
    /// Its group.
    pub gid: u32,
}

/// Why a manifest or an import was refused.
#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    /// A path that could leave the volume.
    #[error("manifest entry {0:?} leaves the volume or isn't a plain relative path")]
    UnsafePath(String),
    /// A symlink pointing outside the volume.
    #[error("symlink {path:?} points outside the volume ({target:?})")]
    EscapingLink {
        /// The link.
        path: String,
        /// Where it points.
        target: String,
    },
    /// An entry whose parent isn't a directory listed before it.
    #[error("manifest entry {0:?} has no directory before it to live in")]
    Orphan(String),
    /// Two entries with one path.
    #[error("manifest lists {0:?} twice")]
    Duplicate(String),
    /// A hard link to something that isn't an earlier file.
    #[error("hard link {path:?} names {of:?}, which isn't an earlier file")]
    BadLink {
        /// The link.
        path: String,
        /// What it names.
        of: String,
    },
    /// Too many entries.
    #[error("manifest lists {0} entries, more than {MAX_ENTRIES}")]
    TooLarge(usize),
    /// The digest doesn't match the entries.
    #[error("manifest digest doesn't match its entries")]
    Digest,
    /// The manifest is for another move.
    #[error(
        "manifest is for move {found} at epoch {found_epoch}, not {expected} at {expected_epoch}"
    )]
    WrongMove {
        /// The move it names.
        found: MoveId,
        /// Its epoch.
        found_epoch: u64,
        /// The move expected.
        expected: MoveId,
        /// Its epoch.
        expected_epoch: u64,
    },
    /// A file's contents don't match the manifest.
    #[error("file {path:?} arrived with digest {got}, not {want}")]
    FileDigest {
        /// The file.
        path: String,
        /// The manifest's digest.
        want: String,
        /// What arrived.
        got: String,
    },
    /// A file arrived longer or shorter than the manifest says.
    #[error("file {path:?} arrived with {got} bytes, not {want}")]
    FileSize {
        /// The file.
        path: String,
        /// The manifest's size.
        want: u64,
        /// What arrived.
        got: u64,
    },
    /// The source holds something the manifest can't describe.
    #[error("{0:?} is neither a directory, a file nor a symlink; a volume can't move with it")]
    Unsupported(String),
    /// The hashing was told to stop.
    #[error("hashing stopped: the move no longer carries this volume")]
    Stopped,
    /// I/O.
    #[error("{context}: {error}")]
    Io {
        /// What was being done.
        context: String,
        /// The error, printed in the message (so not also returned as the
        /// source).
        error: io::Error,
    },
}

fn io_error(context: impl Into<String>) -> impl FnOnce(io::Error) -> TransferError {
    let context = context.into();
    move |error| TransferError::Io { context, error }
}

impl VolumeManifest {
    /// The digest of everything but the digest itself.
    pub fn compute_digest(&self) -> String {
        let mut hasher = Sha256::new();
        let unsigned = (
            self.schema,
            self.move_id,
            self.epoch,
            &self.volume,
            self.root,
            &self.entries,
            self.size_bytes,
            self.owner,
        );
        // Plain data: serialising can't fail.
        hasher.update(serde_json::to_vec(&unsigned).unwrap_or_default());
        hex::encode(hasher.finalize())
    }

    /// The manifest for a volume of `size_bytes`, last handed to `owner`,
    /// whose root may be a filesystem's own root (a loop-ext4 volume),
    /// which leaves out that filesystem's `lost+found`: the target's
    /// filesystem has its own. Signs it again. Source side.
    pub fn shaped(
        mut self,
        size_bytes: Option<u64>,
        owner: Option<crate::grill::volume::VolumeOwner>,
        filesystem_root: bool,
    ) -> Self {
        if filesystem_root {
            self.entries.retain(|entry| {
                entry.path != "lost+found" && !entry.path.starts_with("lost+found/")
            });
        }
        self.size_bytes = size_bytes;
        self.owner = owner;
        self.digest = self.compute_digest();
        self
    }

    /// Refuse a manifest that isn't for `move_id` at `epoch`, or that could
    /// write anywhere but inside the volume, before anything is written.
    pub fn validate(&self, move_id: MoveId, epoch: u64) -> Result<(), TransferError> {
        if self.move_id != move_id || self.epoch != epoch {
            return Err(TransferError::WrongMove {
                found: self.move_id,
                found_epoch: self.epoch,
                expected: move_id,
                expected_epoch: epoch,
            });
        }
        if self.digest != self.compute_digest() {
            return Err(TransferError::Digest);
        }
        if self.entries.len() > MAX_ENTRIES {
            return Err(TransferError::TooLarge(self.entries.len()));
        }
        let mut dirs: BTreeSet<&str> = BTreeSet::new();
        let mut files: BTreeSet<&str> = BTreeSet::new();
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        for entry in &self.entries {
            let parts = plain_components(&entry.path)
                .ok_or_else(|| TransferError::UnsafePath(entry.path.clone()))?;
            if !seen.insert(&entry.path) {
                return Err(TransferError::Duplicate(entry.path.clone()));
            }
            // Its parent must be a directory listed before it. Symlinks are
            // never directories here, so no path goes through one.
            if let Some((parent, _)) = entry.path.rsplit_once('/')
                && !dirs.contains(parent)
            {
                return Err(TransferError::Orphan(entry.path.clone()));
            }
            match &entry.kind {
                EntryKind::Dir => {
                    dirs.insert(&entry.path);
                }
                EntryKind::File { link_of, .. } => {
                    if let Some(of) = link_of
                        && !files.contains(of.as_str())
                    {
                        return Err(TransferError::BadLink {
                            path: entry.path.clone(),
                            of: of.clone(),
                        });
                    }
                    files.insert(&entry.path);
                }
                EntryKind::Symlink { target } => {
                    if !link_stays_inside(&parts, target) {
                        return Err(TransferError::EscapingLink {
                            path: entry.path.clone(),
                            target: target.clone(),
                        });
                    }
                }
            }
        }
        Ok(())
    }
}

/// The components of a plain relative path, or `None` if it's empty,
/// absolute, or holds `.`, `..`, an empty component or a NUL.
fn plain_components(path: &str) -> Option<Vec<&str>> {
    if path.is_empty() || path.contains('\0') || path.starts_with('/') {
        return None;
    }
    let parts: Vec<&str> = path.split('/').collect();
    parts
        .iter()
        .all(|part| !part.is_empty() && *part != "." && *part != "..")
        .then_some(parts)
}

/// Whether a symlink at `link` (its components) pointing at `target` stays
/// inside the volume, resolving `..` lexically.
fn link_stays_inside(link: &[&str], target: &str) -> bool {
    if target.is_empty() || target.starts_with('/') || target.contains('\0') {
        return false;
    }
    // The link's own directory.
    let mut depth = link.len().saturating_sub(1) as i64;
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => depth += 1,
        }
    }
    true
}

/// What [`build_manifest_watched`] has just done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hashed {
    /// Described one more entry: a file, a directory or a link.
    Entry,
    /// Read this many more bytes of a file's contents.
    Bytes(u64),
}

/// Describe the volume at `root` as the move's frozen cut. The replica must
/// be stopped: the manifest is only as consistent as the files under it.
/// Blocking I/O.
pub fn build_manifest(
    root: &Path,
    move_id: MoveId,
    epoch: u64,
    volume: &str,
) -> Result<VolumeManifest, TransferError> {
    build_manifest_watched(root, move_id, epoch, volume, &mut |_| true)
}

/// [`build_manifest`], telling `watch` of every entry described and every
/// stretch of bytes read, so a source can say how far its hashing is
/// (#3138). `watch` answers whether to go on: `false` stops the walk with
/// [`TransferError::Stopped`]. Blocking I/O.
pub fn build_manifest_watched(
    root: &Path,
    move_id: MoveId,
    epoch: u64,
    volume: &str,
    watch: &mut dyn FnMut(Hashed) -> bool,
) -> Result<VolumeManifest, TransferError> {
    let meta = fs::symlink_metadata(root).map_err(io_error(format!("read {}", root.display())))?;
    let root_meta = RootMeta {
        mode: meta.mode() & 0o7777,
        uid: meta.uid(),
        gid: meta.gid(),
    };
    let mut entries = Vec::new();
    let mut inodes: BTreeMap<(u64, u64), String> = BTreeMap::new();
    walk(
        root,
        "",
        &mut entries,
        &mut inodes,
        &mut BTreeMap::new(),
        watch,
    )?;
    let mut manifest = VolumeManifest {
        schema: MANIFEST_SCHEMA,
        move_id,
        epoch,
        volume: volume.to_string(),
        root: root_meta,
        entries,
        size_bytes: None,
        owner: None,
        digest: String::new(),
    };
    manifest.digest = manifest.compute_digest();
    Ok(manifest)
}

fn walk(
    dir: &Path,
    prefix: &str,
    entries: &mut Vec<Entry>,
    inodes: &mut BTreeMap<(u64, u64), String>,
    digests: &mut BTreeMap<String, String>,
    watch: &mut dyn FnMut(Hashed) -> bool,
) -> Result<(), TransferError> {
    let mut names: Vec<String> = Vec::new();
    for item in fs::read_dir(dir).map_err(io_error(format!("list {}", dir.display())))? {
        let item = item.map_err(io_error(format!("list {}", dir.display())))?;
        let name = item.file_name().into_string().map_err(|name| {
            TransferError::UnsafePath(format!("{prefix}{}", name.to_string_lossy()))
        })?;
        names.push(name);
    }
    names.sort();
    for name in names {
        let path = dir.join(&name);
        let relative = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if entries.len() >= MAX_ENTRIES {
            return Err(TransferError::TooLarge(entries.len() + 1));
        }
        let meta =
            fs::symlink_metadata(&path).map_err(io_error(format!("read {}", path.display())))?;
        let common = |kind| Entry {
            path: relative.clone(),
            kind,
            mode: meta.mode() & 0o7777,
            uid: meta.uid(),
            gid: meta.gid(),
        };
        let file_type = meta.file_type();
        if file_type.is_dir() {
            entries.push(common(EntryKind::Dir));
            described(watch)?;
            walk(&path, &relative, entries, inodes, digests, watch)?;
        } else if file_type.is_symlink() {
            let target = fs::read_link(&path)
                .map_err(io_error(format!("read link {}", path.display())))?
                .into_os_string()
                .into_string()
                .map_err(|_| TransferError::UnsafePath(relative.clone()))?;
            entries.push(common(EntryKind::Symlink { target }));
            described(watch)?;
        } else if file_type.is_file() {
            let key = (meta.dev(), meta.ino());
            let link_of = if meta.nlink() > 1 {
                inodes.get(&key).cloned()
            } else {
                None
            };
            let sha256 = match link_of.as_ref().and_then(|first| digests.get(first)) {
                // A hard link has its first path's contents.
                Some(digest) => digest.clone(),
                None => file_digest(&path, watch)?,
            };
            if meta.nlink() > 1 && link_of.is_none() {
                inodes.insert(key, relative.clone());
                digests.insert(relative.clone(), sha256.clone());
            }
            entries.push(common(EntryKind::File {
                size: meta.len(),
                sha256,
                link_of,
                allocated: meta.blocks().saturating_mul(512),
            }));
            described(watch)?;
        } else if file_type.is_socket() || file_type.is_fifo() {
            // A socket or a pipe is a live endpoint of a process that has
            // stopped; the app makes it again when it starts. Not carried.
            continue;
        } else {
            return Err(TransferError::Unsupported(relative));
        }
    }
    Ok(())
}

/// Tell `watch` of one more entry; an error if it says stop.
fn described(watch: &mut dyn FnMut(Hashed) -> bool) -> Result<(), TransferError> {
    if watch(Hashed::Entry) {
        Ok(())
    } else {
        Err(TransferError::Stopped)
    }
}

fn file_digest(
    path: &Path,
    watch: &mut dyn FnMut(Hashed) -> bool,
) -> Result<String, TransferError> {
    let mut file = File::open(path).map_err(io_error(format!("open {}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(io_error(format!("read {}", path.display())))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        if !watch(Hashed::Bytes(read as u64)) {
            return Err(TransferError::Stopped);
        }
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Read up to `len` bytes of the file at `path` inside `root` from
/// `offset`, for a target fetching a chunk. Every component is opened
/// relative to the one before, never following a symlink, so no path can
/// leave the volume, through a symlinked directory or otherwise. Blocking.
pub fn read_chunk(root: &Path, path: &str, offset: u64, len: u64) -> io::Result<Vec<u8>> {
    use nix::fcntl::{OFlag, open, openat};
    use nix::sys::stat::Mode;
    let parts = plain_components(path).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{path:?} isn't a plain relative path"),
        )
    })?;
    let walk = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let mut directory = open(root, walk, Mode::empty()).map_err(io::Error::from)?;
    let (last, parents) = parts
        .split_last()
        .ok_or_else(|| io::Error::other("empty path"))?;
    for part in parents {
        directory = openat(&directory, *part, walk, Mode::empty()).map_err(io::Error::from)?;
    }
    let file = openat(
        &directory,
        *last,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    let mut file = File::from(file);
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{path:?} isn't a regular file"),
        ));
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut buffer = Vec::with_capacity(len.min(CHUNK_BYTES) as usize);
    file.take(len.min(CHUNK_BYTES)).read_to_end(&mut buffer)?;
    Ok(buffer)
}

/// The paths of a move's copies beside a live volume at `live`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovePaths {
    /// The live volume.
    pub live: PathBuf,
    /// Where the target imports.
    pub staged: PathBuf,
    /// The target's durable receipt.
    pub receipt: PathBuf,
    /// Where an earlier copy at the target's live path goes.
    pub displaced: PathBuf,
}

impl MovePaths {
    /// The copies of move `id` beside `live`.
    pub fn of(live: &Path, id: MoveId) -> Self {
        let sibling = |suffix: String| {
            let mut name = live.file_name().unwrap_or_default().to_os_string();
            name.push(suffix);
            live.with_file_name(name)
        };
        Self {
            live: live.to_path_buf(),
            staged: sibling(format!(".move-staged-{id}")),
            receipt: sibling(format!(".move-receipt-{id}.json")),
            displaced: sibling(format!(".move-displaced-{id}")),
        }
    }
}

/// The provisioning record beside a volume (`<volume>.volume.json`), which
/// says which backend made it. It travels with its directory: a record
/// left at the live name would claim a volume that isn't there.
fn sidecar_of(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".volume.json");
    path.with_file_name(name)
}

/// A loop volume's image beside it, `<volume>.img` (#657 step 3).
pub fn image_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".img");
    path.with_file_name(name)
}

/// Remove everything inside `dir`, keeping `dir` itself. Never follows a
/// symlink. Blocking.
fn clear_contents(dir: &Path) -> Result<(), TransferError> {
    let entries = fs::read_dir(dir).map_err(io_error(format!("read {}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(io_error(format!("read {}", dir.display())))?;
        let path = entry.path();
        let is_dir = entry
            .file_type()
            .map_err(io_error(format!("read {}", path.display())))?
            .is_dir();
        let removed = if is_dir {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        removed.map_err(io_error(format!("clear {}", path.display())))?;
    }
    Ok(())
}

/// Rename `from` to `to` with its provisioning record and its loop image,
/// if it has them. Each part is renamed only if it's still there, so a
/// rename a crash interrupted finishes when run again.
fn rename_with_sidecar(from: &Path, to: &Path) -> Result<(), TransferError> {
    for (part, target) in [
        (sidecar_of(from), sidecar_of(to)),
        (image_path(from), image_path(to)),
    ] {
        if part.exists() {
            fs::rename(&part, &target)
                .map_err(io_error(format!("move {} aside", part.display())))?;
        }
    }
    fs::rename(from, to).map_err(io_error(format!("rename {}", from.display())))
}

/// The source's labelled copy after it has handed the volume on.
pub fn tombstone_path(live: &Path, id: MoveId, epoch: u64) -> PathBuf {
    let mut name = live.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".move-tombstone-{id}-e{epoch}"));
    live.with_file_name(name)
}

/// What the target writes once the staged copy is complete and durable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    /// The move.
    pub move_id: MoveId,
    /// Its epoch.
    pub epoch: u64,
    /// The manifest's digest: what the staged copy holds.
    pub manifest_digest: String,
    /// The volume's size limit, which its record takes at the switch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// The container user the copy was last handed to, when its origin
    /// says (a restored archive's manifest does, #2115): its record takes
    /// it at the switch, so the first start keeps the files' owners.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<crate::grill::volume::VolumeOwner>,
}

/// Where an import can be told to fail, for the crash tests: after each
/// kind of durable step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// After a directory was created.
    Dir,
    /// After a file's bytes were written and synced.
    FileSynced,
    /// After a hard link or symlink was made.
    Link,
    /// After the directories were synced.
    DirsSynced,
    /// After the receipt's temporary file was written, before its rename.
    ReceiptWritten,
    /// After the receipt was renamed into place and its directory synced.
    ReceiptDurable,
}

impl Step {
    /// Whether the step made one of the volume's entries: a file, a
    /// directory or a link. A target counts these as its import's progress
    /// (#3176).
    pub fn made_an_entry(self) -> bool {
        match self {
            Step::Dir | Step::FileSynced | Step::Link => true,
            Step::DirsSynced | Step::ReceiptWritten | Step::ReceiptDurable => false,
        }
    }
}

/// Import `manifest` into `paths.staged`, fetching each file's bytes with
/// `fetch(path, offset, len)`, then write the receipt. A staging left by an
/// earlier, interrupted attempt is cleared first: without a receipt it's
/// nothing. `crash` is consulted after each durable step and stops the
/// import there when it says so: a cancelled move stops its import this
/// way, and tests inject crashes with it.
/// Blocking I/O.
pub fn import(
    manifest: &VolumeManifest,
    move_id: MoveId,
    epoch: u64,
    paths: &MovePaths,
    mut fetch: impl FnMut(&str, u64, u64) -> io::Result<Vec<u8>>,
    mut crash: impl FnMut(Step) -> bool,
) -> Result<Receipt, TransferError> {
    manifest.validate(move_id, epoch)?;
    if let Some(receipt) = read_receipt(&paths.receipt)?
        && receipt.move_id == move_id
        && receipt.manifest_digest == manifest.digest
        && paths.staged.is_dir()
    {
        return Ok(receipt);
    }
    // The target may have made the staging root itself (a Btrfs subvolume,
    // or a loop image mounted there): fill it, clearing what an earlier
    // attempt left, rather than replace it.
    let parent = paths.staged.parent().unwrap_or(Path::new("."));
    if paths.staged.is_dir() {
        clear_contents(&paths.staged)?;
    } else {
        fs::create_dir_all(parent).map_err(io_error(format!("create {}", parent.display())))?;
        fs::create_dir(&paths.staged)
            .map_err(io_error(format!("create {}", paths.staged.display())))?;
    }

    let stop = |step: Step, crash: &mut dyn FnMut(Step) -> bool| -> Result<(), TransferError> {
        if crash(step) {
            Err(TransferError::Io {
                context: format!("crash injected after {step:?}"),
                error: io::Error::other("crash"),
            })
        } else {
            Ok(())
        }
    };

    let mut dirs: Vec<PathBuf> = vec![paths.staged.clone()];
    for entry in &manifest.entries {
        let target = paths.staged.join(&entry.path);
        match &entry.kind {
            EntryKind::Dir => {
                fs::create_dir(&target)
                    .map_err(io_error(format!("create {}", target.display())))?;
                dirs.push(target);
                stop(Step::Dir, &mut crash)?;
            }
            EntryKind::File {
                size,
                sha256,
                link_of: Some(first),
                ..
            } => {
                let _ = (size, sha256);
                fs::hard_link(paths.staged.join(first), &target)
                    .map_err(io_error(format!("link {}", target.display())))?;
                stop(Step::Link, &mut crash)?;
            }
            EntryKind::File {
                size,
                sha256,
                link_of: None,
                ..
            } => {
                write_file(&target, &entry.path, *size, sha256, &mut fetch)?;
                stop(Step::FileSynced, &mut crash)?;
            }
            EntryKind::Symlink { target: points_at } => {
                std::os::unix::fs::symlink(points_at, &target)
                    .map_err(io_error(format!("symlink {}", target.display())))?;
                stop(Step::Link, &mut crash)?;
            }
        }
    }
    apply_metadata(manifest, &paths.staged)?;
    for dir in dirs.iter().rev() {
        sync_dir(dir)?;
    }
    stop(Step::DirsSynced, &mut crash)?;

    let receipt = Receipt {
        move_id,
        epoch,
        manifest_digest: manifest.digest.clone(),
        size_bytes: manifest.size_bytes,
        owner: manifest.owner,
    };
    let bytes = serde_json::to_vec(&receipt).map_err(|error| TransferError::Io {
        context: "encode the receipt".into(),
        error: io::Error::other(error),
    })?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .map_err(io_error(format!("receipt in {}", parent.display())))?;
    temporary
        .write_all(&bytes)
        .and_then(|()| temporary.as_file().sync_all())
        .map_err(io_error("write the receipt"))?;
    stop(Step::ReceiptWritten, &mut crash)?;
    temporary
        .persist(&paths.receipt)
        .map_err(|error| TransferError::Io {
            context: format!("rename the receipt to {}", paths.receipt.display()),
            error: error.error,
        })?;
    sync_dir(parent)?;
    stop(Step::ReceiptDurable, &mut crash)?;
    Ok(receipt)
}

fn write_file(
    target: &Path,
    path: &str,
    size: u64,
    sha256: &str,
    fetch: &mut impl FnMut(&str, u64, u64) -> io::Result<Vec<u8>>,
) -> Result<(), TransferError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(target)
        .map_err(io_error(format!("create {}", target.display())))?;
    let mut hasher = Sha256::new();
    let mut offset = 0u64;
    while offset < size {
        let want = (size - offset).min(CHUNK_BYTES);
        let chunk = fetch(path, offset, want).map_err(io_error(format!("fetch {path}")))?;
        if chunk.is_empty() || chunk.len() as u64 > want {
            return Err(TransferError::FileSize {
                path: path.to_string(),
                want: size,
                got: offset + chunk.len() as u64,
            });
        }
        hasher.update(&chunk);
        // Leave all-zero blocks as holes, so a sparse file stays sparse.
        if chunk.iter().all(|byte| *byte == 0) {
            file.seek(SeekFrom::Current(chunk.len() as i64))
                .map_err(io_error(format!("seek {}", target.display())))?;
        } else {
            file.write_all(&chunk)
                .map_err(io_error(format!("write {}", target.display())))?;
        }
        offset += chunk.len() as u64;
    }
    file.set_len(size)
        .map_err(io_error(format!("size {}", target.display())))?;
    let got = hex::encode(hasher.finalize());
    if got != sha256 {
        return Err(TransferError::FileDigest {
            path: path.to_string(),
            want: sha256.to_string(),
            got,
        });
    }
    file.sync_all()
        .map_err(io_error(format!("sync {}", target.display())))
}

/// Owners and modes, once every entry exists: a directory's mode could
/// otherwise stop its own entries from being created.
fn apply_metadata(manifest: &VolumeManifest, staged: &Path) -> Result<(), TransferError> {
    let set = |path: &Path, mode: u32, uid: u32, gid: u32, link: bool| {
        // Ownership only as root, the way a node runs containers; an
        // unprivileged node keeps its own.
        if nix::unistd::geteuid().is_root() {
            let owner = Some(nix::unistd::Uid::from_raw(uid));
            let group = Some(nix::unistd::Gid::from_raw(gid));
            let flag = if link {
                nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW
            } else {
                nix::fcntl::AtFlags::empty()
            };
            nix::unistd::fchownat(nix::fcntl::AT_FDCWD, path, owner, group, flag)
                .map_err(|errno| io_error(format!("chown {}", path.display()))(errno.into()))?;
        }
        if !link {
            // Never setuid or setgid: a peer node must not be able to plant
            // a privileged binary in this node's volume (#657 step 2
            // review, S2-6). The sticky bit stays.
            fs::set_permissions(path, fs::Permissions::from_mode(mode & !0o6000))
                .map_err(io_error(format!("chmod {}", path.display())))?;
        }
        Ok::<(), TransferError>(())
    };
    // Children before parents, so a read-only directory is closed last.
    for entry in manifest.entries.iter().rev() {
        if matches!(
            entry.kind,
            EntryKind::File {
                link_of: Some(_),
                ..
            }
        ) {
            continue;
        }
        let link = matches!(entry.kind, EntryKind::Symlink { .. });
        set(
            &staged.join(&entry.path),
            entry.mode,
            entry.uid,
            entry.gid,
            link,
        )?;
    }
    set(
        staged,
        manifest.root.mode,
        manifest.root.uid,
        manifest.root.gid,
        false,
    )
}

fn sync_dir(dir: &Path) -> Result<(), TransferError> {
    File::open(dir)
        .and_then(|file| file.sync_all())
        .map_err(io_error(format!("sync {}", dir.display())))
}

/// Write `receipt` for the staged copy at `paths`, durably: a temporary
/// file, synced, renamed into place, and its directory synced. A restore
/// writes it once its archive is unpacked and synced (#2115). Blocking.
pub fn write_receipt(paths: &MovePaths, receipt: &Receipt) -> Result<(), TransferError> {
    let parent = paths.receipt.parent().unwrap_or(Path::new("."));
    let bytes = serde_json::to_vec(receipt).map_err(|error| TransferError::Io {
        context: "encode the receipt".into(),
        error: io::Error::other(error),
    })?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .map_err(io_error(format!("receipt in {}", parent.display())))?;
    temporary
        .write_all(&bytes)
        .and_then(|()| temporary.as_file().sync_all())
        .map_err(io_error("write the receipt"))?;
    temporary
        .persist(&paths.receipt)
        .map_err(|error| TransferError::Io {
            context: format!("rename the receipt to {}", paths.receipt.display()),
            error: error.error,
        })?;
    sync_dir(parent)
}

/// The receipt at `path`, if there is one. One that can't be read counts
/// as none: the staging it would vouch for is then imported again.
pub fn read_receipt(path: &Path) -> Result<Option<Receipt>, TransferError> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(format!("read {}", path.display()))(error)),
    }
}

/// Make the staged copy of move `id` the live volume, after activation. An
/// earlier copy at the live path moves aside to `displaced`. Safe to run
/// again after a crash at any point: each step is a rename, and a step
/// already done is skipped. Returns whether the live volume is the move's
/// copy. Blocking I/O.
pub fn switch(paths: &MovePaths, id: MoveId) -> Result<bool, TransferError> {
    let parent = paths.live.parent().unwrap_or(Path::new("."));
    let receipt = read_receipt(&paths.receipt)?;
    let staged = paths.staged.is_dir();
    match (receipt.filter(|receipt| receipt.move_id == id), staged) {
        // Nothing staged: either the switch finished (the receipt says so
        // and the live path exists), or there was never a copy here.
        (Some(_), false) => Ok(paths.live.exists()),
        (None, _) => Ok(false),
        (Some(_), true) => {
            if paths.live.exists() {
                rename_with_sidecar(&paths.live, &paths.displaced)?;
                sync_dir(parent)?;
            } else if sidecar_of(&paths.live).exists() {
                // A record with no volume (an earlier copy that went): it
                // would claim the moved copy was made by its backend.
                fs::rename(sidecar_of(&paths.live), sidecar_of(&paths.displaced))
                    .map_err(io_error("move a stale volume record aside"))?;
                sync_dir(parent)?;
            }
            if image_path(&paths.staged).exists() {
                fs::rename(image_path(&paths.staged), image_path(&paths.live))
                    .map_err(io_error("move the staged loop image in"))?;
            }
            fs::rename(&paths.staged, &paths.live)
                .map_err(io_error(format!("rename {}", paths.staged.display())))?;
            sync_dir(parent)?;
            Ok(true)
        }
    }
}

/// Rename the source's copy at `live` to its labelled tombstone, once the
/// move has activated. Done already, or nothing to do, is fine. Blocking.
pub fn tombstone(live: &Path, id: MoveId, epoch: u64) -> Result<Option<PathBuf>, TransferError> {
    let tomb = tombstone_path(live, id, epoch);
    if tomb.exists() {
        return Ok(Some(tomb));
    }
    if !live.exists() {
        return Ok(None);
    }
    rename_with_sidecar(live, &tomb)?;
    sync_dir(live.parent().unwrap_or(Path::new(".")))?;
    Ok(Some(tomb))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: MoveId = MoveId(7);

    fn sample(root: &Path) {
        fs::create_dir_all(root.join("db/base")).unwrap();
        fs::write(root.join("db/base/1"), b"row one\n").unwrap();
        fs::write(root.join("db/PG_VERSION"), b"16\n").unwrap();
        fs::hard_link(root.join("db/base/1"), root.join("db/base/1.link")).unwrap();
        std::os::unix::fs::symlink("base/1", root.join("db/latest")).unwrap();
        fs::write(root.join("empty"), b"").unwrap();
        let sparse = File::create(root.join("sparse")).unwrap();
        sparse.set_len(3 * CHUNK_BYTES).unwrap();
        fs::set_permissions(
            root.join("db/PG_VERSION"),
            fs::Permissions::from_mode(0o640),
        )
        .unwrap();
    }

    fn local_fetch(root: &Path) -> impl FnMut(&str, u64, u64) -> io::Result<Vec<u8>> + '_ {
        move |path, offset, len| read_chunk(root, path, offset, len)
    }

    fn signed(mut manifest: VolumeManifest) -> VolumeManifest {
        manifest.digest = manifest.compute_digest();
        manifest
    }

    /// #3138 review, F1: the source says how far its hashing is, so the
    /// leader can tell a large volume from a stuck one. Every entry and
    /// every byte read is counted once (a hard link's contents aren't read
    /// again), the manifest is the same one, and a watcher that says stop
    /// stops the walk.
    #[test]
    fn hashing_counts_every_entry_and_byte_and_stops_when_told() {
        let source = tempfile::tempdir().unwrap();
        let root = source.path();
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(root.join("a/small"), b"0123456789").unwrap();
        fs::write(root.join("a/b/large"), vec![7u8; 300_000]).unwrap();
        fs::write(root.join("empty"), b"").unwrap();
        fs::hard_link(root.join("a/b/large"), root.join("twin")).unwrap();
        std::os::unix::fs::symlink("a/small", root.join("link")).unwrap();

        let (mut entries, mut bytes) = (0u64, 0u64);
        let manifest = build_manifest_watched(root, ID, 3, "/data", &mut |hashed| {
            match hashed {
                Hashed::Entry => entries += 1,
                Hashed::Bytes(read) => bytes += read,
            }
            true
        })
        .unwrap();
        assert_eq!(entries, manifest.entries.len() as u64);
        assert_eq!(entries, 7);
        assert_eq!(bytes, 300_010, "the hard link's bytes are read once");
        assert_eq!(manifest, build_manifest(root, ID, 3, "/data").unwrap());
        manifest.validate(ID, 3).unwrap();

        let mut read = 0u64;
        let stopped = build_manifest_watched(root, ID, 3, "/data", &mut |hashed| {
            if let Hashed::Bytes(more) = hashed {
                read += more;
            }
            read == 0
        })
        .unwrap_err();
        assert!(matches!(stopped, TransferError::Stopped), "{stopped}");
        assert!(read < 300_000, "it stopped inside the large file: {read}");
    }

    #[test]
    fn a_volume_arrives_whole_with_its_links_modes_and_holes() {
        let source = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        sample(source.path());
        let manifest = build_manifest(source.path(), ID, 3, "/data").unwrap();
        let paths = MovePaths::of(&target.path().join("data"), ID);
        import(&manifest, ID, 3, &paths, local_fetch(source.path()), |_| {
            false
        })
        .unwrap();
        assert!(switch(&paths, ID).unwrap());

        let live = &paths.live;
        assert_eq!(fs::read(live.join("db/base/1")).unwrap(), b"row one\n");
        assert_eq!(
            fs::metadata(live.join("db/base/1")).unwrap().ino(),
            fs::metadata(live.join("db/base/1.link")).unwrap().ino(),
            "a hard link stays one file"
        );
        assert_eq!(
            fs::read_link(live.join("db/latest")).unwrap(),
            PathBuf::from("base/1")
        );
        assert_eq!(
            fs::metadata(live.join("db/PG_VERSION")).unwrap().mode() & 0o777,
            0o640
        );
        let sparse = fs::metadata(live.join("sparse")).unwrap();
        assert_eq!(sparse.len(), 3 * CHUNK_BYTES);
        assert!(
            sparse.blocks() * 512 < CHUNK_BYTES,
            "the hole stays a hole: {} blocks",
            sparse.blocks()
        );
        let again = build_manifest(live, ID, 3, "/data").unwrap();
        assert_eq!(again.entries, manifest.entries, "the copy is the cut");
    }

    #[test]
    fn a_same_size_same_mtime_change_is_caught() {
        let source = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        sample(source.path());
        let manifest = build_manifest(source.path(), ID, 3, "/data").unwrap();
        // The file changes under the manifest: same length, mtime put back.
        let file = source.path().join("db/PG_VERSION");
        let mtime = fs::metadata(&file).unwrap().modified().unwrap();
        fs::write(&file, b"17\n").unwrap();
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let paths = MovePaths::of(&target.path().join("data"), ID);
        let error = import(&manifest, ID, 3, &paths, local_fetch(source.path()), |_| {
            false
        })
        .unwrap_err();
        assert!(matches!(error, TransferError::FileDigest { .. }), "{error}");
        assert!(read_receipt(&paths.receipt).unwrap().is_none());
    }

    #[test]
    fn a_manifest_that_leaves_the_volume_is_refused_before_anything_is_written() {
        let entry = |path: &str, kind: EntryKind| Entry {
            path: path.into(),
            kind,
            mode: 0o755,
            uid: 0,
            gid: 0,
        };
        let dir = || EntryKind::Dir;
        let file = || EntryKind::File {
            size: 0,
            sha256: hex::encode(Sha256::digest(b"")),
            link_of: None,
            allocated: 0,
        };
        let link = |target: &str| EntryKind::Symlink {
            target: target.into(),
        };
        let cases: Vec<Vec<Entry>> = vec![
            vec![entry("../escape", file())],
            vec![entry("/etc/passwd", file())],
            vec![entry("a/../../escape", file())],
            vec![entry("a", dir()), entry("a/./b", file())],
            vec![entry("ln", link("/etc"))],
            vec![entry("ln", link("../outside"))],
            vec![entry("a", dir()), entry("a/ln", link("../../outside"))],
            // A path through a symlink: `ln` isn't a directory.
            vec![entry("ln", link(".")), entry("ln/file", file())],
            vec![entry("x", file()), entry("x", file())],
            vec![entry(
                "hard",
                EntryKind::File {
                    size: 0,
                    sha256: String::new(),
                    link_of: Some("/etc/shadow".into()),
                    allocated: 0,
                },
            )],
        ];
        for entries in cases {
            let target = tempfile::tempdir().unwrap();
            let manifest = signed(VolumeManifest {
                schema: MANIFEST_SCHEMA,
                move_id: ID,
                epoch: 3,
                volume: "/data".into(),
                root: RootMeta {
                    mode: 0o755,
                    uid: 0,
                    gid: 0,
                },
                entries: entries.clone(),
                size_bytes: None,
                owner: None,
                digest: String::new(),
            });
            let paths = MovePaths::of(&target.path().join("data"), ID);
            let fetch = |_: &str, _: u64, _: u64| -> io::Result<Vec<u8>> { Ok(Vec::new()) };
            assert!(
                import(&manifest, ID, 3, &paths, fetch, |_| false).is_err(),
                "{entries:?} was accepted"
            );
            assert_eq!(
                fs::read_dir(target.path()).unwrap().count(),
                0,
                "{entries:?} wrote something"
            );
        }
    }

    #[test]
    fn a_link_inside_the_volume_is_fine() {
        assert!(link_stays_inside(&["a", "b"], "../c"));
        assert!(link_stays_inside(&["a"], "b/../c"));
        assert!(!link_stays_inside(&["a"], "../b"));
        assert!(!link_stays_inside(&["a", "b"], "../../c"));
    }

    #[test]
    fn a_manifest_for_another_move_or_altered_is_refused() {
        let source = tempfile::tempdir().unwrap();
        sample(source.path());
        let manifest = build_manifest(source.path(), ID, 3, "/data").unwrap();
        assert!(matches!(
            manifest.validate(MoveId(8), 3),
            Err(TransferError::WrongMove { .. })
        ));
        assert!(matches!(
            manifest.validate(ID, 4),
            Err(TransferError::WrongMove { .. })
        ));
        let mut altered = manifest.clone();
        altered.entries.pop();
        assert!(matches!(
            altered.validate(ID, 3),
            Err(TransferError::Digest)
        ));
    }

    /// The crash tests the issue asks for: a crash after every write,
    /// rename and acknowledgement of the import and the switch leaves
    /// exactly one authoritative copy. Before the receipt is durable the
    /// source's copy is the authority (the target has nothing it may
    /// report); from then on the staged copy is complete and the switch,
    /// run again, finishes it.
    #[test]
    fn a_crash_at_any_step_leaves_one_home() {
        let source = tempfile::tempdir().unwrap();
        sample(source.path());
        let manifest = build_manifest(source.path(), ID, 3, "/data").unwrap();
        let steps = [
            Step::Dir,
            Step::FileSynced,
            Step::Link,
            Step::DirsSynced,
            Step::ReceiptWritten,
            Step::ReceiptDurable,
        ];
        for step in steps {
            for nth in 0..6 {
                let target = tempfile::tempdir().unwrap();
                // An older copy already at the target's live path.
                let live = target.path().join("data");
                fs::create_dir(&live).unwrap();
                fs::write(live.join("stale"), b"old").unwrap();
                let paths = MovePaths::of(&live, ID);
                let mut count = 0;
                let crashed = import(&manifest, ID, 3, &paths, local_fetch(source.path()), |s| {
                    if s == step {
                        count += 1;
                        count > nth
                    } else {
                        false
                    }
                });
                let receipted = read_receipt(&paths.receipt).unwrap().is_some();
                if crashed.is_err() {
                    assert_eq!(
                        receipted,
                        step == Step::ReceiptDurable,
                        "only a durable receipt counts ({step:?} #{nth})"
                    );
                }
                if !receipted {
                    // Nothing to report: the source's copy is the authority,
                    // and the target's live path is untouched.
                    assert_eq!(fs::read(live.join("stale")).unwrap(), b"old");
                    // The import runs again from scratch and finishes.
                    import(&manifest, ID, 3, &paths, local_fetch(source.path()), |_| {
                        false
                    })
                    .unwrap();
                }
                assert!(switch(&paths, ID).unwrap());
                let copy = build_manifest(&live, ID, 3, "/data").unwrap();
                assert_eq!(copy.entries, manifest.entries, "{step:?} #{nth}");
                assert_eq!(
                    fs::read(paths.displaced.join("stale")).unwrap(),
                    b"old",
                    "the older copy is kept aside, labelled"
                );
            }
        }
    }

    #[test]
    fn a_switch_interrupted_between_its_renames_finishes_when_run_again() {
        let source = tempfile::tempdir().unwrap();
        sample(source.path());
        let manifest = build_manifest(source.path(), ID, 3, "/data").unwrap();
        let target = tempfile::tempdir().unwrap();
        let live = target.path().join("data");
        fs::create_dir(&live).unwrap();
        let paths = MovePaths::of(&live, ID);
        import(&manifest, ID, 3, &paths, local_fetch(source.path()), |_| {
            false
        })
        .unwrap();
        // The first rename happened, the second didn't.
        fs::rename(&paths.live, &paths.displaced).unwrap();
        assert!(switch(&paths, ID).unwrap());
        assert!(switch(&paths, ID).unwrap(), "and again changes nothing");
        assert_eq!(
            build_manifest(&live, ID, 3, "/data").unwrap().entries,
            manifest.entries
        );
    }

    #[test]
    fn the_source_keeps_a_labelled_tombstone_not_a_live_volume() {
        let source = tempfile::tempdir().unwrap();
        let live = source.path().join("data");
        fs::create_dir(&live).unwrap();
        fs::write(live.join("x"), b"x").unwrap();
        let tomb = tombstone(&live, ID, 3).unwrap().unwrap();
        assert!(!live.exists());
        assert!(tomb.ends_with("data.move-tombstone-m7-e3"));
        assert_eq!(tombstone(&live, ID, 3).unwrap(), Some(tomb.clone()));
        assert_eq!(fs::read(tomb.join("x")).unwrap(), b"x");
    }

    /// #657 step 3: a loop volume's image travels with its directory and
    /// record, at the switch and into the tombstone, so the next deploy
    /// mounts the moved image and nothing claims an image that isn't there.
    #[test]
    fn a_loop_image_travels_with_its_volume() {
        let source = tempfile::tempdir().unwrap();
        sample(source.path());
        let manifest = build_manifest(source.path(), ID, 3, "/data").unwrap();
        let target = tempfile::tempdir().unwrap();
        let live = target.path().join("data");
        let paths = MovePaths::of(&live, ID);
        fs::create_dir_all(&paths.staged).unwrap();
        fs::write(image_path(&paths.staged), b"staged image").unwrap();
        import(&manifest, ID, 3, &paths, local_fetch(source.path()), |_| {
            false
        })
        .unwrap();
        assert!(switch(&paths, ID).unwrap());
        assert_eq!(fs::read(image_path(&live)).unwrap(), b"staged image");
        assert!(!image_path(&paths.staged).exists());

        let tomb = tombstone(&live, ID, 3).unwrap().unwrap();
        assert_eq!(fs::read(image_path(&tomb)).unwrap(), b"staged image");
        assert!(!image_path(&live).exists());
    }

    /// The target makes its staging root itself (a Btrfs subvolume, or a
    /// loop image mounted there), so an import fills that root rather than
    /// replacing it, clearing what an earlier attempt left inside.
    #[test]
    fn an_import_fills_a_staging_root_made_for_it() {
        let source = tempfile::tempdir().unwrap();
        sample(source.path());
        let manifest = build_manifest(source.path(), ID, 3, "/data").unwrap();
        let target = tempfile::tempdir().unwrap();
        let paths = MovePaths::of(&target.path().join("data"), ID);
        fs::create_dir_all(paths.staged.join("left/over")).unwrap();
        let root = fs::metadata(&paths.staged).unwrap().ino();
        import(&manifest, ID, 3, &paths, local_fetch(source.path()), |_| {
            false
        })
        .unwrap();
        assert_eq!(
            fs::metadata(&paths.staged).unwrap().ino(),
            root,
            "the same root"
        );
        assert!(!paths.staged.join("left").exists());
        assert_eq!(
            fs::read(paths.staged.join("db/PG_VERSION")).unwrap(),
            b"16\n"
        );
    }

    /// A loop volume's root is an ext4 filesystem's root, which has its own
    /// `lost+found`: the manifest leaves it out (the target's filesystem has
    /// one), and carries the volume's size, under the digest.
    #[test]
    fn a_filesystem_roots_manifest_leaves_out_lost_and_found_and_carries_the_size() {
        let source = tempfile::tempdir().unwrap();
        sample(source.path());
        fs::create_dir(source.path().join("lost+found")).unwrap();
        fs::write(source.path().join("lost+found/#12"), b"x").unwrap();
        let manifest = build_manifest(source.path(), ID, 3, "/data")
            .unwrap()
            .shaped(Some(1 << 30), None, true);
        assert!(
            manifest
                .entries
                .iter()
                .all(|entry| !entry.path.starts_with("lost+found"))
        );
        assert_eq!(manifest.size_bytes, Some(1 << 30));
        manifest.validate(ID, 3).unwrap();
        let mut altered = manifest.clone();
        altered.size_bytes = Some(1 << 20);
        assert!(
            altered.validate(ID, 3).is_err(),
            "the size is under the digest"
        );

        let target = tempfile::tempdir().unwrap();
        let paths = MovePaths::of(&target.path().join("data"), ID);
        let receipt = import(&manifest, ID, 3, &paths, local_fetch(source.path()), |_| {
            false
        })
        .unwrap();
        assert_eq!(receipt.size_bytes, Some(1 << 30));
        assert_eq!(read_receipt(&paths.receipt).unwrap(), Some(receipt));
    }

    /// The container user the source's record names travels with the
    /// manifest, under its digest, into the target's receipt: the switch
    /// records it, so the first start keeps the files' owners instead of
    /// handing the whole tree to the container user (#3329).
    #[test]
    fn the_sources_recorded_owner_travels_under_the_digest_into_the_receipt() {
        let source = tempfile::tempdir().unwrap();
        sample(source.path());
        let owner = crate::grill::volume::VolumeOwner {
            uid: 100_999,
            gid: 100_000,
        };
        let manifest = build_manifest(source.path(), ID, 3, "/data")
            .unwrap()
            .shaped(None, Some(owner), false);
        assert_eq!(manifest.owner, Some(owner));
        manifest.validate(ID, 3).unwrap();
        let mut altered = manifest.clone();
        altered.owner = None;
        assert!(
            altered.validate(ID, 3).is_err(),
            "the owner is under the digest"
        );

        let target = tempfile::tempdir().unwrap();
        let paths = MovePaths::of(&target.path().join("data"), ID);
        let receipt = import(&manifest, ID, 3, &paths, local_fetch(source.path()), |_| {
            false
        })
        .unwrap();
        assert_eq!(receipt.owner, Some(owner));
        assert_eq!(read_receipt(&paths.receipt).unwrap(), Some(receipt));

        // A volume never handed to a container user moves with none.
        let unowned = build_manifest(source.path(), MoveId(8), 3, "/data")
            .unwrap()
            .shaped(None, None, false);
        let paths = MovePaths::of(&target.path().join("other"), MoveId(8));
        let receipt = import(
            &unowned,
            MoveId(8),
            3,
            &paths,
            local_fetch(source.path()),
            |_| false,
        )
        .unwrap();
        assert_eq!(receipt.owner, None);
    }

    /// #3176: the target counts the entries it has made from the steps an
    /// import passes, so a volume of empty files shows progress: each
    /// file, directory and link once, and nothing else.
    #[test]
    fn every_entry_an_import_makes_is_one_step_that_made_an_entry() {
        let source = tempfile::tempdir().unwrap();
        sample(source.path());
        let manifest = build_manifest(source.path(), ID, 3, "/data").unwrap();
        let target = tempfile::tempdir().unwrap();
        let paths = MovePaths::of(&target.path().join("data"), ID);
        let mut made = 0;
        import(
            &manifest,
            ID,
            3,
            &paths,
            local_fetch(source.path()),
            |step| {
                made += u64::from(step.made_an_entry());
                false
            },
        )
        .unwrap();
        assert_eq!(made, manifest.entries.len() as u64);
    }

    /// #657 step 2 review round 2, R2S-3: a cancelled move stops its
    /// blocking import at the next step, before any receipt, so clearing the
    /// staging afterwards races nothing.
    #[test]
    fn an_import_told_to_stop_stops_before_its_receipt() {
        let source = tempfile::tempdir().unwrap();
        sample(source.path());
        let manifest = build_manifest(source.path(), ID, 3, "/data").unwrap();
        let target = tempfile::tempdir().unwrap();
        let paths = MovePaths::of(&target.path().join("data"), ID);
        let stop = std::sync::atomic::AtomicBool::new(false);
        let fetch = |path: &str, offset, len| {
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            read_chunk(source.path(), path, offset, len)
        };
        let stopped = import(&manifest, ID, 3, &paths, fetch, |_| {
            stop.load(std::sync::atomic::Ordering::Relaxed)
        });
        assert!(stopped.is_err());
        assert!(!paths.receipt.exists());
    }

    #[test]
    fn a_moved_file_never_keeps_setuid_or_setgid() {
        let source = tempfile::tempdir().unwrap();
        fs::write(source.path().join("tool"), b"#!/bin/sh\n").unwrap();
        fs::set_permissions(
            source.path().join("tool"),
            fs::Permissions::from_mode(0o6755),
        )
        .unwrap();
        fs::create_dir(source.path().join("shared")).unwrap();
        fs::set_permissions(
            source.path().join("shared"),
            fs::Permissions::from_mode(0o1777),
        )
        .unwrap();
        let manifest = build_manifest(source.path(), ID, 3, "/data").unwrap();
        let target = tempfile::tempdir().unwrap();
        let paths = MovePaths::of(&target.path().join("data"), ID);
        import(&manifest, ID, 3, &paths, local_fetch(source.path()), |_| {
            false
        })
        .unwrap();
        assert!(switch(&paths, ID).unwrap());
        let tool = fs::metadata(paths.live.join("tool")).unwrap().mode() & 0o7777;
        assert_eq!(tool, 0o755, "setuid and setgid dropped");
        let shared = fs::metadata(paths.live.join("shared")).unwrap().mode() & 0o7777;
        assert_eq!(shared, 0o1777, "the sticky bit stays");
    }

    #[test]
    fn a_socket_in_the_volume_is_left_behind_not_a_reason_to_refuse() {
        let source = tempfile::tempdir().unwrap();
        fs::write(source.path().join("data"), b"x").unwrap();
        let _socket =
            std::os::unix::net::UnixListener::bind(source.path().join("mysql.sock")).unwrap();
        let manifest = build_manifest(source.path(), ID, 3, "/data").unwrap();
        let paths: Vec<&str> = manifest.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, vec!["data"]);
    }

    #[test]
    fn a_volumes_record_travels_with_it() {
        let root = tempfile::tempdir().unwrap();
        let live = root.path().join("data");
        fs::create_dir(&live).unwrap();
        fs::write(sidecar_of(&live), b"{}").unwrap();
        let tomb = tombstone(&live, ID, 3).unwrap().unwrap();
        assert!(
            !sidecar_of(&live).exists(),
            "no record claims the live name"
        );
        assert!(sidecar_of(&tomb).exists());

        // The target: an old copy and its record move aside together.
        let source = tempfile::tempdir().unwrap();
        sample(source.path());
        let manifest = build_manifest(source.path(), ID, 3, "/data").unwrap();
        let target = tempfile::tempdir().unwrap();
        let live = target.path().join("data");
        fs::create_dir(&live).unwrap();
        fs::write(sidecar_of(&live), b"{}").unwrap();
        let paths = MovePaths::of(&live, ID);
        import(&manifest, ID, 3, &paths, local_fetch(source.path()), |_| {
            false
        })
        .unwrap();
        assert!(switch(&paths, ID).unwrap());
        assert!(
            !sidecar_of(&live).exists(),
            "the old record doesn't claim the new copy"
        );
        assert!(sidecar_of(&paths.displaced).exists());
    }

    #[test]
    fn a_chunk_read_never_follows_a_symlink_or_leaves_the_root() {
        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/etc/passwd", root.path().join("ln")).unwrap();
        assert!(read_chunk(root.path(), "ln", 0, 10).is_err());
        assert!(read_chunk(root.path(), "../x", 0, 10).is_err());
        assert!(read_chunk(root.path(), "/etc/passwd", 0, 10).is_err());
        // Through a symlinked directory.
        std::os::unix::fs::symlink("/etc", root.path().join("etc")).unwrap();
        assert!(read_chunk(root.path(), "etc/passwd", 0, 10).is_err());
        fs::create_dir(root.path().join("dir")).unwrap();
        assert!(read_chunk(root.path(), "dir", 0, 10).is_err(), "not a file");
        fs::write(root.path().join("dir/f"), b"hello").unwrap();
        assert_eq!(read_chunk(root.path(), "dir/f", 1, 3).unwrap(), b"ell");
    }
}
