//! Host-path mount sources, pinned to the directory or file the node approved
//! (#2644).
//!
//! The node's host-path policy ([`crate::bun::host_paths`]) resolves every
//! `source` and checks the resolved path, and the OCI spec names that path.
//! runc mounts by name, though, and it does so later: after the image pull,
//! and again on every restart. Anyone who can write under a listed prefix
//! could replace a directory on the approved path with a symlink in between,
//! and the kernel would follow it to another app's volume or the node's own
//! files.
//!
//! So just before rootful runc starts, the node opens each approved source
//! one component at a time, never following a symlink, bind-mounts what it
//! opened onto a staging point inside the bundle (`host-paths/<n>`, which
//! only root can write), and rewrites that mount's source in `config.json`
//! to the staging point. runc's mount by name then lands on the object the
//! node opened. Once runc has the container running, the staging points are
//! detached: the container's own mount is a separate copy. A source that has
//! become a symlink since the check fails the start instead.
//!
//! runc can't take the open descriptor itself: it mounts from a new mount
//! namespace, and the kernel refuses to bind a mount that belongs to
//! another namespace, which is what `/proc/<pid>/fd/<n>` of the node's
//! descriptor resolves to.

#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use nix::errno::Errno;
use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{Mode, SFlag, fstat};

/// Why a host-path source couldn't be pinned for a launch.
#[derive(Debug, thiserror::Error)]
pub enum PinError {
    /// The approved path should be absolute with no `..`; anything else
    /// never came from the policy.
    #[error("host path {path:?} isn't an absolute path without '..' components")]
    NotPlain { path: PathBuf },
    /// A component couldn't be opened without following a symlink: it is
    /// one now, or it is missing, or it isn't a directory any more.
    #[error(
        "host path {path:?} can't be opened without following a symlink, so it may not be \
         the path the node approved: {cause}"
    )]
    Open { path: PathBuf, cause: Errno },
    /// The last component is a symlink now.
    #[error("host path {path:?} is a symlink now, not the path the node approved")]
    Symlink { path: PathBuf },
    /// A staging point couldn't be made or mounted.
    #[error("failed to stage host path at {path:?}: {reason}")]
    Stage { path: PathBuf, reason: String },
    /// The bundle's `config.json` couldn't be read, parsed or written back.
    #[error("failed to stage host paths in config.json: {reason}")]
    Spec { reason: String },
}

/// `O_PATH` opens a reference to the object without asking for read
/// access, so a directory or file the node may not read can still be
/// pinned. Other Unixes, where only the unit tests run, read-open instead.
#[cfg(target_os = "linux")]
const REFERENCE: OFlag = OFlag::O_PATH;
#[cfg(not(target_os = "linux"))]
const REFERENCE: OFlag = OFlag::O_RDONLY;

/// Open `path` one component at a time from `/`, never following a
/// symlink.
///
/// Every component but the last must be a real directory, and the last
/// mustn't be a symlink. The descriptor that comes back refers to the
/// object at `path` as it is now, and keeps referring to it whatever is
/// renamed or replaced afterwards.
pub fn open_without_symlinks(path: &Path) -> Result<OwnedFd, PinError> {
    let not_plain = || PinError::NotPlain {
        path: path.to_path_buf(),
    };
    if !path.is_absolute() {
        return Err(not_plain());
    }
    let mut names = Vec::new();
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => names.push(name),
            Component::ParentDir | Component::CurDir | Component::Prefix(_) => {
                return Err(not_plain());
            }
        }
    }
    let failed = |cause| PinError::Open {
        path: path.to_path_buf(),
        cause,
    };
    let directory = REFERENCE | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let mut current = open("/", directory, Mode::empty()).map_err(failed)?;
    let last = names.len().saturating_sub(1);
    for (index, name) in names.iter().enumerate() {
        // O_NOFOLLOW refuses a symlink in the last place; O_DIRECTORY makes
        // every earlier component a real directory too.
        let mut flags = REFERENCE | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        if index < last {
            flags |= OFlag::O_DIRECTORY;
        }
        current = openat(&current, *name, flags, Mode::empty()).map_err(failed)?;
    }
    // O_PATH | O_NOFOLLOW on a symlink opens the link itself rather than
    // failing, so look at what was opened.
    let kind = fstat(&current).map_err(failed)?.st_mode & SFlag::S_IFMT.bits();
    if kind == SFlag::S_IFLNK.bits() {
        return Err(PinError::Symlink {
            path: path.to_path_buf(),
        });
    }
    Ok(current)
}

/// The staging points a rewritten `config.json` names, each a bind mount of
/// an approved host path. Keep this alive until runc has mounted them:
/// dropping it detaches them, and the bundle's `host-paths` directory is
/// left holding empty mount points.
#[derive(Debug, Default)]
pub struct StagedSources {
    mountpoints: Vec<PathBuf>,
}

impl StagedSources {
    /// The staging points, in mount order.
    pub fn mountpoints(&self) -> &[PathBuf] {
        &self.mountpoints
    }
}

impl Drop for StagedSources {
    fn drop(&mut self) {
        for mountpoint in &self.mountpoints {
            if let Err(error) = detach(mountpoint) {
                crate::diag!(
                    "warning: failed to detach host path staging point {}: {error}",
                    mountpoint.display()
                );
            }
        }
    }
}

/// Where a bundle's staging points live.
pub const STAGING_DIR: &str = "host-paths";

/// Stage every bind mount in `config` (an OCI `config.json`) whose source is
/// one of `sources`, the host paths the node approved: open it without
/// following symlinks, hand the descriptor to `bind` with a staging point in
/// `staging`, and rewrite the mount's source to that point.
///
/// The node's own bind mounts (managed volumes, inline config files, the
/// identity directory, `resolv.conf`) keep their names. Either every host
/// path is staged or none is: a failure drops (and detaches) what was
/// staged before it, and leaves `config` unchanged.
pub fn stage_sources<F>(
    config: &mut serde_json::Value,
    sources: &[PathBuf],
    staging: &Path,
    mut bind: F,
) -> Result<StagedSources, PinError>
where
    F: FnMut(&OwnedFd, &Path) -> Result<(), PinError>,
{
    let mut staged = StagedSources::default();
    if sources.is_empty() {
        return Ok(staged);
    }
    let Some(mounts) = config
        .get_mut("mounts")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return Ok(staged);
    };
    let mut rewrites = Vec::new();
    for (index, mount) in mounts.iter().enumerate() {
        let Some(source) = mount.get("source").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let source = Path::new(source);
        if !sources.iter().any(|approved| approved == source) {
            continue;
        }
        let descriptor = open_without_symlinks(source)?;
        let mountpoint = staging.join(index.to_string());
        prepare_mountpoint(&descriptor, &mountpoint)?;
        bind(&descriptor, &mountpoint)?;
        staged.mountpoints.push(mountpoint.clone());
        rewrites.push((index, mountpoint));
    }
    for (index, mountpoint) in rewrites {
        mounts[index]["source"] = serde_json::Value::String(mountpoint.display().to_string());
    }
    Ok(staged)
}

/// Make `mountpoint` an empty directory or file, matching what
/// `descriptor` refers to, after detaching anything a crashed launch left
/// mounted there.
fn prepare_mountpoint(descriptor: &OwnedFd, mountpoint: &Path) -> Result<(), PinError> {
    let failed = |error: std::io::Error| PinError::Stage {
        path: mountpoint.to_path_buf(),
        reason: error.to_string(),
    };
    let is_directory = fstat(descriptor)
        .map_err(|cause| failed(cause.into()))?
        .st_mode
        & SFlag::S_IFMT.bits()
        == SFlag::S_IFDIR.bits();
    let _ = detach(mountpoint);
    match std::fs::symlink_metadata(mountpoint) {
        Ok(metadata) if metadata.is_dir() == is_directory && !metadata.is_symlink() => {
            return Ok(());
        }
        Ok(metadata) if metadata.is_dir() => std::fs::remove_dir(mountpoint).map_err(failed)?,
        Ok(_) => std::fs::remove_file(mountpoint).map_err(failed)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(failed(error)),
    }
    if let Some(parent) = mountpoint.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(failed)?;
    }
    if is_directory {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(mountpoint)
            .map_err(failed)
    } else {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(mountpoint)
            .map(drop)
            .map_err(failed)
    }
}

/// Bind-mount what `descriptor` refers to onto `mountpoint`, through
/// `/proc/self/fd`, whose entries the kernel resolves to the open object
/// itself rather than to a name.
#[cfg(target_os = "linux")]
pub fn bind_descriptor(descriptor: &OwnedFd, mountpoint: &Path) -> Result<(), PinError> {
    use nix::mount::{MsFlags, mount};
    let source = format!("/proc/self/fd/{}", descriptor.as_raw_fd());
    mount(
        Some(source.as_str()),
        mountpoint,
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )
    .map_err(|cause| PinError::Stage {
        path: mountpoint.to_path_buf(),
        reason: format!("bind mount failed: {cause}"),
    })
}

/// Detach whatever is mounted at `mountpoint`. Lazy, because nothing but
/// runc's launch used it, and runc's own mount is a separate copy.
#[cfg(target_os = "linux")]
fn detach(mountpoint: &Path) -> nix::Result<()> {
    nix::mount::umount2(mountpoint, nix::mount::MntFlags::MNT_DETACH)
}

/// Only Linux stages mounts; the unit tests elsewhere bind nothing.
#[cfg(not(target_os = "linux"))]
fn detach(_mountpoint: &Path) -> nix::Result<()> {
    Ok(())
}

/// Detach every staging point under `bundle`, so that removing the bundle
/// can't descend into a host directory a crashed launch left mounted.
#[cfg(target_os = "linux")]
pub(crate) fn detach_bundle(bundle: &Path) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(bundle.join(STAGING_DIR)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let path = entry?.path();
        // EINVAL: nothing is mounted there, the usual case.
        match detach(&path) {
            Ok(()) | Err(Errno::EINVAL) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Read the bundle's `config.json`, stage its host-path sources under the
/// bundle's [`STAGING_DIR`] with `bind`, and write it back. Blocking: run it
/// off the runtime.
pub(crate) fn stage_bundle<F>(
    bundle: &Path,
    sources: &[PathBuf],
    bind: F,
) -> Result<StagedSources, PinError>
where
    F: FnMut(&OwnedFd, &Path) -> Result<(), PinError>,
{
    if sources.is_empty() {
        return Ok(StagedSources::default());
    }
    let spec_error = |reason: String| PinError::Spec { reason };
    let path = bundle.join(super::bundle::SPEC_FILE);
    let bytes = std::fs::read(&path).map_err(|error| spec_error(error.to_string()))?;
    let mut config: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|error| spec_error(error.to_string()))?;
    let staged = stage_sources(&mut config, sources, &bundle.join(STAGING_DIR), bind)?;
    let bytes =
        serde_json::to_vec_pretty(&config).map_err(|error| spec_error(error.to_string()))?;
    super::bundle::write_spec(bundle, &bytes).map_err(|error| spec_error(error.to_string()))?;
    Ok(staged)
}

/// Check that every one of `sources` still opens without following a
/// symlink, for a runtime that has to leave runc to mount them by name
/// (rootless runc can't stage a mount). Blocking: run it off the runtime.
pub(crate) fn check_sources(sources: &[PathBuf]) -> Result<(), PinError> {
    sources
        .iter()
        .try_for_each(|source| open_without_symlinks(source).map(drop))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    /// An allowed prefix holding `data` (with a marker file) and, outside
    /// it, a `secret` directory a swapped symlink could point at.
    struct Fixture {
        _root: tempfile::TempDir,
        allowed: PathBuf,
        secret: PathBuf,
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(root.path()).unwrap();
        let allowed = base.join("allowed");
        let secret = base.join("secret");
        std::fs::create_dir_all(allowed.join("data")).unwrap();
        std::fs::write(allowed.join("data/marker"), "approved").unwrap();
        std::fs::create_dir_all(&secret).unwrap();
        std::fs::write(secret.join("marker"), "secret").unwrap();
        Fixture {
            _root: root,
            allowed,
            secret,
        }
    }

    /// The node's policy for `fixture`, approving `source`.
    fn approve(fixture: &Fixture, source: &Path) -> PathBuf {
        let policy = crate::bun::host_paths::HostPathPolicy::new(
            vec![fixture.allowed.clone()],
            vec![fixture.secret.clone()],
        );
        policy.admit(source).unwrap().as_path().to_path_buf()
    }

    /// Replace `path` (a directory) with a symlink to `target`, as someone
    /// who can write under the allowed prefix could.
    fn swap_for_symlink(path: &Path, target: &Path) {
        std::fs::rename(path, path.with_extension("moved")).unwrap();
        std::os::unix::fs::symlink(target, path).unwrap();
    }

    fn config_mounting(sources: &[&Path]) -> serde_json::Value {
        let mut mounts = vec![serde_json::json!({
            "destination": "/proc", "type": "proc", "source": "proc", "options": []
        })];
        for (index, source) in sources.iter().enumerate() {
            mounts.push(serde_json::json!({
                "destination": format!("/mnt/{index}"),
                "type": "bind",
                "source": source,
                "options": ["bind", "rw"]
            }));
        }
        serde_json::json!({"ociVersion": "1.0.2", "mounts": mounts})
    }

    fn mount_source(config: &serde_json::Value, index: usize) -> &str {
        config["mounts"][index]["source"].as_str().unwrap()
    }

    /// The (device, inode) of what an open descriptor refers to.
    // `st_dev` and `st_ino` are `u64` on Linux but not on macOS.
    #[allow(clippy::unnecessary_cast)]
    fn identity_of(descriptor: &OwnedFd) -> (u64, u64) {
        let stat = fstat(descriptor).unwrap();
        (stat.st_dev as u64, stat.st_ino as u64)
    }

    fn identity_at(path: &Path) -> (u64, u64) {
        let metadata = std::fs::metadata(path).unwrap();
        (metadata.dev(), metadata.ino())
    }

    /// A `bind` that mounts nothing and records what it was handed.
    fn recording(
        bound: &mut Vec<(u64, u64)>,
    ) -> impl FnMut(&OwnedFd, &Path) -> Result<(), PinError> + '_ {
        move |descriptor, _mountpoint| {
            bound.push(identity_of(descriptor));
            Ok(())
        }
    }

    #[test]
    fn a_directory_swapped_for_a_symlink_after_the_check_is_never_staged() {
        let fixture = fixture();
        let approved = approve(&fixture, &fixture.allowed.join("data"));
        // The race: the check passed, and then the directory became a link
        // to somewhere the policy would refuse.
        swap_for_symlink(&approved, &fixture.secret);
        let staging = fixture.allowed.parent().unwrap().join("staging");
        let mut config = config_mounting(&[&approved]);
        let mut bound = Vec::new();

        let error = stage_sources(
            &mut config,
            std::slice::from_ref(&approved),
            &staging,
            recording(&mut bound),
        )
        .unwrap_err();

        // Linux's O_PATH opens the link itself, and the walk refuses it as
        // a symlink; elsewhere O_NOFOLLOW refuses it outright.
        assert!(
            matches!(error, PinError::Symlink { .. } | PinError::Open { .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains(&approved.display().to_string()));
        assert!(bound.is_empty(), "nothing is mounted");
        assert_eq!(mount_source(&config, 1), approved.to_str().unwrap());
    }

    #[test]
    fn a_parent_directory_swapped_for_a_symlink_after_the_check_is_never_opened() {
        let fixture = fixture();
        std::fs::create_dir_all(fixture.secret.join("data")).unwrap();
        let approved = approve(&fixture, &fixture.allowed.join("data"));
        swap_for_symlink(&fixture.allowed, &fixture.secret);

        let error = open_without_symlinks(&approved).unwrap_err();

        assert!(matches!(error, PinError::Open { .. }), "{error:?}");
    }

    #[test]
    fn a_file_source_swapped_for_a_symlink_is_never_opened() {
        let fixture = fixture();
        let approved = approve(&fixture, &fixture.allowed.join("data/marker"));
        std::fs::remove_file(&approved).unwrap();
        std::os::unix::fs::symlink(fixture.secret.join("marker"), &approved).unwrap();

        let error = open_without_symlinks(&approved).unwrap_err();

        // Linux's O_PATH opens the link itself; elsewhere O_NOFOLLOW
        // refuses it outright.
        assert!(
            matches!(error, PinError::Symlink { .. } | PinError::Open { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn what_is_mounted_is_the_directory_that_was_opened_not_what_the_name_holds_later() {
        let fixture = fixture();
        let approved = approve(&fixture, &fixture.allowed.join("data"));
        let original = identity_at(&approved);
        let staging = fixture.allowed.parent().unwrap().join("staging");
        let mut config = config_mounting(&[&approved]);
        let mut bound = Vec::new();

        // The swap lands between the open and the mount: `bind` runs after
        // it, and must still be handed the directory that was approved.
        let staged = stage_sources(
            &mut config,
            std::slice::from_ref(&approved),
            &staging,
            |descriptor: &OwnedFd, mountpoint: &Path| {
                swap_for_symlink(&approved, &fixture.secret);
                recording(&mut bound)(descriptor, mountpoint)
            },
        )
        .unwrap();

        assert_eq!(bound, vec![original]);
        assert_ne!(identity_at(&approved), original, "the name moved on");
        assert_eq!(staged.mountpoints(), [staging.join("1")]);
        assert_eq!(
            mount_source(&config, 1),
            staging.join("1").to_str().unwrap()
        );
        assert!(
            staging.join("1").is_dir(),
            "a directory mounts on a directory"
        );
    }

    #[test]
    fn a_file_source_is_staged_on_a_file() {
        let fixture = fixture();
        let approved = approve(&fixture, &fixture.allowed.join("data/marker"));
        let staging = fixture.allowed.parent().unwrap().join("staging");
        let mut config = config_mounting(&[&approved]);
        let mut bound = Vec::new();

        stage_sources(
            &mut config,
            std::slice::from_ref(&approved),
            &staging,
            recording(&mut bound),
        )
        .unwrap();

        assert_eq!(bound, vec![identity_at(&approved)]);
        assert!(staging.join("1").is_file());
    }

    #[test]
    fn only_the_approved_host_paths_are_staged() {
        let fixture = fixture();
        let approved = approve(&fixture, &fixture.allowed.join("data"));
        let managed = fixture.secret.clone();
        let staging = fixture.allowed.parent().unwrap().join("staging");
        let mut config = config_mounting(&[&approved, &managed]);
        let mut bound = Vec::new();

        let staged = stage_sources(
            &mut config,
            std::slice::from_ref(&approved),
            &staging,
            recording(&mut bound),
        )
        .unwrap();

        assert_eq!(staged.mountpoints().len(), 1);
        assert_eq!(mount_source(&config, 0), "proc");
        assert_eq!(
            mount_source(&config, 1),
            staging.join("1").to_str().unwrap()
        );
        assert_eq!(mount_source(&config, 2), managed.to_str().unwrap());
    }

    #[test]
    fn no_host_paths_leaves_the_config_alone() {
        let fixture = fixture();
        let mut config = config_mounting(&[&fixture.secret]);
        let before = config.clone();
        let mut bound = Vec::new();

        let staged =
            stage_sources(&mut config, &[], &fixture.secret, recording(&mut bound)).unwrap();

        assert!(staged.mountpoints().is_empty());
        assert!(bound.is_empty());
        assert_eq!(config, before);
    }

    #[test]
    fn a_relative_or_parent_path_is_refused() {
        for path in ["relative/data", "/srv/../etc"] {
            assert!(matches!(
                open_without_symlinks(Path::new(path)),
                Err(PinError::NotPlain { .. })
            ));
        }
    }

    #[test]
    fn checking_sources_refuses_one_that_became_a_symlink() {
        let fixture = fixture();
        let approved = approve(&fixture, &fixture.allowed.join("data"));
        check_sources(std::slice::from_ref(&approved)).unwrap();

        swap_for_symlink(&approved, &fixture.secret);

        assert!(check_sources(std::slice::from_ref(&approved)).is_err());
    }

    #[test]
    fn staging_a_bundle_rewrites_its_config_json_and_keeps_it_private() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = fixture();
        let approved = approve(&fixture, &fixture.allowed.join("data"));
        let bundle = tempfile::tempdir().unwrap();
        let config = config_mounting(&[&approved]);
        super::super::bundle::write_spec(bundle.path(), &serde_json::to_vec(&config).unwrap())
            .unwrap();
        let mut bound = Vec::new();

        let staged = stage_bundle(
            bundle.path(),
            std::slice::from_ref(&approved),
            recording(&mut bound),
        )
        .unwrap();

        let path = bundle.path().join(super::super::bundle::SPEC_FILE);
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let mountpoint = bundle.path().join(STAGING_DIR).join("1");
        assert_eq!(staged.mountpoints(), std::slice::from_ref(&mountpoint));
        assert_eq!(mount_source(&written, 1), mountpoint.to_str().unwrap());
        assert_eq!(written["ociVersion"], "1.0.2");
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&bundle.path().join(STAGING_DIR)), 0o700);
    }
}
