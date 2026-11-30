//! Collection of unpacked rootfs generations, cached manifests and pin
//! metadata that no instance uses any more (#2423).
//!
//! Pickle's garbage collection expires compressed blobs. Everything an
//! unpack leaves beside them is removed here: the `gen-*` trees (several
//! times the size of their blobs), the manifests cached per tag and the
//! verified metadata that lets a pinned pull resolve without a registry.
//! The functions are synchronous: [`super::ImageStore::collect_rootfs_garbage`]
//! runs them on a blocking thread.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use oci_client::manifest::OciManifest;

/// What one collection pass removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RootfsGcReport {
    /// Published generations (with a `.complete` marker) no instance used.
    pub generations_removed: usize,
    /// Marker-less trees an interrupted unpack left, older than the grace.
    pub partials_removed: usize,
    /// Cached manifests whose image has no unpacked tree left.
    pub manifests_removed: usize,
    /// Pin metadata files no remaining pinned image refers to.
    pub metadata_removed: usize,
}

/// Why a node's last image collection pass didn't do its work (#2524).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectionProblem {
    /// The pass couldn't tell which generations instances use (a bundle's
    /// spec it couldn't read), so it removed nothing.
    Refused,
    /// The pass started and failed partway, on a filesystem error.
    Failed,
}

/// What `relish images` and `relish wtf` read about one node's image
/// store: where it is, and whether its collection passes keep failing.
/// Clones share one record.
///
/// A std mutex: it's held only to read or replace one small value, in
/// synchronous code, never across an `.await`.
#[derive(Debug, Clone, Default)]
pub struct ImageStoreStatus {
    root: Option<PathBuf>,
    problem: std::sync::Arc<std::sync::Mutex<Option<(CollectionProblem, u64)>>>,
    /// Sizes measured this run for generations whose marker records none
    /// this version trusts (#2576), by generation path.
    measured: std::sync::Arc<std::sync::Mutex<HashMap<PathBuf, u64>>>,
}

// Two handles are equal when they share one record. Needed because the
// diagnostics' static evidence compares equal by value.
impl PartialEq for ImageStoreStatus {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.problem, &other.problem)
    }
}

impl Eq for ImageStoreStatus {}

impl ImageStoreStatus {
    pub(super) fn new(root: PathBuf) -> Self {
        Self {
            root: Some(root),
            problem: std::sync::Arc::default(),
            measured: std::sync::Arc::default(),
        }
    }

    /// Record how a pass at `now` (Unix seconds) went: a problem starts (or
    /// continues, keeping when it started) a record, `None` clears it.
    pub(super) fn record(&self, problem: Option<CollectionProblem>, now: u64) {
        let mut current = self
            .problem
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *current = match (problem, *current) {
            (None, _) => None,
            (Some(problem), Some((same, since))) if same == problem => Some((problem, since)),
            (Some(problem), _) => Some((problem, now)),
        };
    }

    /// The problem the passes have had since when, if the last one had one.
    pub fn problem(&self) -> Option<(CollectionProblem, u64)> {
        *self
            .problem
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// What the images unpacked here take on disk, from one marker read
    /// per generation, on a blocking thread. A generation published before
    /// 0.3.5, whose marker has no size this version trusts, has its tree
    /// walked the first time, once per process.
    pub async fn unpacked_sizes(&self) -> io::Result<UnpackedSizes> {
        let Some(root) = self.root.clone() else {
            return Ok(UnpackedSizes::default());
        };
        let measured = self.measured.clone();
        tokio::task::spawn_blocking(move || {
            // A std mutex held on this blocking thread only, never across
            // an `.await`.
            let mut measured = measured
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            unpacked_sizes(&root.join("rootfs"), &mut measured)
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Bytes every published generation takes, joined to an image or not.
    pub async fn unpacked_total(&self) -> io::Result<u64> {
        Ok(self.unpacked_sizes().await?.total)
    }
}

/// What one node's unpacked images take on disk, as their generations'
/// markers record it (#2524, #2576).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnpackedSizes {
    /// Bytes per manifest digest (`sha256:…`) an image was pulled by,
    /// every generation of it summed. A pull by tag has no digest in its
    /// path, so it has no entry here.
    pub by_digest: HashMap<String, u64>,
    /// Digests with a generation here of unknown size: published before
    /// 0.3.5, so its marker records no size this version trusts, and its
    /// tree couldn't be measured either. A digest with another generation
    /// whose size is known is in [`Self::by_digest`] too, and its bytes
    /// there are then a lower bound.
    pub unknown: HashSet<String>,
    /// Bytes of every generation whose size is known, tag pulls included.
    pub total: u64,
}

/// How the marker's size was measured: allocated blocks per unique inode
/// (#2576). 0.3.4 wrote a size without this, counted per name, so a
/// hard-linked binary counted many times; that size isn't trusted.
const SIZE_MEASURE: &str = "allocated";

/// The marker a published generation gets: its unpacked size on the
/// second line, so listing sizes never walks a tree, and how it was
/// measured on the third. A marker of the word alone (before 0.3.4), or
/// with a size and no measure (0.3.4), still reads as published, with an
/// unknown size.
pub(super) fn marker_contents(bytes: u64) -> Vec<u8> {
    format!("complete\n{bytes}\n{SIZE_MEASURE}\n").into_bytes()
}

/// The size a generation's marker records, if it records one measured
/// the way [`tree_bytes`] measures.
fn recorded_size(generation: &Path) -> Option<u64> {
    let marker = std::fs::read_to_string(generation.with_extension("complete")).ok()?;
    let mut lines = marker.lines().skip(1);
    let size = lines.next()?.trim().parse().ok()?;
    (lines.next()?.trim() == SIZE_MEASURE).then_some(size)
}

/// What `tree` takes on disk, as `du` counts it (#2576): the blocks
/// allocated to each inode under it, the directories' and symlinks' too,
/// each inode once. Busybox's few hundred applets are hard links to one
/// binary, so counting each name would count that binary a few hundred
/// times. A sparse file counts the blocks it has, not its length. Links
/// aren't followed, and an inode is told apart by its device and number.
pub(super) fn tree_bytes(tree: &Path) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;

    let mut seen = HashSet::new();
    let mut total = 0u64;
    let mut pending = vec![tree.to_path_buf()];
    while let Some(path) = pending.pop() {
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.is_dir() {
            for entry in std::fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
        }
        if seen.insert((metadata.dev(), metadata.ino())) {
            // `st_blocks` is in 512-byte units whatever the block size.
            total = total.saturating_add(metadata.blocks().saturating_mul(512));
        }
    }
    Ok(total)
}

fn unpacked_sizes(
    rootfs: &Path,
    measured: &mut HashMap<PathBuf, u64>,
) -> io::Result<UnpackedSizes> {
    let mut sizes = UnpackedSizes::default();
    let generations = generations(rootfs)?;
    // Forget generations a collection pass has removed since.
    measured.retain(|generation, _| generations.contains(generation));
    for generation in generations {
        let published = generation.with_extension("complete").is_file();
        let size = recorded_size(&generation).or_else(|| {
            published
                .then(|| measure_once(&generation, measured))
                .flatten()
        });
        if let Some(size) = size {
            sizes.total = sizes.total.saturating_add(size);
        }
        // `rootfs_path` encodes the digest's colon.
        let Some(digest) = generation
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .map(|name| name.replace("%3A", ":"))
            .filter(|name| name.starts_with("sha256:"))
        else {
            continue;
        };
        match size {
            Some(size) => *sizes.by_digest.entry(digest).or_insert(0) += size,
            // Only a published generation counts: a partial tree has no
            // marker at all.
            None if published => {
                sizes.unknown.insert(digest);
            }
            None => {}
        }
    }
    Ok(sizes)
}

/// The size of a published generation whose marker records none this
/// version trusts (#2576): measured with [`tree_bytes`] the first time, then
/// remembered for the rest of the run. Not written to its marker: a
/// collection pass may be removing the generation, and a marker written
/// after that would publish a tree that's gone. `None` when the walk
/// fails, as it does when a pass removes the tree mid-walk.
fn measure_once(generation: &Path, measured: &mut HashMap<PathBuf, u64>) -> Option<u64> {
    if let Some(size) = measured.get(generation) {
        return Some(*size);
    }
    let size = tree_bytes(generation).ok()?;
    measured.insert(generation.to_path_buf(), size);
    Some(size)
}

/// Whether a directory name is one [`super::ImageStore::rootfs_generation_path`]
/// makes: `gen-` and 16 hex digits, optionally `-owner-` and a number. The
/// pattern is strict so a repository called `gen-tools` is never mistaken
/// for a generation and removed.
pub(super) fn is_generation_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("gen-") else {
        return false;
    };
    let (hash, owner) = match rest.split_once("-owner-") {
        Some((hash, owner)) => (hash, Some(owner)),
        None => (rest, None),
    };
    let hex = hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit());
    let owner = owner
        .is_none_or(|owner| !owner.is_empty() && owner.bytes().all(|byte| byte.is_ascii_digit()));
    hex && owner
}

/// How long ago `path` was last modified. An unreadable time counts as old:
/// the caller has already ruled the entry out of every live set.
fn age(path: &Path) -> Duration {
    std::fs::symlink_metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .unwrap_or(Duration::MAX)
}

fn remove_tree(path: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn remove_file(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Every generation directory under `rootfs`, at whatever depth the
/// registry and repository put it. Generation trees are never entered.
pub(super) fn generations(rootfs: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut pending = vec![rootfs.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let path = entry.path();
            if entry.file_name().to_str().is_some_and(is_generation_name) {
                found.push(path);
            } else {
                pending.push(path);
            }
        }
    }
    Ok(found)
}

/// Take a generation out of publication by removing its `.complete`
/// marker, the only thing a pull checks before handing a generation out.
/// `true` when there was one. The caller holds the hand-out record's lock,
/// so no pull can claim the generation between its check and this.
pub(super) fn retire_marker(generation: &Path) -> io::Result<bool> {
    let marker = generation.with_extension("complete");
    if !marker.is_file() {
        return Ok(false);
    }
    remove_file(&marker)?;
    Ok(true)
}

/// Remove a generation's tree once its marker is gone. A crash before this
/// leaves a marker-less tree that the next unpack or the next pass clears,
/// never a marker over nothing. A tree that never had a marker (an unpack
/// that died) goes only once it is older than `grace`. `true` if removed.
pub(super) fn remove_tree_after(
    generation: &Path,
    published: bool,
    grace: Duration,
) -> io::Result<bool> {
    if !published && age(generation) < grace {
        return Ok(false);
    }
    remove_tree(generation)?;
    Ok(true)
}

/// Remove `.complete` markers whose generation directory is gone. A marker
/// alone would make the next pull hand out a path with nothing in it.
fn remove_orphan_markers(rootfs: &Path) -> io::Result<()> {
    let mut pending = vec![rootfs.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if entry.file_type()?.is_dir() {
                if !is_generation_name(name) {
                    pending.push(path);
                }
            } else if let Some(stem) = name.strip_suffix(".complete")
                && is_generation_name(stem)
                && !path.with_extension("").is_dir()
            {
                remove_file(&path)?;
            }
        }
    }
    Ok(())
}

/// Remove directories under `root` (never `root` itself) that are empty and
/// older than `grace`. The age check spares a directory an unpack has just
/// created for a generation it is about to fill.
fn remove_empty_directories(root: &Path, grace: Duration) -> io::Result<()> {
    fn sweep(directory: &Path, grace: Duration, is_root: bool) -> io::Result<bool> {
        let entries = match std::fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(error),
        };
        let mut empty = true;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let generation = entry.file_name().to_str().is_some_and(is_generation_name);
            if entry.file_type()?.is_dir() && !generation {
                if !sweep(&path, grace, false)? {
                    empty = false;
                }
            } else {
                empty = false;
            }
        }
        if empty && !is_root && age(directory) >= grace {
            // Another writer may have just put something here: then the
            // directory is in use, not an error.
            return Ok(std::fs::remove_dir(directory).is_ok());
        }
        Ok(false)
    }
    sweep(root, grace, true).map(|_| ())
}

/// Where a cached manifest's image keeps its unpacked trees.
/// `manifests/{registry}/{repo…}/{tag}.json` maps to
/// `rootfs/{registry}/{repo…}/{tag}`, with the colons `rootfs_path` encodes.
fn manifest_rootfs(store_root: &Path, relative: &Path) -> Option<PathBuf> {
    let mut components: Vec<String> = relative
        .iter()
        .map(|component| component.to_str().map(str::to_string))
        .collect::<Option<_>>()?;
    let tag = components.pop()?.strip_suffix(".json")?.replace(':', "%3A");
    let mut path = store_root.join("rootfs");
    for (index, component) in components.iter().enumerate() {
        if index == 0 {
            path.push(component.replace(':', "%3A"));
        } else {
            path.push(component);
        }
    }
    (components.len() >= 2).then(|| path.join(tag))
}

/// Remove cached manifests older than `grace` whose image has no unpacked
/// tree left. Nothing reads these files back to run an image; they are a
/// record of the last pull.
fn remove_stale_manifests(store_root: &Path, grace: Duration) -> io::Result<usize> {
    let manifests = store_root.join("manifests");
    let mut removed = 0;
    let mut pending = vec![manifests.clone()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                pending.push(path);
                continue;
            }
            let Ok(relative) = path.strip_prefix(&manifests) else {
                continue;
            };
            let Some(rootfs) = manifest_rootfs(store_root, relative) else {
                continue;
            };
            if !rootfs.exists() && age(&path) >= grace {
                remove_file(&path)?;
                removed += 1;
            }
        }
    }
    remove_empty_directories(&manifests, grace)?;
    Ok(removed)
}

/// The sha256 hex digests of the pins that still have an unpacked tree:
/// each `rootfs/…/sha256%3A{hex}` directory.
fn pins_with_trees(rootfs: &Path) -> io::Result<Vec<String>> {
    let mut pins = Vec::new();
    let mut pending = vec![rootfs.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if is_generation_name(name) {
                continue;
            }
            match name.strip_prefix("sha256%3A") {
                Some(hex) => pins.push(hex.to_string()),
                None => pending.push(entry.path()),
            }
        }
    }
    Ok(pins)
}

/// The metadata a pin's chain names: the pin itself, the platform
/// manifests an index lists, and each manifest's config.
fn referenced_metadata(metadata: &Path, pins: Vec<String>) -> HashSet<String> {
    let mut referenced = HashSet::new();
    let mut pending = pins;
    while let Some(hex) = pending.pop() {
        if !referenced.insert(hex.clone()) {
            continue;
        }
        let Ok(bytes) = std::fs::read(metadata.join(&hex)) else {
            continue;
        };
        let digests: Vec<String> = match super::super::oci_pull::parse_manifest(&bytes) {
            Ok(OciManifest::Image(manifest)) => vec![manifest.config.digest],
            Ok(OciManifest::ImageIndex(index)) => index
                .manifests
                .into_iter()
                .map(|entry| entry.digest)
                .collect(),
            // A config, or bytes that aren't a manifest: no further links.
            Err(_) => Vec::new(),
        };
        pending.extend(
            digests
                .iter()
                .filter_map(|digest| digest.strip_prefix("sha256:"))
                .map(str::to_string),
        );
    }
    referenced
}

/// Remove metadata files older than `grace` that no pin with an unpacked
/// tree refers to. The grace spares what a pull in flight has just stored
/// ahead of its unpack.
fn remove_unreferenced_metadata(store_root: &Path, grace: Duration) -> io::Result<usize> {
    let metadata = store_root.join("metadata").join("sha256");
    let Ok(entries) = std::fs::read_dir(&metadata) else {
        return Ok(0);
    };
    let referenced = referenced_metadata(&metadata, pins_with_trees(&store_root.join("rootfs"))?);
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !entry.file_type()?.is_file() || referenced.contains(name) || age(&path) < grace {
            continue;
        }
        remove_file(&path)?;
        removed += 1;
    }
    Ok(removed)
}

/// After the generations are gone: orphan markers, emptied directories,
/// manifests and metadata. Adds what it removed to `report`.
pub(super) fn tidy_store(
    store_root: &Path,
    grace: Duration,
    report: &mut RootfsGcReport,
) -> io::Result<()> {
    let rootfs = store_root.join("rootfs");
    remove_orphan_markers(&rootfs)?;
    remove_empty_directories(&rootfs, grace)?;
    report.manifests_removed += remove_stale_manifests(store_root, grace)?;
    report.metadata_removed += remove_unreferenced_metadata(store_root, grace)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_names_the_store_makes_are_generations() {
        assert!(is_generation_name("gen-0123456789abcdef"));
        assert!(is_generation_name("gen-0123456789abcdef-owner-100000"));
        assert!(!is_generation_name("gen-tools"));
        assert!(!is_generation_name("gen-0123456789abcdef-owner-"));
        assert!(!is_generation_name("gen-0123456789abcdef.complete"));
        assert!(!is_generation_name("v1"));
    }

    #[test]
    fn a_manifest_maps_to_its_images_rootfs_directory() {
        let root = Path::new("/store");
        assert_eq!(
            manifest_rootfs(root, Path::new("localhost:5000/acme/web/sha256:ab.json")),
            Some(PathBuf::from(
                "/store/rootfs/localhost%3A5000/acme/web/sha256%3Aab"
            ))
        );
        assert_eq!(manifest_rootfs(root, Path::new("web.json")), None);
    }

    /// #2576: a file and its hard links are one inode, so `tree_bytes`
    /// counts its blocks once, however many names it has.
    #[test]
    fn hard_links_to_one_file_count_once() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("busybox"), vec![7u8; 1 << 20]).unwrap();
        for applet in 0..50 {
            std::fs::hard_link(
                tmp.path().join("busybox"),
                tmp.path().join(format!("applet-{applet}")),
            )
            .unwrap();
        }

        let bytes = tree_bytes(tmp.path()).unwrap();
        assert!((1 << 20..2 << 20).contains(&bytes), "{bytes}");
    }

    /// #2576: a sparse file's length isn't disk taken. `tree_bytes` counts
    /// the blocks a file has, as `du` does.
    #[test]
    fn a_sparse_file_counts_its_allocated_blocks_not_its_length() {
        let tmp = tempfile::tempdir().unwrap();
        let sparse = std::fs::File::create(tmp.path().join("sparse")).unwrap();
        sparse.set_len(1 << 30).unwrap();

        let bytes = tree_bytes(tmp.path()).unwrap();
        assert!(bytes < 1 << 20, "{bytes}");
    }
}
