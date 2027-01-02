//! Foreground workload owner that outlives Bun and retains kernel child identity.
//!
//! The internal Bun helper runs synchronously before Tokio starts. It is the
//! only reaper of its children. User code waits behind an execution gate until
//! the owner has durably recorded the exact child; no recovered PID is signalled.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};

use crate::file_lock::{FileLock, FileLockError};
use crate::moves::writer_lease::{LeasedStart, OwnerLease, OwnerVerdict, WriterLease};
use crate::onion::lease::boot_clock_ns;

pub(crate) mod exec;
mod guardian;
mod missed_exit;

const RECORD_LIMIT: u64 = 1024 * 1024;
/// How long the owner waits for the execution gate to say whether its
/// `exec` worked. The gate only reads the record and joins a cgroup first,
/// so this bounds a stalled gate, not a normal one.
const GATE_REPORT_TIMEOUT: Duration = Duration::from_secs(5);
/// Largest gate report the owner reads.
const GATE_REPORT_LIMIT: u64 = 16 * 1024;

/// Durable evidence for one foreground execution generation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum OwnerPhase {
    /// No gate has been authorised to execute user code.
    Prepared,
    /// Preparation was cancelled while holding the exclusive owner lock.
    Cancelled,
    /// The child identity was persisted before its execution gate opened.
    Running {
        /// Informational PID; only the live owner may use it for signalling.
        pid: u32,
    },
    /// Every supported child is gone; only the control socket needs retirement.
    Retiring {
        /// Actual root exit code retained while metadata cleanup completes.
        exit_code: Option<i32>,
    },
    /// The owner observed root exit and confirmed every supported child absent.
    Retired {
        /// Actual root exit code, or no code when terminated by a signal.
        exit_code: Option<i32>,
    },
}

/// Private launch input and latest durable evidence, owned by one helper.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerRecord {
    /// Owner record format, independent of agent adoption records.
    pub schema: u32,
    /// Kernel boot that admitted this execution; never inferred from PIDs.
    pub boot_id: String,
    /// Unpredictable generation capability used by the control socket.
    pub nonce: String,
    /// Foreground executable followed by its arguments.
    pub command: Vec<String>,
    /// Environment overrides inherited by the foreground executable.
    pub environment: BTreeMap<String, String>,
    /// Last durably confirmed execution phase.
    pub phase: OwnerPhase,
    /// Runtime intent, persisted before starting any owner helper.
    pub launch: ProcessLaunch,
    /// What the execution gate reported about its `exec`, once the owner
    /// has heard (#905). Absent until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<GateReport>,
    /// An exec helper whose command uses stdio its caller handed in, a
    /// streaming exec's (#710), rather than pipes the helper captures. The
    /// helper inherits the three descriptors as 3, 4 and 5. Absent for a
    /// workload and for a one-shot exec.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdio: Option<HandedStdio>,
}

/// How a streaming exec's command was handed its stdio (#710).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandedStdio {
    /// The three descriptors are one terminal, which the command takes as
    /// its controlling terminal in a session of its own.
    pub terminal: bool,
}

/// What the execution gate told its owner about handing over to the
/// workload's command (#905).
///
/// The gate holds a close-on-exec copy of the channel its owner activates
/// it on. A successful `exec` closes that copy without a word, so silence
/// means the command is running. A gate that can't run the command writes
/// why before it exits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum GateReport {
    /// The channel closed with nothing on it: `exec` replaced the gate with
    /// the command, or the gate died without saying why.
    Closed,
    /// No answer within the owner's wait. The command may still be running.
    Unanswered,
    /// The gate failed before or at `exec`.
    Failed {
        /// The OS error from `exec` itself; `None` for a failure before it.
        errno: Option<i32>,
        /// What failed, for diagnostics.
        reason: String,
    },
}

impl GateReport {
    /// Why the command never started, if the gate failed (#2830): the
    /// errno of its failed `exec` and the system's text for it, or, for a
    /// failure before `exec`, the gate's own reason.
    pub fn start_failure(&self) -> Option<super::StartFailure> {
        match self {
            GateReport::Failed {
                errno: Some(errno), ..
            } => Some(super::StartFailure::from_errno(*errno)),
            GateReport::Failed {
                errno: None,
                reason,
            } => Some(super::StartFailure {
                errno: None,
                reason: reason.clone(),
            }),
            GateReport::Closed | GateReport::Unanswered => None,
        }
    }

    /// Why `program` can never run as the spec stands, if that's what the
    /// gate's `exec` said. ENOENT and ENOTDIR mean no file at the path or on
    /// `PATH`; EACCES means one that can't be executed.
    pub fn launch_problem(&self, program: &str) -> Option<super::LaunchProblem> {
        let GateReport::Failed {
            errno: Some(errno), ..
        } = self
        else {
            return None;
        };
        let path = PathBuf::from(program);
        match *errno {
            nix::libc::ENOENT | nix::libc::ENOTDIR => {
                Some(super::LaunchProblem::BinaryNotFound(path))
            }
            nix::libc::EACCES => Some(super::LaunchProblem::BinaryNotExecutable(path)),
            _ => None,
        }
    }
}

/// Workload identity and complete runtime input for discovery before adoption.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessLaunch {
    /// Runtime instance identity whose directory contains this record.
    pub instance_id: super::InstanceId,
    /// Runtime specification retained across Bun death.
    pub spec: super::oci::OciSpec,
}

/// Short private socket location independent of the node's data path length.
pub fn socket_path(record: &OwnerRecord) -> PathBuf {
    PathBuf::from(format!(
        "/tmp/rbp-{}-{}",
        nix::unistd::geteuid(),
        record.nonce
    ))
    .join("control.sock")
}

pub(crate) fn load(directory: &Path) -> io::Result<OwnerRecord> {
    let record: OwnerRecord = crate::durable::read_json(
        &directory.join("owner.json"),
        RECORD_LIMIT,
        crate::durable::Access::Regular,
    )?;
    if record.schema != 3
        || record
            .command
            .first()
            .is_none_or(|command| command.is_empty())
    {
        return Err(io::Error::other("invalid process owner record"));
    }
    if record.nonce.len() != 32 || !record.nonce.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(io::Error::other("invalid process launch generation"));
    }
    validate_boot(&record)?;
    Ok(record)
}

/// Read the identity of the running kernel boot, in lowercase UUID form.
///
/// Linux publishes a random `boot_id`; macOS publishes `kern.bootsessionuuid`.
/// Both change on every boot, so a record naming another boot cannot have a
/// live owner or child.
pub fn current_boot_id() -> io::Result<Option<String>> {
    #[cfg(target_os = "linux")]
    let boot = {
        let mut bytes = String::new();
        // BLOCKING-OK: a procfs read, answered from memory, not from a disk (#1887)
        File::open("/proc/sys/kernel/random/boot_id")?
            .take(64)
            .read_to_string(&mut bytes)?;
        bytes
    };
    #[cfg(target_os = "macos")]
    let boot = {
        let mut bytes = [0u8; 64];
        let mut length = bytes.len();
        // SAFETY: the name is a NUL-terminated literal; the output buffer is
        // writable for `length` bytes and the kernel writes at most that many,
        // updating `length`. No new value is supplied, so nothing is changed.
        let result = unsafe {
            nix::libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                bytes.as_mut_ptr().cast(),
                &mut length,
                std::ptr::null_mut(),
                0,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        let value = bytes
            .get(..length)
            .ok_or_else(|| io::Error::other("invalid kernel boot identity length"))?;
        String::from_utf8_lossy(value)
            .trim_end_matches('\0')
            .to_owned()
    };
    let boot = boot.trim().to_ascii_lowercase();
    if !valid_boot_id(&boot) {
        return Err(io::Error::other("invalid kernel boot identity"));
    }
    Ok(Some(boot))
}

pub(crate) fn valid_boot_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if [8, 13, 18, 23].contains(&index) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn validate_boot(record: &OwnerRecord) -> io::Result<()> {
    if !valid_boot_id(&record.boot_id) {
        return Err(io::Error::other("invalid process owner boot identity"));
    }
    Ok(())
}

pub(crate) fn from_previous_boot(record: &OwnerRecord) -> io::Result<bool> {
    validate_boot(record)?;
    Ok(current_boot_id()?.is_some_and(|current| record.boot_id != current))
}

impl OwnerRecord {
    /// Whether the launch has stopped for good: no gate can exec from this
    /// record and no exec can copy its environment any more.
    fn finished(&self) -> bool {
        match self.phase {
            OwnerPhase::Prepared | OwnerPhase::Running { .. } => false,
            OwnerPhase::Retiring { .. } | OwnerPhase::Retired { .. } | OwnerPhase::Cancelled => {
                true
            }
        }
    }

    /// The same record with no environment value left, as a retired runc
    /// intent keeps it: the spec's entries cut to their names, and no copy
    /// of the environment the gate would have exported. Recovery still
    /// compares the spec through [`OciSpec::matches_journal`].
    ///
    /// [`OciSpec::matches_journal`]: super::oci::OciSpec::matches_journal
    fn without_environment_values(&self) -> OwnerRecord {
        let mut reduced = self.clone();
        reduced.environment.clear();
        reduced.launch.spec = reduced.launch.spec.without_environment_values();
        reduced
    }
}

/// Write `record` atomically with mode 0600. A finished launch is written
/// without its environment values, which have no reader once it can no
/// longer run, decrypted and provider secrets included.
pub(crate) fn persist(directory: &Path, record: &OwnerRecord) -> io::Result<()> {
    let bytes = if record.finished() {
        serde_json::to_vec(&record.without_environment_values())?
    } else {
        serde_json::to_vec(record)?
    };
    if bytes.len() as u64 > RECORD_LIMIT {
        return Err(io::Error::other("process owner record exceeds size limit"));
    }
    crate::sesame::identity::atomic_write_mode(&directory.join("owner.json"), &bytes, Some(0o600))
}

fn owner_executable() -> io::Result<PathBuf> {
    // A Linux owner can outlive atomic replacement or unlinking of Bun's file.
    // Execute its mapped image, not the obsolete pathname returned by readlink.
    #[cfg(target_os = "linux")]
    {
        Ok(PathBuf::from("/proc/self/exe"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::current_exe()
    }
}

/// Bootstrap a durable owner, then exit so host init owns its reaping.
///
/// Only the hidden pre-Tokio Bun command calls this. The runtime waits for this
/// bootstrapper to exit before acknowledging start, so a later Bun `exec` cannot
/// discard the only waiter for a long-lived owner child.
pub fn launch_detached_owner(
    directory: &Path,
    generation: &str,
    writer_lease: Option<LeasedStart>,
) -> io::Result<()> {
    let mut owner = Command::new(owner_executable()?);
    owner
        .args(["__process-owner", "--directory"])
        .arg(directory)
        .arg("--generation")
        .arg(generation);
    // The lease travels on the command line, never in the record: it is
    // measured on this boot's clock and must die with the boot (#2114).
    if let Some(start) = &writer_lease {
        owner.args(lease_arguments(start));
    }
    let _child = owner
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()?;
    std::process::exit(0);
}

/// Run the internal owner on a single thread, before constructing any runtime.
///
/// The directory must already contain its private launch record. Only the
/// generation selected by the launching runtime runs, so delayed helpers
/// cannot accidentally activate a replacement after cancellation or restart.
/// A duplicate helper refuses the live lock or a non-prepared generation
/// before launching.
///
/// A workload whose spec runs under a writer lease (#2114) starts only with
/// `writer_lease`, the lease's epoch and its expiry on this boot's clock,
/// and only if that leaves time to run; the owner then stops it before the
/// lease runs out unless Bun extends it, and if the owner itself dies, a
/// guardian empties the workload's cgroup (#3269).
pub fn run_owner_generation(
    directory: &Path,
    generation: &str,
    writer_lease: Option<LeasedStart>,
) -> io::Result<()> {
    let lock = lock_owner(directory)?;
    let mut record = load(directory)?;
    if generation != record.nonce {
        return Err(io::Error::other("process owner generation mismatch"));
    }
    if from_previous_boot(&record)? {
        return Err(io::Error::other(
            "process generation belongs to a previous kernel boot",
        ));
    }
    let fence = writer_lease.as_ref().and_then(|start| {
        start
            .cgroup
            .clone()
            .or_else(|| workload_cgroup(&record.launch.spec))
    });
    run_locked_owner(
        directory,
        &mut record,
        lock,
        writer_lease.map(|start| OwnerLease::new(start.lease)),
        fence,
    )
}

/// The owner's command-line arguments for a workload under `lease`: never
/// its record, which is on disk, and a lease must die with the boot.
pub(crate) fn lease_arguments(start: &LeasedStart) -> Vec<std::ffi::OsString> {
    let mut arguments: Vec<std::ffi::OsString> = vec![
        "--writer-lease-epoch".into(),
        start.lease.epoch.to_string().into(),
        "--writer-lease-ns".into(),
        start.lease.expires_ns.to_string().into(),
        "--writer-lease-recovery-epoch".into(),
        start.lease.recovery_epoch.to_string().into(),
    ];
    if let Some(cgroup) = &start.cgroup {
        arguments.push("--writer-lease-cgroup".into());
        arguments.push(cgroup.into());
    }
    arguments
}

/// Take the owner lock, which a live owner holds for its whole life.
pub(crate) fn lock_owner(directory: &Path) -> io::Result<FileLock> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(directory.join("owner.lock"))?;
    FileLock::try_lock(lock).map_err(|error| match error {
        FileLockError::Busy => io::Error::new(io::ErrorKind::WouldBlock, "process owner is busy"),
        FileLockError::Io(error) => error,
    })
}

fn run_locked_owner(
    directory: &Path,
    record: &mut OwnerRecord,
    _lock: FileLock,
    mut lease: Option<OwnerLease>,
    fence: Option<PathBuf>,
) -> io::Result<()> {
    if !matches!(record.phase, OwnerPhase::Prepared) {
        return Err(io::Error::other(
            "process owner generation has already started",
        ));
    }
    // A workload under a writer lease runs no user code without time left
    // on it (#2114). Bun checks this before it launches the owner; this is
    // the owner's own word, which holds even if Bun didn't.
    if let Some(refusal) = lease_refusal(record.launch.spec.writer_lease, lease, boot_clock_ns()) {
        record.phase = OwnerPhase::Cancelled;
        persist(directory, record)?;
        remove_control_socket(record)?;
        return Err(io::Error::other(refusal));
    }
    // Before any user code: if this owner dies with the workload running,
    // nothing would stop it before its lease runs out, so a guardian
    // empties its cgroup the moment this owner is gone (#3269). If this
    // owner then fails before the workload starts, the guardian fires on a
    // cgroup that is empty or not made yet, which costs nothing: no other
    // generation of this instance can run until this one is retired.
    let mut guardian = match &fence {
        Some(cgroup) if lease.is_some() => Some(guardian::spawn(cgroup)?),
        _ => None,
    };
    become_subreaper()?;
    let wakeup = Wakeup::install()?;
    exec::install_cancellation_handler()?;
    let socket_path = socket_path(record);
    let parent = socket_path
        .parent()
        .ok_or_else(|| io::Error::other("invalid socket path"))?;
    // A previous owner that died before activation may leave this socket.
    // The exclusive lock and Prepared phase fence all delayed launchers.
    match std::fs::DirBuilder::new().mode(0o700).create(parent) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            validate_socket_directory(parent)?;
            remove_socket(&socket_path)?;
        }
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(&socket_path)?;
    let _bound = BoundSocket {
        path: socket_path.clone(),
    };
    listener.set_nonblocking(true)?;
    let log = |suffix: &str| -> io::Result<File> {
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(directory.join(format!("output.{suffix}")))
    };
    // A workload writes straight into its capture files, which Ketchup
    // follows and reclaims. An exec helper's command writes into pipes this
    // owner drains, so its files stay under the exec output limit (#2392).
    let mut drains = Vec::new();
    let helper = exec::is_helper_directory(directory);
    // A streaming exec's command writes to the stdio its caller handed in
    // (#710); its stdin stays at descriptor 3 for the gate to take.
    let mut handed_stdin = None;
    let (stdout, stderr) = match record.stdio {
        Some(_) if helper => {
            let [stdin, stdout, stderr] = exec::claim_handed_descriptors()?;
            handed_stdin = Some(stdin);
            (Stdio::from(stdout), Stdio::from(stderr))
        }
        _ if helper => {
            let (stdout, stdout_sink) = exec::OutputDrain::new(log("stdout")?)?;
            let (stderr, stderr_sink) = exec::OutputDrain::new(log("stderr")?)?;
            drains = vec![stdout, stderr];
            (Stdio::from(stdout_sink), Stdio::from(stderr_sink))
        }
        _ => (Stdio::from(log("stdout")?), Stdio::from(log("stderr")?)),
    };
    // The gate's stdin is one end of a socket pair, not a pipe, so the gate
    // can answer on it: activation goes one way, its report the other.
    let (mut channel, gate_end) = UnixStream::pair()?;
    let mut gate = Command::new(owner_executable()?);
    gate.args(["__process-exec-gate", "--directory"])
        .arg(directory)
        .stdin(Stdio::from(std::os::fd::OwnedFd::from(gate_end)))
        .stdout(stdout)
        .stderr(stderr);
    if record.stdio.is_some_and(|stdio| stdio.terminal) {
        // A terminal session's command leads a session of its own, so the
        // terminal can be its controlling terminal: Ctrl-C there signals
        // its foreground job, and hanging the terminal up signals it too.
        // `setsid` also makes it a process group leader, as below.
        //
        // SAFETY: the closure runs in the forked child before `exec` and
        // calls only `setsid`, which is async-signal-safe and allocates
        // nothing; `last_os_error` only reads errno.
        unsafe {
            gate.pre_exec(|| {
                if nix::libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    } else {
        gate.process_group(0);
    }
    if lease.is_some() {
        die_with_owner(&mut gate);
    }
    let child = gate.spawn()?;
    // The command holds the gate's end of the channel and its stdio now.
    // This owner must keep none of them: the channel's end of file is the
    // gate's report that `exec` worked, and a streaming exec's caller sees
    // the end of its output only once the command's copies are the last.
    drop(gate);
    drop(handed_stdin);
    let mut owned = OwnedChild {
        child,
        reaped: false,
    };
    record.phase = OwnerPhase::Running {
        pid: owned.child.id(),
    };
    persist(directory, record)?;
    // Spawn returns after the gate executable starts, before the user's code.
    // Its private stdin closes without activation if this owner dies here.
    channel.write_all(b"activate\n")?;
    record.gate = Some(await_gate_report(&channel, GATE_REPORT_TIMEOUT));
    persist(directory, record)?;

    let mut exit_code = None;
    let mut executions = Vec::new();
    // A `runc exec` helper watches for runc missing its command's exit
    // (#2881); see [`missed_exit`].
    let watches_runc = helper && missed_exit::is_runc_exec(&record.command);
    let mut watch = missed_exit::Watch::default();
    let mut lease_enforcement = LeaseEnforcement::default();
    loop {
        // Clear the wake-ups before looking, so one that lands while the
        // loop looks stays pending and ends the next wait at once.
        wakeup.clear();
        // The writer lease (#2114): stop the workload before it runs out,
        // whatever Bun is doing.
        let lease_wait = match (&lease, exit_code) {
            (Some(held), None) => lease_enforcement.enforce(held, &owned, record)?,
            _ => None,
        };
        if exec::cancelled() {
            if helper {
                // `runc exec` runs its command in a session of its own, out
                // of the gate's process group, so killing the group alone
                // would leave it running in the container (#710).
                exec::kill_descendant_groups(owned.child.id());
            }
            owned.signal(Signal::SIGKILL)?;
        }
        serve_waiting_clients(&listener, |connection| {
            // An abandoned or malformed client must not end the owner.
            let _ = respond(
                connection,
                directory,
                record,
                &owned,
                &mut executions,
                &mut lease,
            );
        })?;
        if exit_code.is_none() && lease.is_some() {
            watch_the_fence(fence.as_deref(), &mut guardian, &mut lease);
        }
        reap_orphans(owned.child.id(), &executions)?;
        if watches_runc && exit_code.is_none() {
            let runc = owned.child.id();
            let children = missed_exit::children(runc);
            if let missed_exit::Verdict::Missed { pid, exit_code } =
                watch.look(&children, Instant::now())
            {
                // #2881: runc can miss its command's exit and hang.
                eprintln!(
                    "bun: runc {runc} missed the exit of its command {pid} (exit {exit_code}) \
                     for {} s; killing runc and answering with that exit",
                    missed_exit::GRACE.as_secs()
                );
                // This log goes with the helper's directory; the marker
                // reaches Bun's log through the exec's answer (#2897). Not
                // worth failing the exec over.
                let _ = missed_exit::record(directory);
                // This unreaped child is our own runc, not a recovered PID.
                match kill(Pid::from_raw(runc as i32), Signal::SIGKILL) {
                    Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        if exit_code.is_none() {
            exit_code = observe_exit(owned.child.id())?;
            // runc died of the kill above; the command's own exit is the
            // exec's answer.
            if let (Some(None), Some(code)) = (exit_code, watch.missed_exit()) {
                exit_code = Some(Some(code));
            }
            // A gate slower than the wait above has gone now, so whatever
            // it said is on the channel: a missing program is a start
            // failure, not the gate's exit 1 (#3074).
            if exit_code.is_some() && record.gate == Some(GateReport::Unanswered) {
                record.gate = Some(settle_gate_report(GateReport::Unanswered, &channel));
                persist(directory, record)?;
            }
        }
        for drain in &mut drains {
            drain.drain();
        }
        let executions_retired = exec::poll(&mut executions, exit_code.is_some())?;
        if let Some(code) = exit_code
            && executions_retired
            && retire_children(&mut owned)?
        {
            // Every writer the group held has gone: keep its last words.
            for drain in &mut drains {
                drain.drain();
            }
            record.phase = OwnerPhase::Retiring { exit_code: code };
            persist(directory, record)?;
            drop(listener);
            // Every process has gone, so the cgroup is empty. Remove it
            // before publishing Retired: the next generation's directory,
            // which the agent creates and binds once it sees Retired, must
            // never be the one removed here. A busy one stays for reuse.
            if let Some(cgroup) = workload_cgroup(&record.launch.spec) {
                let _ = std::fs::remove_dir(cgroup);
            }
            complete_retirement(directory, record)?;
            return Ok(());
        }
        // Exec helpers and retirement are written as polling state
        // machines, so they keep the short tick. An owner with nothing in
        // flight sleeps until a client connects, a child exits, the command
        // writes or the owner is cancelled (#2447).
        let busy = exit_code.is_some() || !executions.is_empty() || exec::cancelled();
        let mut sources = vec![listener.as_fd(), wakeup.receiver.as_fd()];
        sources.extend(drains.iter().filter_map(exec::OutputDrain::source));
        // runc's command exiting wakes runc, not this owner, so a helper
        // watching runc looks again on a tick of its own.
        let wait = if busy {
            BUSY_TICK
        } else if watches_runc {
            missed_exit::TICK
        } else {
            IDLE_WAIT
        };
        let wait = lease_wait.map_or(wait, |lease_wait| wait.min(lease_wait));
        wait_for_any(&sources, wait)?;
    }
}

/// Have the kernel SIGKILL a workload under a writer lease when its owner
/// dies (#2114): an owner the OOM killer took can no longer stop it before
/// the lease runs out, and nothing else would. Linux's parent-death signal
/// survives the gate's `exec`. A container's launcher is `runc run`, so
/// there it kills runc, not the container, which outlives it.
#[cfg(target_os = "linux")]
fn die_with_owner(gate: &mut Command) {
    let owner = nix::unistd::getpid();
    // SAFETY: the closure runs in the forked child before `exec` and calls
    // only `prctl` and `getppid`, which are async-signal-safe and allocate
    // nothing; `last_os_error` only reads errno.
    unsafe {
        gate.pre_exec(move || {
            if nix::libc::prctl(
                nix::libc::PR_SET_PDEATHSIG,
                nix::libc::SIGKILL as nix::libc::c_ulong,
                0,
                0,
                0,
            ) == -1
            {
                return Err(io::Error::last_os_error());
            }
            // The owner died before the signal was armed: run nothing.
            if nix::libc::getppid() != owner.as_raw() {
                return Err(io::Error::other("the workload owner has gone"));
            }
            Ok(())
        });
    }
}

/// macOS has no parent-death signal; the lease there rests on the owner
/// alone.
#[cfg(not(target_os = "linux"))]
fn die_with_owner(_gate: &mut Command) {}

/// Keep the fence on a running leased workload standing (#3269): a guardian
/// that died is replaced at once, and a fence that can't work ends the
/// lease, so the workload is killed rather than run unfenced.
fn watch_the_fence(
    fence: Option<&Path>,
    guardian: &mut Option<guardian::Guardian>,
    lease: &mut Option<OwnerLease>,
) {
    let Some(cgroup) = fence else {
        return;
    };
    // #3269: the guardian kills the workload when the lease can't be held.
    let mut end_lease = |why: String| {
        eprintln!("bun: {why}; killing the workload under its writer lease");
        if let Some(held) = lease.as_mut() {
            held.revoke();
        }
    };
    // The cgroup appears when the workload starts in it. Without
    // `cgroup.kill` in it (cgroup v1 or hybrid, or Linux before 5.14) the
    // guardian would have nothing to write to.
    if cgroup.is_dir() && !cgroup.join("cgroup.kill").exists() {
        return end_lease(format!(
            "{} has no cgroup.kill, so nothing could kill it if this owner died              (the writer lease needs cgroup v2 on Linux 5.14 or later)",
            cgroup.display()
        ));
    }
    if guardian.as_ref().is_some_and(guardian::Guardian::gone) {
        *guardian = None;
        match guardian::spawn(cgroup) {
            Ok(next) => {
                eprintln!("bun: the writer lease's guardian died; forked another");
                *guardian = Some(next);
            }
            Err(error) => end_lease(format!(
                "the writer lease's guardian died and no other could start ({error})"
            )),
        }
    }
}

/// Why a workload can't start under the lease it was handed, if it can't.
fn lease_refusal(required: bool, lease: Option<OwnerLease>, now_ns: u64) -> Option<String> {
    match lease {
        None if required => {
            Some("this workload runs under a writer lease, and none was granted".into())
        }
        Some(lease) if !matches!(lease.verdict(now_ns), OwnerVerdict::Run { .. }) => Some(format!(
            "its writer lease runs out {} ms from now, too soon to start",
            lease.expires_ns().saturating_sub(now_ns) / 1_000_000
        )),
        _ => None,
    }
}

/// What the owner has done about its writer lease so far (#2114).
#[derive(Debug, Default)]
struct LeaseEnforcement {
    stop_sent: bool,
    killed: bool,
}

impl LeaseEnforcement {
    /// Act on `lease` now, and say how long the loop may sleep before it
    /// must look again.
    fn enforce(
        &mut self,
        lease: &OwnerLease,
        owned: &OwnedChild,
        record: &OwnerRecord,
    ) -> io::Result<Option<Duration>> {
        let now = boot_clock_ns();
        match lease.verdict(now) {
            OwnerVerdict::Run { look_by_ns } => {
                Ok(Some(Duration::from_nanos(look_by_ns.saturating_sub(now))))
            }
            OwnerVerdict::Stop { kill_at_ns } => {
                if !self.stop_sent {
                    eprintln!(
                        "bun: the writer lease runs out in {} ms; stopping the workload",
                        lease.expires_ns().saturating_sub(now) / 1_000_000
                    );
                    owned.stop(record.launch.spec.stop_signal().to_nix())?;
                    self.stop_sent = true;
                }
                Ok(Some(Duration::from_nanos(kill_at_ns.saturating_sub(now))))
            }
            OwnerVerdict::Kill => {
                if !self.killed {
                    eprintln!(
                        "bun: the writer lease has {} ms left; killing the workload",
                        lease.expires_ns().saturating_sub(now) / 1_000_000
                    );
                    owned.signal(Signal::SIGKILL)?;
                    self.killed = true;
                }
                // Retirement keeps the loop busy from here.
                Ok(None)
            }
        }
    }
}

/// How often the owner's loop turns while an exec or a retirement is in
/// flight.
const BUSY_TICK: Duration = Duration::from_millis(10);

/// Longest an idle owner sleeps without an event. Every event it waits for
/// wakes it, so this is a safety net: a missed wake-up delays work, but
/// never loses it.
const IDLE_WAIT: Duration = Duration::from_secs(5);

/// Where the owner's signal handlers write to wake its loop: the write end
/// of [`Wakeup`]'s channel, or -1 before one is installed.
static WAKE_SENDER: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Wake the owner's loop from a signal handler: the self-pipe trick. Only
/// async-signal-safe calls: an atomic load and `write(2)`, with `errno`
/// saved around them so the interrupted code sees its own.
pub(super) extern "C" fn wake(_: nix::libc::c_int) {
    let saved = nix::errno::Errno::last_raw();
    let sender = WAKE_SENDER.load(std::sync::atomic::Ordering::Relaxed);
    if sender >= 0 {
        // SAFETY: `sender` is the open, non-blocking write end that
        // `Wakeup` keeps for the owner's whole life, and the buffer is a
        // one-byte static. A full channel already holds a wake-up, so a
        // failed write loses nothing.
        unsafe { nix::libc::write(sender, b"!".as_ptr().cast(), 1) };
    }
    nix::errno::Errno::set_raw(saved);
}

/// The owner's wake-up channel. SIGCHLD, for the workload, an exec helper
/// or an adopted orphan exiting, and SIGTERM, for cancellation, each write
/// a byte to it, so a loop sleeping in [`wait_for_any`] wakes at once.
struct Wakeup {
    receiver: UnixStream,
    /// Kept open for the handlers, which write to its descriptor.
    _sender: UnixStream,
}

impl Wakeup {
    /// Open the channel and route SIGCHLD to it.
    fn install() -> io::Result<Self> {
        use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, sigaction};
        use std::os::fd::AsRawFd;
        let (receiver, sender) = UnixStream::pair()?;
        receiver.set_nonblocking(true)?;
        sender.set_nonblocking(true)?;
        WAKE_SENDER.store(sender.as_raw_fd(), std::sync::atomic::Ordering::Relaxed);
        // A stopped or continued child changes nothing the loop acts on.
        let action = SigAction::new(
            SigHandler::Handler(wake),
            SaFlags::SA_RESTART | SaFlags::SA_NOCLDSTOP,
            SigSet::empty(),
        );
        // SAFETY: this pre-Tokio helper is single-threaded, and `wake` only
        // makes async-signal-safe calls.
        unsafe { sigaction(Signal::SIGCHLD, &action) }.map_err(io::Error::from)?;
        Ok(Self {
            receiver,
            _sender: sender,
        })
    }

    /// Read every pending wake-up byte.
    fn clear(&self) {
        let mut bytes = [0u8; 64];
        while matches!((&self.receiver).read(&mut bytes), Ok(read) if read > 0) {}
    }
}

/// Sleep until one of `sources` is readable (or hung up), or `timeout`
/// passes. A signal that interrupts the wait counts as a wake-up.
fn wait_for_any(sources: &[std::os::fd::BorrowedFd<'_>], timeout: Duration) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let mut polled: Vec<nix::libc::pollfd> = sources
        .iter()
        .map(|source| nix::libc::pollfd {
            fd: source.as_raw_fd(),
            events: nix::libc::POLLIN,
            revents: 0,
        })
        .collect();
    let milliseconds =
        nix::libc::c_int::try_from(timeout.as_millis()).unwrap_or(nix::libc::c_int::MAX);
    // SAFETY: `polled` is a live array of `polled.len()` initialised
    // `pollfd`s, each naming a descriptor its borrow keeps open for the call.
    let result = unsafe {
        nix::libc::poll(
            polled.as_mut_ptr(),
            polled.len() as nix::libc::nfds_t,
            milliseconds,
        )
    };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}

/// Wait up to `timeout` for the execution gate to say whether its `exec`
/// worked: silence until the channel closes means it did. Never fails: a
/// gate that hasn't finished by then is recorded as unanswered, and
/// [`settle_gate_report`] reads its answer once it has exited.
fn await_gate_report(channel: &UnixStream, timeout: Duration) -> GateReport {
    if channel.set_read_timeout(Some(timeout)).is_err() {
        // macOS refuses a read timeout on a socket whose peer has closed
        // (EINVAL): the gate has already reported and exited, so its whole
        // answer is waiting and a read that can't block takes it (#3074).
        return settle_gate_report(GateReport::Unanswered, channel);
    }
    let mut bytes = Vec::new();
    let read = channel.take(GATE_REPORT_LIMIT).read_to_end(&mut bytes);
    match read {
        Ok(_) => parse_gate_report(&bytes),
        Err(_) => GateReport::Unanswered,
    }
}

/// The answer of a gate [`await_gate_report`] stopped waiting for, read
/// after the gate's process has exited (#3074). Its copy of the channel is
/// gone then, so the channel holds the whole report, or nothing if the
/// gate handed over to its command. Never blocks: a channel something
/// still holds open, or one that can't be read, leaves the report
/// unanswered. Any other report is returned as it is.
fn settle_gate_report(report: GateReport, channel: &UnixStream) -> GateReport {
    if report != GateReport::Unanswered {
        return report;
    }
    let mut bytes = Vec::new();
    let read = channel
        .set_nonblocking(true)
        .and_then(|()| channel.take(GATE_REPORT_LIMIT).read_to_end(&mut bytes));
    match read {
        Ok(_) => parse_gate_report(&bytes),
        Err(_) => GateReport::Unanswered,
    }
}

/// A complete gate report: empty means the gate's `exec` worked.
fn parse_gate_report(bytes: &[u8]) -> GateReport {
    if bytes.is_empty() {
        return GateReport::Closed;
    }
    serde_json::from_slice(bytes).unwrap_or_else(|error| GateReport::Failed {
        errno: None,
        reason: format!("unreadable execution gate report: {error}"),
    })
}

/// Whether no process remains in the execution gate's process group.
///
/// The gate leads its own group, so its PID is also the group ID. This sends
/// the null signal, which only asks the kernel whether the group exists, so it
/// can never disturb a process that later reuses the ID. A reused group, or a
/// zombie awaiting its reaper, reads as present; the caller just retries.
pub(crate) fn process_group_absent(leader: u32) -> io::Result<bool> {
    let group =
        i32::try_from(leader).map_err(|_| io::Error::other("invalid recorded process group"))?;
    match nix::sys::signal::killpg(Pid::from_raw(group), None) {
        Ok(()) | Err(nix::errno::Errno::EPERM) => Ok(false),
        Err(nix::errno::Errno::ESRCH) => Ok(true),
        Err(error) => Err(io::Error::from(error)),
    }
}

/// Tidy a `Retiring` launch's directory and remove its socket, then
/// publish `Retired`. The caller holds the owner lock.
pub(crate) fn complete_retirement(directory: &Path, record: &mut OwnerRecord) -> io::Result<()> {
    let OwnerPhase::Retiring { exit_code } = record.phase else {
        return Err(io::Error::other("process retirement has no absence proof"));
    };
    // Retiring already proves the launch has stopped for good, and tidying
    // first means whoever reads Retired finds it tidy. Tidying is
    // housekeeping, though: the launch retires whether or not it works, and
    // startup recovery tries again (#2363).
    if let Err(error) = remove_leftovers(directory) {
        crate::diag!(
            "process owner: cannot tidy {} on retirement: {error}",
            directory.display()
        );
    }
    remove_control_socket(record)?;
    record.phase = OwnerPhase::Retired { exit_code };
    persist(directory, record)
}

/// Remove `record`'s private control socket and its directory, if present.
pub(crate) fn remove_control_socket(record: &OwnerRecord) -> io::Result<()> {
    let socket = socket_path(record);
    let parent = socket
        .parent()
        .ok_or_else(|| io::Error::other("invalid socket path"))?;
    match validate_socket_directory(parent) {
        Ok(()) => {
            remove_socket(&socket)?;
            std::fs::remove_dir(parent)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Remove what a crash or power loss can leave in a finished launch's
/// directory: the temporaries of atomic writes that never got their rename,
/// and `exec-*` helper directories that no helper can still use (#2363).
///
/// Call it only while holding `directory`'s owner lock, with its launch
/// retiring, retired or cancelled: then no owner can write its record or
/// start another helper. A helper that still holds its own lock, or whose command
/// still runs, keeps its directory.
pub(crate) fn remove_leftovers(directory: &Path) -> io::Result<()> {
    // One entry that fails mustn't keep the rest (#3065): every entry is
    // tried, and the first error is still returned.
    let mut first_error = crate::sesame::identity::remove_abandoned_atomic_writes(directory).err();
    for entry in std::fs::read_dir(directory)? {
        if let Err(error) = remove_leftover_entry(entry) {
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Remove one entry of a launch's directory if it's a finished helper's.
fn remove_leftover_entry(entry: io::Result<std::fs::DirEntry>) -> io::Result<()> {
    let entry = entry?;
    let helper = entry
        .file_name()
        .to_str()
        .is_some_and(|name| name.starts_with("exec-"));
    // `file_type` doesn't follow a symlink, so only a real directory
    // is ever removed.
    if helper && entry.file_type()?.is_dir() {
        remove_finished_helper(&entry.path())?;
    }
    Ok(())
}

/// Remove one exec helper's directory if nothing can still use it.
fn remove_finished_helper(directory: &Path) -> io::Result<()> {
    if crate::durable::validate_directory(directory).is_err() {
        return Ok(());
    }
    // A live helper owner holds this lock for its whole life. Holding it
    // also fences one that was spawned but hasn't started: it can't lock a
    // directory that has gone.
    let _helper = match lock_owner(directory) {
        Ok(lock) => lock,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::NotFound
            ) =>
        {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let record = match load(directory) {
        Ok(record) => Some(record),
        // Its parent created the directory and crashed before the record:
        // no helper was ever started for it.
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        // An unreadable record proves nothing, so it stays for a person.
        Err(_) => return Ok(()),
    };
    if let Some(record) = &record {
        let finished = match record.phase {
            OwnerPhase::Prepared
            | OwnerPhase::Cancelled
            | OwnerPhase::Retiring { .. }
            | OwnerPhase::Retired { .. } => true,
            OwnerPhase::Running { pid } => {
                from_previous_boot(record)? || process_group_absent(pid)?
            }
        };
        if !finished {
            return Ok(());
        }
        remove_control_socket(record)?;
    }
    match std::fs::remove_dir_all(directory) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// The control socket an owner has bound. Dropping it removes the socket
/// and its private directory, so an owner that stops on an error, not only
/// one that retires, leaves nothing in `/tmp`: a dead owner's socket answers
/// nobody, and a test's launch directory, gone with its `TempDir`, left no
/// record for recovery to tidy from (#3039). Only a SIGKILL skips it, and
/// Bun's recovery removes that one when it retires the launch.
///
/// A client that connects as the owner exits now sees `NotFound` where it
/// saw `ConnectionRefused` for the moment between the owner's exit and
/// this removal. Both say the owner is gone; `NotFound` is the answer
/// retirement always gave, and the only difference is that a request
/// doesn't ask a dead owner again (`dropped_connection` retries refusals).
struct BoundSocket {
    path: PathBuf,
}

impl Drop for BoundSocket {
    fn drop(&mut self) {
        let Some(parent) = self.path.parent() else {
            return;
        };
        if validate_socket_directory(parent).is_ok() && remove_socket(&self.path).is_ok() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

pub(crate) fn validate_socket_directory(directory: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(directory)?;
    if !metadata.is_dir()
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.mode() & 0o777 != 0o700
    {
        return Err(io::Error::other("invalid private process socket directory"));
    }
    Ok(())
}

pub(crate) fn remove_socket(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::FileTypeExt;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => std::fs::remove_file(path),
        Ok(_) => Err(io::Error::other("unexpected file at process owner socket")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// The workload cgroup a host command joins: the one its spec names under
/// Reliaburger's own hierarchy, on rootful cgroup v2 Linux. The agent binds
/// that cgroup to the workload's namespace before start, which is how
/// namespace isolation holds host commands too. `None` elsewhere.
pub(crate) fn workload_cgroup(spec: &super::oci::OciSpec) -> Option<PathBuf> {
    if !cfg!(target_os = "linux")
        || !nix::unistd::geteuid().is_root()
        || !Path::new("/sys/fs/cgroup/cgroup.controllers").exists()
    {
        return None;
    }
    spec.linux
        .host_cgroup_path()
        .filter(|path| path.starts_with("/sys/fs/cgroup/reliaburger"))
}

/// Move the calling process into its workload cgroup before user code runs.
/// Writing `0` to `cgroup.procs` moves the writer itself.
fn enter_workload_cgroup(spec: &super::oci::OciSpec) -> io::Result<()> {
    let Some(cgroup) = workload_cgroup(spec) else {
        return Ok(());
    };
    std::fs::create_dir_all(&cgroup)?;
    std::fs::write(cgroup.join("cgroup.procs"), "0")
        .map_err(|error| io::Error::other(format!("cannot join workload cgroup: {error}")))
}

/// Raise the calling process's `oom_score_adj` to the one its spec asks for,
/// before user code runs, so the workload outranks Bun for the kernel's
/// OOM killer (#984). The gate inherits Bun's own score (-900 under the
/// units we ship), so without this a host workload was as protected as Bun.
///
/// Only ever raises: a lower score than the inherited one would need
/// privilege and would protect a workload, which no spec should do. runc
/// applies the same field to container workloads itself. Linux only.
fn raise_oom_score(spec: &super::oci::OciSpec) -> io::Result<()> {
    let Some(wanted) = spec.process.oom_score_adj else {
        return Ok(());
    };
    if !cfg!(target_os = "linux") {
        return Ok(());
    }
    let path = Path::new("/proc/self/oom_score_adj");
    let current: i32 = std::fs::read_to_string(path)?
        .trim()
        .parse()
        .map_err(|error| io::Error::other(format!("unreadable oom_score_adj: {error}")))?;
    if wanted <= current {
        return Ok(());
    }
    std::fs::write(path, wanted.to_string())
        .map_err(|error| io::Error::other(format!("cannot raise oom_score_adj: {error}")))
}

/// Run the child's internal gate and replace it with the foreground command.
///
/// EOF, malformed activation or a mismatched durable child identity refuses
/// before user code. The gate PID remains the workload PID across `exec`.
pub fn run_execution_gate(directory: &Path) -> io::Result<()> {
    // A close-on-exec copy of the owner's channel. A successful `exec`
    // closes it silently; a failure is written on it below (#905).
    let report = io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map(UnixStream::from)
        .ok();
    let (error, errno) = match activate_execution(directory).and_then(|record| {
        let stdin = gate_stdin(&record)?;
        // The gate inherited any signal Bun was started ignoring, through
        // its owner. The workload must not, or it never sees its stop
        // signal and every stop waits out the grace.
        crate::grill::stop::restore_default_stop_signals()?;
        Ok((record, stdin))
    }) {
        Ok((record, stdin)) => {
            let error = Command::new(&record.command[0])
                .args(&record.command[1..])
                .env_clear()
                .envs(&record.environment)
                .stdin(stdin)
                .exec();
            let errno = error.raw_os_error();
            (error, errno)
        }
        Err(error) => (error, None),
    };
    if let Some(mut report) = report {
        // The owner may already be gone; the error below still reaches the log.
        let failure = GateReport::Failed {
            errno,
            reason: error.to_string(),
        };
        // One write, so an owner that stopped waiting mid-report never
        // reads half of it (#3074).
        if let Ok(bytes) = serde_json::to_vec(&failure) {
            let _ = report.write_all(&bytes);
        }
    }
    Err(error)
}

/// The command's stdin: nothing for a workload or a one-shot exec, and
/// for a streaming exec (#710) the descriptor its owner left at 3. A
/// terminal becomes the command's controlling terminal here: the gate
/// leads its own session, and keeps it across `exec`.
fn gate_stdin(record: &OwnerRecord) -> io::Result<Stdio> {
    let Some(stdio) = record.stdio else {
        return Ok(Stdio::null());
    };
    let stdin = exec::claim_gate_stdin()?;
    if stdio.terminal {
        use std::os::fd::AsRawFd;
        // SAFETY: `stdin` is open for the call, and TIOCSCTTY takes an
        // integer argument, not a pointer. It fails cleanly when this
        // process isn't a session leader or the descriptor isn't a terminal.
        let result = unsafe { nix::libc::ioctl(stdin.as_raw_fd(), nix::libc::TIOCSCTTY as _, 0) };
        if result == -1 {
            return Err(io::Error::other(format!(
                "cannot take the exec terminal: {}",
                io::Error::last_os_error()
            )));
        }
    }
    Ok(Stdio::from(stdin))
}

/// Wait for activation and check it against the durable record, joining the
/// workload's cgroup and taking the workload's OOM score. Returns the record
/// whose command the gate runs.
fn activate_execution(directory: &Path) -> io::Result<OwnerRecord> {
    let mut activation = [0u8; 9];
    io::stdin()
        .read_exact(&mut activation)
        .map_err(|error| io::Error::other(format!("execution activation failed: {error}")))?;
    if &activation != b"activate\n" {
        return Err(io::Error::other("invalid execution activation"));
    }
    let record = load(directory)?;
    if !matches!(record.phase, OwnerPhase::Running { pid } if pid == std::process::id()) {
        return Err(io::Error::other(
            "execution activation has no matching durable owner",
        ));
    }
    enter_workload_cgroup(&record.launch.spec)?;
    raise_oom_score(&record.launch.spec)?;
    Ok(record)
}

struct OwnedChild {
    child: Child,
    reaped: bool,
}

impl OwnedChild {
    /// Send `signal` to the root, then to the rest of its process group.
    ///
    /// The root goes first because its exit code is the one retirement
    /// records. macOS delivers a group signal to one member at a time,
    /// newest first, so a group-only kill reaches a shell's children before
    /// the shell. A shell blocked in `wait` then wakes and can `exit 0`
    /// before its own SIGKILL lands, and a killed command would read as a
    /// clean exit (#916). Signalled first, the root can't run again, so it
    /// reports the signal unless it had already exited on its own.
    fn signal(&self, signal: Signal) -> io::Result<()> {
        if self.reaped {
            return Ok(());
        }
        // The root is this owner's unreaped child and no other thread reaps
        // it, so neither its PID nor its group identifier can be recycled
        // between observing exit and sending the signal.
        let root = self.child.id() as i32;
        if observe_exit(self.child.id())?.is_none() {
            match kill(Pid::from_raw(root), signal) {
                Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
                Err(error) => return Err(error.into()),
            }
        }
        match kill(Pid::from_raw(-root), signal) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
            // XNU answers EPERM when no member of the group accepts the
            // signal, and it skips zombies and processes already exiting.
            // The root, which was just signalled directly, stays in that exit
            // window until `waitid` can report it, so the owner's next tick
            // lands there under load (#318). A real permission refusal on the
            // root already failed above, and complete retirement still checks
            // every group member before the owner publishes absence.
            #[cfg(target_os = "macos")]
            Err(nix::errno::Errno::EPERM) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

impl OwnedChild {
    /// Send the workload its stop `signal`, then SIGCONT.
    ///
    /// A workload that Smoker paused (SIGSTOP) can't run a handler for its
    /// stop signal until it runs again, so it would sit out its whole grace
    /// and die by SIGKILL. SIGCONT lets it shut down at once; one that isn't
    /// stopped ignores it.
    fn stop(&self, signal: Signal) -> io::Result<()> {
        self.signal(signal)?;
        self.signal(Signal::SIGCONT)
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.signal(Signal::SIGKILL);
            // An error never publishes Retired; durable uncertainty remains.
        }
    }
}

/// None means no exit yet; Some(None) means an observed signal termination.
fn observe_exit(pid: u32) -> io::Result<Option<Option<i32>>> {
    let mut info = std::mem::MaybeUninit::<nix::libc::siginfo_t>::zeroed();
    // SAFETY: the caller exclusively owns this unreaped child. The POD output
    // has its exact C layout and valid zeroed storage; WNOHANG bounds the call.
    let result = unsafe {
        nix::libc::waitid(
            nix::libc::P_PID,
            pid as nix::libc::id_t,
            info.as_mut_ptr(),
            nix::libc::WEXITED | nix::libc::WNOHANG | nix::libc::WNOWAIT,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: waitid succeeded with a zero-initialised siginfo_t. Reading the
    // child-event fields is valid; zero si_pid represents no available event.
    let info = unsafe { info.assume_init() };
    // SAFETY: successful waitid initialised the child-event discriminator.
    let observed = unsafe { info.si_pid() };
    if observed == 0 {
        return Ok(None);
    }
    if observed != pid as i32 {
        return Err(io::Error::other("unexpected child exit identity"));
    }
    let code = match info.si_code {
        // SAFETY: si_pid and si_code identified this child's exit, whose
        // status is valid.
        nix::libc::CLD_EXITED => Some(unsafe { info.si_status() }),
        nix::libc::CLD_KILLED | nix::libc::CLD_DUMPED => None,
        // XNU reports a stopped child even though only WEXITED was asked for.
        // A paused workload hasn't exited: reading this as an exit sent the
        // owner into a blocking wait and silenced it for good.
        _ => return Ok(None),
    };
    Ok(Some(code))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    nonce: String,
    action: Action,
    #[serde(default)]
    command: Vec<String>,
    /// For `attach`: the three descriptors sent with the request are one
    /// terminal.
    #[serde(default)]
    tty: bool,
    /// For `lease`: the new expiry on this boot's clock (#2114).
    #[serde(default)]
    expires_ns: Option<u64>,
    /// For `lease`: the epoch the grant is for (#2114).
    #[serde(default)]
    epoch: Option<u64>,
    /// For `lease`: the recovery epoch of the council that granted it
    /// (#3294). Absent means 0, a council no recovery started.
    #[serde(default)]
    recovery_epoch: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Status,
    Exec,
    /// A streaming exec (#710): run `command` on the stdin, stdout and
    /// stderr descriptors sent with the request, and answer with its exit
    /// code once it has gone.
    Attach,
    Terminate,
    Kill,
    /// Extend the writer lease to `expires_ns` (#2114). Never shortens it.
    Lease,
    /// End the writer lease now (#2114): the leader said this node no
    /// longer holds the app. The workload is killed at once.
    Revoke,
}

/// Most descriptors one request may carry: a streaming exec's stdin,
/// stdout and stderr.
const REQUEST_DESCRIPTORS: usize = 3;

/// Read one request line from `socket`, and the descriptors sent with it.
///
/// Every descriptor that arrives is owned, and close-on-exec, before
/// anything can fail, so a malformed request never leaks one into a child.
fn read_request(socket: &UnixStream) -> io::Result<(Vec<u8>, Vec<std::os::fd::OwnedFd>)> {
    use nix::sys::socket::{ControlMessageOwned, MsgFlags, recvmsg};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let mut bytes = Vec::new();
    let mut descriptors: Vec<OwnedFd> = Vec::new();
    let mut buffer = [0u8; 4096];
    while !bytes.contains(&b'\n') && bytes.len() <= exec::REQUEST_LIMIT {
        let mut space = nix::cmsg_space!([std::os::fd::RawFd; REQUEST_DESCRIPTORS]);
        let (read, truncated) = {
            let mut slices = [io::IoSliceMut::new(&mut buffer)];
            // Linux installs the descriptors close-on-exec at once; macOS
            // can't, and they're marked straight after below.
            #[cfg(target_os = "linux")]
            let flags = MsgFlags::MSG_CMSG_CLOEXEC;
            #[cfg(not(target_os = "linux"))]
            let flags = MsgFlags::empty();
            let message = recvmsg::<()>(socket.as_raw_fd(), &mut slices, Some(&mut space), flags)
                .map_err(io::Error::from)?;
            for control in message.cmsgs().map_err(io::Error::from)? {
                if let ControlMessageOwned::ScmRights(received) = control {
                    for fd in received {
                        // SAFETY: the kernel has just installed `fd` in this
                        // process for this message; nothing else knows it.
                        descriptors.push(unsafe { OwnedFd::from_raw_fd(fd) });
                    }
                }
            }
            (message.bytes, message.flags.contains(MsgFlags::MSG_CTRUNC))
        };
        for fd in &descriptors {
            super::exec_stream::set_close_on_exec(fd)?;
        }
        if truncated || descriptors.len() > REQUEST_DESCRIPTORS {
            return Err(io::Error::other(
                "too many descriptors with an owner request",
            ));
        }
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read]);
    }
    if let Some(end) = bytes.iter().position(|byte| *byte == b'\n') {
        bytes.truncate(end + 1);
    }
    Ok((bytes, descriptors))
}

/// Whether the client that sent the request on `socket` is still there.
///
/// A client never half-closes, so an end of file means it has gone. So does
/// a stray byte, which `exec::poll` takes the same way.
fn caller_waits(socket: &UnixStream) -> bool {
    use nix::errno::Errno;
    use nix::sys::socket::{MsgFlags, recv};
    use std::os::fd::AsRawFd;
    let flags = MsgFlags::MSG_PEEK | MsgFlags::MSG_DONTWAIT;
    loop {
        match recv(socket.as_raw_fd(), &mut [0u8; 1], flags) {
            Err(Errno::EINTR) => {}
            answer => return matches!(answer, Err(Errno::EAGAIN)),
        }
    }
}

/// Most clients one turn of the owner's loop answers before it goes back
/// to watching its workload and exec helpers.
const CLIENTS_PER_TURN: usize = 32;

/// Longest one turn of the owner's loop spends answering clients before it
/// goes back to its workload (#2304). Each client may take 100 ms to read
/// and 100 ms to write, so 32 slow ones would hold a turn for over 6 s, and
/// a SIGKILL, an orphan or the workload's exit would wait behind them. A
/// client already being answered finishes, so a turn ends within this plus
/// one client's 200 ms.
const TURN_BUDGET: Duration = Duration::from_millis(250);

/// Answer the clients waiting on `listener`, up to [`CLIENTS_PER_TURN`] and
/// for no longer than [`TURN_BUDGET`], and return how many there were.
fn serve_waiting_clients(
    listener: &UnixListener,
    mut serve: impl FnMut(UnixStream),
) -> io::Result<usize> {
    let started = Instant::now();
    let mut served = 0;
    while served < CLIENTS_PER_TURN && started.elapsed() < TURN_BUDGET {
        match listener.accept() {
            Ok((connection, _)) => {
                serve(connection);
                served += 1;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) => return Err(error),
        }
    }
    Ok(served)
}

fn respond(
    mut socket: UnixStream,
    directory: &Path,
    record: &OwnerRecord,
    child: &OwnedChild,
    executions: &mut Vec<exec::Execution>,
    lease: &mut Option<OwnerLease>,
) -> io::Result<()> {
    // macOS hands out accepted sockets non-blocking, like the listener.
    // The owner now accepts the moment a client connects, often before its
    // request has arrived, so the read must wait for it, up to its timeout.
    socket.set_nonblocking(false)?;
    socket.set_read_timeout(Some(Duration::from_millis(100)))?;
    socket.set_write_timeout(Some(Duration::from_millis(100)))?;
    let (bytes, descriptors) = read_request(&socket)?;
    let response = if bytes.len() > exec::REQUEST_LIMIT || bytes.last() != Some(&b'\n') {
        serde_json::json!({"error": "invalid owner request size"})
    } else {
        match serde_json::from_slice::<Request>(&bytes) {
            Ok(request) if request.nonce != record.nonce => {
                serde_json::json!({"error": "owner generation mismatch"})
            }
            Ok(request) => match request.action {
                Action::Status => serde_json::json!({"phase": record.phase}),
                Action::Lease | Action::Revoke => answer_lease(lease, &request),
                // The request can have waited here while its caller gave up,
                // if this owner stalled (#3401). The caller has heard that
                // the exec failed and may have run it again, so starting it
                // now could run it twice. One that leaves after this look
                // has its command cancelled on the next poll.
                Action::Exec | Action::Attach if !caller_waits(&socket) => return Ok(()),
                Action::Exec => {
                    if observe_exit(child.child.id())?.is_some() || exec::cancelled() {
                        serde_json::json!({"error": "workload is stopping"})
                    } else {
                        match exec::Execution::launch(
                            directory,
                            record,
                            request.command,
                            socket.try_clone()?,
                            executions,
                            None,
                        ) {
                            Ok(()) => return Ok(()),
                            Err(error) => serde_json::json!({"error": error.to_string()}),
                        }
                    }
                }
                Action::Attach => {
                    if observe_exit(child.child.id())?.is_some() || exec::cancelled() {
                        serde_json::json!({"error": "workload is stopping"})
                    } else {
                        match <[std::os::fd::OwnedFd; REQUEST_DESCRIPTORS]>::try_from(descriptors) {
                            Err(_) => serde_json::json!({
                                "error": "a streaming exec needs its stdin, stdout and stderr"
                            }),
                            Ok(descriptors) => match exec::Execution::launch(
                                directory,
                                record,
                                request.command,
                                socket.try_clone()?,
                                executions,
                                Some(exec::HandedIn {
                                    terminal: request.tty,
                                    descriptors,
                                }),
                            ) {
                                Ok(()) => return Ok(()),
                                Err(error) => serde_json::json!({"error": error.to_string()}),
                            },
                        }
                    }
                }
                action => match match action {
                    // The app's own stop signal (#1121), from the spec this
                    // owner was launched with.
                    Action::Terminate => child.stop(record.launch.spec.stop_signal().to_nix()),
                    _ => child.signal(Signal::SIGKILL),
                } {
                    Ok(()) => serde_json::json!({"accepted": true}),
                    Err(error) => serde_json::json!({"error": error.to_string()}),
                },
            },
            Err(_) => serde_json::json!({"error": "invalid owner request"}),
        }
    };
    serde_json::to_writer(&mut socket, &response)?;
    socket.write_all(b"\n")
}

/// Extend or end the writer lease, for a workload that runs under one. A
/// workload started without one stays without: a lease can't begin after
/// the start, or the leader could count a home as fenced that never was.
fn answer_lease(lease: &mut Option<OwnerLease>, request: &Request) -> serde_json::Value {
    let Some(held) = lease.as_mut() else {
        return serde_json::json!({"error": "this workload doesn't run under a writer lease"});
    };
    match request.action {
        Action::Revoke => {
            held.revoke();
            serde_json::json!({"expires_ns": 0})
        }
        _ => match (request.epoch, request.expires_ns) {
            (Some(epoch), Some(expires_ns)) => match held.extend(WriterLease {
                epoch,
                expires_ns,
                recovery_epoch: request.recovery_epoch,
            }) {
                Ok(expires_ns) => serde_json::json!({"expires_ns": expires_ns}),
                Err(error) => serde_json::json!({"error": error.to_string()}),
            },
            _ => serde_json::json!({"error": "a lease request names its epoch and expiry"}),
        },
    }
}

#[cfg(target_os = "linux")]
fn become_subreaper() -> io::Result<()> {
    // SAFETY: this helper is single-threaded and owns no unrelated children.
    // The scalar prctl operation makes orphaned descendants its own children.
    let result = unsafe { nix::libc::prctl(nix::libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
fn become_subreaper() -> io::Result<()> {
    Ok(())
}

/// Reap exited orphans that the subreaper adopted while the workload runs.
///
/// A double-forking workload hands its grandchildren to this owner. Without
/// reaping, each one stays a zombie until the whole generation retires. The
/// root child and exec helpers are left alone: `observe_exit` and each
/// execution still need their exit statuses, and reaping would discard them.
#[cfg(target_os = "linux")]
fn reap_orphans(root: u32, executions: &[exec::Execution]) -> io::Result<()> {
    use nix::sys::wait::{Id, WaitPidFlag, waitid, waitpid};
    loop {
        // WNOWAIT only peeks, so a tracked child's status stays in place.
        let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT;
        let pid = match waitid(Id::All, flags) {
            Ok(status) => status.pid(),
            Err(nix::errno::Errno::ECHILD) => None,
            Err(error) => return Err(error.into()),
        };
        let Some(pid) = pid else {
            return Ok(());
        };
        let raw = pid.as_raw() as u32;
        if raw == root
            || executions
                .iter()
                .any(|execution| execution.child_id() == Some(raw))
        {
            // Its own waiter collects it this tick; orphans wait for the next.
            return Ok(());
        }
        // Only this single-threaded owner reaps, so the peeked PID is still
        // that exited orphan.
        waitpid(pid, Some(WaitPidFlag::WNOHANG))?;
    }
}

/// macOS has no subreaper, so launchd adopts and reaps orphaned descendants.
#[cfg(target_os = "macos")]
fn reap_orphans(_root: u32, _executions: &[exec::Execution]) -> io::Result<()> {
    Ok(())
}

#[cfg(target_os = "linux")]
fn retire_children(owner: &mut OwnedChild) -> io::Result<bool> {
    use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
    if !owner.reaped {
        owner.signal(Signal::SIGKILL)?;
    }
    // The subreaper can acquire grandchildren after their parents die. The
    // list locates children to signal; only waitpid(ECHILD) proves completion.
    let children =
        std::fs::read_to_string(format!("/proc/self/task/{}/children", std::process::id()))?;
    for value in children.split_whitespace() {
        let pid: u32 = value.parse().map_err(io::Error::other)?;
        match observe_exit(pid) {
            Ok(None) => {
                // It remains our unreaped child, even if it exits now.
                match kill(Pid::from_raw(pid as i32), Signal::SIGKILL) {
                    Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            Ok(Some(_)) => {}
            Err(error) if error.raw_os_error() == Some(nix::libc::ECHILD) => {}
            Err(error) => return Err(error),
        }
    }
    loop {
        match waitpid(Pid::from_raw(-1), Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::Exited(pid, _) | WaitStatus::Signaled(pid, _, _)) => {
                if pid.as_raw() == owner.child.id() as i32 {
                    owner.reaped = true;
                }
            }
            Err(nix::errno::Errno::ECHILD) => return Ok(true),
            Ok(_) => return Ok(false),
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(target_os = "macos")]
fn retire_children(owner: &mut OwnedChild) -> io::Result<bool> {
    // XNU snapshots matching live and zombie process IDs under proc_list_lock.
    // A short buffer cannot establish absence: grow and retry instead.
    const PROC_PGRP_ONLY: u32 = 2;
    let mut pids = vec![0i32; 64];
    loop {
        let capacity = std::mem::size_of_val(pids.as_slice());
        // SAFETY: the vector provides aligned writable storage of capacity
        // bytes. The retained child pins the queried process-group identity.
        let bytes = unsafe {
            nix::libc::proc_listpids(
                PROC_PGRP_ONLY,
                owner.child.id(),
                pids.as_mut_ptr().cast(),
                capacity as i32,
            )
        };
        if bytes <= 0 {
            return Err(io::Error::other("cannot inspect owned process group"));
        }
        let bytes = bytes as usize;
        if bytes > capacity || !bytes.is_multiple_of(std::mem::size_of::<i32>()) {
            return Err(io::Error::other("invalid process group snapshot size"));
        }
        if bytes == capacity {
            if pids.len() >= 1_048_576 {
                return Err(io::Error::other("process group snapshot exceeds limit"));
            }
            pids.resize(pids.len() * 2, 0);
            continue;
        }
        pids.truncate(bytes / std::mem::size_of::<i32>());
        if !pids.contains(&(owner.child.id() as i32)) {
            return Err(io::Error::other(
                "owned child missing from process group snapshot",
            ));
        }
        if pids
            .iter()
            .any(|pid| *pid != 0 && *pid != owner.child.id() as i32)
        {
            // Zombie-only groups can refuse signals on macOS. Their members
            // must still disappear from the snapshot before retirement.
            match owner.signal(Signal::SIGKILL) {
                Ok(()) => {}
                Err(error) if error.raw_os_error() == Some(nix::libc::EPERM) => {}
                Err(error) => return Err(error),
            }
            return Ok(false);
        }
        // Never block: this owner is single-threaded, and while it waits it
        // answers nobody, so nothing could stop or even see the workload.
        if owner.child.try_wait()?.is_none() {
            return Ok(false);
        }
        owner.reaped = true;
        return Ok(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A gate whose `exec` failed is a start failure carrying the errno and
    /// the system's text for it (#2830); a gate that handed over, or never
    /// answered, isn't one.
    #[test]
    fn a_failed_gate_exec_is_a_start_failure_with_its_errno() {
        let missing = GateReport::Failed {
            errno: Some(nix::libc::ENOENT),
            reason: "No such file or directory (os error 2)".to_string(),
        };
        assert_eq!(
            missing.start_failure(),
            Some(crate::grill::StartFailure {
                errno: Some(nix::libc::ENOENT),
                reason: "No such file or directory".to_string(),
            })
        );
        let before_exec = GateReport::Failed {
            errno: None,
            reason: "cannot join workload cgroup: denied".to_string(),
        };
        assert_eq!(
            before_exec.start_failure(),
            Some(crate::grill::StartFailure {
                errno: None,
                reason: "cannot join workload cgroup: denied".to_string(),
            })
        );
        assert_eq!(GateReport::Closed.start_failure(), None);
        assert_eq!(GateReport::Unanswered.start_failure(), None);
    }

    /// #3074: on a loaded host the gate took longer than the owner's wait to
    /// say its `exec` failed, so a missing program was answered as the
    /// gate's exit 1. A report that comes after the wait is read once the
    /// gate has gone.
    #[test]
    fn a_gate_report_that_comes_after_the_wait_is_read_once_the_gate_has_gone() {
        let (owner, mut gate) = UnixStream::pair().unwrap();
        let report = await_gate_report(&owner, Duration::from_millis(10));
        assert_eq!(report, GateReport::Unanswered);
        let failure = GateReport::Failed {
            errno: Some(nix::libc::ENOENT),
            reason: "No such file or directory (os error 2)".to_string(),
        };
        serde_json::to_writer(&mut gate, &failure).unwrap();
        drop(gate);
        assert_eq!(settle_gate_report(report, &owner), failure);
    }

    /// #3074: a gate that failed and exited before the owner began to wait
    /// is still a start failure. macOS refuses to set a read timeout on a
    /// socket whose peer has gone (EINVAL), and that refusal was taken for
    /// a gate that never answered.
    #[test]
    fn a_gate_that_reported_and_exited_before_the_wait_is_still_heard() {
        let (owner, mut gate) = UnixStream::pair().unwrap();
        let failure = GateReport::Failed {
            errno: Some(nix::libc::ENOENT),
            reason: "No such file or directory (os error 2)".to_string(),
        };
        gate.write_all(&serde_json::to_vec(&failure).unwrap())
            .unwrap();
        drop(gate);
        assert_eq!(await_gate_report(&owner, GATE_REPORT_TIMEOUT), failure);
    }

    /// A gate that handed over to its command after the wait closed the
    /// channel with nothing on it: the command ran.
    #[test]
    fn a_gate_that_closed_after_the_wait_is_settled_as_closed() {
        let (owner, gate) = UnixStream::pair().unwrap();
        let report = await_gate_report(&owner, Duration::from_millis(10));
        drop(gate);
        assert_eq!(settle_gate_report(report, &owner), GateReport::Closed);
    }

    /// Settling never blocks: a channel something still holds open stays
    /// unanswered, and a report the wait already read is kept as it was.
    #[test]
    fn settling_never_waits_and_keeps_an_answer_already_read() {
        let (owner, _gate) = UnixStream::pair().unwrap();
        let report = await_gate_report(&owner, Duration::from_millis(10));
        assert_eq!(settle_gate_report(report, &owner), GateReport::Unanswered);
        let (owner, gate) = UnixStream::pair().unwrap();
        drop(gate);
        let report = await_gate_report(&owner, GATE_REPORT_TIMEOUT);
        assert_eq!(report, GateReport::Closed);
        assert_eq!(settle_gate_report(report, &owner), GateReport::Closed);
    }

    /// #2236: the owner answered one client per 10 ms turn. Status asks it
    /// three questions at once, so on a loaded host every status waited
    /// past its 500 ms deadline behind the others, and the abandoned
    /// requests kept the queue full: the workload's pid stayed unknown.
    #[test]
    fn one_turn_answers_every_waiting_client() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("owner.sock");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let clients: Vec<_> = (0..3)
            .map(|_| UnixStream::connect(&path).unwrap())
            .collect();
        let mut answered = 0;
        let served = serve_waiting_clients(&listener, |_| answered += 1).unwrap();
        assert_eq!((served, answered), (3, 3));
        assert_eq!(serve_waiting_clients(&listener, |_| {}).unwrap(), 0);
        drop(clients);
    }

    #[test]
    fn one_turn_answers_at_most_its_share_of_clients() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("owner.sock");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let clients: Vec<_> = (0..CLIENTS_PER_TURN + 2)
            .map(|_| UnixStream::connect(&path).unwrap())
            .collect();
        assert_eq!(
            serve_waiting_clients(&listener, |_| {}).unwrap(),
            CLIENTS_PER_TURN
        );
        assert_eq!(serve_waiting_clients(&listener, |_| {}).unwrap(), 2);
        drop(clients);
    }

    /// #2304: a backlog of slow clients gives the turn back within its
    /// budget, so a SIGKILL or the workload's exit isn't left waiting
    /// seconds behind them.
    #[test]
    fn a_backlog_of_slow_clients_ends_the_turn_within_its_budget() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("owner.sock");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let clients: Vec<_> = (0..CLIENTS_PER_TURN)
            .map(|_| UnixStream::connect(&path).unwrap())
            .collect();
        // As slow as a client that sends nothing: one read timeout.
        let slow = Duration::from_millis(100);
        let served = serve_waiting_clients(&listener, |_| std::thread::sleep(slow)).unwrap();
        // Count the clients, not the turn's wall time (#2955): each one
        // starts at least 100 ms after the last, so only those starting at
        // 0, 100 and 200 ms fit in the 250 ms budget. A loaded host's late
        // wake-ups make that fewer, never more; a turn that ignored the
        // budget serves all 32.
        let fit = (TURN_BUDGET.as_millis() / slow.as_millis()) as usize + 1;
        assert!(served <= fit, "served {served} of {CLIENTS_PER_TURN}");
        // The rest wait for the next turn rather than being dropped.
        let rest = serve_waiting_clients(&listener, |_| {}).unwrap();
        assert_eq!(served + rest, CLIENTS_PER_TURN);
        drop(clients);
    }

    /// The budget doesn't undo #2236: a backlog of quick clients still
    /// drains in one turn.
    #[test]
    fn a_backlog_of_fast_clients_is_answered_in_one_turn() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("owner.sock");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let clients: Vec<_> = (0..CLIENTS_PER_TURN)
            .map(|_| UnixStream::connect(&path).unwrap())
            .collect();
        let served =
            serve_waiting_clients(&listener, |_| std::thread::sleep(Duration::from_millis(1)))
                .unwrap();
        assert_eq!(served, CLIENTS_PER_TURN);
        drop(clients);
    }

    pub(super) fn record(boot_id: String) -> OwnerRecord {
        use super::super::oci::{OciLinux, OciProcess, OciRoot, OciSpec, OciUser};
        OwnerRecord {
            schema: 3,
            boot_id,
            nonce: "0".repeat(32),
            command: vec!["true".into()],
            environment: BTreeMap::new(),
            phase: OwnerPhase::Prepared,
            gate: None,
            stdio: None,
            launch: ProcessLaunch {
                instance_id: super::super::InstanceId("default__web-0".into()),
                spec: OciSpec {
                    managed_volumes: Vec::new(),
                    host_path_sources: Vec::new(),
                    reusable_executor: false,
                    host_process: false,
                    initialiser: false,
                    writer_lease: false,
                    root: OciRoot {
                        path: "/".into(),
                        readonly: false,
                    },
                    process: OciProcess {
                        no_new_privileges: false,
                        rlimits: Vec::new(),
                        args: vec!["true".into()],
                        env: vec![],
                        provider_env: Vec::new(),
                        cwd: "/".into(),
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
                    port_mapping: None,
                    stop: None,
                    runtime_knobs: None,
                },
            },
        }
    }

    #[test]
    fn host_has_a_stable_valid_boot_identity() {
        let first = current_boot_id().unwrap().expect("host exposes no boot id");
        assert!(valid_boot_id(&first), "{first}");
        assert_eq!(first, first.to_ascii_lowercase());
        assert_eq!(current_boot_id().unwrap(), Some(first));
    }

    /// A cancelled owner re-sends SIGKILL every tick until it sees the exit.
    /// On macOS the group refuses signals with EPERM while its only member
    /// is exiting but `waitid` can't report it yet; that must not end the
    /// owner, which would abandon the group without retirement proof (#318).
    #[test]
    fn killing_a_group_again_while_it_exits_is_not_an_error() {
        for _ in 0..20 {
            let child = Command::new("/bin/sleep")
                .arg("60")
                .process_group(0)
                .spawn()
                .unwrap();
            let mut owned = OwnedChild {
                child,
                reaped: false,
            };
            owned.signal(Signal::SIGKILL).unwrap();
            while observe_exit(owned.child.id()).unwrap().is_none() {
                owned.signal(Signal::SIGKILL).unwrap();
            }
            owned.child.wait().unwrap();
            owned.reaped = true;
        }
    }

    /// Whether `ps` reports `pid` as stopped (state `T`).
    fn is_stopped(pid: u32) -> bool {
        let output = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .trim_start()
            .starts_with('T')
    }

    /// Wait up to five seconds for `pid` to be stopped or running.
    fn wait_until_stopped(pid: u32, stopped: bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while is_stopped(pid) != stopped {
            assert!(
                std::time::Instant::now() < deadline,
                "pid {pid} never became stopped={stopped}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A paused workload (Smoker's `pause` sends SIGSTOP) hasn't exited.
    /// XNU's `waitid` reports a stopped child even when asked only for
    /// exits, as `CLD_STOPPED`. Read as an exit, it sent the owner into a
    /// blocking wait on a child that never exited, so the owner stopped
    /// answering and nothing could stop the workload again.
    #[test]
    fn a_stopped_child_has_not_exited() {
        let child = Command::new("/bin/sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let mut owned = OwnedChild {
            child,
            reaped: false,
        };
        let pid = owned.child.id();
        kill(Pid::from_raw(pid as i32), Signal::SIGSTOP).unwrap();
        wait_until_stopped(pid, true);
        // Give the stop event time to be queued for the parent.
        std::thread::sleep(Duration::from_millis(100));

        assert_eq!(observe_exit(pid).unwrap(), None);
        #[cfg(target_os = "macos")]
        assert!(
            !retire_children_without_waiting(&mut owned),
            "a stopped child counted as gone"
        );

        kill(Pid::from_raw(pid as i32), Signal::SIGCONT).unwrap();
        wait_until_stopped(pid, false);
        assert_eq!(observe_exit(pid).unwrap(), None);
        owned.signal(Signal::SIGKILL).unwrap();
        while observe_exit(pid).unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
        owned.child.wait().unwrap();
        owned.reaped = true;
    }

    /// Run `retire_children` on a thread and fail if it hasn't returned in
    /// five seconds: the owner is single-threaded, so a retirement that
    /// blocks stops it serving its control socket.
    #[cfg(target_os = "macos")]
    fn retire_children_without_waiting(owned: &mut OwnedChild) -> bool {
        let pid = Pid::from_raw(owned.child.id() as i32);
        std::thread::scope(|scope| {
            let (sender, receiver) = std::sync::mpsc::channel();
            scope.spawn(move || {
                let _ = sender.send(retire_children(owned).unwrap());
            });
            let retired = receiver.recv_timeout(Duration::from_secs(5));
            if retired.is_err() {
                // The scope joins its thread: end the blocked wait first.
                let _ = kill(pid, Signal::SIGKILL);
            }
            retired.expect("retiring a stopped child blocked the owner")
        })
    }

    /// A stop must not wait for a pause to be cleared: the stop signal is
    /// followed by SIGCONT, so a paused workload runs its handler at once.
    /// (A signal with no handler kills a stopped process anyway; one the
    /// workload traps waits until it runs again.)
    #[test]
    fn stopping_a_paused_child_continues_it_to_take_the_signal() {
        let marker = tempfile::tempdir().unwrap();
        let ready = marker.path().join("ready");
        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!(
                "trap 'exit 3' TERM; touch '{}'; while :; do sleep 0.05; done",
                ready.display()
            ))
            .process_group(0)
            .spawn()
            .unwrap();
        let mut owned = OwnedChild {
            child,
            reaped: false,
        };
        let pid = owned.child.id();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ready.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the shell never got ready"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        kill(Pid::from_raw(pid as i32), Signal::SIGSTOP).unwrap();
        wait_until_stopped(pid, true);

        owned.stop(Signal::SIGTERM).unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while observe_exit(pid).unwrap().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "a paused child never took its stop signal"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let status = owned.child.wait().unwrap();
        owned.reaped = true;
        assert_eq!(status.code(), Some(3), "the handler didn't run: {status:?}");
    }

    /// A record carrying resolved values: a provider's and a decrypted
    /// `ENC[...]` one, plus a variable inherited from Bun.
    fn record_with_secrets() -> OwnerRecord {
        let mut record = record(current_boot_id().unwrap().unwrap());
        record.launch.spec.process.env = vec![
            "DB_PASSWORD=provider-value-1".into(),
            "API_KEY=decrypted-value-2".into(),
        ];
        record.environment = BTreeMap::from([
            ("DB_PASSWORD".into(), "provider-value-1".into()),
            ("API_KEY".into(), "decrypted-value-2".into()),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ]);
        record
    }

    /// Persist `record`, then return what landed on disk, what loads back
    /// and the file's mode.
    fn persisted(record: &OwnerRecord) -> (String, OwnerRecord, u32) {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        persist(directory.path(), record).unwrap();
        let path = directory.path().join("owner.json");
        let raw = std::fs::read_to_string(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        (raw, load(directory.path()).unwrap(), mode)
    }

    /// The gate execs from a Prepared record and an exec copies a Running
    /// one, so both keep every value.
    #[test]
    fn a_launch_that_can_still_run_keeps_its_environment_values() {
        for phase in [OwnerPhase::Prepared, OwnerPhase::Running { pid: 1 }] {
            let mut record = record_with_secrets();
            record.phase = phase;
            let (raw, loaded, mode) = persisted(&record);
            assert!(raw.contains("provider-value-1"), "{raw}");
            assert!(raw.contains("decrypted-value-2"), "{raw}");
            assert_eq!(loaded.environment, record.environment);
            assert_eq!(loaded.launch.spec, record.launch.spec);
            assert_eq!(mode, 0o600);
        }
    }

    /// Once a launch has stopped for good, nothing reads its values, so the
    /// record keeps only the variable names, as runc's retired intent does.
    #[test]
    fn a_retired_or_cancelled_launch_keeps_only_variable_names() {
        for phase in [
            OwnerPhase::Retiring { exit_code: Some(0) },
            OwnerPhase::Retired { exit_code: Some(0) },
            OwnerPhase::Cancelled,
        ] {
            let mut record = record_with_secrets();
            record.phase = phase;
            let (raw, loaded, mode) = persisted(&record);
            for value in ["provider-value-1", "decrypted-value-2", "/usr/bin:/bin"] {
                assert!(!raw.contains(value), "{value} kept: {raw}");
            }
            assert!(loaded.environment.is_empty());
            assert_eq!(
                loaded.launch.spec,
                record.launch.spec.without_environment_values()
            );
            assert_eq!(loaded.launch.spec.process.env, ["DB_PASSWORD", "API_KEY"]);
            assert_eq!(mode, 0o600);
            // Writing the reduced record again changes nothing.
            assert_eq!(persisted(&loaded).0, raw);
        }
    }

    #[test]
    fn record_from_another_boot_is_from_a_previous_boot() {
        let current = current_boot_id().unwrap().unwrap();
        assert!(!from_previous_boot(&record(current)).unwrap());
        let other = "00000000-0000-4000-8000-000000000000".to_owned();
        assert!(from_previous_boot(&record(other)).unwrap());
    }

    /// A record with its own generation, so no two tests share a control
    /// socket path under `/tmp`.
    fn unique_record(phase: OwnerPhase) -> OwnerRecord {
        use ring::rand::{SecureRandom, SystemRandom};
        let mut nonce = [0u8; 16];
        SystemRandom::new().fill(&mut nonce).unwrap();
        let mut record = record(current_boot_id().unwrap().unwrap());
        record.nonce = hex::encode(nonce);
        record.phase = phase;
        record
    }

    /// An owner directory holding `record`, as `prepare` publishes one.
    fn owner_directory(parent: &Path, name: &str, record: &OwnerRecord) -> PathBuf {
        let directory = parent.join(name);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        persist(&directory, record).unwrap();
        directory
    }

    /// A process group that has already gone: its leader ran `true` and
    /// was reaped.
    fn absent_group() -> u32 {
        let mut child = Command::new("true").process_group(0).spawn().unwrap();
        child.wait().unwrap();
        child.id()
    }

    /// What a crash or power loss can leave beside a launch's record:
    /// helpers that never started, finished, or ran a command that has
    /// since gone, a helper directory whose record was never written, and
    /// the temporary of an atomic write that never got its rename.
    fn leave_crash_leftovers(launch: &Path) {
        for (name, phase) in [
            ("exec-prepared", OwnerPhase::Prepared),
            ("exec-cancelled", OwnerPhase::Cancelled),
            ("exec-retiring", OwnerPhase::Retiring { exit_code: Some(0) }),
            ("exec-retired", OwnerPhase::Retired { exit_code: Some(0) }),
            (
                "exec-gone",
                OwnerPhase::Running {
                    pid: absent_group(),
                },
            ),
        ] {
            owner_directory(launch, name, &unique_record(phase));
        }
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(launch.join("exec-unwritten"))
            .unwrap();
        std::fs::write(launch.join(".reliaburger-abandoned"), b"{\"partial").unwrap();
    }

    fn entries(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// A finished launch keeps its record and loses every leftover that no
    /// helper can still use.
    #[test]
    fn a_finished_launch_loses_the_leftovers_of_a_crash() {
        let parent = tempfile::tempdir().unwrap();
        let launch = owner_directory(
            parent.path(),
            "launch",
            &unique_record(OwnerPhase::Retired { exit_code: Some(0) }),
        );
        leave_crash_leftovers(&launch);

        remove_leftovers(&launch).unwrap();

        assert_eq!(entries(&launch), ["owner.json"]);
    }

    /// One helper directory that can't be removed doesn't stop the sweep:
    /// the rest still go, and the error is still reported (#3065). The
    /// sweep used to stop at its first failing entry and leave every
    /// entry after it.
    #[test]
    fn one_stuck_helper_does_not_keep_the_other_leftovers() {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::geteuid().is_root() {
            // Root ignores the directory mode that makes the helper stick.
            return;
        }
        let parent = tempfile::tempdir().unwrap();
        let launch = owner_directory(
            parent.path(),
            "launch",
            &unique_record(OwnerPhase::Retired { exit_code: Some(0) }),
        );
        let stuck = owner_directory(
            &launch,
            "exec-stuck",
            &unique_record(OwnerPhase::Retired { exit_code: Some(0) }),
        );
        let locked = stuck.join("output");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("log"), b"x").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
        // read_dir's order is the filesystem's, so enough finished helpers
        // that some come after the stuck one.
        for n in 0..20 {
            owner_directory(
                &launch,
                &format!("exec-finished-{n}"),
                &unique_record(OwnerPhase::Retired { exit_code: Some(0) }),
            );
        }
        leave_crash_leftovers(&launch);

        let result = remove_leftovers(&launch);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert!(result.is_err(), "the stuck helper's error was lost");
        assert_eq!(entries(&launch), ["exec-stuck", "owner.json"]);
    }

    /// A helper whose owner still holds its lock, or whose command still
    /// runs, keeps its directory: its record, output and lock are in use.
    #[test]
    fn a_live_exec_helper_keeps_its_directory() {
        let parent = tempfile::tempdir().unwrap();
        let launch = owner_directory(
            parent.path(),
            "launch",
            &unique_record(OwnerPhase::Retired { exit_code: Some(0) }),
        );
        let locked = owner_directory(&launch, "exec-locked", &unique_record(OwnerPhase::Prepared));
        let _helper_owner = lock_owner(&locked).unwrap();
        let mut command = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        owner_directory(
            &launch,
            "exec-running",
            &unique_record(OwnerPhase::Running { pid: command.id() }),
        );

        let result = remove_leftovers(&launch);
        let _ = command.kill();
        let _ = command.wait();

        result.unwrap();
        assert_eq!(
            entries(&launch),
            ["exec-locked", "exec-running", "owner.json"]
        );
        assert!(locked.join("owner.json").exists());
    }

    /// Retirement is the moment a launch finishes, so it tidies there too.
    #[test]
    fn retirement_removes_the_leftovers_of_a_crash() {
        let parent = tempfile::tempdir().unwrap();
        let mut record = unique_record(OwnerPhase::Retiring { exit_code: Some(3) });
        let launch = owner_directory(parent.path(), "launch", &record);
        leave_crash_leftovers(&launch);

        complete_retirement(&launch, &mut record).unwrap();

        assert!(matches!(
            load(&launch).unwrap().phase,
            OwnerPhase::Retired { exit_code: Some(3) }
        ));
        assert_eq!(entries(&launch), ["owner.json"]);
    }
}
