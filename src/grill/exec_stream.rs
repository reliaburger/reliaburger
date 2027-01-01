//! Streaming exec sessions: `relish exec -it` and friends (#710).
//!
//! A one-shot exec ([`super::Grill::exec`]) runs a command and hands back
//! everything it printed once it has exited. A streaming exec instead hands
//! the caller an [`ExecSession`]: a stream of output chunks as the command
//! writes them, a sender for its stdin, a sender for terminal resizes, and
//! a final exit event.
//!
//! On the runtimes Bun runs in production the command is started by the
//! workload's durable process owner, not by Bun (see
//! `process_owner::exec`). Bun makes the command's stdio here (a
//! pseudo-terminal, or three pipes), passes the child's ends to the owner
//! over its control socket, and keeps its own ends. The owner holds the
//! child and reports its exit code on the socket. Bun closing that socket,
//! because the session ended or Bun itself died, makes the owner kill the
//! command, so a session never leaves an orphan behind.

use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// The size of a terminal, in character cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TerminalSize {
    /// Rows (lines).
    pub rows: u16,
    /// Columns.
    pub cols: u16,
}

impl TerminalSize {
    /// The size a terminal gets when its client gave none: 24 by 80.
    pub const DEFAULT: TerminalSize = TerminalSize { rows: 24, cols: 80 };

    /// This size with each side held between 1 and [`MAX_TERMINAL_SIDE`],
    /// so a hostile or broken client can't ask the kernel for nonsense.
    pub fn clamped(self) -> TerminalSize {
        TerminalSize {
            rows: self.rows.clamp(1, MAX_TERMINAL_SIDE),
            cols: self.cols.clamp(1, MAX_TERMINAL_SIDE),
        }
    }
}

/// The largest number of rows or columns a session's terminal may have.
pub const MAX_TERMINAL_SIDE: u16 = 1000;

/// What to run in a streaming exec, and how to wire it up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachRequest {
    /// The program and its arguments.
    pub command: Vec<String>,
    /// A terminal of this size, or plain pipes when `None`.
    pub terminal: Option<TerminalSize>,
    /// Whether the caller sends stdin. Without it the command's stdin is
    /// `/dev/null` (a terminal session always has stdin: the terminal).
    pub stdin: bool,
}

/// Which output stream a chunk came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    /// Standard output, or the terminal in a terminal session.
    Stdout,
    /// Standard error. A terminal session has none: its command writes
    /// both streams to the terminal.
    Stderr,
}

/// How a streamed command ended.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ExecExit {
    /// The command's exit code, or `None` when a signal killed it.
    pub code: Option<i32>,
    /// Why the command never started, when the runtime couldn't run it
    /// (#2830); `code` is then the runtime's, not the command's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_failure: Option<super::StartFailure>,
}

impl ExecExit {
    /// A command that ran and exited with `code` (`None`: a signal killed
    /// it).
    pub fn exited(code: Option<i32>) -> Self {
        ExecExit {
            code,
            start_failure: None,
        }
    }
}

/// One thing that happened in a session, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecEvent {
    /// The command wrote these bytes.
    Output {
        /// The stream it wrote them to.
        stream: OutputStream,
        /// The bytes, never empty.
        bytes: Vec<u8>,
    },
    /// The command has exited and all its output has been sent. The last
    /// event of a session that ended normally.
    Exit(ExecExit),
    /// The session failed: the runtime lost track of the command. The last
    /// event of a session that failed.
    Failed(String),
}

/// Ends a session when dropped: the command is killed if it still runs.
#[derive(Debug)]
pub struct SessionGuard {
    _cancel: tokio_util::sync::DropGuard,
    /// A terminal runc exec's process spec, which holds the workload's
    /// environment and goes with its session (#3334).
    _process_file: Option<crate::off_runtime_drop::DropOffRuntime<super::bundle::ExecProcessFile>>,
}

/// A running streaming exec.
///
/// Drop it, or its [`SessionGuard`] if you took the session apart, to end
/// the session: the runtime then kills the command and everything it
/// started.
#[derive(Debug)]
pub struct ExecSession {
    /// Bytes for the command's stdin. `None` when the request asked for no
    /// stdin. Dropping it closes the command's stdin (end of file), except in
    /// a terminal session, where end of input is the terminal's own
    /// end-of-file character (Ctrl-D), sent as a byte.
    pub stdin: Option<mpsc::Sender<Vec<u8>>>,
    /// New terminal sizes. `None` in a session without a terminal.
    pub resize: Option<mpsc::Sender<TerminalSize>>,
    /// What the command does, in order, ending with [`ExecEvent::Exit`] or
    /// [`ExecEvent::Failed`].
    pub events: mpsc::Receiver<ExecEvent>,
    /// Keeps the session alive.
    pub guard: SessionGuard,
}

impl ExecSession {
    /// A session made of plain channels; `cancel` fires when it's dropped.
    /// The runtimes build theirs with [`spawn_fd_session`]; tests and
    /// [`super::mock::MockGrill`] use this.
    pub fn from_channels(
        stdin: Option<mpsc::Sender<Vec<u8>>>,
        resize: Option<mpsc::Sender<TerminalSize>>,
        events: mpsc::Receiver<ExecEvent>,
        cancel: CancellationToken,
    ) -> ExecSession {
        ExecSession {
            stdin,
            resize,
            events,
            guard: SessionGuard {
                _cancel: cancel.drop_guard(),
                _process_file: None,
            },
        }
    }

    /// Keep `file` until the session ends, then delete it off the runtime.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn delete_when_ended(
        mut self,
        file: crate::off_runtime_drop::DropOffRuntime<super::bundle::ExecProcessFile>,
    ) -> ExecSession {
        self.guard._process_file = Some(file);
        self
    }
}

/// Most bytes one output event carries.
pub const OUTPUT_CHUNK: usize = 32 * 1024;
/// How many events wait between the command and a slow reader before the
/// runtime stops reading the command's output, so a command that writes
/// faster than its reader can take blocks rather than filling Bun's memory.
pub const EVENT_QUEUE: usize = 16;
/// How many stdin writes wait before the sender has to.
pub const STDIN_QUEUE: usize = 16;
/// How long the session keeps reading output after the command has exited.
/// Output is normally complete by then; this only bounds a process the
/// command left behind that still holds the pipes.
const DRAIN_AFTER_EXIT: Duration = Duration::from_secs(2);

/// The command's ends of its stdio: three descriptors for its stdin,
/// stdout and stderr. In a terminal session all three are the terminal.
pub(crate) type ChildStdio = [OwnedFd; 3];

/// Bun's ends of a command's stdio.
pub(crate) struct LocalStdio {
    /// Where stdin goes; the terminal in a terminal session.
    stdin: Option<Arc<AsyncFd<OwnedFd>>>,
    /// Where stdout comes from; the terminal in a terminal session.
    stdout: Arc<AsyncFd<OwnedFd>>,
    /// Where stderr comes from. `None` in a terminal session.
    stderr: Option<Arc<AsyncFd<OwnedFd>>>,
    /// The terminal, for resizes. `None` without one.
    terminal: Option<Arc<AsyncFd<OwnedFd>>>,
}

/// Make a command's stdio for `request`: a pseudo-terminal of the asked
/// size, or pipes. Returns Bun's ends and the command's.
///
/// Must run inside the Tokio runtime: Bun's ends are registered with it.
pub(crate) fn command_stdio(request: &AttachRequest) -> io::Result<(LocalStdio, ChildStdio)> {
    match request.terminal {
        Some(size) => terminal_stdio(size.clamped()),
        None => pipe_stdio(request.stdin),
    }
}

fn terminal_stdio(size: TerminalSize) -> io::Result<(LocalStdio, ChildStdio)> {
    let (controller, terminal) = open_terminal(size)?;
    let pty = nix::pty::OpenptyResult {
        master: controller,
        slave: terminal,
    };
    set_nonblocking(&pty.master)?;
    let master = Arc::new(register(pty.master)?);
    let child = [pty.slave.try_clone()?, pty.slave.try_clone()?, pty.slave];
    Ok((
        LocalStdio {
            stdin: Some(master.clone()),
            stdout: master.clone(),
            stderr: None,
            terminal: Some(master),
        },
        child,
    ))
}

/// A new pseudo-terminal of `size`: its controller and its terminal, both
/// close-on-exec from the start, so a process Bun starts on another thread
/// at the same moment can't inherit either and keep the terminal open after
/// the command has gone.
#[cfg(target_os = "linux")]
fn open_terminal(size: TerminalSize) -> io::Result<(OwnedFd, OwnedFd)> {
    use nix::fcntl::OFlag;
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let controller = nix::pty::posix_openpt(OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC)?;
    nix::pty::grantpt(&controller)?;
    nix::pty::unlockpt(&controller)?;
    let name = nix::pty::ptsname_r(&controller)?;
    // std opens files close-on-exec.
    let terminal = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(nix::libc::O_NOCTTY)
        .open(name)?;
    use std::os::fd::IntoRawFd;
    // SAFETY: `into_raw_fd` hands over the only owner of an open descriptor.
    let controller = unsafe { OwnedFd::from_raw_fd(controller.into_raw_fd()) };
    resize_terminal(&controller, size)?;
    Ok((controller, OwnedFd::from(terminal)))
}

/// macOS has no close-on-exec flag for `posix_openpt`, so the descriptors
/// are marked straight after `openpty`, a moment later.
#[cfg(not(target_os = "linux"))]
fn open_terminal(size: TerminalSize) -> io::Result<(OwnedFd, OwnedFd)> {
    let winsize = nix::pty::Winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pty = nix::pty::openpty(Some(&winsize), None).map_err(io::Error::from)?;
    set_close_on_exec(&pty.master)?;
    set_close_on_exec(&pty.slave)?;
    Ok((pty.master, pty.slave))
}

fn pipe_stdio(with_stdin: bool) -> io::Result<(LocalStdio, ChildStdio)> {
    // `std::io::pipe` makes both ends close-on-exec.
    let (stdin, child_stdin) = if with_stdin {
        let (reader, writer) = std::io::pipe()?;
        let writer = OwnedFd::from(writer);
        set_nonblocking(&writer)?;
        (Some(Arc::new(register(writer)?)), OwnedFd::from(reader))
    } else {
        let null = std::fs::File::open("/dev/null")?;
        (None, OwnedFd::from(null))
    };
    let (stdout, child_stdout) = output_pipe()?;
    let (stderr, child_stderr) = output_pipe()?;
    Ok((
        LocalStdio {
            stdin,
            stdout,
            stderr: Some(stderr),
            terminal: None,
        },
        [child_stdin, child_stdout, child_stderr],
    ))
}

fn output_pipe() -> io::Result<(Arc<AsyncFd<OwnedFd>>, OwnedFd)> {
    let (reader, writer) = std::io::pipe()?;
    let reader = OwnedFd::from(reader);
    set_nonblocking(&reader)?;
    Ok((Arc::new(register(reader)?), OwnedFd::from(writer)))
}

/// Register `fd` with Tokio's reactor.
fn register(fd: OwnedFd) -> io::Result<AsyncFd<OwnedFd>> {
    // SAFETY: the `OwnedFd` owns its descriptor and moves into the
    // `AsyncFd`, so the descriptor stays open, and names the same file,
    // until the `AsyncFd` drops; `as_raw_fd` always returns it.
    unsafe { AsyncFd::register(fd) }.map_err(|error| error.into_parts().1)
}

fn set_nonblocking(fd: &OwnedFd) -> io::Result<()> {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    let flags = OFlag::from_bits_truncate(fcntl(fd, FcntlArg::F_GETFL)?);
    fcntl(fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
    Ok(())
}

/// Mark `fd` close-on-exec.
pub(crate) fn set_close_on_exec(fd: &impl AsFd) -> io::Result<()> {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    Ok(())
}

/// Set the size of the terminal `fd` is a side of. The kernel then sends
/// SIGWINCH to the terminal's foreground process group.
pub(crate) fn resize_terminal(fd: &impl AsRawFd, size: TerminalSize) -> io::Result<()> {
    let size = size.clamped();
    let winsize = nix::pty::Winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `fd` is an open descriptor for the life of this call, and
    // TIOCSWINSZ reads exactly one `winsize`, which `winsize` is and which
    // outlives the call. A descriptor that isn't a terminal fails with
    // ENOTTY; nothing is written through the pointer.
    let result = unsafe {
        nix::libc::ioctl(
            fd.as_raw_fd(),
            nix::libc::TIOCSWINSZ as _,
            &winsize as *const nix::pty::Winsize,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Start `command` as Bun's own child, for a runtime with no process
/// owners (the ownerless process runtime tests and embedded nodes use).
///
/// It leads a process group of its own, or with a terminal a session of its
/// own with the terminal as its controlling terminal. Ending the session
/// kills that whole group. Bun dying would leave it running, which is why
/// the production runtimes hand the command to an owner instead.
pub(crate) fn spawn_unowned(
    argv: &[String],
    environment: std::collections::BTreeMap<String, String>,
    request: &AttachRequest,
) -> io::Result<ExecSession> {
    let (program, arguments) = argv
        .split_first()
        .ok_or_else(|| io::Error::other("no command specified"))?;
    let (local, [stdin, stdout, stderr]) = command_stdio(request)?;
    let terminal = request.terminal.is_some();
    let mut command = tokio::process::Command::new(program);
    command
        .args(arguments)
        .env_clear()
        .envs(environment)
        .stdin(std::process::Stdio::from(stdin))
        .stdout(std::process::Stdio::from(stdout))
        .stderr(std::process::Stdio::from(stderr))
        .kill_on_drop(true);
    if terminal {
        command.env("TERM", "xterm");
        // SAFETY: the closure runs in the forked child before `exec` and
        // calls only `setsid` and `ioctl`, both async-signal-safe; it
        // allocates nothing. Descriptor 0 is the terminal by then.
        unsafe {
            command.pre_exec(|| {
                if nix::libc::setsid() == -1
                    || nix::libc::ioctl(0, nix::libc::TIOCSCTTY as _, 0) == -1
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    } else {
        command.process_group(0);
    }
    let mut child = command.spawn()?;
    // The `Command` holds Bun's copies of the command's stdio; only the
    // command may hold them now, or its output would never end.
    drop(command);
    let group = child
        .id()
        .map(|pid| Some(nix::unistd::Pid::from_raw(pid as i32)));
    let exit = async move {
        // Killing the leader alone would leave what it started; the guard
        // kills the group when the session drops this future. Until `wait`
        // reaps the leader, its id can't name another group.
        let mut group = group.map(GroupKiller);
        let status = child.wait().await;
        if let Some(group) = group.as_mut() {
            group.disarm();
        }
        Ok(ExecExit::exited(status?.code()))
    };
    Ok(spawn_fd_session(local, exit))
}

/// Kills a process group when dropped, unless disarmed first.
struct GroupKiller(Option<nix::unistd::Pid>);

impl GroupKiller {
    /// The leader has been reaped: its id may name another group soon.
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for GroupKiller {
    fn drop(&mut self) {
        if let Some(group) = self.0 {
            // The group may be gone already; nothing to report either way.
            let _ = nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGKILL);
        }
    }
}

/// Read what `fd` holds now, waiting until it holds something. `Ok(0)` is
/// the end of the stream. A terminal whose other side has closed answers
/// EIO on Linux, which is its end of stream too.
async fn read_chunk(fd: &AsyncFd<OwnedFd>, buffer: &mut [u8]) -> io::Result<usize> {
    loop {
        let mut ready = fd.readable().await?;
        match ready
            .try_io(|inner| nix::unistd::read(inner.get_ref(), buffer).map_err(io::Error::from))
        {
            Ok(Ok(read)) => return Ok(read),
            Ok(Err(error)) if error.raw_os_error() == Some(nix::libc::EIO) => return Ok(0),
            Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => {}
            Ok(Err(error)) => return Err(error),
            Err(_would_block) => {}
        }
    }
}

/// Write all of `bytes` to `fd`, waiting while it's full.
async fn write_all(fd: &AsyncFd<OwnedFd>, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        let mut ready = fd.writable().await?;
        match ready
            .try_io(|inner| nix::unistd::write(inner.get_ref(), bytes).map_err(io::Error::from))
        {
            Ok(Ok(0)) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(Ok(written)) => bytes = &bytes[written..],
            Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => {}
            Ok(Err(error)) => return Err(error),
            Err(_would_block) => {}
        }
    }
    Ok(())
}

/// Start a session over `local`, the stdio of a command that `exit`
/// waits for.
///
/// `exit` resolves with the command's exit once it has exited. It must
/// hold whatever keeps the command alive (for an owned command, the
/// socket to its owner), because ending the session drops it: that's how a
/// dropped session kills its command.
pub(crate) fn spawn_fd_session<F>(local: LocalStdio, exit: F) -> ExecSession
where
    F: std::future::Future<Output = io::Result<ExecExit>> + Send + 'static,
{
    let cancel = CancellationToken::new();
    let (events_tx, events_rx) = mpsc::channel(EVENT_QUEUE);
    let stdin = local.stdin.clone().map(|fd| {
        let (tx, rx) = mpsc::channel(STDIN_QUEUE);
        let closes = local.terminal.is_none();
        tokio::spawn(pump_stdin(fd, rx, closes, cancel.clone()));
        tx
    });
    let resize = local.terminal.clone().map(|fd| {
        let (tx, rx) = mpsc::channel(STDIN_QUEUE);
        tokio::spawn(apply_resizes(fd, rx, cancel.clone()));
        tx
    });
    let task_cancel = cancel.clone();
    tokio::spawn(async move {
        tokio::select! {
            () = task_cancel.cancelled() => {}
            () = pump_output(local.stdout, local.stderr, exit, events_tx) => {}
        }
        // A session that ends on its own still cancels, which stops the
        // stdin and resize tasks.
        task_cancel.cancel();
    });
    ExecSession::from_channels(stdin, resize, events_rx, cancel)
}

/// Copy stdin chunks into `fd` until the sender goes. Without a terminal
/// that closes the command's stdin; with one, the terminal stays open, as
/// closing it would hang the whole session up.
async fn pump_stdin(
    fd: Arc<AsyncFd<OwnedFd>>,
    mut chunks: mpsc::Receiver<Vec<u8>>,
    closes: bool,
    cancel: CancellationToken,
) {
    loop {
        let chunk = tokio::select! {
            () = cancel.cancelled() => return,
            chunk = chunks.recv() => chunk,
        };
        let Some(chunk) = chunk else { break };
        let written = tokio::select! {
            () = cancel.cancelled() => return,
            written = write_all(&fd, &chunk) => written,
        };
        if written.is_err() {
            // The command closed its stdin: nothing more can go in.
            break;
        }
    }
    if closes {
        drop(fd);
    } else {
        cancel.cancelled().await;
    }
}

async fn apply_resizes(
    fd: Arc<AsyncFd<OwnedFd>>,
    mut sizes: mpsc::Receiver<TerminalSize>,
    cancel: CancellationToken,
) {
    loop {
        let size = tokio::select! {
            () = cancel.cancelled() => return,
            size = sizes.recv() => size,
        };
        let Some(size) = size else { return };
        // A terminal that's gone can't be resized; the session ends anyway.
        let _ = resize_terminal(fd.get_ref(), size);
    }
}

/// Send every output chunk, then the exit, as events.
async fn pump_output<F>(
    stdout: Arc<AsyncFd<OwnedFd>>,
    stderr: Option<Arc<AsyncFd<OwnedFd>>>,
    exit: F,
    events: mpsc::Sender<ExecEvent>,
) where
    F: std::future::Future<Output = io::Result<ExecExit>>,
{
    let mut out_buffer = vec![0u8; OUTPUT_CHUNK];
    let mut err_buffer = vec![0u8; OUTPUT_CHUNK];
    let mut stdout_open = true;
    let mut stderr_open = stderr.is_some();
    let mut exited: Option<io::Result<ExecExit>> = None;
    // Armed once the command exits; until then it never fires.
    let drain_deadline = tokio::time::sleep(Duration::from_secs(365 * 24 * 3600));
    tokio::pin!(drain_deadline);
    tokio::pin!(exit);
    loop {
        if exited.is_some() && !stdout_open && !stderr_open {
            break;
        }
        let event = tokio::select! {
            read = read_chunk(&stdout, &mut out_buffer), if stdout_open => match read {
                Ok(0) | Err(_) => { stdout_open = false; None }
                Ok(read) => Some(ExecEvent::Output { stream: OutputStream::Stdout, bytes: out_buffer[..read].to_vec() }),
            },
            read = async {
                match &stderr {
                    Some(fd) => read_chunk(fd, &mut err_buffer).await,
                    None => Ok(0),
                }
            }, if stderr_open => match read {
                Ok(0) | Err(_) => { stderr_open = false; None }
                Ok(read) => Some(ExecEvent::Output { stream: OutputStream::Stderr, bytes: err_buffer[..read].to_vec() }),
            },
            result = &mut exit, if exited.is_none() => {
                exited = Some(result);
                drain_deadline.as_mut().reset(tokio::time::Instant::now() + DRAIN_AFTER_EXIT);
                None
            }
            () = &mut drain_deadline, if exited.is_some() => break,
        };
        if let Some(event) = event
            && events.send(event).await.is_err()
        {
            return;
        }
    }
    let last = match exited {
        Some(Ok(exit)) => ExecEvent::Exit(exit),
        Some(Err(error)) => ExecEvent::Failed(error.to_string()),
        None => return,
    };
    let _ = events.send(last).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn collect(session: &mut ExecSession) -> (Vec<u8>, Vec<u8>, Option<ExecEvent>) {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        while let Some(event) = session.events.recv().await {
            match event {
                ExecEvent::Output {
                    stream: OutputStream::Stdout,
                    bytes,
                } => stdout.extend(bytes),
                ExecEvent::Output {
                    stream: OutputStream::Stderr,
                    bytes,
                } => stderr.extend(bytes),
                last => return (stdout, stderr, Some(last)),
            }
        }
        (stdout, stderr, None)
    }

    /// Run `script` under `sh` on `child`, as an owner would, and wait.
    fn spawn_shell(script: &str, child: ChildStdio) -> tokio::process::Child {
        let [stdin, stdout, stderr] = child;
        tokio::process::Command::new("/bin/sh")
            .args(["-c", script])
            .stdin(std::process::Stdio::from(stdin))
            .stdout(std::process::Stdio::from(stdout))
            .stderr(std::process::Stdio::from(stderr))
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    async fn exit_of(mut child: tokio::process::Child) -> io::Result<ExecExit> {
        let status = child.wait().await?;
        Ok(ExecExit::exited(status.code()))
    }

    #[tokio::test]
    async fn pipes_carry_stdout_stderr_and_the_exit_code_separately() {
        let request = AttachRequest {
            command: vec![],
            terminal: None,
            stdin: false,
        };
        let (local, child) = command_stdio(&request).unwrap();
        let process = spawn_shell("echo out; echo err >&2; exit 7", child);
        let mut session = spawn_fd_session(local, exit_of(process));
        assert!(session.stdin.is_none());
        assert!(session.resize.is_none());
        let (stdout, stderr, last) = collect(&mut session).await;
        assert_eq!(stdout, b"out\n");
        assert_eq!(stderr, b"err\n");
        assert_eq!(last, Some(ExecEvent::Exit(ExecExit::exited(Some(7)))));
    }

    #[tokio::test]
    async fn stdin_reaches_the_command_and_closing_it_is_end_of_file() {
        let request = AttachRequest {
            command: vec![],
            terminal: None,
            stdin: true,
        };
        let (local, child) = command_stdio(&request).unwrap();
        let process = spawn_shell("cat; echo done", child);
        let mut session = spawn_fd_session(local, exit_of(process));
        let stdin = session.stdin.take().unwrap();
        stdin.send(b"hello ".to_vec()).await.unwrap();
        stdin.send(b"world\n".to_vec()).await.unwrap();
        drop(stdin);
        let (stdout, _, last) = collect(&mut session).await;
        assert_eq!(stdout, b"hello world\ndone\n");
        assert_eq!(last, Some(ExecEvent::Exit(ExecExit::exited(Some(0)))));
    }

    #[tokio::test]
    async fn output_streams_before_the_command_exits() {
        let request = AttachRequest {
            command: vec![],
            terminal: None,
            stdin: true,
        };
        let (local, child) = command_stdio(&request).unwrap();
        // Prints, then waits for stdin that only comes after the first line
        // has been read: a buffered session would deadlock here.
        let process = spawn_shell("echo first; read line; echo \"got $line\"", child);
        let mut session = spawn_fd_session(local, exit_of(process));
        let first = tokio::time::timeout(Duration::from_secs(10), session.events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            first,
            ExecEvent::Output {
                stream: OutputStream::Stdout,
                bytes: b"first\n".to_vec()
            }
        );
        let stdin = session.stdin.take().unwrap();
        stdin.send(b"more\n".to_vec()).await.unwrap();
        let (stdout, _, last) = collect(&mut session).await;
        assert_eq!(stdout, b"got more\n");
        assert_eq!(last, Some(ExecEvent::Exit(ExecExit::exited(Some(0)))));
    }

    #[tokio::test]
    async fn a_terminal_session_has_a_terminal_and_one_output_stream() {
        let request = AttachRequest {
            command: vec![],
            terminal: Some(TerminalSize {
                rows: 33,
                cols: 101,
            }),
            stdin: true,
        };
        let (local, child) = command_stdio(&request).unwrap();
        let process = spawn_shell("test -t 0 && test -t 1 && stty size; echo err >&2", child);
        let mut session = spawn_fd_session(local, exit_of(process));
        assert!(session.resize.is_some());
        let (stdout, stderr, last) = collect(&mut session).await;
        let text = String::from_utf8_lossy(&stdout);
        assert!(text.contains("33 101"), "{text:?}");
        assert!(text.contains("err"), "{text:?}");
        assert!(stderr.is_empty());
        assert_eq!(last, Some(ExecEvent::Exit(ExecExit::exited(Some(0)))));
    }

    #[tokio::test]
    async fn dropping_the_session_drops_the_exit_future() {
        let request = AttachRequest {
            command: vec![],
            terminal: None,
            stdin: false,
        };
        let (local, child) = command_stdio(&request).unwrap();
        let process = spawn_shell("sleep 30", child);
        let pid = process.id().unwrap();
        // `kill_on_drop` stands in for the owner socket: dropping the exit
        // future must kill the command.
        let session = spawn_fd_session(local, exit_of(process));
        drop(session);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if gone_or_zombie(pid) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "sleep outlived its session"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Whether `pid` has exited: gone, or a zombie Tokio hasn't reaped yet.
    fn gone_or_zombie(pid: u32) -> bool {
        let output = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let stat = String::from_utf8_lossy(&output.stdout);
        let stat = stat.trim();
        stat.is_empty() || stat.starts_with('Z')
    }

    #[tokio::test]
    async fn an_unowned_session_runs_with_a_terminal_and_its_group_dies_with_it() {
        let request = AttachRequest {
            command: vec![],
            terminal: Some(TerminalSize { rows: 20, cols: 70 }),
            stdin: true,
        };
        let argv: Vec<String> = [
            "/bin/sh",
            "-c",
            "stty size; sleep 300 & echo \"bg=$!\"; wait",
        ]
        .map(String::from)
        .to_vec();
        let mut session = spawn_unowned(&argv, Default::default(), &request).unwrap();
        let mut seen = Vec::new();
        let pid = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(ExecEvent::Output { bytes, .. }) = session.events.recv().await {
                    seen.extend(bytes);
                }
                let text = String::from_utf8_lossy(&seen).into_owned();
                if let Some(line) = text.lines().find(|line| line.starts_with("bg=")) {
                    assert!(text.contains("20 70"), "{text:?}");
                    break line
                        .trim_start_matches("bg=")
                        .trim()
                        .parse::<u32>()
                        .unwrap();
                }
            }
        })
        .await
        .unwrap();
        drop(session);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !gone_or_zombie(pid) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the background job outlived its session"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[test]
    fn terminal_sizes_are_clamped() {
        assert_eq!(
            TerminalSize {
                rows: 0,
                cols: 60000
            }
            .clamped(),
            TerminalSize {
                rows: 1,
                cols: MAX_TERMINAL_SIDE
            }
        );
    }
}
