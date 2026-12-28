//! The manifest published beside each volume archive, and its reader
//! (#2115).
//!
//! Until 0.4.2 the manifest was written and never read: schema 1 named the
//! snapshot, its node and its volume, and nothing could use it. Schema 2 is
//! what a restore needs to know before it opens the archive: which cluster
//! sealed it, how the volume was provisioned (its backend and size limit),
//! who it was handed to, and which file properties the archive keeps.
//!
//! The reader checks the schema before anything else and names what it
//! found. Before 1.0 archives are the one format we read one release back
//! (decided question 10 of the 0.4.2 plan): the next release keeps a reader
//! for schema 2 beside its own, rather than migrating archives.

use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use super::tree::FileProperty;
use crate::grill::btrfs::VolumeBackend;
use crate::grill::volume::VolumeOwner;

/// The manifest schema this release writes.
pub const MANIFEST_SCHEMA: u32 = 2;

/// How an archive's bytes are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveFormat {
    /// A tar stream, gzipped, then sealed in 64 KiB chunks
    /// ([`super::seal`], envelope version 1).
    TarGzipSealedV1,
}

/// The volume an archive was taken from, as its node recorded it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeDescription {
    /// How the volume was provisioned. Snapshots exist only on Btrfs, so
    /// today this is always a subvolume; a restore may land on another.
    pub backend: VolumeBackend,
    /// The `size` the volume was created with, in bytes; `None` when
    /// unsized.
    pub size_bytes: Option<u64>,
    /// The container user the volume was last handed to; `None` before
    /// its first mount. A restore records it, so the first start doesn't
    /// walk the tree to chown it again.
    pub owner: Option<VolumeOwner>,
}

/// What a schema 2 manifest says about one archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveManifest {
    pub schema: u32,
    /// The cluster that sealed it: its root CA's fingerprint, the
    /// `cluster_id` `relish` shows. A restore refuses another cluster's.
    pub cluster: String,
    /// The release that wrote it, such as `0.4.2`.
    pub written_by: String,
    pub node: String,
    pub namespace: String,
    pub app: String,
    pub volume_path: String,
    pub snapshot: String,
    pub created_at: SystemTime,
    pub snapshot_bytes: u64,
    pub volume: VolumeDescription,
    pub format: ArchiveFormat,
    /// File properties the archive keeps.
    pub keeps: Vec<FileProperty>,
    /// File properties it leaves out.
    pub drops: Vec<FileProperty>,
    /// The archive's object key, with the destination's own prefix.
    pub archive: String,
    /// Hex SHA-256 of the archive's bytes, as stored.
    pub sha256: String,
    pub archive_bytes: u64,
    /// Hex HMAC-SHA-256 of the rest of the manifest
    /// ([`canonical_bytes`]), under a key derived from the master key and
    /// the archive's salt ([`super::authenticate_manifest`]). Listing
    /// can't check it; a restore does before it trusts any field.
    pub authentication: String,
}

/// The bytes a manifest's authentication covers: the manifest as JSON with
/// `authentication` empty. Field order is the struct's, so a reader that
/// parsed it gets the same bytes back.
///
/// An error rather than empty bytes on failure, so a manifest can never be
/// signed or checked over the empty string.
pub fn canonical_bytes(manifest: &ArchiveManifest) -> Result<Vec<u8>, serde_json::Error> {
    let mut unsigned = manifest.clone();
    unsigned.authentication = String::new();
    serde_json::to_vec(&unsigned)
}

/// Why a manifest can't be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManifestProblem {
    #[error("not a manifest: {0}")]
    Unreadable(String),
    #[error(
        "schema 1, written before 0.4.2: its archive isn't sealed and this release can't \
         restore it; unpack it by hand with `tar -xzf`"
    )]
    BeforeSealing,
    #[error("schema {0}, written by a newer release; restore it with that release")]
    Newer(u32),
    #[error("schema {0} is not one this release reads")]
    Unknown(u32),
    #[error("its archive key {archive} doesn't name its digest {sha256}")]
    Inconsistent { archive: String, sha256: String },
}

/// Read a manifest's bytes.
pub fn read_manifest(bytes: &[u8]) -> Result<ArchiveManifest, ManifestProblem> {
    #[derive(Deserialize)]
    struct Schema {
        schema: Option<u32>,
    }
    let schema = serde_json::from_slice::<Schema>(bytes)
        .map_err(|e| ManifestProblem::Unreadable(e.to_string()))?
        .schema
        .ok_or_else(|| ManifestProblem::Unreadable("it has no schema".to_string()))?;
    match schema {
        MANIFEST_SCHEMA => {}
        1 => return Err(ManifestProblem::BeforeSealing),
        newer if newer > MANIFEST_SCHEMA => return Err(ManifestProblem::Newer(newer)),
        other => return Err(ManifestProblem::Unknown(other)),
    }
    let manifest: ArchiveManifest =
        serde_json::from_slice(bytes).map_err(|e| ManifestProblem::Unreadable(e.to_string()))?;
    let digest_ok =
        manifest.sha256.len() == 64 && manifest.sha256.bytes().all(|byte| byte.is_ascii_hexdigit());
    if !digest_ok
        || !manifest
            .archive
            .ends_with(&super::archive_file_name(&manifest.sha256))
    {
        return Err(ManifestProblem::Inconsistent {
            archive: manifest.archive,
            sha256: manifest.sha256,
        });
    }
    Ok(manifest)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn sample() -> ArchiveManifest {
        let sha256 = "ab".repeat(32);
        ArchiveManifest {
            schema: MANIFEST_SCHEMA,
            cluster: "sha256:cafe".to_string(),
            written_by: "0.4.2".to_string(),
            node: "node-a".to_string(),
            namespace: "default".to_string(),
            app: "db".to_string(),
            volume_path: "/data".to_string(),
            snapshot: "1000".to_string(),
            created_at: SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000),
            snapshot_bytes: 4096,
            volume: VolumeDescription {
                backend: VolumeBackend::BtrfsSubvolume,
                size_bytes: Some(1 << 30),
                owner: Some(VolumeOwner { uid: 999, gid: 999 }),
            },
            format: ArchiveFormat::TarGzipSealedV1,
            keeps: super::super::tree::KEPT.to_vec(),
            drops: super::super::tree::DROPPED.to_vec(),
            archive: format!(
                "default/db/node-a/data/archives/{}",
                crate::grill::archive::archive_file_name(&sha256)
            ),
            sha256,
            archive_bytes: 123,
            authentication: "00".repeat(32),
        }
    }

    #[test]
    fn canonical_bytes_leave_out_the_authentication_and_nothing_else() {
        let manifest = sample();
        let mut other_tag = manifest.clone();
        other_tag.authentication = "ff".repeat(32);
        let canonical = canonical_bytes(&manifest).unwrap();
        assert_eq!(canonical, canonical_bytes(&other_tag).unwrap());
        assert!(!canonical.is_empty());
        let mut other_owner = manifest.clone();
        other_owner.volume.owner = None;
        assert_ne!(canonical, canonical_bytes(&other_owner).unwrap());
    }

    #[test]
    fn a_written_manifest_reads_back() {
        let manifest = sample();
        let bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        assert_eq!(read_manifest(&bytes), Ok(manifest));
    }

    #[test]
    fn a_manifest_says_what_its_archive_drops() {
        let json = serde_json::to_value(sample()).unwrap();
        assert_eq!(
            json["drops"],
            serde_json::json!([
                "extended_attributes",
                "acls",
                "sockets",
                "fifos",
                "device_nodes"
            ])
        );
        assert_eq!(
            json["volume"]["owner"],
            serde_json::json!({"uid": 999, "gid": 999})
        );
        assert_eq!(json["format"], "tar_gzip_sealed_v1");
    }

    /// The manifest 0.4.1 and earlier wrote, verbatim in shape.
    #[test]
    fn a_schema_1_manifest_is_refused_as_written_before_sealing() {
        let old = serde_json::json!({
            "schema": 1, "node": "node-a", "namespace": "default", "app": "db",
            "volume_path": "/data", "snapshot": "1000",
            "created_at": {"secs_since_epoch": 1000, "nanos_since_epoch": 0},
            "snapshot_bytes": 0, "archive": "default/db/node-a/data/archives/sha256-00.tar.gz",
            "sha256": "00", "archive_bytes": 1
        });
        assert_eq!(
            read_manifest(old.to_string().as_bytes()),
            Err(ManifestProblem::BeforeSealing)
        );
    }

    #[test]
    fn a_newer_schema_is_refused_by_number() {
        let mut json = serde_json::to_value(sample()).unwrap();
        json["schema"] = 3.into();
        json["something_new"] = true.into();
        assert_eq!(
            read_manifest(json.to_string().as_bytes()),
            Err(ManifestProblem::Newer(3))
        );
    }

    #[test]
    fn a_manifest_missing_a_field_is_unreadable_and_says_which() {
        let mut json = serde_json::to_value(sample()).unwrap();
        json.as_object_mut().unwrap().remove("cluster");
        let Err(ManifestProblem::Unreadable(why)) = read_manifest(json.to_string().as_bytes())
        else {
            panic!("expected unreadable");
        };
        assert!(why.contains("cluster"), "{why}");
    }

    #[test]
    fn bytes_that_are_not_json_are_unreadable() {
        assert!(matches!(
            read_manifest(b"\x1f\x8b not json"),
            Err(ManifestProblem::Unreadable(_))
        ));
        assert!(matches!(
            read_manifest(b"{}"),
            Err(ManifestProblem::Unreadable(why)) if why.contains("no schema")
        ));
    }

    #[test]
    fn a_manifest_whose_archive_key_does_not_name_its_digest_is_refused() {
        let mut manifest = sample();
        manifest.archive = "default/db/node-a/data/archives/sha256-elsewhere.tar.gz.sealed".into();
        let bytes = serde_json::to_vec(&manifest).unwrap();
        assert!(matches!(
            read_manifest(&bytes),
            Err(ManifestProblem::Inconsistent { .. })
        ));
    }
}
