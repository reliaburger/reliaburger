//! Scheduled volume snapshots and object-store export (Phase 12, E3).
//!
//! A `tokio::time::interval` loop (the house pattern — no cron parser)
//! whose tick body is a plain async function: snapshot every app with
//! provisioned volumes, export whatever the configured destination hasn't
//! confirmed, then prune past the retention count. Per-app failures never
//! abort the sweep.
//!
//! Each export streams the snapshot through tar and gzip, seals it with a
//! key derived from the cluster master key ([`crate::grill::archive`]),
//! and writes it to a spool file on the volumes filesystem, hashing as it
//! goes, then uploads the spool in fixed-size parts. Memory stays at one
//! part whatever the volume's size. Without a master key and a cluster
//! identity there's nothing to seal with, so nothing uploads.
//! The archive's object key is its SHA-256 under the node's and volume's own
//! prefix, so two nodes (or two snapshots reusing a name) can't overwrite
//! each other. A per-destination receipt in the snapshot's metadata is the
//! checkpoint: without one for the current destination the snapshot ships
//! again, and pruning never deletes a snapshot that still needs shipping.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use object_store::{ObjectStore, ObjectStoreExt, PutPayload};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::sync::CancellationToken;

use crate::bun::snapshot_scope::{SettledScope, SkipReason, SnapshotScope};
use crate::config::node::SnapshotsSection;
use crate::grill::archive::ArchiveSeal;
use crate::grill::archive::manifest::{
    ArchiveFormat, ArchiveManifest, MANIFEST_SCHEMA, VolumeDescription,
};
use crate::grill::snapshot::{ExportReceipt, SnapshotManager, SnapshotMeta};
use crate::grill::volume::VolumeManager;
use crate::meat::types::AppId;

/// Size of each uploaded part, and so the most archive data held in memory.
/// S3 needs every part but the last to be at least 5 MiB.
pub const DEFAULT_PART_BYTES: usize = 8 * 1024 * 1024;

/// How long an abandoned multipart upload may take to abort.
const ABORT_TIMEOUT: Duration = Duration::from_secs(30);

/// Spool directory for archives on their way out, beside the volumes they
/// were taken from. A dot directory, so it's never mistaken for a namespace.
const SPOOL_DIR: &str = ".snapshot-spool";

/// Destination for snapshot archives, built from `upload_url`.
/// `object_store` gives one interface over `file://`, `s3://`, and
/// `gs://`; credentials come from each backend's standard environment
/// variables.
pub struct SnapshotUploader {
    store: Arc<dyn ObjectStore>,
    prefix: object_store::path::Path,
    /// Stable identity of the destination, recorded in receipts.
    destination: String,
    /// This node's name: archives from different nodes never share a key.
    node: String,
    /// The master key and cluster identity every archive is sealed with.
    seal: Arc<ArchiveSeal>,
    part_bytes: usize,
    /// Deadline for each stage (spooling, uploading) of one export.
    stage_timeout: Duration,
    /// Reads the spool filesystem's free space, which sets the spool
    /// quota. Production reads the host with `statvfs`; tests pass a fixed
    /// reading so their outcome never depends on the developer's disk.
    spool_space: fn(&Path) -> Result<DiskSpace, String>,
    /// Hash an archive already at its key before trusting it. A `file://`
    /// destination can hold an object of the right size whose data a power
    /// cut or a careless mount lost; S3 and GCS store an object whole or not
    /// at all, and reading it back would cost a download every sweep for
    /// every idle volume, whose archive doesn't change.
    verify_existing: bool,
}

impl SnapshotUploader {
    /// An uploader for `upload_url`, exporting as `node`, sealing with
    /// `seal`.
    pub fn from_url(
        upload_url: &str,
        node: &str,
        stage_timeout: Duration,
        seal: Arc<ArchiveSeal>,
    ) -> Result<Self, String> {
        let parsed = url::Url::parse(upload_url)
            .map_err(|e| format!("invalid upload_url {upload_url}: {e}"))?;
        let (store, prefix) = crate::object_storage::open(&parsed)
            .map_err(|e| format!("unsupported upload_url {upload_url}: {e}"))?;
        Ok(Self {
            store: Arc::from(store),
            prefix,
            destination: destination_identity(&parsed),
            node: node.to_string(),
            seal,
            part_bytes: DEFAULT_PART_BYTES,
            stage_timeout,
            spool_space: host_disk_space,
            verify_existing: parsed.scheme() == "file",
        })
    }

    /// The identity receipts record for this destination.
    pub fn destination(&self) -> &str {
        &self.destination
    }

    /// Key prefix for one volume's exports on this node.
    fn volume_prefix(&self, meta: &SnapshotMeta) -> object_store::path::Path {
        self.prefix
            .clone()
            .join(meta.namespace.as_str())
            .join(meta.app.as_str())
            .join(self.node.as_str())
            .join(crate::grill::snapshot::volume_slug(&meta.volume_path))
    }

    /// Content-addressed key of an archive.
    fn archive_key(&self, meta: &SnapshotMeta, sha256: &str) -> object_store::path::Path {
        self.volume_prefix(meta)
            .join("archives")
            .join(crate::grill::archive::archive_file_name(sha256))
    }

    /// Key of the manifest that names an archive: unique per snapshot
    /// (creation time and name) and per content.
    fn manifest_key(&self, meta: &SnapshotMeta, sha256: &str) -> object_store::path::Path {
        let created = meta
            .created_at
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        self.volume_prefix(meta).join("manifests").join(format!(
            "{created}-{}-{}.json",
            meta.name,
            &sha256[..16]
        ))
    }
}

/// A destination URL without credentials, query or fragment: moving the
/// same bucket to new credentials isn't a new destination, but a different
/// bucket or prefix is.
fn destination_identity(url: &url::Url) -> String {
    let mut identity = url.clone();
    // Both fail only for URLs that can't carry credentials, which is fine.
    let _ = identity.set_username("");
    let _ = identity.set_password(None);
    identity.set_query(None);
    identity.set_fragment(None);
    identity.to_string()
}

/// The pruning decision for one sweep.
#[derive(Debug, Default)]
pub struct PrunePlan {
    /// Past retention and safe to delete.
    pub doomed: Vec<SnapshotMeta>,
    /// Past retention, but the destination hasn't confirmed them yet.
    pub held: Vec<SnapshotMeta>,
}

/// Plan pruning: everything beyond the newest `retain` per (namespace, app,
/// volume) group, except snapshots `destination` hasn't confirmed, which
/// are held until it does. Pure — the sweep acts on the plan.
pub fn prune_plan(metas: &[SnapshotMeta], retain: usize, destination: Option<&str>) -> PrunePlan {
    use std::collections::HashMap;
    let mut groups: HashMap<(&str, &str, &str), Vec<&SnapshotMeta>> = HashMap::new();
    for meta in metas {
        groups
            .entry((&meta.namespace, &meta.app, &meta.volume_path))
            .or_default()
            .push(meta);
    }

    let mut plan = PrunePlan::default();
    for (_, mut group) in groups {
        group.sort_by_key(|meta| std::cmp::Reverse(meta.created_at));
        for meta in group.into_iter().skip(retain) {
            if destination.is_some_and(|destination| !meta.exported_to(destination)) {
                plan.held.push(meta.clone());
            } else {
                plan.doomed.push(meta.clone());
            }
        }
    }
    plan
}

/// What one sweep did. Errors are collected, not fatal — one app's
/// broken volume must not stop another app's backup.
#[derive(Debug, Clone, Default)]
pub struct TickReport {
    pub created: usize,
    pub pruned: usize,
    pub uploaded: usize,
    /// Snapshots kept past retention because they haven't shipped yet.
    pub held: usize,
    /// Half-made snapshots of interrupted creates that the sweep deleted.
    pub interrupted_removed: usize,
    /// The apps whose volumes the sweep left alone, and why: on a cluster
    /// node, apps the leader doesn't place here, and apps with a standby
    /// this node holds no writer lease for (#3367).
    pub skipped: Vec<SkippedApp>,
    /// Snapshot subvolumes with no metadata and no intent: never listed,
    /// uploaded or pruned, so reported every sweep until someone looks.
    pub unexplained: Vec<String>,
    pub errors: Vec<String>,
}

/// An app whose volumes a sweep left alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedApp {
    /// The app.
    pub app: AppId,
    /// Why this node may not snapshot it, or not yet.
    pub reason: SkipReason,
}

impl std::fmt::Display for SkippedApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.app, self.reason)
    }
}

/// One sweep: snapshot, export, prune. `now` is injected so tests are
/// deterministic; the loop passes the wall clock. `scope` says which apps'
/// volumes it may snapshot (#3367); what's already snapshotted still
/// uploads and prunes, since it was taken while the scope allowed it.
/// `cancel` stops an export
/// in flight without writing its receipt, even one waiting on a stalled
/// store or disk, and a cancelled sweep leaves pruning to the next one.
pub async fn snapshot_tick(
    volumes_dir: &Path,
    retain: usize,
    uploader: Option<&SnapshotUploader>,
    now: SystemTime,
    scope: &SettledScope,
    cancel: &CancellationToken,
) -> TickReport {
    let scope = scope.clone();
    // The create/list/prune work is synchronous btrfs subprocess + fs walks;
    // run it off the runtime (M7). A panic in the task degrades to a
    // reported error.
    let dir = volumes_dir.to_path_buf();
    let destination = uploader.map(|uploader| uploader.destination().to_string());
    let (mut report, to_upload) = tokio::task::spawn_blocking(move || {
        let mut report = TickReport::default();
        let volumes = VolumeManager::new(&dir);
        let snapshots = SnapshotManager::new(&dir);

        // Phase 0: settle creates a crash or failure interrupted (#695).
        let interrupted = snapshots.sweep_interrupted();
        report.interrupted_removed = interrupted.removed.len();
        report.unexplained = interrupted
            .unexplained
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        report
            .errors
            .extend(interrupted.errors.iter().map(ToString::to_string));

        // Phase 1: snapshot every volume of every app, but no copy a move
        // or a failover kept aside beside one (#3350): a tombstone isn't
        // the app's, and a restore would take its archive for one.
        // Only the app's home may say what its data was (#3367).
        for (namespace, app) in volumes.provisioned_apps() {
            let id = AppId::new(&app, &namespace);
            if let Err(reason) = scope.check(&id) {
                report.skipped.push(SkippedApp { app: id, reason });
                continue;
            }
            snapshot_app(&dir, &id, now, &mut report);
        }

        // Collect what the destination hasn't confirmed — driven by what's
        // on disk under .snapshots, so snapshots of deleted apps still ship.
        let mut to_upload = Vec::new();
        if let Some(destination) = destination {
            clear_spool(&dir, &mut report);
            for (namespace, app) in snapshots.apps() {
                match snapshots.list(&namespace, &app) {
                    Ok(metas) => to_upload.extend(
                        metas
                            .into_iter()
                            .filter(|meta| !meta.exported_to(&destination)),
                    ),
                    Err(e) => report.errors.push(format!("list {namespace}/{app}: {e}")),
                }
            }
        }
        (report, to_upload)
    })
    .await
    .unwrap_or_else(|_| {
        let mut report = TickReport::default();
        report
            .errors
            .push("snapshot tick task panicked".to_string());
        (report, Vec::new())
    });

    // Phase 2: export before pruning, so a snapshot past retention gets its
    // chance to ship on this very sweep.
    if let Some(uploader) = uploader {
        let snapshots = SnapshotManager::new(volumes_dir);
        for meta in to_upload {
            if cancel.is_cancelled() {
                break;
            }
            match export_snapshot(&snapshots, volumes_dir, uploader, &meta, cancel).await {
                Ok(_) => report.uploaded += 1,
                Err(e) => report.errors.push(format!(
                    "upload {}/{}/{}: {e}",
                    meta.namespace, meta.app, meta.name
                )),
            }
        }
    }

    // Phase 3: prune past retention, holding anything not yet exported. A
    // cancelled sweep leaves it to the next one: it's shutting down, and
    // pruning is disk work the token can't interrupt (#3028).
    if cancel.is_cancelled() {
        return report;
    }
    let dir = volumes_dir.to_path_buf();
    let destination = uploader.map(|uploader| uploader.destination().to_string());
    match tokio::task::spawn_blocking(move || prune(&dir, retain, destination.as_deref())).await {
        Ok(pruned) => {
            report.pruned += pruned.pruned;
            report.held += pruned.held;
            report.errors.extend(pruned.errors);
        }
        Err(_) => report
            .errors
            .push("snapshot prune task panicked".to_string()),
    }
    report
}

/// Prune every app's snapshots per [`prune_plan`].
fn prune(volumes_dir: &Path, retain: usize, destination: Option<&str>) -> TickReport {
    let mut report = TickReport::default();
    let snapshots = SnapshotManager::new(volumes_dir);
    for (namespace, app) in snapshots.apps() {
        let metas = match snapshots.list(&namespace, &app) {
            Ok(metas) => metas,
            Err(e) => {
                report.errors.push(format!("list {namespace}/{app}: {e}"));
                continue;
            }
        };
        let plan = prune_plan(&metas, retain, destination);
        report.held += plan.held.len();
        for doomed in plan.doomed {
            match snapshots.delete(&namespace, &app, &doomed.name, Some(&doomed.volume_path)) {
                Ok(()) => report.pruned += 1,
                Err(e) => report
                    .errors
                    .push(format!("prune {namespace}/{app}/{}: {e}", doomed.name)),
            }
        }
    }
    report
}

/// Remove spool files a crashed or cancelled export left behind. The sweep
/// is the spool's only user and runs one export at a time.
fn clear_spool(volumes_dir: &Path, report: &mut TickReport) {
    let spool = volumes_dir.join(SPOOL_DIR);
    let Ok(entries) = std::fs::read_dir(&spool) else {
        return;
    };
    for entry in entries.flatten() {
        if let Err(e) = std::fs::remove_file(entry.path()) {
            report
                .errors
                .push(format!("clear spool {}: {e}", entry.path().display()));
        }
    }
}

/// An archive written to the spool, with its identity.
struct SpooledArchive {
    /// Deleted when dropped, whether or not the upload succeeded.
    file: tempfile::NamedTempFile,
    sha256: String,
    bytes: u64,
}

/// How an upload used memory: the largest single part it held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UploadStats {
    parts: usize,
    largest_part: usize,
}

/// Export one snapshot: spool, upload the archive, publish its manifest,
/// then record the receipt. Nothing is recorded unless all of that
/// succeeded, so a failure, timeout or cancellation simply retries next
/// sweep.
async fn export_snapshot(
    snapshots: &SnapshotManager,
    volumes_dir: &Path,
    uploader: &SnapshotUploader,
    meta: &SnapshotMeta,
    cancel: &CancellationToken,
) -> Result<UploadStats, String> {
    let snapshot_dir = snapshots.snapshot_path(meta);
    let spool_dir = volumes_dir.join(SPOOL_DIR);
    let read_space = uploader.spool_space;
    let deadline = std::time::Instant::now() + uploader.stage_timeout;
    let archive_cancel = cancel.clone();
    let seal = Arc::clone(&uploader.seal);
    let salt = crate::grill::archive::archive_salt(
        seal.cluster(),
        &uploader.node,
        &meta.namespace,
        &meta.app,
        &meta.volume_path,
        &meta.name,
        meta.created_at,
    );
    let described = (
        volumes_dir.to_path_buf(),
        meta.namespace.clone(),
        meta.app.clone(),
        meta.volume_path.clone(),
    );
    // Dropping the spool deletes it and closes the last handle on a file
    // that may be gigabytes, which waits on the filesystem journal: that
    // runs on the blocking pool, not on this worker (#2565).
    let archiving = tokio::task::spawn_blocking(move || {
        let (volumes_dir, namespace, app, volume_path) = described;
        let volume = describe_snapshot_volume(&volumes_dir, &namespace, &app, &volume_path)?;
        let spooled = spool_archive(
            &snapshot_dir,
            &spool_dir,
            read_space,
            deadline,
            &archive_cancel,
            &seal,
            salt,
        )?;
        Ok::<_, String>((spooled, volume))
    });
    // The archiver checks the token before each write, but a write (or a
    // close, or a free-space read) that a stalled disk is holding can't be
    // interrupted, so the sweep stops waiting for it instead (#3028). The
    // task finishes on its own thread, and the spool file it made deletes
    // itself when it's dropped there.
    let (spooled, volume) = tokio::select! {
        archived = archiving => archived
            .map_err(|e| format!("archive task: {e}"))?
            .map(|(spooled, volume)| (crate::off_runtime_drop::DropOffRuntime::new(spooled), volume))?,
        _ = cancel.cancelled() => return Err("cancelled".to_string()),
    };

    let published = publish_spooled(volumes_dir, uploader, meta, volume, &spooled, cancel).await;
    // Waited for, not left to a detached drop: the next export reads the
    // spool's free space for its quota, and a caller sees an empty spool
    // once this returns (#2600). A cancelled sweep has no next export, so
    // it stops waiting; the spool is still dropped off the runtime, by the
    // blocking task `drop_and_wait` started or by the wrapper's own `Drop`.
    tokio::select! {
        () = spooled.drop_and_wait() => {}
        _ = cancel.cancelled() => {}
    }
    published
}

/// Upload a spooled archive, publish its manifest and record the receipt:
/// the part of [`export_snapshot`] that runs while the spool exists.
async fn publish_spooled(
    volumes_dir: &Path,
    uploader: &SnapshotUploader,
    meta: &SnapshotMeta,
    volume: VolumeDescription,
    spooled: &SpooledArchive,
    cancel: &CancellationToken,
) -> Result<UploadStats, String> {
    let archive = uploader.archive_key(meta, &spooled.sha256);
    let stats = upload_archive(uploader, &archive, spooled, cancel).await?;

    let manifest_key = uploader.manifest_key(meta, &spooled.sha256);
    let mut manifest = ArchiveManifest {
        schema: MANIFEST_SCHEMA,
        cluster: uploader.seal.cluster().to_string(),
        written_by: env!("CARGO_PKG_VERSION").to_string(),
        node: uploader.node.clone(),
        namespace: meta.namespace.clone(),
        app: meta.app.clone(),
        volume_path: meta.volume_path.clone(),
        snapshot: meta.name.clone(),
        created_at: meta.created_at,
        snapshot_bytes: meta.size_bytes,
        volume,
        format: ArchiveFormat::TarGzipSealedV1,
        keeps: crate::grill::archive::tree::KEPT.to_vec(),
        drops: crate::grill::archive::tree::DROPPED.to_vec(),
        archive: archive.to_string(),
        sha256: spooled.sha256.clone(),
        archive_bytes: spooled.bytes,
        authentication: String::new(),
    };
    crate::grill::archive::authenticate_manifest(&mut manifest, &uploader.seal)
        .map_err(|e| format!("manifest authentication: {e}"))?;
    let body = serde_json::to_vec_pretty(&manifest).map_err(|e| format!("manifest: {e}"))?;
    let put = uploader.store.put(&manifest_key, PutPayload::from(body));
    tokio::select! {
        result = tokio::time::timeout(uploader.stage_timeout, put) => {
            result
                .map_err(|_| "manifest put timed out".to_string())?
                .map_err(|e| format!("manifest put: {e}"))?;
        }
        _ = cancel.cancelled() => return Err("cancelled".to_string()),
    }

    let mut updated = meta.clone();
    updated
        .exports
        .retain(|receipt| receipt.destination != uploader.destination);
    updated.exports.push(ExportReceipt {
        destination: uploader.destination.clone(),
        archive: archive.to_string(),
        manifest: manifest_key.to_string(),
        sha256: spooled.sha256.clone(),
        archive_bytes: spooled.bytes,
        completed_at: SystemTime::now(),
    });
    let volumes_dir = volumes_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let snapshots = SnapshotManager::new(&volumes_dir);
        snapshots.write_meta(&snapshots.snapshot_path(&updated), &updated)
    })
    .await
    .map_err(|e| format!("receipt task: {e}"))?
    .map_err(|e| format!("receipt: {e}"))?;
    Ok(stats)
}

/// What the manifest says about a snapshot's volume: its record if the
/// volume still has one, or, for an app deleted since, only that it was a
/// Btrfs subvolume, which every snapshot is. Blocking.
fn describe_snapshot_volume(
    volumes_dir: &Path,
    namespace: &str,
    app: &str,
    volume_path: &str,
) -> Result<VolumeDescription, String> {
    let described =
        crate::grill::volume::describe_volume(volumes_dir, namespace, app, Path::new(volume_path))
            .map_err(|e| format!("volume record: {e}"))?;
    Ok(described.unwrap_or(VolumeDescription {
        backend: crate::grill::btrfs::VolumeBackend::BtrfsSubvolume,
        size_bytes: None,
        owner: None,
    }))
}

/// Tar, gzip and seal a snapshot directory into a fresh spool file,
/// hashing the sealed bytes. Blocking. Fails once `deadline` passes,
/// `cancel` fires, or the archive would outgrow the spool quota; the
/// half-written file is removed either way.
fn spool_archive(
    snapshot_dir: &Path,
    spool_dir: &Path,
    read_space: fn(&Path) -> Result<DiskSpace, String>,
    deadline: std::time::Instant,
    cancel: &CancellationToken,
    seal: &ArchiveSeal,
    salt: [u8; 32],
) -> Result<SpooledArchive, String> {
    std::fs::create_dir_all(spool_dir).map_err(|e| format!("spool: {e}"))?;
    let limit = spool_quota(read_space(spool_dir)?);
    let file = tempfile::Builder::new()
        .suffix(".tar.gz.sealed")
        .tempfile_in(spool_dir)
        .map_err(|e| format!("spool: {e}"))?;
    let writer = SpoolWriter {
        inner: std::io::BufWriter::new(file.as_file()),
        hasher: Sha256::new(),
        written: 0,
        limit,
        deadline,
        cancel,
    };
    // The workload writes this volume and Bun runs as root: the archive
    // walk never follows a link it planted (#2917).
    let SpoolWriter {
        mut inner,
        hasher,
        written,
        ..
    } = crate::grill::archive::write_archive(writer, snapshot_dir, seal, salt)
        .map_err(|e| format!("archive: {e}"))?
        .0;
    std::io::Write::flush(&mut inner).map_err(|e| format!("spool: {e}"))?;
    drop(inner);
    Ok(SpooledArchive {
        file,
        sha256: hex::encode(hasher.finalize()),
        bytes: written,
    })
}

/// Most space the spool holds back for everything else on the volumes
/// filesystem. 5% of a 926 GiB disk is 46 GiB, so without this cap a
/// large disk with 35 GiB free would refuse every export.
const MAX_SPOOL_RESERVE: u64 = 10 * 1024 * 1024 * 1024;

/// Free and total bytes on a filesystem, as an unprivileged writer sees
/// them.
#[derive(Debug, Clone, Copy)]
struct DiskSpace {
    available: u64,
    total: u64,
}

/// Bytes a spooled archive may use: whatever is free, less a reserve of 5%
/// of the filesystem or 10 GiB, whichever is smaller, so an export never
/// fills the disk the volumes live on.
fn spool_quota(space: DiskSpace) -> u64 {
    let reserve = (space.total / 20).min(MAX_SPOOL_RESERVE);
    space.available.saturating_sub(reserve)
}

/// The host's reading of the filesystem holding `spool_dir`.
fn host_disk_space(spool_dir: &Path) -> Result<DiskSpace, String> {
    let stats = nix::sys::statvfs::statvfs(spool_dir).map_err(|e| format!("spool statvfs: {e}"))?;
    let fragment = stats.fragment_size() as u64;
    Ok(DiskSpace {
        available: (stats.blocks_available() as u64).saturating_mul(fragment),
        total: (stats.blocks() as u64).saturating_mul(fragment),
    })
}

/// The spool file's writer: hashes and counts what passes through, and
/// refuses to go on past the quota, the deadline, or a cancellation.
struct SpoolWriter<'a, W: std::io::Write> {
    inner: W,
    hasher: Sha256,
    written: u64,
    limit: u64,
    deadline: std::time::Instant,
    cancel: &'a CancellationToken,
}

impl<W: std::io::Write> std::io::Write for SpoolWriter<'_, W> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        use std::io::{Error, ErrorKind};
        if self.cancel.is_cancelled() {
            return Err(Error::new(ErrorKind::Interrupted, "export cancelled"));
        }
        if std::time::Instant::now() >= self.deadline {
            return Err(Error::new(ErrorKind::TimedOut, "archiving timed out"));
        }
        if self.written.saturating_add(buffer.len() as u64) > self.limit {
            return Err(Error::new(
                ErrorKind::StorageFull,
                format!("archive exceeds the {} byte spool quota", self.limit),
            ));
        }
        let count = self.inner.write(buffer)?;
        self.hasher.update(&buffer[..count]);
        self.written += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Upload a spooled archive part by part, within the stage deadline.
/// Content addressing makes a repeat harmless: an archive already at its
/// key with these exact bytes is left alone. Anything else at the key is
/// damage, not another archive, because the key is the content's hash under
/// this node's own prefix, so it is replaced.
async fn upload_archive(
    uploader: &SnapshotUploader,
    key: &object_store::path::Path,
    spooled: &SpooledArchive,
    cancel: &CancellationToken,
) -> Result<UploadStats, String> {
    let deadline = tokio::time::Instant::now() + uploader.stage_timeout;
    let timed_out = || "upload timed out".to_string();
    let existing = tokio::select! {
        result = tokio::time::timeout_at(deadline, existing_archive(uploader, key, spooled)) => {
            result.map_err(|_| timed_out())??
        }
        _ = cancel.cancelled() => return Err("cancelled".to_string()),
    };
    match existing {
        ExistingArchive::Whole => {
            return Ok(UploadStats {
                parts: 0,
                largest_part: 0,
            });
        }
        ExistingArchive::Damaged(why) => {
            crate::diag!("bun: snapshot sweep: replacing {key}: {why}");
        }
        ExistingArchive::Absent => {}
    }

    // Starting the upload is a request of its own (S3's
    // CreateMultipartUpload), and a stalled store can hold it until the
    // deadline (#3028). Cancelled here, an upload the store did start has
    // no handle to abort it with; a bucket lifecycle rule clears those.
    let mut upload = tokio::select! {
        result = tokio::time::timeout_at(deadline, uploader.store.put_multipart(key)) => result
            .map_err(|_| timed_out())?
            .map_err(|e| format!("put: {e}"))?,
        _ = cancel.cancelled() => return Err("cancelled".to_string()),
    };
    // A second descriptor on the same open file, not a second open by
    // path: `dup` never touches the disk. It shares the spool's offset,
    // which the write left at the end, so the upload seeks back first.
    let mut file = crate::off_runtime_drop::from_std(
        spooled
            .file
            .as_file()
            .try_clone()
            .map_err(|e| format!("spool reopen: {e}"))?,
    );
    file.seek(std::io::SeekFrom::Start(0))
        .await
        .map_err(|e| format!("spool rewind: {e}"))?;
    let sent = tokio::select! {
        result = tokio::time::timeout_at(
            deadline,
            send_parts(upload.as_mut(), &mut file, uploader.part_bytes),
        ) => result.unwrap_or_else(|_| Err(timed_out())),
        _ = cancel.cancelled() => Err("cancelled".to_string()),
    };
    let completed = match sent {
        Ok(stats) => tokio::select! {
            result = tokio::time::timeout_at(deadline, upload.complete()) => result
                .map_err(|_| timed_out())
                .and_then(|result| result.map_err(|e| format!("complete: {e}")))
                .map(|_| stats),
            _ = cancel.cancelled() => Err("cancelled".to_string()),
        },
        Err(e) => Err(e),
    };
    if completed.is_err() {
        // Stores like S3 keep abandoned parts until told otherwise.
        let _ = tokio::time::timeout(ABORT_TIMEOUT, upload.abort()).await;
    }
    completed
}

/// What the destination already holds at an archive's key.
#[derive(Debug)]
enum ExistingArchive {
    /// Nothing: the archive has never landed.
    Absent,
    /// This archive, byte for byte (or, on a store that writes whole
    /// objects, at least its size).
    Whole,
    /// Something else, and why it doesn't match.
    Damaged(String),
}

/// Check the object at `key` against the spooled archive.
async fn existing_archive(
    uploader: &SnapshotUploader,
    key: &object_store::path::Path,
    spooled: &SpooledArchive,
) -> Result<ExistingArchive, String> {
    let existing = match uploader.store.head(key).await {
        Ok(existing) => existing,
        Err(object_store::Error::NotFound { .. }) => return Ok(ExistingArchive::Absent),
        Err(e) => return Err(format!("head: {e}")),
    };
    if existing.size != spooled.bytes {
        return Ok(ExistingArchive::Damaged(format!(
            "it holds {} bytes, not the archive's {}",
            existing.size, spooled.bytes
        )));
    }
    if !uploader.verify_existing {
        return Ok(ExistingArchive::Whole);
    }
    use futures_util::StreamExt;
    let mut stream = uploader
        .store
        .get(key)
        .await
        .map_err(|e| format!("get: {e}"))?
        .into_stream();
    let mut hasher = Sha256::new();
    while let Some(chunk) = stream.next().await {
        hasher.update(chunk.map_err(|e| format!("get: {e}"))?);
    }
    if hex::encode(hasher.finalize()) == spooled.sha256 {
        Ok(ExistingArchive::Whole)
    } else {
        Ok(ExistingArchive::Damaged(
            "its bytes don't hash to its name".to_string(),
        ))
    }
}

/// Read the spool in `part_bytes` pieces and upload each before reading the
/// next, so at most one part is in memory.
async fn send_parts(
    upload: &mut dyn object_store::MultipartUpload,
    file: &mut tokio::fs::File,
    part_bytes: usize,
) -> Result<UploadStats, String> {
    let mut stats = UploadStats {
        parts: 0,
        largest_part: 0,
    };
    loop {
        let mut part = Vec::with_capacity(part_bytes);
        while part.len() < part_bytes {
            let read = (&mut *file)
                .take((part_bytes - part.len()) as u64)
                .read_to_end(&mut part)
                .await
                .map_err(|e| format!("spool read: {e}"))?;
            if read == 0 {
                break;
            }
        }
        if part.is_empty() {
            return Ok(stats);
        }
        stats.parts += 1;
        stats.largest_part = stats.largest_part.max(part.len());
        let last = part.len() < part_bytes;
        upload
            .put_part(PutPayload::from(part))
            .await
            .map_err(|e| format!("put part: {e}"))?;
        if last {
            return Ok(stats);
        }
    }
}

/// Whether a node's snapshot sweeps answer to a council (#3367).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Membership {
    /// A Bun with no council: its apps are its own, and it snapshots every
    /// volume it holds.
    Standalone,
    /// A cluster node: it snapshots what the leader places on it.
    Cluster,
}

/// The last snapshot of a stopped app's volumes (#3367), for the placement
/// reconciler, which knows when the app's replica has stopped. It takes the
/// snapshot itself, since the schedule may be an hour into an upload, and
/// hands it to the schedule to upload.
#[derive(Debug, Clone)]
pub struct FinalSnapshots {
    volumes_dir: PathBuf,
    taken: tokio::sync::mpsc::UnboundedSender<TickReport>,
}

/// Each cluster node's, by node name, once its schedule runs: a node with no
/// schedule takes no last snapshot either.
static FINAL_SNAPSHOTS: LazyLock<Mutex<BTreeMap<String, FinalSnapshots>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// `node`'s [`FinalSnapshots`], if it has a snapshot schedule.
pub fn final_snapshots(node: &str) -> Option<FinalSnapshots> {
    // One map operation under the lock, never across an `.await`.
    FINAL_SNAPSHOTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(node)
        .cloned()
}

impl FinalSnapshots {
    /// Give `node` last snapshots of the volumes in `volumes_dir`; each
    /// one's report comes out of the receiver.
    pub fn register(
        node: &str,
        volumes_dir: PathBuf,
    ) -> tokio::sync::mpsc::UnboundedReceiver<TickReport> {
        let (taken, reports) = tokio::sync::mpsc::unbounded_channel();
        FINAL_SNAPSHOTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(node.to_string(), FinalSnapshots { volumes_dir, taken });
        reports
    }

    /// Whether this node holds a volume of `app`'s.
    pub async fn has_volumes(&self, app: &AppId) -> bool {
        let (dir, app) = (self.volumes_dir.clone(), app.clone());
        tokio::task::spawn_blocking(move || {
            !VolumeManager::new(&dir)
                .own_volumes(&app.namespace, &app.name)
                .is_empty()
        })
        .await
        .unwrap_or(false)
    }

    /// Snapshot every volume of `app` now. A failure is in the report the
    /// schedule logs; there's no second try, as in a sweep.
    pub async fn take(&self, app: &AppId, now: SystemTime) {
        let (dir, app) = (self.volumes_dir.clone(), app.clone());
        let taken = tokio::task::spawn_blocking(move || {
            let mut report = TickReport::default();
            snapshot_app(&dir, &app, now, &mut report);
            report
        })
        .await
        .unwrap_or_else(|_| TickReport {
            errors: vec!["last snapshot task panicked".to_string()],
            ..TickReport::default()
        });
        // The schedule has ended only when Bun is shutting down.
        let _ = self.taken.send(taken);
    }
}

/// Snapshot each of `app`'s own volumes into `report`.
fn snapshot_app(volumes_dir: &Path, app: &AppId, now: SystemTime, report: &mut TickReport) {
    let (namespace, name) = (&app.namespace, &app.name);
    let snapshots = SnapshotManager::new(volumes_dir);
    for volume_path in VolumeManager::new(volumes_dir).own_volumes(namespace, name) {
        match snapshots.create(namespace, name, &volume_path, None, now) {
            Ok(_) => report.created += 1,
            Err(e) => report
                .errors
                .push(format!("snapshot {namespace}/{name}{volume_path}: {e}")),
        }
    }
}

/// How soon a sweep tries again the apps it left out because the leader was
/// out of reach. A lease or a placement usually comes back within a minute
/// of the leader, and an interval can be a day.
const SWEEP_RETRY: Duration = Duration::from_secs(60);

/// The long-lived loop. Spawned by the binary when
/// `[storage.snapshots] interval_secs > 0`; `node` names this node in
/// every archive key. `seal` is `None` on a node with no master key or no
/// cluster identity: it still snapshots, but uploads nothing, since an
/// archive it can't seal would leave the volume readable by anyone who
/// can read the bucket. On a node in a cluster (`membership`), each sweep
/// snapshots only what the leader places here, and an app with a standby
/// only under its writer lease (#3367). An app left out because the leader
/// was out of reach is tried again every [`SWEEP_RETRY`], and a stopped
/// app's last snapshot ([`FinalSnapshots`]) is uploaded as soon as it's
/// taken.
///
/// A plain function that returns a future, so the node's last snapshots
/// are registered by the call, before anything polls the loop.
pub fn run_snapshot_loop(
    volumes_dir: PathBuf,
    config: SnapshotsSection,
    node: String,
    membership: Membership,
    seal: Option<Arc<ArchiveSeal>>,
    shutdown: CancellationToken,
) -> impl Future<Output = ()> {
    let uploader = match (&config.upload_url, seal) {
        (Some(url), Some(seal)) => match SnapshotUploader::from_url(
            url,
            &node,
            Duration::from_secs(config.upload_timeout_secs.max(1)),
            seal,
        ) {
            Ok(uploader) => Some(uploader),
            Err(e) => {
                crate::diag!("bun: snapshot upload disabled: {e}");
                None
            }
        },
        (Some(_), None) => {
            crate::diag!(
                "bun: snapshot upload disabled: archives are sealed with the cluster master \
                 key, and this node has no [security] master_key_path or no cluster identity"
            );
            None
        }
        (None, _) => None,
    };

    let sweeps = SnapshotSweeps {
        volumes_dir,
        retain: config.retain,
        interval: Duration::from_secs(config.interval_secs.max(1)),
        node,
        membership,
        uploader,
    };
    let finals = sweeps.register_final_snapshots();
    async move { sweeps.run(finals, &shutdown, log_sweep).await }
}

/// A node's scheduled snapshot sweeps.
struct SnapshotSweeps {
    volumes_dir: PathBuf,
    retain: usize,
    interval: Duration,
    node: String,
    membership: Membership,
    uploader: Option<SnapshotUploader>,
}

impl SnapshotSweeps {
    /// Sweep every interval until `shutdown`, and hand each sweep's report
    /// to `report_sweep`.
    ///
    /// A sweep leaves an app out for the whole interval only when it isn't
    /// this node's to snapshot. One left out because the leader was out of
    /// reach (no lease, no placement yet) waits in `waiting`, and is swept
    /// alone as soon as a retry finds it may be. The apps the sweep did take
    /// aren't in there, so none gets a second snapshot, and the next regular
    /// sweep starts the list afresh.
    ///
    /// Between sweeps it uploads the last snapshots of stopped apps that
    /// come out of `finals`, rather than leave the only copy of an app's
    /// last writes on one disk until the next sweep.
    async fn run(
        self,
        mut finals: tokio::sync::mpsc::UnboundedReceiver<TickReport>,
        shutdown: &CancellationToken,
        mut report_sweep: impl FnMut(&TickReport),
    ) {
        let mut ticker = tokio::time::interval(self.interval);
        ticker.tick().await; // immediate first tick is skipped
        let mut waiting: BTreeSet<AppId> = BTreeSet::new();
        loop {
            // In order: a regular sweep takes what waits too, so a retry due
            // at the same moment mustn't go first and take it twice.
            let regular = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                Some(taken) = finals.recv() => {
                    // An empty scope: upload and prune, snapshot nothing.
                    let nothing = SettledScope::Placed(BTreeMap::new());
                    let mut report = self.sweep(&nothing, shutdown).await;
                    report.skipped.clear();
                    report.created += taken.created;
                    report.errors.extend(taken.errors);
                    report_sweep(&report);
                    continue;
                }
                _ = ticker.tick() => true,
                _ = tokio::time::sleep(SWEEP_RETRY), if !waiting.is_empty() => false,
            };
            let scope = self.scope();
            let scope = if regular {
                scope
            } else {
                let due: BTreeSet<AppId> = waiting
                    .iter()
                    .filter(|app| scope.check(app).is_ok())
                    .cloned()
                    .collect();
                waiting.retain(|app| scope.check(app).is_err_and(|reason| reason.may_pass()));
                if due.is_empty() {
                    continue;
                }
                scope.only(&due)
            };
            let mut report = self.sweep(&scope, shutdown).await;
            if regular {
                waiting = report
                    .skipped
                    .iter()
                    .filter(|skipped| skipped.reason.may_pass())
                    .map(|skipped| skipped.app.clone())
                    .collect();
            } else {
                // Everything but what was due: the regular sweep has said so.
                report.skipped.clear();
            }
            report_sweep(&report);
        }
    }

    /// One sweep of what `scope` allows.
    async fn sweep(&self, scope: &SettledScope, shutdown: &CancellationToken) -> TickReport {
        snapshot_tick(
            &self.volumes_dir,
            self.retain,
            self.uploader.as_ref(),
            SystemTime::now(),
            scope,
            shutdown,
        )
        .await
    }

    /// Where a stopped app's last snapshot comes in. Only a cluster node's
    /// reconciler takes one: a Bun on its own sweeps stopped apps too.
    fn register_final_snapshots(&self) -> tokio::sync::mpsc::UnboundedReceiver<TickReport> {
        match self.membership {
            Membership::Cluster => FinalSnapshots::register(&self.node, self.volumes_dir.clone()),
            Membership::Standalone => tokio::sync::mpsc::unbounded_channel().1,
        }
    }

    /// What this node may snapshot now.
    fn scope(&self) -> SettledScope {
        let placed = crate::bun::snapshot_scope::placed_on(&self.node);
        match self.membership {
            Membership::Standalone => SnapshotScope::Everything,
            Membership::Cluster => SnapshotScope::Placed {
                placed: placed.as_ref(),
                leases: crate::moves::writer_lease::book(),
                now_ns: crate::onion::lease::boot_clock_ns(),
            },
        }
        .settle()
    }
}

/// Write what a sweep did to Bun's log.
fn log_sweep(report: &TickReport) {
    for skipped in &report.skipped {
        let again = if skipped.reason.may_pass() {
            "; trying again every minute"
        } else {
            ""
        };
        crate::diag!("bun: snapshot sweep: not snapshotting {skipped}{again}");
    }
    for error in &report.errors {
        crate::diag!("bun: snapshot sweep: {error}");
    }
    if report.interrupted_removed > 0 {
        crate::diag!(
            "bun: snapshot sweep: deleted {} half-made snapshot(s) of interrupted creates",
            report.interrupted_removed
        );
    }
    for path in &report.unexplained {
        crate::diag!(
            "bun: snapshot sweep: {path} is a snapshot subvolume with no metadata and no \
             intent; it is never listed, uploaded or pruned. Inspect it and delete it with \
             `btrfs subvolume delete` if nothing needs it"
        );
    }
    if report.held > 0 {
        crate::diag!(
            "bun: snapshot sweep: keeping {} snapshot(s) past retention until they upload",
            report.held
        );
    }
    if report.created + report.pruned + report.uploaded > 0 {
        crate::diag_stdout!(
            "bun: snapshot sweep: {} created, {} pruned, {} uploaded",
            report.created,
            report.pruned,
            report.uploaded
        );
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::grill::snapshot::SNAPSHOT_META_SCHEMA;
    use futures_util::TryStreamExt;
    use std::io::Read;

    fn meta(app: &str, volume: &str, name: &str, secs: u64) -> SnapshotMeta {
        SnapshotMeta {
            schema: SNAPSHOT_META_SCHEMA,
            namespace: "default".to_string(),
            app: app.to_string(),
            volume_path: volume.to_string(),
            name: name.to_string(),
            created_at: SystemTime::UNIX_EPOCH + Duration::from_secs(secs),
            size_bytes: 0,
            exports: Vec::new(),
        }
    }

    fn receipt(destination: &str) -> ExportReceipt {
        ExportReceipt {
            destination: destination.to_string(),
            archive: "a".to_string(),
            manifest: "m".to_string(),
            sha256: "00".to_string(),
            archive_bytes: 1,
            completed_at: SystemTime::UNIX_EPOCH,
        }
    }

    fn names(metas: &[SnapshotMeta]) -> Vec<&str> {
        let mut names: Vec<&str> = metas.iter().map(|meta| meta.name.as_str()).collect();
        names.sort();
        names
    }

    // -- prune_plan ---------------------------------------------------------

    #[test]
    fn prune_keeps_newest_per_volume() {
        let metas = vec![
            meta("db", "/data", "100", 100),
            meta("db", "/data", "300", 300),
            meta("db", "/data", "200", 200),
        ];
        let plan = prune_plan(&metas, 2, None);
        assert_eq!(names(&plan.doomed), vec!["100"], "the oldest goes");
    }

    #[test]
    fn prune_groups_by_app_and_volume() {
        // Two volumes with two snapshots each, retain 2: nothing goes —
        // retention is per volume, not global.
        let metas = vec![
            meta("db", "/data", "1", 1),
            meta("db", "/data", "2", 2),
            meta("db", "/wal", "1", 1),
            meta("db", "/wal", "2", 2),
        ];
        assert!(prune_plan(&metas, 2, None).doomed.is_empty());
    }

    #[test]
    fn prune_nothing_under_retention() {
        let metas = vec![meta("db", "/data", "1", 1)];
        assert!(prune_plan(&metas, 7, None).doomed.is_empty());
    }

    /// B06: pruning must never delete a snapshot the destination hasn't
    /// confirmed, however far past retention it is.
    #[test]
    fn prune_holds_snapshots_the_destination_has_not_confirmed() {
        let mut shipped = meta("db", "/data", "100", 100);
        shipped.exports.push(receipt("s3://b/new"));
        let mut elsewhere = meta("db", "/data", "200", 200);
        elsewhere.exports.push(receipt("s3://b/old"));
        let metas = vec![
            shipped,
            elsewhere,
            meta("db", "/data", "300", 300),
            meta("db", "/data", "400", 400),
        ];
        let plan = prune_plan(&metas, 1, Some("s3://b/new"));
        assert_eq!(names(&plan.doomed), vec!["100"]);
        assert_eq!(names(&plan.held), vec!["200", "300"]);
    }

    #[test]
    fn destination_identity_drops_credentials_and_query() {
        let url = url::Url::parse("s3://key:secret@bucket/prefix?region=x#frag").unwrap();
        assert_eq!(destination_identity(&url), "s3://bucket/prefix");
        let url = url::Url::parse("file:///backups/volumes").unwrap();
        assert_eq!(destination_identity(&url), "file:///backups/volumes");
    }

    // -- export pass -------------------------------------------------------

    /// Build a fake snapshot on disk (a snapshot dir is just a
    /// directory as far as tar is concerned — no btrfs needed).
    fn fake_snapshot(volumes_dir: &Path, meta: &SnapshotMeta, content: &[u8]) {
        let snapshots = SnapshotManager::new(volumes_dir);
        let dir = snapshots.snapshot_path(meta);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("state"), content).unwrap();
        snapshots.write_meta(&dir, meta).unwrap();
    }

    fn file_uploader(dest: &Path, node: &str) -> SnapshotUploader {
        let mut uploader = SnapshotUploader::from_url(
            &format!("file://{}", dest.display()),
            node,
            Duration::from_secs(60),
            test_seal(),
        )
        .unwrap();
        uploader.spool_space = roomy_disk;
        uploader
    }

    /// An uploader over any store, as `node`.
    fn store_uploader(
        store: Arc<dyn ObjectStore>,
        destination: &str,
        node: &str,
    ) -> SnapshotUploader {
        SnapshotUploader {
            store,
            prefix: object_store::path::Path::default(),
            destination: destination.to_string(),
            node: node.to_string(),
            seal: test_seal(),
            part_bytes: DEFAULT_PART_BYTES,
            stage_timeout: Duration::from_secs(60),
            spool_space: roomy_disk,
            verify_existing: false,
        }
    }

    const GIB: u64 = 1024 * 1024 * 1024;

    /// A fixture disk with room to spare: tests never read the host's
    /// free space, so a nearly full developer disk can't fail them.
    fn roomy_disk(_: &Path) -> Result<DiskSpace, String> {
        Ok(DiskSpace {
            available: 100 * GIB,
            total: 200 * GIB,
        })
    }

    /// A fixture disk with nothing free.
    fn full_disk(_: &Path) -> Result<DiskSpace, String> {
        Ok(DiskSpace {
            available: 0,
            total: 200 * GIB,
        })
    }

    /// A fixture 1 MiB disk with 64 KiB free above its 5% reserve.
    fn nearly_full_disk(_: &Path) -> Result<DiskSpace, String> {
        let total = 1024 * 1024;
        Ok(DiskSpace {
            available: total / 20 + 64 * 1024,
            total,
        })
    }

    async fn tick(
        volumes_dir: &Path,
        retain: usize,
        uploader: Option<&SnapshotUploader>,
    ) -> TickReport {
        snapshot_tick(
            volumes_dir,
            retain,
            uploader,
            SystemTime::UNIX_EPOCH,
            &SettledScope::Everything,
            &CancellationToken::new(),
        )
        .await
    }

    /// Every object under a destination, key → bytes.
    async fn objects(store: &dyn ObjectStore) -> Vec<(String, Vec<u8>)> {
        let listed: Vec<_> = store.list(None).try_collect().await.unwrap();
        let mut out = Vec::new();
        for object in listed {
            let bytes = store
                .get(&object.location)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap();
            out.push((object.location.to_string(), bytes.to_vec()));
        }
        out.sort();
        out
    }

    /// The master key and cluster every test archive is sealed with.
    const TEST_CLUSTER: &str = "sha256:test-cluster";

    pub(crate) fn test_seal() -> Arc<ArchiveSeal> {
        Arc::new(ArchiveSeal::new([7; 32], TEST_CLUSTER.to_string()))
    }

    /// A sealed archive's tar stream.
    fn unsealed_tar(archive: &[u8]) -> Vec<u8> {
        let seal = test_seal();
        let opener = crate::grill::archive::seal::OpenReader::new(
            archive,
            &[7; 32],
            Some(seal.cluster()),
            None,
        )
        .unwrap();
        let mut raw = Vec::new();
        flate2::read::GzDecoder::new(opener)
            .read_to_end(&mut raw)
            .unwrap();
        raw
    }

    /// The `state` file inside a sealed archive.
    fn state_in(archive: &[u8]) -> Vec<u8> {
        let raw = unsealed_tar(archive);
        let mut tar = tar::Archive::new(raw.as_slice());
        for entry in tar.entries().unwrap() {
            let mut entry = entry.unwrap();
            if entry.path().unwrap().ends_with("state") {
                let mut content = Vec::new();
                entry.read_to_end(&mut content).unwrap();
                return content;
            }
        }
        panic!("archive has no state file");
    }

    fn archives(objects: &[(String, Vec<u8>)]) -> Vec<&(String, Vec<u8>)> {
        objects
            .iter()
            .filter(|(key, _)| key.ends_with(".tar.gz.sealed"))
            .collect()
    }

    fn manifests(objects: &[(String, Vec<u8>)]) -> Vec<serde_json::Value> {
        objects
            .iter()
            .filter(|(key, _)| key.ends_with(".json"))
            .map(|(_, bytes)| serde_json::from_slice(bytes).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn upload_ships_archives_then_skips_them() {
        let volumes_dir = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let snapshot = meta("db", "/data", "1000", 1000);
        fake_snapshot(volumes_dir.path(), &snapshot, b"snapshot-content");
        let uploader = file_uploader(dest.path(), "node-a");

        // First sweep uploads the archive and records the receipt…
        let report = tick(volumes_dir.path(), 7, Some(&uploader)).await;
        assert_eq!(report.uploaded, 1, "errors: {:?}", report.errors);
        let listed = SnapshotManager::new(volumes_dir.path())
            .list("default", "db")
            .unwrap();
        let receipt = &listed[0].exports[0];
        assert_eq!(receipt.destination, uploader.destination());
        // A `file://` store is rooted at `/`, so keys are absolute paths.
        let archive = Path::new("/").join(&receipt.archive);
        assert!(archive.is_file(), "archive missing at {archive:?}");
        let under_volume = dest.path().join("default/db/node-a/data/archives");
        assert!(archive.starts_with(&under_volume), "{archive:?}");
        assert!(Path::new("/").join(&receipt.manifest).is_file());
        assert_eq!(
            state_in(&std::fs::read(archive).unwrap()),
            b"snapshot-content"
        );

        // …so the second sweep ships nothing.
        let report = tick(volumes_dir.path(), 7, Some(&uploader)).await;
        assert_eq!(report.uploaded, 0, "the receipt must prevent re-upload");
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }

    /// B05: two nodes with the same app, volume and snapshot second, one
    /// shared destination. Both archives must survive with their own bytes.
    #[tokio::test]
    async fn two_nodes_same_second_both_archives_survive() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let snapshot = meta("db", "/data", "1000", 1000);
        let mut nodes = Vec::new();
        for (node, content) in [("node-a", b"written on a"), ("node-b", b"written on b")] {
            let volumes_dir = tempfile::tempdir().unwrap();
            fake_snapshot(volumes_dir.path(), &snapshot, content);
            let uploader = store_uploader(store.clone(), "memory:///shared", node);
            let report = tick(volumes_dir.path(), 7, Some(&uploader)).await;
            assert_eq!(report.uploaded, 1, "{node}: {:?}", report.errors);
            nodes.push(volumes_dir);
        }

        let objects = objects(store.as_ref()).await;
        let mut contents: Vec<Vec<u8>> = archives(&objects)
            .iter()
            .map(|(_, bytes)| state_in(bytes))
            .collect();
        contents.sort();
        assert_eq!(
            contents,
            vec![b"written on a".to_vec(), b"written on b".to_vec()]
        );
        let mut manifest_nodes: Vec<String> = manifests(&objects)
            .iter()
            .map(|manifest| manifest["node"].as_str().unwrap().to_string())
            .collect();
        manifest_nodes.sort();
        assert_eq!(manifest_nodes, vec!["node-a", "node-b"]);
    }

    /// B05: reusing a custom name for new content must not overwrite the
    /// archive of the earlier snapshot of that name.
    #[tokio::test]
    async fn reusing_a_custom_name_keeps_both_archives() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let uploader = store_uploader(store.clone(), "memory:///shared", "node-a");
        let volumes_dir = tempfile::tempdir().unwrap();
        let snapshots = SnapshotManager::new(volumes_dir.path());

        let first = meta("db", "/data", "pre-upgrade", 1000);
        fake_snapshot(volumes_dir.path(), &first, b"first");
        assert_eq!(
            tick(volumes_dir.path(), 7, Some(&uploader)).await.uploaded,
            1
        );
        // The operator deletes it and takes a new one under the same name.
        std::fs::remove_dir_all(snapshots.snapshot_path(&first)).unwrap();
        let second = meta("db", "/data", "pre-upgrade", 2000);
        fake_snapshot(volumes_dir.path(), &second, b"second");
        let report = tick(volumes_dir.path(), 7, Some(&uploader)).await;
        assert_eq!(report.uploaded, 1, "{:?}", report.errors);

        let objects = objects(store.as_ref()).await;
        let mut contents: Vec<Vec<u8>> = archives(&objects)
            .iter()
            .map(|(_, bytes)| state_in(bytes))
            .collect();
        contents.sort();
        assert_eq!(contents, vec![b"first".to_vec(), b"second".to_vec()]);
        assert_eq!(manifests(&objects).len(), 2);
    }

    /// B06: a receipt names its destination, so a new destination receives
    /// every retained snapshot, even ones the old one already has.
    #[tokio::test]
    async fn a_new_destination_receives_every_retained_snapshot() {
        let volumes_dir = tempfile::tempdir().unwrap();
        for (name, secs) in [("100", 100u64), ("200", 200), ("300", 300)] {
            fake_snapshot(
                volumes_dir.path(),
                &meta("db", "/data", name, secs),
                name.as_bytes(),
            );
        }
        let first = tempfile::tempdir().unwrap();
        let report = tick(
            volumes_dir.path(),
            7,
            Some(&file_uploader(first.path(), "n")),
        )
        .await;
        assert_eq!(report.uploaded, 3, "{:?}", report.errors);

        let second = tempfile::tempdir().unwrap();
        let moved = file_uploader(second.path(), "n");
        let report = tick(volumes_dir.path(), 7, Some(&moved)).await;
        assert_eq!(report.uploaded, 3, "{:?}", report.errors);
        for meta in SnapshotManager::new(volumes_dir.path())
            .list("default", "db")
            .unwrap()
        {
            assert_eq!(meta.exports.len(), 2, "{meta:?}");
            assert!(meta.exported_to(moved.destination()));
        }
    }

    /// B06: an outage longer than the retention window must not prune
    /// snapshots that never left the node, and recovery ships them all.
    #[tokio::test]
    async fn an_outage_longer_than_retention_prunes_nothing_unexported() {
        let volumes_dir = tempfile::tempdir().unwrap();
        let dest_root = tempfile::tempdir().unwrap();
        let dest = dest_root.path().join("backups");
        std::fs::create_dir_all(&dest).unwrap();
        let uploader = file_uploader(&dest, "n");
        // The destination breaks: a file where its directory was.
        std::fs::remove_dir(&dest).unwrap();
        std::fs::write(&dest, b"outage").unwrap();

        let retain = 1;
        for tick_number in 0..(retain as u64 + 3) {
            let name = format!("{}", 100 + tick_number);
            fake_snapshot(
                volumes_dir.path(),
                &meta("db", "/data", &name, 100 + tick_number),
                name.as_bytes(),
            );
            let report = tick(volumes_dir.path(), retain, Some(&uploader)).await;
            assert_eq!(report.uploaded, 0);
            assert!(
                !report.errors.iter().any(|error| error.starts_with("prune")),
                "an unexported snapshot was pruned: {:?}",
                report.errors
            );
            assert_eq!(report.held, tick_number as usize);
        }
        assert_eq!(
            SnapshotManager::new(volumes_dir.path())
                .list("default", "db")
                .unwrap()
                .len(),
            retain + 3
        );

        // The destination recovers: everything ships, then (and only then)
        // the old ones become prunable. Fake snapshots aren't subvolumes, so
        // each planned delete surfaces as a reported error naming it.
        std::fs::remove_file(&dest).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        let report = tick(volumes_dir.path(), retain, Some(&uploader)).await;
        assert_eq!(report.uploaded, retain + 3, "{:?}", report.errors);
        assert_eq!(report.held, 0);
        let prunes = report
            .errors
            .iter()
            .filter(|error| error.starts_with("prune"))
            .count();
        assert_eq!(prunes, 3, "{:?}", report.errors);
    }

    /// #695: a snapshot subvolume with no metadata used to be skipped in
    /// silence. Without an intent nobody can say it's safe to delete, so
    /// every sweep reports it.
    #[tokio::test]
    async fn sweep_reports_a_snapshot_subvolume_without_metadata() {
        let volumes_dir = tempfile::tempdir().unwrap();
        fake_snapshot(volumes_dir.path(), &meta("db", "/data", "100", 100), b"x");
        let orphan = SnapshotManager::new(volumes_dir.path())
            .snapshot_path(&meta("db", "/data", "200", 200));
        std::fs::create_dir_all(&orphan).unwrap();

        let report = tick(volumes_dir.path(), 5, None).await;
        assert_eq!(report.unexplained, vec![orphan.display().to_string()]);
        assert_eq!(report.interrupted_removed, 0);
        assert!(orphan.exists());
    }

    /// #3350: the sweep snapshots an app's volumes, never a tombstone a
    /// failover or a move kept aside beside one. (These are plain
    /// directories, which can't be snapshotted, so each volume the sweep
    /// tries shows as an error.)
    #[tokio::test]
    async fn sweep_leaves_out_the_copies_a_move_kept_aside() {
        let volumes_dir = tempfile::tempdir().unwrap();
        let volumes = VolumeManager::new(volumes_dir.path());
        let live = volumes
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        crate::moves::volume::tombstone(&live, crate::moves::MoveId(1), 0).unwrap();
        volumes
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        volumes
            .create_managed_volume("default", "db", Path::new("/data.move-orphan-m2"), None)
            .unwrap();

        let report = tick(volumes_dir.path(), 5, None).await;
        let tried = report.created + report.errors.len();
        assert_eq!(tried, 1, "{:?}", report.errors);
        assert!(
            !report.errors.iter().any(|error| error.contains(".move-")),
            "{:?}",
            report.errors
        );
    }

    /// Sweep `volumes_dir` within `scope`, with no uploader.
    async fn scoped_tick(volumes_dir: &Path, scope: SnapshotScope<'_>) -> TickReport {
        snapshot_tick(
            volumes_dir,
            5,
            None,
            SystemTime::UNIX_EPOCH,
            &scope.settle(),
            &CancellationToken::new(),
        )
        .await
    }

    /// #3367: a home cut off from the cluster after a failover kept its
    /// schedule, and its archives of a volume nobody wrote to any more
    /// looked newer than the new home's. A cluster node snapshots an app
    /// with a standby only while it holds the app's writer lease, and any
    /// app only while the leader places it here. (These are plain
    /// directories, which can't be snapshotted, so each volume the sweep
    /// tries shows as an error.)
    #[tokio::test]
    async fn a_cut_off_home_without_a_writer_lease_takes_no_snapshot() {
        use crate::bun::snapshot_scope::{PlacedApps, Protection};
        const SECOND: u64 = 1_000_000_000;
        let volumes_dir = tempfile::tempdir().unwrap();
        let volumes = VolumeManager::new(volumes_dir.path());
        for app in ["db", "web", "gone"] {
            volumes
                .create_managed_volume("default", app, Path::new("/data"), None)
                .unwrap();
        }
        let mut placed = PlacedApps::default();
        placed.insert(AppId::new("db", "default"), Protection::Standby);
        placed.insert(AppId::new("web", "default"), Protection::Plain);
        let leases = crate::moves::writer_lease::LeaseBook::default();
        let replica = crate::moves::Replica {
            app: AppId::new("db", "default"),
            ordinal: 0,
        };
        leases.place(&std::collections::BTreeMap::from([(replica.clone(), 0)]), 0);
        assert!(leases.grant(&replica, 0, 0).is_some());
        let lines = |report: &TickReport| -> Vec<String> {
            report.skipped.iter().map(ToString::to_string).collect()
        };

        // Under its lease, the home snapshots db and web, never an app the
        // leader places elsewhere.
        let leased = scoped_tick(
            volumes_dir.path(),
            SnapshotScope::Placed {
                placed: Some(&placed),
                leases: &leases,
                now_ns: 10 * SECOND,
            },
        )
        .await;
        assert_eq!(tried(&leased), 2, "{leased:?}");
        assert_eq!(
            lines(&leased),
            ["default/gone: the leader doesn't place it on this node"]
        );

        // Cut off, it still thinks db is placed here, but its lease has run
        // out: db's volume is left alone.
        let cut_off = scoped_tick(
            volumes_dir.path(),
            SnapshotScope::Placed {
                placed: Some(&placed),
                leases: &leases,
                now_ns: 120 * SECOND,
            },
        )
        .await;
        assert_eq!(tried(&cut_off), 1, "{cut_off:?}");
        assert!(
            cut_off
                .errors
                .iter()
                .all(|error| error.contains("default/web")),
            "{cut_off:?}"
        );
        assert!(
            lines(&cut_off).contains(
                &"default/db: it has a standby, and this node holds no writer lease for it"
                    .to_string()
            ),
            "{cut_off:?}"
        );

        // A Bun that hasn't heard from the leader since it started
        // snapshots nothing; one with no council, everything.
        let fresh = scoped_tick(
            volumes_dir.path(),
            SnapshotScope::Placed {
                placed: None,
                leases: &leases,
                now_ns: 10 * SECOND,
            },
        )
        .await;
        assert_eq!(tried(&fresh), 0, "{fresh:?}");
        assert_eq!(fresh.skipped.len(), 3);
        let standalone = scoped_tick(volumes_dir.path(), SnapshotScope::Everything).await;
        assert_eq!(tried(&standalone), 3, "{standalone:?}");
        assert!(standalone.skipped.is_empty());
    }

    /// The leader's row for `default/name`, stopped, with its volumes on
    /// `home`.
    pub(crate) fn stopped_app(
        name: &str,
        home: &str,
    ) -> crate::bun::diagnostics::DesiredAppEvidence {
        serde_json::from_value(serde_json::json!({
            "app": name,
            "namespace": "default",
            "desired_replicas": 0,
            "scheduled_replicas": 0,
            "stopped": true,
            "volume_homes": [home],
        }))
        .unwrap()
    }

    /// How many volumes a sweep tried: a plain directory can't be
    /// snapshotted, so each shows as an error.
    fn tried(report: &TickReport) -> usize {
        report.created + report.errors.len()
    }

    /// Sweeps of `node`, a cluster node holding a volume of each of `apps`,
    /// every hour. Each report comes with the time since the start.
    fn hourly_sweeps(
        volumes_dir: &Path,
        node: &str,
        apps: &[&str],
    ) -> (
        impl Future<Output = ()>,
        tokio::sync::mpsc::UnboundedReceiver<(Duration, TickReport)>,
    ) {
        for app in apps {
            VolumeManager::new(volumes_dir)
                .create_managed_volume("default", app, Path::new("/data"), None)
                .unwrap();
        }
        let sweeps = SnapshotSweeps {
            volumes_dir: volumes_dir.to_path_buf(),
            retain: 5,
            interval: Duration::from_secs(3600),
            node: node.to_string(),
            membership: Membership::Cluster,
            uploader: None,
        };
        let finals = sweeps.register_final_snapshots();
        let (reports, received) = tokio::sync::mpsc::unbounded_channel();
        let started = tokio::time::Instant::now();
        let running = async move {
            sweeps
                .run(finals, &CancellationToken::new(), move |report| {
                    let _ = reports.send((started.elapsed(), report.clone()));
                })
                .await;
        };
        (running, received)
    }

    /// The next sweep's report and its time in whole seconds, driving
    /// `sweeps` meanwhile. The clock is paused, so nothing is spawned.
    async fn next_sweep(
        sweeps: &mut std::pin::Pin<&mut impl Future<Output = ()>>,
        reports: &mut tokio::sync::mpsc::UnboundedReceiver<(Duration, TickReport)>,
    ) -> (u64, TickReport) {
        tokio::select! {
            () = sweeps => panic!("the sweeps ended"),
            report = reports.recv() => {
                let (at, report) = report.unwrap();
                (at.as_secs(), report)
            }
        }
    }

    /// #3367 review: the loop reads the reconciler's record of this node and
    /// the process's leases, and a sweep that fell while the leader was out
    /// of reach doesn't cost its apps a whole interval. Each is swept once,
    /// at the first retry that finds it may be, and no app is swept twice.
    #[tokio::test(start_paused = true)]
    async fn an_app_skipped_while_the_leader_was_away_is_swept_a_minute_later() {
        use crate::bun::snapshot_scope::{PlacedApps, Protection, note_placed};
        const NODE: &str = "snapshot-retry-test";
        let volumes_dir = tempfile::tempdir().unwrap();
        let (sweeps, mut reports) =
            hourly_sweeps(volumes_dir.path(), NODE, &["retry-db", "retry-web"]);
        tokio::pin!(sweeps);

        // Bun has had no answer from a leader when the sweep falls.
        let (at, report) = next_sweep(&mut sweeps, &mut reports).await;
        assert_eq!((at, tried(&report)), (3600, 0), "{report:?}");
        assert_eq!(report.skipped.len(), 2, "{report:?}");
        assert!(
            report
                .skipped
                .iter()
                .all(|skipped| skipped.reason == SkipReason::NoPlacementYet)
        );

        // The leader answers: web is swept at the next retry, and db, which
        // has no writer lease yet, keeps waiting.
        let db = AppId::new("retry-db", "default");
        let mut placed = PlacedApps::default();
        placed.insert(db.clone(), Protection::Standby);
        placed.insert(AppId::new("retry-web", "default"), Protection::Plain);
        note_placed(NODE, placed);
        let (at, report) = next_sweep(&mut sweeps, &mut reports).await;
        assert_eq!((at, tried(&report)), (3660, 1), "{report:?}");
        assert!(report.errors[0].contains("default/retry-web"), "{report:?}");

        // Then db gets its lease.
        let replica = crate::moves::Replica {
            app: db,
            ordinal: 0,
        };
        let now = crate::onion::lease::boot_clock_ns();
        let book = crate::moves::writer_lease::book();
        book.place(
            &std::collections::BTreeMap::from([(replica.clone(), 0)]),
            now,
        );
        assert!(book.grant(&replica, 0, now).is_some());
        let (at, report) = next_sweep(&mut sweeps, &mut reports).await;
        assert_eq!((at, tried(&report)), (3720, 1), "{report:?}");
        assert!(report.errors[0].contains("default/retry-db"), "{report:?}");

        // Nothing waits any more, so the next sweep is the regular one.
        let (at, report) = next_sweep(&mut sweeps, &mut reports).await;
        assert_eq!((at, tried(&report)), (7200, 2), "{report:?}");
    }

    /// #3367: a stopped app's last snapshot is the only copy of what it
    /// wrote since the sweep before, so it's uploaded at once, not at the
    /// next sweep.
    #[tokio::test(start_paused = true)]
    async fn a_stopped_apps_last_snapshot_is_uploaded_at_once() {
        const NODE: &str = "final-snapshot-upload-test";
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let volumes_dir = tempfile::tempdir().unwrap();
        fake_snapshot(volumes_dir.path(), &meta("db", "/data", "1000", 1000), b"x");
        let sweeps = SnapshotSweeps {
            volumes_dir: volumes_dir.path().to_path_buf(),
            retain: 5,
            interval: Duration::from_secs(3600),
            node: NODE.to_string(),
            membership: Membership::Cluster,
            uploader: Some(store_uploader(store.clone(), "memory:///shared", NODE)),
        };
        let finals = sweeps.register_final_snapshots();
        let taker = final_snapshots(NODE).expect("a schedule takes last snapshots");
        let db = AppId::new("db", "default");
        assert!(!taker.has_volumes(&db).await, "a snapshot isn't a volume");
        VolumeManager::new(volumes_dir.path())
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        assert!(taker.has_volumes(&db).await);
        // (A plain directory can't be snapshotted: the fake one stands in.)
        taker.take(&db, SystemTime::UNIX_EPOCH).await;

        let (reports, mut received) = tokio::sync::mpsc::unbounded_channel();
        let started = tokio::time::Instant::now();
        let shutdown = CancellationToken::new();
        let running = sweeps.run(finals, &shutdown, move |report| {
            let _ = reports.send((started.elapsed(), report.clone()));
        });
        tokio::pin!(running);
        let (at, report) = next_sweep(&mut running, &mut received).await;
        assert_eq!(
            (at, tried(&report), report.uploaded),
            (0, 1, 1),
            "{report:?}"
        );
        assert!(report.skipped.is_empty(), "{report:?}");
        assert!(!objects(store.as_ref()).await.is_empty());
    }

    /// #3367: a cut-off home waits for its lease, and learns when its link
    /// is back that the app has gone elsewhere: it stops trying.
    #[tokio::test(start_paused = true)]
    async fn an_app_that_moved_on_while_it_waited_is_not_swept() {
        use crate::bun::snapshot_scope::{PlacedApps, Protection, note_placed};
        const NODE: &str = "snapshot-retry-moved-test";
        let volumes_dir = tempfile::tempdir().unwrap();
        let (sweeps, mut reports) = hourly_sweeps(volumes_dir.path(), NODE, &["moved-db"]);
        tokio::pin!(sweeps);
        let mut placed = PlacedApps::default();
        placed.insert(AppId::new("moved-db", "default"), Protection::Standby);
        note_placed(NODE, placed);
        let (at, report) = next_sweep(&mut sweeps, &mut reports).await;
        assert_eq!((at, tried(&report)), (3600, 0), "{report:?}");
        assert_eq!(report.skipped[0].reason, SkipReason::NoWriterLease);

        note_placed(NODE, PlacedApps::default());
        let (at, report) = next_sweep(&mut sweeps, &mut reports).await;
        assert_eq!((at, tried(&report)), (7200, 0), "{report:?}");
        assert_eq!(report.skipped[0].reason, SkipReason::NotPlacedHere);
    }

    #[tokio::test]
    async fn sweep_prunes_past_retention() {
        let volumes_dir = tempfile::tempdir().unwrap();
        for (name, secs) in [("100", 100u64), ("200", 200), ("300", 300)] {
            fake_snapshot(volumes_dir.path(), &meta("db", "/data", name, secs), b"x");
        }

        // No uploader; retain 1 → two pruned. (Deletion shells btrfs
        // for real subvolumes; these fake dirs make it error — which
        // must be REPORTED, not fatal.) So assert via the plan instead:
        let snapshots = SnapshotManager::new(volumes_dir.path());
        let metas = snapshots.list("default", "db").unwrap();
        assert_eq!(prune_plan(&metas, 1, None).doomed.len(), 2);

        let report = tick(volumes_dir.path(), 1, None).await;
        // Fake snapshots aren't subvolumes, so the deletes error — the
        // sweep survives and reports them.
        assert_eq!(report.errors.len(), 2);
        assert_eq!(report.created, 0);
    }

    /// B02: a multi-volume snapshot gives every volume the same name. The
    /// sweep used to delete by name alone, so pruning `/data`'s old `100`
    /// could resolve to `/wal`'s `100`, its newest retained backup.
    #[tokio::test]
    async fn sweep_prunes_by_volume_and_name() {
        let volumes_dir = tempfile::tempdir().unwrap();
        for (volume, name, secs) in [
            ("/data", "100", 100u64),
            ("/data", "300", 300),
            ("/wal", "100", 100),
        ] {
            fake_snapshot(volumes_dir.path(), &meta("db", volume, name, secs), b"x");
        }

        let report = tick(volumes_dir.path(), 1, None).await;
        // Fake snapshots aren't subvolumes, so the one planned delete fails;
        // its error names the path it aimed at.
        assert_eq!(report.errors.len(), 1, "errors: {:?}", report.errors);
        let target = Path::new("default").join("db").join("data").join("100");
        assert!(
            report.errors[0].contains(&target.to_string_lossy().into_owned()),
            "prune aimed at the wrong snapshot: {}",
            report.errors[0]
        );
    }

    /// A sweep over an app whose volumes can't snapshot (Plain backend
    /// on macOS/dev) reports errors without aborting.
    #[tokio::test]
    async fn sweep_survives_unsnapshotable_volumes() {
        let volumes_dir = tempfile::tempdir().unwrap();
        let volumes = VolumeManager::new(volumes_dir.path());
        volumes
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();

        let report = tick(volumes_dir.path(), 7, None).await;
        assert_eq!(report.created, 0);
        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].contains("not a btrfs subvolume"));
    }

    /// The receipt stops later ticks re-uploading, so the archive must be
    /// durable before the receipt is written.
    #[test]
    fn local_upload_destination_syncs_before_the_checkpoint() {
        let dest = tempfile::tempdir().unwrap();
        let uploader = file_uploader(dest.path(), "n");
        let store = format!("{:?}", uploader.store);
        assert!(store.contains("fsync: true"), "{store}");
    }

    // -- bounded, deadlined upload (B07) -----------------------------------

    /// Bytes no compressor can shrink.
    fn incompressible(len: usize) -> Vec<u8> {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect()
    }

    /// A large, incompressible snapshot uploads in parts no bigger than the
    /// part size: the archive never sits in memory whole.
    #[tokio::test]
    async fn a_large_incompressible_snapshot_uploads_in_bounded_parts() {
        let volumes_dir = tempfile::tempdir().unwrap();
        let snapshot = meta("db", "/data", "1000", 1000);
        let content = incompressible(3 * 1024 * 1024);
        fake_snapshot(volumes_dir.path(), &snapshot, &content);
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let mut uploader = store_uploader(store.clone(), "memory:///shared", "n");
        uploader.part_bytes = 256 * 1024;

        let snapshots = SnapshotManager::new(volumes_dir.path());
        let stats = export_snapshot(
            &snapshots,
            volumes_dir.path(),
            &uploader,
            &snapshot,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(stats.parts >= 12, "{stats:?}");
        assert!(stats.largest_part <= uploader.part_bytes, "{stats:?}");

        let objects = objects(store.as_ref()).await;
        assert_eq!(state_in(&archives(&objects)[0].1), content);
        // The spool is emptied once the export finishes.
        let spooled = std::fs::read_dir(volumes_dir.path().join(SPOOL_DIR))
            .unwrap()
            .count();
        assert_eq!(spooled, 0);
    }

    fn stalled_store() -> Arc<dyn ObjectStore> {
        Arc::new(object_store::throttle::ThrottledStore::new(
            object_store::memory::InMemory::new(),
            object_store::throttle::ThrottleConfig {
                wait_put_per_call: Duration::from_secs(3600),
                ..Default::default()
            },
        ))
    }

    /// A destination that never answers fails the upload within its
    /// deadline, leaves no receipt, and the next sweep retries it.
    #[tokio::test]
    async fn a_stalled_destination_times_out_and_the_next_sweep_retries() {
        let volumes_dir = tempfile::tempdir().unwrap();
        fake_snapshot(volumes_dir.path(), &meta("db", "/data", "1000", 1000), b"x");
        let mut stalled = store_uploader(stalled_store(), "memory:///shared", "n");
        stalled.stage_timeout = Duration::from_millis(200);

        let started = std::time::Instant::now();
        let report = tick(volumes_dir.path(), 7, Some(&stalled)).await;
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(report.uploaded, 0);
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("timed out")),
            "{:?}",
            report.errors
        );
        let snapshots = SnapshotManager::new(volumes_dir.path());
        assert!(
            snapshots.list("default", "db").unwrap()[0]
                .exports
                .is_empty()
        );

        let healthy = store_uploader(
            Arc::new(object_store::memory::InMemory::new()),
            "memory:///shared",
            "n",
        );
        let report = tick(volumes_dir.path(), 7, Some(&healthy)).await;
        assert_eq!(report.uploaded, 1, "{:?}", report.errors);
    }

    /// Where a [`StallingStore`] stops answering.
    #[derive(Debug, Clone, Copy)]
    enum StallAt {
        /// Starting the multipart upload (S3's CreateMultipartUpload).
        CreateUpload,
        /// Sending a part.
        Part,
    }

    /// An in-memory store that never answers at one point and says when
    /// it got there, so a test can cancel at exactly that moment instead
    /// of after a guessed delay (#3028).
    #[derive(Debug)]
    struct StallingStore {
        inner: object_store::memory::InMemory,
        at: StallAt,
        stalled: Arc<tokio::sync::Notify>,
    }

    impl std::fmt::Display for StallingStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "stalling store")
        }
    }

    /// Say the store has stalled, then never finish.
    async fn stall(stalled: &tokio::sync::Notify) -> ! {
        // `notify_one` keeps a permit, so a waiter that subscribes late
        // still hears it.
        stalled.notify_one();
        std::future::pending().await
    }

    #[async_trait::async_trait]
    impl ObjectStore for StallingStore {
        async fn put_opts(
            &self,
            location: &object_store::path::Path,
            payload: PutPayload,
            options: object_store::PutOptions,
        ) -> object_store::Result<object_store::PutResult> {
            self.inner.put_opts(location, payload, options).await
        }

        async fn put_multipart_opts(
            &self,
            location: &object_store::path::Path,
            options: object_store::PutMultipartOptions,
        ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
            if let StallAt::CreateUpload = self.at {
                stall(&self.stalled).await;
            }
            Ok(Box::new(StallingUpload {
                inner: self.inner.put_multipart_opts(location, options).await?,
                stalled: self.stalled.clone(),
            }))
        }

        async fn get_opts(
            &self,
            location: &object_store::path::Path,
            options: object_store::GetOptions,
        ) -> object_store::Result<object_store::GetResult> {
            self.inner.get_opts(location, options).await
        }

        fn delete_stream(
            &self,
            locations: futures_util::stream::BoxStream<
                'static,
                object_store::Result<object_store::path::Path>,
            >,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::path::Path>>
        {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&object_store::path::Path>,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
        {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&object_store::path::Path>,
        ) -> object_store::Result<object_store::ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &object_store::path::Path,
            to: &object_store::path::Path,
            options: object_store::CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    /// A multipart upload whose parts never land.
    #[derive(Debug)]
    struct StallingUpload {
        inner: Box<dyn object_store::MultipartUpload>,
        stalled: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl object_store::MultipartUpload for StallingUpload {
        fn put_part(&mut self, _data: PutPayload) -> object_store::UploadPart {
            let stalled = self.stalled.clone();
            Box::pin(async move { stall(&stalled).await })
        }

        async fn complete(&mut self) -> object_store::Result<object_store::PutResult> {
            self.inner.complete().await
        }

        async fn abort(&mut self) -> object_store::Result<()> {
            self.inner.abort().await
        }
    }

    /// Run a sweep that cancels the moment `stalled` fires, and give it
    /// ten seconds to stop. Then check it uploaded nothing, said it was
    /// cancelled and wrote no receipt.
    async fn assert_cancelled_sweep_stops(
        volumes_dir: &Path,
        uploader: &SnapshotUploader,
        stalled: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            stalled.await;
            trigger.cancel();
        });

        let report = tokio::time::timeout(
            Duration::from_secs(10),
            snapshot_tick(
                volumes_dir,
                7,
                Some(uploader),
                SystemTime::UNIX_EPOCH,
                &SettledScope::Everything,
                &cancel,
            ),
        )
        .await
        .expect("cancellation must stop the export");
        assert_eq!(report.uploaded, 0);
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("cancelled")),
            "{:?}",
            report.errors
        );
        let snapshots = SnapshotManager::new(volumes_dir);
        assert!(
            snapshots.list("default", "db").unwrap()[0]
                .exports
                .is_empty()
        );
    }

    /// Cancelling mid-upload (Bun shutting down) stops the export and
    /// leaves no receipt.
    #[tokio::test]
    async fn cancelling_mid_upload_leaves_no_receipt() {
        let volumes_dir = tempfile::tempdir().unwrap();
        fake_snapshot(volumes_dir.path(), &meta("db", "/data", "1000", 1000), b"x");
        let stalled = Arc::new(tokio::sync::Notify::new());
        let store = StallingStore {
            inner: object_store::memory::InMemory::new(),
            at: StallAt::Part,
            stalled: stalled.clone(),
        };
        let uploader = store_uploader(Arc::new(store), "memory:///shared", "n");

        assert_cancelled_sweep_stops(volumes_dir.path(), &uploader, async move {
            stalled.notified().await
        })
        .await;
    }

    /// A store that never answers the request starting a multipart upload
    /// doesn't hold a cancelled sweep until the stage deadline.
    #[tokio::test]
    async fn cancelling_while_the_upload_is_being_started_stops_the_export() {
        let volumes_dir = tempfile::tempdir().unwrap();
        fake_snapshot(volumes_dir.path(), &meta("db", "/data", "1000", 1000), b"x");
        let stalled = Arc::new(tokio::sync::Notify::new());
        let store = StallingStore {
            inner: object_store::memory::InMemory::new(),
            at: StallAt::CreateUpload,
            stalled: stalled.clone(),
        };
        let uploader = store_uploader(Arc::new(store), "memory:///shared", "n");

        assert_cancelled_sweep_stops(volumes_dir.path(), &uploader, async move {
            stalled.notified().await
        })
        .await;
    }

    /// Set once [`held_disk`] is holding the archiver.
    static DISK_HELD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    /// Set to let [`held_disk`] go.
    static DISK_RELEASED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// A disk that doesn't answer: the archiver's free-space read blocks
    /// its blocking-pool thread until the test lets it go (or 30 s pass),
    /// the way a write held by a stalled disk would. Only
    /// `cancelling_while_the_disk_holds_the_archiver_stops_the_export`
    /// uses it.
    fn held_disk(path: &Path) -> Result<DiskSpace, String> {
        use std::sync::atomic::Ordering;
        DISK_HELD.store(true, Ordering::SeqCst);
        let started = std::time::Instant::now();
        while !DISK_RELEASED.load(Ordering::SeqCst) && started.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(1));
        }
        roomy_disk(path)
    }

    /// Lets [`held_disk`] go when dropped, so a failed assertion doesn't
    /// leave the runtime waiting on its thread.
    struct ReleaseDisk;

    impl Drop for ReleaseDisk {
        fn drop(&mut self) {
            DISK_RELEASED.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Archiving runs on the blocking pool, where the token can't interrupt
    /// a call the disk is holding. The sweep stops waiting for it anyway
    /// (#3028).
    #[tokio::test]
    async fn cancelling_while_the_disk_holds_the_archiver_stops_the_export() {
        let _release = ReleaseDisk;
        let volumes_dir = tempfile::tempdir().unwrap();
        fake_snapshot(volumes_dir.path(), &meta("db", "/data", "1000", 1000), b"x");
        let mut uploader = store_uploader(
            Arc::new(object_store::memory::InMemory::new()),
            "memory:///shared",
            "n",
        );
        uploader.spool_space = held_disk;

        assert_cancelled_sweep_stops(volumes_dir.path(), &uploader, async {
            while !DISK_HELD.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
    }

    // -- power cuts between upload and receipt (#287) ------------------------

    /// What a power cut between an archive landing and its receipt leaves
    /// behind: the snapshot's metadata as it was before the export.
    fn forget_receipts(volumes_dir: &Path, snapshot: &SnapshotMeta) {
        let snapshots = SnapshotManager::new(volumes_dir);
        let mut forgotten = snapshots.list("default", &snapshot.app).unwrap()[0].clone();
        forgotten.exports.clear();
        snapshots
            .write_meta(&snapshots.snapshot_path(&forgotten), &forgotten)
            .unwrap();
    }

    /// The SHA-256 an archive key names: `.../sha256-<hex>.tar.gz.sealed`.
    fn named_sha256(key: &str) -> &str {
        key.rsplit_once("sha256-")
            .and_then(|(_, rest)| rest.strip_suffix(".tar.gz.sealed"))
            .unwrap()
    }

    /// A `file://` destination whose disk lost the archive's data but kept
    /// its size (a delayed-allocation filesystem after a power cut, or a
    /// network mount that ignored the flush) must not count as a backup:
    /// the next sweep sees the bytes don't match the key and ships the
    /// archive again.
    #[tokio::test]
    async fn a_zeroed_archive_of_the_right_size_is_replaced_not_counted() {
        let volumes_dir = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let snapshot = meta("db", "/data", "1000", 1000);
        fake_snapshot(volumes_dir.path(), &snapshot, b"snapshot-content");
        let uploader = file_uploader(dest.path(), "node-a");
        let report = tick(volumes_dir.path(), 7, Some(&uploader)).await;
        assert_eq!(report.uploaded, 1, "{:?}", report.errors);
        let snapshots = SnapshotManager::new(volumes_dir.path());
        let receipt = snapshots.list("default", "db").unwrap()[0].exports[0].clone();
        let archive = Path::new("/").join(&receipt.archive);
        let size = std::fs::metadata(&archive).unwrap().len() as usize;
        std::fs::write(&archive, vec![0u8; size]).unwrap();
        forget_receipts(volumes_dir.path(), &snapshot);

        let report = tick(volumes_dir.path(), 7, Some(&uploader)).await;

        assert_eq!(report.uploaded, 1, "{:?}", report.errors);
        let bytes = std::fs::read(&archive).unwrap();
        assert_eq!(
            hex::encode(Sha256::digest(&bytes)),
            named_sha256(&receipt.archive),
            "the receipt must name an archive whose bytes match its key"
        );
        assert_eq!(state_in(&bytes), b"snapshot-content");
        let exports = &snapshots.list("default", "db").unwrap()[0].exports;
        assert_eq!(exports.len(), 1);
    }

    /// An archive cut short at its own key (a destination that isn't atomic,
    /// or damage at rest) used to wedge the snapshot: every sweep refused
    /// the "collision", so the snapshot never shipped and was held past
    /// retention for ever. The key is the content's hash under this node's
    /// own prefix, so a mismatch is damage, and the sweep replaces it.
    #[tokio::test]
    async fn a_truncated_archive_at_its_key_is_replaced_not_refused() {
        let volumes_dir = tempfile::tempdir().unwrap();
        let snapshot = meta("db", "/data", "1000", 1000);
        fake_snapshot(volumes_dir.path(), &snapshot, b"snapshot-content");
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let uploader = store_uploader(store.clone(), "memory:///shared", "n");
        let report = tick(volumes_dir.path(), 7, Some(&uploader)).await;
        assert_eq!(report.uploaded, 1, "{:?}", report.errors);
        let snapshots = SnapshotManager::new(volumes_dir.path());
        let receipt = snapshots.list("default", "db").unwrap()[0].exports[0].clone();
        let key = object_store::path::Path::from(receipt.archive.as_str());
        let whole = store.get(&key).await.unwrap().bytes().await.unwrap();
        store
            .put(&key, PutPayload::from(whole[..whole.len() / 2].to_vec()))
            .await
            .unwrap();
        forget_receipts(volumes_dir.path(), &snapshot);

        let report = tick(volumes_dir.path(), 7, Some(&uploader)).await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.uploaded, 1);
        let bytes = store.get(&key).await.unwrap().bytes().await.unwrap();
        assert_eq!(bytes, whole);
        assert_eq!(snapshots.list("default", "db").unwrap()[0].exports.len(), 1);
    }

    /// The case runs 1 and 6 of the 23 November power-cut record hit: the
    /// archive landed whole, the receipt didn't. The next sweep checks the
    /// archive, keeps it, and writes the receipt without a second upload.
    #[tokio::test]
    async fn a_whole_archive_without_its_receipt_is_kept_and_receipted() {
        let volumes_dir = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let snapshot = meta("db", "/data", "1000", 1000);
        fake_snapshot(volumes_dir.path(), &snapshot, b"snapshot-content");
        let uploader = file_uploader(dest.path(), "node-a");
        tick(volumes_dir.path(), 7, Some(&uploader)).await;
        let snapshots = SnapshotManager::new(volumes_dir.path());
        let receipt = snapshots.list("default", "db").unwrap()[0].exports[0].clone();
        let archive = Path::new("/").join(&receipt.archive);
        let inode = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&archive).unwrap());
        forget_receipts(volumes_dir.path(), &snapshot);

        let report = tick(volumes_dir.path(), 7, Some(&uploader)).await;

        assert_eq!(report.uploaded, 1, "{:?}", report.errors);
        let after = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&archive).unwrap());
        assert_eq!(inode, after, "a whole archive must not be uploaded again");
        assert_eq!(
            snapshots.list("default", "db").unwrap()[0].exports[0].archive,
            receipt.archive
        );
    }

    /// A real S3 multipart upload cut off part way (here by its deadline,
    /// as a power cut cuts it off) leaves no archive at its key and no
    /// receipt, and the next sweep starts it again and ships it whole. The
    /// bucket is a throwaway local SeaweedFS one unless
    /// `RELIABURGER_TEST_S3_URL` names a real one.
    #[tokio::test]
    #[ignore = "needs an S3 server, which make test-s3 starts (or a real bucket in RELIABURGER_TEST_S3_URL); run with make test-s3"]
    async fn an_interrupted_s3_upload_restarts_cleanly() {
        let Ok(base) = std::env::var("RELIABURGER_TEST_S3_URL") else {
            panic!("run this suite with make test-s3, which sets RELIABURGER_TEST_S3_URL");
        };
        let run = format!(
            "{}/snapshot-upload-{:032x}",
            base.trim_end_matches('/'),
            rand::random::<u128>()
        );
        let volumes_dir = tempfile::tempdir().unwrap();
        let snapshot = meta("db", "/data", "1000", 1000);
        let content = incompressible(12 * 1024 * 1024);
        fake_snapshot(volumes_dir.path(), &snapshot, &content);
        let mut healthy =
            SnapshotUploader::from_url(&run, "n", Duration::from_secs(120), test_seal()).unwrap();
        healthy.spool_space = roomy_disk;
        // S3 takes parts of at least 5 MiB, all but the last.
        healthy.part_bytes = 5 * 1024 * 1024;
        let mut cut =
            SnapshotUploader::from_url(&run, "n", Duration::from_secs(3), test_seal()).unwrap();
        cut.spool_space = roomy_disk;
        cut.part_bytes = healthy.part_bytes;
        cut.store = Arc::new(object_store::throttle::ThrottledStore::new(
            healthy.store.clone(),
            object_store::throttle::ThrottleConfig {
                wait_put_per_call: Duration::from_secs(2),
                ..Default::default()
            },
        ));

        let report = tick(volumes_dir.path(), 7, Some(&cut)).await;
        assert_eq!(report.uploaded, 0, "the cut upload must not count");
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("timed out")),
            "{:?}",
            report.errors
        );
        let snapshots = SnapshotManager::new(volumes_dir.path());
        assert!(
            snapshots.list("default", "db").unwrap()[0]
                .exports
                .is_empty()
        );
        let listed: Vec<_> = healthy
            .store
            .list(Some(&healthy.prefix))
            .try_collect()
            .await
            .unwrap();
        assert!(listed.is_empty(), "a cut upload left {listed:?}");

        let report = tick(volumes_dir.path(), 7, Some(&healthy)).await;
        assert_eq!(report.uploaded, 1, "{:?}", report.errors);
        let receipt = snapshots.list("default", "db").unwrap()[0].exports[0].clone();
        let key = object_store::path::Path::from(receipt.archive.as_str());
        let bytes = healthy
            .store
            .get(&key)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(
            hex::encode(Sha256::digest(&bytes)),
            named_sha256(&receipt.archive)
        );
        assert_eq!(state_in(&bytes), content);

        // Something else at the key (a half object from a tool that isn't
        // atomic) is replaced rather than refused, and only then receipted.
        healthy
            .store
            .put(&key, PutPayload::from(bytes[..1024].to_vec()))
            .await
            .unwrap();
        forget_receipts(volumes_dir.path(), &snapshot);
        let report = tick(volumes_dir.path(), 7, Some(&healthy)).await;
        assert_eq!(report.uploaded, 1, "{:?}", report.errors);
        let replaced = healthy
            .store
            .get(&key)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(replaced, bytes);

        let listed: Vec<_> = healthy
            .store
            .list(Some(&healthy.prefix))
            .try_collect()
            .await
            .unwrap();
        for object in listed {
            healthy.store.delete(&object.location).await.unwrap();
        }
    }

    /// A spool that runs out of room fails the export cleanly: an error,
    /// no receipt, no half-written spool file, nothing uploaded.
    #[tokio::test]
    async fn a_full_spool_fails_cleanly() {
        let volumes_dir = tempfile::tempdir().unwrap();
        fake_snapshot(
            volumes_dir.path(),
            &meta("db", "/data", "1000", 1000),
            &incompressible(256 * 1024),
        );
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let mut uploader = store_uploader(store.clone(), "memory:///shared", "n");
        uploader.spool_space = nearly_full_disk;

        let report = tick(volumes_dir.path(), 7, Some(&uploader)).await;
        assert_eq!(report.uploaded, 0);
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("spool quota")),
            "{:?}",
            report.errors
        );
        let snapshots = SnapshotManager::new(volumes_dir.path());
        assert!(
            snapshots.list("default", "db").unwrap()[0]
                .exports
                .is_empty()
        );
        assert!(objects(store.as_ref()).await.is_empty());
        let spooled = std::fs::read_dir(volumes_dir.path().join(SPOOL_DIR))
            .unwrap()
            .count();
        assert_eq!(spooled, 0);
    }

    /// The spool quota comes from the uploader's disk reading, never the
    /// host's own: the same export fails on a full fixture disk and
    /// succeeds on the roomy one the other tests use, whatever the
    /// developer's disk holds (#524).
    #[tokio::test]
    async fn a_full_host_disk_does_not_change_the_tests_outcome() {
        let volumes_dir = tempfile::tempdir().unwrap();
        fake_snapshot(volumes_dir.path(), &meta("db", "/data", "1000", 1000), b"x");
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let mut uploader = store_uploader(store.clone(), "memory:///shared", "n");

        uploader.spool_space = full_disk;
        let report = tick(volumes_dir.path(), 7, Some(&uploader)).await;
        assert_eq!(report.uploaded, 0);
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("0 byte spool quota")),
            "{:?}",
            report.errors
        );

        uploader.spool_space = roomy_disk;
        let report = tick(volumes_dir.path(), 7, Some(&uploader)).await;
        assert_eq!(report.uploaded, 1, "{:?}", report.errors);
    }

    /// Production reads the host; only the tests swap the reading out.
    #[test]
    fn production_uploader_reads_the_host_disk() {
        let dest = tempfile::tempdir().unwrap();
        let uploader = SnapshotUploader::from_url(
            &format!("file://{}", dest.path().display()),
            "n",
            Duration::from_secs(60),
            test_seal(),
        )
        .unwrap();
        let read = (uploader.spool_space)(dest.path()).unwrap();
        assert!(read.total > 0);
        assert_eq!(read.total, host_disk_space(dest.path()).unwrap().total);
    }

    #[test]
    fn spool_keeps_five_percent_free_on_a_small_disk() {
        let space = DiskSpace {
            available: 30 * GIB,
            total: 100 * GIB,
        };
        assert_eq!(spool_quota(space), 25 * GIB);
    }

    /// 5% of 926 GiB is 46 GiB; capping the reserve at 10 GiB lets a disk
    /// with 35 GiB free still spool 25 GiB.
    #[test]
    fn spool_reserve_is_capped_on_a_large_disk() {
        let space = DiskSpace {
            available: 35 * GIB,
            total: 926 * GIB,
        };
        assert_eq!(spool_quota(space), 25 * GIB);
    }

    #[test]
    fn spool_quota_is_zero_inside_the_reserve() {
        let small = DiskSpace {
            available: 4 * GIB,
            total: 100 * GIB,
        };
        assert_eq!(spool_quota(small), 0);
        let large = DiskSpace {
            available: 9 * GIB,
            total: 4096 * GIB,
        };
        assert_eq!(spool_quota(large), 0);
    }

    /// One archive entry: path, type, link target and content.
    type ArchiveEntry = (PathBuf, tar::EntryType, Option<PathBuf>, Vec<u8>);

    /// Every entry of a sealed spool file, plus the whole tar stream.
    fn archive_entries(path: &Path) -> (Vec<ArchiveEntry>, Vec<u8>) {
        let raw = unsealed_tar(&std::fs::read(path).unwrap());
        let mut tar = tar::Archive::new(raw.as_slice());
        let mut entries = Vec::new();
        for entry in tar.entries().unwrap() {
            let mut entry = entry.unwrap();
            let name = entry.path().unwrap().into_owned();
            let kind = entry.header().entry_type();
            let target = entry.link_name().unwrap().map(|link| link.into_owned());
            let mut content = Vec::new();
            entry.read_to_end(&mut content).unwrap();
            entries.push((name, kind, target, content));
        }
        (entries, raw)
    }

    /// A workload owns its volume, so it can plant a symlink there to any
    /// host path. Bun archives the snapshot as root: following the link
    /// would copy the host file into the object store. The archive must
    /// hold the link itself, and nothing behind it.
    #[test]
    fn spool_archive_keeps_symlinks_as_links_and_never_reads_their_targets() {
        let host = tempfile::tempdir().unwrap();
        let marker = b"HOST-SECRET-7f3a9c";
        let secret_file = host.path().join("shadow");
        std::fs::write(&secret_file, marker).unwrap();
        let secret_dir = host.path().join("private");
        std::fs::create_dir(&secret_dir).unwrap();
        std::fs::write(secret_dir.join("key"), marker).unwrap();

        let snapshot = tempfile::tempdir().unwrap();
        std::fs::write(snapshot.path().join("state"), b"ordinary").unwrap();
        std::os::unix::fs::symlink(&secret_file, snapshot.path().join("file-link")).unwrap();
        std::os::unix::fs::symlink(&secret_dir, snapshot.path().join("dir-link")).unwrap();

        let spool = tempfile::tempdir().unwrap();
        let spooled = spool_archive(
            snapshot.path(),
            spool.path(),
            roomy_disk,
            std::time::Instant::now() + std::time::Duration::from_secs(60),
            &CancellationToken::new(),
            &test_seal(),
            [3; 32],
        )
        .unwrap();
        let (entries, raw) = archive_entries(spooled.file.path());

        for (link, target) in [("file-link", &secret_file), ("dir-link", &secret_dir)] {
            let entry = entries
                .iter()
                .find(|(name, ..)| name.ends_with(link))
                .unwrap_or_else(|| panic!("archive has no {link} entry: {entries:?}"));
            assert_eq!(entry.1, tar::EntryType::Symlink, "{link}");
            assert_eq!(entry.2.as_deref(), Some(target.as_path()), "{link}");
            assert!(entry.3.is_empty(), "{link} carries content");
        }
        assert!(
            !entries
                .iter()
                .any(|(name, ..)| name.ends_with("dir-link/key")),
            "the linked directory was descended into: {entries:?}"
        );
        assert!(
            !raw.windows(marker.len()).any(|window| window == marker),
            "a host file behind a symlink reached the archive"
        );
        assert!(
            entries
                .iter()
                .any(|(name, _, _, content)| name.ends_with("state") && content == b"ordinary")
        );
    }

    /// The export pass end to end: a link planted in the snapshot reaches a
    /// `file://` destination as a link, and the host file it names doesn't.
    #[tokio::test]
    async fn exported_archive_holds_a_planted_symlink_not_the_host_file() {
        let host = tempfile::tempdir().unwrap();
        let marker = b"HOST-SECRET-c41d08";
        let secret_file = host.path().join("shadow");
        std::fs::write(&secret_file, marker).unwrap();

        let volumes_dir = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let snapshot = meta("db", "/data", "1000", 1000);
        fake_snapshot(volumes_dir.path(), &snapshot, b"snapshot-content");
        let dir = SnapshotManager::new(volumes_dir.path()).snapshot_path(&snapshot);
        std::os::unix::fs::symlink(&secret_file, dir.join("planted")).unwrap();
        let uploader = file_uploader(dest.path(), "node-a");

        let report = tick(volumes_dir.path(), 7, Some(&uploader)).await;
        assert_eq!(report.uploaded, 1, "errors: {:?}", report.errors);
        let listed = SnapshotManager::new(volumes_dir.path())
            .list("default", "db")
            .unwrap();
        let archive = Path::new("/").join(&listed[0].exports[0].archive);
        let (entries, raw) = archive_entries(&archive);

        let planted = entries
            .iter()
            .find(|(name, ..)| name.ends_with("planted"))
            .unwrap_or_else(|| panic!("archive has no planted link: {entries:?}"));
        assert_eq!(planted.1, tar::EntryType::Symlink);
        assert_eq!(planted.2.as_deref(), Some(secret_file.as_path()));
        assert!(
            !raw.windows(marker.len()).any(|window| window == marker),
            "the host file behind the link reached the destination"
        );
    }

    // -- read back (#2115) -------------------------------------------------

    use crate::grill::archive::{ArchiveError, ArchiveStore};

    /// Export one snapshot holding `content` as `node` into `store`, and
    /// return the manifest key its receipt names.
    async fn export_one(
        store: &Arc<dyn ObjectStore>,
        node: &str,
        secs: u64,
        content: &[u8],
    ) -> String {
        export_app(store, "db", node, secs, content).await
    }

    async fn export_app(
        store: &Arc<dyn ObjectStore>,
        app: &str,
        node: &str,
        secs: u64,
        content: &[u8],
    ) -> String {
        let volumes_dir = tempfile::tempdir().unwrap();
        let snapshot = meta(app, "/data", &secs.to_string(), secs);
        fake_snapshot(volumes_dir.path(), &snapshot, content);
        let uploader = store_uploader(store.clone(), "memory:///shared", node);
        let report = tick(volumes_dir.path(), 7, Some(&uploader)).await;
        assert_eq!(report.uploaded, 1, "{:?}", report.errors);
        let listed = SnapshotManager::new(volumes_dir.path())
            .list("default", app)
            .unwrap();
        listed[0].exports[0].manifest.clone()
    }

    async fn get_json(store: &Arc<dyn ObjectStore>, key: &str) -> serde_json::Value {
        let key = object_store::path::Path::from(key);
        serde_json::from_slice(&store.get(&key).await.unwrap().bytes().await.unwrap()).unwrap()
    }

    async fn put_json(store: &Arc<dyn ObjectStore>, key: &str, json: &serde_json::Value) {
        let key = object_store::path::Path::from(key);
        store
            .put(&key, PutPayload::from(serde_json::to_vec(json).unwrap()))
            .await
            .unwrap();
    }

    async fn get_bytes(store: &Arc<dyn ObjectStore>, key: &str) -> Vec<u8> {
        let key = object_store::path::Path::from(key);
        store
            .get(&key)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
            .to_vec()
    }

    /// Put `bytes` beside `manifest_key`'s archive under their own digest's
    /// name, and point the manifest at them, as someone with write access
    /// to the bucket (and no key) can.
    async fn point_manifest_at(store: &Arc<dyn ObjectStore>, manifest_key: &str, bytes: Vec<u8>) {
        let mut json = get_json(store, manifest_key).await;
        let sha256 = hex::encode(Sha256::digest(&bytes));
        let directory = manifest_key.rsplit_once("/manifests/").unwrap().0;
        let archive = format!(
            "{directory}/archives/{}",
            crate::grill::archive::archive_file_name(&sha256)
        );
        json["archive"] = archive.clone().into();
        json["sha256"] = sha256.into();
        json["archive_bytes"] = bytes.len().into();
        store
            .put(
                &object_store::path::Path::from(archive.as_str()),
                PutPayload::from(bytes),
            )
            .await
            .unwrap();
        put_json(store, manifest_key, &json).await;
    }

    fn read_back(store: &Arc<dyn ObjectStore>) -> ArchiveStore {
        ArchiveStore::new(store.clone(), object_store::path::Path::default())
    }

    async fn restore_code(
        store: &Arc<dyn ObjectStore>,
        manifest: &str,
        seal: &Arc<ArchiveSeal>,
    ) -> (&'static str, String) {
        let out = tempfile::tempdir().unwrap();
        let destination = out.path().join("restored");
        let error = read_back(store)
            .restore_into(manifest, seal, &destination)
            .await
            .expect_err("the restore must fail");
        assert!(
            !destination.exists(),
            "a failed restore left {destination:?}"
        );
        let leftovers: Vec<_> = std::fs::read_dir(out.path()).unwrap().collect();
        assert!(leftovers.is_empty(), "a failed restore left {leftovers:?}");
        (error.code(), error.to_string())
    }

    async fn stored_archive_key(store: &Arc<dyn ObjectStore>) -> object_store::path::Path {
        let all = objects(store.as_ref()).await;
        object_store::path::Path::from(archives(&all)[0].0.as_str())
    }

    #[tokio::test]
    async fn an_exported_archive_restores_to_the_snapshot_files() {
        let volumes_dir = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let snapshot = meta("db", "/data", "1000", 1000);
        fake_snapshot(volumes_dir.path(), &snapshot, b"snapshot-content");
        let dir = SnapshotManager::new(volumes_dir.path()).snapshot_path(&snapshot);
        std::fs::create_dir(dir.join("nested")).unwrap();
        std::fs::write(dir.join("nested/more"), b"more").unwrap();
        let uploader = file_uploader(dest.path(), "node-a");
        let report = tick(volumes_dir.path(), 7, Some(&uploader)).await;
        assert_eq!(report.uploaded, 1, "{:?}", report.errors);
        let receipt = SnapshotManager::new(volumes_dir.path())
            .list("default", "db")
            .unwrap()[0]
            .exports[0]
            .clone();

        let store = ArchiveStore::from_url(&format!("file://{}", dest.path().display())).unwrap();
        let out = tempfile::tempdir().unwrap();
        let manifest = store
            .restore_into(
                &receipt.manifest,
                &test_seal(),
                &out.path().join("restored"),
            )
            .await
            .unwrap();
        assert_eq!(manifest.snapshot, "1000");
        assert_eq!(manifest.sha256, receipt.sha256);
        let restored = out.path().join("restored");
        assert_eq!(
            std::fs::read(restored.join("state")).unwrap(),
            b"snapshot-content"
        );
        assert_eq!(
            std::fs::read(restored.join("nested/more")).unwrap(),
            b"more"
        );
        // The download was checked and then removed.
        let left: Vec<_> = std::fs::read_dir(out.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, vec![std::ffi::OsString::from("restored")]);
    }

    #[tokio::test]
    async fn the_manifest_names_the_cluster_the_volume_and_what_the_archive_keeps() {
        let volumes_dir = tempfile::tempdir().unwrap();
        let volumes = VolumeManager::new(volumes_dir.path());
        volumes
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        let snapshot = meta("db", "/data", "1000", 1000);
        fake_snapshot(volumes_dir.path(), &snapshot, b"x");
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let uploader = store_uploader(store.clone(), "memory:///shared", "node-a");
        let report = tick(volumes_dir.path(), 7, Some(&uploader)).await;
        assert_eq!(report.uploaded, 1, "{:?}", report.errors);

        let listed = read_back(&store).list("default", "db").await.unwrap();
        let manifest = listed[0].manifest.as_ref().unwrap();
        assert_eq!(manifest.schema, 2);
        assert_eq!(manifest.cluster, TEST_CLUSTER);
        assert_eq!(manifest.written_by, env!("CARGO_PKG_VERSION"));
        assert_eq!(
            manifest.volume.backend,
            volumes
                .backend_of(&volumes_dir.path().join("default/db/data"))
                .unwrap()
        );
        assert_eq!(manifest.volume.size_bytes, None);
        assert!(
            manifest
                .drops
                .contains(&crate::grill::archive::tree::FileProperty::ExtendedAttributes)
        );
        assert!(
            manifest
                .keeps
                .contains(&crate::grill::archive::tree::FileProperty::Hardlinks)
        );
    }

    #[tokio::test]
    async fn a_corrupted_archive_fails_restore_as_corrupted() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let manifest = export_one(&store, "node-a", 1000, &incompressible(200_000)).await;
        let key = stored_archive_key(&store).await;
        let mut bytes = store
            .get(&key)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
            .to_vec();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0x01;
        store.put(&key, PutPayload::from(bytes)).await.unwrap();

        let (code, message) = restore_code(&store, &manifest, &test_seal()).await;
        assert_eq!(code, "corrupted", "{message}");
        assert!(message.contains("hash to"), "{message}");
    }

    #[tokio::test]
    async fn a_truncated_archive_fails_restore_as_truncated() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let manifest = export_one(&store, "node-a", 1000, &incompressible(200_000)).await;
        let key = stored_archive_key(&store).await;
        let bytes = store.get(&key).await.unwrap().bytes().await.unwrap();
        store
            .put(&key, PutPayload::from(bytes.slice(..bytes.len() / 3)))
            .await
            .unwrap();

        let (code, message) = restore_code(&store, &manifest, &test_seal()).await;
        assert_eq!(code, "truncated", "{message}");
    }

    #[tokio::test]
    async fn an_archive_sealed_under_another_key_fails_restore_as_wrong_key() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let manifest = export_one(&store, "node-a", 1000, b"secret rows").await;
        let other_key = Arc::new(ArchiveSeal::new([9; 32], TEST_CLUSTER.to_string()));
        let (code, message) = restore_code(&store, &manifest, &other_key).await;
        assert_eq!(code, "wrong_key", "{message}");
        assert!(message.contains("another master key"), "{message}");
    }

    #[tokio::test]
    async fn an_archive_from_another_cluster_fails_restore_as_other_cluster() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let manifest = export_one(&store, "node-a", 1000, b"rows").await;
        let elsewhere = Arc::new(ArchiveSeal::new(
            [7; 32],
            "sha256:another-cluster".to_string(),
        ));
        let (code, message) = restore_code(&store, &manifest, &elsewhere).await;
        assert_eq!(code, "other_cluster", "{message}");
        assert!(message.contains("sha256:test-cluster"), "{message}");
    }

    /// A manifest only names its cluster; the archive's own header says it
    /// too, under the seal, so editing the manifest doesn't get another
    /// cluster's archive restored.
    #[tokio::test]
    async fn a_manifest_edited_to_name_this_cluster_still_fails_as_other_cluster() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let manifest_key = export_one(&store, "node-a", 1000, b"rows").await;
        let key = object_store::path::Path::from(manifest_key.as_str());
        let mut json: serde_json::Value =
            serde_json::from_slice(&store.get(&key).await.unwrap().bytes().await.unwrap()).unwrap();
        json["cluster"] = "sha256:another-cluster".into();
        store
            .put(&key, PutPayload::from(serde_json::to_vec(&json).unwrap()))
            .await
            .unwrap();
        let elsewhere = Arc::new(ArchiveSeal::new(
            [7; 32],
            "sha256:another-cluster".to_string(),
        ));
        let (code, message) = restore_code(&store, &manifest_key, &elsewhere).await;
        assert_eq!(code, "other_cluster", "{message}");
    }

    #[tokio::test]
    async fn a_manifest_this_release_cannot_read_fails_restore_by_name() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let key = object_store::path::Path::from(
            "default/db/node-a/data/manifests/1000000000000-1000-0000000000000000.json",
        );
        let schema_1 = serde_json::json!({
            "schema": 1, "node": "node-a", "namespace": "default", "app": "db",
            "volume_path": "/data", "snapshot": "1000",
            "created_at": {"secs_since_epoch": 1000, "nanos_since_epoch": 0},
            "snapshot_bytes": 0, "archive": "default/db/node-a/data/archives/sha256-00.tar.gz",
            "sha256": "00", "archive_bytes": 1
        });
        store
            .put(&key, PutPayload::from(schema_1.to_string()))
            .await
            .unwrap();

        let (code, message) = restore_code(&store, key.as_ref(), &test_seal()).await;
        assert_eq!(code, "manifest_unreadable", "{message}");
        assert!(message.contains(key.as_ref()), "{message}");
        assert!(message.contains("written before 0.4.2"), "{message}");
    }

    /// #3257 review: someone with write access to the bucket points one
    /// app's manifest at another app's archive. The victim's data must not
    /// unpack as the attacker's volume.
    #[tokio::test]
    async fn one_app_manifest_pointed_at_another_app_archive_is_refused() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let victim = export_app(&store, "db", "node-a", 1000, b"victim rows").await;
        let attacker = export_app(&store, "web", "node-a", 1000, b"web").await;
        let victim_json = get_json(&store, &victim).await;
        let bytes = get_bytes(&store, victim_json["archive"].as_str().unwrap()).await;
        point_manifest_at(&store, &attacker, bytes).await;

        let (code, message) = restore_code(&store, &attacker, &test_seal()).await;
        assert_eq!(code, "manifest_mismatch", "{message}");
        assert!(message.contains("another snapshot"), "{message}");
    }

    /// An older snapshot's archive served under a newer manifest would roll
    /// the volume back while everything said "newest".
    #[tokio::test]
    async fn an_older_snapshot_archive_under_a_newer_manifest_is_refused() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let old = export_one(&store, "node-a", 1000, b"old rows").await;
        let new = export_one(&store, "node-a", 2000, b"new rows").await;
        let old_json = get_json(&store, &old).await;
        let bytes = get_bytes(&store, old_json["archive"].as_str().unwrap()).await;
        point_manifest_at(&store, &new, bytes).await;

        let (code, message) = restore_code(&store, &new, &test_seal()).await;
        assert_eq!(code, "manifest_mismatch", "{message}");
    }

    /// The fields the salt doesn't cover (the volume's owner, size and
    /// backend among them) are covered by the manifest's authentication.
    #[tokio::test]
    async fn a_manifest_with_an_edited_field_is_refused() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let manifest = export_one(&store, "node-a", 1000, b"rows").await;
        let mut json = get_json(&store, &manifest).await;
        json["volume"]["owner"] = serde_json::json!({"uid": 0, "gid": 0});
        put_json(&store, &manifest, &json).await;

        let (code, message) = restore_code(&store, &manifest, &test_seal()).await;
        assert_eq!(code, "manifest_mismatch", "{message}");
        assert!(message.contains("authentication"), "{message}");
    }

    #[tokio::test]
    async fn a_manifest_filed_under_another_app_is_refused() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let manifest = export_one(&store, "node-a", 1000, b"rows").await;
        let moved = manifest.replace("/db/", "/web/");
        put_json(&store, &moved, &get_json(&store, &manifest).await).await;

        let (code, message) = restore_code(&store, &moved, &test_seal()).await;
        assert_eq!(code, "manifest_mismatch", "{message}");
        let listed = read_back(&store).list("default", "web").await.unwrap();
        assert_eq!(
            listed[0].manifest.as_ref().unwrap_err().code(),
            "manifest_mismatch"
        );
    }

    #[tokio::test]
    async fn an_oversized_manifest_is_unreadable() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let manifest = export_one(&store, "node-a", 1000, b"rows").await;
        let mut json = get_json(&store, &manifest).await;
        json["padding"] = "x".repeat(70 * 1024).into();
        put_json(&store, &manifest, &json).await;
        let (code, message) = restore_code(&store, &manifest, &test_seal()).await;
        assert_eq!(code, "manifest_unreadable", "{message}");
    }

    /// The chunk tags are the last line: even with the manifest's digest,
    /// size, name and authentication all made to match a tampered archive
    /// (which takes the master key), the restore fails as corrupted and
    /// leaves nothing behind.
    #[tokio::test]
    async fn a_tampered_chunk_with_everything_else_fixed_up_fails_as_corrupted() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let manifest = export_one(&store, "node-a", 1000, &incompressible(300_000)).await;
        let json = get_json(&store, &manifest).await;
        let mut bytes = get_bytes(&store, json["archive"].as_str().unwrap()).await;
        let in_a_chunk = bytes.len() - 1000;
        bytes[in_a_chunk] ^= 0x10;
        point_manifest_at(&store, &manifest, bytes).await;
        let mut fixed: crate::grill::archive::ArchiveManifest =
            serde_json::from_value(get_json(&store, &manifest).await).unwrap();
        crate::grill::archive::authenticate_manifest(&mut fixed, &test_seal()).unwrap();
        put_json(&store, &manifest, &serde_json::to_value(&fixed).unwrap()).await;

        let (code, message) = restore_code(&store, &manifest, &test_seal()).await;
        assert_eq!(code, "corrupted", "{message}");
        assert!(message.contains("fails authentication"), "{message}");
    }

    #[tokio::test]
    async fn a_missing_archive_fails_restore_as_missing() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let manifest = export_one(&store, "node-a", 1000, b"rows").await;
        store
            .delete(&stored_archive_key(&store).await)
            .await
            .unwrap();
        let (code, message) = restore_code(&store, &manifest, &test_seal()).await;
        assert_eq!(code, "archive_missing", "{message}");
    }

    #[tokio::test]
    async fn a_restore_never_unpacks_over_an_existing_directory() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let manifest = export_one(&store, "node-a", 1000, b"rows").await;
        let out = tempfile::tempdir().unwrap();
        std::fs::write(out.path().join("keep"), b"mine").unwrap();
        let error = read_back(&store)
            .restore_into(&manifest, &test_seal(), out.path())
            .await
            .unwrap_err();
        assert!(
            matches!(error, ArchiveError::DestinationExists { .. }),
            "{error}"
        );
        assert_eq!(std::fs::read(out.path().join("keep")).unwrap(), b"mine");
    }

    /// Room enough for any test archive.
    const ROOMY: crate::grill::archive::Room = crate::grill::archive::Room {
        free_bytes: u64::MAX,
        volume_size: None,
        unpacks_here: true,
    };

    fn db_data() -> crate::grill::archive::ArchiveVolume {
        crate::grill::archive::ArchiveVolume {
            namespace: "default".into(),
            app: "db".into(),
            volume_path: "/data".into(),
        }
    }

    /// #2115: a restore unpacks into a move's private staging, which the
    /// target made (a subvolume or a mounted image, so it can't be created
    /// by the reader), and counts its progress as it goes.
    #[tokio::test]
    async fn a_restore_into_staging_unpacks_into_the_empty_directory_and_counts_its_bytes() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let manifest = export_one(&store, "node-a", 1000, &incompressible(100_000)).await;
        let out = tempfile::tempdir().unwrap();
        let staging = out.path().join("data.move-staged-m1");
        std::fs::create_dir(&staging).unwrap();
        let progress = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let entries = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let read = read_back(&store)
            .restore_into_staging(
                &manifest,
                &test_seal(),
                &staging,
                &db_data(),
                ROOMY,
                crate::grill::archive::RestoreCounts {
                    bytes: progress.clone(),
                    entries: entries.clone(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(staging.join("state")).unwrap(),
            incompressible(100_000)
        );
        let counted = progress.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            counted >= 2 * read.archive_bytes,
            "downloaded then read: {counted} of {}",
            read.archive_bytes
        );
        // The archive holds one file, `state`: a restore's note counts it.
        assert_eq!(entries.load(std::sync::atomic::Ordering::Relaxed), 1);
        let left: Vec<_> = std::fs::read_dir(out.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, vec![std::ffi::OsString::from("data.move-staged-m1")]);
    }

    /// #2115 (the #3257 re-check): a manifest whose `archive_bytes` was
    /// changed is refused by its tag before a byte of the archive is
    /// downloaded: only the header's few bytes are read, and the progress
    /// that counts the download stays at zero.
    #[tokio::test]
    async fn a_tampered_archive_size_is_refused_before_the_archive_downloads() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let manifest = export_one(&store, "node-a", 1000, &incompressible(100_000)).await;
        let key = object_store::path::Path::from(manifest.as_str());
        let bytes = store.get(&key).await.unwrap().bytes().await.unwrap();
        let mut json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        json["archive_bytes"] = serde_json::json!(1u64 << 40);
        store
            .put(&key, PutPayload::from(serde_json::to_vec(&json).unwrap()))
            .await
            .unwrap();
        let out = tempfile::tempdir().unwrap();
        let staging = out.path().join("staged");
        std::fs::create_dir(&staging).unwrap();
        let progress = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let error = read_back(&store)
            .restore_into_staging(
                &manifest,
                &test_seal(),
                &staging,
                &db_data(),
                ROOMY,
                crate::grill::archive::RestoreCounts {
                    bytes: progress.clone(),
                    entries: Arc::default(),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), "manifest_mismatch", "{error}");
        assert_eq!(progress.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(
            std::fs::read_dir(out.path()).unwrap().count(),
            1,
            "no spool"
        );

        // A wrong key is still told apart from a tampered manifest.
        let other_key = Arc::new(ArchiveSeal::new([9; 32], TEST_CLUSTER.to_string()));
        let error = read_back(&store)
            .restore_into_staging(
                &manifest,
                &other_key,
                &staging,
                &db_data(),
                ROOMY,
                crate::grill::archive::RestoreCounts {
                    bytes: progress.clone(),
                    entries: Arc::default(),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), "wrong_key", "{error}");
        assert_eq!(progress.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    /// #3265 review: an archive that can't fit is refused by the
    /// authenticated manifest's sizes before a byte downloads, for good:
    /// bigger than the volume's size, or than the volumes filesystem's free
    /// space for the spool and the files.
    #[tokio::test]
    async fn an_archive_that_cant_fit_is_refused_before_it_downloads() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let manifest = export_one(&store, "node-a", 1000, &incompressible(100_000)).await;
        let out = tempfile::tempdir().unwrap();
        let staging = out.path().join("staged");
        std::fs::create_dir(&staging).unwrap();
        let progress = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let cramped = crate::grill::archive::Room {
            free_bytes: 50_000,
            ..ROOMY
        };
        let error = read_back(&store)
            .restore_into_staging(
                &manifest,
                &test_seal(),
                &staging,
                &db_data(),
                cramped,
                crate::grill::archive::RestoreCounts {
                    bytes: progress.clone(),
                    entries: Arc::default(),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), "no_space", "{error}");
        assert!(!crate::moves::restore::worth_retrying(&error));
        let small = crate::grill::archive::Room {
            volume_size: Some(1_000),
            ..ROOMY
        };
        let listed = read_back(&store).list("default", "db").await.unwrap();
        let snapshot_bytes = listed[0].manifest.as_ref().unwrap().snapshot_bytes;
        if snapshot_bytes > 1_000 {
            let error = read_back(&store)
                .restore_into_staging(
                    &manifest,
                    &test_seal(),
                    &staging,
                    &db_data(),
                    small,
                    crate::grill::archive::RestoreCounts {
                        bytes: progress.clone(),
                        entries: Arc::default(),
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(error.code(), "volume_too_small", "{error}");
        }
        assert_eq!(progress.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(
            std::fs::read_dir(out.path()).unwrap().count(),
            1,
            "no spool"
        );
    }

    /// The room check on its own: the files must fit the volume's size, and
    /// the spool plus the files (or the spool alone, for a loop image
    /// allocated beforehand) the free space with a tenth spare.
    #[test]
    fn the_room_check_counts_the_spool_and_the_files_where_they_land() {
        let mut manifest = crate::grill::archive::manifest::tests::sample();
        manifest.archive_bytes = 100;
        manifest.snapshot_bytes = 1_000;
        let room = |free, size, unpacks_here| crate::grill::archive::Room {
            free_bytes: free,
            volume_size: size,
            unpacks_here,
        };
        assert!(room(1_210, None, true).check(&manifest).is_ok());
        assert_eq!(
            room(1_209, None, true).check(&manifest).unwrap_err().code(),
            "no_space"
        );
        assert!(room(110, Some(1_000), false).check(&manifest).is_ok());
        assert_eq!(
            room(u64::MAX, Some(999), true)
                .check(&manifest)
                .unwrap_err()
                .code(),
            "volume_too_small"
        );
    }

    /// #2115: an archive of another app or volume never lands in a volume,
    /// and a failed restore leaves the staging there, empty, for its owner
    /// to discard; one that isn't empty is never unpacked over.
    #[tokio::test]
    async fn a_restore_into_staging_refuses_another_volume_and_a_full_staging() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let manifest = export_one(&store, "node-a", 1000, b"rows").await;
        let out = tempfile::tempdir().unwrap();
        let staging = out.path().join("staged");
        std::fs::create_dir(&staging).unwrap();
        let progress = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let other = crate::grill::archive::ArchiveVolume {
            volume_path: "/logs".into(),
            ..db_data()
        };
        let error = read_back(&store)
            .restore_into_staging(
                &manifest,
                &test_seal(),
                &staging,
                &other,
                ROOMY,
                crate::grill::archive::RestoreCounts {
                    bytes: progress.clone(),
                    entries: Arc::default(),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), "other_volume", "{error}");

        std::fs::write(staging.join("keep"), b"mine").unwrap();
        let error = read_back(&store)
            .restore_into_staging(
                &manifest,
                &test_seal(),
                &staging,
                &db_data(),
                ROOMY,
                crate::grill::archive::RestoreCounts {
                    bytes: progress.clone(),
                    entries: Arc::default(),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), "destination_exists", "{error}");
        assert_eq!(std::fs::read(staging.join("keep")).unwrap(), b"mine");

        std::fs::remove_file(staging.join("keep")).unwrap();
        let other_key = Arc::new(ArchiveSeal::new([9; 32], TEST_CLUSTER.to_string()));
        let error = read_back(&store)
            .restore_into_staging(
                &manifest,
                &other_key,
                &staging,
                &db_data(),
                ROOMY,
                crate::grill::archive::RestoreCounts {
                    bytes: progress,
                    entries: Arc::default(),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), "wrong_key", "{error}");
        assert!(staging.is_dir(), "the staging stays");
        assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 0, "emptied");
        assert_eq!(
            std::fs::read_dir(out.path()).unwrap().count(),
            1,
            "no spool left"
        );
    }

    #[tokio::test]
    async fn list_finds_every_node_archives_newest_first_without_a_key() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        export_one(&store, "node-a", 1000, b"a-old").await;
        export_one(&store, "node-b", 3000, b"b-new").await;
        export_one(&store, "node-a", 2000, b"a-middle").await;
        // Another app's archive is never listed.
        let volumes_dir = tempfile::tempdir().unwrap();
        let other = meta("web", "/data", "4000", 4000);
        fake_snapshot(volumes_dir.path(), &other, b"web");
        let uploader = store_uploader(store.clone(), "memory:///shared", "node-c");
        tick(volumes_dir.path(), 7, Some(&uploader)).await;
        // A manifest nothing can read is listed with its reason.
        store
            .put(
                &object_store::path::Path::from(
                    "default/db/node-c/data/manifests/2500000000000-x-0000000000000000.json",
                ),
                PutPayload::from("not json"),
            )
            .await
            .unwrap();

        let listed = read_back(&store).list("default", "db").await.unwrap();
        let summary: Vec<(String, String)> = listed
            .iter()
            .map(|listed| match &listed.manifest {
                Ok(manifest) => (manifest.node.clone(), manifest.snapshot.clone()),
                Err(e) => ("?".to_string(), e.code().to_string()),
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("node-b".to_string(), "3000".to_string()),
                ("?".to_string(), "manifest_unreadable".to_string()),
                ("node-a".to_string(), "2000".to_string()),
                ("node-a".to_string(), "1000".to_string()),
            ]
        );
    }

    /// #2115 (the clean-machine drill): a volume whose mount path has
    /// several segments, as PostgreSQL's `/var/lib/postgresql/data` has, is
    /// stored under one escaped key segment. Its manifests list as readable
    /// and it restores, whether the key comes from the listing or from the
    /// export's receipt.
    #[tokio::test]
    async fn a_nested_volume_path_lists_and_restores() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let volumes_dir = tempfile::tempdir().unwrap();
        let snapshot = meta("db", "/var/lib/postgresql/data", "1000", 1000);
        fake_snapshot(volumes_dir.path(), &snapshot, b"rows");
        let uploader = store_uploader(store.clone(), "memory:///shared", "node-a");
        let report = tick(volumes_dir.path(), 7, Some(&uploader)).await;
        assert_eq!(report.uploaded, 1, "{:?}", report.errors);
        let receipt = SnapshotManager::new(volumes_dir.path())
            .list("default", "db")
            .unwrap()[0]
            .exports[0]
            .manifest
            .clone();

        let listed = read_back(&store).list("default", "db").await.unwrap();
        assert_eq!(listed.len(), 1);
        let manifest = listed[0].manifest.as_ref().expect("a readable manifest");
        assert_eq!(manifest.volume_path, "/var/lib/postgresql/data");
        assert_eq!(listed[0].manifest_key, receipt);

        let volume = crate::grill::archive::ArchiveVolume {
            namespace: "default".into(),
            app: "db".into(),
            volume_path: "/var/lib/postgresql/data".into(),
        };
        let out = tempfile::tempdir().unwrap();
        let staging = out.path().join("data.move-staged-m1");
        std::fs::create_dir(&staging).unwrap();
        read_back(&store)
            .restore_into_staging(
                &listed[0].manifest_key,
                &test_seal(),
                &staging,
                &volume,
                ROOMY,
                crate::grill::archive::RestoreCounts::default(),
            )
            .await
            .unwrap();
        assert_eq!(std::fs::read(staging.join("state")).unwrap(), b"rows");
    }

    /// The same snapshot always seals to the same bytes, so a retried
    /// export after a lost receipt lands on the archive already there.
    #[tokio::test]
    async fn a_reexported_snapshot_seals_to_the_same_archive() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let volumes_dir = tempfile::tempdir().unwrap();
        let snapshot = meta("db", "/data", "1000", 1000);
        fake_snapshot(volumes_dir.path(), &snapshot, &incompressible(100_000));
        let uploader = store_uploader(store.clone(), "memory:///shared", "node-a");
        tick(volumes_dir.path(), 7, Some(&uploader)).await;
        let first = objects(store.as_ref()).await;
        forget_receipts(volumes_dir.path(), &snapshot);
        let report = tick(volumes_dir.path(), 7, Some(&uploader)).await;
        assert_eq!(report.uploaded, 1, "{:?}", report.errors);
        assert_eq!(objects(store.as_ref()).await, first);
    }

    // -- round trips on Btrfs (#2115; Linux, root, RELIABURGER_BTRFS_TESTS=1) --
    //
    // Each test fills a real Btrfs volume with one kind of file property,
    // lets the sweep snapshot and export it, restores the archive, and
    // compares. One test per property, as #657's S13 list asks of moves.

    /// A loop-mounted Btrfs filesystem for one test, unmounted on drop.
    #[cfg(target_os = "linux")]
    struct ScratchBtrfs {
        mount: PathBuf,
        _scratch: tempfile::TempDir,
    }

    #[cfg(target_os = "linux")]
    impl ScratchBtrfs {
        fn new() -> Self {
            assert!(
                std::env::var("RELIABURGER_BTRFS_TESTS").is_ok(),
                "set RELIABURGER_BTRFS_TESTS=1 after provisioning Btrfs tools and root access"
            );
            let run = |program: &str, args: &[&str]| {
                let status = std::process::Command::new(program)
                    .args(args)
                    .status()
                    .unwrap();
                assert!(status.success(), "{program} {args:?} failed");
            };
            let scratch = tempfile::tempdir().unwrap();
            let image = scratch.path().join("btrfs.img");
            let mount = scratch.path().join("mnt");
            std::fs::create_dir_all(&mount).unwrap();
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
                mount,
                _scratch: scratch,
            }
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for ScratchBtrfs {
        fn drop(&mut self) {
            let _ = std::process::Command::new("umount")
                .arg(&self.mount)
                .status();
        }
    }

    /// A Btrfs volume filled by `fill`, snapshotted and exported by the
    /// sweep, then restored: the live volume, the restored copy and the
    /// manifest.
    #[cfg(target_os = "linux")]
    struct RoundTrip {
        live: PathBuf,
        restored: PathBuf,
        manifest: crate::grill::archive::ArchiveManifest,
        _fs: ScratchBtrfs,
        _destination: tempfile::TempDir,
    }

    /// #3350 on real Btrfs: after a failover set the old copy aside, the
    /// sweep snapshots and uploads the app's volume only.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
    async fn btrfs_sweep_uploads_the_volume_and_not_its_tombstone() {
        let fs = ScratchBtrfs::new();
        let volumes_dir = fs.mount.join("volumes");
        std::fs::create_dir(&volumes_dir).unwrap();
        let volumes = VolumeManager::new(&volumes_dir);
        let old = volumes
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        crate::moves::volume::tombstone(&old, crate::moves::MoveId(1), 0).unwrap();
        volumes
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        let destination = tempfile::tempdir().unwrap();
        let mut uploader = SnapshotUploader::from_url(
            &format!("file://{}", destination.path().display()),
            "node-a",
            Duration::from_secs(120),
            test_seal(),
        )
        .unwrap();
        uploader.spool_space = roomy_disk;
        let report = snapshot_tick(
            &volumes_dir,
            7,
            Some(&uploader),
            SystemTime::now(),
            &SettledScope::Everything,
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(
            (report.created, report.uploaded),
            (1, 1),
            "{:?}",
            report.errors
        );
        let listed = ArchiveStore::from_url(&format!("file://{}", destination.path().display()))
            .unwrap()
            .list("default", "db")
            .await
            .unwrap();
        let volumes: Vec<_> = listed
            .into_iter()
            .map(|archive| archive.manifest.unwrap().volume_path)
            .collect();
        assert_eq!(volumes, ["/data"]);
    }

    /// #3367 on real Btrfs: an app writes after its last sweep and is
    /// stopped. Its last snapshot holds that write, is uploaded, and is what
    /// a restore with no `--archive` takes.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
    async fn btrfs_a_restore_takes_a_stopped_apps_last_snapshot() {
        const NODE: &str = "node-a";
        let fs = ScratchBtrfs::new();
        let volumes_dir = fs.mount.join("volumes");
        std::fs::create_dir(&volumes_dir).unwrap();
        let live = VolumeManager::new(&volumes_dir)
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        let destination = tempfile::tempdir().unwrap();
        let url = format!("file://{}", destination.path().display());
        let mut uploader =
            SnapshotUploader::from_url(&url, NODE, Duration::from_secs(120), test_seal()).unwrap();
        uploader.spool_space = roomy_disk;
        let sweeps = SnapshotSweeps {
            volumes_dir: volumes_dir.clone(),
            retain: 7,
            interval: Duration::from_secs(86_400),
            node: NODE.to_string(),
            membership: Membership::Cluster,
            uploader: Some(uploader),
        };
        let finals = sweeps.register_final_snapshots();
        std::fs::write(live.join("rows"), b"at the sweep").unwrap();
        let shutdown = CancellationToken::new();
        let swept = snapshot_tick(
            &volumes_dir,
            7,
            sweeps.uploader.as_ref(),
            SystemTime::UNIX_EPOCH + Duration::from_secs(1000),
            &SettledScope::Everything,
            &shutdown,
        )
        .await;
        assert_eq!((swept.created, swept.uploaded), (1, 1), "{swept:?}");

        std::fs::write(live.join("rows"), b"the last write").unwrap();
        let db = AppId::new("db", "default");
        final_snapshots(NODE)
            .unwrap()
            .take(&db, SystemTime::UNIX_EPOCH + Duration::from_secs(2000))
            .await;
        let (reports, mut received) = tokio::sync::mpsc::unbounded_channel();
        tokio::select! {
            () = sweeps.run(finals, &shutdown, move |report| {
                let _ = reports.send(report.clone());
            }) => panic!("the sweeps ended"),
            report = received.recv() => {
                let report = report.unwrap();
                assert_eq!((report.created, report.uploaded), (1, 1), "{report:?}");
            }
        }
        let kept = SnapshotManager::new(&volumes_dir)
            .list("default", "db")
            .unwrap()
            .into_iter()
            .find(|meta| meta.name == "2000")
            .expect("the last snapshot");
        let kept = SnapshotManager::new(&volumes_dir).snapshot_path(&kept);
        assert_eq!(std::fs::read(kept.join("rows")).unwrap(), b"the last write");

        let listed = ArchiveStore::from_url(&url)
            .unwrap()
            .list("default", "db")
            .await
            .unwrap();
        let last = listed
            .iter()
            .find(|archive| {
                archive
                    .manifest
                    .as_ref()
                    .is_ok_and(|m| m.snapshot == "2000")
            })
            .map(|archive| archive.manifest_key.clone())
            .expect("its archive");
        let history = crate::relish::commands::AppHistory {
            handovers: Vec::new(),
            homes: vec![NODE.to_string()],
        };
        let chosen =
            crate::relish::commands::choose_archives(listed, &[], &["/data".into()], &history)
                .unwrap();
        assert_eq!(chosen.archives[0].manifest, last);
    }

    #[cfg(target_os = "linux")]
    async fn btrfs_round_trip(fill: impl FnOnce(&Path) + Send + 'static) -> RoundTrip {
        let fs = ScratchBtrfs::new();
        let volumes_dir = fs.mount.join("volumes");
        std::fs::create_dir(&volumes_dir).unwrap();
        let live = VolumeManager::new(&volumes_dir)
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        assert_eq!(
            VolumeManager::new(&volumes_dir).backend_of(&live),
            Some(crate::grill::btrfs::VolumeBackend::BtrfsSubvolume)
        );
        let filled = live.clone();
        tokio::task::spawn_blocking(move || fill(&filled))
            .await
            .unwrap();

        let destination = tempfile::tempdir().unwrap();
        let mut uploader = SnapshotUploader::from_url(
            &format!("file://{}", destination.path().display()),
            "node-a",
            Duration::from_secs(120),
            test_seal(),
        )
        .unwrap();
        uploader.spool_space = roomy_disk;
        let report = snapshot_tick(
            &volumes_dir,
            7,
            Some(&uploader),
            SystemTime::now(),
            &SettledScope::Everything,
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(
            (report.created, report.uploaded),
            (1, 1),
            "{:?}",
            report.errors
        );
        let receipt = SnapshotManager::new(&volumes_dir)
            .list("default", "db")
            .unwrap()[0]
            .exports[0]
            .clone();

        let restored = fs.mount.join("restored");
        let manifest = ArchiveStore::from_url(&format!("file://{}", destination.path().display()))
            .unwrap()
            .restore_into(&receipt.manifest, &test_seal(), &restored)
            .await
            .unwrap();
        RoundTrip {
            live,
            restored,
            manifest,
            _fs: fs,
            _destination: destination,
        }
    }

    #[cfg(target_os = "linux")]
    fn owner_of(path: &Path) -> (u32, u32) {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(path).unwrap();
        (metadata.uid(), metadata.gid())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
    async fn btrfs_archive_round_trip_keeps_ownership() {
        let trip = btrfs_round_trip(|live| {
            let volumes_dir = live.ancestors().nth(3).unwrap().to_path_buf();
            std::fs::create_dir(live.join("pgdata")).unwrap();
            std::fs::write(live.join("pgdata/table"), b"rows").unwrap();
            std::fs::write(live.join("other"), b"o").unwrap();
            std::os::unix::fs::symlink("pgdata/table", live.join("link")).unwrap();
            // The hand-over a container start does: the tree to 999:999.
            crate::grill::volume::hand_to_container_user(
                &volumes_dir,
                live,
                crate::grill::volume::VolumeOwner { uid: 999, gid: 999 },
            )
            .unwrap();
            std::os::unix::fs::lchown(live.join("other"), Some(1234), Some(2345)).unwrap();
            std::os::unix::fs::lchown(live.join("link"), Some(4567), Some(4567)).unwrap();
        })
        .await;
        for (path, owner) in [
            ("", (999, 999)),
            ("pgdata", (999, 999)),
            ("pgdata/table", (999, 999)),
            ("other", (1234, 2345)),
            ("link", (4567, 4567)),
        ] {
            assert_eq!(owner_of(&trip.live.join(path)), owner, "live {path}");
            assert_eq!(
                owner_of(&trip.restored.join(path)),
                owner,
                "restored {path}"
            );
        }
        assert_eq!(
            trip.manifest.volume.owner,
            Some(crate::grill::volume::VolumeOwner { uid: 999, gid: 999 })
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
    async fn btrfs_archive_round_trip_keeps_modes() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let modes = [
            ("setuid", 0o4755),
            ("private", 0o600),
            ("script", 0o750),
            ("shared", 0o1777),
            ("locked", 0o500),
        ];
        let trip = btrfs_round_trip(move |live| {
            for (name, mode) in modes {
                if name == "shared" || name == "locked" {
                    std::fs::create_dir(live.join(name)).unwrap();
                } else {
                    std::fs::write(live.join(name), name).unwrap();
                }
                std::fs::set_permissions(live.join(name), PermissionsExt::from_mode(mode)).unwrap();
            }
            std::fs::set_permissions(live, PermissionsExt::from_mode(0o750)).unwrap();
        })
        .await;
        for (name, mode) in modes {
            let restored = std::fs::metadata(trip.restored.join(name)).unwrap().mode() & 0o7777;
            assert_eq!(restored, mode, "{name}");
        }
        assert_eq!(
            std::fs::metadata(&trip.restored).unwrap().mode() & 0o7777,
            0o750
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
    async fn btrfs_archive_round_trip_keeps_symlinks() {
        let trip = btrfs_round_trip(|live| {
            std::fs::create_dir(live.join("dir")).unwrap();
            std::fs::write(live.join("dir/file"), b"f").unwrap();
            std::os::unix::fs::symlink("dir/file", live.join("relative")).unwrap();
            std::os::unix::fs::symlink("/etc/shadow", live.join("absolute")).unwrap();
            std::os::unix::fs::symlink("missing", live.join("dangling")).unwrap();
            std::os::unix::fs::symlink("dir", live.join("to-dir")).unwrap();
        })
        .await;
        for (name, target) in [
            ("relative", "dir/file"),
            ("absolute", "/etc/shadow"),
            ("dangling", "missing"),
            ("to-dir", "dir"),
        ] {
            let path = trip.restored.join(name);
            assert!(
                std::fs::symlink_metadata(&path)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "{name}"
            );
            assert_eq!(
                std::fs::read_link(&path).unwrap(),
                Path::new(target),
                "{name}"
            );
        }
        // The host file a link names never reached the archive or the copy.
        assert!(!trip.restored.join("dir/shadow").exists());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
    async fn btrfs_archive_round_trip_keeps_hardlinks() {
        use std::os::unix::fs::MetadataExt;
        let trip = btrfs_round_trip(|live| {
            std::fs::create_dir(live.join("wal")).unwrap();
            std::fs::write(live.join("wal/segment"), b"segment").unwrap();
            std::fs::hard_link(live.join("wal/segment"), live.join("archived")).unwrap();
        })
        .await;
        let first = std::fs::metadata(trip.restored.join("wal/segment")).unwrap();
        let second = std::fs::metadata(trip.restored.join("archived")).unwrap();
        assert_eq!(first.ino(), second.ino());
        assert_eq!(first.nlink(), 2);
        assert_eq!(
            std::fs::read(trip.restored.join("archived")).unwrap(),
            b"segment"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
    async fn btrfs_archive_round_trip_keeps_sparse_files() {
        use std::os::unix::fs::{FileExt, MetadataExt};
        const LENGTH: u64 = 512 * 1024 * 1024;
        let trip = btrfs_round_trip(|live| {
            let file = std::fs::File::create(live.join("sparse")).unwrap();
            file.set_len(LENGTH).unwrap();
            file.write_at(b"start", 0).unwrap();
            file.write_at(b"end", LENGTH - 3).unwrap();
            file.sync_all().unwrap();
        })
        .await;
        let live = std::fs::metadata(trip.live.join("sparse")).unwrap();
        let restored = std::fs::metadata(trip.restored.join("sparse")).unwrap();
        assert_eq!(restored.len(), LENGTH);
        assert!(
            live.blocks() * 512 < 1024 * 1024,
            "the fixture isn't sparse"
        );
        assert!(
            restored.blocks() * 512 < 1024 * 1024,
            "the restore filled the holes: {} bytes on disk",
            restored.blocks() * 512
        );
        assert!(trip.manifest.archive_bytes < 1024 * 1024);
        let file = std::fs::File::open(trip.restored.join("sparse")).unwrap();
        let mut end = [0u8; 3];
        file.read_exact_at(&mut end, LENGTH - 3).unwrap();
        assert_eq!(&end, b"end");
    }

    /// The archive writer can't write extended attributes (ACLs are
    /// stored as some), so it drops them, and the manifest says so.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
    async fn btrfs_archive_round_trip_drops_xattrs_and_says_so() {
        use crate::grill::archive::tree::FileProperty;
        fn xattr(path: &Path, set: Option<&[u8]>) -> Option<Vec<u8>> {
            use std::os::unix::ffi::OsStrExt;
            let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            let name = c"user.reliaburger-test";
            match set {
                Some(value) => {
                    // SAFETY: both strings are NUL-terminated and live for
                    // the call; `value` is a valid slice of its length.
                    let result = unsafe {
                        libc::lsetxattr(
                            path.as_ptr(),
                            name.as_ptr(),
                            value.as_ptr().cast(),
                            value.len(),
                            0,
                        )
                    };
                    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
                    None
                }
                None => {
                    let mut buffer = [0u8; 64];
                    // SAFETY: as above; `buffer` is writable for its length.
                    let read = unsafe {
                        libc::lgetxattr(
                            path.as_ptr(),
                            name.as_ptr(),
                            buffer.as_mut_ptr().cast(),
                            buffer.len(),
                        )
                    };
                    usize::try_from(read)
                        .ok()
                        .map(|read| buffer[..read].to_vec())
                }
            }
        }
        let trip = btrfs_round_trip(|live| {
            std::fs::write(live.join("tagged"), b"t").unwrap();
            xattr(&live.join("tagged"), Some(b"value"));
        })
        .await;
        assert_eq!(
            xattr(&trip.live.join("tagged"), None).as_deref(),
            Some(&b"value"[..])
        );
        assert_eq!(xattr(&trip.restored.join("tagged"), None), None);
        assert_eq!(std::fs::read(trip.restored.join("tagged")).unwrap(), b"t");
        assert!(
            trip.manifest
                .drops
                .contains(&FileProperty::ExtendedAttributes)
        );
        assert!(trip.manifest.drops.contains(&FileProperty::Acls));
    }
}
