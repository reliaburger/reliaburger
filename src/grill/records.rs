//! On-disk instance records for workload adoption.
//!
//! `exec()` (self-upgrade) and plain crashes both destroy the in-memory
//! bookkeeping — `tokio::process::Child` handles, entry maps — while the
//! workload processes themselves keep running. Each successfully started
//! instance therefore gets a record at `{data_dir}/instances/{id}.json`
//! with everything a fresh bun needs to *adopt* the still-running workload
//! instead of restarting it.
//!
//! A record identifies its process by pid **and** process start time:
//! pids get reused, and adopting an innocent bystander process because it
//! inherited a dead workload's pid would be a spectacular bug. It also names
//! the kernel boot it was written in, because a start time on Linux counts
//! from boot and a pid in a later boot can land on the same one.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::app::AppSpec;

use super::oci::OciSpec;

/// Which runtime started the instance (adoption is runtime-specific).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuntimeKind {
    Process,
    Runc,
    Apple,
}

/// Ownership and forwarding state for a rootless runc network.
///
/// `slirp4netns` is a userspace process rather than kernel state. Its PID plus
/// start time prevents an adopter from taking ownership of a reused PID; the
/// remaining fields are enough to recreate it when it did not survive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootlessNetworkRecord {
    /// slirp4netns API socket used to manage host forwards.
    pub api_socket: PathBuf,
    /// PID of the slirp4netns process owned by the previous Bun.
    pub owner_pid: u32,
    /// Process start time for PID-reuse protection.
    pub owner_pid_started_at: u64,
    /// Container init PID whose network namespace slirp4netns serves.
    pub container_pid: u32,
    /// Published port, if this workload exposes one.
    pub port_mapping: Option<crate::grill::oci::PortMapping>,
}

/// Everything needed to adopt one running workload instance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstanceRecord {
    /// Record format version. Currently [`RECORD_SCHEMA`].
    pub schema: u32,
    /// Instance id string, e.g. `web-0`.
    pub instance_id: String,
    pub namespace: String,
    pub app_name: String,
    /// Replica index within the app (the `0` of `web-0`).
    pub replica_index: u32,
    /// OCI image reference (informational; empty for process workloads).
    pub image: String,
    pub runtime: RuntimeKind,
    /// ProcessGrill: workload PID; runc: launcher PID; Apple: Bun launcher PID.
    /// Apple adoption uses container identity/inspection, not host PID liveness.
    pub pid: u32,
    /// Process start, as [`process_start_time`] reports it, for pid-reuse
    /// detection: clock ticks since boot on Linux, seconds since the epoch
    /// elsewhere.
    pub pid_started_at: u64,
    /// The kernel boot the record was written in ([`current_boot`]).
    pub boot_id: Option<String>,
    /// RunC container id, if this is a runc instance.
    pub runc_container_id: Option<String>,
    /// Base path for log files (`{stem}.stdout` / `{stem}.stderr`), when
    /// the runtime writes logs to files (required for them to survive exec).
    pub log_stem: Option<PathBuf>,
    /// Host port allocated to this instance, if any (re-reserved on adopt).
    pub host_port: Option<u16>,
    /// The app spec the instance was started from — enough to rebuild
    /// health checks and restart policy after adoption.
    pub app_spec: Option<AppSpec>,
    /// The OCI spec the instance was started with.
    pub oci_spec: OciSpec,
    /// Rootless userspace-network owner and recreation parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rootless_network: Option<RootlessNetworkRecord>,
    /// A sidecar's record only: how often it has restarted on its own and
    /// when it may next start, so a Bun restart keeps both (#2336). An
    /// instance's record, and a sidecar record an older Bun wrote, has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidecar_restarts: Option<SidecarRestarts>,
}

/// A sidecar's crash-loop state as its record keeps it (#2336). Times are
/// wall-clock milliseconds since the Unix epoch, because the monotonic
/// clock a running Bun uses means nothing to the next one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarRestarts {
    /// Restarts on its own since it last started with its instance.
    #[serde(default)]
    pub count: u32,
    /// When its last restart on its own succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restarted_at_unix_ms: Option<u64>,
    /// Set while it's down: when its backoff ends and it may start again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at_unix_ms: Option<u64>,
}

/// The instance record format this build writes and reads.
pub const RECORD_SCHEMA: u32 = 3;

/// Where the sidecars' records live, beside their instances' (#1315).
///
/// A directory of their own, because a sidecar's identity
/// (`{instance}__sidecar-{name}`) names no replica: startup validates every
/// record in the main directory as a replica and refuses one that isn't.
/// [`load_records`] skips the subdirectory, since it has no `.json` name.
pub fn sidecar_records_dir(records_dir: &Path) -> PathBuf {
    records_dir.join("sidecars")
}

/// Where the node keeps each app's recorded spec, beside its instances'
/// records (#2802). Like [`sidecar_records_dir`], a directory of its own,
/// which [`load_records`] skips.
pub fn app_specs_dir(records_dir: &Path) -> PathBuf {
    records_dir.join("apps")
}

/// The spec this node last recorded for one app: the version a deploy, a
/// rollout or a share change is bringing it to, or the one an aborted
/// change put back. Unlike an [`InstanceRecord`]'s spec, which is the one
/// that instance was launched from, it says what the app as a whole runs
/// here, so adoption takes the app's current spec from it (#2802).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppSpecRecord {
    /// Record format version. Currently [`APP_SPEC_SCHEMA`].
    pub schema: u32,
    pub namespace: String,
    pub app_name: String,
    pub spec: AppSpec,
}

/// The app spec record format this build writes and reads.
pub const APP_SPEC_SCHEMA: u32 = 1;

/// An app spec record is one app's spec: far below this.
const MAX_APP_SPEC_BYTES: u64 = 4 * 1024 * 1024;

fn app_spec_path(records_dir: &Path, namespace: &str, app_name: &str) -> PathBuf {
    app_specs_dir(records_dir).join(format!("{namespace}__{app_name}.json"))
}

/// Persist `spec` as `namespace/app_name`'s recorded spec, atomically and
/// synced, replacing the one before.
pub fn write_app_spec(
    records_dir: &Path,
    namespace: &str,
    app_name: &str,
    spec: &AppSpec,
) -> std::io::Result<()> {
    let directory = app_specs_dir(records_dir);
    std::fs::create_dir_all(&directory)?;
    let record = AppSpecRecord {
        schema: APP_SPEC_SCHEMA,
        namespace: namespace.to_string(),
        app_name: app_name.to_string(),
        spec: spec.clone(),
    };
    let json = serde_json::to_vec_pretty(&record)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    crate::sesame::identity::atomic_write_mode(
        &app_spec_path(records_dir, namespace, app_name),
        &json,
        Some(0o600),
    )
}

/// Remove `namespace/app_name`'s recorded spec. A missing one is fine.
pub fn remove_app_spec(records_dir: &Path, namespace: &str, app_name: &str) -> std::io::Result<()> {
    match std::fs::remove_file(app_spec_path(records_dir, namespace, app_name)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Load every app's recorded spec, refusing unreadable or malformed state,
/// as [`load_records`] does. A missing directory holds none.
pub fn load_app_specs(records_dir: &Path) -> std::io::Result<Vec<AppSpecRecord>> {
    let directory = app_specs_dir(records_dir);
    let entries = match std::fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut specs = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        let record: AppSpecRecord = crate::durable::read_json(
            &path,
            MAX_APP_SPEC_BYTES,
            crate::durable::Access::OwnerOnly,
        )?;
        if record.schema != APP_SPEC_SCHEMA
            || path != app_spec_path(records_dir, &record.namespace, &record.app_name)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "cannot read app spec record {}: unsupported schema or mismatched app",
                    path.display()
                ),
            ));
        }
        specs.push(record);
    }
    Ok(specs)
}

/// Record path for an instance id within the records directory.
pub fn record_path(records_dir: &Path, instance_id: &str) -> PathBuf {
    records_dir.join(format!("{instance_id}.json"))
}

/// Persist a record atomically (temp + rename).
pub fn write_record(records_dir: &Path, record: &InstanceRecord) -> std::io::Result<()> {
    std::fs::create_dir_all(records_dir)?;
    let path = record_path(records_dir, &record.instance_id);
    let json = serde_json::to_vec_pretty(record)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    crate::sesame::identity::atomic_write_mode(&path, &json, Some(0o600))?;
    Ok(())
}

/// Replace the crash-loop state in `instance_id`'s record in `records_dir`,
/// keeping everything else it says (#2336). Returns `false`, writing
/// nothing, when there's no such record: a sidecar whose record is gone is
/// restarted from scratch after a Bun restart anyway.
pub fn update_sidecar_restarts(
    records_dir: &Path,
    instance_id: &str,
    restarts: SidecarRestarts,
) -> std::io::Result<bool> {
    let bytes = match std::fs::read(record_path(records_dir, instance_id)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let mut record: InstanceRecord = serde_json::from_slice(&bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    record.sidecar_restarts = Some(restarts);
    write_record(records_dir, &record)?;
    Ok(true)
}

/// Remove an instance's record and sync its directory. Missing records are fine.
pub fn remove_record(records_dir: &Path, instance_id: &str) -> std::io::Result<()> {
    match std::fs::remove_file(record_path(records_dir, instance_id)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    // A retry after a failed directory sync must sync even if unlink already ran.
    match std::fs::File::open(records_dir) {
        Ok(directory) => directory.sync_all(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Load all ownership records, refusing unreadable or malformed state.
/// A missing directory represents a fresh node; other failures never imply absence.
/// Records come back in instance-id order.
pub fn load_records(records_dir: &Path) -> std::io::Result<Vec<InstanceRecord>> {
    let contextual = |path: &Path, error: std::io::Error| {
        std::io::Error::new(
            error.kind(),
            format!("cannot read ownership record {}: {error}", path.display()),
        )
    };
    match std::fs::symlink_metadata(records_dir) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(contextual(
                records_dir,
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "expected an ownership directory",
                ),
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(contextual(records_dir, error)),
    }
    let entries = std::fs::read_dir(records_dir).map_err(|error| contextual(records_dir, error))?;
    let mut records = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| contextual(records_dir, error))?;
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
        }
        let file = options
            .open(&path)
            .map_err(|error| contextual(&path, error))?;
        if !file
            .metadata()
            .map_err(|error| contextual(&path, error))?
            .is_file()
        {
            return Err(contextual(
                &path,
                std::io::Error::new(std::io::ErrorKind::InvalidData, "expected a regular file"),
            ));
        }
        let record: InstanceRecord = serde_json::from_reader(std::io::BufReader::new(file))
            .map_err(|error| {
                contextual(
                    &path,
                    std::io::Error::new(std::io::ErrorKind::InvalidData, error),
                )
            })?;
        if record.schema != RECORD_SCHEMA
            || path.file_stem() != Some(std::ffi::OsStr::new(&record.instance_id))
        {
            return Err(contextual(
                &path,
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "unsupported schema or mismatched instance identifier",
                ),
            ));
        }
        records.push(record);
    }
    // The directory's order is the filesystem's; adoption's isn't (#2601).
    records.sort_by(|left, right| left.instance_id.cmp(&right.instance_id));
    Ok(records)
}

/// When a live process started, or `None` if it doesn't exist.
///
/// On Linux this is the kernel's own record, `/proc/<pid>/stat` field 22:
/// clock ticks since boot, fixed when the process forks. Turning it into a
/// wall-clock time needs the boot time, which the kernel derives as "now
/// minus uptime", so every step of the wall clock moves it. A guest whose
/// clock was stepped back 17 s in small corrections saw every recorded
/// process start 17 s earlier and refused to adopt any of them (#607).
/// Ticks since boot don't move, so Linux compares them exactly.
///
/// macOS keeps the absolute start time the kernel stamped at fork, which a
/// later clock step doesn't change either; it is reported in whole seconds.
pub fn process_start_time(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        // Pid 0 names no process.
        if pid == 0 {
            return None;
        }
        // BLOCKING-OK: one procfs read, answered from memory, not from a disk (#1887)
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat_start_ticks(&stat)
    }
    #[cfg(not(target_os = "linux"))]
    {
        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};
        let mut system = System::new();
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[sysinfo::Pid::from_u32(pid)]),
            true,
            ProcessRefreshKind::nothing(),
        );
        system
            .process(sysinfo::Pid::from_u32(pid))
            .map(|p| p.start_time())
    }
}

/// The start time, in clock ticks since boot, from a `/proc/<pid>/stat` line.
///
/// The command name (field 2) is in parentheses and may itself contain
/// spaces and `)`, so fields are counted from the last `)`: the state is
/// field 3, and the start time is field 22.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn stat_start_ticks(stat: &str) -> Option<u64> {
    let (_, fields) = stat.rsplit_once(')')?;
    fields.split_whitespace().nth(22 - 3)?.parse().ok()
}

/// Whether two [`process_start_time`] readings name the same process start.
fn same_start(observed: u64, recorded: u64) -> bool {
    if cfg!(target_os = "linux") {
        observed == recorded
    } else {
        // Whole seconds, which some platforms round differently depending
        // on when they are asked.
        observed.abs_diff(recorded) <= 2
    }
}

/// The running kernel boot's identity, for [`InstanceRecord::boot_id`].
///
/// `None` when the platform doesn't publish one or it can't be read; a record
/// without a boot identity never matches a live process.
pub fn current_boot() -> Option<String> {
    super::process_owner::current_boot_id().ok().flatten()
}

/// Whether the record was written in the running kernel boot.
pub fn from_this_boot(record: &InstanceRecord) -> bool {
    record.boot_id.is_some() && record.boot_id == current_boot()
}

/// Is the recorded process still the process we started?
///
/// True only if the record was written in this boot, the pid exists, and
/// its start matches the record.
pub fn is_live(record: &InstanceRecord) -> bool {
    from_this_boot(record) && process_matches(record.pid, record.pid_started_at)
}

/// Whether `pid` still belongs to the process with the recorded start time.
pub fn process_matches(pid: u32, recorded_started_at: u64) -> bool {
    process_start_time(pid).is_some_and(|started_at| same_start(started_at, recorded_started_at))
}

/// Poll a process we have no `Child` handle for (an adoptee).
///
/// After an `exec()` the adopted pids are still our children (exec keeps
/// the process, and children with it), so `waitpid` both detects exit and
/// reaps the zombie. After a full restart (supervisor respawned us) they
/// were reparented elsewhere and `waitpid` gives `ECHILD`; fall back to
/// `kill(pid, 0)` liveness, where the exit code is unknowable.
///
/// `pid_started_at` is the adoptee's recorded start time. On the `ECHILD`
/// liveness path the pid may have exited and been reused by an unrelated
/// process, so we confirm the live pid's start time still matches (as
/// [`process_matches`] does).
/// A mismatch means our adoptee is gone and this pid belongs to someone else,
/// so it is reported exited — without this a reused pid reads Running forever
/// and a later stop/kill would signal an innocent process (M23).
///
/// Returns `(running, exit_code)`, or an error when exit cannot be established.
/// Signal permission and process-inspection errors never count as an exit.
pub fn poll_adopted_process(pid: u32, pid_started_at: u64) -> std::io::Result<(bool, Option<i32>)> {
    use nix::errno::Errno;
    use nix::sys::signal::kill;
    use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};

    // Zero and negative wait/kill selectors address process groups, not a workload.
    let signed_pid = i32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 0)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid adopted process id",
            )
        })?;
    let current_start = process_start_time(pid);
    if let Some(current) = current_start
        && !same_start(current, pid_started_at)
    {
        // Do not reap an unrelated child after PID reuse either.
        return Ok((false, None));
    }
    let nix_pid = nix::unistd::Pid::from_raw(signed_pid);
    match waitpid(nix_pid, Some(WaitPidFlag::WNOHANG)) {
        Ok(WaitStatus::Exited(_, code)) => Ok((false, Some(code))),
        Ok(WaitStatus::Signaled(..)) => Ok((false, None)),
        Ok(_) => Ok((true, None)),
        Err(Errno::ECHILD) => match kill(nix_pid, None) {
            Ok(()) if current_start.is_none() => Err(std::io::Error::other(
                "cannot inspect adopted process identity",
            )),
            Ok(()) => Ok((true, None)),
            Err(Errno::ESRCH) => Ok((false, None)),
            Err(error) => Err(error.into()),
        },
        Err(error) => Err(error.into()),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grill::oci::{OciLinux, OciProcess, OciRoot, OciUser};

    fn oci_spec() -> OciSpec {
        OciSpec {
            managed_volumes: Vec::new(),
            host_path_sources: Vec::new(),
            reusable_executor: false,
            host_process: false,
            initialiser: false,
            writer_lease: false,
            port_mapping: None,
            stop: None,
            root: OciRoot {
                path: "/tmp/test".to_string(),
                readonly: false,
            },
            process: OciProcess {
                no_new_privileges: false,
                rlimits: Vec::new(),
                args: vec!["sleep".to_string(), "60".to_string()],
                env: vec![],
                provider_env: Vec::new(),
                cwd: "/".to_string(),
                user: OciUser { uid: 0, gid: 0 },
                capabilities: None,
                oom_score_adj: None,
                overrides: None,
            },
            mounts: vec![],
            linux: OciLinux {
                seccomp: None,
                masked_paths: Vec::new(),
                readonly_paths: Vec::new(),
                namespaces: vec![],
                resources: None,
                cgroups_path: None,
                uid_mappings: None,
                gid_mappings: None,
                sysctl: Default::default(),
                devices: Vec::new(),
            },
            runtime_knobs: None,
        }
    }

    fn record(pid: u32, started_at: u64) -> InstanceRecord {
        InstanceRecord {
            schema: RECORD_SCHEMA,
            instance_id: "web-0".to_string(),
            namespace: "default".to_string(),
            app_name: "web".to_string(),
            replica_index: 0,
            image: String::new(),
            runtime: RuntimeKind::Process,
            pid,
            pid_started_at: started_at,
            boot_id: current_boot(),
            runc_container_id: None,
            log_stem: None,
            host_port: Some(30123),
            app_spec: None,
            oci_spec: oci_spec(),
            rootless_network: None,
            sidecar_restarts: None,
        }
    }

    /// #2802: an app's recorded spec round-trips, a newer one replaces it,
    /// instance-record loading ignores its directory, and a record filed
    /// under another app's name is refused.
    #[test]
    fn app_spec_records_round_trip_beside_the_instance_records() {
        let dir = tempfile::tempdir().unwrap();
        let v1: AppSpec = toml::from_str("image = 'web:v1'\n").unwrap();
        let v2: AppSpec = toml::from_str("image = 'web:v2'\n").unwrap();
        write_app_spec(dir.path(), "default", "web", &v1).unwrap();
        write_app_spec(dir.path(), "default", "web", &v2).unwrap();

        let specs = load_app_specs(dir.path()).unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].namespace, "default");
        assert_eq!(specs[0].app_name, "web");
        assert_eq!(specs[0].spec, v2);
        assert!(load_records(dir.path()).unwrap().is_empty());

        std::fs::rename(
            app_specs_dir(dir.path()).join("default__web.json"),
            app_specs_dir(dir.path()).join("default__api.json"),
        )
        .unwrap();
        assert!(load_app_specs(dir.path()).is_err());

        remove_app_spec(dir.path(), "default", "api").unwrap();
        remove_app_spec(dir.path(), "default", "api").unwrap();
        assert!(load_app_specs(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn record_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let original = record(4242, 1000);
        write_record(dir.path(), &original).unwrap();

        let loaded = load_records(dir.path()).unwrap();
        assert_eq!(loaded, vec![original]);
    }

    /// Records load in instance-id order, not the directory's, so what
    /// adoption does when two survivors clash (which one keeps a host app's
    /// port, say) is the same on every start and every filesystem.
    #[test]
    fn records_load_in_instance_id_order() {
        let dir = tempfile::tempdir().unwrap();
        let ids = [
            "default__web-0",
            "default__api-0",
            "default__zeta-1",
            "a__x-0",
        ];
        for id in ids {
            let mut record = record(4242, 1000);
            record.instance_id = id.to_string();
            write_record(dir.path(), &record).unwrap();
        }
        let loaded: Vec<_> = load_records(dir.path())
            .unwrap()
            .into_iter()
            .map(|record| record.instance_id)
            .collect();
        let mut sorted: Vec<_> = ids.iter().map(|id| id.to_string()).collect();
        sorted.sort();
        assert_eq!(loaded, sorted);
    }

    /// #2336: a sidecar record carries its crash-loop state, and the format
    /// reads both ways: a record without it (an older Bun's) loads with
    /// none, and one with it loads in a reader that doesn't know the field,
    /// because nothing denies unknown fields.
    #[test]
    fn sidecar_restarts_roundtrip_and_read_both_ways() {
        let mut original = record(4242, 1000);
        original.sidecar_restarts = Some(SidecarRestarts {
            count: 4,
            restarted_at_unix_ms: Some(1_700_000_000_000),
            due_at_unix_ms: Some(1_700_000_008_000),
        });
        let json = serde_json::to_value(&original).unwrap();
        let restored: InstanceRecord = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(restored, original);

        let mut old = json.clone();
        old.as_object_mut().unwrap().remove("sidecar_restarts");
        let restored: InstanceRecord = serde_json::from_value(old).unwrap();
        assert_eq!(restored.sidecar_restarts, None);
        let without = serde_json::to_value(record(4242, 1000)).unwrap();
        assert!(
            without.get("sidecar_restarts").is_none(),
            "an instance's record says nothing about sidecar restarts"
        );

        /// What an older Bun reads a record as: no `sidecar_restarts`.
        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct OlderRecord {
            instance_id: String,
            pid: u32,
            rootless_network: Option<RootlessNetworkRecord>,
        }
        let older: OlderRecord = serde_json::from_value(json).unwrap();
        assert_eq!(older.instance_id, "web-0");
    }

    #[test]
    fn updating_sidecar_restarts_keeps_the_rest_of_the_record() {
        let dir = tempfile::tempdir().unwrap();
        let original = record(4242, 1000);
        write_record(dir.path(), &original).unwrap();
        let restarts = SidecarRestarts {
            count: 2,
            restarted_at_unix_ms: None,
            due_at_unix_ms: Some(5),
        };
        assert!(update_sidecar_restarts(dir.path(), "web-0", restarts).unwrap());
        let loaded = load_records(dir.path()).unwrap();
        assert_eq!(loaded[0].sidecar_restarts, Some(restarts));
        assert_eq!(loaded[0].pid, original.pid);
        assert_eq!(loaded[0].oci_spec, original.oci_spec);
        assert!(!update_sidecar_restarts(dir.path(), "gone-0", restarts).unwrap());
        assert_eq!(load_records(dir.path()).unwrap().len(), 1);
    }

    #[test]
    fn rootless_network_ownership_roundtrips_and_old_records_default_absent() {
        let mut original = record(4242, 1000);
        original.rootless_network = Some(RootlessNetworkRecord {
            api_socket: PathBuf::from("/run/user/1000/reliaburger/web.sock"),
            owner_pid: 5000,
            owner_pid_started_at: 2000,
            container_pid: 4243,
            port_mapping: Some(crate::grill::oci::PortMapping {
                host_port: 30123,
                container_port: 8080,
            }),
        });
        let json = serde_json::to_string(&original).unwrap();
        let restored: InstanceRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.rootless_network, original.rootless_network);

        let mut old = serde_json::to_value(record(4242, 1000)).unwrap();
        old.as_object_mut().unwrap().remove("rootless_network");
        let old: InstanceRecord = serde_json::from_value(old).unwrap();
        assert!(old.rootless_network.is_none());
    }

    #[test]
    fn remove_record_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        write_record(dir.path(), &record(4242, 1000)).unwrap();
        remove_record(dir.path(), "web-0").unwrap();
        remove_record(dir.path(), "web-0").unwrap();
        assert!(load_records(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn load_records_refuses_corrupt_files() {
        let dir = tempfile::tempdir().unwrap();
        write_record(dir.path(), &record(4242, 1000)).unwrap();
        std::fs::write(dir.path().join("broken.json"), "not json").unwrap();
        std::fs::write(dir.path().join("ignored.txt"), "not a record").unwrap();

        assert!(load_records(dir.path()).is_err());
    }

    #[test]
    fn load_records_refuses_unreadable_directory_and_mismatched_identity() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = tempfile::NamedTempFile::new().unwrap();
        assert!(load_records(blocked.path()).is_err());
        let mut owner = record(4242, 1000);
        write_record(dir.path(), &owner).unwrap();
        owner.instance_id = "other".into();
        std::fs::write(
            dir.path().join("web-0.json"),
            serde_json::to_vec(&owner).unwrap(),
        )
        .unwrap();
        assert!(load_records(dir.path()).is_err());
        owner.instance_id = "web-0".into();
        owner.schema = 999;
        write_record(dir.path(), &owner).unwrap();
        assert!(load_records(dir.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn load_records_refuses_symlinks_and_non_regular_records() {
        let dir = tempfile::tempdir().unwrap();
        let link_parent = tempfile::tempdir().unwrap();
        let directory_link = link_parent.path().join("instances");
        std::os::unix::fs::symlink(dir.path(), &directory_link).unwrap();
        assert!(load_records(&directory_link).is_err());
        let target = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            target.path(),
            serde_json::to_vec(&record(4242, 1000)).unwrap(),
        )
        .unwrap();
        let path = dir.path().join("web-0.json");
        std::os::unix::fs::symlink(target.path(), &path).unwrap();
        assert!(load_records(dir.path()).is_err());
        std::fs::remove_file(&path).unwrap();
        nix::unistd::mkfifo(
            &path,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        assert!(load_records(dir.path()).is_err());
    }

    #[test]
    fn load_records_from_missing_dir_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_records(&dir.path().join("nope")).unwrap().is_empty());
    }

    #[test]
    fn adopted_process_observation_rejects_invalid_identifiers() {
        for pid in [0, u32::MAX, i32::MAX as u32 + 1] {
            let error = poll_adopted_process(pid, 1000).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn liveness_rejects_dead_pid() {
        // Spawn and immediately reap a process so its pid is dead.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!is_live(&record(pid, 1000)));
    }

    #[test]
    fn liveness_rejects_reused_pid() {
        // Our own pid is alive, but the recorded start time is from another
        // era: this must read as "not the process we started".
        let my_pid = std::process::id();
        let real_start = process_start_time(my_pid).unwrap();
        assert!(!is_live(&record(my_pid, real_start + 3600)));
    }

    #[test]
    fn liveness_accepts_matching_pid_and_start_time() {
        let my_pid = std::process::id();
        let real_start = process_start_time(my_pid).unwrap();
        assert!(is_live(&record(my_pid, real_start)));
    }

    #[test]
    fn liveness_rejects_a_record_from_another_boot() {
        // Same pid, same start: after a reboot that is a coincidence, not
        // the process we started.
        let my_pid = std::process::id();
        let mut earlier_boot = record(my_pid, process_start_time(my_pid).unwrap());
        earlier_boot.boot_id = Some("00000000-0000-4000-8000-000000000001".into());
        assert!(!is_live(&earlier_boot));
        earlier_boot.boot_id = None;
        assert!(!is_live(&earlier_boot));
    }

    #[test]
    fn start_ticks_count_fields_from_the_last_parenthesis() {
        // Node 3's runc launcher in the 0.1.5 soak (#607), then a command
        // name that tries to shift the fields.
        let soak = "6253 (runc) S 6252 6253 6252 0 -1 4194560 2045 0 0 0 3 1 0 0 20 0 9 0 200840 1252421632 3072 18446744073709551615";
        assert_eq!(stat_start_ticks(soak), Some(200840));
        let hostile = "77 (a) b ) c) S 1 77 77 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 12345 0 0";
        assert_eq!(stat_start_ticks(hostile), Some(12345));
        assert_eq!(stat_start_ticks("77 (truncated) S 1"), None);
    }

    /// The kernel's start field, read without the code under test.
    #[cfg(target_os = "linux")]
    fn kernel_start_ticks(pid: u32) -> u64 {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let after_name = &stat[stat.rfind(')').unwrap() + 2..];
        after_name.split(' ').nth(19).unwrap().parse().unwrap()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn start_identity_is_the_boot_relative_tick_count_a_clock_step_cannot_move() {
        // The soak (#607): records written at btime 1791178923 read back 17 s
        // early once the guest's clock had been stepped back to btime
        // 1791178906. The identity must be the kernel's fixed tick count,
        // not a conversion through the moving boot time.
        let my_pid = std::process::id();
        assert_eq!(process_start_time(my_pid), Some(kernel_start_ticks(my_pid)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_start_identity_matches_exactly() {
        let my_pid = std::process::id();
        let start = process_start_time(my_pid).unwrap();
        assert!(process_matches(my_pid, start));
        // One tick is another process start, not rounding.
        assert!(!process_matches(my_pid, start + 1));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn absolute_start_times_tolerate_rounding() {
        let my_pid = std::process::id();
        let start = process_start_time(my_pid).unwrap();
        assert!(process_matches(my_pid, start + 2));
        assert!(!process_matches(my_pid, start + 3));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn absolute_start_time_is_unix_seconds() {
        // sysinfo reports the start as seconds since the Unix epoch. Pin the
        // unit, so a crate bump to milliseconds or to "seconds since boot"
        // can't silently make every recorded process look like another one.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let start = process_start_time(std::process::id()).unwrap();
        assert!(start <= now, "start {start} is after now {now}");
        assert!(
            now - start < 24 * 3600,
            "start {start} is not a recent Unix time (now {now})"
        );
    }

    // -- M23: adopted-pid reuse on the ECHILD liveness path ------------------

    #[test]
    fn poll_adopted_detects_pid_reuse_on_the_echild_path() {
        // Our own pid is not our child, so waitpid gives ECHILD and the
        // function falls back to kill-liveness — the reparented-adoptee case.
        let my_pid = std::process::id();
        let real_start = process_start_time(my_pid).unwrap();

        // Recorded start matches the live pid: still our adoptee, Running.
        assert_eq!(
            poll_adopted_process(my_pid, real_start).unwrap(),
            (true, None)
        );
        // Recorded start is from another era: the pid was reused, so it must
        // NOT read Running (else a later stop/kill signals an innocent pid).
        assert_eq!(
            poll_adopted_process(my_pid, real_start + 3600).unwrap(),
            (false, None)
        );
    }

    #[test]
    fn poll_adopted_reports_a_dead_pid_exited() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        // Reaped: waitpid gives ECHILD, kill fails → exited.
        assert_eq!(poll_adopted_process(pid, 1000).unwrap(), (false, None));
    }
}
