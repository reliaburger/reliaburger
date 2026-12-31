//! Private OCI bundle files.
//!
//! A runc bundle's `config.json` carries the workload's environment after
//! `ENC[AGE:...]` values have been decrypted, so it is as sensitive as the
//! secrets themselves. These helpers keep it root-only while the instance
//! owns it and delete it when the instance retires. The rest of the bundle
//! (the private overlay's upper directory) stays, so a restart of the same
//! instance keeps its files.

use std::io;
use std::path::{Path, PathBuf};

use crate::grill::exec_stream::TerminalSize;

/// File name of the OCI runtime specification inside a bundle.
pub const SPEC_FILE: &str = "config.json";

/// Start of the name of a terminal exec's process spec in a bundle (#3334).
const EXEC_PROCESS_PREFIX: &str = "exec-process-";

// Only the Linux runc runtime writes bundles. The helpers stay portable so
// their tests run on every development machine.

/// Create the instance's bundle directory, and close it and the bundle base
/// above it to every local user but root and `container_group` (#2412).
///
/// A container with a user namespace runs its init as a mapped, non-host-root
/// user, and runc remounts the rootfs under this directory from inside that
/// namespace, which needs search permission on every directory above it. So
/// with a `container_group` (rootful runc passes the host gid container
/// root maps to) both are 0710 and that group's: container root passes
/// through, nobody else does. Without one (rootless runc, whose container
/// root is the directory's owner) they're 0700.
///
/// Releases before 0.3.4 made them 0711, so any local user who knew an
/// instance id could reach its writable layer, and run a set-uid file a
/// container left there as the container's host uid. An existing directory
/// is tightened too.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn create_private_directory(
    bundle: &Path,
    container_group: Option<u32>,
) -> io::Result<()> {
    if let Some(base) = bundle.parent() {
        close_to_other_users(base, container_group)?;
    }
    close_to_other_users(bundle, container_group)
}

/// Create `directory` if it's missing and close it to every local user but
/// its owner and `container_group`: 0710 and that group's, or 0700 with
/// none.
///
/// Container files live on the host owned by the node's shared container id
/// range, set-uid bits included (#2412). A local user who can reach one can
/// run it as that range's root, the owner of every container's files. Docker
/// protects its `userns-remap` range the same way: `/var/lib/docker` is 0710
/// root and the remapped root's group.
pub(crate) fn close_to_other_users(
    directory: &Path,
    container_group: Option<u32>,
) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    // Only `directory` itself is closed: a parent this creates gets the
    // usual mode, as on a fresh node's `/var/lib/reliaburger/images`.
    if let Some(parent) = directory.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && directory.is_dir() => {}
        Err(error) => return Err(error),
    }
    // Group first, then mode: the directory is never open to a group it
    // doesn't belong to yet.
    let mode = match container_group {
        Some(group) => {
            std::os::unix::fs::lchown(directory, None, Some(group))?;
            0o710
        }
        None => 0o700,
    };
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(mode))
}

/// Atomically replace the bundle's `config.json` with an owner-only (0600) file.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn write_spec(bundle: &Path, spec: &[u8]) -> io::Result<()> {
    crate::sesame::identity::atomic_write_mode(&bundle.join(SPEC_FILE), spec, Some(0o600))
}

/// The process spec for a terminal `runc exec` of `command`: the
/// container's own process from `spec` (its environment plus `TERM`, user,
/// working directory, capabilities and the rest), running `command` on a
/// terminal of `size` (#3334).
///
/// `runc exec --tty` builds this same process from its flags, but it has no
/// flag for the terminal's size: it makes the terminal 0x0 and copies the
/// size onto it only after the command has started. A command that asks
/// for its size straight away (`stty size`, a TUI starting up) gets 0x0. A
/// process spec's `consoleSize` is set on the terminal before the command
/// runs.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn terminal_exec_process(
    spec: &[u8],
    command: &[String],
    size: TerminalSize,
) -> io::Result<Vec<u8>> {
    let mut spec: serde_json::Value = serde_json::from_slice(spec).map_err(io::Error::other)?;
    let mut process = match spec.get_mut("process").map(serde_json::Value::take) {
        Some(serde_json::Value::Object(process)) => process,
        _ => return Err(io::Error::other("bundle spec has no process")),
    };
    let size = size.clamped();
    process.insert("args".into(), serde_json::json!(command));
    process.insert("terminal".into(), serde_json::Value::Bool(true));
    process.insert(
        "consoleSize".into(),
        serde_json::json!({"height": size.rows, "width": size.cols}),
    );
    let mut environment = match process.remove("env") {
        Some(serde_json::Value::Array(environment)) => environment,
        _ => Vec::new(),
    };
    environment.push("TERM=xterm".into());
    process.insert("env".into(), serde_json::Value::Array(environment));
    serde_json::to_vec(&process).map_err(io::Error::other)
}

/// A terminal exec's process spec in its bundle, deleted when dropped.
///
/// It holds the workload's decrypted environment, as `config.json` does, so
/// it is owner-only and lives only as long as its exec session. Drop it off
/// the runtime (`crate::off_runtime_drop::DropOffRuntime`): deleting is a
/// file system call.
#[derive(Debug)]
pub(crate) struct ExecProcessFile(PathBuf);

impl ExecProcessFile {
    /// Where the file is, for `runc exec --process`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ExecProcessFile {
    fn drop(&mut self) {
        // Already gone is fine; a failure leaves it for `remove_spec`.
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Write `process`, a terminal exec's process spec, into `bundle` as an
/// owner-only (0600) file of its own.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn write_exec_process(bundle: &Path, process: &[u8]) -> io::Result<ExecProcessFile> {
    let name = format!("{EXEC_PROCESS_PREFIX}{:032x}.json", rand::random::<u128>());
    let path = bundle.join(name);
    crate::sesame::identity::atomic_write_mode(&path, process, Some(0o600))?;
    Ok(ExecProcessFile(path))
}

/// Delete the exec process specs a Bun that died mid-session left in
/// `bundle`. Its sessions died with it, so none is still needed: a Bun
/// calls this when it adopts a running container, and retirement does
/// too. A missing bundle is fine.
pub(crate) fn remove_exec_processes(bundle: &Path) -> io::Result<()> {
    let entries = match std::fs::read_dir(bundle) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let is_exec_process = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(EXEC_PROCESS_PREFIX));
        if is_exec_process && entry.file_type()?.is_file() {
            match std::fs::remove_file(entry.path()) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

/// Delete the bundle's `config.json`, any temporary a killed writer left
/// and any exec process spec a dead Bun left.
///
/// Call only after runc has deleted the container. A missing bundle or file
/// is fine, so retrying a half-finished cleanup succeeds. Something other
/// than a file at that path never held a spec we wrote, so it is left alone.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn remove_spec(bundle: &Path) -> io::Result<()> {
    let path = bundle.join(SPEC_FILE);
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if !metadata.is_dir() => match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        },
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    match crate::sesame::identity::remove_abandoned_atomic_writes(bundle) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    remove_exec_processes(bundle)?;
    std::fs::File::open(bundle)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn bundle_directory_is_closed_to_everyone_but_root_and_container_root() {
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("bundles");
        let bundle = base.join("default__web-0");
        // The test's own group stands in for container root's: changing a
        // directory's group to another needs root.
        let group = nix::unistd::getgid().as_raw();
        create_private_directory(&bundle, Some(group)).unwrap();
        for path in [&base, &bundle] {
            assert_eq!(mode(path), 0o710, "{}", path.display());
            assert_eq!(std::fs::metadata(path).unwrap().gid(), group);
        }
    }

    #[test]
    fn without_a_container_group_the_bundle_is_owner_only() {
        let root = tempfile::tempdir().unwrap();
        let bundle = root.path().join("bundles").join("default__web-0");
        create_private_directory(&bundle, None).unwrap();
        assert_eq!(mode(&bundle), 0o700);
        assert_eq!(mode(&root.path().join("bundles")), 0o700);
    }

    #[test]
    fn existing_bundle_directory_is_tightened() {
        let root = tempfile::tempdir().unwrap();
        let bundle = root.path().join("default__web-0");
        std::fs::create_dir(&bundle).unwrap();
        // 0711 is what releases before 0.3.4 left.
        std::fs::set_permissions(&bundle, std::fs::Permissions::from_mode(0o711)).unwrap();
        create_private_directory(&bundle, None).unwrap();
        assert_eq!(mode(&bundle), 0o700);
    }

    #[test]
    fn spec_holding_decrypted_env_is_written_owner_only() {
        let root = tempfile::tempdir().unwrap();
        let spec = br#"{"process":{"env":["DB_PASSWORD=hunter2"]}}"#;
        write_spec(root.path(), spec).unwrap();
        let path = root.path().join(SPEC_FILE);
        assert_eq!(std::fs::read(&path).unwrap(), spec);
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn rewriting_a_world_readable_spec_makes_it_owner_only() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(SPEC_FILE);
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_spec(root.path(), b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn retirement_removes_the_spec_and_abandoned_temporaries() {
        let root = tempfile::tempdir().unwrap();
        write_spec(root.path(), b"DB_PASSWORD=hunter2").unwrap();
        // A writer killed before its rename leaves a full copy behind.
        let abandoned = root.path().join(".reliaburger-abandoned");
        std::fs::write(&abandoned, b"DB_PASSWORD=hunter2").unwrap();
        let upper = root.path().join("rootfs-upper");
        std::fs::create_dir(&upper).unwrap();

        remove_spec(root.path()).unwrap();

        assert!(!root.path().join(SPEC_FILE).exists());
        assert!(!abandoned.exists());
        assert!(upper.is_dir(), "the private upper survives for a restart");
    }

    #[test]
    fn removing_a_missing_spec_or_bundle_is_fine() {
        let root = tempfile::tempdir().unwrap();
        remove_spec(root.path()).unwrap();
        remove_spec(&root.path().join("never-created")).unwrap();
    }

    fn command(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn a_terminal_exec_process_starts_at_the_asked_size() {
        // #3334: runc sizes the container's terminal from the process
        // spec's consoleSize before the command runs. Without it the
        // command's first moment sees a 0x0 terminal.
        let spec = br#"{"ociVersion":"1.0.2","process":{"args":["/app"],"env":["PATH=/bin","DB_PASSWORD=hunter2"],"cwd":"/srv","user":{"uid":7,"gid":8},"capabilities":{"bounding":["CAP_CHOWN"]},"noNewPrivileges":true},"root":{"path":"rootfs"}}"#;
        let process = terminal_exec_process(
            spec,
            &command(&["sh", "-c", "stty size"]),
            TerminalSize { rows: 30, cols: 90 },
        )
        .unwrap();
        let process: serde_json::Value = serde_json::from_slice(&process).unwrap();
        assert_eq!(
            process["consoleSize"],
            serde_json::json!({"height": 30, "width": 90})
        );
        assert_eq!(process["terminal"], true);
        assert_eq!(
            process["args"],
            serde_json::json!(["sh", "-c", "stty size"])
        );
        // Everything else is the container's own, as `runc exec` without
        // a process file would use: its env (plus TERM), user, cwd and
        // capabilities.
        assert_eq!(
            process["env"],
            serde_json::json!(["PATH=/bin", "DB_PASSWORD=hunter2", "TERM=xterm"])
        );
        assert_eq!(process["cwd"], "/srv");
        assert_eq!(process["user"], serde_json::json!({"uid": 7, "gid": 8}));
        assert_eq!(
            process["capabilities"],
            serde_json::json!({"bounding": ["CAP_CHOWN"]})
        );
        assert_eq!(process["noNewPrivileges"], true);
        assert!(
            process.get("root").is_none(),
            "only the process, not the spec"
        );
    }

    #[test]
    fn a_terminal_exec_process_size_is_clamped() {
        let spec = br#"{"process":{"args":["/app"],"cwd":"/"}}"#;
        let process = terminal_exec_process(
            spec,
            &command(&["sh"]),
            TerminalSize {
                rows: 0,
                cols: u16::MAX,
            },
        )
        .unwrap();
        let process: serde_json::Value = serde_json::from_slice(&process).unwrap();
        assert_eq!(process["consoleSize"]["height"], 1);
        assert_eq!(
            process["consoleSize"]["width"],
            crate::grill::exec_stream::MAX_TERMINAL_SIDE
        );
    }

    #[test]
    fn a_spec_without_a_process_makes_no_exec_process() {
        assert!(
            terminal_exec_process(br#"{"root":{}}"#, &command(&["sh"]), TerminalSize::DEFAULT)
                .is_err()
        );
        assert!(
            terminal_exec_process(b"not json", &command(&["sh"]), TerminalSize::DEFAULT).is_err()
        );
    }

    #[test]
    fn an_exec_process_file_is_owner_only_and_gone_when_dropped() {
        let root = tempfile::tempdir().unwrap();
        let file = write_exec_process(root.path(), b"DB_PASSWORD=hunter2").unwrap();
        let path = file.path().to_path_buf();
        assert_eq!(path.parent(), Some(root.path()));
        assert_eq!(std::fs::read(&path).unwrap(), b"DB_PASSWORD=hunter2");
        assert_eq!(mode(&path), 0o600);
        let second = write_exec_process(root.path(), b"other").unwrap();
        assert_ne!(second.path(), path, "two sessions never share a file");
        drop(file);
        assert!(!path.exists());
        assert!(second.path().exists());
    }

    #[test]
    fn sweeping_exec_processes_takes_only_them() {
        let root = tempfile::tempdir().unwrap();
        write_spec(root.path(), b"{}").unwrap();
        let file = write_exec_process(root.path(), b"DB_PASSWORD=hunter2").unwrap();
        let path = file.path().to_path_buf();
        std::mem::forget(file);
        let upper = root.path().join("rootfs-upper");
        std::fs::create_dir(&upper).unwrap();
        remove_exec_processes(root.path()).unwrap();
        assert!(!path.exists());
        assert!(root.path().join(SPEC_FILE).exists(), "the spec stays");
        assert!(upper.is_dir());
        // A bundle that's gone has nothing to sweep.
        remove_exec_processes(&root.path().join("never-created")).unwrap();
    }

    #[test]
    fn retirement_removes_exec_process_files_a_dead_bun_left() {
        let root = tempfile::tempdir().unwrap();
        write_spec(root.path(), b"{}").unwrap();
        let file = write_exec_process(root.path(), b"DB_PASSWORD=hunter2").unwrap();
        let path = file.path().to_path_buf();
        // Bun died mid-session: the file's guard never ran.
        std::mem::forget(file);
        remove_spec(root.path()).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn removal_leaves_a_directory_in_the_spec_path_alone() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(SPEC_FILE)).unwrap();
        remove_spec(root.path()).unwrap();
        assert!(root.path().join(SPEC_FILE).is_dir());
    }
}
