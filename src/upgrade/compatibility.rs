//! Inspect a verified executable before it can replace the running process.

use std::path::Path;
use std::time::Duration;

use tokio::io::AsyncReadExt;

use super::UpgradeError;
use super::version::BinaryVersion;

/// What `bun --compatibility` prints: the formats it speaks and, from 0.3.4,
/// the version it is (#2403).
///
/// The signatures cover a binary's bytes, not its version label, so the
/// label a directive carries (a file name, a metadata key) proves nothing
/// about what the bytes are. The bytes say it themselves. A release from
/// before this field prints no `version`.
///
/// It's a separate struct rather than a field on
/// [`crate::compatibility::Compatibility`], which release metadata stores too.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompatibilityAnswer {
    /// Cluster protocol generation.
    pub protocol: u32,
    /// Durable state generation.
    pub state: u32,
    /// The version the binary reports, `None` from a release before 0.3.4.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<BinaryVersion>,
}

impl CompatibilityAnswer {
    /// This binary's answer, as version `version`.
    pub fn this_binary(version: BinaryVersion) -> Self {
        Self {
            protocol: crate::compatibility::CURRENT.protocol,
            state: crate::compatibility::CURRENT.state,
            version: Some(version),
        }
    }

    /// Just the formats.
    pub fn formats(&self) -> crate::compatibility::Compatibility {
        crate::compatibility::Compatibility {
            protocol: self.protocol,
            state: self.state,
        }
    }
}

/// How the formats change from `running` to `target`, as
/// `protocol 61 -> 62, state 76 -> 77`, or `None` if they don't.
///
/// Until 1.0 any difference at all needs a fresh cluster, so this is the
/// one comparison both `relish upgrade` (a new bun) and `relish os upgrade`
/// (a new OS image, with its own bun) make.
pub fn format_jump(
    running: crate::compatibility::Compatibility,
    target: crate::compatibility::Compatibility,
) -> Option<String> {
    (running != target).then(|| {
        format!(
            "protocol {} -> {}, state {} -> {}",
            running.protocol, target.protocol, running.state, target.state
        )
    })
}

/// How long a candidate has, from launch, to answer `--compatibility`.
///
/// This is a hang guard, not a speed target: a candidate that answers takes
/// milliseconds. The allowance is wide because launch is not all the
/// candidate's own time. macOS assesses the first exec of every new
/// executable file before it runs, one file at a time across the whole host,
/// and the private copy below is always new. Outside a developer-tools
/// context that costs about 0.13 s for a small file and seconds for a large
/// one, and a probe waits behind every other new executable the host is
/// starting (#722).
pub(crate) const QUERY_DEADLINE: Duration = Duration::from_secs(60);

/// The largest answer a candidate may give.
const ANSWER_LIMIT: usize = 4096;

/// How far a compatibility query got, so a failure says which phase stalled.
#[derive(Debug, Default)]
struct QueryProgress {
    /// The candidate's process id once it was launched.
    pid: Option<u32>,
    /// From the start of the deadline to a successful launch.
    launched: Option<Duration>,
    /// From the start of the deadline to the candidate's first output.
    first_output: Option<Duration>,
    /// From the start of the deadline to the candidate's exit.
    exited: Option<Duration>,
}

impl std::fmt::Display for QueryProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.pid, self.launched) {
            (Some(pid), Some(after)) => write!(f, "launched as pid {pid} after {after:?}")?,
            _ => write!(f, "not launched")?,
        }
        match self.first_output {
            Some(after) => write!(f, ", first output after {after:?}")?,
            None => write!(f, ", no output")?,
        }
        match self.exited {
            Some(after) => write!(f, ", exited after {after:?}"),
            None => write!(f, ", still running"),
        }
    }
}

/// A private, executable copy of a candidate binary, for one compatibility
/// query. Dropping it deletes the file.
pub(super) struct Probe(tempfile::TempPath);

impl Probe {
    /// Wrap a private executable file that has been signature-checked.
    pub(super) fn new(path: tempfile::TempPath) -> Self {
        Self(path)
    }

    /// The file, to stage once the query has passed.
    pub(super) fn into_temp_path(self) -> tempfile::TempPath {
        self.0
    }
}

/// Run a probe whose bytes were signature-checked before it was handed
/// over, and check that it reads and writes this build's formats. Returns
/// the version the candidate says it is, if it says.
pub(super) async fn query_probe(probe: &Probe) -> Result<Option<BinaryVersion>, UpgradeError> {
    query(&probe.0).await
}

/// Delete a probe that won't be staged, on the blocking pool: unlinking a
/// release-sized file frees all of its pages, which on a busy disk took
/// longer than a Raft heartbeat on the caller's worker (#794).
pub(super) async fn discard_probe(probe: Probe) {
    // A delete that fails leaves a stray temporary file behind, as
    // `TempPath`'s own drop would; the caller has its answer already.
    let _ = tokio::task::spawn_blocking(move || probe.0.close()).await;
}

/// Ask the executable at `executable` which formats it uses.
async fn query(executable: &Path) -> Result<Option<BinaryVersion>, UpgradeError> {
    let mut command = tokio::process::Command::new(executable);
    command
        .arg("--compatibility")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    query_with(command).await
}

/// What [`launch`] hands back: the command, for a retry, and its result.
type Launched = (
    tokio::process::Command,
    std::io::Result<tokio::process::Child>,
);

/// Start `command` on the blocking pool and hand it back with the result.
///
/// Launching blocks until the new program has been exec'd, and on macOS
/// the first exec of a new file waits for the host to assess it: seconds,
/// for a release-sized binary on a busy host. That wait would stop every
/// task on the caller's worker, the node's Raft core among them (#793).
/// The command comes back so an `ETXTBSY` retry can launch it again.
async fn launch(mut command: tokio::process::Command) -> Result<Launched, UpgradeError> {
    // Blocking-pool threads carry the runtime's context, so the child is
    // registered with the runtime that will wait for it. If the caller is
    // cancelled first, the child is dropped when the launch finishes, and
    // `kill_on_drop` stops it.
    let launched = tokio::task::spawn_blocking(move || {
        let launched = command.spawn();
        (command, launched)
    })
    .await
    .map_err(std::io::Error::other)?;
    Ok(launched)
}

/// Run a prepared compatibility query and check the answer.
async fn query_with(
    mut command: tokio::process::Command,
) -> Result<Option<BinaryVersion>, UpgradeError> {
    let started = tokio::time::Instant::now();
    let deadline = started + QUERY_DEADLINE;
    let mut progress = QueryProgress::default();
    let mut child = loop {
        let (returned, launched) = launch(command).await?;
        command = returned;
        match launched {
            Ok(child) => break child,
            // Another concurrent fork can briefly inherit the writable file
            // before its exec closes CLOEXEC descriptors. Retain the same
            // private verified bytes and the original query deadline.
            Err(error)
                if error.raw_os_error() == Some(nix::libc::ETXTBSY)
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep_until(
                    (tokio::time::Instant::now() + Duration::from_millis(10)).min(deadline),
                )
                .await;
            }
            Err(error) => {
                return Err(UpgradeError::IncompatibleBinary(format!(
                    "cannot query candidate: {error}"
                )));
            }
        }
    };
    progress.pid = child.id();
    progress.launched = Some(started.elapsed());
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| UpgradeError::IncompatibleBinary("missing query output pipe".into()))?;

    // Wait for both the end of the answer and the exit, noting when each
    // happens. `read` and `wait` are both cancel-safe, so losing a `select!`
    // round to the other branch drops nothing.
    let mut output = Vec::new();
    let mut status = None;
    let mut answered = false;
    let mut chunk = [0u8; 1024];
    let expired = tokio::time::sleep_until(deadline);
    tokio::pin!(expired);
    let outcome = loop {
        if let (true, Some(status)) = (answered, status) {
            break Ok(status);
        }
        tokio::select! {
            read = stdout.read(&mut chunk), if !answered => match read {
                Ok(0) => answered = true,
                Ok(n) => {
                    progress.first_output.get_or_insert(started.elapsed());
                    output.extend_from_slice(&chunk[..n]);
                    if output.len() > ANSWER_LIMIT {
                        break Err(format!("output exceeds {ANSWER_LIMIT} bytes"));
                    }
                }
                Err(error) => break Err(format!("cannot read the answer: {error}")),
            },
            exit = child.wait(), if status.is_none() => match exit {
                Ok(exit) => {
                    progress.exited = Some(started.elapsed());
                    status = Some(exit);
                }
                Err(error) => break Err(format!("cannot wait for the candidate: {error}")),
            },
            () = &mut expired => {
                break Err(format!("timed out after {}s", QUERY_DEADLINE.as_secs()));
            }
        }
    };
    let status = match outcome {
        Ok(status) => status,
        Err(reason) => {
            // Reap before the caller deletes the temporary executable;
            // cancellation also kills the child through Command::kill_on_drop.
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(UpgradeError::IncompatibleBinary(format!(
                "compatibility query {reason} ({progress})"
            )));
        }
    };
    if !status.success() {
        return Err(UpgradeError::IncompatibleBinary(format!(
            "compatibility query exited {status} ({progress})"
        )));
    }
    let answer: CompatibilityAnswer = serde_json::from_slice(&output).map_err(|e| {
        UpgradeError::IncompatibleBinary(format!("invalid compatibility response: {e}"))
    })?;
    let formats = answer.formats();
    if formats == crate::compatibility::CURRENT {
        Ok(answer.version)
    } else {
        Err(UpgradeError::IncompatibleFormats {
            found: formats,
            expected: crate::compatibility::CURRENT,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// macOS's first-launch assessment (#793) holds the parent's spawn
    /// until the kernel has finished with the new file. This launch stands
    /// in for it: between fork and exec it waits until a task on the
    /// runtime answers it. On this one-thread runtime, a launch made on the
    /// runtime's thread would hold the only thread that could answer, so
    /// the child gives up after 30 s and the query fails. No wall-clock
    /// bound decides the verdict (#2801).
    #[tokio::test(flavor = "current_thread")]
    async fn a_slow_probe_launch_leaves_the_runtime_free() {
        use std::os::fd::AsRawFd as _;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let directory = tempfile::tempdir().unwrap();
        let formats = serde_json::to_string(&crate::compatibility::CURRENT).unwrap();
        let script = format!("#!/bin/sh\nprintf '%s' '{formats}'\nexit 0\n");
        let probe = directory.path().join("probe");
        std::fs::write(&probe, script).unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut command = tokio::process::Command::new(&probe);
        command
            .arg("--compatibility")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let (parent_end, child_end) = std::os::unix::net::UnixStream::pair().unwrap();
        parent_end.set_nonblocking(true).unwrap();
        let mut parent_end = tokio::net::UnixStream::from_std(parent_end).unwrap();
        let child_fd = child_end.as_raw_fd();
        // SAFETY: the closure runs in the forked child before exec, where
        // only async-signal-safe calls are allowed: `write` and `poll` are,
        // and reading errno or building an `io::Error` from a code neither
        // allocates nor takes a lock. `child_fd` stays open in the parent
        // until the query ends, so the child inherits it.
        unsafe {
            command.pre_exec(move || {
                let held = b'h';
                if libc::write(child_fd, (&raw const held).cast(), 1) != 1 {
                    return Err(std::io::Error::last_os_error());
                }
                let mut answer = libc::pollfd {
                    fd: child_fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                if libc::poll(&mut answer, 1, 30_000) != 1 {
                    return Err(std::io::Error::from_raw_os_error(libc::ETIMEDOUT));
                }
                Ok(())
            });
        }
        let answerer = tokio::spawn(async move {
            let mut held = [0; 1];
            parent_end.read_exact(&mut held).await.unwrap();
            parent_end.write_all(b"g").await.unwrap();
        });

        let answered = query_with(command).await;
        drop(child_end);

        answered.expect("the launch was never answered: did it hold the runtime's thread?");
        answerer.await.unwrap();
    }
}
