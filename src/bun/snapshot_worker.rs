//! Scheduled volume snapshots and object-store export (Phase 12, E3).
//!
//! A `tokio::time::interval` loop (the house pattern — no cron parser)
//! whose tick body is a plain async function: snapshot every app with
//! provisioned volumes, export whatever the configured destination hasn't
//! confirmed, then prune past the retention count. Per-app failures never
//! abort the sweep.
//!
//! Each export streams the snapshot through tar and gzip into a spool file
//! on the volumes filesystem, hashing as it goes, then uploads the spool in
//! fixed-size parts. Memory stays at one part whatever the volume's size.
//! The archive's object key is its SHA-256 under the node's and volume's own
//! prefix, so two nodes (or two snapshots reusing a name) can't overwrite
//! each other. A per-destination receipt in the snapshot's metadata is the
//! checkpoint: without one for the current destination the snapshot ships
//! again, and pruning never deletes a snapshot that still needs shipping.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use object_store::{ObjectStore, ObjectStoreExt, PutPayload};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::sync::CancellationToken;

use crate::config::node::SnapshotsSection;
use crate::grill::snapshot::{ExportReceipt, SnapshotManager, SnapshotMeta};
use crate::grill::volume::VolumeManager;

/// Size of each uploaded part, and so the most archive data held in memory.
/// S3 needs every part but the last to be at least 5 MiB.
pub const DEFAULT_PART_BYTES: usize = 8 * 1024 * 1024;

/// How long an abandoned multipart upload may take to abort.
const ABORT_TIMEOUT: Duration = Duration::from_secs(30);

/// Spool directory for archives on their way out, beside the volumes they
/// were taken from. A dot directory, so it's never mistaken for a namespace.
const SPOOL_DIR: &str = ".snapshot-spool";

/// Version of the manifest published beside each archive.
const MANIFEST_SCHEMA: u32 = 1;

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
    /// An uploader for `upload_url`, exporting as `node`.
    pub fn from_url(upload_url: &str, node: &str, stage_timeout: Duration) -> Result<Self, String> {
        let parsed = url::Url::parse(upload_url)
            .map_err(|e| format!("invalid upload_url {upload_url}: {e}"))?;
        let (store, prefix) = crate::object_storage::open(&parsed)
            .map_err(|e| format!("unsupported upload_url {upload_url}: {e}"))?;
        Ok(Self {
            store: Arc::from(store),
            prefix,
            destination: destination_identity(&parsed),
            node: node.to_string(),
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
            .join(format!("sha256-{sha256}.tar.gz"))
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
#[derive(Debug, Default)]
pub struct TickReport {
    pub created: usize,
    pub pruned: usize,
    pub uploaded: usize,
    /// Snapshots kept past retention because they haven't shipped yet.
    pub held: usize,
    /// Half-made snapshots of interrupted creates that the sweep deleted.
    pub interrupted_removed: usize,
    /// Snapshot subvolumes with no metadata and no intent: never listed,
    /// uploaded or pruned, so reported every sweep until someone looks.
    pub unexplained: Vec<String>,
    pub errors: Vec<String>,
}

/// One sweep: snapshot, export, prune. `now` is injected so tests are
/// deterministic; the loop passes the wall clock. `cancel` stops an export
/// in flight without writing its receipt, even one waiting on a stalled
/// store or disk, and a cancelled sweep leaves pruning to the next one.
pub async fn snapshot_tick(
    volumes_dir: &Path,
    retain: usize,
    uploader: Option<&SnapshotUploader>,
    now: SystemTime,
    cancel: &CancellationToken,
) -> TickReport {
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

        // Phase 1: snapshot every provisioned volume of every app.
        for (namespace, app) in volumes.provisioned_apps() {
            for volume_path in volumes.provisioned_volumes(&namespace, &app) {
                match snapshots.create(&namespace, &app, &volume_path, None, now) {
                    Ok(_) => report.created += 1,
                    Err(e) => report
                        .errors
                        .push(format!("snapshot {namespace}/{app}{volume_path}: {e}")),
                }
            }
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

/// The manifest published beside each archive: what it holds and where it
/// came from, so a destination can be browsed without the node.
#[derive(serde::Serialize)]
struct ArchiveManifest<'a> {
    schema: u32,
    node: &'a str,
    namespace: &'a str,
    app: &'a str,
    volume_path: &'a str,
    snapshot: &'a str,
    created_at: SystemTime,
    snapshot_bytes: u64,
    archive: String,
    sha256: &'a str,
    archive_bytes: u64,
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
    // Dropping the spool deletes it and closes the last handle on a file
    // that may be gigabytes, which waits on the filesystem journal: that
    // runs on the blocking pool, not on this worker (#2565).
    let archiving = tokio::task::spawn_blocking(move || {
        spool_archive(
            &snapshot_dir,
            &spool_dir,
            read_space,
            deadline,
            &archive_cancel,
        )
    });
    // The archiver checks the token before each write, but a write (or a
    // close, or a free-space read) that a stalled disk is holding can't be
    // interrupted, so the sweep stops waiting for it instead (#3028). The
    // task finishes on its own thread, and the spool file it made deletes
    // itself when it's dropped there.
    let spooled = tokio::select! {
        archived = archiving => archived
            .map_err(|e| format!("archive task: {e}"))?
            .map(crate::off_runtime_drop::DropOffRuntime::new)?,
        _ = cancel.cancelled() => return Err("cancelled".to_string()),
    };

    let published = publish_spooled(volumes_dir, uploader, meta, &spooled, cancel).await;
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
    spooled: &SpooledArchive,
    cancel: &CancellationToken,
) -> Result<UploadStats, String> {
    let archive = uploader.archive_key(meta, &spooled.sha256);
    let stats = upload_archive(uploader, &archive, spooled, cancel).await?;

    let manifest_key = uploader.manifest_key(meta, &spooled.sha256);
    let manifest = ArchiveManifest {
        schema: MANIFEST_SCHEMA,
        node: &uploader.node,
        namespace: &meta.namespace,
        app: &meta.app,
        volume_path: &meta.volume_path,
        snapshot: &meta.name,
        created_at: meta.created_at,
        snapshot_bytes: meta.size_bytes,
        archive: archive.to_string(),
        sha256: &spooled.sha256,
        archive_bytes: spooled.bytes,
    };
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

/// Tar and gzip a snapshot directory into a fresh spool file, hashing the
/// compressed bytes. Blocking. Fails once `deadline` passes, `cancel`
/// fires, or the archive would outgrow the spool quota; the half-written
/// file is removed either way.
fn spool_archive(
    snapshot_dir: &Path,
    spool_dir: &Path,
    read_space: fn(&Path) -> Result<DiskSpace, String>,
    deadline: std::time::Instant,
    cancel: &CancellationToken,
) -> Result<SpooledArchive, String> {
    std::fs::create_dir_all(spool_dir).map_err(|e| format!("spool: {e}"))?;
    let limit = spool_quota(read_space(spool_dir)?);
    let file = tempfile::Builder::new()
        .suffix(".tar.gz")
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
    let encoder = flate2::write::GzEncoder::new(writer, flate2::Compression::default());
    let mut builder = tar::Builder::new(encoder);
    // The workload writes this volume and Bun runs as root: following a
    // link it planted would archive whatever host file the link names.
    builder.follow_symlinks(false);
    builder
        .append_dir_all(".", snapshot_dir)
        .map_err(|e| format!("tar: {e}"))?;
    let encoder = builder.into_inner().map_err(|e| format!("tar: {e}"))?;
    let SpoolWriter {
        mut inner,
        hasher,
        written,
        ..
    } = encoder.finish().map_err(|e| format!("gzip: {e}"))?;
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

/// The long-lived loop. Spawned by the binary when
/// `[storage.snapshots] interval_secs > 0`; `node` names this node in
/// every archive key.
pub async fn run_snapshot_loop(
    volumes_dir: PathBuf,
    config: SnapshotsSection,
    node: String,
    shutdown: CancellationToken,
) {
    let uploader = match &config.upload_url {
        Some(url) => match SnapshotUploader::from_url(
            url,
            &node,
            Duration::from_secs(config.upload_timeout_secs.max(1)),
        ) {
            Ok(uploader) => Some(uploader),
            Err(e) => {
                crate::diag!("bun: snapshot upload disabled: {e}");
                None
            }
        },
        None => None,
    };

    let mut ticker =
        tokio::time::interval(std::time::Duration::from_secs(config.interval_secs.max(1)));
    ticker.tick().await; // immediate first tick is skipped
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = ticker.tick() => {}
        }
        let report = snapshot_tick(
            &volumes_dir,
            config.retain,
            uploader.as_ref(),
            SystemTime::now(),
            &shutdown,
        )
        .await;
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
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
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

    /// The `state` file inside a `.tar.gz` archive.
    fn state_in(archive: &[u8]) -> Vec<u8> {
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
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
            .filter(|(key, _)| key.ends_with(".tar.gz"))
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

    /// The SHA-256 an archive key names: `.../sha256-<hex>.tar.gz`.
    fn named_sha256(key: &str) -> &str {
        key.rsplit_once("sha256-")
            .and_then(|(_, rest)| rest.strip_suffix(".tar.gz"))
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
        let mut healthy = SnapshotUploader::from_url(&run, "n", Duration::from_secs(120)).unwrap();
        healthy.spool_space = roomy_disk;
        // S3 takes parts of at least 5 MiB, all but the last.
        healthy.part_bytes = 5 * 1024 * 1024;
        let mut cut = SnapshotUploader::from_url(&run, "n", Duration::from_secs(3)).unwrap();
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

    /// Every entry of a `.tar.gz` spool file, plus the whole decompressed
    /// tar stream.
    fn archive_entries(path: &Path) -> (Vec<ArchiveEntry>, Vec<u8>) {
        let mut raw = Vec::new();
        flate2::read::GzDecoder::new(std::fs::File::open(path).unwrap())
            .read_to_end(&mut raw)
            .unwrap();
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
}
