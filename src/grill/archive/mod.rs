//! Volume archives you can read back (#2115, 0.4.2 work group 1).
//!
//! The scheduled snapshot sweep ([`crate::bun::snapshot_worker`]) exports
//! each Btrfs snapshot to an object store as an archive and a manifest.
//! This module owns both formats and the reader:
//!
//! - [`tree`] turns a snapshot into a tar stream and back, keeping
//!   ownership, modes, times, symlinks, hardlinks, sparse files and FIFOs;
//! - [`seal`] seals the gzipped stream with keys derived from the cluster
//!   master key, as council backups are;
//! - [`manifest`] is the JSON beside each archive, schema 2, which a
//!   restore reads before it touches the archive;
//! - [`ArchiveStore`] lists what a destination holds for an app, across
//!   every node, without a master key, and restores one archive into an
//!   empty directory, failing with a reason of its own for each way an
//!   archive can be unusable.
//!
//! Putting a restored volume where an app will mount it is the next step
//! (work group 2): a cold move whose source is an archive.

pub mod manifest;
pub mod seal;
pub mod tree;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use futures_util::StreamExt;
use object_store::{ObjectStore, ObjectStoreExt};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

pub use manifest::{ArchiveManifest, ManifestProblem, read_manifest};

/// What an archive is sealed with and for: the cluster master key, and the
/// cluster's identity.
#[derive(Clone)]
pub struct ArchiveSeal {
    pub master_key: [u8; 32],
    /// The cluster's root CA fingerprint ([`cluster_identity`]).
    pub cluster: String,
}

impl std::fmt::Debug for ArchiveSeal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchiveSeal")
            .field("master_key", &"<redacted>")
            .field("cluster", &self.cluster)
            .finish()
    }
}

/// A cluster's identity: the SHA-256 of its root CA certificate, as
/// `sha256:<hex>`. The root CA is made once, at `relish init`, can't be
/// rotated, and comes back with a council recovered from a backup, so
/// archives stay restorable across all of those, and no other cluster
/// shares it.
pub fn cluster_identity(root_ca_der: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(root_ca_der)))
}

/// The salt one archive is sealed under, from what identifies its
/// snapshot. Unique per snapshot, and the same on every retry of its
/// export, so a retried export makes the same bytes.
pub fn archive_salt(
    cluster: &str,
    node: &str,
    namespace: &str,
    app: &str,
    volume_path: &str,
    snapshot: &str,
    created_at: SystemTime,
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"reliaburger-volume-archive-salt-v1");
    let nanos = created_at
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for field in [cluster, node, namespace, app, volume_path, snapshot] {
        // Length-prefixed, so ("ab", "c") and ("a", "bc") differ.
        hasher.update((field.len() as u64).to_be_bytes());
        hasher.update(field.as_bytes());
    }
    hasher.update(nanos.to_be_bytes());
    hasher.finalize().into()
}

/// The last component of an archive's key: its content's digest.
pub fn archive_file_name(sha256: &str) -> String {
    format!("sha256-{sha256}.tar.gz.sealed")
}

/// Write `root` to `out` as a sealed archive: tar, then gzip, then the seal.
/// Blocking. Hands `out` back once the last chunk is sealed.
pub fn write_archive<W: Write>(
    out: W,
    root: &Path,
    seal: &ArchiveSeal,
    salt: [u8; 32],
) -> std::io::Result<(W, tree::TreeStats)> {
    let sealer = seal::SealWriter::new(out, &seal.master_key, salt, &seal.cluster)?;
    let encoder = flate2::write::GzEncoder::new(sealer, flate2::Compression::default());
    let mut builder = tar::Builder::new(encoder);
    let stats = tree::append_tree(&mut builder, root)?;
    let encoder = builder.into_inner()?;
    let out = encoder.finish()?.finish()?;
    Ok((out, stats))
}

/// Unpack a sealed archive into `destination`, an empty directory. Blocking.
///
/// Reads to the end of the seal even after the tar stream stops, so an
/// archive missing its last chunk never counts as restored.
pub fn read_archive<R: Read>(
    input: R,
    seal: &ArchiveSeal,
    destination: &Path,
) -> Result<(), ReadProblem> {
    let mut opener = seal::OpenReader::new(input, &seal.master_key, Some(&seal.cluster)).map_err(
        |e| match e {
            seal::OpenError::Archive(e) => ReadProblem::Seal(e),
            seal::OpenError::Io(e) => ReadProblem::Io(format!("read: {e}")),
        },
    )?;
    let mut decoder = flate2::read::GzDecoder::new(&mut opener);
    let unpacked = tree::unpack_tree(&mut decoder, destination)
        .and_then(|()| std::io::copy(&mut decoder, &mut std::io::sink()).map(drop));
    drop(decoder);
    let unpacked =
        unpacked.and_then(|()| std::io::copy(&mut opener, &mut std::io::sink()).map(drop));
    // The seal's own verdict comes first: gzip and tar only see its
    // effects, as a short or garbled stream.
    if let Some(failure) = opener.failure() {
        return Err(ReadProblem::Seal(failure.clone()));
    }
    unpacked.map_err(|e| ReadProblem::Unpack(e.to_string()))?;
    if !opener.finished() {
        return Err(ReadProblem::Seal(seal::SealError::Truncated));
    }
    Ok(())
}

/// Why [`read_archive`] failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReadProblem {
    #[error("{0}")]
    Seal(seal::SealError),
    #[error("unpack: {0}")]
    Unpack(String),
    #[error("read: {0}")]
    Io(String),
}

/// Why an archive couldn't be listed or restored. Each way an archive can
/// be unusable has its own variant, and [`ArchiveError::code`] a stable
/// name for it, which JSON output and a rehearsal's report carry.
#[derive(Debug, thiserror::Error)]
pub enum ArchiveError {
    #[error("invalid destination {url}: {reason}")]
    Destination { url: String, reason: String },
    #[error("manifest {manifest} is missing")]
    ManifestMissing { manifest: String },
    #[error("manifest {manifest}: {problem}")]
    Manifest {
        manifest: String,
        problem: ManifestProblem,
    },
    #[error(
        "archive {archive} was sealed by cluster {archive_cluster}, not this one \
         ({this_cluster}); restore it on the cluster that wrote it"
    )]
    OtherCluster {
        archive: String,
        archive_cluster: String,
        this_cluster: String,
    },
    #[error("archive {archive} is missing")]
    ArchiveMissing { archive: String },
    #[error("archive {archive} is truncated: {found} of its {expected} bytes")]
    Truncated {
        archive: String,
        expected: u64,
        found: u64,
    },
    #[error("archive {archive} is corrupted: {reason}")]
    Corrupted { archive: String, reason: String },
    #[error(
        "archive {archive} was sealed under another master key; restore it with the key of \
         the cluster that wrote it"
    )]
    WrongKey { archive: String },
    #[error("archive {archive} could not be unpacked: {reason}")]
    Unpack { archive: String, reason: String },
    #[error("restore destination {path} already exists")]
    DestinationExists { path: PathBuf },
    #[error("manifest {manifest} is for {found}, not {expected}")]
    OtherVolume {
        manifest: String,
        found: String,
        expected: String,
    },
    #[error("object store: {0}")]
    Store(String),
    #[error("{0}")]
    Io(String),
}

impl ArchiveError {
    /// A stable name for the failure.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Destination { .. } => "invalid_destination",
            Self::ManifestMissing { .. } => "manifest_missing",
            Self::Manifest { .. } => "manifest_unreadable",
            Self::OtherCluster { .. } => "other_cluster",
            Self::ArchiveMissing { .. } => "archive_missing",
            Self::Truncated { .. } => "truncated",
            Self::Corrupted { .. } => "corrupted",
            Self::WrongKey { .. } => "wrong_key",
            Self::Unpack { .. } => "unpack_failed",
            Self::DestinationExists { .. } => "destination_exists",
            Self::OtherVolume { .. } => "other_volume",
            Self::Store(_) => "object_store",
            Self::Io(_) => "io",
        }
    }

    fn from_read(archive: &str, problem: ReadProblem) -> Self {
        let archive = archive.to_string();
        match problem {
            ReadProblem::Seal(seal::SealError::WrongKey) => Self::WrongKey { archive },
            ReadProblem::Seal(seal::SealError::OtherCluster { found, expected }) => {
                Self::OtherCluster {
                    archive,
                    archive_cluster: found,
                    this_cluster: expected,
                }
            }
            ReadProblem::Seal(seal::SealError::Truncated) => Self::Corrupted {
                archive,
                reason: "the sealed stream ends before its last chunk".to_string(),
            },
            ReadProblem::Seal(other) => Self::Corrupted {
                archive,
                reason: other.to_string(),
            },
            ReadProblem::Unpack(reason) => Self::Unpack { archive, reason },
            ReadProblem::Io(reason) => Self::Io(reason),
        }
    }
}

/// One manifest found by [`ArchiveStore::list`]: what it says, or why it
/// can't be read.
#[derive(Debug)]
pub struct ListedArchive {
    /// The manifest's object key.
    pub manifest_key: String,
    pub manifest: Result<ArchiveManifest, ArchiveError>,
}

impl ListedArchive {
    /// When the snapshot was taken: from the manifest, or, for one that
    /// can't be read, from its key, which starts with the creation time in
    /// nanoseconds.
    fn created_nanos(&self) -> u128 {
        match &self.manifest {
            Ok(manifest) => manifest
                .created_at
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            Err(_) => self
                .manifest_key
                .rsplit('/')
                .next()
                .and_then(|name| name.split('-').next())
                .and_then(|nanos| nanos.parse().ok())
                .unwrap_or(0),
        }
    }
}

/// A destination's archives, read back.
pub struct ArchiveStore {
    store: Arc<dyn ObjectStore>,
    prefix: object_store::path::Path,
}

impl ArchiveStore {
    /// The store behind `url` (`file://`, `s3://`, `gs://`), with
    /// credentials from the environment, as the uploader opens it.
    pub fn from_url(url: &str) -> Result<Self, ArchiveError> {
        let destination = |reason: String| ArchiveError::Destination {
            url: url.to_string(),
            reason,
        };
        let parsed = url::Url::parse(url).map_err(|e| destination(e.to_string()))?;
        let (store, prefix) =
            crate::object_storage::open(&parsed).map_err(|e| destination(e.to_string()))?;
        Ok(Self::new(Arc::from(store), prefix))
    }

    /// Over an already open store.
    pub fn new(store: Arc<dyn ObjectStore>, prefix: object_store::path::Path) -> Self {
        Self { store, prefix }
    }

    /// Every manifest for `namespace/app`, whichever node and volume wrote
    /// it, newest first. Reads manifests only, so it needs no master key.
    /// A manifest that can't be read is listed with its reason rather than
    /// failing the listing.
    pub async fn list(
        &self,
        namespace: &str,
        app: &str,
    ) -> Result<Vec<ListedArchive>, ArchiveError> {
        let app_prefix = self.prefix.clone().join(namespace).join(app);
        let mut keys = Vec::new();
        let mut listing = self.store.list(Some(&app_prefix));
        while let Some(object) = listing.next().await {
            let object = object.map_err(|e| ArchiveError::Store(e.to_string()))?;
            let key = object.location;
            // <prefix>/<ns>/<app>/<node>/<volume>/manifests/<name>.json
            let mut parts: Vec<_> = key.parts().collect();
            let is_manifest = parts.len() >= 2
                && parts[parts.len() - 2].as_ref() == "manifests"
                && parts
                    .pop()
                    .is_some_and(|name| name.as_ref().ends_with(".json"));
            if is_manifest {
                keys.push(key);
            }
        }
        let mut listed = Vec::with_capacity(keys.len());
        for key in keys {
            let manifest = self.read_manifest(&key).await;
            listed.push(ListedArchive {
                manifest_key: key.to_string(),
                manifest,
            });
        }
        listed.sort_by(|a, b| {
            b.created_nanos()
                .cmp(&a.created_nanos())
                .then_with(|| a.manifest_key.cmp(&b.manifest_key))
        });
        Ok(listed)
    }

    async fn read_manifest(
        &self,
        key: &object_store::path::Path,
    ) -> Result<ArchiveManifest, ArchiveError> {
        let bytes = match self.store.get(key).await {
            Ok(got) => got
                .bytes()
                .await
                .map_err(|e| ArchiveError::Store(e.to_string()))?,
            Err(object_store::Error::NotFound { .. }) => {
                return Err(ArchiveError::ManifestMissing {
                    manifest: key.to_string(),
                });
            }
            Err(e) => return Err(ArchiveError::Store(e.to_string())),
        };
        read_manifest(&bytes).map_err(|problem| ArchiveError::Manifest {
            manifest: key.to_string(),
            problem,
        })
    }

    /// Restore the archive `manifest_key` names into `destination`, which
    /// must not exist yet; its parent holds the download while it's
    /// checked. On any failure nothing is left at `destination`.
    ///
    /// The checks run cheapest first, and each failure has its own reason:
    /// the manifest (missing, unreadable, another schema), the cluster that
    /// sealed it, the archive's presence, its length (truncated), its
    /// digest (corrupted), the master key, and then every chunk as it
    /// unpacks.
    pub async fn restore_into(
        &self,
        manifest_key: &str,
        seal: &ArchiveSeal,
        destination: &Path,
    ) -> Result<ArchiveManifest, ArchiveError> {
        self.restore(
            manifest_key,
            seal,
            Unpacking {
                destination,
                into: Into_::New,
                expect: None,
                progress: None,
            },
        )
        .await
    }

    /// Restore the archive `manifest_key` names into `staging`, an empty
    /// directory that already exists: a cold move's private staging, which
    /// the target made as it makes a volume (a Btrfs subvolume with its
    /// quota, or a mounted loop image), so it can't be created here (#2115).
    /// The manifest must be for `expect`'s volume. `progress` counts the
    /// bytes downloaded, then the archive's bytes read as it unpacks.
    ///
    /// On failure `staging` is emptied but kept: the caller made it, and
    /// discards it. Nothing is renamed into place here; the move switches
    /// the staged copy in, by rename, only after activation.
    pub async fn restore_into_staging(
        &self,
        manifest_key: &str,
        seal: &ArchiveSeal,
        staging: &Path,
        expect: &ArchiveVolume,
        progress: Arc<std::sync::atomic::AtomicU64>,
    ) -> Result<ArchiveManifest, ArchiveError> {
        self.restore(
            manifest_key,
            seal,
            Unpacking {
                destination: staging,
                into: Into_::EmptyStaging,
                expect: Some(expect),
                progress: Some(progress),
            },
        )
        .await
    }

    async fn restore(
        &self,
        manifest_key: &str,
        seal: &ArchiveSeal,
        unpacking: Unpacking<'_>,
    ) -> Result<ArchiveManifest, ArchiveError> {
        let Unpacking {
            destination,
            into,
            expect,
            progress,
        } = unpacking;
        let key = object_store::path::Path::from(manifest_key);
        let manifest = self.read_manifest(&key).await?;
        if let Some(expect) = expect
            && (manifest.namespace != expect.namespace
                || manifest.app != expect.app
                || manifest.volume_path != expect.volume_path)
        {
            return Err(ArchiveError::OtherVolume {
                manifest: manifest_key.to_string(),
                found: format!(
                    "{}/{} {}",
                    manifest.namespace, manifest.app, manifest.volume_path
                ),
                expected: format!("{}/{} {}", expect.namespace, expect.app, expect.volume_path),
            });
        }
        if manifest.cluster != seal.cluster {
            return Err(ArchiveError::OtherCluster {
                archive: manifest.archive,
                archive_cluster: manifest.cluster,
                this_cluster: seal.cluster.clone(),
            });
        }
        let parent = destination
            .parent()
            .ok_or_else(|| ArchiveError::Io(format!("{} has no parent", destination.display())))?
            .to_path_buf();

        let download = self
            .download(&manifest, &parent, progress.as_deref())
            .await?;
        let archive = manifest.archive.clone();
        let seal = seal.clone();
        let destination = destination.to_path_buf();
        tokio::task::spawn_blocking(move || {
            // Closed and unlinked here, off the runtime, before the
            // restore returns.
            let download = download.into_inner();
            let result = match into {
                Into_::New => unpack_download(&download, &archive, &seal, &destination),
                Into_::EmptyStaging => {
                    unpack_into_staging(&download, &archive, &seal, &destination, progress)
                }
            };
            drop(download);
            // Remove what this restore unpacked, never a directory that
            // was there before it. A staging the caller made stays, empty.
            match (&result, into) {
                (Err(ArchiveError::DestinationExists { .. }), _) | (Ok(()), _) => {}
                (Err(_), Into_::New) => {
                    let _ = std::fs::remove_dir_all(&destination);
                }
                (Err(_), Into_::EmptyStaging) => {
                    let _ = clear_dir(&destination);
                }
            }
            result
        })
        .await
        .map_err(|e| ArchiveError::Io(format!("restore task: {e}")))??;
        Ok(manifest)
    }

    /// Download the archive beside `parent` into a temporary file, checking
    /// its length and digest against the manifest.
    async fn download(
        &self,
        manifest: &ArchiveManifest,
        parent: &Path,
        progress: Option<&std::sync::atomic::AtomicU64>,
    ) -> Result<crate::off_runtime_drop::DropOffRuntime<tempfile::NamedTempFile>, ArchiveError>
    {
        let archive_key = object_store::path::Path::from(manifest.archive.as_str());
        let mut stream = match self.store.get(&archive_key).await {
            Ok(got) => got.into_stream(),
            Err(object_store::Error::NotFound { .. }) => {
                return Err(ArchiveError::ArchiveMissing {
                    archive: manifest.archive.clone(),
                });
            }
            Err(e) => return Err(ArchiveError::Store(e.to_string())),
        };
        let parent = parent.to_path_buf();
        let spool = tokio::task::spawn_blocking(move || {
            tempfile::Builder::new()
                .prefix(".archive-download-")
                .tempfile_in(&parent)
        })
        .await
        .map_err(|e| ArchiveError::Io(format!("download task: {e}")))?
        .map_err(|e| ArchiveError::Io(format!("download spool: {e}")))?;
        let spool = crate::off_runtime_drop::DropOffRuntime::new(spool);
        match Self::fill_spool(manifest, &spool, &mut stream, progress).await {
            Ok(()) => Ok(spool),
            Err(e) => {
                // Gone before the caller hears of the failure.
                spool.drop_and_wait().await;
                Err(e)
            }
        }
    }

    /// Stream the archive into `spool`, checking its length and digest.
    async fn fill_spool<S, B>(
        manifest: &ArchiveManifest,
        spool: &tempfile::NamedTempFile,
        stream: &mut S,
        progress: Option<&std::sync::atomic::AtomicU64>,
    ) -> Result<(), ArchiveError>
    where
        S: futures_util::Stream<Item = object_store::Result<B>> + Unpin,
        B: AsRef<[u8]>,
    {
        let mut file = crate::off_runtime_drop::from_std(
            spool
                .as_file()
                .try_clone()
                .map_err(|e| ArchiveError::Io(format!("download spool: {e}")))?,
        );

        let mut hasher = Sha256::new();
        let mut found: u64 = 0;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| ArchiveError::Store(e.to_string()))?;
            let chunk = chunk.as_ref();
            found += chunk.len() as u64;
            if found > manifest.archive_bytes {
                return Err(ArchiveError::Corrupted {
                    archive: manifest.archive.clone(),
                    reason: format!(
                        "it holds more than the {} bytes its manifest names",
                        manifest.archive_bytes
                    ),
                });
            }
            hasher.update(chunk);
            if let Some(progress) = progress {
                progress.fetch_add(chunk.len() as u64, std::sync::atomic::Ordering::Relaxed);
            }
            file.write_all(chunk)
                .await
                .map_err(|e| ArchiveError::Io(format!("download spool: {e}")))?;
        }
        file.flush()
            .await
            .map_err(|e| ArchiveError::Io(format!("download spool: {e}")))?;
        drop(file);
        if found < manifest.archive_bytes {
            return Err(ArchiveError::Truncated {
                archive: manifest.archive.clone(),
                expected: manifest.archive_bytes,
                found,
            });
        }
        let digest = hex::encode(hasher.finalize());
        if digest != manifest.sha256 {
            return Err(ArchiveError::Corrupted {
                archive: manifest.archive.clone(),
                reason: format!("its bytes hash to {digest}, not {}", manifest.sha256),
            });
        }
        Ok(())
    }
}

/// Which volume an archive must be of, for a restore that knows where it
/// puts it (#2115).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveVolume {
    pub namespace: String,
    pub app: String,
    /// The volume's mount path in the app's spec.
    pub volume_path: String,
}

/// Where [`ArchiveStore::restore`] unpacks.
#[derive(Debug, Clone, Copy)]
enum Into_ {
    /// A directory it creates, which mustn't exist.
    New,
    /// An empty directory the caller made.
    EmptyStaging,
}

/// What one restore unpacks, where, and what it checks on the way.
struct Unpacking<'a> {
    destination: &'a Path,
    into: Into_,
    expect: Option<&'a ArchiveVolume>,
    progress: Option<Arc<std::sync::atomic::AtomicU64>>,
}

/// Remove everything inside `dir`, keeping `dir`. Never follows a symlink.
/// Blocking.
fn clear_dir(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        } else {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Unpack a downloaded archive into `staging`, an empty directory that
/// exists. Blocking.
fn unpack_into_staging(
    download: &tempfile::NamedTempFile,
    archive: &str,
    seal: &ArchiveSeal,
    staging: &Path,
    progress: Option<Arc<std::sync::atomic::AtomicU64>>,
) -> Result<(), ArchiveError> {
    let empty = std::fs::read_dir(staging)
        .map_err(|e| ArchiveError::Io(format!("{}: {e}", staging.display())))?
        .next()
        .is_none();
    if !empty {
        return Err(ArchiveError::DestinationExists {
            path: staging.to_path_buf(),
        });
    }
    unpack_file(download, archive, seal, staging, progress)
}

/// Counts the bytes read through it, for a restore's progress.
struct Counted<R> {
    inner: R,
    progress: Option<Arc<std::sync::atomic::AtomicU64>>,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buf)?;
        if let Some(progress) = &self.progress {
            progress.fetch_add(read as u64, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(read)
    }
}

/// Open a downloaded archive and unpack it into `destination`, which it
/// creates. Blocking.
fn unpack_download(
    download: &tempfile::NamedTempFile,
    archive: &str,
    seal: &ArchiveSeal,
    destination: &Path,
) -> Result<(), ArchiveError> {
    match std::fs::create_dir(destination) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(ArchiveError::DestinationExists {
                path: destination.to_path_buf(),
            });
        }
        Err(e) => return Err(ArchiveError::Io(format!("{}: {e}", destination.display()))),
    }
    unpack_file(download, archive, seal, destination, None)
}

fn unpack_file(
    download: &tempfile::NamedTempFile,
    archive: &str,
    seal: &ArchiveSeal,
    destination: &Path,
    progress: Option<Arc<std::sync::atomic::AtomicU64>>,
) -> Result<(), ArchiveError> {
    let file = std::fs::File::open(download.path())
        .map_err(|e| ArchiveError::Io(format!("download spool: {e}")))?;
    let counted = Counted {
        inner: file,
        progress,
    };
    read_archive(std::io::BufReader::new(counted), seal, destination)
        .map_err(|problem| ArchiveError::from_read(archive, problem))
}
