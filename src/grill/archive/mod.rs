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
///
/// Deliberately not `Clone`: share one behind an `Arc`, so there's one copy
/// of the key, wiped from memory when the last holder drops it.
pub struct ArchiveSeal {
    master_key: zeroize::Zeroizing<[u8; 32]>,
    /// The cluster's root CA fingerprint ([`cluster_identity`]).
    cluster: String,
}

impl ArchiveSeal {
    /// Seal with `master_key`, for the cluster `cluster` names.
    pub fn new(master_key: [u8; 32], cluster: String) -> Self {
        Self {
            master_key: zeroize::Zeroizing::new(master_key),
            cluster,
        }
    }

    /// The cluster's identity.
    pub fn cluster(&self) -> &str {
        &self.cluster
    }

    pub(crate) fn master_key(&self) -> &[u8; 32] {
        &self.master_key
    }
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
///
/// `None` for an empty certificate, which would give every such cluster the
/// same identity.
pub fn cluster_identity(root_ca_der: &[u8]) -> Option<String> {
    (!root_ca_der.is_empty())
        .then(|| format!("sha256:{}", hex::encode(Sha256::digest(root_ca_der))))
}

/// The salt `manifest`'s archive must have been sealed under, from the
/// snapshot it names.
pub fn manifest_salt(manifest: &ArchiveManifest) -> [u8; 32] {
    archive_salt(
        &manifest.cluster,
        &manifest.node,
        &manifest.namespace,
        &manifest.app,
        &manifest.volume_path,
        &manifest.snapshot,
        manifest.created_at,
    )
}

/// Fill in `manifest.authentication`: an HMAC of the rest of it, under a
/// key derived from the master key and the archive's salt.
pub fn authenticate_manifest(
    manifest: &mut ArchiveManifest,
    seal: &ArchiveSeal,
) -> Result<(), seal::SealError> {
    let canonical = manifest::canonical_bytes(manifest)
        .map_err(|e| seal::SealError::Crypto(format!("manifest serialise: {e}")))?;
    let tag = seal::manifest_tag(seal.master_key(), &manifest_salt(manifest), &canonical)?;
    manifest.authentication = hex::encode(tag);
    Ok(())
}

/// Whether `manifest`'s authentication holds under `seal`'s key.
fn manifest_authentic(manifest: &ArchiveManifest, seal: &ArchiveSeal) -> bool {
    let Ok(tag) = hex::decode(&manifest.authentication) else {
        return false;
    };
    // A manifest that won't serialise can't be authentic.
    let Ok(canonical) = manifest::canonical_bytes(manifest) else {
        return false;
    };
    seal::manifest_tag_matches(
        seal.master_key(),
        &manifest_salt(manifest),
        &canonical,
        &tag,
    )
    .unwrap_or(false)
}

/// The most bytes a manifest may have. One is about 1 KiB.
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

/// The most manifests one listing reads.
pub const MAX_LISTED_MANIFESTS: usize = 10_000;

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

/// An object key as a listing or a receipt prints it, which is already
/// escaped: parsed as it is, never escaped again. `Path::from` would escape
/// each `%` once more, so a volume whose mount path has several segments
/// (`/var/lib/postgresql/data`, stored as `var%252Flib…`) would name an
/// object that isn't there.
fn stored_key(key: &str) -> Result<object_store::path::Path, String> {
    object_store::path::Path::parse(key)
        .map_err(|error| format!("{key} isn't an object key: {error}"))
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
    let sealer = seal::SealWriter::new(out, seal.master_key(), salt, &seal.cluster)?;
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
/// `salt` is the one the archive's manifest names ([`manifest_salt`]); an
/// archive sealed for another snapshot is refused before anything opens.
/// `entries`, if given, counts the files, directories and links made.
pub fn read_archive<R: Read>(
    input: R,
    seal: &ArchiveSeal,
    salt: &[u8; 32],
    destination: &Path,
    entries: Option<&std::sync::atomic::AtomicU64>,
) -> Result<(), ReadProblem> {
    let mut opener =
        seal::OpenReader::new(input, seal.master_key(), Some(&seal.cluster), Some(salt)).map_err(
            |e| match e {
                seal::OpenError::Archive(e) => ReadProblem::Seal(e),
                seal::OpenError::Io(e) => ReadProblem::Io(format!("read: {e}")),
            },
        )?;
    let mut decoder = flate2::read::GzDecoder::new(&mut opener);
    let unpacked = tree::unpack_tree(&mut decoder, destination, entries)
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
        "manifest {manifest} doesn't match its archive: {reason}; someone with write access \
         to the bucket may have changed it"
    )]
    ManifestMismatch { manifest: String, reason: String },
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
    #[error(
        "archive {archive} needs {needed} bytes free on the volumes filesystem and only \
         {available} are; free some space and restore again"
    )]
    NoSpace {
        archive: String,
        needed: u64,
        available: u64,
    },
    #[error(
        "archive {archive} holds {needed} bytes, more than the volume's size of {size}; give \
         the volume a larger `size` and restore again"
    )]
    VolumeTooSmall {
        archive: String,
        needed: u64,
        size: u64,
    },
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
            Self::ManifestMismatch { .. } => "manifest_mismatch",
            Self::OtherCluster { .. } => "other_cluster",
            Self::ArchiveMissing { .. } => "archive_missing",
            Self::Truncated { .. } => "truncated",
            Self::Corrupted { .. } => "corrupted",
            Self::WrongKey { .. } => "wrong_key",
            Self::Unpack { .. } => "unpack_failed",
            Self::DestinationExists { .. } => "destination_exists",
            Self::OtherVolume { .. } => "other_volume",
            Self::NoSpace { .. } => "no_space",
            Self::VolumeTooSmall { .. } => "volume_too_small",
            Self::Store(_) => "object_store",
            Self::Io(_) => "io",
        }
    }

    /// Every code [`ArchiveError::code`] gives.
    pub const CODES: &'static [&'static str] = &[
        "invalid_destination",
        "manifest_missing",
        "manifest_unreadable",
        "manifest_mismatch",
        "other_cluster",
        "archive_missing",
        "truncated",
        "corrupted",
        "wrong_key",
        "unpack_failed",
        "destination_exists",
        "other_volume",
        "no_space",
        "volume_too_small",
        "object_store",
        "io",
    ];

    fn from_read(manifest: &str, archive: &str, problem: ReadProblem) -> Self {
        let archive = archive.to_string();
        match problem {
            ReadProblem::Seal(seal::SealError::OtherSnapshot) => Self::ManifestMismatch {
                manifest: manifest.to_string(),
                reason: format!("{archive} was sealed for another snapshot"),
            },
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
    /// it, newest first. Reads manifests only, so it needs no master key,
    /// and so nothing it returns is authenticated: a restore checks the
    /// manifest it uses against the master key. A manifest that can't be
    /// read is listed with its reason rather than failing the listing.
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
            if !is_manifest {
                continue;
            }
            if keys.len() == MAX_LISTED_MANIFESTS {
                return Err(ArchiveError::Store(format!(
                    "{app_prefix} holds more than {MAX_LISTED_MANIFESTS} manifests; prune it, \
                     or lower [storage.snapshots] retain"
                )));
            }
            keys.push(key);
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

    /// Read the manifest at `key`: at most [`MAX_MANIFEST_BYTES`], parsed,
    /// and filed where its own fields say it belongs.
    async fn read_manifest(
        &self,
        key: &object_store::path::Path,
    ) -> Result<ArchiveManifest, ArchiveError> {
        let unreadable = |reason: String| ArchiveError::Manifest {
            manifest: key.to_string(),
            problem: ManifestProblem::Unreadable(reason),
        };
        let got = match self.store.get(key).await {
            Ok(got) => got,
            Err(object_store::Error::NotFound { .. }) => {
                return Err(ArchiveError::ManifestMissing {
                    manifest: key.to_string(),
                });
            }
            Err(e) => return Err(ArchiveError::Store(e.to_string())),
        };
        if got.meta.size > MAX_MANIFEST_BYTES {
            return Err(unreadable(format!(
                "it is {} bytes, more than a manifest's {MAX_MANIFEST_BYTES}",
                got.meta.size
            )));
        }
        let bytes = got
            .bytes()
            .await
            .map_err(|e| ArchiveError::Store(e.to_string()))?;
        if bytes.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(unreadable(format!(
                "it is more than a manifest's {MAX_MANIFEST_BYTES} bytes"
            )));
        }
        let manifest = read_manifest(&bytes).map_err(|problem| ArchiveError::Manifest {
            manifest: key.to_string(),
            problem,
        })?;
        self.check_placement(key, &manifest)
            .map_err(|reason| ArchiveError::ManifestMismatch {
                manifest: key.to_string(),
                reason,
            })?;
        Ok(manifest)
    }

    /// A manifest sits at `<prefix>/<namespace>/<app>/<node>/<volume>/
    /// manifests/<name>`, and its archive at `.../archives/<digest name>`
    /// beside it. One that names another app, node or volume than its own
    /// place, or points at an archive elsewhere, is refused.
    fn check_placement(
        &self,
        key: &object_store::path::Path,
        manifest: &ArchiveManifest,
    ) -> Result<(), String> {
        let relative: Vec<String> = key
            .prefix_match(&self.prefix)
            .ok_or_else(|| format!("it isn't under {}", self.prefix))?
            .map(|part| part.as_ref().to_string())
            .collect();
        let slug = crate::grill::snapshot::volume_slug(&manifest.volume_path);
        // The key's parts are escaped as the writer's `join` escaped them
        // (the slug's `%` included), so the expected parts are too.
        let expected: Vec<String> = [
            manifest.namespace.as_str(),
            manifest.app.as_str(),
            manifest.node.as_str(),
            slug.as_str(),
            "manifests",
        ]
        .into_iter()
        .map(|part| {
            object_store::path::PathPart::from(part)
                .as_ref()
                .to_string()
        })
        .collect();
        if relative.len() != 6 || relative[..5] != expected[..] {
            return Err(format!(
                "it names {}/{} on {} ({}), not the place it's stored",
                manifest.namespace, manifest.app, manifest.node, manifest.volume_path
            ));
        }
        let archive = self
            .prefix
            .clone()
            .join(manifest.namespace.as_str())
            .join(manifest.app.as_str())
            .join(manifest.node.as_str())
            .join(slug.as_str())
            .join("archives")
            .join(archive_file_name(&manifest.sha256));
        if manifest.archive != archive.as_ref() {
            return Err(format!(
                "its archive {} isn't the one beside it ({archive})",
                manifest.archive
            ));
        }
        Ok(())
    }

    /// Restore the archive `manifest_key` names into `destination`, which
    /// must not exist yet; its parent holds the download while it's
    /// checked, and the destination is made `0700` until the archive's own
    /// root mode lands. On any failure nothing is left at `destination`.
    /// A restore killed part-way can leave a partial `destination`:
    /// staging and renaming it into place is the caller's (group 2's) job.
    ///
    /// The checks run cheapest first, and each failure has its own
    /// [`ArchiveError::code`]: the destination (`destination_exists`), the
    /// manifest (`manifest_missing`, `manifest_unreadable`, and
    /// `manifest_mismatch` for one filed somewhere its fields don't name),
    /// the cluster it names (`other_cluster`), the archive's presence
    /// (`archive_missing`), its length (`truncated`) and digest
    /// (`corrupted`), then the sealed header: the cluster again, the
    /// snapshot the manifest names (`manifest_mismatch`) and the master key
    /// (`wrong_key`); then the manifest's own authentication
    /// (`manifest_mismatch`), and every chunk as it unpacks (`corrupted`).
    pub async fn restore_into(
        &self,
        manifest_key: &str,
        seal: &Arc<ArchiveSeal>,
        destination: &Path,
    ) -> Result<ArchiveManifest, ArchiveError> {
        let exists = destination.to_path_buf();
        let taken = tokio::task::spawn_blocking(move || std::fs::symlink_metadata(&exists).is_ok())
            .await
            .map_err(|e| ArchiveError::Io(format!("restore task: {e}")))?;
        if taken {
            return Err(ArchiveError::DestinationExists {
                path: destination.to_path_buf(),
            });
        }
        self.restore(
            manifest_key,
            seal,
            Unpacking {
                destination,
                into: Into_::New,
                expect: None,
                room: None,
                counts: None,
            },
        )
        .await
    }

    /// Restore the archive `manifest_key` names into `staging`, an empty
    /// directory that already exists: a cold move's private staging, which
    /// the target made as it makes a volume (a Btrfs subvolume with its
    /// quota, or a mounted loop image), so it can't be created here (#2115).
    /// The manifest must be for `expect`'s volume (`other_volume`), and
    /// every check [`ArchiveStore::restore_into`] makes applies. `counts`
    /// counts the bytes downloaded, then the archive's bytes read as it
    /// unpacks, and the files, directories and links it makes.
    ///
    /// On failure `staging` is emptied but kept: the caller made it, and
    /// discards it. Nothing is renamed into place here: the move switches
    /// the staged copy in, by rename, only after activation, so a restore
    /// killed part-way never leaves a partial volume where an app mounts
    /// one.
    pub async fn restore_into_staging(
        &self,
        manifest_key: &str,
        seal: &Arc<ArchiveSeal>,
        staging: &Path,
        expect: &ArchiveVolume,
        room: Room,
        counts: RestoreCounts,
    ) -> Result<ArchiveManifest, ArchiveError> {
        self.restore(
            manifest_key,
            seal,
            Unpacking {
                destination: staging,
                into: Into_::EmptyStaging,
                expect: Some(expect),
                room: Some(room),
                counts: Some(counts),
            },
        )
        .await
    }

    async fn restore(
        &self,
        manifest_key: &str,
        seal: &Arc<ArchiveSeal>,
        unpacking: Unpacking<'_>,
    ) -> Result<ArchiveManifest, ArchiveError> {
        let Unpacking {
            destination,
            into,
            expect,
            room,
            counts,
        } = unpacking;
        let key = stored_key(manifest_key).map_err(|reason| ArchiveError::Manifest {
            manifest: manifest_key.to_string(),
            problem: ManifestProblem::Unreadable(reason),
        })?;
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

        // Nothing the manifest says is trusted until its tag holds, and its
        // `archive_bytes` sizes the download: check the archive's header
        // (key, cluster, snapshot) and then the tag first, from the
        // header's few bytes, and fetch the archive only after.
        self.check_before_download(manifest_key, &manifest, seal)
            .await?;
        // The sizes are the authenticated manifest's now: refuse an archive
        // that can't fit before a byte of it lands (#3265 review).
        if let Some(room) = room {
            room.check(&manifest)?;
        }
        let download = self
            .download(
                &manifest,
                &parent,
                counts.as_ref().map(|counts| counts.bytes.as_ref()),
            )
            .await?;
        let checked = manifest.clone();
        let seal = Arc::clone(seal);
        let destination = destination.to_path_buf();
        let manifest_key = manifest_key.to_string();
        tokio::task::spawn_blocking(move || {
            // Closed and unlinked here, off the runtime, before the
            // restore returns.
            let download = download.into_inner();
            let result = unpack_download(
                &download,
                &manifest_key,
                &checked,
                &seal,
                &destination,
                into,
                counts,
            );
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

    /// Check `manifest`'s archive header and the manifest's own tag before
    /// anything downloads (#2115, the #3257 re-check). Reads at most
    /// [`seal::MAX_HEADER_BYTES`] of the archive. A wrong master key fails
    /// on the header's key check as `wrong_key`, before the tag (which the
    /// same key verifies) could call it `manifest_mismatch`.
    async fn check_before_download(
        &self,
        manifest_key: &str,
        manifest: &ArchiveManifest,
        seal: &ArchiveSeal,
    ) -> Result<(), ArchiveError> {
        let archive_key =
            stored_key(&manifest.archive).map_err(|_| ArchiveError::ArchiveMissing {
                archive: manifest.archive.clone(),
            })?;
        let stored = match self.store.head(&archive_key).await {
            Ok(meta) => meta.size,
            Err(object_store::Error::NotFound { .. }) => {
                return Err(ArchiveError::ArchiveMissing {
                    archive: manifest.archive.clone(),
                });
            }
            Err(e) => return Err(ArchiveError::Store(e.to_string())),
        };
        let wanted = (seal::MAX_HEADER_BYTES as u64).min(stored);
        let header = match self.store.get_range(&archive_key, 0..wanted).await {
            Ok(bytes) => bytes,
            Err(object_store::Error::NotFound { .. }) => {
                return Err(ArchiveError::ArchiveMissing {
                    archive: manifest.archive.clone(),
                });
            }
            Err(e) => return Err(ArchiveError::Store(e.to_string())),
        };
        let salt = manifest_salt(manifest);
        let from_read = |problem| ArchiveError::from_read(manifest_key, &manifest.archive, problem);
        seal::OpenReader::new(
            std::io::Cursor::new(header.as_ref()),
            seal.master_key(),
            Some(&seal.cluster),
            Some(&salt),
        )
        .map_err(|e| match e {
            seal::OpenError::Archive(e) => from_read(ReadProblem::Seal(e)),
            seal::OpenError::Io(e) => ArchiveError::Io(format!("read: {e}")),
        })?;
        if !manifest_authentic(manifest, seal) {
            return Err(ArchiveError::ManifestMismatch {
                manifest: manifest_key.to_string(),
                reason: "its authentication doesn't hold under this cluster's master key"
                    .to_string(),
            });
        }
        Ok(())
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
        let archive_key =
            stored_key(&manifest.archive).map_err(|_| ArchiveError::ArchiveMissing {
                archive: manifest.archive.clone(),
            })?;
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
            file.write_all(chunk).await.map_err(|e| {
                // A full disk or quota won't empty itself: fail for good.
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
                ) {
                    ArchiveError::NoSpace {
                        archive: manifest.archive.clone(),
                        needed: manifest.archive_bytes,
                        available: found.saturating_sub(chunk.len() as u64),
                    }
                } else {
                    ArchiveError::Io(format!("download spool: {e}"))
                }
            })?;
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
    /// A directory it creates, `0700` until the archive's root mode lands,
    /// which mustn't exist.
    New,
    /// An empty directory the caller made.
    EmptyStaging,
}

/// What one restore unpacks, where, and what it checks on the way.
/// The room a restore has where it unpacks (#2115): the volumes
/// filesystem's free bytes, which the download spool also takes, and the
/// size the restored volume gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    /// Free bytes on the filesystem the spool and the staging are on.
    pub free_bytes: u64,
    /// The size the restored volume gets, if it has one.
    pub volume_size: Option<u64>,
    /// Whether the unpacked files take that filesystem's free space too:
    /// not for a loop image, which is allocated in full beforehand.
    pub unpacks_here: bool,
}

impl Room {
    /// Whether `manifest`'s archive fits: its files in the volume's size,
    /// and the spool and the files in the free space, with a tenth spare.
    pub fn check(&self, manifest: &ArchiveManifest) -> Result<(), ArchiveError> {
        // What the snapshot held, or for one that didn't say, at least
        // what its archive holds.
        let unpacked = manifest.snapshot_bytes.max(manifest.archive_bytes);
        if let Some(size) = self.volume_size
            && manifest.snapshot_bytes > size
        {
            return Err(ArchiveError::VolumeTooSmall {
                archive: manifest.archive.clone(),
                needed: manifest.snapshot_bytes,
                size,
            });
        }
        let needed =
            manifest
                .archive_bytes
                .saturating_add(if self.unpacks_here { unpacked } else { 0 });
        if self.free_bytes < needed.saturating_add(needed / 10) {
            return Err(ArchiveError::NoSpace {
                archive: manifest.archive.clone(),
                needed,
                available: self.free_bytes,
            });
        }
        Ok(())
    }
}

/// What a restore counts as it goes, for its move's progress: bytes
/// downloaded and then read, and the files, directories and links made.
/// Each counter is shared on its own, so the caller can hold the same
/// counters in its own progress (#2115).
#[derive(Debug, Clone, Default)]
pub struct RestoreCounts {
    /// Bytes downloaded, then the archive's bytes read as it unpacks.
    pub bytes: Arc<std::sync::atomic::AtomicU64>,
    /// Files, directories and links made.
    pub entries: Arc<std::sync::atomic::AtomicU64>,
}

struct Unpacking<'a> {
    destination: &'a Path,
    into: Into_,
    expect: Option<&'a ArchiveVolume>,
    room: Option<Room>,
    counts: Option<RestoreCounts>,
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

/// Check a downloaded archive's header and its manifest's authentication,
/// then unpack it into `destination`: one it creates, or an empty staging
/// the caller made. Blocking.
fn unpack_download(
    download: &tempfile::NamedTempFile,
    manifest_key: &str,
    manifest: &ArchiveManifest,
    seal: &ArchiveSeal,
    destination: &Path,
    into: Into_,
    counts: Option<RestoreCounts>,
) -> Result<(), ArchiveError> {
    use std::os::unix::fs::DirBuilderExt;
    let salt = manifest_salt(manifest);
    let from_read = |problem| ArchiveError::from_read(manifest_key, &manifest.archive, problem);
    // The header first: another snapshot's archive and the wrong key each
    // get their own reason before the manifest's tag is judged.
    let file = std::fs::File::open(download.path())
        .map_err(|e| ArchiveError::Io(format!("download spool: {e}")))?;
    seal::OpenReader::new(file, seal.master_key(), Some(&seal.cluster), Some(&salt)).map_err(
        |e| match e {
            seal::OpenError::Archive(e) => from_read(ReadProblem::Seal(e)),
            seal::OpenError::Io(e) => ArchiveError::Io(format!("read: {e}")),
        },
    )?;
    if !manifest_authentic(manifest, seal) {
        return Err(ArchiveError::ManifestMismatch {
            manifest: manifest_key.to_string(),
            reason: "its authentication doesn't hold under this cluster's master key".to_string(),
        });
    }
    match into {
        Into_::New => match std::fs::DirBuilder::new().mode(0o700).create(destination) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(ArchiveError::DestinationExists {
                    path: destination.to_path_buf(),
                });
            }
            Err(e) => return Err(ArchiveError::Io(format!("{}: {e}", destination.display()))),
        },
        Into_::EmptyStaging => {
            let empty = std::fs::read_dir(destination)
                .map_err(|e| ArchiveError::Io(format!("{}: {e}", destination.display())))?
                .next()
                .is_none();
            if !empty {
                return Err(ArchiveError::DestinationExists {
                    path: destination.to_path_buf(),
                });
            }
        }
    }
    let file = std::fs::File::open(download.path())
        .map_err(|e| ArchiveError::Io(format!("download spool: {e}")))?;
    let counted = Counted {
        inner: file,
        progress: counts.as_ref().map(|counts| Arc::clone(&counts.bytes)),
    };
    read_archive(
        std::io::BufReader::new(counted),
        seal,
        &salt,
        destination,
        counts.as_ref().map(|counts| counts.entries.as_ref()),
    )
    .map_err(from_read)
}
