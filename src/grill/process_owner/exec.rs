//! Auxiliary commands remain children of the workload's durable supervisor.

use super::*;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Maximum encoded owner request, including its newline.
pub(crate) const REQUEST_LIMIT: usize = 64 * 1024;
/// Bound for JSON-escaped output and response framing: the longest reply is
/// [`OUTPUT_LIMIT`] bytes, each escaped to at most six, plus the cut marker.
pub(crate) const RESPONSE_LIMIT: u64 = 6 * 1024 * 1024 + 1024;
/// Most output an exec returns. Past it the output is cut (#2392).
pub(crate) const OUTPUT_LIMIT: u64 = 1024 * 1024;
/// The line that ends an exec's output once [`OUTPUT_LIMIT`] has cut it.
pub(crate) const CUT_MARKER: &str = "[output cut at 1 MiB]\n";
/// Most bytes an exec helper keeps of each stream: the limit, plus one byte
/// that proves there was more.
const KEPT_PER_STREAM: u64 = OUTPUT_LIMIT + 1;
/// Name prefix of an exec helper's directory inside its workload owner's.
const HELPER_PREFIX: &str = "exec-";
const EXEC_LIMIT: usize = 16;
/// How long the owner lets an exec run before it retires the command itself.
///
/// It's a backstop: the agent's deadline (at most
/// `bun::agent::MAX_EXEC_TIMEOUT`) drops the socket first, which cancels the
/// command. Above the agent's cap and the owner-socket wait, so neither
/// hears a closed socket where it should have heard its own named timeout
/// (#2128).
pub(crate) const OWNER_EXEC_DEADLINE: Duration = Duration::from_secs(320);
static CANCELLED: AtomicBool = AtomicBool::new(false);

extern "C" fn cancel(signal: nix::libc::c_int) {
    CANCELLED.store(true, Ordering::Relaxed);
    super::wake(signal);
}

/// Let a retained parent request group retirement without killing its owner.
pub(super) fn install_cancellation_handler() -> io::Result<()> {
    use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, sigaction};
    let action = SigAction::new(
        SigHandler::Handler(cancel),
        SaFlags::SA_RESTART,
        SigSet::empty(),
    );
    // SAFETY: this pre-Tokio helper is single-threaded. The handler only stores
    // a lock-free atomic flag; it does not allocate, lock or access child handles.
    unsafe { sigaction(Signal::SIGTERM, &action) }.map_err(io::Error::from)?;
    Ok(())
}

/// Whether this owner has received a cancellation signal.
pub(super) fn cancelled() -> bool {
    CANCELLED.load(Ordering::Relaxed)
}

/// Retained helper identity, caller connection and cleanup obligation.
pub(super) struct Execution {
    directory: PathBuf,
    child: Option<Child>,
    socket: Option<UnixStream>,
    /// When a one-shot exec is retired whatever it's doing. A streaming exec
    /// has none: it runs until it exits or its caller goes (#710).
    deadline: Option<Instant>,
    reply: Option<(Vec<u8>, usize)>,
    retired: bool,
    /// The command's stdio was handed in, so its answer is only its exit.
    streamed: bool,
}

/// A streaming exec's stdio, as its caller handed it in (#710).
pub(super) struct HandedIn {
    /// The descriptors are one terminal.
    pub(super) terminal: bool,
    /// The command's stdin, stdout and stderr.
    pub(super) descriptors: [OwnedFd; 3],
}

/// The descriptors a streaming exec's helper inherits its command's stdio
/// at: stdin, stdout and stderr.
const HANDED_DESCRIPTORS: [RawFd; 3] = [3, 4, 5];

/// Take the stdio a streaming exec's owner left at descriptors 3, 4 and 5
/// (#710). Stdout and stderr become close-on-exec, as the gate gets them
/// as its own stdout and stderr; stdin stays inheritable, so the gate finds
/// it at 3 ([`claim_gate_stdin`]).
pub(super) fn claim_handed_descriptors() -> io::Result<[OwnedFd; 3]> {
    let [stdin, stdout, stderr] = HANDED_DESCRIPTORS.map(claim_inherited);
    let (stdin, stdout, stderr) = (stdin?, stdout?, stderr?);
    crate::grill::exec_stream::set_close_on_exec(&stdout)?;
    crate::grill::exec_stream::set_close_on_exec(&stderr)?;
    Ok([stdin, stdout, stderr])
}

/// Take the streaming exec's stdin the helper left at descriptor 3, close
/// on exec: the gate hands it to the command as descriptor 0.
pub(super) fn claim_gate_stdin() -> io::Result<OwnedFd> {
    let stdin = claim_inherited(HANDED_DESCRIPTORS[0])?;
    crate::grill::exec_stream::set_close_on_exec(&stdin)?;
    Ok(stdin)
}

fn claim_inherited(fd: RawFd) -> io::Result<OwnedFd> {
    use nix::fcntl::{FcntlArg, fcntl};
    // SAFETY: `fd` is only borrowed for the duration of the check, which
    // fails with EBADF when nothing is open there.
    let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
    fcntl(borrowed, FcntlArg::F_GETFD)
        .map_err(|error| io::Error::other(format!("no handed-in descriptor {fd}: {error}")))?;
    // SAFETY: the parent put this descriptor here for this process when it
    // started it, and nothing in this process opened or took it since: it
    // is claimed once, before any other code could.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

impl Execution {
    /// Persist intent and retain a child owner before accepting execution.
    pub(super) fn launch(
        parent: &Path,
        parent_record: &OwnerRecord,
        command: Vec<String>,
        socket: UnixStream,
        pending: &mut Vec<Self>,
        handed: Option<HandedIn>,
    ) -> io::Result<()> {
        use ring::rand::{SecureRandom, SystemRandom};
        use std::os::unix::fs::PermissionsExt;
        if pending.len() >= EXEC_LIMIT {
            return Err(io::Error::other("too many concurrent exec commands"));
        }
        if command.first().is_none_or(|value| value.is_empty()) {
            return Err(io::Error::other("no exec command specified"));
        }
        let streamed = handed.is_some();
        socket.set_nonblocking(true)?;
        let temporary = tempfile::Builder::new()
            .prefix(HELPER_PREFIX)
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        let mut nonce = [0u8; 16];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| io::Error::other("cannot generate exec capability"))?;
        let mut launch = parent_record.launch.clone();
        launch.spec.process.args = command.clone();
        launch.spec.process.env.clear();
        launch.spec.port_mapping = None;
        // An exec lives and dies with its workload (#3347). Its command runs
        // inside the workload, so whatever fences the workload fences it:
        // under a writer lease (#2114) this owner stops the workload before
        // the lease runs out and then cancels every exec, and a container's
        // guardian empties the container's cgroup, which `runc exec` puts
        // the command in. The helper holds no lease of its own, so a record
        // that said it ran under one would only make its owner refuse it.
        launch.spec.writer_lease = false;
        // An exec runs inside its workload, as `docker exec` does, so it
        // gets the workload's complete recorded environment: Bun's
        // allowlisted variables plus the workload's own. The gate clears
        // everything else. A terminal session also says what terminal it
        // is, as `docker exec -t` does, unless the workload already does.
        let mut environment = parent_record.environment.clone();
        if handed.as_ref().is_some_and(|handed| handed.terminal) {
            environment
                .entry("TERM".to_string())
                .or_insert_with(|| "xterm".to_string());
        }
        let record = OwnerRecord {
            schema: 3,
            boot_id: super::current_boot_id()?
                .ok_or_else(|| io::Error::other("kernel boot identity unavailable"))?,
            nonce: hex::encode(nonce),
            command,
            environment,
            phase: OwnerPhase::Prepared,
            launch,
            gate: None,
            stdio: handed.as_ref().map(|handed| super::HandedStdio {
                terminal: handed.terminal,
            }),
        };
        persist(temporary.path(), &record)?;
        File::open(parent)?.sync_all()?;
        let log = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(temporary.path().join("owner.log"))?;
        let mut helper = Command::new(owner_executable()?);
        helper
            .args(["__process-owner", "--directory"])
            .arg(temporary.path())
            .arg("--generation")
            .arg(&record.nonce)
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log);
        // Copies above every descriptor the helper is given, so moving them
        // down to 3, 4 and 5 can't overwrite one that's still to move. They
        // close in this owner when `sources` drops, and in the helper at
        // `exec`; only the moved copies survive it.
        let sources = match &handed {
            Some(handed) => Some(
                handed
                    .descriptors
                    .iter()
                    .map(|fd| {
                        nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_DUPFD_CLOEXEC(10))
                            // SAFETY: F_DUPFD_CLOEXEC returned a new
                            // descriptor that only this owner holds.
                            .map(|raw| unsafe { OwnedFd::from_raw_fd(raw) })
                            .map_err(io::Error::from)
                    })
                    .collect::<io::Result<Vec<OwnedFd>>>()?,
            ),
            None => None,
        };
        if let Some(sources) = &sources {
            let raw: Vec<RawFd> = sources.iter().map(AsRawFd::as_raw_fd).collect();
            // SAFETY: the closure runs in the forked child before `exec` and
            // only calls `dup2`, which is async-signal-safe, on descriptors
            // this owner holds open across the spawn; `last_os_error` only
            // reads errno. Nothing allocates.
            unsafe {
                helper.pre_exec(move || {
                    for (source, target) in raw.iter().zip(HANDED_DESCRIPTORS) {
                        if nix::libc::dup2(*source, target) == -1 {
                            return Err(io::Error::last_os_error());
                        }
                    }
                    Ok(())
                });
            }
        }
        let child = helper.spawn()?;
        // The helper has its copies now; this owner must not keep any, or
        // the command's caller would never see its output end.
        drop(sources);
        drop(handed);
        if streamed {
            // A streaming caller hears at once that its command is on its
            // way, and its exit later. A fresh socket's buffer takes these
            // few bytes without blocking; one that can't, or a caller that
            // has gone, ends the exec on the next poll, as a closed socket.
            let _ = (&socket).write_all(b"{\"started\":true}\n");
        }
        // No fallible operation separates spawn from retaining the only waiter.
        pending.push(Self {
            directory: temporary.keep(),
            child: Some(child),
            socket: Some(socket),
            deadline: (!streamed).then(|| Instant::now() + OWNER_EXEC_DEADLINE),
            reply: None,
            retired: false,
            streamed,
        });
        Ok(())
    }

    /// The helper's PID while it remains this owner's unreaped child.
    #[cfg(target_os = "linux")]
    pub(super) fn child_id(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    fn cancel(&self) -> io::Result<()> {
        if let Some(child) = &self.child {
            // This unreaped child is our helper, not a PID recovered from disk.
            // SIGTERM asks it to retire its own group before committing absence.
            match kill(Pid::from_raw(child.id() as i32), Signal::SIGTERM) {
                Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// The command's output as its caller sees it: the helper kept at most
    /// [`KEPT_PER_STREAM`] bytes of each stream, and anything past
    /// [`OUTPUT_LIMIT`] is cut.
    fn read_output(&self) -> io::Result<String> {
        let mut streams = [Vec::new(), Vec::new()];
        for (suffix, bytes) in ["stdout", "stderr"].into_iter().zip(&mut streams) {
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
                .open(self.directory.join(format!("output.{suffix}")))?;
            if !file.metadata()?.is_file() {
                return Err(io::Error::other("invalid exec output file"));
            }
            file.take(KEPT_PER_STREAM).read_to_end(bytes)?;
        }
        let [stdout, stderr] = streams;
        Ok(join_output(stdout, &stderr, false))
    }

    fn queue_reply(&mut self, value: serde_json::Value) -> io::Result<()> {
        if self.reply.is_none() && self.socket.is_some() {
            let mut bytes = serde_json::to_vec(&value)?;
            bytes.push(b'\n');
            self.reply = Some((bytes, 0));
        }
        Ok(())
    }

    fn finish_child(&mut self) -> io::Result<()> {
        if self.retired {
            return Ok(());
        }
        if let Some(child) = self.child.as_mut() {
            if child.try_wait()?.is_none() {
                return Ok(());
            }
            self.child = None;
        }
        let _lock = lock_owner(&self.directory)?;
        let mut record = load(&self.directory)?;
        match record.phase {
            OwnerPhase::Prepared => {
                record.phase = OwnerPhase::Cancelled;
                persist(&self.directory, &record)?;
                // Prepared proves that no user command received activation.
                let path = socket_path(&record);
                if let Some(parent) = path.parent()
                    && parent.exists()
                {
                    validate_socket_directory(parent)?;
                    remove_socket(&path)?;
                    std::fs::remove_dir(parent)?;
                }
            }
            OwnerPhase::Retiring { .. } => complete_retirement(&self.directory, &mut record)?,
            OwnerPhase::Retired { .. } | OwnerPhase::Cancelled => {}
            OwnerPhase::Running { .. } => {
                return Err(io::Error::other(
                    "exec owner disappeared without retirement proof",
                ));
            }
        }
        self.retired = true;
        // A gate whose `exec` failed means the command never ran: the exit
        // code below is the gate's, and the caller must hear why (#2830).
        let start_failure = record.gate.as_ref().and_then(GateReport::start_failure);
        if self.streamed {
            // The output went straight to the caller; only the exit is
            // left to say. No code means a signal killed the command.
            let mut response = match record.phase {
                OwnerPhase::Retired { exit_code } => serde_json::json!({"exit_code": exit_code}),
                _ => serde_json::json!({"error": unfinished(&self.directory, &record)}),
            };
            with_start_failure(&mut response, start_failure)?;
            return self.queue_reply(with_missed_exit(response, &self.directory));
        }
        let mut response = match match record.phase {
            OwnerPhase::Retired {
                exit_code: Some(exit_code),
            } => self.read_output().map(|output| (output, exit_code)),
            _ => Err(io::Error::other(unfinished(&self.directory, &record))),
        } {
            Ok((output, exit_code)) => {
                serde_json::json!({"output": output, "exit_code": exit_code})
            }
            Err(error) => serde_json::json!({"error": error.to_string()}),
        };
        with_start_failure(&mut response, start_failure)?;
        self.queue_reply(with_missed_exit(response, &self.directory))
    }

    fn poll(&mut self, parent_stopped: bool) -> io::Result<bool> {
        if let Some(socket) = self.socket.as_mut() {
            let mut byte = [0u8; 1];
            match socket.read(&mut byte) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                // EOF, unexpected request bytes and failures all cancel execution.
                _ => self.socket = None,
            }
        }
        if let Err(error) = self.finish_child() {
            // Retain the failed generation. Reporting an error to its caller
            // cannot discharge the parent's cleanup obligation.
            self.queue_reply(serde_json::json!({"error": error.to_string()}))?;
        }
        let overdue = self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline);
        if parent_stopped || self.socket.is_none() || overdue {
            self.cancel()?;
        }
        if let (Some(socket), Some((bytes, offset))) = (&mut self.socket, &mut self.reply) {
            match socket.write(&bytes[*offset..]) {
                Ok(0) => self.socket = None,
                Ok(size) => {
                    *offset += size;
                    if *offset == bytes.len() {
                        self.socket = None;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => self.socket = None,
            }
        }
        if overdue {
            self.socket = None;
        }
        if self.retired && (parent_stopped || self.socket.is_none()) {
            std::fs::remove_dir_all(&self.directory)?;
            return Ok(true);
        }
        Ok(false)
    }
}

impl Drop for Execution {
    fn drop(&mut self) {
        let _ = self.cancel();
    }
}

/// Add `start_failure` to an answer that carries an exit code, when the
/// command never started. An error answer stays as it is.
/// Why an exec ended without an exit code. A helper whose owner refused it
/// before starting the command (#3347) is `Cancelled` with no gate report,
/// and the owner's last words in its log say why: the caller hears that,
/// not just that its command was interrupted.
fn unfinished(directory: &Path, record: &OwnerRecord) -> String {
    const INTERRUPTED: &str = "exec command was interrupted";
    if !matches!(record.phase, OwnerPhase::Cancelled) || record.gate.is_some() {
        return INTERRUPTED.to_string();
    }
    match owner_last_words(directory) {
        Some(reason) => format!("exec command never started: {reason}"),
        None => INTERRUPTED.to_string(),
    }
}

/// The last line of a helper's `owner.log`, without the `Error: ` its
/// `main` puts before a failure, read from at most its last 4 KiB.
fn owner_last_words(directory: &Path) -> Option<String> {
    use std::io::{Seek, SeekFrom};
    const TAIL: u64 = 4096;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(directory.join("owner.log"))
        .ok()?;
    let length = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(TAIL)))
        .ok()?;
    let mut bytes = Vec::new();
    file.take(TAIL).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let line = text.lines().rev().find(|line| !line.trim().is_empty())?;
    let line = line.trim();
    Some(line.strip_prefix("Error: ").unwrap_or(line).to_string())
}

fn with_start_failure(
    response: &mut serde_json::Value,
    start_failure: Option<crate::grill::StartFailure>,
) -> io::Result<()> {
    if let (Some(failure), Some(answer)) = (start_failure, response.as_object_mut())
        && answer.contains_key("exit_code")
    {
        answer.insert("start_failure".to_string(), serde_json::to_value(failure)?);
    }
    Ok(())
}

/// The key an exec's answer carries, `true`, when runc missed its command's
/// exit and the helper answered for it (#2881), so Bun can log it (#2897).
pub(crate) const RUNC_MISSED_EXIT: &str = "runc_missed_exit";

/// Mark `response` when the helper that ran in `directory` answered for a
/// command runc missed.
fn with_missed_exit(mut response: serde_json::Value, directory: &Path) -> serde_json::Value {
    if super::missed_exit::recorded(directory)
        && let Some(object) = response.as_object_mut()
    {
        object.insert(RUNC_MISSED_EXIT.to_string(), serde_json::Value::Bool(true));
    }
    response
}

/// Join an exec's stdout and stderr into the text its caller gets: stdout,
/// then stderr on a line of its own, cut at [`OUTPUT_LIMIT`] bytes. Cut
/// output, or output whose capture was already `cut`, ends with
/// [`CUT_MARKER`], so the caller sees the start of it and knows the rest is
/// missing (#2392).
pub(crate) fn join_output(mut output: Vec<u8>, stderr: &[u8], cut: bool) -> String {
    if !output.is_empty() && !output.ends_with(b"\n") && !stderr.is_empty() {
        output.push(b'\n');
    }
    output.extend_from_slice(stderr);
    let limit = OUTPUT_LIMIT as usize;
    let cut = cut || output.len() > limit;
    output.truncate(limit);
    let mut output = String::from_utf8_lossy(&output).into_owned();
    if cut {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(CUT_MARKER);
    }
    output
}

/// Whether `directory` is an exec helper's: one [`Execution::launch`] made
/// inside a workload owner's directory. Its owner bounds what the command
/// writes; a workload owner's capture is unbounded and reclaimed by Ketchup.
pub(super) fn is_helper_directory(directory: &Path) -> bool {
    directory
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(HELPER_PREFIX))
        && directory
            .parent()
            .is_some_and(|parent| parent.join("owner.json").is_file())
}

/// One output stream of an exec helper's command: a pipe the helper drains
/// into its file, keeping the first [`KEPT_PER_STREAM`] bytes and dropping
/// the rest (#2392). Draining on past the cap keeps the command from
/// blocking on a full pipe; the file never grows past it, so a chatty
/// command can't fill the node's disk.
pub(super) struct OutputDrain {
    /// The pipe's read end, until the command's side closes.
    source: Option<std::io::PipeReader>,
    file: File,
    kept: u64,
}

impl OutputDrain {
    /// A drain from a fresh pipe into `file`, and the write end for the
    /// command.
    pub(super) fn new(file: File) -> io::Result<(Self, std::io::PipeWriter)> {
        use nix::fcntl::{FcntlArg, OFlag, fcntl};
        let (source, sink) = std::io::pipe()?;
        // Never block the single-threaded owner on a quiet command.
        fcntl(&source, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
        let drain = Self {
            source: Some(source),
            file,
            kept: 0,
        };
        Ok((drain, sink))
    }

    /// The pipe to wait on while the command may still write to it.
    pub(super) fn source(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        use std::os::fd::AsFd;
        self.source.as_ref().map(AsFd::as_fd)
    }

    /// Move whatever the pipe holds now into the file, up to the cap.
    ///
    /// Never fails: the owner must outlive a full disk or a broken pipe.
    /// A write that fails stops the keeping, and the rest is dropped as if
    /// past the cap; a read that fails ends the stream.
    pub(super) fn drain(&mut self) {
        let mut buffer = [0u8; 64 * 1024];
        while let Some(source) = self.source.as_mut() {
            match source.read(&mut buffer) {
                Ok(0) => self.source = None,
                Ok(read) => {
                    let room = (KEPT_PER_STREAM - self.kept).min(read as u64) as usize;
                    self.kept = match self.file.write_all(&buffer[..room]) {
                        Ok(()) => self.kept + room as u64,
                        Err(_) => KEPT_PER_STREAM,
                    };
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => self.source = None,
            }
        }
    }
}

/// Progress every command without letting one stalled caller block the owner.
pub(super) fn poll(pending: &mut Vec<Execution>, parent_stopped: bool) -> io::Result<bool> {
    let mut index = 0;
    while index < pending.len() {
        match pending[index].poll(parent_stopped) {
            Ok(true) => {
                pending.swap_remove(index);
            }
            Ok(false) => {
                index += 1;
            }
            Err(error) => {
                // A failed signal or metadata removal retains the child and
                // retries; it must not kill the application's healthy owner.
                pending[index].queue_reply(serde_json::json!({"error": error.to_string()}))?;
                index += 1;
            }
        }
    }
    Ok(pending.is_empty())
}

/// Kill every process under `root` that has left its process group, and
/// that process's whole group.
///
/// A cancelled exec helper kills its gate's group, which holds the command
/// and what it starts. `runc exec` is different: its command runs in a
/// session of its own inside the container, as runc's child, so it would
/// survive the group kill, holding its stdio open. Best effort: a process
/// that has gone is just skipped.
#[cfg(target_os = "linux")]
pub(super) fn kill_descendant_groups(root: u32) {
    use nix::unistd::getpgid;
    let root_group = getpgid(Some(Pid::from_raw(root as i32))).ok();
    let mut queue = std::collections::VecDeque::from(child_processes(root));
    let mut seen = 0;
    while let Some(pid) = queue.pop_front() {
        seen += 1;
        if seen > DESCENDANT_LIMIT {
            break;
        }
        let process = Pid::from_raw(pid as i32);
        queue.extend(child_processes(pid));
        if let Ok(group) = getpgid(Some(process))
            && Some(group) != root_group
            && group.as_raw() > 1
        {
            let _ = nix::sys::signal::killpg(group, Signal::SIGKILL);
        }
        let _ = kill(process, Signal::SIGKILL);
    }
}

/// On macOS a host command never leaves its gate's group on its own, and
/// there's no procfs to walk.
#[cfg(not(target_os = "linux"))]
pub(super) fn kill_descendant_groups(_root: u32) {}

/// Most processes [`kill_descendant_groups`] visits, so a fork bomb can't
/// keep the owner's loop walking.
#[cfg(target_os = "linux")]
const DESCENDANT_LIMIT: usize = 4096;

/// Most processes one helper's report describes, so a runaway tree can't
/// flood the log line it goes into.
#[cfg(target_os = "linux")]
const REPORT_PROCESS_LIMIT: usize = 16;

/// What every exec helper under `parent`, a workload owner's directory, is
/// doing: its phase, its command and, while it runs, the processes under its
/// gate. Each process is `pid N (name) S wchan`, its scheduler state and the
/// kernel function it sleeps in where the system says. Bun logs this when an
/// exec goes unanswered, so a wedged one says where it's stuck (#2128).
///
/// Best-effort and read-only: a helper it can't read is reported as such,
/// and a process that has gone is just missing.
pub(crate) fn describe_helpers(parent: &Path) -> String {
    let mut helpers: Vec<(String, PathBuf)> = match std::fs::read_dir(parent) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let is_directory = entry.file_type().ok()?.is_dir();
                (is_directory && name.starts_with(HELPER_PREFIX)).then(|| (name, entry.path()))
            })
            .collect(),
        Err(error) => return format!("exec helpers unreadable ({error})"),
    };
    if helpers.is_empty() {
        return "no exec helper".to_string();
    }
    helpers.sort();
    helpers
        .iter()
        .map(|(name, directory)| match load(directory) {
            Ok(record) => format!("{name}: {}", describe_helper(&record)),
            Err(error) => format!("{name}: unreadable ({error})"),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// One helper's phase and command, and for a running one its processes.
fn describe_helper(record: &OwnerRecord) -> String {
    let command = format!("`{}`", record.command.join(" "));
    match &record.phase {
        OwnerPhase::Prepared => format!("prepared {command}, its owner hasn't started it"),
        OwnerPhase::Cancelled => format!("cancelled {command}"),
        OwnerPhase::Running { pid } => {
            let gate = match &record.gate {
                None => "no gate report yet",
                Some(GateReport::Closed) => "gate handed over",
                Some(GateReport::Unanswered) => "gate never answered",
                Some(GateReport::Failed { .. }) => "gate failed",
            };
            format!("running {command} ({gate}): {}", describe_processes(*pid))
        }
        OwnerPhase::Retiring { exit_code } => {
            format!("retiring {command} after exit {exit_code:?}")
        }
        OwnerPhase::Retired { exit_code } => format!("retired {command} with exit {exit_code:?}"),
    }
}

/// `root` and everything under it, breadth first, up to
/// [`REPORT_PROCESS_LIMIT`] processes.
#[cfg(target_os = "linux")]
fn describe_processes(root: u32) -> String {
    let mut described = Vec::new();
    let mut queue = std::collections::VecDeque::from([root]);
    while let Some(pid) = queue.pop_front() {
        if described.len() == REPORT_PROCESS_LIMIT {
            described.push("…".to_string());
            break;
        }
        match describe_process(pid) {
            Some(process) => described.push(process),
            None if pid == root => described.push(format!("pid {pid} gone")),
            None => continue,
        }
        queue.extend(child_processes(pid));
    }
    described.join(", ")
}

/// Without procfs there's no portable way to read another process's state,
/// so the report names the gate and stops there.
#[cfg(not(target_os = "linux"))]
fn describe_processes(root: u32) -> String {
    format!("pid {root}")
}

/// `pid N (name) S wchan` from procfs, or `None` once the process has gone.
#[cfg(target_os = "linux")]
fn describe_process(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name sits in parentheses and may hold spaces or parentheses
    // itself, so it ends at the last `)`; the state is the field after it.
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let name = stat.get(open + 1..close)?;
    let state = stat.get(close + 1..)?.split_whitespace().next()?;
    let wchan = std::fs::read_to_string(format!("/proc/{pid}/wchan")).unwrap_or_default();
    let wchan = match wchan.trim() {
        "" | "0" => String::new(),
        function => format!(" {function}"),
    };
    Some(format!("pid {pid} ({name}) {state}{wchan}"))
}

/// The children of every thread of `pid`: a Go program like runc starts
/// processes from whichever thread it's on.
#[cfg(target_os = "linux")]
pub(super) fn child_processes(pid: u32) -> Vec<u32> {
    let Ok(threads) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    let mut children: Vec<u32> = threads
        .filter_map(Result::ok)
        .filter_map(|thread| std::fs::read_to_string(thread.path().join("children")).ok())
        .flat_map(|listed| {
            listed
                .split_whitespace()
                .filter_map(|value| value.parse().ok())
                .collect::<Vec<u32>>()
        })
        .collect();
    children.sort_unstable();
    children.dedup();
    children
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #2897: an exec whose helper answered for a command runc missed says
    /// so in its answer, for Bun to log; any other exec's answer is as it
    /// was.
    #[test]
    fn an_answer_says_when_runc_missed_the_commands_exit() {
        let directory = tempfile::tempdir().unwrap();
        let answer = serde_json::json!({"output": "PONG\n", "exit_code": 0});
        assert_eq!(with_missed_exit(answer.clone(), directory.path()), answer);

        super::super::missed_exit::record(directory.path()).unwrap();
        let marked = with_missed_exit(answer, directory.path());
        assert_eq!(marked[RUNC_MISSED_EXIT], true);
        assert_eq!(marked["exit_code"], 0);
        assert_eq!(marked["output"], "PONG\n");
    }

    /// #3347: a helper its owner refused before starting the command
    /// answers with the owner's reason, not just "interrupted".
    #[test]
    fn a_refused_exec_says_why_it_never_started() {
        let directory = tempfile::tempdir().unwrap();
        let cancelled = helper_record(&["echo", "hi"], OwnerPhase::Cancelled);
        assert_eq!(
            unfinished(directory.path(), &cancelled),
            "exec command was interrupted"
        );
        std::fs::write(
            directory.path().join("owner.log"),
            "Error: this workload runs under a writer lease, and none was granted\n",
        )
        .unwrap();
        assert_eq!(
            unfinished(directory.path(), &cancelled),
            "exec command never started: this workload runs under a writer lease, and none \
             was granted"
        );
        // A command that ran and died by a signal was interrupted, whatever
        // the log says.
        let killed = helper_record(&["sleep", "30"], OwnerPhase::Retired { exit_code: None });
        assert_eq!(
            unfinished(directory.path(), &killed),
            "exec command was interrupted"
        );
    }

    /// A helper directory under `parent` holding `record`, as `launch`
    /// leaves one.
    fn helper(parent: &Path, name: &str, record: &OwnerRecord) {
        use std::os::unix::fs::DirBuilderExt;
        let directory = parent.join(name);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        persist(&directory, record).unwrap();
    }

    fn helper_record(command: &[&str], phase: OwnerPhase) -> OwnerRecord {
        let mut record = super::super::tests::record(current_boot_id().unwrap().unwrap());
        record.command = command.iter().map(|value| value.to_string()).collect();
        record.phase = phase;
        record
    }

    #[test]
    fn a_report_names_each_helper_its_phase_command_and_process() {
        let parent = tempfile::tempdir().unwrap();
        let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
        helper(
            parent.path(),
            "exec-running",
            &helper_record(&["sleep", "30"], OwnerPhase::Running { pid: sleeper.id() }),
        );
        helper(
            parent.path(),
            "exec-prepared",
            &helper_record(&["true"], OwnerPhase::Prepared),
        );
        // The owner's own files sit beside its helpers and aren't helpers.
        std::fs::write(parent.path().join("owner.json"), "{}").unwrap();

        // Wait until the `sleep` is asleep, not just present: one only just
        // spawned can still be running (`R`) or loading its binary (`D`).
        let deadline = Instant::now() + Duration::from_secs(5);
        let report = loop {
            let report = describe_helpers(parent.path());
            let asleep = !cfg!(target_os = "linux") || report.contains("(sleep) S");
            if asleep || Instant::now() >= deadline {
                break report;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let _ = sleeper.kill();
        let _ = sleeper.wait();

        assert!(
            report.contains("exec-running: running `sleep 30`"),
            "{report}"
        );
        assert!(
            report.contains(&format!("pid {}", sleeper.id())),
            "{report}"
        );
        // The scheduler state and the kernel function it waits in are what
        // tell a sleeping command from one stuck on the disk.
        #[cfg(target_os = "linux")]
        assert!(report.contains("(sleep) S"), "{report}");
        assert!(
            report.contains("exec-prepared: prepared `true`"),
            "{report}"
        );
        assert!(!report.contains("owner.json"), "{report}");
    }

    #[test]
    fn a_report_without_helpers_says_so() {
        let parent = tempfile::tempdir().unwrap();
        assert_eq!(describe_helpers(parent.path()), "no exec helper");
    }

    #[test]
    fn an_unreadable_helper_is_reported_not_skipped() {
        let parent = tempfile::tempdir().unwrap();
        std::fs::create_dir(parent.path().join("exec-broken")).unwrap();
        let report = describe_helpers(parent.path());
        assert!(report.starts_with("exec-broken: unreadable ("), "{report}");
    }

    /// `runc exec` runs its command as a grandchild, so the report follows
    /// the whole tree under the gate, not just the gate.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_report_follows_the_helpers_process_tree() {
        let parent = tempfile::tempdir().unwrap();
        // The `sleep` is the shell's child, not the test's, so nothing here
        // waits for it to die. With the test's stdout and stderr it held
        // nextest's pipes past the end of a passing run, and a loaded
        // coverage runner reported the leak (#3128).
        let mut shell = Command::new("sh")
            .args(["-c", "sleep 30 & wait"])
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        helper(
            parent.path(),
            "exec-tree",
            &helper_record(&["sh"], OwnerPhase::Running { pid: shell.id() }),
        );
        // Wait until both are asleep, not just present: a `sleep` the shell
        // has only just forked is still running (`R`) for a moment.
        let deadline = Instant::now() + Duration::from_secs(5);
        let report = loop {
            let report = describe_helpers(parent.path());
            let asleep = report.contains("(sh) S") && report.contains("(sleep) S");
            if asleep || Instant::now() >= deadline {
                break report;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let _ = nix::sys::signal::killpg(Pid::from_raw(shell.id() as i32), Signal::SIGKILL);
        let _ = shell.kill();
        let _ = shell.wait();
        assert!(report.contains("(sh) S"), "{report}");
        assert!(report.contains("(sleep) S"), "{report}");
    }
}
