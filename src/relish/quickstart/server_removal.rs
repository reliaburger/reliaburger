//! `relish setup --ssh MACHINES --remove`: take a cluster built over SSH back
//! off its machines (#2574).
//!
//! It undoes what [`super::server_runner`] did, over the same SSH, and in the
//! same order of care: every machine is checked before any changes, nothing
//! changes without a yes, and running it again finds nothing left to do. Then
//! it forgets this machine's state for the cluster, as `relish local
//! destroy` does for a laptop cluster, but only once every machine is clean,
//! so a failed run can be run again.

use std::collections::BTreeSet;
use std::fmt;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use schemars::JsonSchema;
use serde::Serialize;

use super::{
    security,
    ssh::{HostKey, RunAs, Ssh, SshTarget, host_key_hint, host_key_problem},
    state::Operation,
};
use crate::relish::agent::{AgentError, BuildInfo, CommandName, Envelope, ErrorCode, NextStep};
use crate::relish::local_context::{self, LocalContext};
use crate::relish::output::OutputFormat;
use crate::relish::{CommandOutcome, RelishError};

/// One machine's check or removal. Stopping Bun waits up to its 30 s stop
/// timeout, and the workloads it leaves get ten more.
const MACHINE_DEADLINE: Duration = Duration::from_secs(180);

/// Checks (`$1` is `check`) or removes (`remove`) everything setup put on a
/// machine, as root. `$2` prefixes every path, for tests; it's empty on a
/// real machine. It first prints `found=` and what was there, comma
/// separated, so a second run prints `found=` and nothing else.
///
/// The manual's removal steps ended in a reboot, which dropped the firewall
/// tables, the eBPF programs and the workloads Bun leaves running (its unit
/// has `KillMode=process`, so a restart doesn't stop them). This does each of
/// those itself instead, retiring the pinned eBPF hooks with `bun retire`
/// before the data that records them goes (#3033). It never deletes through a mount: anything still
/// mounted under Reliaburger's directories stops it before `rm`, because a
/// workload's bind mount is a host directory.
pub const MACHINE_SCRIPT: &str = r#"set -u
mode=$1
root=${2:-}
cgroup=$root/sys/fs/cgroup/reliaburger
found=
note() { found="${found:+$found,}$1"; }
[ -e "$root/etc/systemd/system/reliaburger.service" ] && note unit
[ -e "$root/etc/reliaburger" ] && note config
[ -e "$root/var/lib/reliaburger" ] && note data
for binary in "$root"/usr/local/bin/bun "$root"/usr/local/bin/bun-* "$root"/usr/local/bin/relish; do
    if [ -e "$binary" ] || [ -L "$binary" ]; then note binaries; break; fi
done
procs=$(find "$cgroup" -name cgroup.procs -exec cat {} + 2>/dev/null)
[ -n "$procs" ] && note workloads
tables=$(nft list tables 2>/dev/null | awk '$3 ~ /^reliaburger/ { print $2 " " $3 }')
[ -n "$tables" ] && note firewall
iptables -C FORWARD -i veth-+ -j ACCEPT 2>/dev/null && note forwarding
for pin in "$root"/sys/fs/bpf/reliaburger-*; do
    if [ -e "$pin" ]; then note ebpf; break; fi
done
echo "found=$found"
[ "$mode" = remove ] || exit 0

systemctl disable --now reliaburger.service >/dev/null 2>&1 || true
if [ -d "$cgroup" ]; then
    [ -e "$cgroup/cgroup.kill" ] && echo 1 >"$cgroup/cgroup.kill" 2>/dev/null
    find "$cgroup" -name cgroup.procs -exec cat {} + 2>/dev/null |
        while read -r pid; do kill -9 "$pid" 2>/dev/null; done
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        [ -z "$(find "$cgroup" -name cgroup.procs -exec cat {} + 2>/dev/null)" ] && break
        sleep 1
    done
fi
# Bun and its workloads are stopped, so retire the eBPF hooks a stop keeps
# pinned, while the data that says whose they are still exists. The
# `rm` of the pin directories below stays as the backstop.
# It reads the data directory from the config, and does nothing without one.
if [ -x "$root/usr/local/bin/bun" ] && [ -e "$root/etc/reliaburger/node.toml" ]; then
    "$root/usr/local/bin/bun" --config "$root/etc/reliaburger/node.toml" retire >/dev/null ||
        echo "bun retire failed; removing the pins directly" >&2
fi
mounted() {
    findmnt -rn -o TARGET 2>/dev/null |
        grep -E "^$root/(var/lib|run)/reliaburger(/|\$)" | sort -r
}
mounted | while read -r target; do umount "$target" 2>/dev/null || umount -l "$target"; done
left=$(mounted)
if [ -n "$left" ]; then
    echo "still mounted, so nothing was deleted: $(echo $left)" >&2
    exit 1
fi
rm -rf "$root/etc/reliaburger" "$root/var/lib/reliaburger" "$root/run/reliaburger" \
    "$root/etc/systemd/system/reliaburger.service" \
    "$root"/usr/local/bin/bun "$root"/usr/local/bin/bun-* "$root/usr/local/bin/relish"
systemctl daemon-reload >/dev/null 2>&1 || true
systemctl reset-failed reliaburger.service >/dev/null 2>&1 || true
echo "$tables" | while read -r family name; do
    [ -n "$name" ] && nft delete table "$family" "$name"
done
while iptables -D FORWARD -i veth-+ -j ACCEPT 2>/dev/null; do :; done
while iptables -D FORWARD -o veth-+ -m conntrack --ctstate RELATED,ESTABLISHED,DNAT -j ACCEPT 2>/dev/null; do :; done
rm -rf "$root"/sys/fs/bpf/reliaburger-*
[ -d "$cgroup" ] && find "$cgroup" -depth -type d -exec rmdir {} \; 2>/dev/null
exit 0
"#;

/// What `MACHINE_SCRIPT` found, from its `found=` line.
fn parse_found(output: &str) -> Result<Vec<String>> {
    let line = output
        .lines()
        .find_map(|line| line.strip_prefix("found="))
        .context("the machine didn't say what it found")?;
    Ok(line
        .split(',')
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect())
}

/// The command that removes cluster `name` from `targets`, for setup's
/// report and for the `next` step of an unconfirmed run.
pub fn command_line(relish: &str, name: &str, targets: &[SshTarget]) -> String {
    let machines: Vec<String> = targets.iter().map(ToString::to_string).collect();
    format!(
        "{relish} setup --ssh {} --name {name} --remove --yes",
        machines.join(",")
    )
}

/// Choices for `relish setup --ssh MACHINES --remove`.
pub struct Options {
    /// The cluster's name, which finds this machine's state for it.
    pub name: String,
    /// The machines to remove it from.
    pub targets: Vec<SshTarget>,
    /// `--yes`: remove without asking.
    pub confirmed: bool,
    /// `--accept-new-host-keys`: record a machine's unknown SSH host key on
    /// first contact; a changed one is still refused.
    pub accept_new_host_keys: bool,
    /// Lines for people, or an agent envelope.
    pub output: OutputFormat,
}

/// What happened on one machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MachineResult {
    /// Everything setup put there is gone.
    Removed,
    /// Nothing setup puts on a machine was there.
    Clean,
    /// Not confirmed: this is what a confirmed run removes.
    WouldRemove,
    /// The removal failed; `error` says why.
    Failed,
}

/// One machine in a [`RemoveData`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct MachineRemoval {
    /// The SSH destination, as `--ssh` names it.
    pub ssh: String,
    /// What happened to it.
    pub result: MachineResult,
    /// What was there beforehand: any of `unit`, `config` (`/etc/reliaburger`),
    /// `data` (`/var/lib/reliaburger`), `binaries`, `workloads`, `firewall`
    /// (the `reliaburger*` nftables tables), `forwarding` (the iptables
    /// FORWARD rules for containers) and `ebpf` (the pinned programs).
    pub found: Vec<String>,
    /// Why it failed, for `failed`.
    pub error: Option<String>,
    // #2938.
    /// The machine's SSH host key as this computer has it recorded, and
    /// whether this run accepted it (`--accept-new-host-keys`): compare a
    /// newly accepted one with the machine's console.
    pub host_key: HostKey,
}

impl fmt::Display for MachineRemoval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ssh = &self.ssh;
        let found = self.found.join(", ");
        match self.result {
            MachineResult::Removed => write!(f, "removed {ssh} ({found})"),
            MachineResult::Clean => write!(f, "{ssh} is already clean"),
            MachineResult::WouldRemove => write!(f, "would remove {ssh} ({found})"),
            MachineResult::Failed => write!(
                f,
                "failed {ssh}: {}",
                self.error.as_deref().unwrap_or("no reason given")
            ),
        }
    }
}

/// What became of this machine's state for the cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LocalResult {
    /// The state directory, the root backup's identity and the cluster's
    /// saved context are gone.
    Deleted,
    /// Kept, because nothing was confirmed or a machine failed: run the
    /// command again.
    Kept,
    /// There was no state for a cluster of that name here.
    None,
}

/// This machine's state for the cluster, in a [`RemoveData`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct LocalState {
    /// The cluster's state directory.
    pub state_directory: PathBuf,
    /// Deleted, kept or absent.
    pub result: LocalResult,
}

/// `data` for `relish setup --ssh MACHINES --remove -o json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct RemoveData {
    /// The cluster's name.
    pub cluster: String,
    /// Whether anything was removed. `false` without `--yes`: then each
    /// machine says what a confirmed run removes.
    pub confirmed: bool,
    /// Every machine, in the order `--ssh` names them.
    pub machines: Vec<MachineRemoval>,
    /// This machine's state for the cluster.
    pub local: LocalState,
}

impl RemoveData {
    /// Every machine was removed, or was already clean.
    pub fn complete(&self) -> bool {
        self.confirmed
            && self.machines.iter().all(|machine| {
                matches!(
                    machine.result,
                    MachineResult::Removed | MachineResult::Clean
                )
            })
    }
}

impl fmt::Display for RemoveData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for machine in &self.machines {
            writeln!(f, "{machine}")?;
        }
        write_host_keys(f, &self.machines)?;
        write_local(f, &self.local)
    }
}

/// Each machine's host key, a line each, as setup's report lists them.
fn write_host_keys(f: &mut impl fmt::Write, machines: &[MachineRemoval]) -> fmt::Result {
    for machine in machines {
        writeln!(f, "{}", machine.host_key.line(&machine.ssh))?;
    }
    Ok(())
}

fn write_local(f: &mut impl fmt::Write, local: &LocalState) -> fmt::Result {
    let directory = local.state_directory.display();
    match local.result {
        LocalResult::Deleted => writeln!(
            f,
            "deleted this machine's state for the cluster ({directory}) and its saved context"
        ),
        LocalResult::Kept => writeln!(f, "kept this machine's state for the cluster ({directory})"),
        LocalResult::None => writeln!(f, "no state for the cluster on this machine ({directory})"),
    }
}

/// Why a removal stopped before it could answer, with the envelope's code.
#[derive(Debug)]
struct Refusal {
    code: ErrorCode,
    error: anyhow::Error,
}

impl Refusal {
    fn new(code: ErrorCode, error: anyhow::Error) -> Self {
        Self { code, error }
    }
}

/// Ask on the terminal whether to go ahead, once the plan is on screen.
/// With no terminal to ask, the answer is no.
fn ask_terminal() -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        return Ok(false);
    }
    let mut stderr = std::io::stderr();
    write!(
        stderr,
        "Remove the cluster from these machines? Its workloads and data go too. [y/N] "
    )?;
    stderr.flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes" | "YES"))
}

/// Run the command as `relish` does: lines or an envelope on stdout, and
/// the exit code. Exit 1 when a machine failed or, for people, when nothing
/// was confirmed.
pub async fn run(options: Options) -> Result<CommandOutcome, RelishError> {
    let root = local_context::root_directory()?;
    let ssh = Ssh::new(MACHINE_DEADLINE).accepting_new_host_keys(options.accept_new_host_keys);
    let narrate = options.output == OutputFormat::Human;
    let outcome = remove(&ssh, &root, &options, narrate, &mut ask_terminal).await;
    if narrate {
        let data =
            outcome.map_err(|refusal| RelishError::SetupRemove(format!("{:#}", refusal.error)))?;
        if !data.confirmed {
            return Err(RelishError::SetupRemove(format!(
                "nothing removed: run `{}` to remove it",
                command_line("relish", &options.name, &options.targets)
            )));
        }
        let mut text = String::new();
        let _ = write_local(&mut text, &data.local);
        print!("{text}");
        return Ok(if data.complete() {
            CommandOutcome::Clean
        } else {
            CommandOutcome::Problems
        });
    }
    let (envelope, code) = match outcome {
        Ok(data) => {
            let code = if data.confirmed && !data.complete() {
                1
            } else {
                0
            };
            (answered(&options, data)?, code)
        }
        Err(refusal) => {
            let mut error = AgentError::new(refusal.code, format!("{:#}", refusal.error));
            match refusal.code {
                ErrorCode::HostKeyUnknown => {
                    error = error.with_hint(super::server_runner::HOST_KEY_UNKNOWN_HINT);
                }
                ErrorCode::HostKeyChanged => {
                    error = error.with_hint(super::server_runner::HOST_KEY_CHANGED_HINT);
                }
                _ => {}
            }
            let envelope =
                Envelope::<()>::failed(CommandName::SetupRemove, BuildInfo::current(), error);
            let code = envelope.exit_status().code();
            (
                serde_json::to_value(envelope).map_err(RelishError::SerialiseJson)?,
                code,
            )
        }
    };
    print_envelope(&envelope, options.output)?;
    Ok(CommandOutcome::Exited(code))
}

/// Print an envelope as YAML for `yaml`, and pretty JSON otherwise.
pub(super) fn print_envelope(
    envelope: &serde_json::Value,
    output: OutputFormat,
) -> Result<(), RelishError> {
    match output {
        OutputFormat::Yaml => print!(
            "{}",
            yaml_serde::to_string(envelope).map_err(RelishError::SerialiseYaml)?
        ),
        _ => println!(
            "{}",
            serde_json::to_string_pretty(envelope).map_err(RelishError::SerialiseJson)?
        ),
    }
    Ok(())
}

/// The envelope for an answer, as a JSON value so success and failure print
/// the same way.
fn answered(options: &Options, data: RemoveData) -> Result<serde_json::Value, RelishError> {
    let mut envelope = Envelope::answered(CommandName::SetupRemove, BuildInfo::current(), &data);
    if !data.confirmed {
        envelope = envelope.with_next(NextStep {
            run: command_line("relish", &options.name, &options.targets),
            why: "remove the cluster from these machines, and this machine's state for it"
                .to_string(),
            read_only: false,
        });
    } else if !data.complete() {
        envelope = envelope.with_next(NextStep {
            run: command_line("relish", &options.name, &options.targets),
            why: "run it again once the failed machines are fixed: it skips what's gone"
                .to_string(),
            read_only: false,
        });
    }
    serde_json::to_value(envelope).map_err(RelishError::SerialiseJson)
}

/// Check every machine, ask, remove, then forget this machine's state when
/// every machine is clean. `narrate` prints each machine's line as it
/// finishes.
async fn remove(
    ssh: &Ssh,
    root: &Path,
    options: &Options,
    narrate: bool,
    confirm: &mut dyn FnMut() -> Result<bool>,
) -> Result<RemoveData, Refusal> {
    let operation = load_operation(root, &options.name, &options.targets)
        .await
        .map_err(|error| Refusal::new(ErrorCode::Conflict, error))?;
    let state_directory = root.join("clusters").join(&options.name);
    let mut plan = Vec::with_capacity(options.targets.len());
    for target in &options.targets {
        let (output, host_key) = ssh
            .first_contact(target, MACHINE_SCRIPT, &["check", ssh.root()], RunAs::Root)
            .await
            .and_then(|(output, host_key)| Ok((parse_found(&output)?, host_key)))
            .map_err(|error| {
                // A refused host key isn't an unreachable machine: it gets
                // its own code, and the hint names the flag (#2557, gap 1).
                let (code, error) = match host_key_problem(&error) {
                    Some(problem) => (
                        super::server_runner::host_key_code(problem),
                        error.context(host_key_hint(problem, target)),
                    ),
                    None => (ErrorCode::Unreachable, error),
                };
                Refusal::new(
                    code,
                    error.context("a machine failed its check, so nothing changed on any of them"),
                )
            })?;
        let result = if output.is_empty() {
            MachineResult::Clean
        } else {
            MachineResult::WouldRemove
        };
        plan.push(MachineRemoval {
            ssh: target.to_string(),
            result,
            found: output,
            error: None,
            host_key,
        });
    }
    let local = |result| LocalState {
        state_directory: state_directory.clone(),
        result: if operation.is_none() {
            LocalResult::None
        } else {
            result
        },
    };
    if narrate {
        if !options.confirmed {
            for machine in &plan {
                println!("{machine}");
            }
        }
        // Before the question, so the person compares a newly accepted key
        // with the console before saying yes.
        let mut keys = String::new();
        let _ = write_host_keys(&mut keys, &plan);
        print!("{keys}");
    }
    let confirmed = options.confirmed
        || (narrate && confirm().map_err(|error| Refusal::new(ErrorCode::Internal, error))?);
    if !confirmed {
        return Ok(RemoveData {
            cluster: options.name.clone(),
            confirmed: false,
            machines: plan,
            local: local(LocalResult::Kept),
        });
    }
    let mut machines = Vec::with_capacity(plan.len());
    for (target, planned) in options.targets.iter().zip(plan) {
        let machine = match ssh
            .root_script(target, MACHINE_SCRIPT, &["remove", ssh.root()])
            .await
        {
            Ok(_) if planned.found.is_empty() => MachineRemoval {
                result: MachineResult::Clean,
                ..planned
            },
            Ok(_) => MachineRemoval {
                result: MachineResult::Removed,
                ..planned
            },
            Err(error) => MachineRemoval {
                result: MachineResult::Failed,
                error: Some(format!("{error:#}")),
                ..planned
            },
        };
        if narrate {
            println!("{machine}");
        }
        machines.push(machine);
    }
    let mut data = RemoveData {
        cluster: options.name.clone(),
        confirmed: true,
        machines,
        local: local(LocalResult::Kept),
    };
    if data.complete()
        && let Some(operation) = operation
    {
        forget(root, operation)
            .await
            .map_err(|error| Refusal::new(ErrorCode::Internal, error))?;
        data.local.result = LocalResult::Deleted;
    }
    Ok(data)
}

/// This machine's state for cluster `name`, when there is any, locked as
/// setup locks it. Its machines must be the ones given: otherwise `--name`
/// names another cluster.
async fn load_operation(
    root: &Path,
    name: &str,
    targets: &[SshTarget],
) -> Result<Option<Operation>> {
    let root = root.to_path_buf();
    let name = name.to_owned();
    let targets = targets.to_vec();
    tokio::task::spawn_blocking(move || -> Result<Option<Operation>> {
        let operation = match Operation::load(&root, &name) {
            Ok(operation) => operation,
            Err(RelishError::LocalClusterNotFound { .. }) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let saved = &operation.state.spec.ssh;
        if saved.is_empty() {
            bail!("cluster {name} is a laptop cluster; remove it with `relish local destroy --name {name}`");
        }
        let given: BTreeSet<String> = targets.iter().map(ToString::to_string).collect();
        let built: BTreeSet<String> = saved.iter().map(ToString::to_string).collect();
        if given != built {
            let built: Vec<String> = saved.iter().map(ToString::to_string).collect();
            bail!(
                "cluster {name} was built on {}, not the machines --ssh names; pass those, \
                 or the --name of the cluster on these machines",
                built.join(",")
            );
        }
        Ok(Some(operation))
    })
    .await?
}

/// Forget the cluster here: its saved context, if it's the active one, the
/// identity that opens its root backup, and its whole state directory, the
/// lock file last (#2557, gap 13).
async fn forget(root: &Path, operation: Operation) -> Result<()> {
    let context = root.join("context.json");
    tokio::task::spawn_blocking(move || -> Result<()> {
        if let Some(identity) = security::existing(&operation)
            .ok()
            .and_then(|bootstrap| bootstrap.root_backup)
            .map(|files| files.identity)
            && let Err(error) = std::fs::remove_file(&identity)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error.into());
        }
        LocalContext::remove_owned(&context, &operation.state.id)?;
        operation.remove()?;
        Ok(())
    })
    .await?
}

#[cfg(all(test, unix))]
mod tests;
