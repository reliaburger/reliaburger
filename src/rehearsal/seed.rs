//! Filling a rehearsal copy's volumes from archives, on the node that
//! starts it (#632).
//!
//! A scratch copy's volumes are test storage: provisioned fresh in its
//! lease's namespace, owned by the lease's journal, and removed with the
//! lease. Before the copy first starts, its node unpacks one archive into
//! each, through the same reader a restore uses
//! ([`crate::grill::archive::ArchiveStore::restore_into_staging`]), so
//! every check and failure code is the restore's. The journal then marks
//! the volume filled, and a restart of the copy never fills it again.
//!
//! The production app's volume is never read or written: the archive comes
//! from the object store, and the copy's volumes live under the lease's
//! namespace.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::app::RestoreFrom;
use crate::grill::archive::{ArchiveSeal, ArchiveStore, ArchiveVolume};

/// What a node's deploy failure says when a copy's archive won't restore:
/// `rehearsal restore failed (CODE): REASON`. `relish snapshot rehearse`
/// reads the code back out of the instance's reason.
pub const FAILURE_PREFIX: &str = "rehearsal restore failed (";

/// Why a scratch copy's volumes couldn't be filled.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("rehearsal restore failed ({code}): {reason}")]
pub struct SeedFailure {
    /// The reader's code ([`crate::grill::archive::ArchiveError::code`]),
    /// `no_master_key`, or `io`.
    pub code: String,
    /// What went wrong.
    pub reason: String,
    /// Whether another try may succeed: the store or the disk failed.
    pub retry: bool,
}

impl SeedFailure {
    fn io(reason: impl Into<String>) -> Self {
        Self {
            code: "io".to_string(),
            reason: reason.into(),
            retry: true,
        }
    }

    fn archive(error: &crate::grill::archive::ArchiveError) -> Self {
        Self {
            code: error.code().to_string(),
            reason: error.to_string(),
            retry: crate::moves::restore::worth_retrying(error),
        }
    }
}

/// Read a seed failure's code back out of a deploy failure's reason: the
/// code, and whether it's worth waiting for another try.
pub fn failure_code(reason: &str) -> Option<(String, bool)> {
    let start = reason.find(FAILURE_PREFIX)? + FAILURE_PREFIX.len();
    let rest = &reason[start..];
    let code = &rest[..rest.find(')')?];
    if code.is_empty() || !code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
        return None;
    }
    let retry = matches!(code, "io" | "object_store" | "destination_exists");
    Some((code.to_string(), retry))
}

/// Fill every provisioned, unfilled test volume of `namespace/app` under
/// `volumes_dir` from its archive in `restore_from`, with `seal` (this
/// node's archive key; `None` fails as `no_master_key`). A volume left
/// half-filled by a crash is emptied and filled again. Returns how many
/// volumes it filled.
pub async fn fill_volumes(
    volumes_dir: PathBuf,
    seal: Option<Arc<ArchiveSeal>>,
    namespace: &str,
    app: &str,
    restore_from: &RestoreFrom,
) -> Result<usize, SeedFailure> {
    let unseeded = {
        let manager = crate::grill::volume::VolumeManager::new(volumes_dir.clone());
        let (namespace, app) = (namespace.to_string(), app.to_string());
        tokio::task::spawn_blocking(move || manager.unseeded_test_volumes(&namespace, &app))
            .await
            .map_err(|error| SeedFailure::io(error.to_string()))?
            .map_err(|error| SeedFailure::io(error.to_string()))?
    };
    if unseeded.is_empty() {
        return Ok(0);
    }
    let Some(seal) = seal else {
        return Err(SeedFailure {
            code: crate::moves::restore::NO_MASTER_KEY.to_string(),
            reason: "this node has no master key, so it can't open sealed archives".to_string(),
            retry: false,
        });
    };
    // The same rules a restore's source keeps (#3265's review), checked
    // again here: the council checked them, but this is what opens it.
    if let Err(reason) = super::check_restore_from(restore_from) {
        return Err(SeedFailure {
            code: crate::moves::restore::INVALID_SOURCE.to_string(),
            reason,
            retry: false,
        });
    }
    let store =
        ArchiveStore::from_url(&restore_from.from).map_err(|error| SeedFailure::archive(&error))?;
    let mut filled = 0;
    for (mount, path) in unseeded {
        let volume = mount.display().to_string();
        let Some(archive) = restore_from
            .archives
            .iter()
            .find(|archive| archive.volume == volume)
        else {
            return Err(SeedFailure {
                code: "other_volume".to_string(),
                reason: format!("no archive was chosen for volume {volume}"),
                retry: false,
            });
        };
        empty(&path).await?;
        let room = room_for(&volumes_dir, &path).await?;
        let expect = ArchiveVolume {
            namespace: restore_from.namespace.clone(),
            app: restore_from.app.clone(),
            volume_path: volume.clone(),
        };
        store
            .restore_into_staging(
                &archive.manifest,
                &seal,
                &path,
                &expect,
                room,
                crate::grill::archive::RestoreCounts::default(),
            )
            .await
            .map_err(|error| SeedFailure::archive(&error))?;
        let manager = crate::grill::volume::VolumeManager::new(volumes_dir.clone());
        let (namespace, app) = (namespace.to_string(), app.to_string());
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            // Everything unpacked is on disk before the journal vouches
            // for it.
            crate::cluster::move_guard::sync_tree(&path)?;
            manager
                .mark_test_volume_seeded(&namespace, &app, &mount)
                .map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| SeedFailure::io(error.to_string()))?
        .map_err(SeedFailure::io)?;
        filled += 1;
    }
    Ok(filled)
}

/// The room a copy's volume at `path` has, as a restore's staging does
/// (#3265's review): the volumes filesystem's free space for the download
/// and, unless the volume is a loop image allocated in full, the files; and
/// the volume's own size. The reader refuses an archive that won't fit
/// (`volume_too_small`, `no_space`) before it downloads anything.
async fn room_for(
    volumes_dir: &Path,
    path: &Path,
) -> Result<crate::grill::archive::Room, SeedFailure> {
    let (volumes_dir, path) = (volumes_dir.to_path_buf(), path.to_path_buf());
    tokio::task::spawn_blocking(move || {
        let recorded = crate::grill::volume::recorded_volume(&path)
            .map_err(|error| SeedFailure::io(error.to_string()))?;
        let (backend, volume_size, _owner) =
            recorded.unwrap_or((crate::grill::btrfs::VolumeBackend::Plain, None, None));
        Ok(crate::grill::archive::Room {
            free_bytes: crate::cluster::move_guard::free_bytes(&volumes_dir)
                .map_err(SeedFailure::io)?,
            volume_size,
            unpacks_here: backend != crate::grill::btrfs::VolumeBackend::LoopMount,
        })
    })
    .await
    .map_err(|error| SeedFailure::io(error.to_string()))?
}

/// Empty `path`, keeping it: it's a subvolume, a mount point or a plain
/// directory the lease's journal owns.
async fn empty(path: &Path) -> Result<(), SeedFailure> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || crate::cluster::move_guard::clear_staging_contents(&path))
        .await
        .map_err(|error| SeedFailure::io(error.to_string()))?
        .map_err(|error| SeedFailure::io(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::app::RestoreFromArchive;

    const NAMESPACE: &str = "rbtest-0123456789abcdef";

    fn seal() -> Arc<ArchiveSeal> {
        Arc::new(ArchiveSeal::new([7; 32], "sha256:rehearsal-test".into()))
    }

    /// Export one archive of `default/db`'s `/data` holding `files` into
    /// the `file://` store at `store`, sealed with `seal`; its manifest key.
    pub(crate) async fn exported(
        store: &Path,
        seal: Arc<ArchiveSeal>,
        files: &[(&str, &[u8])],
    ) -> String {
        let source = tempfile::tempdir().unwrap();
        let meta = crate::grill::snapshot::SnapshotMeta {
            schema: crate::grill::snapshot::SNAPSHOT_META_SCHEMA,
            namespace: "default".into(),
            app: "db".into(),
            volume_path: "/data".into(),
            name: "1000".into(),
            created_at: std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000),
            size_bytes: 0,
            exports: Vec::new(),
        };
        let snapshots = crate::grill::snapshot::SnapshotManager::new(source.path());
        let dir = snapshots.snapshot_path(&meta);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, bytes) in files {
            std::fs::write(dir.join(name), bytes).unwrap();
        }
        snapshots.write_meta(&dir, &meta).unwrap();
        let uploader = crate::bun::snapshot_worker::SnapshotUploader::from_url(
            &format!("file://{}", store.display()),
            "n1",
            std::time::Duration::from_secs(60),
            seal,
        )
        .unwrap();
        let report = crate::bun::snapshot_worker::snapshot_tick(
            source.path(),
            7,
            Some(&uploader),
            std::time::SystemTime::UNIX_EPOCH,
            &crate::bun::snapshot_scope::SnapshotScope::Everything,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await;
        assert_eq!(report.uploaded, 1, "{:?}", report.errors);
        snapshots.list("default", "db").unwrap()[0].exports[0]
            .manifest
            .clone()
    }

    fn copy_spec(store: &Path, manifest: &str) -> crate::config::app::AppSpec {
        let config = crate::config::Config::parse(&format!(
            "[app.db]\nimage = \"pg\"\nnamespace = \"{NAMESPACE}\"\n[[app.db.volumes]]\npath = \"/data\"\n"
        ))
        .unwrap();
        let mut spec = config.app.into_values().next().unwrap();
        spec.restore_from = Some(RestoreFrom {
            from: format!("file://{}", store.display()),
            namespace: "default".into(),
            app: "db".into(),
            archives: vec![RestoreFromArchive {
                volume: "/data".into(),
                manifest: manifest.into(),
            }],
        });
        spec
    }

    fn provision(volumes: &Path, spec: &crate::config::app::AppSpec) -> PathBuf {
        crate::grill::volume::VolumeManager::new(volumes)
            .prepare_test_storage(NAMESPACE, "db", spec)
            .unwrap();
        volumes
            .canonicalize()
            .unwrap()
            .join(NAMESPACE)
            .join("db/data")
    }

    /// #632: a copy's fresh test volume is filled from the archive once;
    /// a second deploy (a restart) finds it filled and leaves its data,
    /// and what the copy wrote since, alone.
    #[tokio::test]
    async fn a_copys_volume_is_filled_from_its_archive_once() {
        let store = tempfile::tempdir().unwrap();
        let volumes = tempfile::tempdir().unwrap();
        let manifest = exported(store.path(), seal(), &[("rows", b"from the archive\n")]).await;
        let spec = copy_spec(store.path(), &manifest);
        let data = provision(volumes.path(), &spec);
        let restore_from = spec.restore_from.clone().unwrap();
        let filled = fill_volumes(
            volumes.path().to_path_buf(),
            Some(seal()),
            NAMESPACE,
            "db",
            &restore_from,
        )
        .await
        .unwrap();
        assert_eq!(filled, 1);
        assert_eq!(
            std::fs::read(data.join("rows")).unwrap(),
            b"from the archive\n"
        );
        std::fs::write(data.join("written-by-the-copy"), b"x").unwrap();
        provision(volumes.path(), &spec);
        let again = fill_volumes(
            volumes.path().to_path_buf(),
            Some(seal()),
            NAMESPACE,
            "db",
            &restore_from,
        )
        .await
        .unwrap();
        assert_eq!(again, 0);
        assert!(data.join("written-by-the-copy").exists());
    }

    /// #632: a node that crashed while unpacking left a partial volume and
    /// an unmarked journal; the next deploy empties it and fills it again.
    #[tokio::test]
    async fn a_half_filled_volume_is_emptied_and_filled_again() {
        let store = tempfile::tempdir().unwrap();
        let volumes = tempfile::tempdir().unwrap();
        let manifest = exported(store.path(), seal(), &[("rows", b"whole\n")]).await;
        let spec = copy_spec(store.path(), &manifest);
        let data = provision(volumes.path(), &spec);
        std::fs::write(data.join("partial"), b"torn").unwrap();
        fill_volumes(
            volumes.path().to_path_buf(),
            Some(seal()),
            NAMESPACE,
            "db",
            spec.restore_from.as_ref().unwrap(),
        )
        .await
        .unwrap();
        assert!(!data.join("partial").exists());
        assert_eq!(std::fs::read(data.join("rows")).unwrap(), b"whole\n");
    }

    /// #632's failure cases: wrong key, a corrupted archive, a truncated
    /// one, a missing manifest, and no master key each fail with their own
    /// code, the volume left empty and unfilled.
    #[tokio::test]
    async fn an_archive_that_wont_restore_fails_by_the_readers_code() {
        let store = tempfile::tempdir().unwrap();
        let manifest = exported(store.path(), seal(), &[("rows", b"data\n")]).await;
        let archive_file = || {
            walk(store.path())
                .into_iter()
                .find(|path| path.to_string_lossy().ends_with(".sealed"))
                .unwrap()
        };
        let attempt = async |manifest: &str, seal: Option<Arc<ArchiveSeal>>| {
            let volumes = tempfile::tempdir().unwrap();
            let spec = copy_spec(store.path(), manifest);
            let data = provision(volumes.path(), &spec);
            let failure = fill_volumes(
                volumes.path().to_path_buf(),
                seal,
                NAMESPACE,
                "db",
                spec.restore_from.as_ref().unwrap(),
            )
            .await
            .unwrap_err();
            assert_eq!(std::fs::read_dir(&data).unwrap().count(), 0);
            assert_eq!(
                crate::grill::volume::VolumeManager::new(volumes.path())
                    .unseeded_test_volumes(NAMESPACE, "db")
                    .unwrap()
                    .len(),
                1
            );
            failure.code
        };
        let other_key = Arc::new(ArchiveSeal::new([8; 32], "sha256:rehearsal-test".into()));
        assert_eq!(attempt(&manifest, Some(other_key)).await, "wrong_key");
        assert_eq!(attempt(&manifest, None).await, "no_master_key");
        assert_eq!(
            attempt("default/db/n1/data/manifests/nope.json", Some(seal())).await,
            "manifest_missing"
        );
        let path = archive_file();
        let mut bytes = std::fs::read(&path).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(attempt(&manifest, Some(seal())).await, "corrupted");
        bytes.truncate(middle);
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(attempt(&manifest, Some(seal())).await, "truncated");
    }

    /// #632's done-when: a rehearsal never touches the production volume.
    /// The copy's volume lives under its lease's namespace; filling it
    /// leaves the production app's volume, its files and its snapshots
    /// exactly as they were.
    #[tokio::test]
    async fn filling_a_copy_leaves_the_production_volume_and_its_snapshots_alone() {
        let store = tempfile::tempdir().unwrap();
        let volumes = tempfile::tempdir().unwrap();
        let manifest = exported(store.path(), seal(), &[("rows", b"from the archive\n")]).await;
        let manager = crate::grill::volume::VolumeManager::new(volumes.path());
        let live = manager
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        std::fs::write(live.join("rows"), b"live data, newer than the archive\n").unwrap();
        let snapshots = crate::grill::snapshot::SnapshotManager::new(volumes.path());
        let before = (
            std::fs::read(live.join("rows")).unwrap(),
            walk(&live),
            snapshots.list("default", "db").unwrap().len(),
        );
        let spec = copy_spec(store.path(), &manifest);
        let data = provision(volumes.path(), &spec);
        fill_volumes(
            volumes.path().to_path_buf(),
            Some(seal()),
            NAMESPACE,
            "db",
            spec.restore_from.as_ref().unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(data.join("rows")).unwrap(),
            b"from the archive\n"
        );
        let after = (
            std::fs::read(live.join("rows")).unwrap(),
            walk(&live),
            snapshots.list("default", "db").unwrap().len(),
        );
        assert_eq!(before, after);
        manager.retire_test_storage(NAMESPACE, "db").unwrap();
        assert!(!data.exists(), "the lease's retirement removes the copy");
        assert_eq!(
            std::fs::read(live.join("rows")).unwrap(),
            b"live data, newer than the archive\n"
        );
    }

    /// As root on Linux with Btrfs tools (#632): a copy's test volume is
    /// filled from an archive whether the lease's storage made it a Btrfs
    /// subvolume with its quota, a loop-mounted ext4 image of its size or
    /// a plain directory, and retiring the lease removes each.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
    async fn btrfs_a_copy_is_filled_on_btrfs_loop_and_plain_test_volumes() {
        use crate::grill::btrfs::VolumeBackend;
        assert!(nix::unistd::geteuid().is_root(), "needs root");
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
        let store = tempfile::tempdir().unwrap();
        let manifest = exported(store.path(), seal(), &[("rows", b"from the archive")]).await;
        let scratch = tempfile::tempdir().unwrap();
        let image = scratch.path().join("btrfs.img");
        let btrfs = scratch.path().join("btrfs");
        std::fs::create_dir_all(&btrfs).unwrap();
        run("truncate", &["-s", "1G", image.to_str().unwrap()]);
        run("mkfs.btrfs", &["-q", image.to_str().unwrap()]);
        run(
            "mount",
            &[
                "-o",
                "loop",
                image.to_str().unwrap(),
                btrfs.to_str().unwrap(),
            ],
        );
        let other = tempfile::tempdir().unwrap();
        let plain = tempfile::tempdir().unwrap();
        let mut outcome = Vec::new();
        for (volumes, size, expected) in [
            (btrfs.clone(), Some("64Mi"), VolumeBackend::BtrfsSubvolume),
            (
                other.path().to_path_buf(),
                Some("16Mi"),
                VolumeBackend::LoopMount,
            ),
            (plain.path().to_path_buf(), None, VolumeBackend::Plain),
        ] {
            let mut spec = copy_spec(store.path(), &manifest);
            spec.volumes[0].size = size.map(str::to_string);
            let checked = async {
                let manager = crate::grill::volume::VolumeManager::new(volumes.clone());
                manager
                    .prepare_test_storage(NAMESPACE, "db", &spec)
                    .map_err(|e| e.to_string())?;
                let data = volumes
                    .canonicalize()
                    .unwrap()
                    .join(NAMESPACE)
                    .join("db/data");
                let backend = manager.backend_of(&data);
                fill_volumes(
                    volumes.clone(),
                    Some(seal()),
                    NAMESPACE,
                    "db",
                    spec.restore_from.as_ref().unwrap(),
                )
                .await
                .map_err(|e| e.to_string())?;
                let bytes = std::fs::read(data.join("rows")).map_err(|e| e.to_string())?;
                manager
                    .retire_test_storage(NAMESPACE, "db")
                    .map_err(|e| e.to_string())?;
                Ok::<_, String>((backend, bytes, data.exists()))
            }
            .await;
            outcome.push((expected, checked));
        }
        let _ = std::process::Command::new("umount").arg(&btrfs).status();
        for (expected, checked) in outcome {
            let (backend, bytes, still_there) =
                checked.unwrap_or_else(|e| panic!("{expected:?}: {e}"));
            assert_eq!(backend, Some(expected));
            assert_eq!(bytes, b"from the archive", "{expected:?}");
            assert!(!still_there, "{expected:?}: retirement left the volume");
        }
    }

    /// #3265's review: a copy opens only a store a restore could, so a
    /// URL with credentials in it, or another scheme, fails before
    /// anything is opened, as `invalid_source`.
    #[tokio::test]
    async fn a_copy_refuses_a_store_a_restore_would_refuse() {
        let store = tempfile::tempdir().unwrap();
        let volumes = tempfile::tempdir().unwrap();
        let mut spec = copy_spec(store.path(), "default/db/n1/data/manifests/1.json");
        provision(volumes.path(), &spec);
        for from in [
            "https://bucket.example/volumes",
            "s3://key:secret@bucket/volumes",
            "s3://bucket/volumes?X-Amz-Signature=abc",
        ] {
            spec.restore_from.as_mut().unwrap().from = from.to_string();
            let failure = fill_volumes(
                volumes.path().to_path_buf(),
                Some(seal()),
                NAMESPACE,
                "db",
                spec.restore_from.as_ref().unwrap(),
            )
            .await
            .unwrap_err();
            assert_eq!(failure.code, "invalid_source", "{from}: {failure}");
        }
    }

    fn walk(root: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut dirs = vec![root.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                if entry.file_type().unwrap().is_dir() {
                    dirs.push(entry.path());
                } else {
                    found.push(entry.path());
                }
            }
        }
        found
    }

    /// The code a deploy failure carries comes back out of its reason,
    /// with whether it's worth waiting for another try.
    #[test]
    fn a_seed_failures_code_reads_back_out_of_the_deploy_reason() {
        let failure = SeedFailure {
            code: "wrong_key".into(),
            reason: "sealed under another key".into(),
            retry: false,
        };
        let reason = format!("deploy of db failed: {failure}");
        assert_eq!(failure_code(&reason), Some(("wrong_key".into(), false)));
        assert_eq!(
            failure_code("rehearsal restore failed (object_store): timed out"),
            Some(("object_store".into(), true))
        );
        assert_eq!(failure_code("image pull failed"), None);
    }
}
