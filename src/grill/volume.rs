//! Volume management and size enforcement.
//!
//! On Linux, managed volumes with a `size` limit use a Btrfs quota or a
//! loop-mounted ext4 filesystem that enforces ENOSPC at the kernel level. A
//! node that can do neither (rootless, macOS) refuses a sized volume, and an
//! existing volume's size can't change (#701).

mod owned;
mod retire;

pub use retire::{ManagedVolumeRecord, RetiredVolume};

use std::path::{Path, PathBuf};

use crate::config::types::parse_byte_size;

fn loop_image_path(path: &Path) -> PathBuf {
    sibling_artifact_path(path, ".img")
}

fn sibling_artifact_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

fn volume_artifact_paths(path: &Path) -> Vec<PathBuf> {
    let mut paths = vec![path.to_path_buf(), loop_image_path(path)];
    for suffix in [
        ".volume.json",
        ".volume.json.tmp",
        ".restore.json",
        ".restore-staged",
        ".restore-old",
        ".move-owed.json",
    ] {
        paths.push(sibling_artifact_path(path, suffix));
    }
    paths
}

/// Refuse managed mount paths whose storage or restore artifacts overlap.
/// Check the complete app before provisioning its first volume.
pub(crate) fn validate_managed_volume_layout(
    volumes: &[crate::config::types::VolumeSpec],
) -> Result<(), String> {
    let mut previous: Vec<(&PathBuf, Vec<PathBuf>)> = Vec::new();
    for volume in volumes.iter().filter(|volume| volume.source.is_none()) {
        if volume.path.file_name().is_none() {
            return Err("managed volume cannot use the filesystem root as its mount path".into());
        }
        // The snapshot schedule and a restore leave such a path out, so the
        // volume would never be backed up or restored (review of #3357).
        if kept_aside_copy(&volume.path.to_string_lossy()) {
            return Err(format!(
                "managed volume {:?} is named like a copy a move keeps aside \
                 (.move-tombstone-, .move-orphan- or .move-displaced-); pick another mount path",
                volume.path
            ));
        }
        let artifacts = volume_artifact_paths(&volume.path);
        for (path, previous_artifacts) in &previous {
            if artifacts.iter().any(|left| {
                previous_artifacts
                    .iter()
                    .any(|right| left.starts_with(right) || right.starts_with(left))
            }) {
                return Err(format!(
                    "managed volume paths {:?} and {:?} or their artifacts overlap",
                    path, volume.path
                ));
            }
        }
        previous.push((&volume.path, artifacts));
    }
    Ok(())
}

/// Errors from volume operations.
#[derive(Debug, thiserror::Error)]
pub enum VolumeError {
    /// Ownership or observed storage no longer permits a destructive operation.
    #[error("test storage ownership: {0}")]
    Ownership(String),
    #[error("failed to create volume at {path}: {reason}")]
    CreateFailed { path: String, reason: String },
    #[error("invalid size value: {0}")]
    InvalidSize(String),
    /// The node can only make a plain directory, which can't hold a limit.
    #[error(
        "volume {path} asks for size {size}, but this node can't enforce a size limit \
         (that needs {need}); remove `size` or run the volume on such a node"
    )]
    SizeUnenforceable {
        path: String,
        size: String,
        need: &'static str,
    },
    /// The volume exists with another size; resizing isn't supported.
    #[error(
        "volume {path} already exists with size {existing}, so it can't take size {requested}; \
         resizing an existing volume isn't supported"
    )]
    SizeChanged {
        path: String,
        existing: String,
        requested: String,
    },
    #[error("mount path {0:?} escapes the volumes directory")]
    PathTraversal(String),
    /// A cold move's copy of this volume is staged beside it and not yet in
    /// place (#657).
    #[error(
        "volume {0} is waiting for a moved copy to be switched in. If no move will switch it in \
         any more, remove the volume on this node with `relish volumes delete`, which sets the \
         copy aside as a listed volume"
    )]
    MovePending(String),
    /// A cold move or a failover handed this volume to this node, past its
    /// activation, and its copy isn't here (#3320). Making it now would
    /// start the app on an empty volume in place of its data.
    #[error("{}", moved_copy_missing(.namespace, .app, .mount, .handed_by, .node, .listed))]
    MovedCopyMissing {
        namespace: String,
        app: String,
        mount: String,
        /// The move, as `relish move status` names it, or why it can't be
        /// read.
        handed_by: String,
        /// The node to remove the volume on, once the agent names it.
        node: Option<String>,
        /// The node's latest poll still lists the move: removing the volume
        /// can't help while the move holds the copy.
        listed: bool,
    },
    /// A snapshot restore of this volume was interrupted and hasn't been
    /// recovered yet, so the live name may not hold a complete volume.
    #[error("volume {0} has an interrupted snapshot restore awaiting recovery")]
    RestorePending(String),
    /// A provisioning record exists but can't be read. Bun won't treat the
    /// volume as new, since provisioning it again could format its data.
    #[error(
        "volume record {path} can't be read ({reason}); Bun won't provision over it. \
         Repair the record, or remove it and the volume if they hold nothing you need"
    )]
    UnreadableRecord { path: String, reason: String },
    /// A removal named something that isn't a managed volume Bun made and
    /// records as its own (#2121), so it isn't Bun's to remove.
    #[error("{path} is not a managed volume Bun owns: {reason}")]
    NotOwned { path: String, reason: String },
    /// An earlier removal of this volume didn't finish. Nothing may mount
    /// what's left; running the removal again completes it.
    #[error(
        "volume {0} is part-way through removal; run `relish volumes delete` for it again \
         to finish"
    )]
    RetirePending(String),
    /// Removing a volume's storage failed part-way; its record still says
    /// it's being removed.
    #[error("failed to remove volume {path}: {reason}")]
    RemoveFailed { path: String, reason: String },
    #[error("io error: {0}")]
    Io(std::io::Error),
}

crate::error_chain::cause_from!(VolumeError::Io(std::io::Error),);

impl VolumeError {
    /// The same error, naming `node` where it tells an operator which node
    /// to run a command on.
    pub fn on_node(mut self, name: &str) -> Self {
        if let VolumeError::MovedCopyMissing { node, .. } = &mut self {
            *node = Some(name.to_string());
        }
        self
    }
}

/// What [`VolumeError::MovedCopyMissing`] says: what's wrong, and the way
/// out that works now. While the council lists the move, that's the move;
/// once it doesn't, the removal that accepts an empty start.
fn moved_copy_missing(
    namespace: &str,
    app: &str,
    mount: &str,
    handed_by: &str,
    node: &Option<String>,
    listed: &bool,
) -> String {
    let what = format!(
        "volume {mount} of {namespace}/{app} was handed to this node by {handed_by}, and its \
         copy isn't here, so Bun won't make it empty. The app starts once the copy is made live"
    );
    if *listed {
        return format!(
            "{what}. The council still lists the move for this node: follow it with `relish \
             move status {handed_by}`, and resolve it there before you give up on the copy"
        );
    }
    let node = node.as_deref().unwrap_or("<this node>");
    format!(
        "{what}. To start it on an empty volume instead, stop it (`relish stop {app} -n \
         {namespace}`), remove the volume on this node (`relish volumes delete {app} {mount} -n \
         {namespace} --node {node}`) and start it again"
    )
}

#[cfg(test)]
type ProvisionFault = fn(&Path, &Path) -> Result<(), VolumeError>;

/// A point in a loop volume's first provisioning where a test can make it
/// fail.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// Only Linux makes loop volumes, so other targets never reach two of these.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
enum LoopStep {
    /// Just before `mkfs.ext4`.
    Format,
    /// Just after the image is mounted.
    Mounted,
    /// Just before the provisioning record is written.
    Record,
}

/// Returns true to fail at that step.
#[cfg(test)]
type LoopFault = fn(LoopStep) -> bool;

/// Manages volume creation and size enforcement.
pub struct VolumeManager {
    /// Base directory for managed volumes.
    volumes_dir: PathBuf,
    #[cfg(test)]
    before_test_provision: Option<ProvisionFault>,
    #[cfg(test)]
    loop_fault: Option<LoopFault>,
}

impl VolumeManager {
    /// Create a new volume manager.
    pub fn new(volumes_dir: impl Into<PathBuf>) -> Self {
        Self {
            volumes_dir: volumes_dir.into(),
            #[cfg(test)]
            before_test_provision: None,
            #[cfg(test)]
            loop_fault: None,
        }
    }

    /// Claim and provision disposable test storage before runtime creation.
    /// The caller must serialise this with deployment and lease retirement.
    pub fn prepare_test_storage(
        &self,
        namespace: &str,
        app: &str,
        spec: &crate::config::app::AppSpec,
    ) -> Result<(), VolumeError> {
        owned::prepare(self, namespace, app, spec)
    }

    /// A rehearsal copy's provisioned test volumes not yet filled from
    /// their archives, as `(mount path, host path)` (#632).
    pub fn unseeded_test_volumes(
        &self,
        namespace: &str,
        app: &str,
    ) -> Result<Vec<(PathBuf, PathBuf)>, VolumeError> {
        owned::unseeded(self, namespace, app)
    }

    /// Record that a rehearsal copy's test volume at `mount` holds its
    /// archive, synced, so it's never filled again (#632).
    pub fn mark_test_volume_seeded(
        &self,
        namespace: &str,
        app: &str,
        mount: &std::path::Path,
    ) -> Result<(), VolumeError> {
        owned::mark_seeded(self, namespace, app, mount)
    }

    /// Delete only journal-owned test storage after every workload has stopped.
    /// Ordinary application namespaces refuse before any filesystem mutation.
    pub fn retire_test_storage(&self, namespace: &str, app: &str) -> Result<(), VolumeError> {
        owned::retire(self, namespace, app)
    }

    /// Create a managed volume for an app.
    ///
    /// Backend by environment ([`super::btrfs::select_backend`]): a
    /// Btrfs subvolume when the volumes directory is on Btrfs (qgroup
    /// limit when sized), a loop-mounted ext4 filesystem for sized
    /// volumes elsewhere on Linux (root), a plain directory otherwise.
    /// The chosen backend is recorded in a sidecar file so delete and
    /// snapshot paths know what they're handling.
    ///
    /// Idempotent: instance restarts re-drive startup, so a volume
    /// whose sidecar exists is already provisioned — re-running must
    /// not stack loop mounts or fail on an existing subvolume.
    pub fn create_managed_volume(
        &self,
        namespace: &str,
        app_name: &str,
        mount_path: &Path,
        size_limit: Option<&str>,
    ) -> Result<PathBuf, VolumeError> {
        // Resolve the path one component at a time, never through a
        // symlink and never inside another volume: everything below a
        // volume belongs to the container that mounts it, so a path through
        // one could lead anywhere on the host.
        let relative = managed_relative_path(namespace, app_name, mount_path)?;
        let host_path = resolve_volume_path(&self.volumes_dir, &relative, PathWalk::Create)?;

        // Until recovery settles which copy owns the live name, handing the
        // path to a container could mount nothing, or the wrong data.
        if super::snapshot::restore_journal_path(&host_path).exists() {
            return Err(VolumeError::RestorePending(host_path.display().to_string()));
        }
        // A cold move's copy is staged beside the volume and not switched
        // in yet (#657): while a move this node polls still owes the
        // switch, wait for it rather than start empty. Staging no move owes
        // and no complete receipt vouches for is set aside as a listed
        // volume instead, so it never blocks a deploy (#657 step 2 review
        // round 2, R2S-2; narrowed to staging without a receipt by the
        // review of #3322).
        //
        // A copy this node recorded as owed (#3320) is waited for whether or
        // not a poll still lists its move: once a move or a failover is past
        // activation, the only data the app has is that copy.
        if !host_path.exists() {
            // The same spelling the council records it under ("/data/" is
            // "/data").
            let mount = crate::bun::volume_retirement::mount_path_name(mount_path);
            let owed = owed_copy(&host_path);
            let listed = crate::moves::serving::switch_owed(namespace, app_name, &mount);
            if move_import_pending(&host_path) {
                // A complete receipt is proof by itself that a move brought
                // the copy, even one this node never saw past activation
                // (review of #3322): only a cancelled move's staging, which
                // `clear_staging` removes with its receipt, or one without a
                // complete receipt, is a leftover to set aside.
                if owed.is_some() || listed || staged_copy_complete(&host_path) {
                    return Err(VolumeError::MovePending(host_path.display().to_string()));
                }
                set_aside_move_leftovers(&host_path)?;
            }
            if let Some(handed_by) = owed {
                return Err(VolumeError::MovedCopyMissing {
                    namespace: namespace.to_string(),
                    app: app_name.to_string(),
                    mount,
                    handed_by,
                    node: None,
                    listed,
                });
            }
        }

        let size_bytes = size_limit
            .map(|s| parse_byte_size(s).map_err(|e| VolumeError::InvalidSize(format!("{s}: {e}"))))
            .transpose()?;

        if let Some(sidecar) = read_sidecar(&host_path)? {
            if sidecar.retiring {
                return Err(VolumeError::RetirePending(host_path.display().to_string()));
            }
            let existing = recorded_size(&host_path, &sidecar);
            if existing != size_bytes {
                return Err(VolumeError::SizeChanged {
                    path: mount_path.display().to_string(),
                    existing: describe_size(existing),
                    requested: size_limit.unwrap_or("none").to_string(),
                });
            }
            // A loop mount doesn't survive a reboot. Without this the app
            // would write into the bare mountpoint on the root filesystem,
            // unbounded, while its real data sat unmounted in the image.
            if sidecar.backend == super::btrfs::VolumeBackend::LoopMount {
                self.remount_loop(&host_path)?;
            }
            return Ok(host_path); // already provisioned
        }

        let backend = super::btrfs::select_backend(
            super::btrfs::is_btrfs(&self.volumes_dir),
            cfg!(target_os = "linux") && is_root(),
            size_bytes.is_some(),
        );
        refuse_unenforced_size(backend, mount_path, size_limit)?;

        // The walk above made the parents, as plain directories; only the
        // leaf differs.
        match backend {
            super::btrfs::VolumeBackend::BtrfsSubvolume => {
                super::btrfs::create_subvolume(&host_path, size_bytes, &self.volumes_dir).map_err(
                    |reason| VolumeError::CreateFailed {
                        path: host_path.display().to_string(),
                        reason,
                    },
                )?;
            }
            super::btrfs::VolumeBackend::LoopMount => {
                std::fs::create_dir_all(&host_path)?;
                // select_backend only picks LoopMount when sized.
                if let Some(bytes) = size_bytes {
                    self.setup_loop_mount(&host_path, bytes)?;
                }
            }
            super::btrfs::VolumeBackend::Plain => {
                std::fs::create_dir_all(&host_path)?;
            }
        }

        // Only a Btrfs qgroup lives on the subvolume itself; a restore swaps
        // in a new subvolume and must set the same limit again.
        let quota = size_bytes.filter(|_| backend == super::btrfs::VolumeBackend::BtrfsSubvolume);
        let recorded = self.record_new_volume(&host_path, backend, quota, size_bytes);
        if recorded.is_err() && backend == super::btrfs::VolumeBackend::LoopMount {
            // A mounted image with no record would refuse every retry.
            self.abandon_loop(&host_path);
        }
        recorded?;
        Ok(host_path)
    }

    /// Write a new volume's provisioning record.
    fn record_new_volume(
        &self,
        host_path: &Path,
        backend: super::btrfs::VolumeBackend,
        quota_bytes: Option<u64>,
        size_bytes: Option<u64>,
    ) -> Result<(), VolumeError> {
        #[cfg(test)]
        self.inject_loop_fault(LoopStep::Record)?;
        self.write_backend(host_path, backend, quota_bytes, size_bytes)
    }

    /// Container mount paths of every provisioned managed volume for
    /// an app, reconstructed from the `*.volume.json` sidecars — the
    /// filesystem is the source of truth, so this works without the
    /// app spec (snapshots of a stopped app, for instance).
    pub fn provisioned_volumes(&self, namespace: &str, app_name: &str) -> Vec<String> {
        let root = self.volumes_dir.join(namespace).join(app_name);
        let mut volumes = Vec::new();
        Self::walk_sidecars(&root, &root, &mut volumes);
        volumes.sort();
        volumes
    }

    /// The app's own volumes on this node: [`Self::provisioned_volumes`]
    /// less the copies a move or a failover kept aside beside them (a
    /// tombstone, a leftover staging, a restore's displaced copy), which
    /// `relish volumes` lists but which no app mounts (#3350). The snapshot
    /// schedule takes these.
    pub fn own_volumes(&self, namespace: &str, app_name: &str) -> Vec<String> {
        let mut volumes = self.provisioned_volumes(namespace, app_name);
        volumes.retain(|volume| !kept_aside_copy(volume));
        volumes
    }

    /// Collect sidecars under `dir`. Volume contents belong to the
    /// container, so the walk never descends into a provisioned volume
    /// (a planted `x.volume.json` there must not become a "volume") and
    /// never follows a symlink (one pointing at `/` would otherwise surface
    /// every other app's volumes as this app's).
    fn walk_sidecars(root: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut subdirs = Vec::new();
        let mut volumes = std::collections::HashSet::new();
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if file_type.is_dir() {
                subdirs.push(path);
            } else if file_type.is_file()
                && let Some(name) = path.file_name().and_then(|n| n.to_str())
                && let Some(volume_name) = name.strip_suffix(".volume.json")
            {
                let volume_dir = path.with_file_name(volume_name);
                if let Ok(relative) = volume_dir.strip_prefix(root) {
                    out.push(format!("/{}", relative.to_string_lossy()));
                }
                volumes.insert(volume_dir);
            }
        }
        for subdir in subdirs {
            // A snapshot restore's staged or displaced copy is volume
            // content too.
            let restore_copy = subdir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".restore-staged") || n.ends_with(".restore-old"));
            if !volumes.contains(&subdir) && !restore_copy {
                Self::walk_sidecars(root, &subdir, out);
            }
        }
    }

    /// Every volume this node owes a moved copy of and doesn't hold yet
    /// (#3320, review of #3322): `(namespace, app, mount path, move)`,
    /// sorted. Nothing is on disk for them but the record.
    pub(crate) fn owed_volumes(&self) -> Vec<(String, String, String, String)> {
        let mut owed = Vec::new();
        let Ok(namespaces) = std::fs::read_dir(&self.volumes_dir) else {
            return owed;
        };
        for ns_entry in namespaces.flatten() {
            let namespace = ns_entry.file_name().to_string_lossy().into_owned();
            if namespace.starts_with('.')
                || crate::testkit::lease::valid_test_namespace(&namespace)
                || !ns_entry.path().is_dir()
            {
                continue;
            }
            let Ok(apps) = std::fs::read_dir(ns_entry.path()) else {
                continue;
            };
            for app_entry in apps.flatten() {
                let root = app_entry.path();
                if !root.is_dir() {
                    continue;
                }
                let app = app_entry.file_name().to_string_lossy().into_owned();
                let mut found = Vec::new();
                Self::walk_owed(&root, &root, &mut found);
                owed.extend(
                    found
                        .into_iter()
                        .map(|(mount, by)| (namespace.clone(), app.clone(), mount, by)),
                );
            }
        }
        owed.sort();
        owed
    }

    /// Collect the records of owed copies under `dir` whose volume isn't
    /// there, never descending into a volume (its contents are the
    /// container's) or following a symlink.
    fn walk_owed(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if file_type.is_dir() {
                let is_copy = name.contains(".move-") || name.contains(".restore-");
                if !is_copy && !Self::sidecar_path(&path).exists() {
                    Self::walk_owed(root, &path, out);
                }
            } else if file_type.is_file()
                && let Some(volume) = name.strip_suffix(".move-owed.json")
            {
                let live = path.with_file_name(volume);
                if live.exists() {
                    continue;
                }
                if let (Ok(relative), Some(by)) = (live.strip_prefix(root), owed_copy(&live)) {
                    out.push((format!("/{}", relative.to_string_lossy()), by));
                }
            }
        }
    }

    /// `(namespace, app)` pairs with at least one provisioned managed
    /// volume — the scheduled snapshot sweep's work list.
    pub fn provisioned_apps(&self) -> Vec<(String, String)> {
        let mut apps = Vec::new();
        let Ok(namespaces) = std::fs::read_dir(&self.volumes_dir) else {
            return apps;
        };
        for ns_entry in namespaces.flatten() {
            let ns_name = ns_entry.file_name().to_string_lossy().into_owned();
            // Skip bookkeeping dirs (.snapshots, .config).
            if ns_name.starts_with('.')
                || crate::testkit::lease::valid_test_namespace(&ns_name)
                || !ns_entry.path().is_dir()
            {
                continue;
            }
            let Ok(app_dirs) = std::fs::read_dir(ns_entry.path()) else {
                continue;
            };
            for app_entry in app_dirs.flatten() {
                if !app_entry.path().is_dir() {
                    continue;
                }
                let app_name = app_entry.file_name().to_string_lossy().into_owned();
                if !self.provisioned_volumes(&ns_name, &app_name).is_empty() {
                    apps.push((ns_name.clone(), app_name));
                }
            }
        }
        apps.sort();
        apps
    }

    /// The volume's identity, from its provisioning record: a random id it
    /// was given when created, which a volume made again at the same path
    /// doesn't share (#2114, review of #3288).
    pub fn identity_of(&self, host_path: &Path) -> Result<String, VolumeError> {
        read_sidecar(host_path)?
            .map(|sidecar| sidecar.identity)
            .ok_or_else(|| VolumeError::UnreadableRecord {
                path: Self::sidecar_path(host_path).display().to_string(),
                reason: "the volume has no provisioning record".to_string(),
            })
    }

    /// The container user the volume was last handed to, from its
    /// provisioning record; `None` when it was never handed over. A standby's
    /// cut carries it, so a failover's first start keeps the files' owners
    /// (#2114). A volume with no record is an error, as for
    /// [`Self::identity_of`].
    pub fn owner_of(&self, host_path: &Path) -> Result<Option<VolumeOwner>, VolumeError> {
        read_sidecar(host_path)?
            .map(|sidecar| sidecar.owner)
            .ok_or_else(|| VolumeError::UnreadableRecord {
                path: Self::sidecar_path(host_path).display().to_string(),
                reason: "the volume has no provisioning record".to_string(),
            })
    }

    /// The recorded backend of a provisioned volume, if any.
    ///
    /// An unreadable record reads as `None` here: callers only use it to
    /// decide what a snapshot may do, never whether to provision.
    pub fn backend_of(&self, host_path: &Path) -> Option<super::btrfs::VolumeBackend> {
        read_sidecar(host_path)
            .ok()
            .flatten()
            .map(|sidecar| sidecar.backend)
    }

    /// The Btrfs qgroup limit a provisioned volume was created with, if any.
    pub fn quota_of(&self, host_path: &Path) -> Option<u64> {
        read_sidecar(host_path)
            .ok()
            .flatten()
            .and_then(|sidecar| sidecar.quota_bytes)
    }

    fn write_backend(
        &self,
        host_path: &Path,
        backend: super::btrfs::VolumeBackend,
        quota_bytes: Option<u64>,
        size_bytes: Option<u64>,
    ) -> Result<(), VolumeError> {
        write_sidecar(
            host_path,
            &VolumeSidecar {
                schema: 1,
                backend,
                owner: None,
                quota_bytes,
                size_bytes,
                retiring: false,
                identity: new_volume_identity(),
            },
        )
    }

    /// Sidecar sibling of the volume directory:
    /// `.../data` → `.../data.volume.json`.
    fn sidecar_path(host_path: &Path) -> PathBuf {
        let mut name = host_path
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new("volume"))
            .to_os_string();
        name.push(".volume.json");
        host_path.with_file_name(name)
    }

    /// Set up a loop-mounted ext4 filesystem (Linux only).
    ///
    /// Creates a new image file, formats it with ext4, and loop-mounts it.
    /// Writes beyond the quota fail with ENOSPC. An image that already
    /// exists is never formatted unless it's still blank: with no readable
    /// provisioning record it may hold an app's data.
    #[cfg(target_os = "linux")]
    fn setup_loop_mount(&self, path: &Path, size_bytes: u64) -> Result<(), VolumeError> {
        let img_path = loop_image_path(path);
        claim_loop_image(&img_path)?;
        // This call made the image, so a failure from here on is this call's
        // to undo. Left behind, an image with no record refuses every retry.
        if let Err(error) = self.format_and_mount(path, &img_path, size_bytes) {
            self.abandon_loop(path);
            return Err(error);
        }
        Ok(())
    }

    /// Format a freshly claimed image and mount it at `path`.
    #[cfg(target_os = "linux")]
    fn format_and_mount(
        &self,
        path: &Path,
        img_path: &Path,
        size_bytes: u64,
    ) -> Result<(), VolumeError> {
        use std::process::Command;

        // Reserve the blocks, so a full disk fails now rather than later.
        let status = Command::new("fallocate")
            .args(["-l", &size_bytes.to_string()])
            .arg(img_path)
            .status()
            .map_err(|e| VolumeError::CreateFailed {
                path: path.display().to_string(),
                reason: format!("fallocate: {e}"),
            })?;
        if !status.success() {
            return Err(VolumeError::CreateFailed {
                path: path.display().to_string(),
                reason: "fallocate failed".to_string(),
            });
        }

        // `-F` formats without asking, so only ever over an image this call
        // created and that is still blank.
        refuse_formatted_image(img_path)?;
        #[cfg(test)]
        self.inject_loop_fault(LoopStep::Format)?;
        let status = Command::new("mkfs.ext4")
            .args(["-F", "-q"])
            .arg(img_path)
            .status()
            .map_err(|e| VolumeError::CreateFailed {
                path: path.display().to_string(),
                reason: format!("mkfs.ext4: {e}"),
            })?;
        if !status.success() {
            return Err(VolumeError::CreateFailed {
                path: path.display().to_string(),
                reason: "mkfs.ext4 failed".to_string(),
            });
        }

        // Loop mount
        let status = Command::new("mount")
            .args(["-o", "loop,nosuid,nodev"])
            .arg(img_path)
            .arg(path)
            .status()
            .map_err(|e| VolumeError::CreateFailed {
                path: path.display().to_string(),
                reason: format!("mount: {e}"),
            })?;
        if !status.success() {
            return Err(VolumeError::CreateFailed {
                path: path.display().to_string(),
                reason: "loop mount failed (requires root)".to_string(),
            });
        }
        #[cfg(test)]
        self.inject_loop_fault(LoopStep::Mounted)?;

        // A fresh ext4 filesystem has `lost+found`, so the app would not see
        // an empty volume. Redis's entrypoint then refuses to take its data
        // directory over and Postgres's initdb refuses to run. e2fsck makes a
        // new one if it ever needs it.
        std::fs::remove_dir(path.join("lost+found"))?;

        Ok(())
    }

    /// Undo a loop volume's first provisioning: unmount it if it got that
    /// far and remove the image. Only for an image this provisioning made
    /// and never recorded, so no app has written to it.
    #[cfg(target_os = "linux")]
    fn abandon_loop(&self, path: &Path) {
        if super::rootfs::is_mountpoint(path) {
            let unmounted = std::process::Command::new("umount")
                .arg(path)
                .status()
                .is_ok_and(|status| status.success());
            if !unmounted {
                // Removing the image under a live mount would let a retry
                // mount a second image over it. Keep it, and say so.
                crate::diag!(
                    "warning: couldn't unmount {} after its first provisioning failed; \
                     unmount it and remove {} before the next start",
                    path.display(),
                    loop_image_path(path).display()
                );
                return;
            }
        }
        match std::fs::remove_file(loop_image_path(path)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => crate::diag!(
                "warning: couldn't remove {} after its first provisioning failed: {error}",
                loop_image_path(path).display()
            ),
        }
    }

    /// No-op on non-Linux platforms, which never make loop volumes.
    #[cfg(not(target_os = "linux"))]
    fn abandon_loop(&self, _path: &Path) {}

    /// Fail at `step` when a test asked for it.
    #[cfg(test)]
    fn inject_loop_fault(&self, step: LoopStep) -> Result<(), VolumeError> {
        match self.loop_fault {
            Some(fault) if fault(step) => Err(VolumeError::CreateFailed {
                path: "loop volume".to_string(),
                reason: format!("injected failure at {step:?}"),
            }),
            _ => Ok(()),
        }
    }

    /// No-op on non-Linux platforms.
    #[cfg(not(target_os = "linux"))]
    fn setup_loop_mount(&self, _path: &Path, _size_bytes: u64) -> Result<(), VolumeError> {
        Ok(())
    }

    /// Make the staging root a cold move imports a volume of `size_bytes`
    /// into (#657 step 3), with the backend a fresh volume of that size
    /// would get on this node: a plain directory, a Btrfs subvolume with
    /// its quota, or a loop image of that size mounted there. A staging an
    /// earlier attempt made is used again. A size this node can't enforce
    /// is refused, as a deploy of it would be. Blocking.
    pub(crate) fn prepare_move_staging(
        &self,
        staged: &Path,
        mount_path: &Path,
        size_bytes: Option<u64>,
    ) -> Result<super::btrfs::VolumeBackend, VolumeError> {
        use super::btrfs::VolumeBackend;
        let backend = super::btrfs::select_backend(
            super::btrfs::is_btrfs(&self.volumes_dir),
            cfg!(target_os = "linux") && is_root(),
            size_bytes.is_some(),
        );
        let size = size_bytes.map(|bytes| format!("{bytes} bytes"));
        refuse_unenforced_size(backend, mount_path, size.as_deref())?;
        match backend {
            VolumeBackend::Plain => std::fs::create_dir_all(staged)?,
            VolumeBackend::BtrfsSubvolume if !staged.exists() => {
                if let Some(parent) = staged.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                super::btrfs::create_subvolume(staged, size_bytes, &self.volumes_dir).map_err(
                    |reason| VolumeError::CreateFailed {
                        path: staged.display().to_string(),
                        reason,
                    },
                )?;
            }
            VolumeBackend::BtrfsSubvolume => {}
            VolumeBackend::LoopMount => {
                std::fs::create_dir_all(staged)?;
                if loop_image_path(staged).is_file() {
                    self.remount_loop(staged)?;
                } else if let Some(bytes) = size_bytes {
                    self.setup_loop_mount(staged, bytes)?;
                }
            }
        }
        Ok(backend)
    }

    /// Make a volume ready for a cold move to read (#657 step 3): a loop
    /// volume's image must be mounted, or the move would read the empty
    /// mountpoint beneath it (after a reboot nothing has mounted it yet).
    /// Blocking.
    pub(crate) fn prepare_move_source(&self, host_path: &Path) -> Result<(), VolumeError> {
        if recorded_backend(host_path)? == Some(super::btrfs::VolumeBackend::LoopMount) {
            self.remount_loop(host_path)?;
        }
        Ok(())
    }

    /// Mount a provisioned loop volume's image again if it isn't mounted.
    #[cfg(target_os = "linux")]
    fn remount_loop(&self, path: &Path) -> Result<(), VolumeError> {
        if super::rootfs::is_mountpoint(path) {
            return Ok(());
        }
        let img_path = loop_image_path(path);
        let failed = |reason: String| VolumeError::CreateFailed {
            path: path.display().to_string(),
            reason,
        };
        if !img_path.is_file() {
            return Err(failed(format!(
                "loop volume image {} is missing",
                img_path.display()
            )));
        }
        // Anything written to the bare mountpoint while the image was
        // unmounted would be hidden by the mount. Refuse rather than hide it.
        if std::fs::read_dir(path)?.next().is_some() {
            return Err(failed(
                "loop volume mountpoint holds files written while its image was unmounted; \
                 move them into the mounted volume first"
                    .to_string(),
            ));
        }
        let status = std::process::Command::new("mount")
            .args(["-o", "loop,nosuid,nodev"])
            .arg(&img_path)
            .arg(path)
            .status()
            .map_err(|e| failed(format!("mount: {e}")))?;
        if !status.success() {
            return Err(failed("loop remount failed (requires root)".to_string()));
        }
        Ok(())
    }

    /// No-op on non-Linux platforms.
    #[cfg(not(target_os = "linux"))]
    fn remount_loop(&self, _path: &Path) -> Result<(), VolumeError> {
        Ok(())
    }

    /// Check the current disk usage of a volume path (in bytes).
    pub fn check_usage(path: &Path) -> Result<u64, VolumeError> {
        let mut total = 0u64;
        if path.is_dir() {
            for entry in std::fs::read_dir(path)? {
                let entry = entry?;
                let meta = entry.metadata()?;
                if meta.is_file() {
                    total += meta.len();
                } else if meta.is_dir() {
                    total += Self::check_usage(&entry.path())?;
                }
            }
        }
        Ok(total)
    }

    /// The base volumes directory.
    pub fn volumes_dir(&self) -> &Path {
        &self.volumes_dir
    }
}

/// Sidecar metadata recorded next to each managed volume.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct VolumeSidecar {
    schema: u32,
    backend: super::btrfs::VolumeBackend,
    /// Who the volume was last handed to; `None` until its first mount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<VolumeOwner>,
    /// Btrfs qgroup limit set on the subvolume; `None` when unlimited or
    /// when the backend enforces size some other way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quota_bytes: Option<u64>,
    /// The `size` the volume was created with, whatever enforces it; `None`
    /// when unsized. A deploy asking for another size is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size_bytes: Option<u64>,
    /// An operator asked to remove the volume and the removal hasn't
    /// finished (#2121). Nothing provisions over it; running the removal
    /// again completes it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    retiring: bool,
    /// A random id given the volume when it's created (#2114, review of
    /// #3288): a volume made again at the same path, on a replaced disk or
    /// a wiped volumes directory, gets another, so a standby can tell it
    /// from the one it copied. A restore in place keeps it. Required: a
    /// record without one is from before 0.4.2's state, which a node
    /// doesn't carry over.
    identity: String,
}

/// A new volume identity: 128 random bits, in hex.
fn new_volume_identity() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// The size `host_path` was created with. A sidecar written before sizes
/// were recorded still says it through its Btrfs quota or loop image.
fn recorded_size(host_path: &Path, sidecar: &VolumeSidecar) -> Option<u64> {
    sidecar.size_bytes.or(sidecar.quota_bytes).or_else(|| {
        (sidecar.backend == super::btrfs::VolumeBackend::LoopMount)
            .then(|| std::fs::metadata(loop_image_path(host_path)).ok())
            .flatten()
            .map(|metadata| metadata.len())
    })
}

fn describe_size(bytes: Option<u64>) -> String {
    bytes.map_or_else(|| "none".to_string(), |bytes| format!("{bytes} bytes"))
}

/// Refuse a sized volume on a backend that can't enforce it: a plain
/// directory has no limit, so the app would run unbounded (#701).
pub(crate) fn refuse_unenforced_size(
    backend: super::btrfs::VolumeBackend,
    mount_path: &Path,
    size: Option<&str>,
) -> Result<(), VolumeError> {
    match (backend, size) {
        (super::btrfs::VolumeBackend::Plain, Some(size)) => Err(VolumeError::SizeUnenforceable {
            path: mount_path.display().to_string(),
            size: size.to_string(),
            need: if cfg!(target_os = "linux") {
                "root"
            } else {
                "Linux with root"
            },
        }),
        _ => Ok(()),
    }
}

/// Largest sidecar Bun reads. A real one is a few hundred bytes.
const SIDECAR_LIMIT: u64 = 64 * 1024;

/// The provisioning record of `host_path`.
///
/// `Ok(None)` only when there is no record at all. A record that exists
/// but can't be read or parsed is an error, never "not provisioned":
/// provisioning again would format a loop image that still holds data.
fn read_sidecar(host_path: &Path) -> Result<Option<VolumeSidecar>, VolumeError> {
    let path = VolumeManager::sidecar_path(host_path);
    crate::durable::read_json_if_exists(&path, SIDECAR_LIMIT, crate::durable::Access::Regular)
        .map_err(|error| VolumeError::UnreadableRecord {
            path: path.display().to_string(),
            reason: error.to_string(),
        })
}

/// Replace the sidecar atomically and durably: the file and its directory
/// are synced before this returns, so a power cut can't leave a torn or
/// empty record behind a volume that holds data.
fn write_sidecar(host_path: &Path, sidecar: &VolumeSidecar) -> Result<(), VolumeError> {
    let json = serde_json::to_vec_pretty(sidecar).map_err(|e| VolumeError::CreateFailed {
        path: host_path.display().to_string(),
        reason: format!("sidecar serialise: {e}"),
    })?;
    crate::sesame::identity::atomic_write(&VolumeManager::sidecar_path(host_path), &json)?;
    Ok(())
}

/// The backend that provisioned the volume at `host_path`, from its
/// record; `None` when there's no record (#657: a source serves, and a
/// target imports, only plain-directory volumes until step 3).
pub(crate) fn recorded_backend(
    host_path: &Path,
) -> Result<Option<super::btrfs::VolumeBackend>, VolumeError> {
    Ok(read_sidecar(host_path)?.map(|sidecar| sidecar.backend))
}

/// A volume's recorded backend, size and the container user it was last
/// handed to, if it has a record (#657 step 3, #3329: the source's manifest
/// carries the size and the owner).
pub(crate) fn recorded_volume(host_path: &Path) -> Result<Option<RecordedVolume>, VolumeError> {
    Ok(read_sidecar(host_path)?.map(|sidecar| {
        (
            sidecar.backend,
            recorded_size(host_path, &sidecar),
            sidecar.owner,
        )
    }))
}

/// What [`recorded_volume`] reads from a volume's record: its backend, its
/// size and the container user it was last handed to.
pub(crate) type RecordedVolume = (
    super::btrfs::VolumeBackend,
    Option<u64>,
    Option<VolumeOwner>,
);

/// What a volume archive's manifest says about the volume `namespace/app`
/// keeps at `mount_path` on this node (#2115): its backend, its size and
/// the container user it was last handed to. `None` when the volume has no
/// record, as when its app was deleted after the snapshot was taken.
pub fn describe_volume(
    volumes_dir: &Path,
    namespace: &str,
    app_name: &str,
    mount_path: &Path,
) -> Result<Option<crate::grill::archive::manifest::VolumeDescription>, VolumeError> {
    let host_path = managed_host_path(volumes_dir, namespace, app_name, mount_path)?;
    Ok(read_sidecar(&host_path)?.map(|sidecar| {
        crate::grill::archive::manifest::VolumeDescription {
            backend: sidecar.backend,
            size_bytes: recorded_size(&host_path, &sidecar),
            owner: sidecar.owner,
        }
    }))
}

/// Unmount a loop-backed move staging before the switch renames it: a
/// mountpoint can't be renamed. Nothing to do for any other staging.
/// Blocking.
pub(crate) fn release_move_staging(staged: &Path) -> Result<(), VolumeError> {
    unmount_if_mounted(staged)
}

/// Unmount a loop volume before the source renames it to its tombstone.
/// Blocking.
pub(crate) fn release_moved_source(host_path: &Path) -> Result<(), VolumeError> {
    if loop_image_path(host_path).is_file() {
        unmount_if_mounted(host_path)?;
    }
    Ok(())
}

/// Remove a move's staging, whatever made it: unmount a loop image and
/// remove it, then the root (a Btrfs subvolume's root goes with `rmdir`
/// once empty, as root). Blocking.
pub(crate) fn discard_move_staging(staged: &Path) -> Result<(), VolumeError> {
    unmount_if_mounted(staged)?;
    delete_subvolume_and_qgroup(staged)?;
    let image = loop_image_path(staged);
    if image.exists() {
        std::fs::remove_file(&image)?;
    }
    if staged.exists() {
        std::fs::remove_dir_all(staged)?;
    }
    Ok(())
}

/// Delete `path` if it is a Btrfs subvolume, with its qgroup: removing a
/// subvolume's directory leaves its qgroup behind (#657 step 3 review, T6).
/// Nothing to do for anything else. Blocking.
#[cfg(target_os = "linux")]
fn delete_subvolume_and_qgroup(path: &Path) -> Result<(), VolumeError> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if !path.is_dir() || !super::btrfs::is_btrfs(path) {
        return Ok(());
    }
    let root_id = |of: &Path| -> Option<String> {
        let output = std::process::Command::new("btrfs")
            .args(["inspect-internal", "rootid"])
            .arg(of)
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    let (Some(id), Some(parent_id)) = (root_id(path), root_id(parent)) else {
        return Ok(());
    };
    if id == parent_id {
        return Ok(()); // a plain directory on Btrfs
    }
    super::btrfs::run_btrfs(&[
        "subvolume".to_string(),
        "delete".to_string(),
        path.to_string_lossy().into_owned(),
    ])
    .map_err(|reason| VolumeError::RemoveFailed {
        path: path.display().to_string(),
        reason,
    })?;
    // A qgroup can only be destroyed once the deleted subvolume has been
    // cleaned up, which the kernel does in the background: wait for it.
    let _ = super::btrfs::run_btrfs(&[
        "subvolume".to_string(),
        "sync".to_string(),
        parent.to_string_lossy().into_owned(),
        id.clone(),
    ]);
    // With quotas off there's no qgroup to destroy, and a kernel that
    // removes it with the subvolume leaves nothing either: neither is an
    // error.
    let _ = super::btrfs::run_btrfs(&[
        "qgroup".to_string(),
        "destroy".to_string(),
        format!("0/{id}"),
        parent.to_string_lossy().into_owned(),
    ]);
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn delete_subvolume_and_qgroup(_path: &Path) -> Result<(), VolumeError> {
    Ok(())
}

#[cfg(target_os = "linux")]
fn unmount_if_mounted(path: &Path) -> Result<(), VolumeError> {
    if !super::rootfs::is_mountpoint(path) {
        return Ok(());
    }
    let status = std::process::Command::new("umount").arg(path).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(VolumeError::CreateFailed {
            path: path.display().to_string(),
            reason: "umount failed".to_string(),
        })
    }
}

#[cfg(not(target_os = "linux"))]
fn unmount_if_mounted(_path: &Path) -> Result<(), VolumeError> {
    Ok(())
}

/// Record a volume a cold move switched in (#657) as this node made its
/// staging: a loop image beside it is a loop volume of `size_bytes`, a
/// Btrfs volumes directory (as root) a subvolume with that quota, anything
/// else a plain directory. The next deploy then takes it as provisioned
/// instead of making a new one over it. A record already there is left
/// alone.
pub(crate) fn record_moved_volume(
    host_path: &Path,
    size_bytes: Option<u64>,
) -> Result<(), VolumeError> {
    record_moved_volume_owned(host_path, size_bytes, None)
}

/// [`record_moved_volume`], with the container user the copy was last
/// handed to when its origin knows it (a restored archive, #2115; a
/// standby's cut, #2114), so the first start keeps its files' owners
/// rather than handing the tree over.
pub(crate) fn record_moved_volume_owned(
    host_path: &Path,
    size_bytes: Option<u64>,
    owner: Option<VolumeOwner>,
) -> Result<(), VolumeError> {
    use super::btrfs::VolumeBackend;
    if read_sidecar(host_path)?.is_some() {
        return Ok(());
    }
    let backend = if loop_image_path(host_path).is_file() {
        VolumeBackend::LoopMount
    } else if cfg!(target_os = "linux") && is_root() && super::btrfs::is_btrfs(host_path) {
        VolumeBackend::BtrfsSubvolume
    } else {
        VolumeBackend::Plain
    };
    write_sidecar(
        host_path,
        &VolumeSidecar {
            schema: 1,
            backend,
            owner,
            quota_bytes: size_bytes.filter(|_| backend == VolumeBackend::BtrfsSubvolume),
            size_bytes,
            retiring: false,
            identity: new_volume_identity(),
        },
    )
}

/// Give the volume at `host_path` the identity `identity`: a failover's
/// new home takes over the volume its standby copied, so its cuts go on
/// naming the same volume (#2114, review of #3288). The switch that made it
/// live recorded it with a fresh identity of its own. Blocking.
pub(crate) fn adopt_identity(host_path: &Path, identity: &str) -> Result<(), VolumeError> {
    let Some(mut sidecar) = read_sidecar(host_path)? else {
        return Err(VolumeError::UnreadableRecord {
            path: VolumeManager::sidecar_path(host_path).display().to_string(),
            reason: "the volume has no provisioning record".to_string(),
        });
    };
    if sidecar.identity == identity {
        return Ok(());
    }
    sidecar.identity = identity.to_string();
    write_sidecar(host_path, &sidecar)
}

/// What a cold move's or a failover's target keeps beside a volume it owes
/// a copy of (#3320): `<volume>.move-owed.json`, written when its poll
/// first lists the move past activation and the copy isn't live, removed
/// when the copy is switched in or an operator removes the volume.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct OwedCopy {
    schema: u32,
    /// The move or failover that handed the volume here.
    move_id: crate::moves::MoveId,
    /// The replica's ownership epoch on this node, from that activation.
    epoch: u64,
}

/// The record of a copy owed for the volume at `live`.
pub(crate) fn owed_copy_path(live: &Path) -> PathBuf {
    sibling_artifact_path(live, ".move-owed.json")
}

/// Record, durably, that move `id`'s copy of the volume at `live` is owed
/// to this node from its activation at `epoch` on (#3320): until it's
/// switched in, or an operator removes the volume, the volume is never made
/// empty here, whether or not a poll still lists the move. A record
/// already there is kept. Blocking.
pub(crate) fn owe_moved_copy(
    live: &Path,
    id: crate::moves::MoveId,
    epoch: u64,
) -> Result<(), VolumeError> {
    let path = owed_copy_path(live);
    // The same move's record stays; a later move's replaces an earlier
    // one's, which a switch would otherwise refuse as another copy.
    if matches!(owed_copy_record(live), Ok(Some((owed, _))) if owed == id) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let record = OwedCopy {
        schema: 1,
        move_id: id,
        epoch,
    };
    let json = serde_json::to_vec_pretty(&record).map_err(|error| VolumeError::CreateFailed {
        path: path.display().to_string(),
        reason: format!("owed copy serialise: {error}"),
    })?;
    crate::sesame::identity::atomic_write(&path, &json)?;
    Ok(())
}

/// Forget the copy owed for the volume at `live`: it's been switched in, or
/// an operator removed the volume and so accepted an empty start. Nothing
/// owed is fine. Blocking.
pub(crate) fn settle_moved_copy(live: &Path) -> Result<(), VolumeError> {
    match std::fs::remove_file(owed_copy_path(live)) {
        Ok(()) => {
            if let Some(parent) = live.parent() {
                std::fs::File::open(parent)?.sync_all()?;
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// The move and epoch of the copy this node owes for the volume at `live`,
/// if it owes one; an error when the record can't be read.
pub(crate) fn owed_copy_record(live: &Path) -> Result<Option<(crate::moves::MoveId, u64)>, String> {
    crate::durable::read_json_if_exists::<OwedCopy>(
        &owed_copy_path(live),
        SIDECAR_LIMIT,
        crate::durable::Access::Regular,
    )
    .map(|record| record.map(|record| (record.move_id, record.epoch)))
    .map_err(|error| error.to_string())
}

/// Whether a move's staged copy beside the volume at `live` has its
/// complete receipt, naming the same move: a copy whose import finished,
/// waiting only for its switch (review of #3322).
fn staged_copy_complete(live: &Path) -> bool {
    let (Some(parent), Some(name)) = (live.parent(), live.file_name()) else {
        return false;
    };
    let name = name.to_string_lossy().into_owned();
    let prefix = format!("{name}.move-staged-");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let entry_name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = entry_name
            .strip_prefix(&prefix)
            .filter(|id| !id.ends_with(".img"))
            .and_then(|id| id.parse::<crate::moves::MoveId>().ok())
        else {
            return false;
        };
        let receipt = crate::moves::volume::MovePaths::of(live, id).receipt;
        matches!(
            crate::moves::volume::read_receipt(&receipt),
            Ok(Some(receipt)) if receipt.move_id == id
        )
    })
}

/// The move that handed the volume at `live` to this node, if this node
/// still owes its copy. A record that can't be read still counts: reading
/// it as "nothing owed" would make the volume empty.
fn owed_copy(live: &Path) -> Option<String> {
    let path = owed_copy_path(live);
    match crate::durable::read_json_if_exists::<OwedCopy>(
        &path,
        SIDECAR_LIMIT,
        crate::durable::Access::Regular,
    ) {
        Ok(None) => None,
        Ok(Some(record)) => Some(record.move_id.to_string()),
        Err(error) => Some(format!(
            "a move whose record {} can't be read ({error})",
            path.display()
        )),
    }
}

/// Whether a volume's mount path names a copy a move or a failover kept
/// aside beside the volume, rather than a volume of its own: a tombstone
/// (`<volume>.move-tombstone-<id>-e<epoch>`), a leftover staging
/// (`<volume>.move-orphan-<id>`) or a restore's displaced copy
/// (`<volume>.move-displaced-<id>`), as `relish volumes` lists them (#3350).
pub fn kept_aside_copy(mount_path: &str) -> bool {
    if crate::moves::tombstones::TombstoneName::parse(mount_path).is_some() {
        return true;
    }
    [".move-orphan-", ".move-displaced-"].iter().any(|marker| {
        mount_path.rsplit_once(marker).is_some_and(|(volume, id)| {
            volume.len() > 1 && id.starts_with('m') && id.parse::<crate::moves::MoveId>().is_ok()
        })
    })
}

/// Rename each `<volume>.move-staged-<id>` beside `host_path` to
/// `<volume>.move-orphan-<id>` with a plain-directory record, so `relish
/// volumes` lists it and `relish volumes delete` can remove it, and drop
/// its import receipt. The copy may be incomplete (an import can stop
/// part-way), but nothing is deleted: it may be the only one left of a move
/// that went wrong. Blocking.
fn set_aside_move_leftovers(host_path: &Path) -> Result<(), VolumeError> {
    let (Some(parent), Some(name)) = (host_path.parent(), host_path.file_name()) else {
        return Ok(());
    };
    let name = name.to_string_lossy().into_owned();
    let prefix = format!("{name}.move-staged-");
    for entry in std::fs::read_dir(parent)?.flatten() {
        let entry_name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = entry_name.strip_prefix(&prefix) else {
            continue;
        };
        if id.ends_with(".img") {
            continue; // renamed with its directory below
        }
        let orphan = parent.join(format!("{name}.move-orphan-{id}"));
        // A loop staging is mounted while it imports, and a mountpoint
        // can't be renamed; its image goes with it (#657 step 3).
        unmount_if_mounted(&entry.path())?;
        let image = loop_image_path(&entry.path());
        if image.is_file() {
            std::fs::rename(&image, loop_image_path(&orphan))?;
        }
        if !orphan.exists() {
            std::fs::rename(entry.path(), &orphan)?;
        }
        record_moved_volume(&orphan, None)?;
        let receipt = parent.join(format!("{name}.move-receipt-{id}.json"));
        match std::fs::remove_file(&receipt) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error.into());
            }
            _ => {}
        }
        crate::diag!(
            "volumes: set aside a moved copy no move owes any more as {}; it may be \
             incomplete (an import may have stopped part-way); `relish volumes` lists it and \
             `relish volumes delete` removes it",
            orphan.display()
        );
    }
    Ok(())
}

/// Whether a cold move's import is waiting beside the volume at
/// `host_path` (a `<volume>.move-staged-<id>` directory): provisioning an
/// empty volume there would start the app without the data on its way.
fn move_import_pending(host_path: &Path) -> bool {
    let (Some(parent), Some(name)) = (host_path.parent(), host_path.file_name()) else {
        return false;
    };
    let mut prefix = name.to_os_string();
    prefix.push(".move-staged-");
    let prefix = prefix.to_string_lossy().into_owned();
    std::fs::read_dir(parent).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
    })
}

/// Where `namespace/app`'s managed volume for `mount_path` lives on this
/// node, below `volumes_dir` (#657: a cold move serves and imports it).
pub(crate) fn managed_host_path(
    volumes_dir: &Path,
    namespace: &str,
    app_name: &str,
    mount_path: &Path,
) -> Result<PathBuf, VolumeError> {
    Ok(volumes_dir.join(managed_relative_path(namespace, app_name, mount_path)?))
}

/// The path of a managed volume below the volumes directory:
/// `namespace/app/<mount path>`. Every component must be a plain name.
fn managed_relative_path(
    namespace: &str,
    app_name: &str,
    mount_path: &Path,
) -> Result<PathBuf, VolumeError> {
    use std::path::Component;

    let single_name = |name: &str| {
        let mut components = Path::new(name).components();
        matches!(
            (components.next(), components.next()),
            (Some(Component::Normal(_)), None)
        )
    };
    if !single_name(namespace) || !single_name(app_name) {
        return Err(VolumeError::PathTraversal(format!(
            "{namespace}/{app_name}"
        )));
    }
    // Defence in depth (config validation also refuses these): a `..`
    // would leave the volumes directory once joined, and `/` alone would
    // make the app's whole directory one volume.
    let relative = mount_path.strip_prefix("/").unwrap_or(mount_path);
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(VolumeError::PathTraversal(mount_path.display().to_string()));
    }
    Ok(Path::new(namespace).join(app_name).join(relative))
}

/// What [`resolve_volume_path`] does with missing directories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathWalk {
    /// Make missing parents, as plain directories. The leaf is left for
    /// the backend to create.
    Create,
    /// Change nothing: every component, the leaf included, must exist.
    Check,
}

/// Resolve `relative` under `volumes_dir` one component at a time.
///
/// A component that is a symlink, isn't a directory, or is (or is a
/// restore copy of) a provisioned volume is refused: the contents of a
/// volume belong to its container, which can plant a symlink to `/` there.
/// The leaf must not hold a provisioned volume of its own either, or the
/// container would mount that volume's provisioning record.
///
/// Every directory this accepts is one only Bun writes, so the path still
/// means the same thing when the caller uses it a moment later.
///
/// `volumes_dir` itself and its ancestors are trusted as the operator
/// configured them: a symlink there (the directory on another disk, say)
/// is followed. Only the components below it are checked.
fn resolve_volume_path(
    volumes_dir: &Path,
    relative: &Path,
    walk: PathWalk,
) -> Result<PathBuf, VolumeError> {
    use std::path::Component;

    let refuse = |path: &Path, why: &str| VolumeError::CreateFailed {
        path: path.display().to_string(),
        reason: format!("volume path {why}"),
    };
    if walk == PathWalk::Create {
        // Volumes hold files container root owns, set-id ones included, so
        // no other local user may reach them (#2412). Rootful runc mounts
        // them as container root, whose host group passes through.
        let group = is_root().then_some(super::userns::HOST_ID_BASE);
        super::bundle::close_to_other_users(volumes_dir, group)?;
    }
    let components: Vec<_> = relative.components().collect();
    let Some(last) = components.len().checked_sub(1) else {
        return Err(VolumeError::PathTraversal(relative.display().to_string()));
    };
    let mut current = volumes_dir.to_path_buf();
    for (index, component) in components.into_iter().enumerate() {
        let Component::Normal(name) = component else {
            return Err(VolumeError::PathTraversal(relative.display().to_string()));
        };
        current.push(name);
        let leaf = index == last;
        // Below `namespace/app`, a directory may be a volume.
        if index >= 2 && !leaf && is_volume_or_restore_copy(&current)? {
            return Err(refuse(&current, "lies inside another managed volume"));
        }
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(refuse(&current, "is a symlink"));
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(refuse(&current, "is not a directory"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if walk == PathWalk::Check {
                    return Err(refuse(&current, "does not exist"));
                }
                if !leaf {
                    // `create_dir` makes one name in a directory checked
                    // just above, and refuses (rather than follows) one
                    // that appeared in between.
                    match std::fs::create_dir(&current) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                            if !std::fs::symlink_metadata(&current)?.is_dir() {
                                return Err(refuse(&current, "is not a directory"));
                            }
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    // A new volume over a directory that already holds one would hand the
    // older volume, provisioning record and all, to this container.
    if walk == PathWalk::Create
        && read_sidecar(&current)?.is_none()
        && current.is_dir()
        && holds_a_volume(&current)
    {
        return Err(refuse(&current, "already holds another managed volume"));
    }
    Ok(current)
}

/// Whether `path` is a provisioned volume or a snapshot restore's copy of
/// one, judged from Bun's own files beside it.
fn is_volume_or_restore_copy(path: &Path) -> Result<bool, VolumeError> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if name.ends_with(".restore-staged") || name.ends_with(".restore-old") {
        return Ok(true);
    }
    for record in [
        VolumeManager::sidecar_path(path),
        super::snapshot::restore_journal_path(path),
    ] {
        match std::fs::symlink_metadata(record) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(false)
}

/// Whether any provisioned volume lives below `directory`.
fn holds_a_volume(directory: &Path) -> bool {
    let mut found = Vec::new();
    VolumeManager::walk_sidecars(directory, directory, &mut found);
    !found.is_empty()
}

/// Create a loop volume's image file, refusing one that holds data.
///
/// An existing image with no readable record is what a crash between
/// formatting and recording leaves, or what a lost record leaves behind a
/// volume full of data. Either way it isn't Bun's to format again. A
/// blank one is the exception: it has no filesystem, so no data, and is
/// what a crash before formatting leaves. It's emptied and claimed again.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn claim_loop_image(image: &Path) -> Result<(), VolumeError> {
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(image)
    {
        Ok(file) => {
            file.sync_all()?;
            Ok(())
        }
        Err(error)
            if error.kind() == std::io::ErrorKind::AlreadyExists
                && std::fs::symlink_metadata(image).is_ok_and(|metadata| metadata.is_file())
                && refuse_formatted_image(image).is_ok() =>
        {
            let file = std::fs::OpenOptions::new().write(true).open(image)?;
            file.set_len(0)?;
            file.sync_all()?;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(VolumeError::CreateFailed {
                path: image.display().to_string(),
                reason: "loop volume image already exists but has no provisioning record; \
                         Bun won't format it. Restore its .volume.json, or remove the image \
                         if it holds nothing you need"
                    .to_string(),
            })
        }
        Err(error) => Err(error.into()),
    }
}

/// How much of a new image is checked for an existing filesystem: ext4's
/// superblock and most other signatures sit in the first megabyte.
const SIGNATURE_WINDOW: u64 = 1024 * 1024;

/// Refuse an image whose first megabyte isn't blank, so `mkfs -F` never
/// writes over a filesystem.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn refuse_formatted_image(image: &Path) -> Result<(), VolumeError> {
    use std::io::Read as _;

    let mut head = Vec::new();
    std::fs::File::open(image)?
        .take(SIGNATURE_WINDOW)
        .read_to_end(&mut head)?;
    if head.iter().any(|byte| *byte != 0) {
        return Err(VolumeError::CreateFailed {
            path: image.display().to_string(),
            reason: "loop volume image already holds data; Bun won't format over it".to_string(),
        });
    }
    Ok(())
}

/// A host uid and gid: who a container process runs as, or who owns a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VolumeOwner {
    pub uid: u32,
    pub gid: u32,
}

impl std::fmt::Display for VolumeOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.uid, self.gid)
    }
}

/// What happens to a managed volume's ownership before a container mounts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnershipPlan {
    /// Already handed to this user. Nothing changes, so whatever the
    /// container did with its files (an entrypoint handing them to a
    /// service user, say) survives the restart.
    Keep,
    /// Never handed over, or its root belongs to an id outside the
    /// container range: the whole tree becomes the container user's.
    HandOver,
    /// Handed to a different user before (the image's `USER` or the app's
    /// `run_as_user` changed): files still owned by that user, or in its
    /// group, move to the new one. Everything else stays put.
    Rehome { from: VolumeOwner },
}

/// Decide how a managed volume's ownership changes for a container user.
///
/// `recorded` is who the volume was last handed to, `root` who owns its
/// top directory now, `wanted` the container process's host ids. Only a
/// first mount, a changed user, or a root nobody in the container range
/// owns (a snapshot restored from before the first mount, a host-side
/// `chown`) walks the tree. An unchanged user costs nothing, however much
/// data the volume holds.
pub fn plan_ownership(
    recorded: Option<VolumeOwner>,
    root: VolumeOwner,
    wanted: VolumeOwner,
) -> OwnershipPlan {
    let root_mapped = super::userns::container_id(root.uid).is_some()
        && super::userns::container_id(root.gid).is_some();
    match recorded {
        _ if !root_mapped => OwnershipPlan::HandOver,
        None => OwnershipPlan::HandOver,
        Some(previous) if previous == wanted => OwnershipPlan::Keep,
        Some(previous) => OwnershipPlan::Rehome { from: previous },
    }
}

/// Mode a handed-over volume's root gets: the owner writes, others read.
/// Entrypoints that want it tighter (Postgres wants 0700) `chmod` it
/// themselves, which they can, because they own it.
const HANDED_OVER_MODE: u32 = 0o755;

/// Give a managed volume to the container user about to mount it.
///
/// The caller names `host_path` from its own record of the managed volumes
/// it mounts ([`super::oci::OciSpec::managed_volumes`]), never from a
/// file it found beside a mount source: host directories are never
/// chowned. `host_path` must lie below `volumes_dir`, reached without a
/// symlink and outside every other volume, and have a provisioning record;
/// anything else is refused before an owner changes.
///
/// The new owner is recorded only after the walk finishes, so an
/// interrupted hand-over runs again on the next start.
pub fn hand_to_container_user(
    volumes_dir: &Path,
    host_path: &Path,
    wanted: VolumeOwner,
) -> Result<OwnershipPlan, VolumeError> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let relative = host_path
        .strip_prefix(volumes_dir)
        .map_err(|_| VolumeError::PathTraversal(host_path.display().to_string()))?;
    let host_path = resolve_volume_path(volumes_dir, relative, PathWalk::Check)?;
    let host_path = host_path.as_path();
    let Some(mut sidecar) = read_sidecar(host_path)? else {
        return Err(VolumeError::CreateFailed {
            path: host_path.display().to_string(),
            reason: "managed volume has no provisioning record".to_string(),
        });
    };
    let metadata = std::fs::symlink_metadata(host_path)?;
    if !metadata.is_dir() {
        return Err(VolumeError::CreateFailed {
            path: host_path.display().to_string(),
            reason: "managed volume is not a directory".to_string(),
        });
    }
    let root = VolumeOwner {
        uid: metadata.uid(),
        gid: metadata.gid(),
    };
    let plan = plan_ownership(sidecar.owner, root, wanted);
    match plan {
        OwnershipPlan::Keep => return Ok(plan),
        OwnershipPlan::HandOver => {
            chown_tree(host_path, &|_| Some(wanted))?;
            std::fs::set_permissions(host_path, std::fs::Permissions::from_mode(HANDED_OVER_MODE))?;
        }
        OwnershipPlan::Rehome { from } => {
            chown_tree(host_path, &|current| {
                let moved = VolumeOwner {
                    uid: if current.uid == from.uid {
                        wanted.uid
                    } else {
                        current.uid
                    },
                    gid: if current.gid == from.gid {
                        wanted.gid
                    } else {
                        current.gid
                    },
                };
                (moved != current).then_some(moved)
            })?;
        }
    }
    sidecar.owner = Some(wanted);
    write_sidecar(host_path, &sidecar)?;
    Ok(plan)
}

/// Change the owner of `root` and everything under it to whatever
/// `new_owner` says (`None` leaves an entry alone).
///
/// A container of the same app may still be running on this volume (a
/// rolling update), so it can swap a directory for a symlink to `/etc`
/// mid-walk. Every step therefore goes through the parent directory's
/// descriptor with "don't follow symlinks" flags: the walk can't be
/// steered out of the volume by a path it looked at a moment ago. It uses
/// an explicit stack, not recursion, so a maliciously deep tree fails
/// with an error rather than overflowing Bun's stack.
fn chown_tree(
    root: &Path,
    new_owner: &dyn Fn(VolumeOwner) -> Option<VolumeOwner>,
) -> Result<(), VolumeError> {
    use nix::dir::Dir;
    use nix::errno::Errno;
    use nix::fcntl::{AtFlags, OFlag};
    use nix::sys::stat::{Mode, SFlag, fstat, fstatat};
    use nix::unistd::{Gid, Uid, fchown, fchownat};
    use std::rc::Rc;

    let directory_flags =
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let owner_of = |stat: &nix::sys::stat::FileStat| VolumeOwner {
        uid: stat.st_uid,
        gid: stat.st_gid,
    };
    let is_directory = |stat: &nix::sys::stat::FileStat| {
        SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT == SFlag::S_IFDIR
    };
    // Names under an open directory, which later `*at` calls resolve
    // against. `Rc` (a reference-counted pointer) lets every child share
    // its parent's descriptor, which closes when the last child is done.
    let children = |mut directory: Dir| -> Result<Vec<(Rc<Dir>, std::ffi::CString)>, Errno> {
        let mut names = Vec::new();
        for entry in directory.iter() {
            let name = entry?.file_name().to_owned();
            if name.as_bytes() != b"." && name.as_bytes() != b".." {
                names.push(name);
            }
        }
        let directory = Rc::new(directory);
        Ok(names
            .into_iter()
            .map(|name| (Rc::clone(&directory), name))
            .collect())
    };
    let io = |errno: Errno| VolumeError::Io(std::io::Error::from(errno));

    let top = Dir::open(root, directory_flags, Mode::empty()).map_err(io)?;
    let stat = fstat(&top).map_err(io)?;
    if let Some(owner) = new_owner(owner_of(&stat)) {
        fchown(
            &top,
            Some(Uid::from_raw(owner.uid)),
            Some(Gid::from_raw(owner.gid)),
        )
        .map_err(io)?;
    }
    let mut pending = children(top).map_err(io)?;
    while let Some((parent, name)) = pending.pop() {
        let stat = match fstatat(&*parent, name.as_c_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            // Deleted by the running container since we listed it.
            Err(Errno::ENOENT) => continue,
            Err(errno) => return Err(io(errno)),
        };
        if let Some(owner) = new_owner(owner_of(&stat)) {
            match fchownat(
                &*parent,
                name.as_c_str(),
                Some(Uid::from_raw(owner.uid)),
                Some(Gid::from_raw(owner.gid)),
                AtFlags::AT_SYMLINK_NOFOLLOW,
            ) {
                Ok(()) | Err(Errno::ENOENT) => {}
                Err(errno) => return Err(io(errno)),
            }
        }
        if !is_directory(&stat) {
            continue;
        }
        match Dir::openat(&*parent, name.as_c_str(), directory_flags, Mode::empty()) {
            Ok(directory) => pending.extend(children(directory).map_err(io)?),
            // Swapped for a symlink or a file, or removed: not ours to walk.
            Err(Errno::ELOOP | Errno::ENOTDIR | Errno::ENOENT) => continue,
            Err(errno) => return Err(io(errno)),
        }
    }
    Ok(())
}

/// Whether a container process running as `user` (host ids) can write
/// into a directory owned by `directory` with permission bits `mode`.
///
/// Judged from the mode bits alone (no ACLs, no supplementary groups), so
/// it's a hint for a warning, not a guarantee. Container root holds
/// `CAP_DAC_OVERRIDE`, but inside a user namespace that only reaches
/// files whose owner and group the namespace maps.
pub fn container_can_write(directory: VolumeOwner, mode: u32, user: VolumeOwner) -> bool {
    let container_root = super::userns::container_id(user.uid) == Some(0);
    let directory_mapped = super::userns::container_id(directory.uid).is_some()
        && super::userns::container_id(directory.gid).is_some();
    (container_root && directory_mapped)
        || (directory.uid == user.uid && mode & 0o200 != 0)
        || (directory.gid == user.gid && mode & 0o020 != 0)
        || mode & 0o002 != 0
}

/// Check if the current process is running as root.
fn is_root() -> bool {
    #[cfg(unix)]
    {
        nix::unistd::geteuid().is_root()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Parse a volume size string (e.g. "10Gi") into bytes.
pub fn parse_volume_size(s: &str) -> Result<u64, VolumeError> {
    parse_byte_size(s).map_err(|e| VolumeError::InvalidSize(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #3350: the copies a move or a failover kept aside (a tombstone, a
    /// leftover staging, a restore's displaced copy) are listed as volumes,
    /// so `relish volumes` shows them, but they aren't the app's own: the
    /// snapshot schedule takes only the app's.
    #[test]
    fn copies_kept_aside_by_a_move_are_not_the_apps_own_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(dir.path().to_path_buf());
        let live = manager
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        crate::moves::volume::tombstone(&live, crate::moves::MoveId(1), 0).unwrap();
        for path in [
            "/data",
            "/logs",
            "/data.move-orphan-m4",
            "/data.move-displaced-m3",
        ] {
            manager
                .create_managed_volume("default", "db", Path::new(path), None)
                .unwrap();
        }
        assert_eq!(
            manager.provisioned_volumes("default", "db"),
            [
                "/data",
                "/data.move-displaced-m3",
                "/data.move-orphan-m4",
                "/data.move-tombstone-m1-e0",
                "/logs",
            ]
        );
        assert_eq!(manager.own_volumes("default", "db"), ["/data", "/logs"]);
        for path in [
            "/data.move-tombstone-m1-e0",
            "/data.move-orphan-m4",
            "/data.move-displaced-m3",
        ] {
            assert!(kept_aside_copy(path), "{path}");
        }
        for path in [
            "/data",
            "/data.move-orphan",
            "/data.move-orphan-x",
            "/a.move-owed",
        ] {
            assert!(!kept_aside_copy(path), "{path}");
        }
    }

    /// Review of #3288: a volume keeps its identity for its life, and one
    /// made again at the same path (a wiped volumes directory) has another.
    #[test]
    fn a_volume_made_again_at_the_same_path_has_another_identity() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(dir.path().to_path_buf());
        let live = manager
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        let first = manager.identity_of(&live).unwrap();
        assert_eq!(first.len(), 32);
        assert_eq!(manager.identity_of(&live).unwrap(), first);
        manager
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        assert_eq!(manager.identity_of(&live).unwrap(), first);

        std::fs::remove_dir_all(dir.path().join("default")).unwrap();
        let again = manager
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        assert_ne!(manager.identity_of(&again).unwrap(), first);

        // A record from before identities isn't one this node reads.
        std::fs::write(
            VolumeManager::sidecar_path(&again),
            br#"{"schema":1,"backend":"plain"}"#,
        )
        .unwrap();
        assert!(manager.identity_of(&again).is_err());
    }

    /// #657 step 2 review, S2-2: a moved copy staged beside a volume and not
    /// switched in yet is never provisioned over with an empty volume.
    #[test]
    fn a_volume_waiting_for_a_moved_copy_is_not_provisioned_empty() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(dir.path().to_path_buf());
        let staged = dir.path().join("default/db/data.move-staged-m4");
        std::fs::create_dir_all(&staged).unwrap();
        crate::moves::serving::record_switches_owed(
            "volume-test-owed",
            [("default", "db", "/data")],
        );
        let error = manager
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap_err();
        crate::moves::serving::record_switches_owed(
            "volume-test-owed",
            std::iter::empty::<(&str, &str, &str)>(),
        );
        assert!(matches!(error, VolumeError::MovePending(_)), "{error}");
        assert!(!dir.path().join("default/db/data").exists());
    }

    /// A move's imported copy of `live`, staged with its receipt, as an
    /// import leaves it just before the switch.
    fn stage_moved_copy(live: &Path, id: crate::moves::MoveId, contents: &[u8]) {
        let paths = crate::moves::volume::MovePaths::of(live, id);
        std::fs::create_dir_all(&paths.staged).unwrap();
        std::fs::write(paths.staged.join("ledger"), contents).unwrap();
        let receipt = crate::moves::volume::Receipt {
            move_id: id,
            epoch: 3,
            manifest_digest: "sha256:test".into(),
            size_bytes: None,
            owner: None,
        };
        std::fs::write(&paths.receipt, serde_json::to_vec(&receipt).unwrap()).unwrap();
    }

    /// #3320: a volume a move or a failover handed to this node, past its
    /// activation, is never made empty here, even once no poll lists the
    /// move any more. The refusal names the move and the way out. When the
    /// copy arrives and is switched in, the volume is the copy.
    #[test]
    fn a_volume_owed_a_moved_copy_is_refused_until_the_copy_is_switched_in() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(dir.path().to_path_buf());
        let live = managed_host_path(dir.path(), "default", "db", Path::new("/data")).unwrap();
        owe_moved_copy(&live, crate::moves::MoveId(4), 3).unwrap();

        let error = manager
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap_err();
        assert!(
            matches!(error, VolumeError::MovedCopyMissing { .. }),
            "{error}"
        );
        let message = error.to_string();
        assert!(message.contains("m4"), "{message}");
        assert!(
            message.contains("relish volumes delete db /data -n default"),
            "{message}"
        );
        assert!(!live.exists(), "nothing was made");
        assert!(read_sidecar(&live).unwrap().is_none());
        // Every spelling of the mount path is the same volume.
        let error = manager
            .create_managed_volume("default", "db", Path::new("/data/"), None)
            .unwrap_err();
        assert!(
            matches!(error, VolumeError::MovedCopyMissing { .. }),
            "{error}"
        );

        stage_moved_copy(&live, crate::moves::MoveId(4), b"moved\n");
        assert!(crate::cluster::move_guard::switch_volume(&live, crate::moves::MoveId(4)).unwrap());
        let path = manager
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        assert_eq!(path, live);
        assert_eq!(std::fs::read(live.join("ledger")).unwrap(), b"moved\n");
        assert!(!owed_copy_path(&live).exists(), "the switch settles it");
    }

    /// #3320: the operator's way to accept an empty start is the removal
    /// that always means "this volume's data is gone": `relish volumes
    /// delete` (here its node-side call). It takes the record of the owed
    /// copy away, and the next deploy makes the volume empty.
    #[test]
    fn removing_a_volume_owed_a_moved_copy_accepts_an_empty_start() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(dir.path().to_path_buf());
        let live = managed_host_path(dir.path(), "default", "db", Path::new("/data")).unwrap();
        owe_moved_copy(&live, crate::moves::MoveId(4), 3).unwrap();

        let retired = manager
            .retire_managed_volume("default", "db", "/data")
            .unwrap();
        assert_eq!(retired.freed_bytes, 0);
        assert!(!owed_copy_path(&live).exists());
        let path = manager
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        assert!(path.is_dir());
        assert_eq!(std::fs::read_dir(&path).unwrap().count(), 0, "empty");
    }

    /// #3320: a copy staged beside a volume this node owes one for is the
    /// copy on its way, whether or not the latest poll still lists its
    /// move: it waits for the switch, and isn't set aside as a leftover.
    #[test]
    fn staging_beside_a_volume_owed_a_copy_waits_for_the_switch() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(dir.path().to_path_buf());
        let live = managed_host_path(dir.path(), "default", "db", Path::new("/data")).unwrap();
        owe_moved_copy(&live, crate::moves::MoveId(4), 3).unwrap();
        stage_moved_copy(&live, crate::moves::MoveId(4), b"moved\n");

        let error = manager
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap_err();
        assert!(matches!(error, VolumeError::MovePending(_)), "{error}");
        assert!(
            crate::moves::volume::MovePaths::of(&live, crate::moves::MoveId(4))
                .staged
                .is_dir()
        );
        assert!(!live.exists());
    }

    /// #3320: a record of an owed copy that can't be read still refuses.
    /// Reading it as "nothing owed" would make the volume empty.
    #[test]
    fn an_unreadable_record_of_an_owed_copy_still_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(dir.path().to_path_buf());
        let live = managed_host_path(dir.path(), "default", "db", Path::new("/data")).unwrap();
        std::fs::create_dir_all(live.parent().unwrap()).unwrap();
        std::fs::write(owed_copy_path(&live), b"{torn").unwrap();
        let error = manager
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap_err();
        assert!(
            matches!(error, VolumeError::MovedCopyMissing { .. }),
            "{error}"
        );
        assert!(!live.exists());
    }

    /// Review of #3322 (a): a staged copy with its complete receipt is
    /// durable proof a move brought it here, even when this node never saw
    /// the order past activation and no poll lists it now. It waits for the
    /// switch instead of being set aside; only a cancelled move's staging,
    /// which `clear_staging` removes with its receipt, or one without a
    /// complete receipt, is a leftover.
    #[test]
    fn a_staged_copy_with_its_receipt_waits_though_no_poll_lists_its_move() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(dir.path().to_path_buf());
        let live = managed_host_path(dir.path(), "default", "db", Path::new("/data")).unwrap();
        stage_moved_copy(&live, crate::moves::MoveId(4), b"moved\n");

        let error = manager
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap_err();
        assert!(matches!(error, VolumeError::MovePending(_)), "{error}");
        assert!(
            crate::moves::volume::MovePaths::of(&live, crate::moves::MoveId(4))
                .staged
                .is_dir()
        );
        assert!(!live.exists());
    }

    /// Review of #3322 (a): the operator's way out of a copy that will
    /// never be switched in is the same removal: it sets the copy aside as
    /// a listed volume (nothing is deleted) and the next deploy starts empty.
    #[test]
    fn removing_a_volume_whose_moved_copy_waits_sets_the_copy_aside() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(dir.path().to_path_buf());
        let live = managed_host_path(dir.path(), "default", "db", Path::new("/data")).unwrap();
        stage_moved_copy(&live, crate::moves::MoveId(4), b"moved\n");
        owe_moved_copy(&live, crate::moves::MoveId(4), 3).unwrap();

        manager
            .retire_managed_volume("default", "db", "/data")
            .unwrap();
        assert!(!owed_copy_path(&live).exists());
        assert_eq!(
            std::fs::read(dir.path().join("default/db/data.move-orphan-m4/ledger")).unwrap(),
            b"moved\n",
            "nothing is deleted"
        );
        let made = manager
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        assert_eq!(std::fs::read_dir(&made).unwrap().count(), 0, "empty");
    }

    /// Review of #3322 (B): while the council still lists the move for this
    /// node, removing the volume can't help (the move holds the copy), so
    /// the refusal says to follow and resolve the move instead.
    #[test]
    fn while_the_council_lists_the_move_the_refusal_says_to_resolve_it() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(dir.path().to_path_buf());
        let live =
            managed_host_path(dir.path(), "default", "owed-listed", Path::new("/data")).unwrap();
        owe_moved_copy(&live, crate::moves::MoveId(4), 3).unwrap();
        crate::moves::serving::record_switches_owed(
            "volume-test-owed-listed",
            [("default", "owed-listed", "/data")],
        );
        let error = manager
            .create_managed_volume("default", "owed-listed", Path::new("/data"), None)
            .unwrap_err();
        crate::moves::serving::record_switches_owed(
            "volume-test-owed-listed",
            std::iter::empty::<(&str, &str, &str)>(),
        );
        let message = error.to_string();
        assert!(message.contains("relish move status m4"), "{message}");
        assert!(!message.contains("volumes delete"), "{message}");
        assert!(!live.exists());
    }

    /// Review of #3322 (LOW): the agent fills this node's name into the
    /// command the refusal offers.
    #[test]
    fn the_refusal_names_the_node_to_remove_the_volume_on() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(dir.path().to_path_buf());
        let live = managed_host_path(dir.path(), "default", "db", Path::new("/data")).unwrap();
        owe_moved_copy(&live, crate::moves::MoveId(4), 3).unwrap();
        let error = manager
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap_err()
            .on_node("node-3");
        let message = error.to_string();
        assert!(
            message.contains("relish volumes delete db /data -n default --node node-3"),
            "{message}"
        );
    }

    /// Review of #3322 (LOW): `relish volumes` lists a volume owed a moved
    /// copy, with the move, though nothing is on disk yet.
    #[test]
    fn the_inventory_lists_a_volume_owed_a_moved_copy() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(dir.path().to_path_buf());
        let live = managed_host_path(dir.path(), "default", "db", Path::new("/a/b")).unwrap();
        owe_moved_copy(&live, crate::moves::MoveId(4), 3).unwrap();
        let inventory = manager.inventory();
        assert_eq!(inventory.len(), 1, "{inventory:?}");
        assert_eq!(inventory[0].path, "/a/b");
        assert_eq!(inventory[0].owed_copy.as_deref(), Some("m4"));
        assert_eq!(inventory[0].disk_bytes, 0);
    }

    /// #3320 as root on Linux: a sized volume owed a moved copy gets no
    /// loop image and no mount, and accepting an empty start makes the
    /// ordinary loop volume.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run with make test-linux"]
    fn a_loop_volume_owed_a_moved_copy_is_never_formatted_empty() {
        assert!(is_root(), "needs root");
        let dir = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(dir.path().to_path_buf());
        let live = managed_host_path(dir.path(), "default", "db", Path::new("/data")).unwrap();
        owe_moved_copy(&live, crate::moves::MoveId(4), 3).unwrap();
        let error = manager
            .create_managed_volume("default", "db", Path::new("/data"), Some("16Mi"))
            .unwrap_err();
        assert!(
            matches!(error, VolumeError::MovedCopyMissing { .. }),
            "{error}"
        );
        assert!(!live.exists());
        assert!(!loop_image_path(&live).exists(), "no image was formatted");

        manager
            .retire_managed_volume("default", "db", "/data")
            .unwrap();
        let made = manager
            .create_managed_volume("default", "db", Path::new("/data"), Some("16Mi"))
            .unwrap();
        let mounted = super::super::rootfs::is_mountpoint(&made);
        let _ = std::process::Command::new("umount").arg(&made).status();
        assert!(mounted, "the empty start is an ordinary loop volume");
    }

    /// #3320 on Btrfs, as root: a volume owed a moved copy gets no
    /// subvolume, and accepting an empty start makes one with its quota.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
    fn btrfs_a_volume_owed_a_moved_copy_gets_no_subvolume() {
        assert!(is_root(), "needs root");
        let filesystem = crate::standby::copy::tests::BtrfsMount::new();
        let manager = VolumeManager::new(filesystem.mount.clone());
        let live =
            managed_host_path(&filesystem.mount, "default", "db", Path::new("/data")).unwrap();
        owe_moved_copy(&live, crate::moves::MoveId(4), 3).unwrap();
        let error = manager
            .create_managed_volume("default", "db", Path::new("/data"), Some("64Mi"))
            .unwrap_err();
        assert!(
            matches!(error, VolumeError::MovedCopyMissing { .. }),
            "{error}"
        );
        assert!(!live.exists(), "no subvolume was made");

        manager
            .retire_managed_volume("default", "db", "/data")
            .unwrap();
        let made = manager
            .create_managed_volume("default", "db", Path::new("/data"), Some("64Mi"))
            .unwrap();
        assert_eq!(
            recorded_volume(&made).unwrap(),
            Some((
                super::super::btrfs::VolumeBackend::BtrfsSubvolume,
                Some(64 << 20),
                None
            ))
        );
    }

    /// #657 step 3: a target makes its staging with the backend a fresh
    /// volume of that size would get on this node. Unprivileged and off
    /// Btrfs that's a plain directory, so a sized volume is refused, as a
    /// deploy of it would be, before any byte is copied.
    #[test]
    fn move_staging_takes_the_backend_a_fresh_volume_would_and_refuses_an_unenforced_size() {
        if is_root() {
            return; // the root path is `move_staging_for_a_sized_volume_is_a_mounted_loop_image`
        }
        let dir = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(dir.path().to_path_buf());
        let staged = dir.path().join("default/db/data.move-staged-m4");
        assert_eq!(
            manager
                .prepare_move_staging(&staged, Path::new("/data"), None)
                .unwrap(),
            super::super::btrfs::VolumeBackend::Plain
        );
        assert!(staged.is_dir());
        let sized = dir.path().join("default/db/logs.move-staged-m4");
        let error = manager
            .prepare_move_staging(&sized, Path::new("/logs"), Some(1 << 30))
            .unwrap_err();
        assert!(
            matches!(error, VolumeError::SizeUnenforceable { .. }),
            "{error}"
        );
    }

    /// The switched-in copy's record says how this node made it: a loop
    /// image beside it is a loop volume of the moved size; otherwise a
    /// plain directory (off Btrfs).
    #[test]
    fn a_moved_volumes_record_says_how_this_node_made_it() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("default/db/data");
        std::fs::create_dir_all(&plain).unwrap();
        record_moved_volume(&plain, None).unwrap();
        assert_eq!(
            recorded_volume(&plain).unwrap(),
            Some((super::super::btrfs::VolumeBackend::Plain, None, None))
        );
        let looped = dir.path().join("default/db/logs");
        std::fs::create_dir_all(&looped).unwrap();
        std::fs::write(loop_image_path(&looped), b"").unwrap();
        record_moved_volume(&looped, Some(1 << 30)).unwrap();
        assert_eq!(
            recorded_volume(&looped).unwrap(),
            Some((
                super::super::btrfs::VolumeBackend::LoopMount,
                Some(1 << 30),
                None
            ))
        );
    }

    /// As root on Linux: a sized volume's staging is a loop image of that
    /// size mounted at the staging path, which the import fills; released,
    /// switched in and recorded, the next deploy mounts the moved image and
    /// finds the data.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run with make test-linux"]
    fn a_moved_loop_volume_is_mounted_by_the_next_deploy_with_its_data() {
        assert!(is_root(), "needs root");
        let source_dir = tempfile::tempdir().unwrap();
        let source = VolumeManager::new(source_dir.path().to_path_buf());
        let live = source
            .create_managed_volume("default", "db", Path::new("/data"), Some("64Mi"))
            .unwrap();
        std::fs::write(live.join("ledger"), b"write 1\n").unwrap();
        source.prepare_move_source(&live).unwrap();
        let (backend, size, _) = recorded_volume(&live).unwrap().unwrap();
        assert_eq!(backend, super::super::btrfs::VolumeBackend::LoopMount);
        let id = crate::moves::MoveId(4);
        let manifest = crate::moves::volume::build_manifest(&live, id, 1, "/data")
            .unwrap()
            .shaped(size, None, true);

        let target_dir = tempfile::tempdir().unwrap();
        let target = VolumeManager::new(target_dir.path().to_path_buf());
        let moved = target_dir.path().join("default/db/data");
        let paths = crate::moves::volume::MovePaths::of(&moved, id);
        assert_eq!(
            target
                .prepare_move_staging(&paths.staged, Path::new("/data"), size)
                .unwrap(),
            super::super::btrfs::VolumeBackend::LoopMount
        );
        assert!(super::super::rootfs::is_mountpoint(&paths.staged));
        let fetch =
            |path: &str, offset, len| crate::moves::volume::read_chunk(&live, path, offset, len);
        let receipt =
            crate::moves::volume::import(&manifest, id, 1, &paths, fetch, |_| false).unwrap();
        release_move_staging(&paths.staged).unwrap();
        assert!(crate::moves::volume::switch(&paths, id).unwrap());
        record_moved_volume(&moved, receipt.size_bytes).unwrap();

        let mounted = target
            .create_managed_volume("default", "db", Path::new("/data"), Some("64Mi"))
            .unwrap();
        assert!(super::super::rootfs::is_mountpoint(&mounted));
        assert_eq!(std::fs::read(mounted.join("ledger")).unwrap(), b"write 1\n");
        // The size still holds after the move: writing past it fails
        // (#657 acceptance: "after a loop-ext4 move the target quota is
        // enforced").
        let past = write_until_full(&mounted.join("filler"), 80 << 20);
        assert!(past.is_err(), "wrote 80 MiB into a 64 MiB volume");
        for path in [&live, &mounted] {
            let _ = std::process::Command::new("umount").arg(path).status();
        }
    }

    /// Write `bytes` of zeroes to `path` in 1 MiB chunks, syncing at the end;
    /// the first error, such as a full filesystem or quota, ends it.
    #[cfg(target_os = "linux")]
    fn write_until_full(path: &Path, bytes: usize) -> std::io::Result<()> {
        use std::io::Write;
        let mut file = std::fs::File::create(path)?;
        let chunk = vec![0u8; 1 << 20];
        for _ in 0..bytes / chunk.len() {
            file.write_all(&chunk)?;
        }
        file.sync_all()
    }

    /// Change `file` in place to `contents` of the same length and put its
    /// modification time back, so neither size nor mtime shows the change.
    #[cfg(target_os = "linux")]
    fn change_in_place(file: &Path, contents: &[u8]) {
        let mtime = std::fs::metadata(file).unwrap().modified().unwrap();
        std::fs::write(file, contents).unwrap();
        std::fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
    }

    /// The import catches a file changed under its manifest with the same
    /// size and modification time, read from a volume of `backend`.
    #[cfg(target_os = "linux")]
    fn a_same_size_same_mtime_change_is_caught_on(live: &Path) {
        std::fs::write(live.join("PG_VERSION"), b"16\n").unwrap();
        let id = crate::moves::MoveId(4);
        let manifest = crate::moves::volume::build_manifest(live, id, 1, "/data").unwrap();
        change_in_place(&live.join("PG_VERSION"), b"17\n");
        let target = tempfile::tempdir().unwrap();
        let paths = crate::moves::volume::MovePaths::of(&target.path().join("data"), id);
        let fetch =
            |path: &str, offset, len| crate::moves::volume::read_chunk(live, path, offset, len);
        let error =
            crate::moves::volume::import(&manifest, id, 1, &paths, fetch, |_| false).unwrap_err();
        assert!(
            matches!(
                error,
                crate::moves::volume::TransferError::FileDigest { .. }
            ),
            "{error}"
        );
    }

    /// #657 acceptance: a same-size, same-mtime change is caught on a
    /// loop-ext4 volume, as on a plain directory.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run with make test-linux"]
    fn a_same_size_same_mtime_change_is_caught_on_a_loop_volume() {
        assert!(is_root(), "needs root");
        let dir = tempfile::tempdir().unwrap();
        let live = VolumeManager::new(dir.path().to_path_buf())
            .create_managed_volume("default", "db", Path::new("/data"), Some("16Mi"))
            .unwrap();
        assert!(super::super::rootfs::is_mountpoint(&live));
        a_same_size_same_mtime_change_is_caught_on(&live);
        let _ = std::process::Command::new("umount").arg(&live).status();
    }

    /// The same on a Btrfs subvolume.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
    fn btrfs_a_same_size_same_mtime_change_is_caught_on_a_subvolume() {
        assert!(is_root(), "needs root");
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
        let result = std::panic::catch_unwind(|| {
            let live = VolumeManager::new(mount.clone())
                .create_managed_volume("default", "db", Path::new("/data"), Some("64Mi"))
                .unwrap();
            assert_eq!(
                recorded_backend(&live).unwrap(),
                Some(super::super::btrfs::VolumeBackend::BtrfsSubvolume)
            );
            a_same_size_same_mtime_change_is_caught_on(&live);
        });
        let _ = std::process::Command::new("umount").arg(&mount).status();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    /// As root on Linux: an old copy of the app's volume still loop-mounted
    /// at the target's live path (loop mounts outlive their app) doesn't
    /// stop the switch: it is unmounted and moved aside, image and all, and
    /// the moved copy takes the live path (#657 step 3 review, T3).
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run with make test-linux"]
    fn a_switch_moves_aside_an_old_copy_still_mounted_at_the_live_path() {
        assert!(is_root(), "needs root");
        let dir = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(dir.path().to_path_buf());
        let live = manager
            .create_managed_volume("default", "db", Path::new("/data"), Some("16Mi"))
            .unwrap();
        assert!(super::super::rootfs::is_mountpoint(&live));
        std::fs::write(live.join("stale"), b"old placement\n").unwrap();
        let id = crate::moves::MoveId(4);
        let paths = crate::moves::volume::MovePaths::of(&live, id);
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("ledger"), b"write 1\n").unwrap();
        let manifest = crate::moves::volume::build_manifest(source.path(), id, 1, "/data").unwrap();
        let fetch = |path: &str, offset, len| {
            crate::moves::volume::read_chunk(source.path(), path, offset, len)
        };
        crate::moves::volume::import(&manifest, id, 1, &paths, fetch, |_| false).unwrap();

        let switched = crate::cluster::move_guard::switch_volume(&live, id);
        let _ = std::process::Command::new("umount")
            .arg(&paths.displaced)
            .status();
        assert_eq!(switched, Ok(true));
        assert_eq!(std::fs::read(live.join("ledger")).unwrap(), b"write 1\n");
        assert!(
            loop_image_path(&paths.displaced).is_file(),
            "the old image went aside"
        );
    }

    /// As root on Linux with Btrfs tools: a loop volume moved onto a node
    /// whose volumes directory is Btrfs lands as a subvolume with the same
    /// quota, the kind a new volume of that size gets there, and the next
    /// deploy takes it as provisioned with its data.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
    fn btrfs_a_moved_loop_volume_lands_as_a_subvolume_with_its_quota() {
        assert!(is_root(), "needs root");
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

        let source_dir = tempfile::tempdir().unwrap();
        let source = VolumeManager::new(source_dir.path().to_path_buf());
        let live = source
            .create_managed_volume("default", "db", Path::new("/data"), Some("64Mi"))
            .unwrap();
        let body = || -> Result<(), String> {
            std::fs::write(live.join("ledger"), b"write 1\n").map_err(|e| e.to_string())?;
            source
                .prepare_move_source(&live)
                .map_err(|e| e.to_string())?;
            let (_, size, _) = recorded_volume(&live)
                .map_err(|e| e.to_string())?
                .ok_or("the source has no record")?;
            let id = crate::moves::MoveId(4);
            let manifest = crate::moves::volume::build_manifest(&live, id, 1, "/data")
                .map_err(|e| e.to_string())?
                .shaped(size, None, true);
            let target = VolumeManager::new(mount.clone());
            let moved = mount.join("default/db/data");
            let paths = crate::moves::volume::MovePaths::of(&moved, id);
            let backend = target
                .prepare_move_staging(&paths.staged, Path::new("/data"), size)
                .map_err(|e| e.to_string())?;
            if backend != super::super::btrfs::VolumeBackend::BtrfsSubvolume {
                return Err(format!("staging is {backend:?}"));
            }
            let fetch = |path: &str, offset, len| {
                crate::moves::volume::read_chunk(&live, path, offset, len)
            };
            let receipt = crate::moves::volume::import(&manifest, id, 1, &paths, fetch, |_| false)
                .map_err(|e| e.to_string())?;
            release_move_staging(&paths.staged).map_err(|e| e.to_string())?;
            crate::moves::volume::switch(&paths, id).map_err(|e| e.to_string())?;
            record_moved_volume(&moved, receipt.size_bytes).map_err(|e| e.to_string())?;
            let recorded = recorded_volume(&moved).map_err(|e| e.to_string())?;
            if recorded
                != Some((
                    super::super::btrfs::VolumeBackend::BtrfsSubvolume,
                    size,
                    None,
                ))
            {
                return Err(format!("recorded as {recorded:?}"));
            }
            let path = target
                .create_managed_volume("default", "db", Path::new("/data"), Some("64Mi"))
                .map_err(|e| e.to_string())?;
            let data = std::fs::read(path.join("ledger")).map_err(|e| e.to_string())?;
            if data != b"write 1\n" {
                return Err(format!("data {data:?}"));
            }

            // A cancelled move's staging goes with its qgroup (review T6).
            let cancelled = crate::moves::volume::MovePaths::of(&moved, crate::moves::MoveId(5));
            target
                .prepare_move_staging(&cancelled.staged, Path::new("/data"), size)
                .map_err(|e| e.to_string())?;
            let id = std::process::Command::new("btrfs")
                .args(["inspect-internal", "rootid"])
                .arg(&cancelled.staged)
                .output()
                .map_err(|e| e.to_string())?;
            let qgroup = format!("0/{}", String::from_utf8_lossy(&id.stdout).trim());
            discard_move_staging(&cancelled.staged).map_err(|e| e.to_string())?;
            if cancelled.staged.exists() {
                return Err("the cancelled staging is still there".into());
            }
            let shown = std::process::Command::new("btrfs")
                .args(["qgroup", "show"])
                .arg(&mount)
                .output()
                .map_err(|e| e.to_string())?;
            let listed = String::from_utf8_lossy(&shown.stdout);
            if listed
                .lines()
                .any(|line| line.split_whitespace().next() == Some(qgroup.as_str()))
            {
                return Err(format!("qgroup {qgroup} is left behind:\n{listed}"));
            }
            Ok(())
        };
        let result = body();
        let _ = std::process::Command::new("umount").arg(&live).status();
        let _ = std::process::Command::new("umount").arg(&mount).status();
        result.unwrap();
    }

    /// #657 step 2 review round 3: the owed switch is recorded under the
    /// normalised mount path, and a spec may spell it with a trailing slash
    /// or a doubled one; either spelling still waits for the moved copy
    /// instead of setting it aside and starting empty.
    #[test]
    fn an_owed_switch_holds_whatever_the_mount_paths_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(dir.path().to_path_buf());
        std::fs::create_dir_all(dir.path().join("default/db/data.move-staged-m4")).unwrap();
        crate::moves::serving::record_switches_owed(
            "volume-test-spelling",
            [("default", "db", "/data")],
        );
        for spelling in ["/data/", "//data", "/data//"] {
            let error = manager
                .create_managed_volume("default", "db", Path::new(spelling), None)
                .unwrap_err();
            assert!(
                matches!(error, VolumeError::MovePending(_)),
                "{spelling}: {error}"
            );
        }
        crate::moves::serving::record_switches_owed(
            "volume-test-spelling",
            std::iter::empty::<(&str, &str, &str)>(),
        );
        assert!(dir.path().join("default/db/data.move-staged-m4").exists());
    }

    /// #657 step 2 review round 2, R2S-2: staging no move owes any more (its
    /// cancelled record left the council's window, the replica was placed
    /// elsewhere, or the app was deleted and made again) and no complete
    /// receipt vouches for (here an unreadable one) never blocks a deploy. The new volume is made, and the leftover copy is kept as an
    /// ordinary listed volume, `relish volumes delete` can remove.
    #[test]
    fn leftover_staging_no_move_owes_is_kept_aside_and_the_volume_made() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(dir.path().to_path_buf());
        let app = dir.path().join("default/db");
        std::fs::create_dir_all(app.join("data.move-staged-m4")).unwrap();
        std::fs::write(app.join("data.move-staged-m4/ledger"), b"old\n").unwrap();
        std::fs::write(app.join("data.move-receipt-m4.json"), b"{}").unwrap();

        let path = manager
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        assert_eq!(path, app.join("data"));
        assert!(path.is_dir());
        assert!(!app.join("data.move-staged-m4").exists());
        assert!(!app.join("data.move-receipt-m4.json").exists());
        assert_eq!(
            std::fs::read(app.join("data.move-orphan-m4/ledger")).unwrap(),
            b"old\n",
            "nothing is deleted"
        );
        assert_eq!(
            manager.provisioned_volumes("default", "db"),
            vec!["/data".to_string(), "/data.move-orphan-m4".to_string()]
        );
    }

    /// #657 step 2 review, S2-1: a moved copy switched in and recorded as a
    /// plain directory is taken as provisioned; its data stays.
    #[test]
    fn a_switched_in_copy_recorded_as_plain_keeps_its_data() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(dir.path().to_path_buf());
        let live = dir.path().join("default/db/data");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(live.join("ledger"), b"write 1\n").unwrap();
        record_moved_volume(&live, None).unwrap();
        assert_eq!(
            recorded_backend(&live).unwrap(),
            Some(super::super::btrfs::VolumeBackend::Plain)
        );
        let path = manager
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        assert_eq!(std::fs::read(path.join("ledger")).unwrap(), b"write 1\n");
    }

    /// The same as root on Linux, where a new volume could be made by
    /// another backend: the recorded plain copy is still taken as is.
    #[test]
    #[ignore = "run with make test-linux"]
    fn a_switched_in_copy_keeps_its_data_as_root() {
        assert!(nix::unistd::geteuid().is_root(), "needs root");
        let dir = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(dir.path().to_path_buf());
        let live = dir.path().join("default/db/data");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(live.join("ledger"), b"write 1\n").unwrap();
        record_moved_volume(&live, None).unwrap();
        let path = manager
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        assert_eq!(std::fs::read(path.join("ledger")).unwrap(), b"write 1\n");
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Linux root with mkfs.ext4 and loop devices; run with make test-linux"]
    fn dotted_loop_volumes_keep_independent_data_after_remount() {
        struct MountedVolumes(Vec<PathBuf>);
        impl Drop for MountedVolumes {
            fn drop(&mut self) {
                for path in &self.0 {
                    let _ = std::process::Command::new("umount").arg(path).status();
                }
            }
        }
        assert!(nix::unistd::geteuid().is_root());
        let scratch = tempfile::tempdir().unwrap();
        let vm = VolumeManager::new(scratch.path());
        let first = vm
            .create_managed_volume("default", "db", Path::new("/data.a"), Some("16Mi"))
            .unwrap();
        let mut mounted = MountedVolumes(vec![first.clone()]);
        assert_eq!(
            vm.backend_of(&first),
            Some(super::super::btrfs::VolumeBackend::LoopMount),
            "this regression requires a non-Btrfs filesystem to exercise loop storage"
        );
        std::fs::write(first.join("sentinel"), b"first").unwrap();
        let second_result =
            vm.create_managed_volume("default", "db", Path::new("/data.b"), Some("16Mi"));
        if let Ok(second) = &second_result {
            mounted.0.push(second.clone());
        }
        let result = (|| -> Result<(), VolumeError> {
            let second = second_result
                .as_ref()
                .map_err(|error| VolumeError::CreateFailed {
                    path: "/data.b".into(),
                    reason: error.to_string(),
                })?;
            std::fs::write(second.join("sentinel"), b"second")?;
            assert_eq!(std::fs::read(first.join("sentinel"))?, b"first");
            run_cmd("umount", &[first.to_str().unwrap()]);
            run_cmd("umount", &[second.to_str().unwrap()]);
            let first =
                vm.create_managed_volume("default", "db", Path::new("/data.a"), Some("16Mi"))?;
            let second =
                vm.create_managed_volume("default", "db", Path::new("/data.b"), Some("16Mi"))?;
            assert_eq!(std::fs::read(first.join("sentinel"))?, b"first");
            assert_eq!(std::fs::read(second.join("sentinel"))?, b"second");
            Ok(())
        })();
        result.unwrap();
    }

    #[test]
    fn parse_volume_size_gi() {
        assert_eq!(parse_volume_size("10Gi").unwrap(), 10 * 1024 * 1024 * 1024);
    }

    #[test]
    fn parse_volume_size_mi() {
        assert_eq!(parse_volume_size("512Mi").unwrap(), 512 * 1024 * 1024);
    }

    #[test]
    fn parse_volume_size_invalid() {
        assert!(parse_volume_size("not-a-size").is_err());
    }

    #[test]
    fn create_managed_volume_plain_directory() {
        let dir = tempfile::tempdir().unwrap();
        let vm = VolumeManager::new(dir.path());

        let path = vm
            .create_managed_volume("default", "redis", Path::new("/data"), None)
            .unwrap();

        assert!(path.exists());
        assert!(path.is_dir());
        assert!(path.ends_with("default/redis/data"));
    }

    /// #2412: a volume holds files a container's root owns, set-id ones
    /// included, so other local users can't reach the volumes directory.
    #[test]
    fn the_volumes_directory_is_closed_to_other_local_users() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let volumes = dir.path().join("volumes");
        std::fs::create_dir(&volumes).unwrap();
        std::fs::set_permissions(&volumes, std::fs::Permissions::from_mode(0o755)).unwrap();
        let vm = VolumeManager::new(&volumes);
        vm.create_managed_volume("default", "redis", Path::new("/data"), None)
            .unwrap();
        let mode = std::fs::metadata(&volumes).unwrap().permissions().mode();
        assert_eq!(mode & 0o007, 0, "{mode:o}");
    }

    #[test]
    fn create_managed_volume_rejects_path_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let vm = VolumeManager::new(dir.path());

        let result =
            vm.create_managed_volume("default", "app", Path::new("/../../../etc/cron.d"), None);
        assert!(
            matches!(result, Err(VolumeError::PathTraversal(_))),
            "a `..` mount path must be refused, not provisioned outside volumes_dir"
        );
        // The function returned before touching the filesystem: no namespace
        // subdirectory was created under the volumes directory. (Don't probe
        // the escaped path itself — `<tmp>/../../../etc/cron.d` canonicalises
        // to the host's real /etc/cron.d, which exists on Linux regardless.)
        assert!(!dir.path().join("default").exists());
    }

    #[test]
    fn create_records_backend_in_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let vm = VolumeManager::new(dir.path());

        let path = vm
            .create_managed_volume("default", "redis", Path::new("/data"), None)
            .unwrap();

        assert_eq!(
            vm.backend_of(&path),
            Some(crate::grill::btrfs::VolumeBackend::Plain)
        );
        // The sidecar lives NEXT TO the volume, not inside it — it must
        // not appear as a file in the container's mount.
        assert!(!path.join("data.volume.json").exists());
        assert!(path.with_file_name("data.volume.json").exists());
    }

    #[test]
    fn create_is_idempotent_for_provisioned_volumes() {
        // Instance restarts re-drive startup: a second create must not
        // re-provision (loop mounts would stack; subvolume create
        // would fail) and must not touch the data.
        let dir = tempfile::tempdir().unwrap();
        let vm = VolumeManager::new(dir.path());

        let path = vm
            .create_managed_volume("default", "redis", Path::new("/data"), None)
            .unwrap();
        std::fs::write(path.join("keep-me"), b"data").unwrap();

        let again = vm
            .create_managed_volume("default", "redis", Path::new("/data"), None)
            .unwrap();

        assert_eq!(path, again);
        assert_eq!(std::fs::read(path.join("keep-me")).unwrap(), b"data");
    }

    /// Volume contents are the container's to write. Neither a sidecar
    /// planted inside a volume nor a symlink to another app's directory
    /// may add entries to this app's volume inventory, which snapshots
    /// trust to decide what a request may touch.
    #[cfg(unix)]
    #[test]
    fn provisioned_volumes_ignore_what_the_container_writes() {
        let dir = tempfile::tempdir().unwrap();
        let vm = VolumeManager::new(dir.path());
        let mine = vm
            .create_managed_volume("a", "web", Path::new("/data"), None)
            .unwrap();
        vm.create_managed_volume("b", "db", Path::new("/data"), None)
            .unwrap();

        std::fs::create_dir(mine.join("fake")).unwrap();
        std::fs::write(mine.join("fake.volume.json"), br#"{"schema":1}"#).unwrap();
        std::os::unix::fs::symlink(dir.path(), mine.join("escape")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("b"), dir.path().join("a/web/link")).unwrap();
        // A leftover copy from an interrupted restore holds container data.
        let leftover = dir.path().join("a/web/data.restore-old");
        std::fs::create_dir_all(leftover.join("x")).unwrap();
        std::fs::write(leftover.join("x.volume.json"), br#"{"schema":1}"#).unwrap();

        assert_eq!(
            vm.provisioned_volumes("a", "web"),
            vec!["/data".to_string()]
        );
    }

    #[test]
    fn unenforceable_size_is_refused() {
        assert!(
            !super::is_root(),
            "the unenforced-size test requires a non-root runner"
        );

        let dir = tempfile::tempdir().unwrap();
        let vm = VolumeManager::new(dir.path());

        // Without root (or on macOS) only a plain directory is possible,
        // which can't hold a size limit: refuse rather than warn (#701).
        let error = vm
            .create_managed_volume("default", "redis", Path::new("/data"), Some("10Gi"))
            .unwrap_err();
        assert!(
            matches!(error, VolumeError::SizeUnenforceable { .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains("10Gi"), "{error}");
        assert!(
            !dir.path().join("default/redis/data").exists(),
            "a refused volume must not be provisioned"
        );
    }

    #[test]
    fn changing_size_of_existing_volume_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let vm = VolumeManager::new(dir.path());
        vm.create_managed_volume("default", "redis", Path::new("/data"), None)
            .unwrap();

        // Resizing is a separate feature; an existing volume keeps the
        // size it was created with, so a changed `size` is refused (#701).
        let error = vm
            .create_managed_volume("default", "redis", Path::new("/data"), Some("10Gi"))
            .unwrap_err();
        assert!(
            matches!(error, VolumeError::SizeChanged { .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains("/data"), "{error}");

        // The size it was created with is still accepted.
        vm.create_managed_volume("default", "redis", Path::new("/data"), None)
            .unwrap();
    }

    fn mapped(container: u32) -> VolumeOwner {
        let host = crate::grill::userns::host_id(container).unwrap();
        VolumeOwner {
            uid: host,
            gid: host,
        }
    }

    const HOST_ROOT: VolumeOwner = VolumeOwner { uid: 0, gid: 0 };

    #[test]
    fn a_fresh_volume_is_handed_to_the_container_user() {
        // Just provisioned: owned by the node's root, never handed over.
        assert_eq!(
            plan_ownership(None, HOST_ROOT, mapped(999)),
            OwnershipPlan::HandOver
        );
    }

    #[test]
    fn a_populated_volume_of_the_same_user_is_left_alone() {
        // Redis: handed to image root, whose entrypoint then chowned /data
        // to redis (999). Re-chowning to root on every start would fight it.
        assert_eq!(
            plan_ownership(Some(mapped(0)), mapped(999), mapped(0)),
            OwnershipPlan::Keep
        );
        assert_eq!(
            plan_ownership(Some(mapped(999)), mapped(999), mapped(999)),
            OwnershipPlan::Keep
        );
    }

    #[test]
    fn a_changed_container_user_rehomes_the_previous_users_files() {
        assert_eq!(
            plan_ownership(Some(mapped(1000)), mapped(1000), mapped(2000)),
            OwnershipPlan::Rehome { from: mapped(1000) }
        );
    }

    #[test]
    fn a_root_outside_the_container_range_is_handed_over_again() {
        // A snapshot restored from before the first mount, or a host-side
        // chown: the recorded owner no longer describes the tree.
        assert_eq!(
            plan_ownership(Some(mapped(999)), HOST_ROOT, mapped(999)),
            OwnershipPlan::HandOver
        );
        let half_mapped = VolumeOwner {
            uid: mapped(999).uid,
            gid: 0,
        };
        assert_eq!(
            plan_ownership(Some(mapped(999)), half_mapped, mapped(999)),
            OwnershipPlan::HandOver
        );
    }

    /// Who this test process is: the only owner an unprivileged test can
    /// hand a volume to, which still runs the whole hand-over.
    fn me(path: &Path) -> VolumeOwner {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(path).unwrap();
        VolumeOwner {
            uid: metadata.uid(),
            gid: metadata.gid(),
        }
    }

    fn mode_of(path: &Path) -> u32 {
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(path).unwrap().permissions())
            & 0o7777
    }

    /// A provisioning record copied beside a host directory doesn't make
    /// it a managed volume: only a path below the volumes directory is.
    #[test]
    fn a_directory_outside_the_volumes_directory_is_never_handed_over() {
        let dir = tempfile::tempdir().unwrap();
        let vm = VolumeManager::new(dir.path().join("volumes"));
        let managed = vm
            .create_managed_volume("default", "app", Path::new("/data"), None)
            .unwrap();
        let host = dir.path().join("srv");
        std::fs::create_dir(&host).unwrap();
        std::fs::set_permissions(&host, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        std::fs::copy(
            VolumeManager::sidecar_path(&managed),
            VolumeManager::sidecar_path(&host),
        )
        .unwrap();

        let result = hand_to_container_user(vm.volumes_dir(), &host, me(&host));

        assert!(result.is_err(), "handed over a host directory: {result:?}");
        assert_eq!(mode_of(&host), 0o700);
    }

    /// v1 of an app owns `/data`, and its container plants `/data/sub ->
    /// <host dir>`. v2 asks for `/data/sub/etc`. Resolving that path must
    /// not follow the container's symlink out of the volume.
    #[cfg(unix)]
    #[test]
    fn a_volume_under_an_older_volume_is_refused_and_its_symlink_never_followed() {
        let dir = tempfile::tempdir().unwrap();
        let host = tempfile::tempdir().unwrap();
        let vm = VolumeManager::new(dir.path());
        let data = vm
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        std::os::unix::fs::symlink(host.path(), data.join("sub")).unwrap();

        let result = vm.create_managed_volume("default", "db", Path::new("/data/sub/etc"), None);

        assert!(result.is_err(), "provisioned through a symlink: {result:?}");
        assert!(!host.path().join("etc").exists());
        assert!(!host.path().join("etc.volume.json").exists());
    }

    /// Without any symlink, a path inside an older volume is still the
    /// older container's to rearrange, so it can't hold a new volume.
    #[test]
    fn a_volume_inside_an_older_volume_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let vm = VolumeManager::new(dir.path());
        let data = vm
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        std::fs::create_dir(data.join("sub")).unwrap();

        let result = vm.create_managed_volume("default", "db", Path::new("/data/sub"), None);

        assert!(result.is_err(), "nested a volume: {result:?}");
        assert!(!data.join("sub.volume.json").exists());
    }

    /// The reverse nesting: a new `/data` would hand the older `/data/sub`
    /// volume, its provisioning record included, to the new container.
    #[test]
    fn a_volume_over_an_older_volume_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let vm = VolumeManager::new(dir.path());
        vm.create_managed_volume("default", "db", Path::new("/data/sub"), None)
            .unwrap();

        let result = vm.create_managed_volume("default", "db", Path::new("/data"), None);

        assert!(result.is_err(), "nested a volume: {result:?}");
        assert!(!dir.path().join("default/db/data.volume.json").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_anywhere_on_the_volume_path_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let host = tempfile::tempdir().unwrap();
        let vm = VolumeManager::new(dir.path());
        std::fs::create_dir_all(dir.path().join("default/db")).unwrap();
        std::os::unix::fs::symlink(host.path(), dir.path().join("default/db/parent")).unwrap();
        std::os::unix::fs::symlink(host.path(), dir.path().join("default/db/leaf")).unwrap();
        std::os::unix::fs::symlink(host.path(), dir.path().join("linked")).unwrap();

        for (namespace, mount) in [
            ("default", "/parent/data"),
            ("default", "/leaf"),
            ("linked", "/data"),
        ] {
            let result = vm.create_managed_volume(namespace, "db", Path::new(mount), None);
            assert!(result.is_err(), "{namespace} {mount}: {result:?}");
        }
        assert_eq!(std::fs::read_dir(host.path()).unwrap().count(), 0);
        assert!(!dir.path().join("default/db/leaf.volume.json").exists());
    }

    /// A volume reached through a symlink isn't handed over, even when
    /// the path below it is a real, provisioned volume.
    #[cfg(unix)]
    #[test]
    fn hand_over_refuses_a_volume_reached_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let vm = VolumeManager::new(dir.path());
        let data = vm
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        std::fs::set_permissions(&data, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        std::os::unix::fs::symlink(
            dir.path().join("default/db"),
            dir.path().join("default/alias"),
        )
        .unwrap();

        let result = hand_to_container_user(
            vm.volumes_dir(),
            &dir.path().join("default/alias/data"),
            me(&data),
        );

        assert!(result.is_err(), "followed a symlink: {result:?}");
        assert_eq!(mode_of(&data), 0o700);
    }

    /// A torn or hand-edited record must never read as "not provisioned":
    /// provisioning again formats a loop image that still holds data.
    #[test]
    fn an_unreadable_volume_record_is_an_error_not_a_new_volume() {
        for torn in [&b""[..], &b"{\"schema\":1,\"back"[..]] {
            let dir = tempfile::tempdir().unwrap();
            let vm = VolumeManager::new(dir.path());
            let data = vm
                .create_managed_volume("default", "db", Path::new("/data"), None)
                .unwrap();
            std::fs::write(data.join("rows"), b"keep").unwrap();
            let record = VolumeManager::sidecar_path(&data);
            std::fs::write(&record, torn).unwrap();

            let result = vm.create_managed_volume("default", "db", Path::new("/data"), None);

            assert!(
                matches!(result, Err(VolumeError::UnreadableRecord { .. })),
                "{result:?}"
            );
            assert_eq!(std::fs::read(&record).unwrap(), torn, "record rewritten");
            assert_eq!(std::fs::read(data.join("rows")).unwrap(), b"keep");
            assert!(
                hand_to_container_user(vm.volumes_dir(), &data, me(&data)).is_err(),
                "handed over a volume with a torn record"
            );
        }
    }

    #[test]
    fn an_existing_loop_image_is_never_claimed_again() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("data.img");
        std::fs::write(&image, b"an ext4 filesystem full of rows").unwrap();

        assert!(claim_loop_image(&image).is_err());
        assert_eq!(
            std::fs::read(&image).unwrap(),
            b"an ext4 filesystem full of rows"
        );

        let fresh = dir.path().join("fresh.img");
        claim_loop_image(&fresh).unwrap();
        assert_eq!(std::fs::metadata(&fresh).unwrap().len(), 0);
    }

    /// A blank image with no record (what a crash between claiming and
    /// formatting leaves) holds no filesystem, so claiming it again is
    /// safe, and refusing it would leave the volume stuck for good.
    #[test]
    fn a_blank_image_with_no_record_is_claimed_again() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("data.img");
        std::fs::File::create(&image)
            .unwrap()
            .set_len(2 * 1024 * 1024)
            .unwrap();

        claim_loop_image(&image).unwrap();

        assert_eq!(std::fs::metadata(&image).unwrap().len(), 0);
    }

    /// The volumes directory itself is the operator's choice, and a
    /// symlink there (say `/var/lib/reliaburger` on another disk) is
    /// trusted. Only the path below it is resolved without symlinks.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_volumes_root_is_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("disk");
        std::fs::create_dir(&real).unwrap();
        let root = dir.path().join("volumes");
        std::os::unix::fs::symlink(&real, &root).unwrap();
        let vm = VolumeManager::new(&root);

        let data = vm
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        std::fs::set_permissions(&data, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        let plan = hand_to_container_user(&root, &data, me(&data)).unwrap();

        assert_eq!(plan, OwnershipPlan::HandOver);
        assert!(real.join("default/db/data").is_dir());
        assert_eq!(mode_of(&data), 0o755);
    }

    /// A first provisioning that fails part-way removes the image it made
    /// (unmounting it first if it got that far), so the next start can
    /// provision the volume, rather than finding an image with no record
    /// and refusing it for good.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Linux root with mkfs.ext4 and loop devices; run with make test-linux"]
    fn a_failed_first_loop_provisioning_can_be_retried() {
        assert!(nix::unistd::geteuid().is_root());
        for step in [LoopStep::Format, LoopStep::Mounted, LoopStep::Record] {
            let scratch = tempfile::tempdir().unwrap();
            let mut vm = VolumeManager::new(scratch.path());
            vm.loop_fault = Some(match step {
                LoopStep::Format => |step| step == LoopStep::Format,
                LoopStep::Mounted => |step| step == LoopStep::Mounted,
                LoopStep::Record => |step| step == LoopStep::Record,
            });
            let path = scratch.path().join("default/db/data");

            let failed =
                vm.create_managed_volume("default", "db", Path::new("/data"), Some("16Mi"));

            assert!(failed.is_err(), "{step:?}: {failed:?}");
            assert!(
                !super::super::rootfs::is_mountpoint(&path),
                "{step:?}: left mounted"
            );
            assert!(!loop_image_path(&path).exists(), "{step:?}: image left");
            vm.loop_fault = None;
            let again = vm.create_managed_volume("default", "db", Path::new("/data"), Some("16Mi"));
            let mounted = super::super::rootfs::is_mountpoint(&path);
            let _ = std::process::Command::new("umount").arg(&path).status();
            assert_eq!(again.unwrap(), path, "{step:?}");
            assert!(mounted, "{step:?}: retry didn't mount");
        }
    }

    #[test]
    fn only_a_blank_image_may_be_formatted() {
        let dir = tempfile::tempdir().unwrap();
        let blank = dir.path().join("blank.img");
        let file = std::fs::File::create(&blank).unwrap();
        file.set_len(4 * 1024 * 1024).unwrap();
        refuse_formatted_image(&blank).unwrap();

        // ext4's magic number, where its superblock keeps it.
        let formatted = dir.path().join("formatted.img");
        let mut bytes = vec![0u8; 4096];
        bytes[1080] = 0x53;
        bytes[1081] = 0xef;
        std::fs::write(&formatted, bytes).unwrap();
        assert!(refuse_formatted_image(&formatted).is_err());
    }

    /// A loop volume whose record is gone (lost in a power cut) keeps its
    /// data: provisioning again refuses rather than formatting the image.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Linux root with mkfs.ext4 and loop devices; run with make test-linux"]
    fn a_loop_image_without_its_record_is_never_formatted() {
        assert!(nix::unistd::geteuid().is_root());
        let scratch = tempfile::tempdir().unwrap();
        let vm = VolumeManager::new(scratch.path());
        let path = vm
            .create_managed_volume("default", "db", Path::new("/data"), Some("16Mi"))
            .unwrap();
        assert_eq!(
            vm.backend_of(&path),
            Some(crate::grill::btrfs::VolumeBackend::LoopMount)
        );
        std::fs::write(path.join("acknowledged"), b"36318").unwrap();
        run_cmd("umount", &[path.to_str().unwrap()]);
        std::fs::remove_file(VolumeManager::sidecar_path(&path)).unwrap();

        let again = vm.create_managed_volume("default", "db", Path::new("/data"), Some("16Mi"));
        assert!(again.is_err(), "provisioned over a live image: {again:?}");

        let image = loop_image_path(&path);
        run_cmd(
            "mount",
            &[
                "-o",
                "loop",
                image.to_str().unwrap(),
                path.to_str().unwrap(),
            ],
        );
        let data = std::fs::read(path.join("acknowledged"));
        let _ = std::process::Command::new("umount").arg(&path).status();
        assert_eq!(data.unwrap(), b"36318");
    }

    #[test]
    fn handing_over_records_the_owner_and_opens_the_root() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        let vm = VolumeManager::new(dir.path());
        let path = vm
            .create_managed_volume("default", "redis", Path::new("/data"), None)
            .unwrap();
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        std::fs::create_dir(path.join("nested")).unwrap();
        std::fs::write(path.join("nested/file"), b"x").unwrap();
        // Without root the only owner we can hand to is ourselves. That
        // still runs the whole hand-over, because our uid is outside the
        // container range.
        let me = std::fs::metadata(&path).unwrap();
        let me = VolumeOwner {
            uid: me.uid(),
            gid: me.gid(),
        };

        let plan = hand_to_container_user(vm.volumes_dir(), &path, me).unwrap();

        assert_eq!(plan, OwnershipPlan::HandOver);
        assert_eq!(read_sidecar(&path).unwrap().unwrap().owner, Some(me));
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(&path).unwrap().permissions(),
        );
        assert_eq!(mode & 0o777, 0o755);
        assert_eq!(std::fs::read(path.join("nested/file")).unwrap(), b"x");
        // Provisioning again (every instance start) keeps the record.
        vm.create_managed_volume("default", "redis", Path::new("/data"), None)
            .unwrap();
        assert_eq!(read_sidecar(&path).unwrap().unwrap().owner, Some(me));
        assert_eq!(
            vm.backend_of(&path),
            Some(crate::grill::btrfs::VolumeBackend::Plain)
        );
    }

    #[test]
    fn container_writes_need_ownership_group_or_world_write() {
        let redis = mapped(999);
        // Host root's 0755 directory: nobody in the container can write.
        assert!(!container_can_write(HOST_ROOT, 0o755, redis));
        assert!(!container_can_write(HOST_ROOT, 0o755, mapped(0)));
        assert!(container_can_write(redis, 0o755, redis));
        assert!(!container_can_write(redis, 0o555, redis));
        assert!(container_can_write(
            VolumeOwner {
                uid: 0,
                gid: redis.gid
            },
            0o775,
            redis
        ));
        assert!(container_can_write(HOST_ROOT, 0o1777, redis));
        // Container root overrides permissions on files the namespace maps.
        assert!(container_can_write(redis, 0o700, mapped(0)));
    }

    #[test]
    fn check_usage_empty_dir() {
        let dir = tempfile::tempdir().unwrap();
        let usage = VolumeManager::check_usage(dir.path()).unwrap();
        assert_eq!(usage, 0);
    }

    #[test]
    fn check_usage_with_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file1.txt"), "hello").unwrap();
        std::fs::write(dir.path().join("file2.txt"), "world!").unwrap();

        let usage = VolumeManager::check_usage(dir.path()).unwrap();
        assert_eq!(usage, 11); // 5 + 6 bytes
    }

    #[test]
    fn check_usage_nested_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("subdir");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("nested.txt"), "abc").unwrap();

        let usage = VolumeManager::check_usage(dir.path()).unwrap();
        assert_eq!(usage, 3);
    }

    // -- Btrfs integration (Linux, root, RELIABURGER_BTRFS_TESTS=1) ------

    #[cfg(target_os = "linux")]
    fn run_cmd(program: &str, args: &[&str]) {
        let status = std::process::Command::new(program)
            .args(args)
            .status()
            .unwrap_or_else(|e| panic!("{program} failed to run: {e}"));
        assert!(status.success(), "{program} {args:?} failed");
    }

    #[cfg(target_os = "linux")]
    fn owner_of(path: &Path) -> VolumeOwner {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(path).unwrap();
        VolumeOwner {
            uid: metadata.uid(),
            gid: metadata.gid(),
        }
    }

    /// A changed container user takes over only what the previous one
    /// owned, and a symlink the container planted is never followed.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Linux root; run with make test-linux"]
    fn rehoming_moves_only_the_previous_users_files_and_never_follows_symlinks() {
        assert!(is_root(), "chowning into the container range needs root");
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::write(&outside, b"host file").unwrap();
        let vm = VolumeManager::new(dir.path().join("volumes"));
        let path = vm
            .create_managed_volume("default", "app", Path::new("/data"), None)
            .unwrap();
        std::fs::create_dir(path.join("sub")).unwrap();
        std::fs::write(path.join("sub/mine"), b"x").unwrap();

        let plan = hand_to_container_user(vm.volumes_dir(), &path, mapped(0)).unwrap();
        assert_eq!(plan, OwnershipPlan::HandOver);
        assert_eq!(owner_of(&path.join("sub/mine")), mapped(0));
        // What the entrypoint would do: give a file to a service user,
        // and plant links out of the volume.
        let container_made = |name: &str, owner: VolumeOwner| {
            std::os::unix::fs::lchown(path.join(name), Some(owner.uid), Some(owner.gid)).unwrap();
        };
        std::fs::write(path.join("service"), b"y").unwrap();
        container_made(
            "service",
            VolumeOwner {
                uid: mapped(999).uid,
                gid: mapped(0).gid,
            },
        );
        std::os::unix::fs::symlink(&outside, path.join("link")).unwrap();
        container_made("link", mapped(0));
        std::os::unix::fs::symlink(dir.path(), path.join("dirlink")).unwrap();
        container_made("dirlink", mapped(0));

        assert_eq!(
            hand_to_container_user(vm.volumes_dir(), &path, mapped(0)).unwrap(),
            OwnershipPlan::Keep
        );
        assert_eq!(owner_of(&path.join("service")).uid, mapped(999).uid);

        let plan = hand_to_container_user(vm.volumes_dir(), &path, mapped(1000)).unwrap();
        assert_eq!(plan, OwnershipPlan::Rehome { from: mapped(0) });
        assert_eq!(owner_of(&path), mapped(1000));
        assert_eq!(owner_of(&path.join("sub/mine")), mapped(1000));
        assert_eq!(
            owner_of(&path.join("service")),
            VolumeOwner {
                uid: mapped(999).uid,
                gid: mapped(1000).gid
            },
            "the service user's file keeps its user"
        );
        assert_eq!(owner_of(&path.join("link")), mapped(1000));
        assert_eq!(owner_of(&outside), HOST_ROOT, "symlink target untouched");
        assert_eq!(
            owner_of(dir.path()),
            HOST_ROOT,
            "linked directory untouched"
        );
        assert_eq!(
            read_sidecar(&path).unwrap().unwrap().owner,
            Some(mapped(1000))
        );
    }

    /// Move default/db's `/data` from `source` to `target` as a cold move
    /// does: the source's manifest from its record (as
    /// `bun::api::moves::build_manifests` makes it), the target's import into
    /// a staging made as it makes a volume, the switch, and the first start's
    /// provisioning. The path the container mounts.
    #[cfg(target_os = "linux")]
    fn cold_moved(
        source: &VolumeManager,
        target: &VolumeManager,
        id: u64,
        size: Option<&str>,
    ) -> PathBuf {
        let id = crate::moves::MoveId(id);
        let live = source.volumes_dir().join("default/db/data");
        source.prepare_move_source(&live).unwrap();
        let (backend, size_bytes, owner) = recorded_volume(&live).unwrap().unwrap();
        let manifest = crate::moves::volume::build_manifest(&live, id, 2, "/data")
            .unwrap()
            .shaped(
                size_bytes,
                owner,
                backend == super::super::btrfs::VolumeBackend::LoopMount,
            );
        let moved = target.volumes_dir().join("default/db/data");
        let paths = crate::moves::volume::MovePaths::of(&moved, id);
        target
            .prepare_move_staging(&paths.staged, Path::new("/data"), size_bytes)
            .unwrap();
        let fetch =
            |path: &str, offset, len| crate::moves::volume::read_chunk(&live, path, offset, len);
        crate::moves::volume::import(&manifest, id, 2, &paths, fetch, |_| false).unwrap();
        assert!(crate::cluster::move_guard::switch_volume(&moved, id).unwrap());
        target
            .create_managed_volume("default", "db", Path::new("/data"), size)
            .unwrap()
    }

    /// #3329, as root on Linux: a moved volume whose files an entrypoint
    /// gave to a service user (its root too, at mode 0700, as PostgreSQL's
    /// does) keeps every owner and its root's mode through the target's
    /// first start, for a plain and a loop volume. A volume never handed
    /// over before the move is still handed over on its first start.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Linux root with mkfs.ext4 and loop devices; run with make test-linux"]
    fn a_cold_moved_volume_keeps_its_files_owners_through_the_first_start() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        assert!(is_root(), "chowning into the container range needs root");
        let mode_of = |path: &Path| std::fs::symlink_metadata(path).unwrap().mode() & 0o7777;

        for size in [None, Some("64Mi")] {
            let source_dir = tempfile::tempdir().unwrap();
            let source = VolumeManager::new(source_dir.path());
            let live = source
                .create_managed_volume("default", "db", Path::new("/data"), size)
                .unwrap();
            std::fs::create_dir(live.join("base")).unwrap();
            std::fs::write(live.join("base/rows"), b"1").unwrap();
            std::fs::write(live.join("config"), b"2").unwrap();
            assert_eq!(
                hand_to_container_user(source.volumes_dir(), &live, mapped(0)).unwrap(),
                OwnershipPlan::HandOver
            );
            // What PostgreSQL's entrypoint does: the data directory and its
            // files go to its service user, the root to mode 0700. One file
            // stays the image user's.
            let service = mapped(999);
            for path in [live.clone(), live.join("base"), live.join("base/rows")] {
                std::os::unix::fs::lchown(&path, Some(service.uid), Some(service.gid)).unwrap();
            }
            std::fs::set_permissions(&live, std::fs::Permissions::from_mode(0o700)).unwrap();

            let target_dir = tempfile::tempdir().unwrap();
            let target = VolumeManager::new(target_dir.path());
            let arrived = cold_moved(&source, &target, 4, size);
            let plan = hand_to_container_user(target.volumes_dir(), &arrived, mapped(0));
            let kept = (
                owner_of(&arrived),
                mode_of(&arrived),
                owner_of(&arrived.join("base/rows")),
                owner_of(&arrived.join("config")),
            );
            if size.is_some() {
                let _ = std::process::Command::new("umount").arg(&arrived).status();
                let _ = std::process::Command::new("umount").arg(&live).status();
            }
            assert_eq!(plan.unwrap(), OwnershipPlan::Keep, "size {size:?}");
            assert_eq!(kept, (service, 0o700, service, mapped(0)), "size {size:?}");
        }

        // Never handed over on the source: the first start hands it over.
        let source_dir = tempfile::tempdir().unwrap();
        let source = VolumeManager::new(source_dir.path());
        let live = source
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        std::fs::write(live.join("seed"), b"3").unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let target = VolumeManager::new(target_dir.path());
        let arrived = cold_moved(&source, &target, 5, None);
        assert_eq!(
            hand_to_container_user(target.volumes_dir(), &arrived, mapped(0)).unwrap(),
            OwnershipPlan::HandOver
        );
        assert_eq!(owner_of(&arrived.join("seed")), mapped(0));
        assert_eq!(mode_of(&arrived), 0o755);
    }

    /// Btrfs snapshots carry ownership with the data, and the sidecar
    /// survives a restore, so a restored volume needs no second hand-over.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
    fn a_restored_btrfs_volume_keeps_its_container_ownership() {
        assert!(
            std::env::var("RELIABURGER_BTRFS_TESTS").is_ok(),
            "set RELIABURGER_BTRFS_TESTS=1 after provisioning Btrfs tools and root access"
        );
        let scratch = tempfile::tempdir().unwrap();
        let img = scratch.path().join("btrfs.img");
        let mount = scratch.path().join("mnt");
        std::fs::create_dir_all(&mount).unwrap();
        run_cmd("truncate", &["-s", "1G", img.to_str().unwrap()]);
        run_cmd("mkfs.btrfs", &["-q", img.to_str().unwrap()]);
        run_cmd(
            "mount",
            &["-o", "loop", img.to_str().unwrap(), mount.to_str().unwrap()],
        );

        let body = || -> Result<(), String> {
            let vm = VolumeManager::new(&mount);
            let live = vm
                .create_managed_volume("default", "db", Path::new("/data"), None)
                .map_err(|e| format!("create: {e}"))?;
            if vm.backend_of(&live) != Some(crate::grill::btrfs::VolumeBackend::BtrfsSubvolume) {
                return Err("expected the btrfs subvolume backend".to_string());
            }
            hand_to_container_user(vm.volumes_dir(), &live, mapped(0))
                .map_err(|e| e.to_string())?;
            std::fs::write(live.join("state"), b"v1").map_err(|e| e.to_string())?;
            std::os::unix::fs::lchown(live.join("state"), Some(mapped(999).uid), None)
                .map_err(|e| e.to_string())?;
            let snapshots = crate::grill::snapshot::SnapshotManager::new(&mount);
            let meta = snapshots
                .create("default", "db", "/data", None, std::time::SystemTime::now())
                .map_err(|e| format!("snapshot: {e}"))?;
            std::fs::write(live.join("state"), b"garbage").map_err(|e| e.to_string())?;
            snapshots
                .restore("default", "db", &meta.name, None)
                .map_err(|e| format!("restore: {e}"))?;

            let plan = hand_to_container_user(vm.volumes_dir(), &live, mapped(0))
                .map_err(|e| e.to_string())?;
            if plan != OwnershipPlan::Keep {
                return Err(format!("restored volume re-planned as {plan:?}"));
            }
            if owner_of(&live) != mapped(0) || owner_of(&live.join("state")).uid != mapped(999).uid
            {
                return Err("restore lost the container ownership".to_string());
            }
            Ok(())
        };
        let result = body();

        let _ = std::process::Command::new("umount").arg(&mount).status();
        result.unwrap();
    }

    /// Roadmap (Phase 12): writing beyond a Btrfs qgroup quota fails.
    /// The test provisions its own loopback btrfs filesystem — no
    /// assumptions about the host's disks.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Linux root with mkfs.ext4 and loop devices; run with make test-linux"]
    fn loop_volume_is_mounted_again_after_a_reboot() {
        assert!(nix::unistd::geteuid().is_root());
        let scratch = tempfile::tempdir().unwrap();
        let vm = VolumeManager::new(scratch.path());
        let path = vm
            .create_managed_volume("default", "db", Path::new("/data"), Some("16Mi"))
            .unwrap();
        assert_eq!(
            vm.backend_of(&path),
            Some(crate::grill::btrfs::VolumeBackend::LoopMount)
        );
        // Images like Redis and Postgres expect a new volume to be empty.
        assert_eq!(std::fs::read_dir(&path).unwrap().count(), 0);
        std::fs::write(path.join("acknowledged"), b"36318").unwrap();
        // What a reboot leaves behind: the image, unmounted.
        run_cmd("umount", &[path.to_str().unwrap()]);
        assert!(!path.join("acknowledged").exists());

        let again = vm
            .create_managed_volume("default", "db", Path::new("/data"), Some("16Mi"))
            .unwrap();
        let data = std::fs::read(again.join("acknowledged"));
        let _ = std::process::Command::new("umount").arg(&again).status();
        assert_eq!(data.unwrap(), b"36318");
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
    fn btrfs_quota_blocks_writes_beyond_limit() {
        assert!(
            std::env::var("RELIABURGER_BTRFS_TESTS").is_ok(),
            "set RELIABURGER_BTRFS_TESTS=1 after provisioning Btrfs tools and root access"
        );

        let scratch = tempfile::tempdir().unwrap();
        let img = scratch.path().join("btrfs.img");
        let mount = scratch.path().join("mnt");
        std::fs::create_dir_all(&mount).unwrap();
        run_cmd("truncate", &["-s", "1G", img.to_str().unwrap()]);
        run_cmd("mkfs.btrfs", &["-q", img.to_str().unwrap()]);
        run_cmd(
            "mount",
            &["-o", "loop", img.to_str().unwrap(), mount.to_str().unwrap()],
        );

        // Body as a closure so the unmount always runs.
        let body = || -> Result<(), String> {
            let vm = VolumeManager::new(&mount);
            let path = vm
                .create_managed_volume("default", "db", Path::new("/data"), Some("10Mi"))
                .map_err(|e| format!("create: {e}"))?;
            if vm.backend_of(&path) != Some(crate::grill::btrfs::VolumeBackend::BtrfsSubvolume) {
                return Err("expected the btrfs subvolume backend".to_string());
            }

            // 11 MiB into a 10 MiB qgroup. Buffered writes can defer
            // enforcement, so the sync must also be checked.
            use std::io::Write;
            let attempt = (|| -> std::io::Result<()> {
                let mut file = std::fs::File::create(path.join("too-big"))?;
                file.write_all(&vec![7u8; 11 * 1024 * 1024])?;
                file.sync_all()
            })();
            if attempt.is_ok() {
                return Err("write beyond the quota unexpectedly succeeded".to_string());
            }
            Ok(())
        };
        let result = body();

        let _ = std::process::Command::new("umount").arg(&mount).status();
        result.unwrap();
    }
}
