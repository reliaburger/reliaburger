//! Durable external commands for runtime lifecycle operations.
//!
//! Each collection belongs to one runtime generation. Its caller must retain
//! exclusive lifecycle ownership while registering commands and collecting
//! their retirement evidence. An inventory is not a fence against concurrent
//! registration. Timeouts retain command ownership; they never prove absence.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

use super::InstanceId;
use super::oci::{OciLinux, OciProcess, OciRoot, OciSpec, OciUser};
use super::process_control::ProcessControl;
use super::process_owner::OwnerPhase;

mod executor;
#[cfg(test)]
pub(crate) use executor::EXEC_ADMISSION_TIMEOUT;
pub(crate) use executor::ask_while_late;
pub use executor::{ClaimedCommandExecutor, DirectCommandExecutor, RuntimeCommandExecutor};

const OUTPUT_LIMIT: u64 = 1024 * 1024;

/// The bound on one short runtime command, such as `runc kill`.
pub(crate) const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

/// Identity of one immutable command attempt, independent of its caller's PID.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CommandId(InstanceId);

impl CommandId {
    /// The attempt's name, as its directory and log lines show it.
    pub(crate) fn as_str(&self) -> &str {
        &self.0.0
    }
}

/// Positive evidence currently available for a command generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandState {
    /// Intent exists, but no command has been authorised to execute.
    Prepared,
    /// Preparation was fenced before execution.
    Cancelled,
    /// The independent owner controls this command and its descendants.
    Running {
        /// Informational PID, never authority to send a recovered signal.
        pid: u32,
    },
    /// The owner confirmed the command and its supported descendants absent.
    Retired {
        /// Actual command exit code; signals have no ordinary exit code.
        exit_code: Option<i32>,
    },
}

/// Captured command output, available only after confirmed retirement.
#[derive(Debug, Clone)]
pub struct CommandOutput {
    /// Actual command exit code, or none for signal termination.
    pub exit_code: Option<i32>,
    /// Unmodified standard-output bytes.
    pub stdout: Vec<u8>,
    /// Unmodified standard-error bytes.
    pub stderr: Vec<u8>,
}

/// Failure to run, observe or retire an owned command.
#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    /// Filesystem or owner-control evidence was unavailable.
    #[error("runtime command failed: {0}")]
    Io(io::Error),
    /// The deadline expired, leaving the command's ownership record intact.
    #[error("runtime command {command:?} did not finish within {timeout:?}")]
    TimedOut {
        /// Attempt that still needs positive retirement evidence.
        command: CommandId,
        /// Maximum caller wait.
        timeout: Duration,
    },
    /// Preparation was cancelled without executing a command.
    #[error("runtime command was cancelled before execution")]
    Cancelled,
    /// The command retired, but its output cannot be returned within the bound.
    #[error("runtime command output exceeds 1 MiB limit")]
    OutputTooLarge,
}

crate::error_chain::cause_from!(CommandError::Io(io::Error),);

impl CommandError {
    /// Whether a live owner's answer was lost or late, so that asking again
    /// may succeed. It says nothing about the command itself.
    pub(crate) fn is_transient(&self) -> bool {
        matches!(self, Self::Io(error) if transient_control_error(error))
    }
}

/// Durable command attempts belonging to one exclusive runtime lifecycle.
#[derive(Debug, Clone)]
pub struct OwnedCommands {
    control: ProcessControl,
}

impl OwnedCommands {
    /// Open a command collection using the hidden owner in the given Bun binary.
    pub fn new(directory: PathBuf, executable: PathBuf) -> Self {
        Self {
            control: ProcessControl::new(directory.join("commands"), executable),
        }
    }

    /// Persist immutable input before returning permission to start an attempt.
    /// Caller cancellation can leave a discoverable Prepared command, never an
    /// unrecorded execution. Paths must be representable without lossy encoding.
    pub async fn prepare(
        &self,
        program: &Path,
        arguments: &[String],
        environment: &BTreeMap<String, String>,
    ) -> Result<CommandId, CommandError> {
        self.prepare_leased(program, arguments, environment, false)
            .await
    }

    /// [`prepare`](Self::prepare), for a command whose owner must run it
    /// under a writer lease when `writer_lease` (#2114): a runc launcher of
    /// a standby-protected workload. Its owner then refuses to start it
    /// without a lease, whoever starts it.
    pub async fn prepare_leased(
        &self,
        program: &Path,
        arguments: &[String],
        environment: &BTreeMap<String, String>,
        writer_lease: bool,
    ) -> Result<CommandId, CommandError> {
        let program = program
            .to_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| io::Error::other("invalid runtime command executable path"))?;
        if program.contains('\0')
            || arguments.iter().any(|value| value.contains('\0'))
            || environment.iter().any(|(key, value)| {
                key.is_empty() || key.contains('=') || key.contains('\0') || value.contains('\0')
            })
        {
            return Err(io::Error::other("invalid runtime command argument or environment").into());
        }
        let mut nonce = [0u8; 16];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| io::Error::other("cannot generate runtime command identity"))?;
        let id = CommandId(InstanceId(format!("command-{}", hex::encode(nonce))));
        let spec = OciSpec {
            managed_volumes: Vec::new(),
            host_path_sources: Vec::new(),
            reusable_executor: false,
            host_process: false,
            initialiser: false,
            writer_lease,
            root: OciRoot {
                path: "/".into(),
                readonly: false,
            },
            process: OciProcess {
                no_new_privileges: false,
                rlimits: Vec::new(),
                args: std::iter::once(program.to_owned())
                    .chain(arguments.iter().cloned())
                    .collect(),
                env: environment
                    .iter()
                    .map(|(key, value)| format!("{key}={value}"))
                    .collect(),
                provider_env: Vec::new(),
                cwd: "/".into(),
                user: OciUser { uid: 0, gid: 0 },
                capabilities: None,
                oom_score_adj: None,
                overrides: None,
            },
            mounts: Vec::new(),
            linux: OciLinux {
                seccomp: None,
                masked_paths: Vec::new(),
                readonly_paths: Vec::new(),
                namespaces: Vec::new(),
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
        };
        self.control.prepare(&id.0, &spec).await?;
        Ok(id)
    }

    /// Return every published attempt, refusing an incomplete or corrupt inventory.
    pub async fn inventory(&self) -> Result<Vec<CommandId>, CommandError> {
        Ok(self
            .control
            .inventory()
            .await?
            .into_iter()
            .map(|launch| CommandId(launch.instance_id))
            .collect())
    }

    /// Prune positively retired attempts and their logs under exclusive collection ownership.
    /// Prepared, running and uncertain attempts remain discoverable. Command IDs
    /// are never reused, so delayed starts cannot activate a replacement after pruning.
    /// Wait for any desired output before calling this operation.
    pub async fn prune_retired(&self) -> Result<usize, CommandError> {
        Ok(self.control.prune_retired_commands().await?)
    }

    /// Return this command's private log stem; append stdout or stderr extensions.
    pub fn log_stem(&self, id: &CommandId) -> Result<PathBuf, CommandError> {
        Ok(self.control.log_stem(&id.0)?)
    }

    /// Activate the prepared generation through its independent owner.
    pub async fn start(&self, id: &CommandId) -> Result<(), CommandError> {
        self.start_leased(id, None).await
    }

    /// Activate the prepared generation under a writer lease that runs out
    /// as `writer_lease` says, when it's `Some` (#2114).
    pub async fn start_leased(
        &self,
        id: &CommandId,
        writer_lease: Option<crate::moves::writer_lease::WriterLease>,
    ) -> Result<(), CommandError> {
        self.control.start_leased(&id.0, writer_lease).await?;
        Ok(())
    }

    /// Extend a running command's writer lease (#2114).
    pub async fn renew_writer_lease(
        &self,
        id: &CommandId,
        lease: crate::moves::writer_lease::WriterLease,
    ) -> Result<u64, CommandError> {
        Ok(self.control.renew_writer_lease(&id.0, lease).await?)
    }

    /// End a running command's writer lease now (#2114).
    pub async fn revoke_writer_lease(&self, id: &CommandId) -> Result<(), CommandError> {
        Ok(self.control.revoke_writer_lease(&id.0).await?)
    }

    /// Cancel an attempt that was prepared but whose owner never started,
    /// and return whether it is now Cancelled. A delayed start then refuses.
    /// An attempt that is running, finished or starting right now is left
    /// alone; this never signals a command.
    pub async fn cancel_unstarted(&self, id: &CommandId) -> Result<bool, CommandError> {
        Ok(self.control.cancel_unstarted(&id.0).await?)
    }

    /// Run an auxiliary command supervised by this command's independent owner.
    /// Cancelling the future closes its control socket and requests child retirement.
    /// Retirement of the main command waits for every accepted auxiliary command.
    pub async fn exec(
        &self,
        id: &CommandId,
        command: &[String],
    ) -> Result<crate::grill::ExecOutput, CommandError> {
        Ok(self.control.exec(&id.0, command).await?)
    }

    /// Start a streaming exec of `command` under this command's owner, with
    /// the stdio `request` asks for (#710).
    pub(crate) async fn attach(
        &self,
        id: &CommandId,
        command: &[String],
        request: &crate::grill::exec_stream::AttachRequest,
    ) -> Result<crate::grill::exec_stream::ExecSession, CommandError> {
        Ok(self.control.attach(&id.0, command, request).await?)
    }

    /// Observe positive owner evidence; missing control never means Retired.
    pub async fn state(&self, id: &CommandId) -> Result<CommandState, CommandError> {
        let record = self.control.status(&id.0).await?;
        match record.phase {
            OwnerPhase::Prepared => Ok(CommandState::Prepared),
            OwnerPhase::Cancelled => Ok(CommandState::Cancelled),
            OwnerPhase::Running { pid } => Ok(CommandState::Running { pid }),
            OwnerPhase::Retired { exit_code } => Ok(CommandState::Retired { exit_code }),
            // status normally finishes this phase under the exclusive owner lock.
            OwnerPhase::Retiring { .. } => {
                Err(io::Error::other("runtime command control retirement is incomplete").into())
            }
        }
    }

    async fn terminal(&self, id: &CommandId) -> Result<CommandState, CommandError> {
        loop {
            match self.state(id).await {
                Ok(state @ (CommandState::Cancelled | CommandState::Retired { .. })) => {
                    return Ok(state);
                }
                Ok(_) => {}
                Err(CommandError::Io(error)) if transient_control_error(&error) => {}
                Err(error) => return Err(error),
            }
            // Polling can race a closing socket or a busy owner. Only a later
            // positive terminal record can complete this bounded wait.
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Wait for actual completion and bounded output. Timeout does not cancel
    /// the command or discharge its caller's cleanup obligation. Transient control
    /// failures retry within the same deadline; invalid ownership still refuses.
    pub async fn wait(
        &self,
        id: &CommandId,
        timeout: Duration,
    ) -> Result<CommandOutput, CommandError> {
        tokio::time::timeout(timeout, async {
            let CommandState::Retired { exit_code } = self.terminal(id).await? else {
                return Err(CommandError::Cancelled);
            };
            let stem = self.control.log_stem(&id.0)?;
            tokio::task::spawn_blocking(move || {
                let mut remaining = OUTPUT_LIMIT;
                let stdout = read_output(&stem.with_extension("stdout"), &mut remaining)?;
                let stderr = read_output(&stem.with_extension("stderr"), &mut remaining)?;
                Ok(CommandOutput {
                    exit_code,
                    stdout,
                    stderr,
                })
            })
            .await
            .map_err(io::Error::other)?
        })
        .await
        .map_err(|_| CommandError::TimedOut {
            command: id.clone(),
            timeout,
        })?
    }

    /// Request cancellation and wait for confirmed retirement. Any error leaves
    /// the record available for recovery and must prevent resource retirement.
    pub async fn retire(&self, id: &CommandId, timeout: Duration) -> Result<(), CommandError> {
        tokio::time::timeout(timeout, async {
            loop {
                match self.control.signal(&id.0, true).await {
                    Ok(()) => break,
                    Err(error) if transient_control_error(&error) => {}
                    Err(error) => return Err(error.into()),
                }
                // A lost response does not establish either acceptance or exit.
                // Force-kill is idempotent for this immutable command identity.
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            self.terminal(id).await?;
            Ok(())
        })
        .await
        .map_err(|_| CommandError::TimedOut {
            command: id.clone(),
            timeout,
        })?
    }
}

/// Run a command that only reads, such as `runc state` or `nft list`, as a
/// plain child of Bun: no owner and no durable record (#2628).
///
/// It gets what an owned command gets otherwise: Bun's allowlisted
/// environment and nothing else, `/` as its directory, no stdin and the
/// same 1 MiB output bound. A timeout or a dropped caller kills it. Only
/// for commands that change nothing: one that Bun's crash cuts short has
/// nothing to retire, so it needs no record proving it ran.
pub(crate) async fn run_query(
    program: &Path,
    arguments: &[String],
    timeout: Duration,
) -> Result<CommandOutput, CommandError> {
    let mut command = tokio::process::Command::new(program);
    command
        .args(arguments)
        .env_clear()
        .envs(super::process::host_environment(&[]))
        .current_dir("/")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(timeout, command.output())
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("runtime query did not finish within {timeout:?}"),
            )
        })??;
    if (output.stdout.len() + output.stderr.len()) as u64 > OUTPUT_LIMIT {
        return Err(CommandError::OutputTooLarge);
    }
    Ok(CommandOutput {
        exit_code: output.status.code(),
        stdout: output.stdout,
        stderr: output.stderr,
    })
}

fn transient_control_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::NotConnected
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::TimedOut
    )
}

fn read_output(path: &Path, remaining: &mut u64) -> Result<Vec<u8>, CommandError> {
    let bytes = crate::durable::read_bounded(path, *remaining, crate::durable::Access::Regular)
        .map_err(|error| match error.kind() {
            io::ErrorKind::FileTooLarge => CommandError::OutputTooLarge,
            _ => error.into(),
        })?;
    *remaining -= bytes.len() as u64;
    Ok(bytes)
}
