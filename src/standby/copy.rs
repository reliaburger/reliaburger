//! Where standby cuts live on disk, and the Btrfs work that takes, sends,
//! receives and prunes them (#2114).
//!
//! On the **home**, a cut is a read-only snapshot of each of the app's
//! managed volumes, under one name:
//!
//! ```text
//! {volumes}/.standby-cuts/{namespace}/{app}/{volume-slug}/{cut}
//! ```
//!
//! They live apart from `relish snapshot`'s snapshots (`.snapshots/`), so
//! the snapshot loop's `retain` never sees them and can't prune the parent
//! the next incremental send needs, and an operator's snapshot list doesn't
//! fill with the copy's.
//!
//! On the **standby**, each volume of a cut is received into a directory of
//! its own, and the cut counts only once a durable receipt names it
//! ([`HeldReceipt`]):
//!
//! ```text
//! {volumes}/.standby/{namespace}/{app}/{volume-slug}/{cut}/{cut}  received, read-only
//! {volumes}/.standby/{namespace}/{app}/{cut}.receipt.json         the cut is whole
//! ```
//!
//! `btrfs receive` makes the subvolume inside the directory it's given, and
//! Btrfs won't move a read-only subvolume to another directory afterwards
//! (renaming it would rewrite its `..`), so there's no staging to rename
//! from: the receipt is the commit point instead. A crash at any step
//! leaves the previous cut and its receipt alone. A half-received volume,
//! or one received whole whose receipt never went down, is no cut: the
//! next receive of that name clears its directory first, and the prune
//! takes any other. A stream that names a subvolume other than the cut's
//! lands in the cut's directory too, and goes with it.
//!
//! Cut names are `g{generation}-{sequence}`: the assignment the cut
//! was taken for and its place in it, so they sort in the order they were
//! taken, whatever either clock says.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::grill::snapshot::volume_slug;

/// The home's cuts, under the volumes directory.
pub const CUTS_DIR: &str = ".standby-cuts";

/// The standby's received cuts, under the volumes directory.
pub const HELD_DIR: &str = ".standby";

/// The receipt's format.
pub const RECEIPT_SCHEMA: u32 = 1;

/// Why a standby copy step failed.
#[derive(Debug, thiserror::Error)]
pub enum CopyError {
    /// A name that isn't a cut's, a namespace or app that isn't plain, or a
    /// volume the app doesn't have.
    #[error("invalid standby request: {0}")]
    Invalid(String),
    /// The cut or a volume isn't here.
    #[error("{0} isn't here")]
    Missing(String),
    /// The volumes filesystem is too full ([`floor_refusal`]).
    #[error("{0}")]
    Full(String),
    /// The parent cut of an incremental send isn't here.
    #[error("parent cut {0} isn't here")]
    MissingParent(String),
    /// A volume that isn't a Btrfs subvolume.
    #[error("volume {0} isn't a Btrfs subvolume, so it can't be cut")]
    NotBtrfs(String),
    /// `btrfs` failed.
    #[error("btrfs: {0}")]
    Btrfs(String),
    /// The stream was cut short, altered or padded.
    #[error(transparent)]
    Stream(#[from] super::frame::FrameError),
    /// Reading or writing failed.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// A cut's name: the `sequence`-th cut of an assignment's `generation`.
pub fn cut_name(generation: u64, sequence: u64) -> String {
    format!("g{generation}-{sequence}")
}

/// The generation and time in a cut's name, or `None` when it isn't one.
pub fn parse_cut_name(name: &str) -> Option<(u64, u64)> {
    let (generation, taken) = name.strip_prefix('g')?.split_once('-')?;
    let plain = |digits: &str| {
        !digits.is_empty()
            && digits.bytes().all(|byte| byte.is_ascii_digit())
            && !(digits.len() > 1 && digits.starts_with('0'))
    };
    if !plain(generation) || !plain(taken) {
        return None;
    }
    Some((generation.parse().ok()?, taken.parse().ok()?))
}

fn require_cut_name(name: &str) -> Result<(), CopyError> {
    parse_cut_name(name)
        .map(|_| ())
        .ok_or_else(|| CopyError::Invalid(format!("{name:?} isn't a cut's name")))
}

/// A namespace or app name as one plain path component.
fn require_plain(what: &str, name: &str) -> Result<(), CopyError> {
    let plain = !name.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if plain {
        Ok(())
    } else {
        Err(CopyError::Invalid(format!(
            "{what} {name:?} isn't a plain name"
        )))
    }
}

/// The most free space a cut or a receive keeps in reserve: 5% of the
/// filesystem, capped here, as a snapshot export's spool does.
pub const MAX_FREE_RESERVE: u64 = 10 << 30;

/// Why a filesystem with `available` of `total` bytes free is too full to
/// take or receive a cut, or `None`: it must keep 5% (at most
/// [`MAX_FREE_RESERVE`]) free. A cut grows with every write to the live
/// volume after it, and a receive with the stream, so this is the last room
/// to stop in before the app's own writes fail.
pub fn floor_refusal(available: u64, total: u64) -> Option<String> {
    let reserve = (total / 20).min(MAX_FREE_RESERVE);
    (available < reserve).then(|| {
        format!(
            "only {} MiB free, under the {} MiB a standby copy keeps free",
            available >> 20,
            reserve >> 20
        )
    })
}

/// [`floor_refusal`] for the filesystem holding `dir` (or the nearest
/// directory above it that exists).
pub fn floor_refusal_at(dir: &Path) -> io::Result<Option<String>> {
    let existing = dir
        .ancestors()
        .find(|path| path.exists())
        .unwrap_or(Path::new("/"));
    let stats = nix::sys::statvfs::statvfs(existing).map_err(io::Error::from)?;
    // The statvfs field types differ between platforms, so the casts are
    // needed on some and not on others.
    #[allow(clippy::unnecessary_cast)]
    let fragment = stats.fragment_size() as u64;
    #[allow(clippy::unnecessary_cast)]
    let (available, total) = (
        (stats.blocks_available() as u64).saturating_mul(fragment),
        (stats.blocks() as u64).saturating_mul(fragment),
    );
    Ok(floor_refusal(available, total))
}

/// What the home writes once every volume of a cut is taken, so a retry
/// can reuse the cut instead of taking another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TakenCut {
    /// The cut's name.
    pub name: String,
    /// When the home took it, on its clock.
    pub taken_at_unix_ms: u64,
    /// Each volume's identity when it was taken, by mount path.
    pub volume_ids: BTreeMap<String, String>,
    /// The container user each volume had last been handed to when it was
    /// taken, by mount path; a volume never handed over isn't listed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub volume_owners: BTreeMap<String, crate::grill::volume::VolumeOwner>,
}

/// What a cut records of its volumes as it takes them, by mount path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TakenVolumes {
    /// Each volume's identity
    /// ([`crate::grill::volume::VolumeManager::identity_of`]).
    pub ids: BTreeMap<String, String>,
    /// The container user each volume was last handed to
    /// ([`crate::grill::volume::VolumeManager::owner_of`]); a volume never
    /// handed over isn't listed. A Btrfs send keeps every file's owner, and
    /// with this the new home's first start after a failover keeps them
    /// too, instead of handing the whole tree to the container user.
    pub owners: BTreeMap<String, crate::grill::volume::VolumeOwner>,
}

/// Sort cut names in the order they were taken; names that aren't cuts'
/// are left out.
pub fn sorted_cuts(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut cuts: Vec<(u64, u64, String)> = names
        .into_iter()
        .filter_map(|name| {
            let (generation, taken) = parse_cut_name(&name)?;
            Some((generation, taken, name))
        })
        .collect();
    cuts.sort();
    cuts.into_iter().map(|(_, _, name)| name).collect()
}

/// Which of the home's cuts to delete: all but the one the leader
/// recorded (the next send's parent, pinned) and the newest
/// [`UNRECORDED_KEPT`] taken after it, which a standby may be receiving or
/// about to report. With nothing recorded, only the newest are kept.
pub fn home_prune(cuts: &[String], recorded: Option<&str>) -> Vec<String> {
    let sorted = sorted_cuts(cuts.iter().cloned());
    let pinned = recorded.and_then(parse_cut_name);
    let newer: Vec<&String> = sorted
        .iter()
        .filter(|name| match (parse_cut_name(name), pinned) {
            (Some(cut), Some(pinned)) => cut > pinned,
            _ => true,
        })
        .collect();
    let keep_newer: BTreeSet<&String> = newer.iter().rev().take(UNRECORDED_KEPT).copied().collect();
    sorted
        .iter()
        .filter(|name| Some(name.as_str()) != recorded && !keep_newer.contains(name))
        .cloned()
        .collect()
}

/// How many cuts newer than the recorded one each side keeps.
pub const UNRECORDED_KEPT: usize = 2;

/// Which of the standby's whole cuts (those with receipts) to delete. The
/// one the leader recorded stays, with the newest [`UNRECORDED_KEPT`]
/// after it. Until the current generation has a recorded cut, the newest
/// cut of any earlier generation stays too: it's this node's only copy
/// while a re-seed runs. `pinned`, the app's newest whole cut of any
/// generation when this node holds it ([`super::node::StandbyOrder::keep_cut`]),
/// always stays: it's the copy a failover would use.
pub fn standby_prune(
    whole: &[String],
    recorded: Option<&str>,
    generation: u64,
    pinned: Option<&str>,
) -> Vec<String> {
    let sorted = sorted_cuts(whole.iter().cloned());
    let mut keep: BTreeSet<String> = BTreeSet::new();
    keep.extend(recorded.into_iter().chain(pinned).map(str::to_string));
    let pinned = recorded.and_then(parse_cut_name);
    sorted
        .iter()
        .filter(|name| {
            parse_cut_name(name)
                .is_some_and(|cut| cut.0 == generation && pinned.is_none_or(|pinned| cut > pinned))
        })
        .rev()
        .take(UNRECORDED_KEPT)
        .for_each(|name| {
            keep.insert(name.clone());
        });
    if recorded.is_none()
        && let Some(older) = sorted
            .iter()
            .rev()
            .find(|name| parse_cut_name(name).is_some_and(|cut| cut.0 < generation))
    {
        keep.insert(older.clone());
    }
    sorted
        .into_iter()
        .filter(|name| !keep.contains(name))
        .collect()
}

/// Delete everything under `dir`: every subvolume (a cut), then the plain
/// directories and files around them, then `dir` itself.
fn remove_tree(dir: &Path) -> Result<(), CopyError> {
    if !dir.exists() {
        return Ok(());
    }
    for name in entries(dir)? {
        let path = dir.join(&name);
        let meta = std::fs::symlink_metadata(&path)?;
        if !meta.is_dir() {
            std::fs::remove_file(&path)?;
        } else if parse_cut_name(&name).is_some() && is_subvolume(&path) {
            delete_subvolume(&path)?;
        } else {
            remove_tree(&path)?;
        }
    }
    std::fs::remove_dir(dir)?;
    Ok(())
}

/// Whether `path` is a Btrfs subvolume: its inode is 256. A plain directory
/// a test stands in for one isn't.
fn is_subvolume(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    crate::grill::btrfs::is_btrfs(path)
        && std::fs::metadata(path).is_ok_and(|meta| meta.ino() == 256)
}

/// The apps with anything under `root` (`.standby-cuts` or `.standby`):
/// `{root}/{namespace}/{app}`.
fn apps_under(root: &Path) -> io::Result<Vec<(String, String)>> {
    let mut apps = Vec::new();
    for namespace in entries(root)? {
        let dir = root.join(&namespace);
        if !dir.is_dir() {
            continue;
        }
        for app in entries(&dir)? {
            if dir.join(&app).is_dir() {
                apps.push((namespace.clone(), app));
            }
        }
    }
    apps.sort();
    Ok(apps)
}

/// Delete a subvolume, or a plain directory a test stands in for one.
fn delete_subvolume(path: &Path) -> Result<(), CopyError> {
    if !path.exists() {
        return Ok(());
    }
    if !is_subvolume(path) {
        return remove_tree(path);
    }
    crate::grill::btrfs::run_btrfs(&crate::grill::snapshot::subvolume_delete_args(path))
        .map_err(CopyError::Btrfs)
}

/// Flush every dirty page of the filesystem holding `path` to disk.
#[cfg(target_os = "linux")]
fn sync_filesystem(path: &Path) -> io::Result<()> {
    let directory = std::fs::File::open(path)?;
    nix::unistd::syncfs(&directory).map_err(io::Error::from)
}

/// Flush every dirty page to disk. macOS has no per-filesystem sync.
#[cfg(not(target_os = "linux"))]
fn sync_filesystem(_path: &Path) -> io::Result<()> {
    nix::unistd::sync();
    Ok(())
}

fn sync_dir(path: &Path) -> io::Result<()> {
    std::fs::File::open(path)?.sync_all()
}

/// The names of the entries in `dir`, or none when it doesn't exist.
fn entries(dir: &Path) -> io::Result<Vec<String>> {
    Ok(listing(dir)?.0)
}

/// The names of the entries in `dir` (none when it doesn't exist), and how
/// many more the directory has that couldn't be read. A caller about to
/// delete what the names don't account for needs the second number: an
/// entry it never saw isn't an entry that isn't there.
fn listing(dir: &Path) -> io::Result<(Vec<String>, usize)> {
    let read = match std::fs::read_dir(dir) {
        Ok(read) => read,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        Err(error) => return Err(error),
    };
    let mut names = Vec::new();
    let mut unread = 0;
    for entry in read {
        match entry {
            Ok(entry) => names.extend(entry.file_name().into_string().ok()),
            Err(_) => unread += 1,
        }
    }
    Ok((names, unread))
}

/// The home's cuts of its apps' volumes.
#[derive(Debug, Clone)]
pub struct HomeCuts {
    volumes_dir: PathBuf,
}

impl HomeCuts {
    /// The cuts under `volumes_dir`.
    pub fn new(volumes_dir: impl Into<PathBuf>) -> Self {
        Self {
            volumes_dir: volumes_dir.into(),
        }
    }

    /// The volumes directory the cuts live under.
    pub fn root(&self) -> &Path {
        &self.volumes_dir
    }

    fn volume_dir(&self, namespace: &str, app: &str, volume: &str) -> PathBuf {
        self.volumes_dir
            .join(CUTS_DIR)
            .join(namespace)
            .join(app)
            .join(volume_slug(volume))
    }

    /// Where `volume`'s copy in cut `name` is.
    pub fn path(
        &self,
        namespace: &str,
        app: &str,
        volume: &str,
        name: &str,
    ) -> Result<PathBuf, CopyError> {
        require_plain("namespace", namespace)?;
        require_plain("app", app)?;
        require_cut_name(name)?;
        Ok(self.volume_dir(namespace, app, volume).join(name))
    }

    /// Take cut `name` of every volume in `volumes`, one after the other.
    /// Each must be one of the app's managed volumes, provisioned as a Btrfs
    /// subvolume. A cut that fails part-way leaves what it took for the
    /// prune.
    pub fn take(
        &self,
        namespace: &str,
        app: &str,
        volumes: &[String],
        name: &str,
    ) -> Result<TakenVolumes, CopyError> {
        let manager = crate::grill::volume::VolumeManager::new(&self.volumes_dir);
        let mut taken = TakenVolumes::default();
        for volume in volumes {
            let live = crate::grill::volume::managed_host_path(
                &self.volumes_dir,
                namespace,
                app,
                Path::new(volume),
            )
            .map_err(|error| CopyError::Invalid(error.to_string()))?;
            if std::fs::symlink_metadata(&live).is_ok_and(|meta| meta.file_type().is_symlink()) {
                return Err(CopyError::Invalid(format!("volume {volume} is a symlink")));
            }
            if manager.backend_of(&live) != Some(crate::grill::btrfs::VolumeBackend::BtrfsSubvolume)
            {
                return Err(CopyError::NotBtrfs(volume.clone()));
            }
            let identity = manager
                .identity_of(&live)
                .map_err(|error| CopyError::Invalid(error.to_string()))?;
            taken.ids.insert(volume.clone(), identity);
            if let Some(owner) = manager
                .owner_of(&live)
                .map_err(|error| CopyError::Invalid(error.to_string()))?
            {
                taken.owners.insert(volume.clone(), owner);
            }
            let dest = self.path(namespace, app, volume, name)?;
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            crate::grill::btrfs::run_btrfs(&crate::grill::snapshot::snapshot_create_args(
                &live, &dest, true,
            ))
            .map_err(CopyError::Btrfs)?;
        }
        Ok(taken)
    }

    fn taken_path(&self, namespace: &str, app: &str, name: &str) -> Result<PathBuf, CopyError> {
        require_plain("namespace", namespace)?;
        require_plain("app", app)?;
        require_cut_name(name)?;
        Ok(self
            .volumes_dir
            .join(CUTS_DIR)
            .join(namespace)
            .join(app)
            .join(format!("{name}.taken.json")))
    }

    /// Record that cut `name` is taken whole, at `taken_at_unix_ms`, of the
    /// volumes `volumes` names.
    pub fn mark_taken(
        &self,
        namespace: &str,
        app: &str,
        name: &str,
        taken_at_unix_ms: u64,
        volumes: &TakenVolumes,
    ) -> Result<(), CopyError> {
        let path = self.taken_path(namespace, app, name)?;
        let json = serde_json::to_vec(&TakenCut {
            name: name.to_string(),
            taken_at_unix_ms,
            volume_ids: volumes.ids.clone(),
            volume_owners: volumes.owners.clone(),
        })
        .map_err(io::Error::other)?;
        crate::sesame::identity::atomic_write(&path, &json)?;
        Ok(())
    }

    /// The newest whole cut of `generation` the leader hasn't recorded
    /// (later than `recorded` in the sequence) that was taken at or after
    /// `not_before_unix_ms`: what a standby retrying a copy gets again,
    /// rather than a new cut each time.
    pub fn reusable(
        &self,
        namespace: &str,
        app: &str,
        volumes: &[String],
        generation: u64,
        recorded: Option<u64>,
        not_before_unix_ms: u64,
    ) -> Option<TakenCut> {
        let first = volumes.first()?;
        let names = self.names(namespace, app, first).ok()?;
        let newest = names.into_iter().rev().find(|name| {
            parse_cut_name(name).is_some_and(|(cut_generation, sequence)| {
                cut_generation == generation && recorded.is_none_or(|recorded| sequence > recorded)
            })
        })?;
        let bytes = std::fs::read(self.taken_path(namespace, app, &newest).ok()?).ok()?;
        let taken: TakenCut = serde_json::from_slice(&bytes).ok()?;
        let whole = volumes.iter().all(|volume| {
            self.path(namespace, app, volume, &newest)
                .is_ok_and(|path| path.is_dir())
        });
        (whole && taken.name == newest && taken.taken_at_unix_ms >= not_before_unix_ms)
            .then_some(taken)
    }

    /// The sequence the next cut of `generation` takes: one past both the
    /// cut the leader recorded (`recorded`, of this generation) and any cut
    /// of the generation already here, so a cut the standby never finished
    /// isn't named twice.
    pub fn next_sequence(
        &self,
        namespace: &str,
        app: &str,
        volumes: &[String],
        generation: u64,
        recorded: Option<u64>,
    ) -> io::Result<u64> {
        let mut highest = recorded.unwrap_or(0);
        for volume in volumes {
            for name in self.names(namespace, app, volume)? {
                if let Some((cut_generation, sequence)) = parse_cut_name(&name)
                    && cut_generation == generation
                {
                    highest = highest.max(sequence);
                }
            }
        }
        Ok(highest + 1)
    }

    /// Every app with cuts here.
    pub fn apps(&self) -> io::Result<Vec<(String, String)>> {
        apps_under(&self.volumes_dir.join(CUTS_DIR))
    }

    /// Delete every cut of `app` here: the node is no longer its home.
    pub fn forget(&self, namespace: &str, app: &str) -> Result<(), CopyError> {
        require_plain("namespace", namespace)?;
        require_plain("app", app)?;
        remove_tree(&self.volumes_dir.join(CUTS_DIR).join(namespace).join(app))
    }

    /// The cuts of `volume` here, in the order they were taken.
    pub fn names(&self, namespace: &str, app: &str, volume: &str) -> io::Result<Vec<String>> {
        Ok(sorted_cuts(entries(
            &self.volume_dir(namespace, app, volume),
        )?))
    }

    /// The argv of `btrfs send` for `volume`'s copy in cut `name`, against
    /// `parent` when there is one: every path checked to exist first.
    pub fn send_args(
        &self,
        namespace: &str,
        app: &str,
        volume: &str,
        name: &str,
        parent: Option<&str>,
    ) -> Result<Vec<String>, CopyError> {
        let cut = self.path(namespace, app, volume, name)?;
        if !cut.is_dir() {
            return Err(CopyError::Missing(format!("cut {name} of {volume}")));
        }
        let mut args = vec!["send".to_string()];
        if let Some(parent) = parent {
            let parent_path = self.path(namespace, app, volume, parent)?;
            if !parent_path.is_dir() {
                return Err(CopyError::MissingParent(format!("{parent} of {volume}")));
            }
            args.push("-p".to_string());
            args.push(parent_path.to_string_lossy().into_owned());
        }
        args.push(cut.to_string_lossy().into_owned());
        Ok(args)
    }

    /// The argv of `btrfs send` for `volume`'s copy in cut `name`, against
    /// a parent at `parent`, which isn't one of this node's own cuts: the
    /// cut a failover activated, which this node, the new home, received as
    /// the standby ([`HeldCuts::path`]). Both paths checked to exist first.
    pub fn send_args_against(
        &self,
        namespace: &str,
        app: &str,
        volume: &str,
        name: &str,
        parent: &Path,
    ) -> Result<Vec<String>, CopyError> {
        let cut = self.path(namespace, app, volume, name)?;
        if !cut.is_dir() {
            return Err(CopyError::Missing(format!("cut {name} of {volume}")));
        }
        if !parent.is_dir() {
            return Err(CopyError::MissingParent(format!(
                "{} of {volume}",
                parent.display()
            )));
        }
        Ok(vec![
            "send".to_string(),
            "-p".to_string(),
            parent.to_string_lossy().into_owned(),
            cut.to_string_lossy().into_owned(),
        ])
    }

    /// Delete every cut of the app's `volumes` that [`home_prune`] says to,
    /// given the cut the leader recorded. Returns what it deleted.
    pub fn prune(
        &self,
        namespace: &str,
        app: &str,
        volumes: &[String],
        recorded: Option<&str>,
    ) -> Result<Vec<PathBuf>, CopyError> {
        let mut removed = Vec::new();
        for volume in volumes {
            let names = self.names(namespace, app, volume)?;
            for name in home_prune(&names, recorded) {
                let path = self.path(namespace, app, volume, &name)?;
                delete_subvolume(&path)?;
                let taken = self.taken_path(namespace, app, &name)?;
                if taken.exists() {
                    std::fs::remove_file(&taken)?;
                }
                removed.push(path);
            }
        }
        Ok(removed)
    }
}

/// What a standby wrote once every volume of a cut was received whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeldReceipt {
    /// [`RECEIPT_SCHEMA`].
    pub schema: u32,
    /// The cut's name.
    pub name: String,
    /// The assignment's generation it was received for.
    pub generation: u64,
    /// Its place in the generation's cuts.
    pub sequence: u64,
    /// When the home took it, on the home's clock.
    pub taken_at_unix_ms: u64,
    /// The replica's ownership epoch on the home when it took it.
    pub epoch: u64,
    /// The home it came from.
    pub home: String,
    /// Each volume, its stream's SHA-256 (hex) and length.
    pub volumes: Vec<ReceivedVolume>,
}

/// One volume of a received cut.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceivedVolume {
    /// Its mount path.
    pub volume: String,
    /// The stream's SHA-256, hex.
    pub sha256: String,
    /// The stream's length.
    pub bytes: u64,
    /// The cut it was sent against, if it was incremental.
    pub parent: Option<String>,
    /// The volume's identity on the home when it was cut
    /// ([`crate::grill::volume::VolumeManager::identity_of`]).
    pub identity: String,
    /// The container user the home had last handed the volume to when it
    /// was cut ([`crate::grill::volume::VolumeManager::owner_of`]); `None`
    /// for one never handed over. A failover's live volume is recorded with
    /// it, so its first start keeps the owners the receive kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<crate::grill::volume::VolumeOwner>,
}

impl HeldReceipt {
    /// The bytes received, across every volume.
    pub fn bytes(&self) -> u64 {
        self.volumes.iter().map(|volume| volume.bytes).sum()
    }
}

/// What [`HeldCuts::prune`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pruned {
    /// The receipts and cut directories it deleted.
    pub removed: Vec<PathBuf>,
    /// Why it deleted nothing: each receipt, volume or directory of the app
    /// it couldn't read or judge, by path. Empty when it pruned.
    pub unjudged: Vec<String>,
}

/// What a look at an app's received cuts found.
struct Look {
    /// The whole cuts, in the order they were taken.
    whole: Vec<HeldReceipt>,
    /// Each receipt or directory that couldn't be read or judged, by path,
    /// with the reason.
    unjudged: Vec<String>,
}

/// The standby's received cuts.
#[derive(Debug, Clone)]
pub struct HeldCuts {
    volumes_dir: PathBuf,
}

impl HeldCuts {
    /// The cuts under `volumes_dir`.
    pub fn new(volumes_dir: impl Into<PathBuf>) -> Self {
        Self {
            volumes_dir: volumes_dir.into(),
        }
    }

    fn app_dir(&self, namespace: &str, app: &str) -> Result<PathBuf, CopyError> {
        require_plain("namespace", namespace)?;
        require_plain("app", app)?;
        Ok(self.volumes_dir.join(HELD_DIR).join(namespace).join(app))
    }

    fn volume_dir(&self, namespace: &str, app: &str, volume: &str) -> Result<PathBuf, CopyError> {
        Ok(self.app_dir(namespace, app)?.join(volume_slug(volume)))
    }

    /// The directory `volume`'s copy in cut `name` is received into.
    fn cut_dir(
        &self,
        namespace: &str,
        app: &str,
        volume: &str,
        name: &str,
    ) -> Result<PathBuf, CopyError> {
        require_cut_name(name)?;
        Ok(self.volume_dir(namespace, app, volume)?.join(name))
    }

    /// Where `volume`'s copy in cut `name` is, once received.
    pub fn path(
        &self,
        namespace: &str,
        app: &str,
        volume: &str,
        name: &str,
    ) -> Result<PathBuf, CopyError> {
        Ok(self.cut_dir(namespace, app, volume, name)?.join(name))
    }

    fn receipt_path(&self, namespace: &str, app: &str, name: &str) -> Result<PathBuf, CopyError> {
        require_cut_name(name)?;
        Ok(self
            .app_dir(namespace, app)?
            .join(format!("{name}.receipt.json")))
    }

    /// Make `.standby` itself root's alone (`0700`). A received cut holds
    /// whatever the home's volume holds, setuid files, device nodes and
    /// capability attributes included, and nobody else on the standby has
    /// any business reaching them before a failover makes them a volume.
    fn close_root(&self) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            self.volumes_dir.join(HELD_DIR),
            std::fs::Permissions::from_mode(0o700),
        )
    }

    /// Every app with received cuts here.
    pub fn apps(&self) -> io::Result<Vec<(String, String)>> {
        apps_under(&self.volumes_dir.join(HELD_DIR))
    }

    /// Delete every cut of `app` here, receipts first: the node no longer
    /// holds its standby.
    pub fn forget(&self, namespace: &str, app: &str) -> Result<(), CopyError> {
        let dir = self.app_dir(namespace, app)?;
        for name in entries(&dir)? {
            if name.ends_with(".receipt.json") {
                std::fs::remove_file(dir.join(name))?;
            }
        }
        remove_tree(&dir)
    }

    /// Delete `volume`'s copy in cut `name` and its directory, whatever a
    /// receive left there.
    fn clear_cut(
        &self,
        namespace: &str,
        app: &str,
        volume: &str,
        name: &str,
    ) -> Result<(), CopyError> {
        let dir = self.cut_dir(namespace, app, volume, name)?;
        for entry in entries(&dir)? {
            let path = dir.join(entry);
            if path.is_dir() {
                delete_subvolume(&path)?;
            } else {
                std::fs::remove_file(&path)?;
            }
        }
        if dir.exists() {
            std::fs::remove_dir(&dir)?;
        }
        Ok(())
    }

    /// Receive `volume`'s copy in cut `name` from the framed `stream`, with
    /// `btrfs receive`, into the cut's own directory. It's there once the
    /// stream checks out and the subvolume of that name exists; anything
    /// else clears the directory. A cut a receipt already names is never
    /// received again.
    pub fn receive(
        &self,
        namespace: &str,
        app: &str,
        volume: &str,
        name: &str,
        stream: impl Read,
    ) -> Result<super::frame::Checked, CopyError> {
        if self
            .whole(namespace, app)?
            .iter()
            .any(|receipt| receipt.name == name)
        {
            return Err(CopyError::Invalid(format!(
                "cut {name} of {volume} is already here"
            )));
        }
        // What an earlier, interrupted receive of this cut left.
        self.clear_cut(namespace, app, volume, name)?;
        let dir = self.cut_dir(namespace, app, volume, name)?;
        std::fs::create_dir_all(&dir)?;
        self.close_root()?;
        let received = receive_into(&dir, stream).and_then(|checked| {
            if self.path(namespace, app, volume, name)?.is_dir() {
                Ok(checked)
            } else {
                Err(CopyError::Missing(format!(
                    "the received subvolume {name} (the stream named another)"
                )))
            }
        });
        match received {
            Ok(checked) => {
                // `btrfs receive` writes through the page cache: the cut's
                // data must be on disk before any receipt can name it.
                sync_filesystem(&self.path(namespace, app, volume, name)?)?;
                sync_dir(&dir)?;
                if let Some(parent) = dir.parent() {
                    sync_dir(parent)?;
                }
                Ok(checked)
            }
            Err(error) => {
                let _ = self.clear_cut(namespace, app, volume, name);
                Err(error)
            }
        }
    }

    /// Write cut `receipt`, durably: from here the cut counts.
    pub fn write_receipt(
        &self,
        namespace: &str,
        app: &str,
        receipt: &HeldReceipt,
    ) -> Result<(), CopyError> {
        for volume in &receipt.volumes {
            if !self
                .path(namespace, app, &volume.volume, &receipt.name)?
                .is_dir()
            {
                return Err(CopyError::Missing(format!(
                    "cut {} of {}",
                    receipt.name, volume.volume
                )));
            }
        }
        let path = self.receipt_path(namespace, app, &receipt.name)?;
        let json = serde_json::to_vec_pretty(receipt).map_err(io::Error::other)?;
        crate::sesame::identity::atomic_write(&path, &json)?;
        Ok(())
    }

    /// Every whole cut of the app here: a receipt whose volumes are all in
    /// place, in the order they were taken. A receipt that can't be read or
    /// judged is no cut to copy against or fail over to, and it isn't a
    /// missing receipt either: [`HeldCuts::prune`] tells the two apart.
    pub fn whole(&self, namespace: &str, app: &str) -> Result<Vec<HeldReceipt>, CopyError> {
        Ok(self.look(namespace, app)?.whole)
    }

    /// Read every receipt of the app: the whole cuts, and what couldn't be
    /// read or judged.
    fn look(&self, namespace: &str, app: &str) -> Result<Look, CopyError> {
        let dir = self.app_dir(namespace, app)?;
        let (names, unread) = listing(&dir)?;
        let mut look = Look {
            whole: Vec::new(),
            unjudged: Vec::new(),
        };
        if unread > 0 {
            look.unjudged.push(unlisted(&dir, unread));
        }
        for name in names {
            let Some(cut) = name.strip_suffix(".receipt.json") else {
                continue;
            };
            if parse_cut_name(cut).is_none() {
                continue;
            }
            let path = dir.join(&name);
            match self.judge(namespace, app, cut, &path) {
                Ok(Some(receipt)) => look.whole.push(receipt),
                // Read and understood, with a volume that isn't there.
                Ok(None) => {}
                Err(reason) => look.unjudged.push(format!("{} {reason}", path.display())),
            }
        }
        look.whole
            .sort_by_key(|receipt| parse_cut_name(&receipt.name));
        Ok(look)
    }

    /// The receipt of `cut` at `path` if the cut is whole, `None` if one of
    /// its volumes isn't there, and the reason if the receipt can't be read
    /// or decoded, names another cut, or names a volume that can't be looked
    /// at. Only "not there" says a volume is missing: any other failure of
    /// the `stat` says nothing about the volume.
    fn judge(
        &self,
        namespace: &str,
        app: &str,
        cut: &str,
        path: &Path,
    ) -> Result<Option<HeldReceipt>, String> {
        let bytes = std::fs::read(path).map_err(|error| format!("can't be read: {error}"))?;
        let receipt: HeldReceipt = serde_json::from_slice(&bytes).map_err(|error| {
            let found = serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .and_then(|value| value.get("schema").and_then(serde_json::Value::as_u64));
            match found {
                Some(schema) => format!(
                    "doesn't decode (its schema is {schema}, this Bun reads {RECEIPT_SCHEMA}): {error}"
                ),
                None => format!("doesn't decode: {error}"),
            }
        })?;
        if receipt.name != cut {
            return Err(format!("names the cut {:?}", receipt.name));
        }
        for volume in &receipt.volumes {
            let place = self
                .path(namespace, app, &volume.volume, cut)
                .map_err(|error| format!("names a volume that can't be placed: {error}"))?;
            match std::fs::metadata(&place) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return Ok(None),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => {
                    return Err(format!(
                        "names the volume {}, and {} can't be looked at: {error}",
                        volume.volume,
                        place.display()
                    ));
                }
            }
        }
        Ok(Some(receipt))
    }

    /// Delete the cuts [`standby_prune`] says to, and every received volume
    /// no receipt names (a crash before its receipt).
    ///
    /// Three things it never does. It deletes nothing of the app in a pass
    /// where any receipt, volume or directory entry of the app couldn't be
    /// read or judged ([`Pruned::unjudged`] says which): "no receipt" is
    /// only known when every receipt was read, and the volumes of one that
    /// can't be read may be the only copy left. It never deletes the
    /// `recorded` cut or the `pinned` one, whatever their receipts say. And
    /// receipts go first, so a crash part-way leaves no receipt naming a
    /// missing volume.
    pub fn prune(
        &self,
        namespace: &str,
        app: &str,
        volumes: &[String],
        recorded: Option<&str>,
        generation: u64,
        pinned: Option<&str>,
    ) -> Result<Pruned, CopyError> {
        let Look {
            whole,
            mut unjudged,
        } = self.look(namespace, app)?;
        let mut received = Vec::new();
        for volume in volumes {
            let dir = self.volume_dir(namespace, app, volume)?;
            let (cuts, unread) = listing(&dir)?;
            if unread > 0 {
                unjudged.push(unlisted(&dir, unread));
            }
            received.push((volume, dir, sorted_cuts(cuts)));
        }
        if !unjudged.is_empty() {
            return Ok(Pruned {
                removed: Vec::new(),
                unjudged,
            });
        }
        let names: Vec<String> = whole.iter().map(|receipt| receipt.name.clone()).collect();
        let drop: BTreeSet<String> = standby_prune(&names, recorded, generation, pinned)
            .into_iter()
            .collect();
        let kept: BTreeSet<&str> = names
            .iter()
            .filter(|name| !drop.contains(*name))
            .map(String::as_str)
            .chain(recorded)
            .chain(pinned)
            .collect();
        let mut removed = Vec::new();
        for name in &drop {
            let receipt = self.receipt_path(namespace, app, name)?;
            std::fs::remove_file(&receipt)?;
            removed.push(receipt);
        }
        if !drop.is_empty() {
            sync_dir(&self.app_dir(namespace, app)?)?;
        }
        for (volume, dir, cuts) in received {
            for name in cuts {
                if kept.contains(name.as_str()) {
                    continue;
                }
                self.clear_cut(namespace, app, volume, &name)?;
                removed.push(dir.join(&name));
            }
        }
        Ok(Pruned {
            removed,
            unjudged: Vec::new(),
        })
    }
}

/// How [`Pruned::unjudged`] names entries of `dir` that couldn't be listed.
fn unlisted(dir: &Path, unread: usize) -> String {
    format!(
        "{} has {unread} entries that can't be listed",
        dir.display()
    )
}

/// The argv of `btrfs receive` into `dir`, confined to it with `--chroot`:
/// a stream from the home can name paths, and must not write outside the
/// cut's own directory.
pub fn receive_args(dir: &Path) -> Vec<String> {
    vec![
        "receive".to_string(),
        "--chroot".to_string(),
        dir.to_string_lossy().into_owned(),
    ]
}

/// Run `btrfs receive` into `dir`, feeding it the deframed `stream`, and
/// check the stream once it ends. The receive is killed if the stream fails
/// part-way. When the receive itself gives up first (the feed then fails
/// with a broken pipe), its own error is the one reported.
fn receive_into(dir: &Path, stream: impl Read) -> Result<super::frame::Checked, CopyError> {
    let mut child = Command::new("btrfs")
        .args(receive_args(dir))
        // btrfs-progs' own words: the worker reads them for a missing parent.
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| CopyError::Btrfs(format!("failed to run btrfs receive: {error}")))?;
    let mut deframer = super::frame::Deframer::new(stream);
    let fed = match child.stdin.take() {
        Some(mut stdin) => io::copy(&mut deframer, &mut stdin)
            .and_then(|_| stdin.flush())
            .map(|()| drop(stdin)),
        None => Err(io::Error::other("btrfs receive has no stdin")),
    };
    let receive_gave_up = matches!(&fed, Err(error) if error.kind() == io::ErrorKind::BrokenPipe);
    let checked = fed
        .map_err(CopyError::from)
        .and_then(|()| Ok(deframer.finish()?));
    if checked.is_err() && !receive_gave_up {
        let _ = child.kill();
    }
    let output = child.wait_with_output()?;
    if !output.status.success() && (checked.is_ok() || receive_gave_up) {
        return Err(CopyError::Btrfs(format!(
            "btrfs receive failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    checked
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| (*name).to_string()).collect()
    }

    #[test]
    fn cut_names_read_back_and_refuse_anything_else() {
        assert_eq!(cut_name(3, 12), "g3-12");
        assert_eq!(parse_cut_name("g3-12"), Some((3, 12)));
        for bad in [
            "", "g", "g-1", "g1-", "3-1", "g1-x", "g01-2", "g1-2/..", "../g1-2", "g1-2-3",
        ] {
            assert_eq!(parse_cut_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn cuts_sort_by_generation_then_time() {
        assert_eq!(
            sorted_cuts(names(&["g2-5", "g1-900", "junk", "g1-10", "g10-1"])),
            names(&["g1-10", "g1-900", "g2-5", "g10-1"])
        );
    }

    #[test]
    fn the_home_keeps_the_recorded_parent_and_the_newest_after_it() {
        let cuts = names(&["g1-1", "g1-2", "g1-3", "g1-4", "g1-5"]);
        assert_eq!(home_prune(&cuts, Some("g1-2")), names(&["g1-1", "g1-3"]));
        // The pinned parent survives however many newer cuts pile up.
        assert!(!home_prune(&cuts, Some("g1-1")).contains(&"g1-1".to_string()));
        // Nothing recorded: the newest two.
        assert_eq!(home_prune(&cuts, None), names(&["g1-1", "g1-2", "g1-3"]));
        // A recorded cut the home no longer has pins nothing else.
        assert_eq!(
            home_prune(&cuts, Some("g1-9")),
            names(&["g1-1", "g1-2", "g1-3", "g1-4", "g1-5"])
        );
    }

    #[test]
    fn the_standby_keeps_the_recorded_cut_and_an_old_one_while_reseeding() {
        let whole = names(&["g1-1", "g1-2", "g2-3", "g2-4", "g2-5"]);
        assert_eq!(
            standby_prune(&whole, Some("g2-4"), 2, None),
            names(&["g1-1", "g1-2", "g2-3"])
        );
        // Generation 2 has nothing recorded yet: keep its newest two and
        // generation 1's newest, the last good copy.
        assert_eq!(
            standby_prune(&whole, None, 2, None),
            names(&["g1-1", "g2-3"])
        );
        // A new generation with nothing received keeps the old copy.
        assert_eq!(
            standby_prune(&names(&["g1-1", "g1-2"]), None, 3, None),
            names(&["g1-1"])
        );
    }

    /// Follow-up to #3288: the same node re-assigned twice before the
    /// newer generations record anything holds g1-5, the app's last whole
    /// cut, and unrecorded g2 cuts. Without the pin, "the newest older
    /// cut" would be a g2 one and g1-5 would go; with it, g1-5 stays.
    #[test]
    fn the_last_whole_cut_stays_whatever_generation_it_is_of() {
        let whole = names(&["g1-4", "g1-5", "g2-1", "g2-2", "g3-1"]);
        assert_eq!(
            standby_prune(&whole, None, 3, None),
            names(&["g1-4", "g1-5", "g2-1"])
        );
        assert_eq!(
            standby_prune(&whole, None, 3, Some("g1-5")),
            names(&["g1-4", "g2-1"])
        );
    }

    #[test]
    fn a_nearly_full_filesystem_takes_and_receives_no_cut() {
        let gib = 1u64 << 30;
        assert!(floor_refusal(4 * gib, 100 * gib).is_some());
        assert_eq!(floor_refusal(6 * gib, 100 * gib), None);
        // The reserve is capped on a large disk.
        assert_eq!(floor_refusal(11 * gib, 1000 * gib), None);
        assert!(floor_refusal(9 * gib, 1000 * gib).is_some());
        let refusal = floor_refusal(gib, 100 * gib).unwrap();
        assert!(refusal.contains("1024 MiB free"), "{refusal}");
    }

    /// Review of #3268: a standby retrying a copy gets the cut it was
    /// sent before, while it's recent, rather than a new one each time.
    #[test]
    fn a_retry_reuses_the_newest_unrecorded_whole_cut() {
        let root = tempfile::tempdir().unwrap();
        let cuts = HomeCuts::new(root.path());
        let volumes = vec!["/data".to_string()];
        for name in ["g1-1", "g1-2"] {
            std::fs::create_dir_all(cuts.path("default", "db", "/data", name).unwrap()).unwrap();
        }
        // Not marked taken (a cut that failed part-way): never reused.
        assert_eq!(
            cuts.reusable("default", "db", &volumes, 1, Some(1), 0),
            None
        );
        // The container user each volume was last handed to goes with the
        // cut, so a failover onto it keeps the files' owners (#2114).
        let owner = crate::grill::volume::VolumeOwner {
            uid: 2_000_000_999,
            gid: 2_000_000_999,
        };
        let taken = TakenVolumes {
            ids: BTreeMap::from([("/data".to_string(), "vol-a".to_string())]),
            owners: BTreeMap::from([("/data".to_string(), owner)]),
        };
        cuts.mark_taken("default", "db", "g1-2", 5_000, &taken)
            .unwrap();
        assert_eq!(
            cuts.reusable("default", "db", &volumes, 1, Some(1), 4_000),
            Some(TakenCut {
                name: "g1-2".into(),
                taken_at_unix_ms: 5_000,
                volume_ids: taken.ids.clone(),
                volume_owners: taken.owners.clone(),
            })
        );
        // Recorded already, too old, or another generation: not reused.
        assert_eq!(
            cuts.reusable("default", "db", &volumes, 1, Some(2), 0),
            None
        );
        assert_eq!(
            cuts.reusable("default", "db", &volumes, 1, Some(1), 6_000),
            None
        );
        assert_eq!(cuts.reusable("default", "db", &volumes, 2, None, 0), None);
        // The prune takes its mark with it.
        cuts.prune("default", "db", &volumes, Some("g1-1")).unwrap();
        cuts.prune("default", "db", &volumes, Some("g1-9")).unwrap();
        assert!(!cuts.taken_path("default", "db", "g1-2").unwrap().exists());
    }

    #[test]
    fn the_received_copies_are_root_s_alone() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let held = HeldCuts::new(root.path());
        // No `btrfs` on the test machine, or no stream: the receive fails,
        // but only after the directory is closed.
        let _ = held.receive("default", "db", "/data", "g1-1", &b""[..]);
        let mode = std::fs::metadata(root.path().join(HELD_DIR))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn a_receive_is_confined_to_its_cut_directory() {
        assert_eq!(
            receive_args(Path::new("/v/.standby/default/db/data/g1-1")),
            ["receive", "--chroot", "/v/.standby/default/db/data/g1-1"]
        );
    }

    #[test]
    fn paths_refuse_names_that_could_leave_their_directory() {
        let cuts = HomeCuts::new("/v");
        assert!(cuts.path("default", "db", "/data", "../x").is_err());
        assert!(cuts.path("..", "db", "/data", "g1-1").is_err());
        assert!(cuts.path("default", "a/b", "/data", "g1-1").is_err());
        assert_eq!(
            cuts.path("default", "db", "/var/lib/data", "g1-1").unwrap(),
            PathBuf::from("/v/.standby-cuts/default/db/var%2Flib%2Fdata/g1-1")
        );
        let held = HeldCuts::new("/v");
        assert_eq!(
            held.path("default", "db", "/data", "g1-1").unwrap(),
            PathBuf::from("/v/.standby/default/db/data/g1-1/g1-1")
        );
    }

    #[test]
    fn send_args_name_the_parent_only_when_it_is_here() {
        let root = tempfile::tempdir().unwrap();
        let cuts = HomeCuts::new(root.path());
        let cut = cuts.path("default", "db", "/data", "g1-2").unwrap();
        std::fs::create_dir_all(&cut).unwrap();
        let args = cuts
            .send_args("default", "db", "/data", "g1-2", None)
            .unwrap();
        assert_eq!(args, vec!["send".to_string(), cut.display().to_string()]);
        assert!(matches!(
            cuts.send_args("default", "db", "/data", "g1-2", Some("g1-1")),
            Err(CopyError::MissingParent(_))
        ));
        let parent = cuts.path("default", "db", "/data", "g1-1").unwrap();
        std::fs::create_dir_all(&parent).unwrap();
        let args = cuts
            .send_args("default", "db", "/data", "g1-2", Some("g1-1"))
            .unwrap();
        assert_eq!(args[1..3], ["-p".to_string(), parent.display().to_string()]);
        assert!(matches!(
            cuts.send_args("default", "db", "/data", "g1-3", None),
            Err(CopyError::Missing(_))
        ));
    }

    #[test]
    fn forgetting_an_app_takes_every_cut_and_receipt_and_leaves_the_others() {
        let root = tempfile::tempdir().unwrap();
        let held = HeldCuts::new(root.path());
        let home = HomeCuts::new(root.path());
        for app in ["db", "cache"] {
            std::fs::create_dir_all(held.path("default", app, "/data", "g1-1").unwrap()).unwrap();
            std::fs::write(held.receipt_path("default", app, "g1-1").unwrap(), b"{}").unwrap();
            std::fs::create_dir_all(home.path("default", app, "/data", "g1-1").unwrap()).unwrap();
        }
        assert_eq!(
            held.apps().unwrap(),
            vec![
                ("default".to_string(), "cache".to_string()),
                ("default".to_string(), "db".to_string())
            ]
        );
        held.forget("default", "db").unwrap();
        home.forget("default", "db").unwrap();
        assert_eq!(
            held.apps().unwrap(),
            vec![("default".to_string(), "cache".to_string())]
        );
        assert_eq!(
            home.apps().unwrap(),
            vec![("default".to_string(), "cache".to_string())]
        );
        assert!(held.forget("..", "db").is_err());
    }

    #[test]
    fn a_receipt_counts_only_with_every_volume_in_place() {
        let root = tempfile::tempdir().unwrap();
        let held = HeldCuts::new(root.path());
        let receipt = HeldReceipt {
            schema: RECEIPT_SCHEMA,
            name: "g1-5".into(),
            generation: 1,
            sequence: 5,
            taken_at_unix_ms: 5,
            epoch: 0,
            home: "a".into(),
            volumes: vec![ReceivedVolume {
                volume: "/data".into(),
                sha256: "00".into(),
                bytes: 10,
                parent: None,
                identity: "v1".into(),
                owner: None,
            }],
        };
        assert!(matches!(
            held.write_receipt("default", "db", &receipt),
            Err(CopyError::Missing(_))
        ));
        let path = held.path("default", "db", "/data", "g1-5").unwrap();
        std::fs::create_dir_all(&path).unwrap();
        held.write_receipt("default", "db", &receipt).unwrap();
        assert_eq!(held.whole("default", "db").unwrap(), vec![receipt.clone()]);
        std::fs::remove_dir(&path).unwrap();
        assert!(held.whole("default", "db").unwrap().is_empty());
    }

    // -- A receipt this node can't read, or can't judge (#3408) -----------

    /// One whole cut of `default/db`, received and receipted, with a row in
    /// each of `volumes`; each volume's path, and the receipt's.
    fn received_cut(held: &HeldCuts, name: &str, volumes: &[&str]) -> (Vec<PathBuf>, PathBuf) {
        let (generation, sequence) = parse_cut_name(name).unwrap();
        let receipt = HeldReceipt {
            schema: RECEIPT_SCHEMA,
            name: name.to_string(),
            generation,
            sequence,
            taken_at_unix_ms: sequence * 1000,
            epoch: 0,
            home: "home".into(),
            volumes: volumes
                .iter()
                .map(|volume| ReceivedVolume {
                    volume: (*volume).to_string(),
                    sha256: "00".into(),
                    bytes: 10,
                    parent: None,
                    identity: "v1".into(),
                    owner: None,
                })
                .collect(),
        };
        let paths: Vec<PathBuf> = volumes
            .iter()
            .map(|volume| held.path("default", "db", volume, name).unwrap())
            .collect();
        for path in &paths {
            std::fs::create_dir_all(path).unwrap();
            std::fs::write(path.join("row"), b"the only copy").unwrap();
        }
        held.write_receipt("default", "db", &receipt).unwrap();
        (paths, held.receipt_path("default", "db", name).unwrap())
    }

    /// [`received_cut`] with the one volume `/data`.
    fn one_received_cut(held: &HeldCuts, name: &str) -> (PathBuf, PathBuf) {
        let (mut volumes, receipt) = received_cut(held, name, &["/data"]);
        (volumes.remove(0), receipt)
    }

    /// Rewrite a receipt as a later release might: a higher `schema` and a
    /// field this binary's strict type refuses.
    fn rewrite_as_a_later_release(receipt: &Path) -> Vec<u8> {
        let mut later: serde_json::Value =
            serde_json::from_slice(&std::fs::read(receipt).unwrap()).unwrap();
        later["schema"] = serde_json::json!(RECEIPT_SCHEMA + 1);
        later["compression"] = serde_json::json!("zstd");
        let bytes = serde_json::to_vec_pretty(&later).unwrap();
        std::fs::write(receipt, &bytes).unwrap();
        assert!(serde_json::from_slice::<HeldReceipt>(&bytes).is_err());
        bytes
    }

    /// Take every permission off `path`. False under root, which reads and
    /// searches through a mode of `000`: the test has nothing to show then.
    fn lock_out(path: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let locked = if path.is_dir() {
            std::fs::read_dir(path).is_err()
        } else {
            std::fs::read(path).is_err()
        };
        if !locked {
            eprintln!("skipped: root isn't kept out by a mode of 000");
        }
        locked
    }

    /// Give `path` back to its owner, so the temporary directory can go.
    fn let_in(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// The prune is the one the standby runs for a generation with no
    /// recorded cut yet, which keeps this cut when it can read the receipt.
    #[test]
    fn a_prune_keeps_the_volumes_of_a_receipt_this_binary_cannot_decode() {
        let root = tempfile::tempdir().unwrap();
        let held = HeldCuts::new(root.path());
        let (volume, receipt) = one_received_cut(&held, "g1-5");
        // The control: with the receipt readable, this prune keeps the cut.
        held.prune("default", "db", &names(&["/data"]), None, 1, None)
            .unwrap();
        assert!(volume.join("row").is_file(), "the control prune kept it");

        let bytes = rewrite_as_a_later_release(&receipt);
        let _ = held.prune("default", "db", &names(&["/data"]), None, 1, None);
        assert!(
            volume.join("row").is_file(),
            "the prune deleted the received volume of a cut whose receipt it couldn't decode"
        );
        assert_eq!(
            std::fs::read(&receipt).unwrap(),
            bytes,
            "the receipt itself stays as it was"
        );
    }

    /// A receipt that is sound on disk and can't be read right now: a
    /// passing error (too many open files, an I/O error) looks the same to
    /// `std::fs::read` as the permission error that stands in for it here.
    #[test]
    fn a_prune_keeps_the_volumes_of_a_receipt_whose_read_fails() {
        let root = tempfile::tempdir().unwrap();
        let held = HeldCuts::new(root.path());
        let (volume, receipt) = one_received_cut(&held, "g1-5");
        if !lock_out(&receipt) {
            return;
        }
        let _ = held.prune("default", "db", &names(&["/data"]), None, 1, None);
        assert!(
            volume.join("row").is_file(),
            "the prune deleted the received volume of a cut whose receipt it couldn't read"
        );
        assert!(receipt.exists(), "the receipt itself stays");
    }

    /// A receipt that decodes and names another cut isn't this cut's
    /// receipt, and isn't proof that the cut has none.
    #[test]
    fn a_prune_keeps_the_volumes_of_a_receipt_that_names_another_cut() {
        let root = tempfile::tempdir().unwrap();
        let held = HeldCuts::new(root.path());
        let (volume, receipt) = one_received_cut(&held, "g1-5");
        let mut other: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&receipt).unwrap()).unwrap();
        other["name"] = serde_json::json!("g1-6");
        std::fs::write(&receipt, serde_json::to_vec_pretty(&other).unwrap()).unwrap();

        let _ = held.prune("default", "db", &names(&["/data"]), None, 1, None);
        assert!(volume.join("row").is_file());
    }

    /// A receipt of two volumes, one of which can't be looked at (its
    /// directory can't be searched, so the `stat` fails with something other
    /// than "not there"). The cut can't be called whole, and it can't be
    /// called a leftover either: its other volume stays.
    #[test]
    fn a_prune_keeps_a_cut_when_one_of_its_volumes_cannot_be_looked_at() {
        let root = tempfile::tempdir().unwrap();
        let held = HeldCuts::new(root.path());
        let (volumes, _) = received_cut(&held, "g1-5", &["/wal", "/data"]);
        let unsearchable = volumes[1].parent().unwrap().to_path_buf();
        if !lock_out(&unsearchable) {
            let_in(&unsearchable);
            return;
        }
        let _ = held.prune("default", "db", &names(&["/wal", "/data"]), None, 1, None);
        let_in(&unsearchable);
        assert!(
            volumes[0].join("row").is_file(),
            "the prune deleted one volume of a cut because it couldn't look at another"
        );
        assert!(volumes[1].join("row").is_file());
    }

    /// One receipt that can't be read says the node can't tell what this
    /// app's directory holds, so a pass deletes nothing of the app, not even
    /// a cut that is whole and superseded. Once the receipt reads again, the
    /// superseded cut goes as it always did.
    #[test]
    fn a_prune_deletes_nothing_of_an_app_while_one_of_its_receipts_cannot_be_read() {
        let root = tempfile::tempdir().unwrap();
        let held = HeldCuts::new(root.path());
        let cuts: Vec<(PathBuf, PathBuf)> = (1..=5)
            .map(|sequence| one_received_cut(&held, &cut_name(1, sequence)))
            .collect();
        let sound = std::fs::read(&cuts[4].1).unwrap();
        rewrite_as_a_later_release(&cuts[4].1);

        let _ = held.prune("default", "db", &names(&["/data"]), Some("g1-3"), 1, None);
        for (volume, receipt) in &cuts {
            assert!(volume.join("row").is_file(), "{} went", volume.display());
            assert!(receipt.is_file(), "{} went", receipt.display());
        }

        std::fs::write(&cuts[4].1, sound).unwrap();
        held.prune("default", "db", &names(&["/data"]), Some("g1-3"), 1, None)
            .unwrap();
        let left: Vec<bool> = cuts.iter().map(|(volume, _)| volume.exists()).collect();
        assert_eq!(left, [false, false, true, true, true]);
    }

    /// The cut the leader recorded and the cut an order pins are the copies
    /// a failover would use. They stay when their receipt can't be read,
    /// beside a newer cut that is whole.
    #[test]
    fn a_prune_keeps_the_recorded_and_the_pinned_cut_when_their_receipts_cannot_be_read() {
        let root = tempfile::tempdir().unwrap();
        let held = HeldCuts::new(root.path());
        let (pinned, pinned_receipt) = one_received_cut(&held, "g1-4");
        let (recorded, recorded_receipt) = one_received_cut(&held, "g2-1");
        let (newer, _) = one_received_cut(&held, "g2-2");
        rewrite_as_a_later_release(&pinned_receipt);
        rewrite_as_a_later_release(&recorded_receipt);

        let _ = held.prune(
            "default",
            "db",
            &names(&["/data"]),
            Some("g2-1"),
            2,
            Some("g1-4"),
        );
        assert!(pinned.join("row").is_file(), "the pinned cut went");
        assert!(recorded.join("row").is_file(), "the recorded cut went");
        assert!(newer.join("row").is_file());
    }

    /// The same two cuts with no receipt at all, which nothing else in the
    /// directory excuses: a prune that can judge everything still never
    /// takes the recorded cut or the pinned one.
    #[test]
    fn a_prune_never_deletes_the_recorded_or_the_pinned_cut_whatever_its_receipt() {
        let root = tempfile::tempdir().unwrap();
        let held = HeldCuts::new(root.path());
        let (pinned, pinned_receipt) = one_received_cut(&held, "g1-4");
        let (recorded, recorded_receipt) = one_received_cut(&held, "g2-1");
        let (newer, _) = one_received_cut(&held, "g2-2");
        std::fs::remove_file(pinned_receipt).unwrap();
        std::fs::remove_file(recorded_receipt).unwrap();

        held.prune(
            "default",
            "db",
            &names(&["/data"]),
            Some("g2-1"),
            2,
            Some("g1-4"),
        )
        .unwrap();
        assert!(pinned.join("row").is_file(), "the pinned cut went");
        assert!(recorded.join("row").is_file(), "the recorded cut went");
        assert!(newer.join("row").is_file());
    }

    /// What the prune is for, which the rules above mustn't stop: whole
    /// cuts the record has moved past are deleted, receipt and volume.
    #[test]
    fn a_prune_still_deletes_whole_cuts_the_record_has_moved_past() {
        let root = tempfile::tempdir().unwrap();
        let held = HeldCuts::new(root.path());
        let cuts: Vec<(PathBuf, PathBuf)> = (1..=5)
            .map(|sequence| one_received_cut(&held, &cut_name(1, sequence)))
            .collect();
        held.prune("default", "db", &names(&["/data"]), Some("g1-3"), 1, None)
            .unwrap();
        let left: Vec<(bool, bool)> = cuts
            .iter()
            .map(|(volume, receipt)| (volume.exists(), receipt.exists()))
            .collect();
        assert_eq!(
            left,
            [
                (false, false),
                (false, false),
                (true, true),
                (true, true),
                (true, true)
            ]
        );
    }

    /// A crash between receiving a volume and writing its receipt leaves a
    /// volume with no receipt. No receipt at all is not a receipt that can't
    /// be read: the prune still clears it, beside a whole cut it keeps.
    #[test]
    fn a_prune_still_clears_a_received_volume_that_has_no_receipt() {
        let root = tempfile::tempdir().unwrap();
        let held = HeldCuts::new(root.path());
        let (whole, _) = one_received_cut(&held, "g1-5");
        let leftover = held.path("default", "db", "/data", "g1-6").unwrap();
        std::fs::create_dir_all(&leftover).unwrap();
        std::fs::write(leftover.join("row"), b"half a copy").unwrap();

        held.prune("default", "db", &names(&["/data"]), Some("g1-5"), 1, None)
            .unwrap();
        assert!(
            !leftover.exists(),
            "the leftover of a crashed receive stayed"
        );
        assert!(!leftover.parent().unwrap().exists(), "its directory stayed");
        assert!(whole.join("row").is_file());
    }

    // -- Btrfs integration (Linux, root, RELIABURGER_BTRFS_TESTS=1) ------

    /// A loop-mounted Btrfs filesystem in a temporary directory, unmounted
    /// when dropped.
    #[cfg(target_os = "linux")]
    pub(crate) struct BtrfsMount {
        _scratch: tempfile::TempDir,
        pub(crate) mount: PathBuf,
    }

    #[cfg(target_os = "linux")]
    impl BtrfsMount {
        pub(crate) fn new() -> Self {
            assert!(
                std::env::var("RELIABURGER_BTRFS_TESTS").is_ok(),
                "set RELIABURGER_BTRFS_TESTS=1 after provisioning Btrfs tools and root access"
            );
            let scratch = tempfile::tempdir().unwrap();
            let image = scratch.path().join("btrfs.img");
            let mount = scratch.path().join("mnt");
            std::fs::create_dir_all(&mount).unwrap();
            let run = |program: &str, args: &[&str]| {
                let status = Command::new(program).args(args).status().unwrap();
                assert!(status.success(), "{program} {args:?} failed");
            };
            run("truncate", &["-s", "1G", image.to_str().unwrap()]);
            run("mkfs.btrfs", &["-q", image.to_str().unwrap()]);
            run(
                "mount",
                &[
                    "-o",
                    "loop",
                    image.to_str().unwrap(),
                    mount.to_str().unwrap(),
                ],
            );
            Self {
                _scratch: scratch,
                mount,
            }
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for BtrfsMount {
        fn drop(&mut self) {
            let _ = Command::new("umount").arg(&self.mount).status();
        }
    }

    /// `btrfs send` with `args`, framed whole.
    #[cfg(target_os = "linux")]
    fn send_framed(args: &[String]) -> Vec<u8> {
        let output = Command::new("btrfs").args(args).output().unwrap();
        assert!(
            output.status.success(),
            "btrfs {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        crate::standby::frame::frame_all(&output.stdout[..]).unwrap()
    }

    #[cfg(target_os = "linux")]
    fn receipt(
        name: &str,
        parent: Option<&str>,
        checked: crate::standby::frame::Checked,
    ) -> HeldReceipt {
        let (generation, sequence) = parse_cut_name(name).unwrap();
        HeldReceipt {
            schema: RECEIPT_SCHEMA,
            name: name.to_string(),
            generation,
            sequence,
            // A test's cuts are a second apart; the clock is only shown.
            taken_at_unix_ms: sequence * 1000,
            epoch: 0,
            home: "home".into(),
            volumes: vec![ReceivedVolume {
                volume: "/data".into(),
                sha256: hex::encode(checked.digest),
                bytes: checked.bytes,
                parent: parent.map(str::to_string),
                identity: "v1".into(),
                owner: None,
            }],
        }
    }

    /// A restore in place on the home (`relish snapshot restore`) swaps the
    /// live subvolume for a copy of an older snapshot, and doesn't move the
    /// replica's ownership epoch, so the standby isn't re-seeded. The next
    /// incremental send still goes against the cut both sides hold, and
    /// what the standby receives is the restored volume.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
    fn btrfs_standby_an_increment_after_a_restore_in_place_is_the_restored_volume() {
        let home_fs = BtrfsMount::new();
        let standby_fs = BtrfsMount::new();
        let live = crate::grill::volume::VolumeManager::new(&home_fs.mount)
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        let home = HomeCuts::new(&home_fs.mount);
        let held = HeldCuts::new(&standby_fs.mount);
        let volumes = vec!["/data".to_string()];
        let snapshots = crate::grill::snapshot::SnapshotManager::new(&home_fs.mount);
        let copy = |name: &str, parent: Option<&str>| {
            home.take("default", "db", &volumes, name).unwrap();
            let framed = send_framed(
                &home
                    .send_args("default", "db", "/data", name, parent)
                    .unwrap(),
            );
            let checked = held
                .receive("default", "db", "/data", name, &framed[..])
                .unwrap();
            held.write_receipt("default", "db", &receipt(name, parent, checked))
                .unwrap();
            held.path("default", "db", "/data", name).unwrap()
        };

        std::fs::write(live.join("state"), b"before").unwrap();
        std::fs::write(live.join("kept"), b"same").unwrap();
        let good = snapshots
            .create(
                "default",
                "db",
                "/data",
                Some("good"),
                std::time::SystemTime::now(),
            )
            .unwrap();
        copy("g1-1", None);
        std::fs::write(live.join("state"), b"bad write").unwrap();
        std::fs::write(live.join("extra"), b"from after").unwrap();
        let second = copy("g1-2", Some("g1-1"));
        assert_eq!(std::fs::read(second.join("state")).unwrap(), b"bad write");

        snapshots
            .restore("default", "db", &good.name, None)
            .unwrap();
        let third = copy("g1-3", Some("g1-2"));
        assert_eq!(std::fs::read(third.join("state")).unwrap(), b"before");
        assert_eq!(std::fs::read(third.join("kept")).unwrap(), b"same");
        assert!(!third.join("extra").exists());
    }

    /// Review of #3268: what this btrfs-progs says when an increment's parent
    /// isn't on the standby is what the worker takes for a missing parent,
    /// so a change in its wording fails here, not as a copy that retries
    /// for ever without re-seeding.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
    fn btrfs_receive_s_missing_parent_error_is_recognised() {
        let home_fs = BtrfsMount::new();
        let standby_fs = BtrfsMount::new();
        let live = crate::grill::volume::VolumeManager::new(&home_fs.mount)
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        let home = HomeCuts::new(&home_fs.mount);
        let held = HeldCuts::new(&standby_fs.mount);
        let volumes = vec!["/data".to_string()];
        std::fs::write(live.join("wal"), b"v1").unwrap();
        home.take("default", "db", &volumes, "g1-1").unwrap();
        std::fs::write(live.join("wal"), b"v2").unwrap();
        home.take("default", "db", &volumes, "g1-2").unwrap();
        // The standby never received g1-1.
        let increment = send_framed(
            &home
                .send_args("default", "db", "/data", "g1-2", Some("g1-1"))
                .unwrap(),
        );

        let error = held
            .receive("default", "db", "/data", "g1-2", &increment[..])
            .unwrap_err()
            .to_string();

        assert!(
            crate::standby::worker::says_parent_missing(&error),
            "btrfs-progs said: {error}"
        );
    }

    /// #2114 done-when, on real Btrfs between two filesystems: a full seed,
    /// then incremental sends against the cut both sides hold, each
    /// received whole and checked; a stream cut short or altered at any
    /// point leaves the previous cut intact and usable; a volume received
    /// without its receipt isn't a cut; and pruning never takes the pinned
    /// parent on either side.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
    fn btrfs_standby_seeds_then_sends_increments_and_survives_bad_streams() {
        let home_fs = BtrfsMount::new();
        let standby_fs = BtrfsMount::new();
        let live = crate::grill::volume::VolumeManager::new(&home_fs.mount)
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        let home = HomeCuts::new(&home_fs.mount);
        let held = HeldCuts::new(&standby_fs.mount);
        let volumes = vec!["/data".to_string()];
        let big = vec![7u8; 4 << 20];
        std::fs::write(live.join("table"), &big).unwrap();
        std::fs::write(live.join("wal"), b"v1").unwrap();

        // The seed: a full send.
        home.take("default", "db", &volumes, "g1-1000").unwrap();
        let full = send_framed(
            &home
                .send_args("default", "db", "/data", "g1-1000", None)
                .unwrap(),
        );
        let checked = held
            .receive("default", "db", "/data", "g1-1000", &full[..])
            .unwrap();
        held.write_receipt("default", "db", &receipt("g1-1000", None, checked))
            .unwrap();
        let seeded = held.path("default", "db", "/data", "g1-1000").unwrap();
        assert_eq!(std::fs::read(seeded.join("wal")).unwrap(), b"v1");
        assert_eq!(std::fs::read(seeded.join("table")).unwrap(), big);

        // An increment carries only what changed.
        std::fs::write(live.join("wal"), b"v2").unwrap();
        home.take("default", "db", &volumes, "g1-2000").unwrap();
        let increment = send_framed(
            &home
                .send_args("default", "db", "/data", "g1-2000", Some("g1-1000"))
                .unwrap(),
        );
        assert!(
            increment.len() * 10 < full.len(),
            "an increment of {} bytes against a seed of {}",
            increment.len(),
            full.len()
        );
        let checked = held
            .receive("default", "db", "/data", "g1-2000", &increment[..])
            .unwrap();
        held.write_receipt(
            "default",
            "db",
            &receipt("g1-2000", Some("g1-1000"), checked),
        )
        .unwrap();
        let current = held.path("default", "db", "/data", "g1-2000").unwrap();
        assert_eq!(std::fs::read(current.join("wal")).unwrap(), b"v2");
        assert_eq!(std::fs::read(current.join("table")).unwrap(), big);

        // A stream cut short anywhere, or with one byte changed, is refused
        // and leaves no trace but the cuts already whole.
        std::fs::write(live.join("wal"), b"v3").unwrap();
        home.take("default", "db", &volumes, "g1-3000").unwrap();
        let next = send_framed(
            &home
                .send_args("default", "db", "/data", "g1-3000", Some("g1-2000"))
                .unwrap(),
        );
        let mut altered = next.clone();
        let middle = altered.len() / 2;
        altered[middle] ^= 0x55;
        for bad in [
            &next[..next.len() / 2],
            &next[..next.len() - 1],
            &altered[..],
        ] {
            assert!(
                held.receive("default", "db", "/data", "g1-3000", bad)
                    .is_err()
            );
            assert!(
                !held
                    .path("default", "db", "/data", "g1-3000")
                    .unwrap()
                    .exists()
            );
            let whole: Vec<String> = held
                .whole("default", "db")
                .unwrap()
                .into_iter()
                .map(|receipt| receipt.name)
                .collect();
            assert_eq!(whole, vec!["g1-1000".to_string(), "g1-2000".to_string()]);
            assert_eq!(std::fs::read(current.join("wal")).unwrap(), b"v2");
        }

        // Received but no receipt (a crash before it): not a cut, and the
        // prune takes it.
        held.receive("default", "db", "/data", "g1-3000", &next[..])
            .unwrap();
        assert_eq!(held.whole("default", "db").unwrap().len(), 2);
        held.prune("default", "db", &volumes, Some("g1-2000"), 1, None)
            .unwrap();
        assert!(
            !held
                .path("default", "db", "/data", "g1-3000")
                .unwrap()
                .exists()
        );
        assert!(
            !held
                .path("default", "db", "/data", "g1-1000")
                .unwrap()
                .exists()
        );
        assert!(current.exists(), "the recorded cut survives the prune");

        // The home keeps the recorded parent and the newest after it.
        home.take("default", "db", &volumes, "g1-4000").unwrap();
        home.take("default", "db", &volumes, "g1-5000").unwrap();
        home.prune("default", "db", &volumes, Some("g1-2000"))
            .unwrap();
        assert_eq!(
            home.names("default", "db", "/data").unwrap(),
            vec![
                "g1-2000".to_string(),
                "g1-4000".to_string(),
                "g1-5000".to_string()
            ]
        );
        // And the next increment still goes against the pinned parent.
        let again = send_framed(
            &home
                .send_args("default", "db", "/data", "g1-5000", Some("g1-2000"))
                .unwrap(),
        );
        let checked = held
            .receive("default", "db", "/data", "g1-5000", &again[..])
            .unwrap();
        held.write_receipt(
            "default",
            "db",
            &receipt("g1-5000", Some("g1-2000"), checked),
        )
        .unwrap();
        let newest = held.path("default", "db", "/data", "g1-5000").unwrap();
        assert_eq!(std::fs::read(newest.join("wal")).unwrap(), b"v3");
    }

    /// #2114 done-when: under a steady write load, every cut the standby
    /// receives is exactly the home's cut, file for file, so the copy's age
    /// is the age of the cut and nothing older hides inside it.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
    fn btrfs_standby_cuts_match_the_home_under_a_steady_write_load() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let home_fs = BtrfsMount::new();
        let standby_fs = BtrfsMount::new();
        let live = crate::grill::volume::VolumeManager::new(&home_fs.mount)
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        let home = HomeCuts::new(&home_fs.mount);
        let held = HeldCuts::new(&standby_fs.mount);
        let volumes = vec!["/data".to_string()];
        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let (stop, live) = (stop.clone(), live.clone());
            std::thread::spawn(move || {
                let mut sequence = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    sequence += 1;
                    let file = live.join(format!("row-{}", sequence % 50));
                    std::fs::write(&file, sequence.to_be_bytes().repeat(512)).unwrap();
                }
                sequence
            })
        };
        let digest_of = |dir: &Path| -> std::collections::BTreeMap<String, Vec<u8>> {
            let mut files = std::collections::BTreeMap::new();
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                files.insert(
                    entry.file_name().into_string().unwrap(),
                    std::fs::read(entry.path()).unwrap(),
                );
            }
            files
        };
        let mut parent: Option<String> = None;
        for round in 1..=6u64 {
            std::thread::sleep(std::time::Duration::from_millis(200));
            let name = cut_name(1, round * 1000);
            home.take("default", "db", &volumes, &name).unwrap();
            let framed = send_framed(
                &home
                    .send_args("default", "db", "/data", &name, parent.as_deref())
                    .unwrap(),
            );
            let checked = held
                .receive("default", "db", "/data", &name, &framed[..])
                .unwrap();
            held.write_receipt("default", "db", &receipt(&name, parent.as_deref(), checked))
                .unwrap();
            let sent = home.path("default", "db", "/data", &name).unwrap();
            let got = held.path("default", "db", "/data", &name).unwrap();
            assert_eq!(digest_of(&sent), digest_of(&got), "round {round}");
            held.prune("default", "db", &volumes, Some(&name), 1, None)
                .unwrap();
            home.prune("default", "db", &volumes, Some(&name)).unwrap();
            parent = Some(name);
        }
        stop.store(true, Ordering::Relaxed);
        let written = writer.join().unwrap();
        assert!(written > 6, "the writer wrote {written} rows");
        assert_eq!(held.whole("default", "db").unwrap().len(), 1);
    }
}
