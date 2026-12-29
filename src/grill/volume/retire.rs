//! Removing one managed volume on purpose, and listing the volumes a node
//! holds (#2121).
//!
//! Stopping or deleting an app keeps its managed volumes, so the only way a
//! volume goes is this one. A removal names exactly one volume, by namespace,
//! app and container mount path, spelled the way the listing prints it.
//! Nothing is expanded: there are no patterns and no "everything unused".
//! The path is resolved below the volumes directory one component at a time,
//! the volume must carry Bun's provisioning record, and nothing beside it is
//! touched: not another volume, not a directory without a record, not a
//! snapshot, and never a host path, which lives outside the volumes directory
//! altogether.
//!
//! Whether an app still uses the volume is the caller's question. The agent
//! answers it from the cluster's desired state and from the instances on its
//! own node before it calls [`VolumeManager::retire_managed_volume`], so the
//! same call can later clear the copy a cold move leaves on its source node
//! (#657), under that move's own retention rule.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{PathWalk, VolumeError, VolumeManager};
use crate::grill::btrfs::VolumeBackend;

/// One managed volume on this node, as its provisioning record describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedVolumeRecord {
    /// The app's namespace.
    pub namespace: String,
    /// The app the volume was made for.
    pub app: String,
    /// The container mount path, such as `/data`: the volume's name.
    pub path: String,
    /// How the volume is stored.
    pub backend: VolumeBackend,
    /// The `size` it was created with; `None` when unsized.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_limit_bytes: Option<u64>,
    /// Bytes it holds on the node's disk: a loop volume's image, or the
    /// files in a directory or subvolume.
    pub disk_bytes: u64,
    /// A removal started and didn't finish.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retiring: bool,
    /// A cold move or a failover handed the volume to this node and its
    /// copy isn't live yet (#3320): the move, as `relish move status`
    /// names it. Nothing is on disk, and the app doesn't start here until
    /// the copy is switched in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owed_copy: Option<String>,
    /// What set it aside, when it's a tombstone a move or a failover left
    /// on this node and the node's ledger holds it (#3353): a failover's is
    /// kept until an operator removes it. The listing route fills it in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tombstone: Option<crate::moves::tombstones::TombstoneOrigin>,
}

/// What a removal took away.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetiredVolume {
    /// How the volume was stored.
    pub backend: VolumeBackend,
    /// Bytes it held on the node's disk just before removal.
    pub freed_bytes: u64,
}

impl VolumeManager {
    /// Every managed volume this node holds, sorted by namespace, app and
    /// mount path. Test storage, which its lease retires, is left out, and so
    /// is a volume whose record can't be read.
    pub fn inventory(&self) -> Vec<ManagedVolumeRecord> {
        let mut records = Vec::new();
        for (namespace, app) in self.provisioned_apps() {
            for path in self.provisioned_volumes(&namespace, &app) {
                let Ok(relative) = super::managed_relative_path(&namespace, &app, Path::new(&path))
                else {
                    continue;
                };
                let host_path = self.volumes_dir.join(relative);
                let Ok(Some(sidecar)) = super::read_sidecar(&host_path) else {
                    continue;
                };
                records.push(ManagedVolumeRecord {
                    disk_bytes: disk_bytes(&host_path, sidecar.backend),
                    size_limit_bytes: super::recorded_size(&host_path, &sidecar),
                    backend: sidecar.backend,
                    retiring: sidecar.retiring,
                    owed_copy: None,
                    tombstone: None,
                    namespace: namespace.clone(),
                    app: app.clone(),
                    path,
                });
            }
        }
        // A volume a move still owes this node has only its record here
        // (#3320), so `relish volumes` shows why its app doesn't start.
        for (namespace, app, path, by) in self.owed_volumes() {
            records.push(ManagedVolumeRecord {
                namespace,
                app,
                path,
                backend: VolumeBackend::Plain,
                size_limit_bytes: None,
                disk_bytes: 0,
                retiring: false,
                owed_copy: Some(by),
                tombstone: None,
            });
        }
        records.sort_by(|left, right| {
            (&left.namespace, &left.app, &left.path).cmp(&(
                &right.namespace,
                &right.app,
                &right.path,
            ))
        });
        records
    }

    /// Remove the one managed volume `mount_path` of `namespace/app`: its
    /// data, its loop image if it has one, and its provisioning record.
    ///
    /// The caller must already know that no app uses it and must hold the
    /// app's volumes against deploys and snapshot operations meanwhile. This
    /// refuses anything Bun didn't provision, anything a restore is part-way
    /// through, and a volume with something mounted inside it. It marks the
    /// record first, so a crash part-way leaves a volume nothing mounts, and
    /// running the removal again finishes it.
    pub fn retire_managed_volume(
        &self,
        namespace: &str,
        app: &str,
        mount_path: &str,
    ) -> Result<RetiredVolume, VolumeError> {
        let host_path = self.owned_volume_path(namespace, app, mount_path)?;
        let not_owned = |reason: &str| VolumeError::NotOwned {
            path: mount_path.to_string(),
            reason: reason.to_string(),
        };
        let Some(mut sidecar) = super::read_sidecar(&host_path)? else {
            // A volume a move or a failover owes this node a copy of, with
            // the copy not here (#3320): removing it accepts that the data
            // isn't coming, and the app starts on an empty volume next time.
            // A copy staged with its receipt and never switched in is set
            // aside as a listed volume, as a leftover is: nothing is deleted
            // (review of #3322).
            let staged = super::move_import_pending(&host_path);
            if !host_path.exists() && (staged || super::owed_copy_path(&host_path).exists()) {
                if staged {
                    super::set_aside_move_leftovers(&host_path)?;
                }
                super::settle_moved_copy(&host_path)?;
                return Ok(RetiredVolume {
                    backend: VolumeBackend::Plain,
                    freed_bytes: 0,
                });
            }
            return Err(not_owned(
                "Bun keeps no provisioning record for it, so it didn't make it",
            ));
        };
        if restore_in_progress(&host_path)? {
            return Err(VolumeError::RestorePending(host_path.display().to_string()));
        }
        match std::fs::symlink_metadata(&host_path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(not_owned("it is a symlink"));
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(not_owned("it is not a directory"));
            }
            Ok(_) => {}
            // Only an interrupted removal leaves a record with no volume.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && sidecar.retiring => {}
            Err(error) => return Err(error.into()),
        }
        refuse_foreign_mounts(&host_path, sidecar.backend, mount_path)?;

        let freed_bytes = disk_bytes(&host_path, sidecar.backend);
        if !sidecar.retiring {
            sidecar.retiring = true;
            super::write_sidecar(&host_path, &sidecar)?;
        }
        remove_storage(&host_path, sidecar.backend)?;
        remove_file_if_present(&super::sibling_artifact_path(
            &host_path,
            ".volume.json.tmp",
        ))?;
        remove_file_if_present(&VolumeManager::sidecar_path(&host_path))?;
        remove_file_if_present(&super::owed_copy_path(&host_path))?;
        if let Some(parent) = host_path.parent() {
            std::fs::File::open(parent)?.sync_all()?;
            self.prune_empty_parents(parent)?;
        }
        Ok(RetiredVolume {
            backend: sidecar.backend,
            freed_bytes,
        })
    }

    /// Where `namespace/app`'s volume `mount_path` lives, refusing any name
    /// that isn't one exact volume path below the volumes directory.
    fn owned_volume_path(
        &self,
        namespace: &str,
        app: &str,
        mount_path: &str,
    ) -> Result<PathBuf, VolumeError> {
        if crate::testkit::lease::valid_test_namespace(namespace) {
            return Err(VolumeError::NotOwned {
                path: mount_path.to_string(),
                reason: "test storage belongs to its test lease, which removes it".to_string(),
            });
        }
        exact_mount_path(mount_path)?;
        let relative = super::managed_relative_path(namespace, app, Path::new(mount_path))?;
        let (Some(parent), Some(leaf)) = (relative.parent(), relative.file_name()) else {
            return Err(VolumeError::PathTraversal(mount_path.to_string()));
        };
        let parent = super::resolve_volume_path(&self.volumes_dir, parent, PathWalk::Check)
            .map_err(|error| match error {
                // A directory the walk can't find holds no volume either.
                VolumeError::CreateFailed { reason, .. } => VolumeError::NotOwned {
                    path: mount_path.to_string(),
                    reason: reason.replace("volume path ", "a directory on its path "),
                },
                other => other,
            })?;
        // The walk checks every directory above the parent. The parent
        // itself must not be a volume either: whatever lies inside one, a
        // record included, is its container's to write.
        if relative.components().count() > 3 && super::is_volume_or_restore_copy(&parent)? {
            return Err(VolumeError::NotOwned {
                path: mount_path.to_string(),
                reason: "it lies inside another managed volume".to_string(),
            });
        }
        Ok(parent.join(leaf))
    }

    /// Remove the directories a removal left empty, from `directory` up to,
    /// but not including, the volumes directory.
    fn prune_empty_parents(&self, directory: &Path) -> Result<(), VolumeError> {
        let mut current = Some(directory);
        while let Some(path) = current {
            if path == self.volumes_dir || !path.starts_with(&self.volumes_dir) {
                break;
            }
            match std::fs::remove_dir(path) {
                Ok(()) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::DirectoryNotEmpty | std::io::ErrorKind::NotFound
                    ) =>
                {
                    break;
                }
                Err(error) => return Err(error.into()),
            }
            current = path.parent();
            if let Some(parent) = current {
                std::fs::File::open(parent)?.sync_all()?;
            }
        }
        Ok(())
    }
}

/// Refuse a mount path that isn't spelled exactly as the listing prints it:
/// absolute, with plain names between single slashes. `/data/`, `//data`
/// and `/./data` all mean `/data` to a path parser, but a removal has to
/// name its volume, not something that normalises to it.
fn exact_mount_path(mount_path: &str) -> Result<(), VolumeError> {
    let refuse = || VolumeError::PathTraversal(mount_path.to_string());
    let relative = mount_path.strip_prefix('/').ok_or_else(refuse)?;
    if relative.is_empty() {
        return Err(refuse());
    }
    for segment in relative.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." || segment.contains('\0') {
            return Err(refuse());
        }
    }
    Ok(())
}

/// Whether a snapshot restore of the volume is part-way: its journal or one
/// of its copies is still there.
fn restore_in_progress(host_path: &Path) -> Result<bool, VolumeError> {
    for path in [
        crate::grill::snapshot::restore_journal_path(host_path),
        super::sibling_artifact_path(host_path, ".restore-staged"),
        super::sibling_artifact_path(host_path, ".restore-old"),
    ] {
        match std::fs::symlink_metadata(&path) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(false)
}

/// Refuse a volume with something mounted at or inside it, other than a
/// loop volume's own image at its mount path. Deleting the files of a
/// directory would also delete those of whatever is mounted inside it.
fn refuse_foreign_mounts(
    host_path: &Path,
    backend: VolumeBackend,
    mount_path: &str,
) -> Result<(), VolumeError> {
    let Ok(canonical) = host_path.canonicalize() else {
        // Nothing left to mount anything on.
        return Ok(());
    };
    for mount in super::owned::mounts()? {
        let own_image = backend == VolumeBackend::LoopMount && mount.path == canonical;
        if mount.path.starts_with(&canonical) && !own_image {
            return Err(VolumeError::NotOwned {
                path: mount_path.to_string(),
                reason: format!(
                    "{} is mounted inside it; unmount it first",
                    mount.path.display()
                ),
            });
        }
    }
    Ok(())
}

/// Delete the volume's storage the way its backend needs.
fn remove_storage(host_path: &Path, backend: VolumeBackend) -> Result<(), VolumeError> {
    let failed = |error: VolumeError| match error {
        VolumeError::Ownership(reason) => VolumeError::RemoveFailed {
            path: host_path.display().to_string(),
            reason,
        },
        other => other,
    };
    match backend {
        VolumeBackend::LoopMount => {
            if mounted_at(host_path)? {
                super::owned::run("umount", &[host_path.as_os_str()]).map_err(failed)?;
                if mounted_at(host_path)? {
                    return Err(VolumeError::RemoveFailed {
                        path: host_path.display().to_string(),
                        reason: "the loop image is still mounted after umount".to_string(),
                    });
                }
            }
            remove_file_if_present(&super::loop_image_path(host_path))?;
            remove_directory_if_present(host_path)
        }
        VolumeBackend::BtrfsSubvolume => {
            if std::fs::symlink_metadata(host_path).is_ok() {
                super::owned::run(
                    "btrfs",
                    &[
                        "subvolume".as_ref(),
                        "delete".as_ref(),
                        host_path.as_os_str(),
                    ],
                )
                .map_err(failed)?;
            }
            Ok(())
        }
        VolumeBackend::Plain => remove_directory_if_present(host_path),
    }
}

/// Whether a filesystem is mounted exactly at `path`.
fn mounted_at(path: &Path) -> Result<bool, VolumeError> {
    let Ok(canonical) = path.canonicalize() else {
        return Ok(false);
    };
    Ok(super::owned::mounts()?
        .iter()
        .any(|mount| mount.path == canonical))
}

fn remove_file_if_present(path: &Path) -> Result<(), VolumeError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// `remove_dir_all` deletes a symlink it finds inside the tree, never what
/// the link points at.
fn remove_directory_if_present(path: &Path) -> Result<(), VolumeError> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Bytes a volume holds on disk. A loop volume's image is what it holds,
/// mounted or not. Otherwise the blocks of every file under it, found
/// without following a symlink. Anything unreadable counts as nothing:
/// this is a report, not an accounting.
fn disk_bytes(host_path: &Path, backend: VolumeBackend) -> u64 {
    use std::os::unix::fs::MetadataExt;

    if backend == VolumeBackend::LoopMount {
        return std::fs::symlink_metadata(super::loop_image_path(host_path))
            .map(|metadata| metadata.blocks().saturating_mul(512))
            .unwrap_or(0);
    }
    let mut total = 0u64;
    let mut pending = vec![host_path.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            // `DirEntry::metadata` doesn't follow a symlink.
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            total = total.saturating_add(metadata.blocks().saturating_mul(512));
            if metadata.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A volumes directory with `prod/web`'s `/data` volume holding a file,
    /// and data around it that is not that volume.
    struct Fixture {
        _scratch: tempfile::TempDir,
        root: PathBuf,
        manager: VolumeManager,
    }

    fn fixture() -> Fixture {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("volumes");
        let manager = VolumeManager::new(&root);
        let data = manager
            .create_managed_volume("prod", "web", Path::new("/data"), None)
            .unwrap();
        std::fs::write(data.join("rows.db"), b"the app's data").unwrap();
        Fixture {
            _scratch: scratch,
            root,
            manager,
        }
    }

    /// Every path below `root`, with each file's contents.
    fn tree(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
        let mut out = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(directory) = pending.pop() {
            for entry in std::fs::read_dir(&directory).unwrap().flatten() {
                let kind = entry.file_type().unwrap();
                let path = entry.path();
                if kind.is_dir() {
                    pending.push(path.clone());
                    out.push((path, None));
                } else if kind.is_symlink() {
                    out.push((path, None));
                } else {
                    let contents = std::fs::read(&path).unwrap();
                    out.push((path, Some(contents)));
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn removing_an_orphaned_owned_volume_deletes_its_data_and_record() {
        let fixture = fixture();
        let data = fixture.root.join("prod/web/data");

        let retired = fixture
            .manager
            .retire_managed_volume("prod", "web", "/data")
            .unwrap();

        assert_eq!(retired.backend, VolumeBackend::Plain);
        assert!(retired.freed_bytes > 0, "{retired:?}");
        assert!(!data.exists());
        assert!(!fixture.root.join("prod/web/data.volume.json").exists());
        assert!(fixture.manager.inventory().is_empty());
        // The app's and namespace's directories held only this volume.
        assert!(!fixture.root.join("prod").exists());
        assert!(fixture.root.exists());
    }

    /// F10's completion test: owned-volume removal requires explicit
    /// selection and preserves unrelated data.
    #[test]
    fn owned_volume_removal_requires_explicit_selection_and_preserves_unrelated_data() {
        let fixture = fixture();
        let manager = &fixture.manager;
        let root = &fixture.root;
        // Other volumes: the app's second one, one whose name starts the
        // same, the same mount path in another app and in another namespace.
        for (namespace, app, path) in [
            ("prod", "web", "/data2"),
            ("prod", "web", "/data.old"),
            ("prod", "api", "/data"),
            ("staging", "web", "/data"),
        ] {
            let volume = manager
                .create_managed_volume(namespace, app, Path::new(path), None)
                .unwrap();
            std::fs::write(volume.join("keep"), path.as_bytes()).unwrap();
        }
        // Things that are not volumes: a directory and a file beside the
        // volume with no record, a snapshot, and inline configuration.
        std::fs::create_dir_all(root.join("prod/web/data-backup")).unwrap();
        std::fs::write(root.join("prod/web/data-backup/keep"), b"backup").unwrap();
        std::fs::write(root.join("prod/web/data.notes"), b"notes").unwrap();
        std::fs::create_dir_all(root.join(".snapshots/prod/web/data/1")).unwrap();
        std::fs::write(root.join(".snapshots/prod/web/data/1/keep"), b"snap").unwrap();
        std::fs::create_dir_all(root.join(".config/prod/web/0")).unwrap();
        std::fs::write(root.join(".config/prod/web/0/keep"), b"conf").unwrap();

        // No pattern, prefix or "everything" selects anything.
        for selection in ["/*", "/data*", "/dat", "*", "/"] {
            let error = manager
                .retire_managed_volume("prod", "web", selection)
                .unwrap_err();
            assert!(
                matches!(
                    error,
                    VolumeError::NotOwned { .. } | VolumeError::PathTraversal(_)
                ),
                "{selection}: {error}"
            );
        }
        for (namespace, app) in [("*", "web"), ("prod", "*"), ("", "web"), ("prod", "")] {
            assert!(
                manager
                    .retire_managed_volume(namespace, app, "/data")
                    .is_err(),
                "{namespace}/{app}"
            );
        }

        let data = root.join("prod/web/data");
        let mut expected: Vec<_> = tree(root)
            .into_iter()
            .filter(|(path, _)| {
                !path.starts_with(&data) && *path != root.join("prod/web/data.volume.json")
            })
            .collect();
        expected.sort();

        manager
            .retire_managed_volume("prod", "web", "/data")
            .unwrap();

        assert_eq!(tree(root), expected, "only /data and its record went");
        let left: Vec<_> = manager
            .inventory()
            .into_iter()
            .map(|record| format!("{}/{}{}", record.namespace, record.app, record.path))
            .collect();
        assert_eq!(
            left,
            [
                "prod/api/data",
                "prod/web/data.old",
                "prod/web/data2",
                "staging/web/data"
            ]
        );
    }

    #[test]
    fn a_directory_without_a_provisioning_record_is_refused_and_kept() {
        let fixture = fixture();
        let unowned = fixture.root.join("prod/web/scratch");
        std::fs::create_dir_all(&unowned).unwrap();
        std::fs::write(unowned.join("keep"), b"not Bun's").unwrap();

        let error = fixture
            .manager
            .retire_managed_volume("prod", "web", "/scratch")
            .unwrap_err();

        assert!(matches!(error, VolumeError::NotOwned { .. }), "{error}");
        assert!(
            error.to_string().contains("no provisioning record"),
            "{error}"
        );
        assert_eq!(std::fs::read(unowned.join("keep")).unwrap(), b"not Bun's");
    }

    /// A host path is outside the volumes directory, so no spelling of one
    /// reaches it: an absolute path names a volume below the app, and a
    /// symlink below the volumes directory, record and all, is refused.
    #[test]
    fn a_host_path_is_refused_and_kept() {
        let fixture = fixture();
        let host = fixture._scratch.path().join("srv/import");
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(host.join("keep"), b"the operator's").unwrap();

        let error = fixture
            .manager
            .retire_managed_volume("prod", "web", &host.display().to_string())
            .unwrap_err();
        assert!(matches!(error, VolumeError::NotOwned { .. }), "{error}");

        // A link to the host path with a record planted beside it.
        let link = fixture.root.join("prod/web/import");
        std::os::unix::fs::symlink(&host, &link).unwrap();
        std::fs::write(
            fixture.root.join("prod/web/import.volume.json"),
            br#"{"schema":1,"backend":"plain","identity":"planted"}"#,
        )
        .unwrap();
        let error = fixture
            .manager
            .retire_managed_volume("prod", "web", "/import")
            .unwrap_err();
        assert!(matches!(error, VolumeError::NotOwned { .. }), "{error}");
        assert!(error.to_string().contains("symlink"), "{error}");

        // A symlinked app directory leads elsewhere too.
        std::fs::create_dir_all(fixture.root.join("prod")).unwrap();
        std::os::unix::fs::symlink(host.parent().unwrap(), fixture.root.join("prod/linked"))
            .unwrap();
        assert!(
            fixture
                .manager
                .retire_managed_volume("prod", "linked", "/import")
                .is_err()
        );

        assert_eq!(std::fs::read(host.join("keep")).unwrap(), b"the operator's");
        assert!(link.exists());
    }

    #[test]
    fn a_volume_path_that_escapes_its_app_is_refused() {
        let fixture = fixture();
        let other = fixture
            .manager
            .create_managed_volume("prod", "db", Path::new("/data"), None)
            .unwrap();
        std::fs::write(other.join("keep"), b"db").unwrap();

        for path in [
            "/../db/data",
            "/data/../../db/data",
            "../db/data",
            "data",
            "",
            "/data/",
            "//data",
            "/./data",
            "/data/.",
            "/da\0ta",
        ] {
            let error = fixture
                .manager
                .retire_managed_volume("prod", "web", path)
                .unwrap_err();
            assert!(
                matches!(error, VolumeError::PathTraversal(_)),
                "{path:?}: {error}"
            );
        }
        for (namespace, app) in [
            ("..", "web"),
            ("prod/db", "x"),
            ("prod", "../db"),
            ("prod", "a/b"),
        ] {
            assert!(
                fixture
                    .manager
                    .retire_managed_volume(namespace, app, "/data")
                    .is_err(),
                "{namespace}/{app}"
            );
        }

        assert_eq!(std::fs::read(other.join("keep")).unwrap(), b"db");
        assert!(fixture.root.join("prod/web/data/rows.db").exists());
    }

    /// Whatever lies inside a volume is its container's to write, so a
    /// record planted there doesn't make a "volume" Bun would remove.
    #[test]
    fn a_record_planted_inside_a_volume_is_not_a_volume() {
        let fixture = fixture();
        let inner = fixture.root.join("prod/web/data/inner");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(inner.join("keep"), b"inside").unwrap();
        std::fs::write(
            fixture.root.join("prod/web/data/inner.volume.json"),
            br#"{"schema":1,"backend":"plain","identity":"planted"}"#,
        )
        .unwrap();

        let error = fixture
            .manager
            .retire_managed_volume("prod", "web", "/data/inner")
            .unwrap_err();

        assert!(matches!(error, VolumeError::NotOwned { .. }), "{error}");
        assert!(inner.join("keep").exists());
    }

    #[test]
    fn test_storage_is_left_to_its_lease() {
        let scratch = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(scratch.path());
        let namespace = "rbtest-0123456789abcdef";
        assert!(crate::testkit::lease::valid_test_namespace(namespace));
        let error = manager
            .retire_managed_volume(namespace, "web", "/data")
            .unwrap_err();
        assert!(error.to_string().contains("test lease"), "{error}");
    }

    #[test]
    fn a_volume_part_way_through_a_restore_is_refused() {
        let fixture = fixture();
        let journal =
            crate::grill::snapshot::restore_journal_path(&fixture.root.join("prod/web/data"));
        std::fs::write(&journal, b"{}").unwrap();

        let error = fixture
            .manager
            .retire_managed_volume("prod", "web", "/data")
            .unwrap_err();

        assert!(matches!(error, VolumeError::RestorePending(_)), "{error}");
        assert!(fixture.root.join("prod/web/data/rows.db").exists());
    }

    /// A crash after the data went but before the record did leaves a
    /// record marked as retiring. Nothing provisions over it, and the next
    /// removal finishes the job.
    #[test]
    fn an_interrupted_removal_blocks_provisioning_until_it_is_run_again() {
        let fixture = fixture();
        let data = fixture.root.join("prod/web/data");
        let mut sidecar = super::super::read_sidecar(&data).unwrap().unwrap();
        sidecar.retiring = true;
        super::super::write_sidecar(&data, &sidecar).unwrap();
        std::fs::remove_dir_all(&data).unwrap();

        let error = fixture
            .manager
            .create_managed_volume("prod", "web", Path::new("/data"), None)
            .unwrap_err();
        assert!(matches!(error, VolumeError::RetirePending(_)), "{error}");
        let listed = fixture.manager.inventory();
        assert!(listed[0].retiring, "{listed:?}");

        fixture
            .manager
            .retire_managed_volume("prod", "web", "/data")
            .unwrap();

        assert!(!fixture.root.join("prod/web/data.volume.json").exists());
        fixture
            .manager
            .create_managed_volume("prod", "web", Path::new("/data"), None)
            .unwrap();
    }

    /// The record is marked before any data goes, so a removal that fails
    /// part-way leaves a volume nothing provisions over or mounts, and
    /// running the removal again finishes it.
    #[test]
    fn a_removal_that_fails_part_way_leaves_the_record_marked() {
        // Root deletes through a read-only directory, so nothing fails.
        if super::super::is_root() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let fixture = fixture();
        let data = fixture.root.join("prod/web/data");
        let locked = data.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("rows"), b"held").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();

        let failed = fixture
            .manager
            .retire_managed_volume("prod", "web", "/data");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert!(failed.is_err(), "{failed:?}");
        let listed = fixture.manager.inventory();
        assert!(listed[0].retiring, "{listed:?}");
        let error = fixture
            .manager
            .create_managed_volume("prod", "web", Path::new("/data"), None)
            .unwrap_err();
        assert!(matches!(error, VolumeError::RetirePending(_)), "{error}");

        fixture
            .manager
            .retire_managed_volume("prod", "web", "/data")
            .unwrap();
        assert!(!data.exists());
        assert!(fixture.manager.inventory().is_empty());
    }

    #[test]
    fn removing_a_nested_mount_path_keeps_directories_others_still_use() {
        let fixture = fixture();
        for path in ["/var/lib/a", "/var/lib/b"] {
            fixture
                .manager
                .create_managed_volume("prod", "web", Path::new(path), None)
                .unwrap();
        }

        fixture
            .manager
            .retire_managed_volume("prod", "web", "/var/lib/a")
            .unwrap();
        assert!(!fixture.root.join("prod/web/var/lib/a").exists());
        assert!(fixture.root.join("prod/web/var/lib/b").is_dir());

        fixture
            .manager
            .retire_managed_volume("prod", "web", "/var/lib/b")
            .unwrap();
        assert!(!fixture.root.join("prod/web/var").exists());
        assert!(fixture.root.join("prod/web/data/rows.db").exists());
    }

    #[test]
    fn the_inventory_lists_each_volume_with_its_size_and_leaves_out_test_storage() {
        let fixture = fixture();
        fixture
            .manager
            .create_managed_volume("prod", "web", Path::new("/cache"), None)
            .unwrap();
        let test = fixture.root.join("rbtest-0123456789abcdef/web");
        std::fs::create_dir_all(test.join("data")).unwrap();
        std::fs::write(
            test.join("data.volume.json"),
            br#"{"schema":1,"backend":"plain","identity":"planted"}"#,
        )
        .unwrap();

        let listed = fixture.manager.inventory();

        let names: Vec<_> = listed.iter().map(|record| record.path.as_str()).collect();
        assert_eq!(names, ["/cache", "/data"]);
        assert!(
            listed
                .iter()
                .all(|record| record.namespace == "prod" && record.app == "web")
        );
        assert!(listed[1].disk_bytes > 0, "{listed:?}");
        assert_eq!(listed[0].backend, VolumeBackend::Plain);
        assert!(!listed[0].retiring);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Linux root with mkfs.ext4 and loop devices; run with make test-linux"]
    fn removing_a_loop_volume_unmounts_it_and_deletes_its_image() {
        assert!(nix::unistd::geteuid().is_root());
        let scratch = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(scratch.path());
        let keep = manager
            .create_managed_volume("default", "db", Path::new("/keep"), Some("16Mi"))
            .unwrap();
        let data = manager
            .create_managed_volume("default", "db", Path::new("/data"), Some("16Mi"))
            .unwrap();
        assert_eq!(manager.backend_of(&data), Some(VolumeBackend::LoopMount));
        std::fs::write(data.join("rows"), b"rows").unwrap();
        std::fs::write(keep.join("rows"), b"kept").unwrap();

        let retired = manager
            .retire_managed_volume("default", "db", "/data")
            .unwrap();

        assert_eq!(retired.backend, VolumeBackend::LoopMount);
        assert!(retired.freed_bytes > 0);
        assert!(!crate::grill::rootfs::is_mountpoint(&data));
        assert!(!data.exists());
        assert!(!super::super::loop_image_path(&data).exists());
        assert!(crate::grill::rootfs::is_mountpoint(&keep));
        assert_eq!(std::fs::read(keep.join("rows")).unwrap(), b"kept");
        let _ = std::process::Command::new("umount").arg(&keep).status();
    }
}
