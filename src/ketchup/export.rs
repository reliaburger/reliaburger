//! Parquet log export to an object store.
//!
//! Each node periodically ships its local Parquet log files to a
//! destination: a local filesystem path, or an `s3://`/`gs://` object
//! store. A checkpoint file tracks which files have already been
//! exported so export is incremental across restarts.
//!
//! # Durable object ids
//!
//! The checkpoint keys each exported file by a *durable id* — the
//! filename plus a hash of its contents — not the filename alone. Log
//! files are named `logs_NNNNNN.parquet` from a counter that resumes
//! past the highest file on disk (`LogStore::new`). Retention pruning can
//! delete every file, which resets that counter to zero, so a later flush
//! reuses `logs_000000.parquet` for *different* bytes. A filename-only
//! checkpoint would skip that reused name forever and silently lose the
//! new logs. Hashing the contents makes the reused name a new object.
//!
//! # One Bun-owned checkpoint
//!
//! Every exporter locks the source directory's checkpoint, reloads its latest
//! state, uploads, and atomically persists before acknowledging success. The
//! lock is shared across Bun, the manual API and offline Relish processes.

use std::collections::HashSet;
use std::path::Path;

use object_store::ObjectStoreExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::types::KetchupError;
use crate::file_lock::{FileLock, FileLockError};

/// How many files' contents have been hashed, for tests that check an
/// unchanged file isn't hashed again.
#[cfg(test)]
static FILES_HASHED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The checkpoint filename both Bun tasks and `relish logs-export` use, so
/// there is exactly one authoritative record of what has been exported.
pub const CHECKPOINT_FILENAME: &str = "_export_checkpoint.json";

/// Tracks which Parquet files have been exported, by durable id.
///
/// Persisted as JSON so export is incremental across node restarts. The
/// stored ids are `{filename}@{sha256}` (see `durable_id`), so a
/// filename reused after retention pruning is treated as a new object.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExportCheckpoint {
    /// Durable ids (`{filename}@{hash}`) that have already been exported.
    pub exported_files: HashSet<String>,
    /// Hash of the destination URL and node prefix these acknowledgements cover.
    pub scope: Option<String>,
}

impl ExportCheckpoint {
    /// Load a checkpoint from a JSON file, or return a default if the file
    /// doesn't exist or is corrupt.
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// Atomically save a checkpoint snapshot, syncing the file and its directory.
    ///
    /// Export callers must use `export_logs`, which owns locking and persistence;
    /// this low-level snapshot operation does not serialise competing writers.
    pub fn save(&self, path: &Path) -> Result<(), KetchupError> {
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))?;
        crate::sesame::identity::atomic_write_mode(path, json.as_bytes(), Some(0o600))?;
        Ok(())
    }

    /// Whether the file at `path` has already been exported, by durable id.
    ///
    /// The disk-pressure pruner uses this so it only deletes a local file once
    /// that exact content has landed in the object store.
    pub fn contains_file(&self, path: &Path, destination: &str, node_id: &str) -> bool {
        if export_scope(destination, node_id).ok().as_ref() != self.scope.as_ref()
            || self.scope.is_none()
        {
            return false;
        }
        match file_durable_id(path) {
            Ok(id) => self.exported_files.contains(&id),
            Err(_) => false,
        }
    }
}

/// Compute the durable id of a file on disk (its name plus a content hash).
pub fn file_durable_id(path: &Path) -> Result<String, KetchupError> {
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| KetchupError::Io(std::io::Error::other("path has no filename")))?;
    let (_, hash) = file_sha256(path)?;
    Ok(durable_id(filename, &hash))
}

/// Result of an export operation.
#[derive(Debug, Clone, Default)]
pub struct ExportResult {
    /// Number of Parquet files exported.
    pub files_exported: usize,
    /// Total bytes written.
    pub bytes_written: u64,
}

/// The durable id of a file: its name plus the full SHA-256 of its contents.
///
/// Two files sharing a name but not contents (a name reused after
/// retention pruning) get different ids, so the checkpoint never skips
/// genuinely new bytes.
fn durable_id(filename: &str, sha256: &str) -> String {
    format!("{filename}@{sha256}")
}

/// What tells one version of a file from another without reading it: its
/// length, modification time, device and inode, all from one `fstat` of the
/// open file. Flushes publish by renaming a new file into place, so a
/// rewritten name is a new inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
    device: u64,
    inode: u64,
}

impl FileStamp {
    fn of(metadata: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

/// The SHA-256 of every store file hashed so far, by path, with the stamp
/// it was taken at (#2058). Store files never change once written, so the
/// five-minute disk-pressure tick would otherwise re-read and re-hash the
/// whole store for nothing.
///
/// A std mutex, not a tokio one: it's only locked for a map lookup or
/// insert, in synchronous code, and never held across an `.await`.
static HASHES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, (FileStamp, String)>>,
> = std::sync::LazyLock::new(Default::default);

fn cached_hash(path: &Path, stamp: FileStamp) -> Option<String> {
    let hashes = HASHES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    hashes
        .get(path)
        .filter(|(cached, _)| *cached == stamp)
        .map(|(_, hash)| hash.clone())
}

fn remember_hash(path: &Path, stamp: FileStamp, hash: &str) {
    HASHES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(path.to_path_buf(), (stamp, hash.to_string()));
}

/// Forget the hashes of files in `directory` that are no longer there, so
/// the cache only holds what a store holds.
fn forget_hashes_except(directory: &Path, names: &[String]) {
    HASHES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|path, _| {
            path.parent() != Some(directory)
                || path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| names.iter().any(|kept| kept == name))
        });
}

/// Hash what `reader` yields, in pieces: a store file can be larger than
/// we'd want in memory at once. Returns the byte count and the hex digest.
fn sha256_of(reader: &mut impl std::io::Read) -> std::io::Result<(u64, String)> {
    #[cfg(test)]
    FILES_HASHED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut hash = Sha256::new();
    let mut buffer = vec![0_u8; 256 * 1024];
    let mut size = 0_u64;
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            return Ok((size, hex::encode(hash.finalize())));
        }
        size += count as u64;
        hash.update(&buffer[..count]);
    }
}

/// The size and hex SHA-256 of the file at `path`, from the cache when the
/// file hasn't changed since it was last hashed. Blocking: run it on the
/// blocking pool.
fn file_sha256(path: &Path) -> std::io::Result<(u64, String)> {
    let mut file = std::fs::File::open(path)?;
    let stamp = FileStamp::of(&file.metadata()?);
    if let Some(hash) = cached_hash(path, stamp) {
        return Ok((stamp.len, hash));
    }
    let (size, hash) = sha256_of(&mut file)?;
    // A file still being written isn't the one the stamp describes.
    if size == stamp.len {
        remember_hash(path, stamp, &hash);
    }
    Ok((size, hash))
}

/// Read a file to upload it, with its hex SHA-256. The hash comes from the
/// cache when the file is the one last hashed, so a file is hashed once,
/// not once to decide and again to upload. Blocking.
fn read_for_upload(path: &Path) -> std::io::Result<(String, Vec<u8>)> {
    use std::io::Read;

    let mut file = std::fs::File::open(path)?;
    let stamp = FileStamp::of(&file.metadata()?);
    let mut contents = Vec::with_capacity(usize::try_from(stamp.len).unwrap_or(0));
    file.read_to_end(&mut contents)?;
    let complete = contents.len() as u64 == stamp.len;
    if complete && let Some(hash) = cached_hash(path, stamp) {
        return Ok((hash, contents));
    }
    let (_, hash) = sha256_of(&mut contents.as_slice())?;
    if complete {
        remember_hash(path, stamp, &hash);
    }
    Ok((hash, contents))
}

/// Build the object store and key prefix for a destination.
///
/// A bare path or `file://…` maps to the local filesystem; `s3://…` and
/// `gs://…` map to their cloud backends (credentials come from each
/// backend's standard environment variables). The returned prefix is the
/// path *inside* that store where node subdirectories are written.
fn parse_destination(
    destination: &str,
) -> Result<(Box<dyn object_store::ObjectStore>, object_store::path::Path), KetchupError> {
    let url = destination_url(destination)?;
    // The checkpoint licenses pruning the source, so an upload must be durable
    // before it's acknowledged; `object_storage::open` syncs local writes.
    crate::object_storage::open(&url).map_err(|e| {
        KetchupError::Io(std::io::Error::other(format!(
            "unsupported destination: {e}"
        )))
    })
}

fn export_scope(destination: &str, node_id: &str) -> Result<String, KetchupError> {
    let url = destination_url(destination)?;
    let mut digest = Sha256::new();
    digest.update(url.as_str().as_bytes());
    digest.update([0]);
    digest.update(node_id.as_bytes());
    Ok(hex::encode(digest.finalize()))
}

fn destination_url(destination: &str) -> Result<url::Url, KetchupError> {
    // A bare filesystem path has no scheme; normalise it to a file:// URL so
    // `object_storage::open` picks the LocalFileSystem backend. Existing
    // configs and tests pass plain temp-dir paths, so this stays compatible.
    let url = if destination.contains("://") {
        url::Url::parse(destination)
    } else {
        let absolute = std::path::absolute(destination)
            .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))?;
        url::Url::from_file_path(&absolute).map_err(|_| {
            url::ParseError::RelativeUrlWithoutBase // unreachable: absolute() gives an absolute path
        })
    }
    .map_err(|e| KetchupError::Io(std::io::Error::other(format!("invalid destination: {e}"))))?;

    Ok(url)
}

/// Export local Parquet log files to an object store.
///
/// Ships any `.parquet` files in `source_dir` whose durable id isn't yet in
/// the checkpoint to `{destination}/{node_id}/{sha256}-{filename}`, then records
/// each id. `destination` may be a local path, `file://…`, `s3://…` or
/// `gs://…`. The source must exist. While another exporter holds the checkpoint
/// this returns [`KetchupError::ExportBusy`] without touching anything; that
/// exporter is shipping the same files, so callers can skip or retry.
/// The supplied snapshot is replaced only after uploads and checkpoint persistence
/// succeed; callers must not separately save it over the authoritative file.
pub async fn export_logs(
    source_dir: &Path,
    destination: &str,
    node_id: &str,
    checkpoint: &mut ExportCheckpoint,
) -> Result<ExportResult, KetchupError> {
    let directory = source_dir.to_path_buf();
    let (lock, mut current) = tokio::task::spawn_blocking(move || {
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(directory.join("_export_checkpoint.lock"))?;
        // The guard unlocks when dropped, so a child mid-spawn can't keep the
        // next export busy (#519).
        let lock = FileLock::try_lock(file).map_err(|error| match error {
            FileLockError::Busy => KetchupError::ExportBusy,
            FileLockError::Io(error) => KetchupError::Io(error),
        })?;
        let path = directory.join(CHECKPOINT_FILENAME);
        let current = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
                KetchupError::Io(std::io::Error::other(format!(
                    "invalid export checkpoint {}: {error}",
                    path.display()
                )))
            })?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                ExportCheckpoint::default()
            }
            Err(error) => {
                return Err(KetchupError::Io(std::io::Error::other(format!(
                    "read export checkpoint {}: {error}",
                    path.display()
                ))));
            }
        };
        Ok::<_, KetchupError>((lock, current))
    })
    .await
    .map_err(|error| KetchupError::Io(std::io::Error::other(error.to_string())))??;

    // No `?` here: a run that fails part-way has still uploaded the files
    // before the failure, and `current` records them. Saving it either way
    // means the next run starts after them, not from the first file again
    // (#2432). Each entry claims only that this content reached this
    // destination, which a later failure doesn't undo.
    let exported = export_logs_locked(source_dir, destination, node_id, &mut current).await;
    let path = source_dir.join(CHECKPOINT_FILENAME);
    // Move the lock into the blocking write: cancellation cannot release it while
    // a previous write is still replacing the authoritative checkpoint.
    let (current, saved) = tokio::task::spawn_blocking(move || {
        let _lock = lock;
        let saved = current.save(&path);
        (current, saved)
    })
    .await
    .map_err(|error| KetchupError::Io(std::io::Error::other(error.to_string())))?;
    *checkpoint = current;
    match (exported, saved) {
        (Ok(result), Ok(())) => Ok(result),
        (Ok(_), Err(error)) => Err(KetchupError::Io(std::io::Error::other(format!(
            "files exported but checkpoint could not be saved: {error}; retry is safe"
        )))),
        (Err(error), saved) => {
            if let Err(save_error) = saved {
                crate::diag!(
                    "ketchup: log export failed and its checkpoint could not be saved: \
                     {save_error}; the next export uploads these files again"
                );
            }
            Err(error)
        }
    }
}

async fn export_logs_locked(
    source_dir: &Path,
    destination: &str,
    node_id: &str,
    checkpoint: &mut ExportCheckpoint,
) -> Result<ExportResult, KetchupError> {
    let (store, prefix) = parse_destination(destination)?;
    let node_prefix = prefix.join(node_id);
    let scope = export_scope(destination, node_id)?;
    if checkpoint.scope.as_ref() != Some(&scope) {
        // Unscoped or differently scoped acknowledgements cannot justify skipping
        // an upload or pruning its source. Immutable object names make retries safe.
        checkpoint.exported_files.clear();
        checkpoint.scope = Some(scope);
    }

    let mut entries = tokio::fs::read_dir(source_dir).await.map_err(|error| {
        KetchupError::Io(std::io::Error::new(
            error.kind(),
            format!("list {}: {error}", source_dir.display()),
        ))
    })?;
    let mut candidates: Vec<String> = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(|error| {
        KetchupError::Io(std::io::Error::new(
            error.kind(),
            format!("read directory {}: {error}", source_dir.display()),
        ))
    })? {
        let path = entry.path();
        if path
            .extension()
            .is_none_or(|extension| extension != "parquet")
        {
            continue;
        }
        let kind = entry.file_type().await.map_err(|error| {
            KetchupError::Io(std::io::Error::new(
                error.kind(),
                format!("inspect {}: {error}", path.display()),
            ))
        })?;
        if !kind.is_file() {
            return Err(KetchupError::Io(std::io::Error::other(format!(
                "export source {} is not a regular file",
                path.display()
            ))));
        }
        let name = entry.file_name().into_string().map_err(|name| {
            KetchupError::Io(std::io::Error::other(format!(
                "export filename is not UTF-8: {name:?}"
            )))
        })?;
        candidates.push(name);
    }
    candidates.sort();
    forget_hashes_except(source_dir, &candidates);

    let mut result = ExportResult::default();
    let mut live_ids = HashSet::new();
    for filename in candidates {
        let source_path = source_dir.join(&filename);
        // Reading and hashing are blocking work: off the runtime (#2058).
        let path = source_path.clone();
        let hashed = tokio::task::spawn_blocking(move || file_sha256(&path))
            .await
            .map_err(|error| KetchupError::Io(std::io::Error::other(error.to_string())))?;
        let hash = match hashed {
            Ok((_, hash)) => hash,
            // Retention may remove an immutable source between enumeration and read.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(read_source_error(&source_path, error)),
        };
        let id = durable_id(&filename, &hash);
        live_ids.insert(id.clone());
        if checkpoint.exported_files.contains(&id) {
            continue;
        }

        let path = source_path.clone();
        let read = tokio::task::spawn_blocking(move || read_for_upload(&path))
            .await
            .map_err(|error| KetchupError::Io(std::io::Error::other(error.to_string())))?;
        let (hash, contents) = match read {
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(read_source_error(&source_path, error)),
        };
        // The bytes uploaded name the object, even if the file changed
        // since it was hashed above.
        let id = durable_id(&filename, &hash);
        live_ids.insert(id.clone());

        // Include the generation in the object key, not only the checkpoint.
        // Keep the Parquet extension so archive queries discover every generation.
        let key = node_prefix
            .clone()
            .join(archive_object_name(&hash, &filename));
        let len = contents.len() as u64;
        store
            .put(&key, object_store::PutPayload::from(contents))
            .await
            .map_err(|e| KetchupError::Io(std::io::Error::other(format!("put {filename}: {e}"))))?;

        checkpoint.exported_files.insert(id);
        result.files_exported += 1;
        result.bytes_written += len;
    }

    // Only current source generations can need pruning proof. Retired ids
    // can be forgotten: immutable destination keys make a later retry safe.
    checkpoint.exported_files.retain(|id| live_ids.contains(id));
    Ok(result)
}

fn read_source_error(path: &Path, error: std::io::Error) -> KetchupError {
    KetchupError::Io(std::io::Error::new(
        error.kind(),
        format!("read export source {}: {error}", path.display()),
    ))
}

/// One Parquet file in a node's log store, as `GET /v1/logs/archive` lists it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveFile {
    /// The file's name in the store, `logs_NNNNNN.parquet`.
    pub name: String,
    /// Its size in bytes.
    pub size: u64,
    /// The hex SHA-256 of its contents.
    pub sha256: String,
}

/// A node's flushed log files, for `relish logs-export` to copy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveListing {
    /// The node that holds these files. An archive is filed under this name.
    pub node_id: String,
    /// Every flushed Parquet file, sorted by name.
    pub files: Vec<ArchiveFile>,
}

/// Whether `name` could be a flushed file in a log store: one path component
/// ending in `.parquet`. The API checks this before it opens a file, and
/// Relish checks it before it writes one, since neither trusts the other's
/// idea of a path.
pub fn is_archive_file_name(name: &str) -> bool {
    name.len() > ".parquet".len()
        && name.ends_with(".parquet")
        && !name.starts_with('.')
        && !name.contains(['/', '\\'])
}

/// The name a file takes in an archive: its hash, then its name in the store.
///
/// A store reuses names once retention empties it, so the hash keeps two
/// generations apart, and it means a file already in an archive is the right
/// one. It keeps the Parquet extension so archive queries discover it.
pub fn archive_object_name(sha256: &str, filename: &str) -> String {
    format!("{sha256}-{filename}")
}

/// List the flushed Parquet files in `source_dir`, hashing each one.
///
/// This reads every file, so it runs off the runtime. It takes no checkpoint
/// lock and writes nothing: copying a file out of a store is not exporting it,
/// and only an export may license pruning. Anything that isn't a regular file
/// is left out, and so is a file retention removes while we're looking.
pub async fn list_archive(
    source_dir: &Path,
    node_id: &str,
) -> Result<ArchiveListing, KetchupError> {
    let directory = source_dir.to_path_buf();
    let files = tokio::task::spawn_blocking(move || {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&directory)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !is_archive_file_name(&name) || !entry.file_type()?.is_file() {
                continue;
            }
            match hash_archive_file(&entry.path()) {
                Ok((size, sha256)) => files.push(ArchiveFile { name, size, sha256 }),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        files.sort_by(|left, right| left.name.cmp(&right.name));
        Ok::<_, std::io::Error>(files)
    })
    .await
    .map_err(|error| KetchupError::Io(std::io::Error::other(error.to_string())))??;
    Ok(ArchiveListing {
        node_id: node_id.to_string(),
        files,
    })
}

/// The size and hex SHA-256 of a store file, hashed once and cached.
fn hash_archive_file(path: &Path) -> std::io::Result<(u64, String)> {
    file_sha256(path)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// The durable id of a file holding `contents`.
    fn content_id(filename: &str, contents: &[u8]) -> String {
        durable_id(filename, &hex::encode(Sha256::digest(contents)))
    }

    /// The disk-pressure tick exported every five minutes, and each pass
    /// read and hashed every file in the store twice, then the pruner hashed
    /// each once more: gigabytes of SHA-256 per tick for files that never
    /// change. An unchanged file is now hashed once.
    #[tokio::test]
    async fn an_unchanged_file_is_hashed_once_across_exports_and_prunes() {
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let destination = dest.path().to_str().unwrap();
        for n in 0..3 {
            std::fs::write(
                source.path().join(format!("logs_{n:06}.parquet")),
                format!("log data {n}"),
            )
            .unwrap();
        }
        let mut checkpoint = ExportCheckpoint::default();
        let before = FILES_HASHED.load(std::sync::atomic::Ordering::Relaxed);

        let first = export_logs(source.path(), destination, "node-1", &mut checkpoint)
            .await
            .unwrap();
        assert_eq!(first.files_exported, 3);
        let second = export_logs(source.path(), destination, "node-1", &mut checkpoint)
            .await
            .unwrap();
        assert_eq!(second.files_exported, 0);
        for n in 0..3 {
            let path = source.path().join(format!("logs_{n:06}.parquet"));
            assert!(checkpoint.contains_file(&path, destination, "node-1"));
        }

        let hashed = FILES_HASHED.load(std::sync::atomic::Ordering::Relaxed) - before;
        assert_eq!(hashed, 3, "each unchanged file should be hashed once");
    }

    #[test]
    fn archive_file_names_are_one_parquet_path_component() {
        assert!(is_archive_file_name("logs_000000.parquet"));
        for name in [
            "",
            ".parquet",
            ".hidden.parquet",
            "..",
            "_export_checkpoint.json",
            "logs_000000.parquet.tmp",
            "../logs_000000.parquet",
            "nested/logs_000000.parquet",
            "nested\\logs_000000.parquet",
        ] {
            assert!(!is_archive_file_name(name), "{name:?}");
        }
    }

    /// The listing is what a copy trusts, so it holds only finished log
    /// files: no flush in progress, no checkpoint, no symlink out of the
    /// store. And it's a read: the checkpoint and its lock stay absent.
    #[tokio::test]
    async fn archive_listing_holds_only_flushed_files_and_writes_nothing() {
        let store = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(store.path().join("logs_000001.parquet"), b"second").unwrap();
        std::fs::write(store.path().join("logs_000000.parquet"), b"abc").unwrap();
        std::fs::write(store.path().join("logs_000002.parquet.tmp"), b"half").unwrap();
        std::fs::create_dir(store.path().join("nested.parquet")).unwrap();
        let secret = outside.path().join("secret.parquet");
        std::fs::write(&secret, b"secret").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&secret, store.path().join("link.parquet")).unwrap();

        let listing = list_archive(store.path(), "node-1").await.unwrap();

        assert_eq!(listing.node_id, "node-1");
        let names: Vec<&str> = listing
            .files
            .iter()
            .map(|file| file.name.as_str())
            .collect();
        assert_eq!(names, ["logs_000000.parquet", "logs_000001.parquet"]);
        assert_eq!(listing.files[0].size, 3);
        assert_eq!(
            listing.files[0].sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(!store.path().join(CHECKPOINT_FILENAME).exists());
        assert!(!store.path().join("_export_checkpoint.lock").exists());
    }

    // The durable id and export scope are stored in the checkpoint, so a
    // changed digest would re-export every file. Pin both to known answers.
    #[test]
    fn durable_id_is_the_name_and_known_content_digest() {
        assert_eq!(
            content_id("metrics.parquet", b"abc"),
            "metrics.parquet@ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn export_scope_matches_its_known_answer() {
        // SHA-256 of "file:///tmp/x", a zero byte, then "node-1".
        assert_eq!(
            export_scope("/tmp/x", "node-1").unwrap(),
            "0ede71f7398200a7f2c851bbd4998c1ab588e01942ccaade21ed2864be37ccae"
        );
    }

    /// Read every object under `dir` (a local export destination) as a map of
    /// relative path → bytes, so tests can assert on what actually landed.
    fn exported_files(dir: &Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        if let Ok(node_dirs) = std::fs::read_dir(dir) {
            for node in node_dirs.flatten() {
                if let Ok(files) = std::fs::read_dir(node.path()) {
                    for f in files.flatten() {
                        out.push(f.path());
                    }
                }
            }
        }
        out
    }

    #[tokio::test]
    async fn export_writes_parquet_files_to_local_object_store() {
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();

        std::fs::write(source.path().join("logs_000000.parquet"), b"data1").unwrap();
        std::fs::write(source.path().join("logs_000001.parquet"), b"data2").unwrap();
        std::fs::write(source.path().join("not_parquet.txt"), b"ignore").unwrap();

        let mut checkpoint = ExportCheckpoint::default();
        let result = export_logs(
            source.path(),
            dest.path().to_str().unwrap(),
            "node-1",
            &mut checkpoint,
        )
        .await
        .unwrap();

        assert_eq!(result.files_exported, 2);
        assert!(
            dest.path()
                .join(format!(
                    "node-1/{}-logs_000000.parquet",
                    hex::encode(Sha256::digest(b"data1"))
                ))
                .exists()
        );
        assert!(
            dest.path()
                .join(format!(
                    "node-1/{}-logs_000001.parquet",
                    hex::encode(Sha256::digest(b"data2"))
                ))
                .exists()
        );
        assert!(!dest.path().join("node-1/not_parquet.txt").exists());
        // The checkpoint advanced by exactly the two exported ids.
        assert_eq!(checkpoint.exported_files.len(), 2);
    }

    #[tokio::test]
    async fn export_via_file_url_scheme() {
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("logs_000000.parquet"), b"data").unwrap();

        let file_url = format!("file://{}", dest.path().display());
        let mut checkpoint = ExportCheckpoint::default();
        let result = export_logs(source.path(), &file_url, "node-1", &mut checkpoint)
            .await
            .unwrap();

        assert_eq!(result.files_exported, 1);
        assert_eq!(exported_files(dest.path()).len(), 1);
    }

    #[tokio::test]
    async fn export_skips_already_exported_by_durable_id() {
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();

        std::fs::write(source.path().join("logs_000000.parquet"), b"data1").unwrap();
        std::fs::write(source.path().join("logs_000001.parquet"), b"data2").unwrap();

        let mut checkpoint = ExportCheckpoint {
            scope: Some(export_scope(dest.path().to_str().unwrap(), "node-1").unwrap()),
            ..ExportCheckpoint::default()
        };
        // Pre-record the durable id of the first file.
        checkpoint
            .exported_files
            .insert(content_id("logs_000000.parquet", b"data1"));
        checkpoint
            .save(&source.path().join(CHECKPOINT_FILENAME))
            .unwrap();

        let result = export_logs(
            source.path(),
            dest.path().to_str().unwrap(),
            "node-1",
            &mut checkpoint,
        )
        .await
        .unwrap();

        assert_eq!(result.files_exported, 1);
        assert_eq!(exported_files(dest.path()).len(), 1);
    }

    /// The bug OBS7 called out: a filename reused after retention pruning
    /// (same name, different bytes) must not be skipped by the checkpoint.
    #[tokio::test]
    async fn reused_filename_with_new_contents_is_not_skipped() {
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let mut checkpoint = ExportCheckpoint::default();

        // First export of logs_000000.parquet.
        std::fs::write(source.path().join("logs_000000.parquet"), b"first batch").unwrap();
        let r1 = export_logs(
            source.path(),
            dest.path().to_str().unwrap(),
            "node-1",
            &mut checkpoint,
        )
        .await
        .unwrap();
        assert_eq!(r1.files_exported, 1);
        let first_path = exported_files(dest.path()).pop().unwrap();
        let first_bytes = std::fs::read(&first_path).unwrap();
        assert_eq!(first_bytes, b"first batch");

        // Retention prunes the local file; the flush counter resets, so a new
        // flush reuses the same NAME for entirely different bytes.
        std::fs::remove_file(source.path().join("logs_000000.parquet")).unwrap();
        std::fs::write(source.path().join("logs_000000.parquet"), b"second batch").unwrap();

        let r2 = export_logs(
            source.path(),
            dest.path().to_str().unwrap(),
            "node-1",
            &mut checkpoint,
        )
        .await
        .unwrap();
        assert_eq!(
            r2.files_exported, 1,
            "reused filename with new bytes was skipped"
        );
        assert_eq!(std::fs::read(&first_path).unwrap(), b"first batch");
        let second_path = exported_files(dest.path())
            .into_iter()
            .find(|path| path != &first_path)
            .unwrap();
        assert_eq!(std::fs::read(second_path).unwrap(), b"second batch");
    }

    #[tokio::test]
    async fn competing_export_is_reported_as_busy_not_as_io_failure() {
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("logs_000000.parquet"), b"data").unwrap();
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(source.path().join("_export_checkpoint.lock"))
            .unwrap();
        let _holder = FileLock::try_lock(holder).unwrap();

        let mut checkpoint = ExportCheckpoint::default();
        let result = export_logs(
            source.path(),
            dest.path().to_str().unwrap(),
            "node-1",
            &mut checkpoint,
        )
        .await;

        assert!(
            matches!(result, Err(KetchupError::ExportBusy)),
            "{result:?}"
        );
        assert!(exported_files(dest.path()).is_empty());
    }

    /// A child that another thread is forking holds a copy of every open
    /// descriptor until its `exec`, the checkpoint lock's included. A
    /// finished export must still release the lock at once, or the next
    /// export straight after is refused as busy (#519).
    #[tokio::test]
    async fn exports_follow_each_other_while_other_threads_spawn_processes() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let spawning = Arc::new(AtomicBool::new(true));
        let spawners: Vec<_> = (0..2)
            .map(|_| {
                let spawning = Arc::clone(&spawning);
                std::thread::spawn(move || {
                    while spawning.load(Ordering::Relaxed) {
                        let _ = std::process::Command::new("true")
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .status();
                    }
                })
            })
            .collect();
        let mut checkpoint = ExportCheckpoint::default();
        let mut busy = 0;
        for _ in 0..300 {
            let result = export_logs(
                source.path(),
                dest.path().to_str().unwrap(),
                "node-1",
                &mut checkpoint,
            )
            .await;
            if matches!(result, Err(KetchupError::ExportBusy)) {
                busy += 1;
            }
        }
        spawning.store(false, Ordering::Relaxed);
        for spawner in spawners {
            spawner.join().unwrap();
        }
        assert_eq!(busy, 0, "exports refused by a lock nobody holds");
    }

    #[tokio::test]
    async fn export_empty_source_produces_no_files() {
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();

        let mut checkpoint = ExportCheckpoint::default();
        let result = export_logs(
            source.path(),
            dest.path().to_str().unwrap(),
            "node-1",
            &mut checkpoint,
        )
        .await
        .unwrap();

        assert_eq!(result.files_exported, 0);
        assert_eq!(result.bytes_written, 0);
    }

    #[tokio::test]
    async fn export_missing_source_cannot_acquire_checkpoint_ownership() {
        let dest = tempfile::tempdir().unwrap();
        let mut checkpoint = ExportCheckpoint::default();
        let result = export_logs(
            Path::new("/nonexistent/source"),
            dest.path().to_str().unwrap(),
            "node-1",
            &mut checkpoint,
        )
        .await;
        assert!(result.is_err());
    }

    #[test]
    fn checkpoint_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("checkpoint.json");

        let mut checkpoint = ExportCheckpoint::default();
        checkpoint
            .exported_files
            .insert(content_id("logs_000000.parquet", b"a"));
        checkpoint
            .exported_files
            .insert(content_id("logs_000001.parquet", b"b"));
        checkpoint.save(&path).unwrap();

        let loaded = ExportCheckpoint::load(&path);
        assert_eq!(loaded.exported_files.len(), 2);
    }

    #[test]
    fn checkpoint_replacement_does_not_truncate_the_previous_inode() {
        use std::io::Read;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("checkpoint.json");
        let mut checkpoint = ExportCheckpoint::default();
        checkpoint.save(&path).unwrap();
        let mut previous = std::fs::File::open(&path).unwrap();
        checkpoint.exported_files.insert("new receipt".to_string());
        checkpoint.save(&path).unwrap();
        let mut bytes = Vec::new();
        previous.read_to_end(&mut bytes).unwrap();
        let old: ExportCheckpoint = serde_json::from_slice(&bytes).unwrap();
        assert!(old.exported_files.is_empty());
        assert_eq!(ExportCheckpoint::load(&path).exported_files.len(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn failed_checkpoint_rename_cleans_its_temporary_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("checkpoint.json");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("preserve"), b"existing data").unwrap();
        assert!(ExportCheckpoint::default().save(&path).is_err());
        assert_eq!(
            std::fs::read(path.join("preserve")).unwrap(),
            b"existing data"
        );
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn checkpoint_load_missing_file_returns_default() {
        let checkpoint = ExportCheckpoint::load(Path::new("/nonexistent/path.json"));
        assert!(checkpoint.exported_files.is_empty());
    }

    #[tokio::test]
    async fn incremental_export_across_calls() {
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();

        std::fs::write(source.path().join("logs_000000.parquet"), b"batch1").unwrap();

        let mut checkpoint = ExportCheckpoint::default();
        let r1 = export_logs(
            source.path(),
            dest.path().to_str().unwrap(),
            "node-1",
            &mut checkpoint,
        )
        .await
        .unwrap();
        assert_eq!(r1.files_exported, 1);

        std::fs::write(source.path().join("logs_000001.parquet"), b"batch2").unwrap();

        let r2 = export_logs(
            source.path(),
            dest.path().to_str().unwrap(),
            "node-1",
            &mut checkpoint,
        )
        .await
        .unwrap();
        assert_eq!(r2.files_exported, 1);

        assert_eq!(exported_files(dest.path()).len(), 2);
    }

    /// An export that fails part-way used to drop its in-memory checkpoint, so
    /// the next run uploaded every earlier file again and a flaky uplink never
    /// got past them (#2432). The files already uploaded are now recorded.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_export_keeps_the_files_it_already_uploaded() {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::geteuid().is_root() {
            // Root reads a mode-000 file anyway, so the failure can't happen.
            return;
        }
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("logs_000000.parquet"), b"batch1").unwrap();
        let second = source.path().join("logs_000001.parquet");
        std::fs::write(&second, b"batch2").unwrap();
        std::fs::set_permissions(&second, std::fs::Permissions::from_mode(0o000)).unwrap();

        let mut checkpoint = ExportCheckpoint::default();
        let failed = export_logs(
            source.path(),
            dest.path().to_str().unwrap(),
            "node-1",
            &mut checkpoint,
        )
        .await;
        assert!(failed.is_err(), "{failed:?}");
        let saved = ExportCheckpoint::load(&source.path().join(CHECKPOINT_FILENAME));
        assert_eq!(saved.exported_files.len(), 1, "{saved:?}");

        std::fs::set_permissions(&second, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut fresh = ExportCheckpoint::default();
        let retried = export_logs(
            source.path(),
            dest.path().to_str().unwrap(),
            "node-1",
            &mut fresh,
        )
        .await
        .unwrap();
        assert_eq!(retried.files_exported, 1, "only the second file is new");
        assert_eq!(exported_files(dest.path()).len(), 2);
    }

    /// Pruning trusts the checkpoint, so a local destination must hold the
    /// bytes durably before the checkpoint says so. `object_store` only syncs
    /// local writes when asked, and the fsync itself can't be observed short of
    /// a power cut (`tests/power_cut.rs` does that), so check the configuration.
    #[test]
    fn local_destinations_sync_uploads_before_acknowledging() {
        let destination = tempfile::tempdir().unwrap();
        let bare = destination.path().to_str().unwrap().to_string();
        let url = format!("file://{bare}");
        for destination in [bare, url] {
            let (store, _) = parse_destination(&destination).unwrap();
            assert!(
                format!("{store:?}").contains("fsync: true"),
                "{destination} acknowledges unsynced uploads: {store:?}"
            );
        }
    }

    #[test]
    fn durable_id_differs_for_same_name_different_bytes() {
        let a = content_id("logs_000000.parquet", b"first");
        let b = content_id("logs_000000.parquet", b"second");
        assert_ne!(a, b);
    }

    // S3 export lives in a named, ignored suite so it never silently passes
    // without a server (test-harness honesty rule). `make test-s3` starts a
    // throwaway SeaweedFS for it, or uses the real bucket in
    // RELIABURGER_TEST_S3_URL.
    #[tokio::test]
    #[ignore = "needs an S3 server, which make test-s3 starts (or a real bucket in RELIABURGER_TEST_S3_URL); run with make test-s3"]
    async fn export_to_real_s3_manual() {
        let Ok(dest) = std::env::var("RELIABURGER_TEST_S3_URL") else {
            panic!("run this suite with make test-s3, which sets RELIABURGER_TEST_S3_URL");
        };
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("logs_000000.parquet"), b"real-s3").unwrap();
        let mut checkpoint = ExportCheckpoint::default();
        let result = export_logs(source.path(), &dest, "node-manual", &mut checkpoint)
            .await
            .unwrap();
        assert_eq!(result.files_exported, 1);
    }
}
