/// Dev cluster management via Lima VMs.
///
/// Spins up real Ubuntu VMs running `bun` rootful under `sudo` (runc needs
/// root for namespaces/netns), with gossip networking and Raft consensus.
/// The Reliaburger equivalent of `minikube start`.
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::RelishError;
use super::local_context::LocalContext;
use super::output::{OutputFormat, print_output, progress};
use super::quickstart::lima::{GuestFile, Lima, POWER_OFF_DEADLINE};
use super::quickstart::runner::JOIN_SCRIPT;

/// The command that launches a node's `bun` agent under the given runtime,
/// at the same OOM score (-900) as the systemd units we ship. `--cluster` is
/// essential: without it the agent ignores the `[cluster]` config and runs
/// single-node. It runs under `sudo bash -c`, so Bun gets root (runc and
/// network namespaces) and can write its log under `/var/log`.
///
/// `runc` is the default for a realistic cluster; `process` runs workloads as
/// host processes, which is what the built-in `relish test` suite needs — its
/// `testapp` workload is a `bun` subcommand, so a process-runtime node runs it
/// straight from the installed binary with no image.
fn agent_launch_cmd(runtime: &str) -> String {
    agent_launch_script(
        runtime,
        std::path::Path::new("/proc/self/oom_score_adj"),
        std::path::Path::new("/var/log/bun.log"),
    )
}

/// [`agent_launch_cmd`] with the OOM score file and the log file named, so a
/// test can run the real script on a machine without `/proc` or root.
fn agent_launch_script(
    runtime: &str,
    oom_score_path: &std::path::Path,
    log_path: &std::path::Path,
) -> String {
    let oom_score_path = shell_word(&oom_score_path.to_string_lossy());
    let log_path = shell_word(&log_path.to_string_lossy());
    // The shell lowers its own OOM score first and Bun inherits it, as the
    // shipped units' `OOMScoreAdjust=-900` would (#984). If that fails, the
    // launch fails rather than start Bun at the default score.
    //
    // Only Bun goes to the background, with all three streams away from the
    // `limactl shell` session. `echo && bun ... &` would background the whole
    // list as a subshell that keeps the session's stdout open while it waits
    // on Bun, and `limactl shell` would wait on that pipe for ever (#2975).
    format!(
        "echo -900 > {oom_score_path} || exit 1; \
         nohup bun --cluster --config /etc/reliaburger/node.toml --listen 0.0.0.0:9117 \
         --runtime {runtime} < /dev/null > {log_path} 2>&1 &"
    )
}

/// How long starting one node's agent may take. The launch returns as soon as
/// Bun is in the background, so this only trips when something holds
/// `limactl shell`'s output open (#2975) or the VM stops answering.
const AGENT_START_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

/// Start a node's `bun` agent with `launch` (from [`agent_launch_cmd`]).
async fn start_agent(node_name: &str, launch: &str) -> Result<(), RelishError> {
    start_agent_with("limactl", node_name, launch, AGENT_START_DEADLINE).await
}

/// [`start_agent`] through the given `limactl` program, failing once
/// `deadline` passes instead of waiting for ever.
async fn start_agent_with(
    limactl_program: &str,
    node_name: &str,
    launch: &str,
    deadline: std::time::Duration,
) -> Result<(), RelishError> {
    let args = ["shell", node_name, "sudo", "bash", "-c", launch];
    let command = format!("limactl shell {node_name} sudo bash -c <bun launch>");
    // `kill_on_drop` stops `limactl` when the timeout drops the future, so a
    // hung launch doesn't outlive `relish`.
    let run = tokio::process::Command::new(limactl_program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(deadline, run)
        .await
        .map_err(|_| RelishError::LimaError {
            command: command.clone(),
            stderr: format!(
                "the agent launch on {node_name} did not return within {}s",
                deadline.as_secs_f32()
            ),
        })?
        .map_err(|e| RelishError::LimaError {
            command: command.clone(),
            stderr: e.to_string(),
        })?;
    if !output.status.success() {
        return Err(RelishError::LimaError {
            command,
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        });
    }
    Ok(())
}

fn invalid_input(reason: impl Into<String>) -> RelishError {
    RelishError::LimaError {
        command: "validate development cluster".into(),
        stderr: reason.into(),
    }
}

fn path_text(path: &std::path::Path) -> Result<&str, RelishError> {
    path.to_str()
        .ok_or_else(|| invalid_input(format!("path is not valid UTF-8: {}", path.display())))
}

fn shell_word(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn checkout_path() -> Result<PathBuf, RelishError> {
    let path = std::env::current_dir()?;
    path_text(&path)?;
    Ok(path)
}

fn validate_name(name: &str) -> Result<(), RelishError> {
    crate::config::node::ClusterSection {
        name: name.into(),
        ..Default::default()
    }
    .validate()
    .map_err(|e| invalid_input(e.to_string()))
}

fn validate_resources(cpus: usize, memory: &str) -> Result<(), RelishError> {
    if cpus == 0 {
        return Err(invalid_input("cpus must be greater than zero"));
    }
    let amount = ["KiB", "MiB", "GiB", "TiB"]
        .iter()
        .find_map(|unit| memory.strip_suffix(unit))
        .and_then(|digits| digits.parse::<u64>().ok());
    if !amount.is_some_and(|amount| amount > 0) {
        return Err(invalid_input(
            "memory must be a positive whole size such as 2GiB",
        ));
    }
    Ok(())
}

fn validate_runtime(runtime: &str) -> Result<(), RelishError> {
    if !matches!(runtime, "runc" | "process") {
        return Err(invalid_input("runtime must be runc or process"));
    }
    Ok(())
}

fn validate_cluster(cluster: &DevCluster, requested_name: &str) -> Result<(), RelishError> {
    validate_name(requested_name)?;
    if cluster.name != requested_name || cluster.nodes.is_empty() {
        return Err(invalid_input(
            "saved cluster name must match and nodes must not be empty",
        ));
    }
    validate_runtime(&cluster.runtime)?;
    for (index, node) in cluster.nodes.iter().enumerate() {
        if node.name != format!("reliaburger-{requested_name}-{}", index + 1) {
            return Err(invalid_input(format!(
                "saved node {} does not belong to cluster {requested_name}",
                node.name
            )));
        }
        validate_resources(node.cpus, &node.memory)?;
        if node
            .ip
            .as_deref()
            .and_then(|ip| ip.parse::<std::net::Ipv4Addr>().ok())
            .is_none()
        {
            return Err(invalid_input(format!(
                "saved node {} is missing a valid IPv4 address",
                node.name
            )));
        }
    }
    Ok(())
}

async fn require_cluster_vms(cluster: &DevCluster) -> Result<(), RelishError> {
    let names = limactl(&["list", "--format", "{{.Name}}"]).await?;
    for node in &cluster.nodes {
        if !names.lines().any(|name| name.trim() == node.name) {
            return Err(invalid_input(format!(
                "saved node {} is missing from Lima; cluster state was preserved",
                node.name
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Lima wrapper
// ---------------------------------------------------------------------------

/// Check if limactl is available in PATH.
pub fn lima_available() -> bool {
    std::process::Command::new("limactl")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Run a limactl command and return stdout.
async fn limactl(args: &[&str]) -> Result<String, RelishError> {
    let output = tokio::process::Command::new("limactl")
        .args(args)
        .output()
        .await
        .map_err(|e| RelishError::LimaError {
            command: format!("limactl {}", args.join(" ")),
            stderr: e.to_string(),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        return Err(RelishError::LimaError {
            command: format!("limactl {}", args.join(" ")),
            stderr,
        });
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Run a limactl command with `input` on its standard input and return
/// stdout. Secrets travel this way so they never appear in an argument list.
async fn limactl_with_input(args: &[&str], input: &[u8]) -> Result<String, RelishError> {
    use tokio::io::AsyncWriteExt;
    let failed = |error: std::io::Error| RelishError::LimaError {
        command: format!("limactl {}", args.join(" ")),
        stderr: error.to_string(),
    };
    let mut child = tokio::process::Command::new("limactl")
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(failed)?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input).await.map_err(failed)?;
    }
    let output = child.wait_with_output().await.map_err(failed)?;
    if !output.status.success() {
        return Err(RelishError::LimaError {
            command: format!("limactl {}", args.join(" ")),
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// How long `create` waits for the bootstrap node to mint a join token.
const JOIN_TOKEN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

/// Enrol `node` through the bootstrap node `first`, unless it already holds
/// an identity from an earlier, interrupted `create`.
async fn enrol(
    first: &str,
    node: &str,
    fingerprint: &str,
    first_ip: &str,
) -> Result<(), RelishError> {
    let committed = format!("{GUEST_IDENTITY_DIR}/bundle.committed");
    if limactl(&["shell", node, "sudo", "test", "-f", &committed])
        .await
        .is_ok()
    {
        return Ok(());
    }
    let mint = join_token_command(first, node);
    let mint: Vec<&str> = mint.iter().map(String::as_str).collect();
    // The bootstrap agent needs a few seconds to elect itself and serve.
    let deadline = std::time::Instant::now() + JOIN_TOKEN_DEADLINE;
    let token = loop {
        match limactl(&mint).await {
            Ok(token) if !token.trim().is_empty() => break token,
            Ok(_) if std::time::Instant::now() >= deadline => {
                return Err(invalid_input("the bootstrap node printed no join token"));
            }
            Err(error) if std::time::Instant::now() >= deadline => return Err(error),
            _ => tokio::time::sleep(std::time::Duration::from_secs(2)).await,
        }
    };
    let join = join_command(node, fingerprint, first_ip);
    let join: Vec<&str> = join.iter().map(String::as_str).collect();
    limactl_with_input(&join, token.trim().as_bytes()).await?;
    Ok(())
}

/// Get the inter-VM IP address of a Lima VM.
///
/// Prefers the `lima0` interface (Lima's `user-v2` network), whose address is
/// reachable *between* VMs. Falls back to the first `hostname -I` address that
/// isn't loopback or Lima's default user-mode network (`192.168.5.x`,
/// identical across VMs and not inter-reachable).
async fn get_vm_ip(name: &str) -> Result<String, RelishError> {
    // `ip -4 -o addr show lima0` → "2: lima0    inet 192.168.104.3/24 brd ..."
    if let Ok(out) = limactl(&["shell", name, "ip", "-4", "-o", "addr", "show", "lima0"]).await
        && let Some(ip) = out
            .split_whitespace()
            .skip_while(|t| *t != "inet")
            .nth(1)
            .and_then(|cidr| cidr.split('/').next())
        && !ip.is_empty()
    {
        return Ok(ip.to_string());
    }

    let output = limactl(&["shell", name, "hostname", "-I"]).await?;
    let ip = output
        .split_whitespace()
        .find(|ip| !ip.starts_with("127.") && !ip.starts_with("192.168.5."))
        .or_else(|| output.split_whitespace().next())
        .unwrap_or("")
        .to_string();
    if ip.is_empty() {
        return Err(RelishError::LimaError {
            command: format!("get IP for {name}"),
            stderr: "no IP address found".to_string(),
        });
    }
    Ok(ip)
}

// ---------------------------------------------------------------------------
// Building binaries for the VMs
// ---------------------------------------------------------------------------

/// Ensure the Linux build VM (`reliaburger-test`) exists and is running.
/// Shared by `dev test` and `dev create` (which builds the cluster binaries
/// here). Creating it is a one-time cost; it persists with its cargo cache.
async fn ensure_build_vm() -> Result<(), RelishError> {
    path_text(&std::env::temp_dir())?;
    let list = limactl(&["list", "--format", "{{.Name}}"]).await?;
    if !list.lines().any(|l| l.trim() == TEST_VM_NAME) {
        eprintln!("creating build VM ({TEST_VM_NAME})...");
        let yaml = generate_test_vm_yaml();
        let yaml_path = std::env::temp_dir().join("reliaburger-test.yaml");
        std::fs::write(&yaml_path, &yaml)?;
        limactl(&["create", "--name", TEST_VM_NAME, path_text(&yaml_path)?]).await?;
        limactl(&["start", TEST_VM_NAME]).await?;
        eprintln!("build VM ready.");
    }

    let info = limactl(&["list", "--format", "{{.Name}} {{.Status}}"]).await?;
    let running = info
        .lines()
        .any(|l| l.starts_with(TEST_VM_NAME) && l.contains("Running"));
    if !running {
        limactl(&["start", TEST_VM_NAME]).await?;
    }
    Ok(())
}

/// The VM-local cargo target dir for the current repo (matches `dev test`),
/// chosen so the host-mounted `target/` isn't used over virtiofs.
fn vm_target_dir(repo_path: &str) -> String {
    format!("/tmp/reliaburger-target{}", repo_path.replace('/', "-"))
}

/// How [`build_binaries_in_vm`] treats cargo's output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VmBuildOutput {
    /// Stream cargo's progress to the terminal, for `relish dev create`.
    Stream,
    /// Capture cargo's JSON messages, for `relish agent patch build`, which
    /// reads the compiler errors out of them. The build is `--locked`, with
    /// eBPF, as a quickstart node needs.
    Capture,
}

/// What a build in the VM produced.
#[derive(Debug)]
pub(crate) struct VmBuild {
    /// Cargo's stdout: its JSON messages when captured, empty when streamed.
    pub cargo_stdout: String,
    /// `(bun, relish)` on the host, when the build succeeded.
    pub binaries: Option<(PathBuf, PathBuf)>,
}

/// The shell command the build VM runs to build `bun` and `relish` (debug,
/// Linux) from the checkout at `source`.
///
/// Debug, because it's much faster than release and fine for a cluster you'll
/// throw away. `sudo -E` matches `dev test`, so the shared cargo cache in the
/// VM has one (root) owner rather than half root and half user.
fn vm_build_command(source: &str, output: VmBuildOutput) -> String {
    let quoted_source = shell_word(source);
    let quoted_target = shell_word(&vm_target_dir(source));
    let flags = match output {
        VmBuildOutput::Stream => "",
        // A quickstart node's bun won't start without eBPF.
        VmBuildOutput::Capture => " --locked --message-format=json --features ebpf",
    };
    format!(
        "cd {quoted_source} && source \"$HOME/.cargo/env\" && mkdir -p {quoted_target} && \
         sudo -E env PATH=\"$PATH\" CARGO_TARGET_DIR={quoted_target} \
         cargo build{flags} --bin bun --bin relish -j 2"
    )
}

/// Build `bun` and `relish` (debug, Linux) from the checkout in `source_dir`
/// inside the build VM, and copy them to `bun_out` and `relish_out` on the
/// host.
///
/// The VM mounts the home directory, so `source_dir` has to be under it. A
/// failed build is an error when streaming; when capturing, it's a
/// [`VmBuild`] with no binaries, so the caller can read the errors.
pub(crate) async fn build_binaries_in_vm(
    source_dir: &std::path::Path,
    bun_out: &std::path::Path,
    relish_out: &std::path::Path,
    output: VmBuildOutput,
) -> Result<VmBuild, RelishError> {
    let source = path_text(source_dir)?;
    let vm_target = vm_target_dir(source);
    let command = vm_build_command(source, output);
    ensure_build_vm().await?;

    let lima_error = |stderr: String| RelishError::LimaError {
        command: "build in VM".to_string(),
        stderr,
    };
    let mut build = std::process::Command::new("limactl");
    build.args(["shell", TEST_VM_NAME, "bash", "-c", &command]);
    let cargo_stdout = match output {
        VmBuildOutput::Stream => {
            // On stderr, so `relish -o json dev create` keeps stdout for its report.
            eprintln!("  building bun + relish for Linux in the build VM (first run is slow)...");
            let status = build.status().map_err(|e| lima_error(e.to_string()))?;
            if !status.success() {
                return Err(RelishError::LimaError {
                    command: "cargo build (VM)".to_string(),
                    stderr: format!(
                        "build failed with exit code {}",
                        status.code().unwrap_or(-1)
                    ),
                });
            }
            String::new()
        }
        VmBuildOutput::Capture => {
            let captured = tokio::process::Command::from(build)
                .kill_on_drop(true)
                .output()
                .await
                .map_err(|e| lima_error(e.to_string()))?;
            let stdout = String::from_utf8_lossy(&captured.stdout).into_owned();
            if !captured.status.success() {
                return Ok(VmBuild {
                    cargo_stdout: stdout,
                    binaries: None,
                });
            }
            stdout
        }
    };

    for (name, out) in [("bun", bun_out), ("relish", relish_out)] {
        limactl(&[
            "copy",
            &format!("{TEST_VM_NAME}:{vm_target}/debug/{name}"),
            path_text(out)?,
        ])
        .await?;
    }
    Ok(VmBuild {
        cargo_stdout,
        binaries: Some((bun_out.to_path_buf(), relish_out.to_path_buf())),
    })
}

/// Copy a host binary into a cluster VM at `/usr/local/bin/<name>` (via a
/// user-writable temp path + `sudo install`, since `limactl copy` runs as the
/// unprivileged lima user).
async fn install_binary(
    vm: &str,
    host_path: &std::path::Path,
    name: &str,
) -> Result<(), RelishError> {
    let tmp_dest = format!("/tmp/{name}");
    limactl(&[
        "copy",
        host_path.to_str().ok_or_else(|| RelishError::LimaError {
            command: "install binary".to_string(),
            stderr: format!("non-UTF-8 path for {name}"),
        })?,
        &format!("{vm}:{tmp_dest}"),
    ])
    .await?;
    limactl(&[
        "shell",
        vm,
        "sudo",
        "install",
        "-m",
        "755",
        &tmp_dest,
        &format!("/usr/local/bin/{name}"),
    ])
    .await?;
    Ok(())
}

/// Guest script that writes standard input to `$1` with mode `$2`, as root.
/// The file is created owner-only, so a secret is never readable by anyone
/// else, even for a moment, and never staged in a shared temporary path.
const INSTALL_SCRIPT: &str =
    "set -eu\numask 077\nmkdir -p \"$(dirname \"$1\")\"\ncat > \"$1\"\nchmod \"$2\" \"$1\"\n";

/// Copy a host file into a VM at `dest` with `mode`, through `sudo` and
/// standard input. Used for the master key, security bootstrap and identity,
/// and the public root CA.
async fn install_file(
    vm: &str,
    host_path: &std::path::Path,
    dest: &str,
    mode: u32,
) -> Result<(), RelishError> {
    let bytes = std::fs::read(host_path)?;
    let mode = format!("{mode:o}");
    limactl_with_input(
        &[
            "shell",
            vm,
            "sudo",
            "sh",
            "-c",
            INSTALL_SCRIPT,
            "sh",
            dest,
            &mode,
        ],
        &bytes,
    )
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Lima YAML generation
// ---------------------------------------------------------------------------

/// Generate a Lima YAML config for a dev cluster node.
fn generate_lima_yaml(cpus: usize, memory: &str) -> String {
    format!(
        r#"images:
  - location: "https://cloud-images.ubuntu.com/noble/current/noble-server-cloudimg-arm64.img"
    arch: "aarch64"
  - location: "https://cloud-images.ubuntu.com/noble/current/noble-server-cloudimg-amd64.img"
    arch: "x86_64"
cpus: {cpus}
memory: "{memory}"
disk: "10GiB"
networks:
  - lima: user-v2
provision:
  - mode: system
    script: |
      #!/bin/bash
      set -eux
      apt-get update -qq
      apt-get install -y -qq runc uidmap btrfs-progs nftables iproute2
      mkdir -p /etc/reliaburger
"#
    )
}

/// Where a dev node keeps its identity: the first node's comes from the host
/// bootstrap, every other node's from `relish join`.
const GUEST_IDENTITY_DIR: &str = "/etc/reliaburger/identity";

/// A world-readable copy of the cluster's root CA certificate, so the
/// unprivileged Lima user's `relish` can pin the local agent's TLS identity.
const GUEST_ROOT_CA: &str = "/etc/reliaburger/root-ca.crt";

/// Generate a node.toml config for a cluster node.
///
/// `node_ip` is the node's own shared-network IP; it's advertised so gossip,
/// Raft, and reporting bind a peer-reachable address (not loopback).
///
/// Every node requires mTLS and points at the shared master key and its
/// identity directory. Only the bootstrap node (the one with an empty
/// `join`) also points at the security bootstrap: it seeds the
/// `SecurityState` into Raft once, and it replicates to everyone else.
/// `peers` lists every dev node's address, so a joiner can reach the first
/// node's API through the perimeter to enrol before it's a member.
fn generate_node_config(
    cluster_name: &str,
    node_name: &str,
    node_ip: &str,
    first_node_ip: Option<&str>,
    peers: &[&str],
) -> String {
    let join = match first_node_ip {
        Some(ip) => format!(r#"join = ["{ip}:9443"]"#),
        None => "join = []".to_string(),
    };

    // first_node_ip is None only for the bootstrap node.
    let bootstrap_line = if first_node_ip.is_none() {
        "\nbootstrap_path = \"/etc/reliaburger/security-bootstrap.json\""
    } else {
        ""
    };
    let peers = peers
        .iter()
        .map(|peer| format!("\"{peer}\""))
        .collect::<Vec<_>>()
        .join(", ");

    format!(
        r#"# Generated by `relish dev create`: internal cluster transports require mTLS.

[node]
name = "{node_name}"

[network]
advertise_address = "{node_ip}"

[cluster]
name = "{cluster_name}"
{join}
gossip_port = 9443
raft_port = 9444
reporting_port = 9445

[security]
master_key_path = "/etc/reliaburger/master.key"{bootstrap_line}
identity_dir = "{GUEST_IDENTITY_DIR}"
require_mtls = true
bootstrap_peers = [{peers}]
"#
    )
}

/// The host directory holding a dev cluster's credentials: the master key,
/// security bootstrap, administrator token and first identity.
fn security_directory(state_root: &std::path::Path, cluster_name: &str) -> PathBuf {
    state_root.join(format!("{cluster_name}.security"))
}

/// Generate the dev cluster's credentials once, with the same bootstrap code
/// `relish setup --quickstart` uses, or reuse them on a resumed `create`.
/// The administrator token is named `dev-<cluster>-admin`, so
/// `relish token list` says which cluster it belongs to.
fn prepare_security(
    directory: &std::path::Path,
    cluster_name: &str,
    first_node: &str,
) -> Result<crate::relish::quickstart::security::Bootstrap, RelishError> {
    if let Some(parent) = directory.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let keys = crate::relish::quickstart::security::root_backup_keys_in(
        &crate::relish::local_context::root_directory()?,
    );
    crate::relish::quickstart::security::prepare_in(
        directory,
        cluster_name,
        first_node,
        &format!("dev-{cluster_name}-admin"),
        &keys,
    )
}

/// Forget a destroyed dev cluster's credentials.
fn remove_security(directory: &std::path::Path) {
    let _ = std::fs::remove_dir_all(directory);
}

/// The private credential files node `index` gets, all mode 0600.
fn node_security_files(directory: &std::path::Path, index: usize) -> Vec<GuestFile> {
    crate::relish::quickstart::security::node_security_files(directory, index)
        .into_iter()
        .map(|(source, destination)| GuestFile::private(source, &destination))
        .collect()
}

/// The context each VM's `relish` loads, so it reaches its local agent over
/// HTTPS with the administrator token and no flags.
fn guest_context(cluster_name: &str, token: &str) -> LocalContext {
    LocalContext {
        schema: 1,
        owner: format!("dev-{cluster_name}"),
        endpoint: "https://127.0.0.1:9117".to_string(),
        other_endpoints: Vec::new(),
        last_answered: None,
        token: token.to_string(),
        ca_cert: PathBuf::from(GUEST_ROOT_CA),
        service_endpoints: Default::default(),
    }
}

/// `limactl` arguments that mint a five-minute join token for `node` on the
/// first node, printing only the token on standard output.
fn join_token_command(first: &str, node: &str) -> Vec<String> {
    [
        "shell",
        first,
        "relish",
        "join-token",
        "create",
        "--node-id",
        node,
        "--ttl",
        "5m",
    ]
    .map(String::from)
    .to_vec()
}

/// `limactl` arguments that enrol `node` through the first node's API with
/// the token on standard input, pinning the cluster's root CA.
fn join_command(node: &str, fingerprint: &str, first_ip: &str) -> Vec<String> {
    vec![
        "shell".into(),
        node.into(),
        "sudo".into(),
        "sh".into(),
        "-c".into(),
        JOIN_SCRIPT.into(),
        "sh".into(),
        node.into(),
        fingerprint.into(),
        format!("https://{first_ip}:9117"),
    ]
}

// ---------------------------------------------------------------------------
// Cluster state persistence
// ---------------------------------------------------------------------------

/// Persistent state for a dev cluster.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevCluster {
    pub name: String,
    pub nodes: Vec<DevNode>,
    /// The container runtime every node runs (`runc` or `process`). Persisted
    /// so `start` relaunches with the same runtime `create` chose.
    pub runtime: String,
}

/// A single node in the dev cluster.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevNode {
    pub name: String,
    pub ip: Option<String>,
    pub cpus: usize,
    pub memory: String,
}

/// Directory for dev cluster state files.
fn state_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join(".reliaburger")
        .join("dev")
        .join("clusters")
}

fn state_path(cluster_name: &str) -> PathBuf {
    state_dir().join(format!("{cluster_name}.json"))
}

fn save_cluster(cluster: &DevCluster) -> Result<(), RelishError> {
    let dir = state_dir();
    std::fs::create_dir_all(&dir)?;
    let json = serde_json::to_string_pretty(cluster).map_err(RelishError::SerialiseJson)?;
    std::fs::write(state_path(&cluster.name), json)?;
    Ok(())
}

fn load_cluster(name: &str) -> Result<DevCluster, RelishError> {
    validate_name(name)?;
    let path = state_path(name);
    if !path.exists() {
        return Err(RelishError::DevClusterNotFound {
            name: name.to_string(),
        });
    }
    let json = std::fs::read_to_string(path)?;
    let cluster: DevCluster = serde_json::from_str(&json).map_err(|e| RelishError::LimaError {
        command: "load cluster state".to_string(),
        stderr: e.to_string(),
    })?;
    validate_cluster(&cluster, name)?;
    Ok(cluster)
}

fn delete_cluster_state(name: &str) {
    let _ = std::fs::remove_file(state_path(name));
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// Create a new dev cluster. Progress goes to stdout for people and to
/// stderr with `-o json`, which ends with the cluster's report.
#[allow(clippy::too_many_arguments)]
pub async fn create(
    name: &str,
    nodes: usize,
    cpus: usize,
    memory: &str,
    runtime: &str,
    bun: Option<PathBuf>,
    relish: Option<PathBuf>,
    output: OutputFormat,
) -> Result<(), RelishError> {
    validate_name(name)?;
    if nodes == 0 {
        return Err(invalid_input("nodes must be greater than zero"));
    }
    validate_resources(cpus, memory)?;
    validate_runtime(runtime)?;
    path_text(&std::env::temp_dir())?;
    for binary in [&bun, &relish].into_iter().flatten() {
        path_text(binary)?;
        if !binary.is_file() {
            return Err(invalid_input(format!(
                "binary does not exist: {}",
                binary.display()
            )));
        }
    }
    if bun.is_none() || relish.is_none() {
        checkout_path()?;
    }
    if !lima_available() {
        eprintln!("error: limactl not found in PATH");
        eprintln!();
        eprintln!("Install Lima:");
        eprintln!("  macOS:  brew install lima");
        eprintln!("  Linux:  https://lima-vm.io/docs/installation/");
        return Err(RelishError::LimaNotFound);
    }
    // The nodes share Lima's user-v2 network, which some QEMU builds abort on (#1495).
    #[cfg(target_os = "linux")]
    crate::relish::quickstart::preflight::qemu()
        .await
        .map_err(|error| invalid_input(format!("{error:#}")))?;

    if state_path(name).exists() {
        return Err(RelishError::DevClusterAlreadyExists {
            name: name.to_string(),
        });
    }

    progress(
        output,
        format_args!("Creating dev cluster \"{name}\" with {nodes} nodes..."),
    );

    let yaml = generate_lima_yaml(cpus, memory);
    let mut cluster = DevCluster {
        name: name.to_string(),
        nodes: Vec::new(),
        runtime: runtime.to_string(),
    };

    // Create and start each VM. Idempotent: an existing VM (e.g. from an
    // interrupted create) is reused and just (re)started, so re-running
    // `create` resumes rather than erroring on "instance already exists".
    let existing = limactl(&["list", "--format", "{{.Name}}"]).await?;
    for i in 1..=nodes {
        // Embed the cluster name so two dev clusters with different `--name`
        // don't collide on `reliaburger-1`, `-2`, … and share VMs (O14).
        let node_name = format!("reliaburger-{name}-{i}");

        if existing.lines().any(|l| l.trim() == node_name) {
            progress(
                output,
                format_args!("  {node_name} already exists — reusing"),
            );
            limactl(&["start", &node_name]).await?;
        } else {
            progress(
                output,
                format_args!("  creating {node_name} ({cpus} CPUs, {memory} RAM)..."),
            );
            let yaml_path = std::env::temp_dir().join(format!("{node_name}.yaml"));
            std::fs::write(&yaml_path, &yaml)?;
            limactl(&[
                "create",
                "--name",
                &node_name,
                path_text(&yaml_path)?,
                "--tty=false",
            ])
            .await?;
            limactl(&["start", &node_name]).await?;
            let _ = std::fs::remove_file(&yaml_path);
        }

        cluster.nodes.push(DevNode {
            name: node_name,
            ip: None,
            cpus,
            memory: memory.to_string(),
        });
    }

    // Discover IPs
    progress(output, "  discovering node IPs...");
    for node in &mut cluster.nodes {
        node.ip = Some(get_vm_ip(&node.name).await?);
    }

    let first_ip = cluster
        .nodes
        .first()
        .and_then(|node| node.ip.as_deref())
        .ok_or_else(|| invalid_input("bootstrap node has no discovered IP address"))?;
    validate_cluster(&cluster, name)?;

    // Generate the cluster's credentials once, on the host, with the same
    // bootstrap code as `relish setup --quickstart`: the CA, master key, an
    // administrator token and the first node's identity. They persist with
    // the cluster state, so a resumed `create` reuses them.
    progress(output, "  generating cluster credentials...");
    let first_name = cluster
        .nodes
        .first()
        .ok_or_else(|| invalid_input("cluster has no nodes"))?
        .name
        .clone();
    let security = security_directory(&state_dir(), name);
    let bootstrap = prepare_security(&security, name, &first_name)?;
    let token = std::fs::read_to_string(security.join("admin.token"))?;
    let context = serde_json::to_vec_pretty(&guest_context(name, token.trim()))
        .map_err(RelishError::SerialiseJson)?;
    let peers: Vec<&str> = cluster
        .nodes
        .iter()
        .filter_map(|node| node.ip.as_deref())
        .collect();

    // Generate and copy node configs + credentials
    progress(output, "  configuring cluster...");
    for (i, node) in cluster.nodes.iter().enumerate() {
        let join_ip = if i == 0 { None } else { Some(first_ip) };
        let node_ip = node.ip.as_deref().unwrap_or("127.0.0.1");
        let config = generate_node_config(name, &node.name, node_ip, join_ip, &peers);

        // Write config to a temp file, copy to a user-writable path in the VM
        // (limactl copy runs as the unprivileged lima user), then install it
        // into /etc/reliaburger with sudo.
        let config_path = std::env::temp_dir().join(format!("{}-node.toml", node.name));
        std::fs::write(&config_path, &config)?;
        limactl(&[
            "copy",
            path_text(&config_path)?,
            &format!("{}:/tmp/node.toml", node.name),
        ])
        .await?;
        limactl(&[
            "shell",
            &node.name,
            "sudo",
            "install",
            "-D",
            "-m",
            "644",
            "/tmp/node.toml",
            "/etc/reliaburger/node.toml",
        ])
        .await?;
        let _ = std::fs::remove_file(&config_path);

        // Master key on every node; the security bootstrap and the first
        // identity only on the bootstrap node. The others enrol below.
        for file in node_security_files(&security, i) {
            install_file(&node.name, &file.source, &file.destination, file.mode).await?;
        }
        install_file(
            &node.name,
            &security.join("identity/root-ca.crt"),
            GUEST_ROOT_CA,
            0o644,
        )
        .await?;
        // The Lima user's relish reads its context from its own home, so
        // write it there, owner-only, without a temporary copy on disk.
        limactl_with_input(
            &[
                "shell",
                &node.name,
                "sh",
                "-c",
                "umask 077 && mkdir -p \"$HOME/.reliaburger\" && \
                 cat > \"$HOME/.reliaburger/context.json\"",
            ],
            &context,
        )
        .await?;
    }

    // Build (or use the provided) Linux binaries, then install on every node.
    let (bun_path, relish_path) = match (bun, relish) {
        (Some(bun), Some(relish)) => (bun, relish),
        (bun, relish) => {
            let tmp = std::env::temp_dir();
            let build = build_binaries_in_vm(
                &checkout_path()?,
                &tmp.join("reliaburger-dev-bun"),
                &tmp.join("reliaburger-dev-relish"),
                VmBuildOutput::Stream,
            )
            .await?;
            let (built_bun, built_relish) =
                build.binaries.ok_or_else(|| RelishError::LimaError {
                    command: "cargo build (VM)".to_string(),
                    stderr: "the build left no binaries".to_string(),
                })?;
            (bun.unwrap_or(built_bun), relish.unwrap_or(built_relish))
        }
    };

    progress(output, "  installing binaries on nodes...");
    for node in &cluster.nodes {
        install_binary(&node.name, &bun_path, "bun").await?;
        install_binary(&node.name, &relish_path, "relish").await?;
    }

    // Start the bootstrap node, then enrol and start every other node through
    // it: a join token bound to the node's name, then `relish join`.
    progress(output, "  starting bun agents...");
    let launch = agent_launch_cmd(&cluster.runtime);
    start_agent(&first_name, &launch).await?;
    for node in cluster.nodes.iter().skip(1) {
        progress(output, format_args!("  enrolling {}...", node.name));
        enrol(
            &first_name,
            &node.name,
            &bootstrap.root_fingerprint,
            first_ip,
        )
        .await?;
        start_agent(&node.name, &launch).await?;
    }

    save_cluster(&cluster)?;

    // Give the cluster time to gossip, elect a leader, and form the council,
    // then report the actual state (best-effort — don't fail create if the
    // API isn't ready yet).
    progress(output, "  waiting for the cluster to converge...");
    tokio::time::sleep(std::time::Duration::from_secs(8)).await;

    // The nodes sit on Lima's user-v2 network, which the host can't route to,
    // so query the council from *inside* node 1 (where `relish` talks to the
    // local agent on 127.0.0.1). Best-effort — don't fail create if it's slow.
    let first = &cluster
        .nodes
        .first()
        .ok_or_else(|| invalid_input("cluster has no nodes"))?
        .name;
    let council = limactl(&["shell", first, "relish", "council"]).await;
    let ready = matches!(&council, Ok(out) if !out.trim().is_empty());
    if output != OutputFormat::Human {
        return print_output(&DevClusterReport::new(&cluster, ready, None), output);
    }
    println!();
    match council {
        Ok(out) if !out.trim().is_empty() => {
            println!("Dev cluster \"{name}\" ready:");
            print!("{out}");
        }
        _ => {
            println!("Dev cluster \"{name}\" created ({nodes} nodes) — still converging.");
            for node in &cluster.nodes {
                println!(
                    "  {}: {}",
                    node.name,
                    node.ip.as_deref().unwrap_or("unknown")
                );
            }
        }
    }

    println!();
    println!("Check: limactl shell {first} relish nodes   (also: council)");

    Ok(())
}

/// A dev cluster as `relish dev create`, `status`, `stop`, `start` and
/// `destroy` report it with `-o json`.
#[derive(Debug, Serialize)]
pub struct DevClusterReport<'a> {
    pub cluster: &'a str,
    pub runtime: &'a str,
    pub nodes: Vec<DevNodeReport<'a>>,
    /// After `create`: the council answered from node 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ready: Option<bool>,
    /// After `stop`, `start` or `destroy`: what happened to every VM.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<DevAction>,
}

/// One VM in a [`DevClusterReport`].
#[derive(Debug, Serialize)]
pub struct DevNodeReport<'a> {
    pub name: &'a str,
    pub ip: Option<&'a str>,
    pub cpus: usize,
    pub memory: &'a str,
    /// What Lima says, for `status`: `Running`, `Stopped`, or `unknown`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vm_status: Option<String>,
}

/// What `relish dev stop`, `start` or `destroy` did to every VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DevAction {
    Stopped,
    Started,
    Destroyed,
}

impl<'a> DevClusterReport<'a> {
    fn new(cluster: &'a DevCluster, ready: bool, action: Option<DevAction>) -> Self {
        Self {
            cluster: &cluster.name,
            runtime: &cluster.runtime,
            nodes: cluster
                .nodes
                .iter()
                .map(|node| DevNodeReport {
                    name: &node.name,
                    ip: node.ip.as_deref(),
                    cpus: node.cpus,
                    memory: &node.memory,
                    vm_status: None,
                })
                .collect(),
            ready: action.is_none().then_some(ready),
            action,
        }
    }
}

impl std::fmt::Display for DevClusterReport<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = self.cluster;
        match self.action {
            Some(DevAction::Stopped) => return writeln!(f, "Dev cluster \"{name}\" stopped."),
            Some(DevAction::Started) => return writeln!(f, "Dev cluster \"{name}\" started."),
            Some(DevAction::Destroyed) => {
                return writeln!(f, "Dev cluster \"{name}\" destroyed.");
            }
            None => {}
        }
        writeln!(f, "{:<12} {:<6} {:<10}", "CLUSTER", "NODES", "STATUS")?;
        writeln!(f, "{:<12} {:<6} {:<10}", name, self.nodes.len(), "created")?;
        writeln!(f)?;
        writeln!(
            f,
            "{:<20} {:<18} {:<6} {:<8} {:<10}",
            "NODE", "IP", "CPUS", "MEM", "STATUS"
        )?;
        for node in &self.nodes {
            writeln!(
                f,
                "{:<20} {:<18} {:<6} {:<8} {:<10}",
                node.name,
                node.ip.unwrap_or("unknown"),
                node.cpus,
                node.memory,
                node.vm_status.as_deref().unwrap_or("unknown")
            )?;
        }
        Ok(())
    }
}

/// Show dev cluster status.
pub async fn status(name: &str, output: OutputFormat) -> Result<(), RelishError> {
    let cluster = load_cluster(name)?;
    let mut report = DevClusterReport::new(&cluster, false, None);
    report.ready = None;
    for node in &mut report.nodes {
        // Check if VM is running via limactl
        let vm_status = limactl(&["list", "--json"])
            .await
            .ok()
            .and_then(|json| {
                // Lima outputs one JSON object per line
                json.lines()
                    .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                    .find(|v| v["name"].as_str() == Some(node.name))
                    .and_then(|v| v["status"].as_str().map(String::from))
            })
            .unwrap_or_else(|| "unknown".to_string());
        node.vm_status = Some(vm_status);
    }
    print_output(&report, output)
}

/// Open a shell on a dev cluster node.
pub async fn shell(node_name: &str) -> Result<(), RelishError> {
    // Use std::process::Command for interactive shell (not tokio — needs PTY)
    let status = std::process::Command::new("limactl")
        .args(["shell", node_name])
        .status()
        .map_err(|e| RelishError::LimaError {
            command: format!("limactl shell {node_name}"),
            stderr: e.to_string(),
        })?;

    if !status.success() {
        return Err(RelishError::LimaError {
            command: format!("limactl shell {node_name}"),
            stderr: "shell exited with error".to_string(),
        });
    }

    Ok(())
}

/// Stop all VMs in a dev cluster.
pub async fn stop(name: &str, output: OutputFormat) -> Result<(), RelishError> {
    let cluster = load_cluster(name)?;
    require_cluster_vms(&cluster).await?;
    progress(
        output,
        format_args!("Stopping {} nodes...", cluster.nodes.len()),
    );
    // Each guest powers itself off, because `limactl stop` power-cuts it
    // (#1023). Each Lima command gets the same 120 s as `relish local`.
    let lima = Lima::new(
        PathBuf::from("limactl"),
        std::time::Duration::from_secs(120),
    );
    for node in &cluster.nodes {
        lima.power_off(&node.name, POWER_OFF_DEADLINE)
            .await
            .map_err(|error| RelishError::LimaError {
                command: format!("power off {}", node.name),
                stderr: format!("{error:#}"),
            })?;
    }
    print_output(
        &DevClusterReport::new(&cluster, false, Some(DevAction::Stopped)),
        output,
    )
}

/// Start all VMs in a stopped dev cluster.
pub async fn start(name: &str, output: OutputFormat) -> Result<(), RelishError> {
    let cluster = load_cluster(name)?;
    require_cluster_vms(&cluster).await?;
    progress(
        output,
        format_args!("Starting {} nodes...", cluster.nodes.len()),
    );
    for node in &cluster.nodes {
        limactl(&["start", &node.name]).await?;
    }

    // Restart bun agents with the runtime this cluster was created with.
    let launch = agent_launch_cmd(&cluster.runtime);
    for node in &cluster.nodes {
        start_agent(&node.name, &launch).await?;
    }

    print_output(
        &DevClusterReport::new(&cluster, false, Some(DevAction::Started)),
        output,
    )
}

/// Destroy a dev cluster (stop and delete all VMs).
pub async fn destroy(name: &str, output: OutputFormat) -> Result<(), RelishError> {
    let cluster = load_cluster(name)?;
    require_cluster_vms(&cluster).await?;
    progress(
        output,
        format_args!("Stopping and deleting {} nodes...", cluster.nodes.len()),
    );
    for node in &cluster.nodes {
        limactl(&["stop", &node.name]).await?;
        limactl(&["delete", &node.name, "-f"]).await?;
    }
    delete_cluster_state(name);
    remove_security(&security_directory(&state_dir(), name));
    print_output(
        &DevClusterReport::new(&cluster, false, Some(DevAction::Destroyed)),
        output,
    )?;

    // The build VM (`reliaburger-test`) is shared across all dev clusters, so
    // destroying one cluster must NOT delete it (O14) — that would break every
    // other cluster's next `create`/`test`. Remove it explicitly with
    // `relish dev test-vm-destroy` when you actually want it gone.

    Ok(())
}

// ---------------------------------------------------------------------------
// Test VM
// ---------------------------------------------------------------------------

const TEST_VM_NAME: &str = "reliaburger-test";

/// Generate Lima YAML for the test VM.
///
/// Installs Rust toolchain, runc, slirp4netns, and build tools.
/// The home directory is mounted read-write so the repo and cargo
/// cache are shared with the host.
fn generate_test_vm_yaml() -> String {
    r#"images:
  - location: "https://cloud-images.ubuntu.com/noble/current/noble-server-cloudimg-arm64.img"
    arch: "aarch64"
  - location: "https://cloud-images.ubuntu.com/noble/current/noble-server-cloudimg-amd64.img"
    arch: "x86_64"
cpus: 4
memory: "8GiB"
disk: "50GiB"
mountType: "virtiofs"
mounts:
  - location: "~"
    writable: true
provision:
  - mode: system
    script: |
      #!/bin/bash
      set -eux
      apt-get update -qq
      apt-get install -y -qq runc uidmap nftables iproute2 slirp4netns curl buildah btrfs-progs build-essential pkg-config libssl-dev clang llvm libbpf-dev linux-headers-$(uname -r)
  - mode: user
    script: |
      #!/bin/bash
      set -eux
      if [ ! -f "$HOME/.cargo/bin/rustup" ]; then
        curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable
      fi
"#
    .to_string()
}

/// Run cargo test inside a Lima VM with all Linux test env vars.
///
/// Creates the test VM on first run, reuses it afterwards. The
/// repo is mounted from the host, so no code copying needed. The
/// Rust toolchain and cargo cache persist inside the VM.
///
/// The test run's own output streams to the terminal for people; with `-o
/// json` it streams to stderr and stdout gets `{filter, passed}` at the end.
pub async fn test(
    filter: Option<&str>,
    recreate: bool,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let repo_dir = checkout_path()?;
    path_text(&std::env::temp_dir())?;
    let repo_path = path_text(&repo_dir)?;
    let quoted_repo = shell_word(repo_path);
    let quoted_target = shell_word(&vm_target_dir(repo_path));
    if filter.is_some_and(|filter| filter.starts_with('-') || filter.contains('\0')) {
        return Err(invalid_input(
            "test filter must be a test name, not a command-line option",
        ));
    }

    if !lima_available() {
        eprintln!("error: limactl not found in PATH");
        eprintln!();
        eprintln!("Install Lima:");
        eprintln!("  macOS:  brew install lima");
        eprintln!("  Linux:  https://lima-vm.io/docs/installation/");
        return Err(RelishError::LimaNotFound);
    }

    // Delete the existing test VM if --recreate was requested
    let list = limactl(&["list", "--format", "{{.Name}}"]).await?;
    if recreate && list.lines().any(|l| l.trim() == TEST_VM_NAME) {
        eprintln!("deleting test VM ({TEST_VM_NAME})...");
        limactl(&["delete", "--force", TEST_VM_NAME]).await?;
    }

    // Ensure the build/test VM exists and is running.
    ensure_build_vm().await?;

    // Use sudo for tests that need root (netns, runc, eBPF).
    // Pass through the cargo env and HOME so rustup/cargo work.
    // Use --test-threads=1 because netns/veth tests can't run in
    // parallel (they share the host network namespace).
    // Use -j 2 to limit parallel compile/link jobs — DataFusion + Arrow
    // produce large binaries and the linker can OOM the VM at -j 4.
    let mut test_cmd = format!(
        "cd {quoted_repo} && source \"$HOME/.cargo/env\" && \
         mkdir -p {quoted_target} && \
         sudo -E env PATH=\"$PATH\" \
         CARGO_TARGET_DIR={quoted_target} \
         RELIABURGER_RUNC_TESTS=1 \
         RELIABURGER_NETNS_TESTS=1 \
         RELIABURGER_EBPF_TESTS=1 \
         RELIABURGER_BTRFS_TESTS=1 \
         RELIABURGER_BUILDAH_TESTS=1 \
         cargo test -j 2 --features ebpf"
    );

    if let Some(f) = filter {
        test_cmd.push(' ');
        test_cmd.push_str(&shell_word(f));
    }
    test_cmd.push_str(" -- --test-threads=1");

    eprintln!("running tests in VM...");
    eprintln!();

    // Run interactively so output streams to the terminal
    let status = std::process::Command::new("limactl")
        .args(["shell", TEST_VM_NAME, "bash", "-c", &test_cmd])
        .stdout(child_stdout(output))
        .status()
        .map_err(|e| RelishError::LimaError {
            command: "run tests".to_string(),
            stderr: e.to_string(),
        })?;

    if !status.success() {
        return Err(RelishError::LimaError {
            command: "cargo test".to_string(),
            stderr: format!(
                "tests failed with exit code {}",
                status.code().unwrap_or(-1)
            ),
        });
    }

    print_output(
        &TestRun {
            filter,
            passed: true,
        },
        output,
    )
}

/// Where a Lima command's stdout goes: the terminal for people, stderr
/// when relish's own stdout carries JSON or YAML.
fn child_stdout(output: OutputFormat) -> std::process::Stdio {
    match output {
        OutputFormat::Human => std::process::Stdio::inherit(),
        OutputFormat::Json | OutputFormat::Yaml => std::io::stderr().into(),
    }
}

/// A `relish dev test` run that passed. A failing run is an error.
#[derive(Debug, Serialize)]
pub struct TestRun<'a> {
    pub filter: Option<&'a str>,
    pub passed: bool,
}

impl std::fmt::Display for TestRun<'_> {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // People watched cargo say so.
        Ok(())
    }
}

/// What `relish dev disk` or `dev clean` found in the build VM. The VM's
/// own report is `output`, as `df` and `du` print it.
#[derive(Debug, Serialize)]
pub struct BuildVmReport {
    pub vm: &'static str,
    /// The build VM exists.
    pub exists: bool,
    pub output: String,
}

impl std::fmt::Display for BuildVmReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.output)
    }
}

/// Run `cmd` in the build VM: streamed to the terminal for people,
/// captured into a [`BuildVmReport`] for `-o json`.
async fn run_in_build_vm(
    cmd: &str,
    what: &str,
    failure: &str,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let error = |stderr: String| RelishError::LimaError {
        command: what.to_string(),
        stderr,
    };
    if output == OutputFormat::Human {
        let status = std::process::Command::new("limactl")
            .args(["shell", TEST_VM_NAME, "bash", "-c", cmd])
            .status()
            .map_err(|e| error(e.to_string()))?;
        if !status.success() {
            return Err(error(failure.to_string()));
        }
        return Ok(());
    }
    let captured = std::process::Command::new("limactl")
        .args(["shell", TEST_VM_NAME, "bash", "-c", cmd])
        .output()
        .map_err(|e| error(e.to_string()))?;
    if !captured.status.success() {
        return Err(error(failure.to_string()));
    }
    print_output(
        &BuildVmReport {
            vm: TEST_VM_NAME,
            exists: true,
            output: String::from_utf8_lossy(&captured.stdout).into_owned(),
        },
        output,
    )
}

/// The build VM isn't there: say so on stderr, and as data for `-o json`.
fn no_build_vm(message: &str, output: OutputFormat) -> Result<(), RelishError> {
    eprintln!("{message}");
    if output == OutputFormat::Human {
        return Ok(());
    }
    print_output(
        &BuildVmReport {
            vm: TEST_VM_NAME,
            exists: false,
            output: String::new(),
        },
        output,
    )
}

/// Show disk usage inside the test VM.
///
/// Prints filesystem usage and the size of the cargo target directory.
pub async fn disk(output: OutputFormat) -> Result<(), RelishError> {
    if !lima_available() {
        return Err(RelishError::LimaNotFound);
    }

    let list = limactl(&["list", "--format", "{{.Name}}"]).await?;
    if !list.lines().any(|l| l.trim() == TEST_VM_NAME) {
        return no_build_vm(
            &format!("test VM ({TEST_VM_NAME}) does not exist — nothing to show"),
            output,
        );
    }

    let cmd = "echo '=== Filesystem ===' && df -h / && \
               echo && echo '=== Cargo target dirs ===' && \
               du -sh /tmp/reliaburger-target-* 2>/dev/null || echo '(none)'";
    run_in_build_vm(cmd, "disk usage", "failed to query disk usage", output).await
}

/// Clean cargo build artefacts inside the test VM.
///
/// Removes the VM-local target directories to free disk space without
/// destroying the VM (which would require re-downloading the Rust
/// toolchain and system packages).
pub async fn clean(output: OutputFormat) -> Result<(), RelishError> {
    if !lima_available() {
        return Err(RelishError::LimaNotFound);
    }

    let list = limactl(&["list", "--format", "{{.Name}}"]).await?;
    if !list.lines().any(|l| l.trim() == TEST_VM_NAME) {
        return no_build_vm(
            &format!("test VM ({TEST_VM_NAME}) does not exist — nothing to clean"),
            output,
        );
    }

    eprintln!("cleaning cargo build artefacts in test VM...");

    let cmd = "sudo du -sh /tmp/reliaburger-target-* 2>/dev/null && \
               sudo rm -rf /tmp/reliaburger-target-* && \
               echo 'cleaned.' || echo 'nothing to clean'";
    run_in_build_vm(cmd, "clean", "failed to clean artefacts", output).await
}

// ---------------------------------------------------------------------------
// Release signing tooling (Phase 14)
// ---------------------------------------------------------------------------

/// Generate an Ed25519 release signing keypair into `out`.
///
/// Writes `release.key` (PKCS#8 private key, mode 0600 — keep it outside
/// any repository) and `release.pub` (`ed25519:` + base64 public key).
pub fn keygen(out: &std::path::Path, output: OutputFormat) -> Result<(), RelishError> {
    use crate::upgrade::signing;

    std::fs::create_dir_all(out)?;
    let key_path = out.join("release.key");
    let pub_path = out.join("release.pub");
    if key_path.exists() {
        return Err(RelishError::FileExists {
            path: key_path.display().to_string(),
        });
    }
    if pub_path.exists() {
        return Err(RelishError::FileExists {
            path: pub_path.display().to_string(),
        });
    }

    let (pkcs8, public) = signing::generate_keypair()?;
    std::fs::write(&key_path, &pkcs8)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))?;
    }
    let encoded = signing::encode_public_key(&public);
    std::fs::write(&pub_path, &encoded)?;

    print_output(
        &ReleaseKeyReport {
            private_key: &key_path,
            public_key_file: &pub_path,
            public_key: &encoded,
        },
        output,
    )
}

/// What `relish dev keygen` wrote: where the private key is (never the key
/// itself) and the public key.
#[derive(Debug, Serialize)]
pub struct ReleaseKeyReport<'a> {
    pub private_key: &'a std::path::Path,
    pub public_key_file: &'a std::path::Path,
    pub public_key: &'a str,
}

impl std::fmt::Display for ReleaseKeyReport<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "keygen: private key {} (keep it safe, never commit it)",
            self.private_key.display()
        )?;
        writeln!(f, "keygen: public key  {}", self.public_key_file.display())?;
        writeln!(f, "public key: {}", self.public_key)
    }
}

/// The signature envelope `relish dev sign-binary` or `countersign-binary`
/// wrote.
#[derive(Debug, Serialize)]
pub struct SignatureReport<'a> {
    pub signature: &'a std::path::Path,
    /// The signed binary's SHA-256.
    pub sha256: &'a str,
    /// The operator's public key, after a countersignature.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_public_key: Option<&'a str>,
}

impl std::fmt::Display for SignatureReport<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.external_public_key {
            None => writeln!(f, "sign-binary: wrote {}", self.signature.display()),
            Some(public) => {
                writeln!(f, "countersign-binary: wrote {}", self.signature.display())?;
                writeln!(f, "external public key: {public}")
            }
        }
    }
}

/// Sign a binary with a release key (and optionally an external key),
/// writing a detached signature envelope next to it (or to `out`).
pub fn sign_binary(
    key: &std::path::Path,
    binary: &std::path::Path,
    external_key: Option<&std::path::Path>,
    out: Option<&std::path::Path>,
    output: OutputFormat,
) -> Result<(), RelishError> {
    use crate::upgrade::signing::{self, SignatureEnvelope};

    let bytes = std::fs::read(binary)?;
    let pkcs8 = std::fs::read(key)?;
    let embedded = signing::sign(&pkcs8, &bytes)?;
    let external = match external_key {
        Some(path) => Some(signing::sign(&std::fs::read(path)?, &bytes)?),
        None => None,
    };
    let envelope = SignatureEnvelope {
        schema: 1,
        sha256: signing::sha256_hex(&bytes),
        embedded,
        external,
    };

    let sig_path = out
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| sidecar_sig_path(binary));
    envelope.store(&sig_path)?;
    print_output(
        &SignatureReport {
            signature: &sig_path,
            sha256: &envelope.sha256,
            external_public_key: None,
        },
        output,
    )
}

/// Add the operator's external signature to a binary's existing envelope.
///
/// Reads the release envelope from `sig` (default `{binary}.sig`), signs the
/// binary with `external_key` and writes the envelope back (or to `out`).
/// The release signature is copied, never recomputed, so this needs no
/// release key. Returns the external public key, in the `ed25519:` form
/// `[upgrades] external_signing_key` takes.
pub fn countersign_binary(
    external_key: &std::path::Path,
    binary: &std::path::Path,
    sig: Option<&std::path::Path>,
    out: Option<&std::path::Path>,
    output: OutputFormat,
) -> Result<String, RelishError> {
    use crate::upgrade::signing::{self, SignatureEnvelope};

    let sig_path = sig
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| sidecar_sig_path(binary));
    let envelope = SignatureEnvelope::load(&sig_path)?;
    let bytes = std::fs::read(binary)?;
    let pkcs8 = std::fs::read(external_key)?;
    let countersigned = signing::countersign(&envelope, &pkcs8, &bytes)?;
    let public = signing::encode_public_key(&signing::public_key_from_pkcs8(&pkcs8)?);

    let out_path = out.map(std::path::Path::to_path_buf).unwrap_or(sig_path);
    countersigned.store(&out_path)?;
    print_output(
        &SignatureReport {
            signature: &out_path,
            sha256: &countersigned.sha256,
            external_public_key: Some(&public),
        },
        output,
    )?;
    Ok(public)
}

/// `{binary}.sig`. Appends rather than using `with_extension`, which would
/// eat the "0" from a name like bun-v0.2.0.
fn sidecar_sig_path(binary: &std::path::Path) -> std::path::PathBuf {
    let mut name = binary
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".sig");
    binary.with_file_name(name)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const PEERS: &[&str] = &["192.168.105.2", "192.168.105.3"];

    /// A release-signed binary in `dir` plus a separate operator key, as a
    /// release leaves it before the operator countersigns.
    fn released_binary(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        use crate::upgrade::signing::generate_keypair;
        let binary = dir.join("bun-v0.2.0");
        std::fs::write(&binary, b"the binary").unwrap();
        let (release, _) = generate_keypair().unwrap();
        std::fs::write(dir.join("release.key"), release).unwrap();
        sign_binary(
            &dir.join("release.key"),
            &binary,
            None,
            None,
            OutputFormat::Human,
        )
        .unwrap();
        let (operator, _) = generate_keypair().unwrap();
        std::fs::write(dir.join("operator.key"), operator).unwrap();
        (binary, dir.join("operator.key"))
    }

    #[test]
    fn countersign_binary_adds_the_external_signature_in_place() {
        use crate::upgrade::signing::{SignatureEnvelope, parse_public_key, public_key_from_pkcs8};
        let dir = tempfile::tempdir().unwrap();
        let (binary, operator) = released_binary(dir.path());
        let sig = dir.path().join("bun-v0.2.0.sig");
        let released = SignatureEnvelope::load(&sig).unwrap();
        assert!(released.external.is_none());

        let public =
            countersign_binary(&operator, &binary, None, None, OutputFormat::Human).unwrap();

        let countersigned = SignatureEnvelope::load(&sig).unwrap();
        assert_eq!(countersigned.embedded, released.embedded);
        assert!(countersigned.external.is_some());
        assert_eq!(
            parse_public_key(&public).unwrap(),
            public_key_from_pkcs8(&std::fs::read(&operator).unwrap()).unwrap()
        );
    }

    #[test]
    fn countersign_binary_can_write_elsewhere_and_leave_the_release_envelope() {
        use crate::upgrade::signing::SignatureEnvelope;
        let dir = tempfile::tempdir().unwrap();
        let (binary, operator) = released_binary(dir.path());
        let sig = dir.path().join("bun-v0.2.0.sig");
        let out = dir.path().join("countersigned.sig");

        countersign_binary(
            &operator,
            &binary,
            Some(&sig),
            Some(&out),
            OutputFormat::Human,
        )
        .unwrap();

        assert!(SignatureEnvelope::load(&sig).unwrap().external.is_none());
        assert!(SignatureEnvelope::load(&out).unwrap().external.is_some());
    }

    #[test]
    fn countersign_binary_refuses_an_envelope_for_another_binary() {
        let dir = tempfile::tempdir().unwrap();
        let (binary, operator) = released_binary(dir.path());
        std::fs::write(&binary, b"different bytes").unwrap();
        let err =
            countersign_binary(&operator, &binary, None, None, OutputFormat::Human).unwrap_err();
        assert!(err.to_string().contains("hash mismatch"), "{err}");
    }

    #[test]
    fn the_vm_build_runs_in_the_source_directory_it_is_given() {
        let streamed = vm_build_command("/Users/me/fix it", VmBuildOutput::Stream);
        assert!(
            streamed.starts_with("cd '/Users/me/fix it' && "),
            "{streamed}"
        );
        assert!(
            streamed.contains("CARGO_TARGET_DIR='/tmp/reliaburger-target-Users-me-fix it'"),
            "{streamed}"
        );
        assert!(streamed.ends_with("cargo build --bin bun --bin relish -j 2"));
        let captured = vm_build_command("/Users/me/fix", VmBuildOutput::Capture);
        assert!(
            captured.ends_with(
                "cargo build --locked --message-format=json --features ebpf --bin bun --bin relish -j 2"
            ),
            "{captured}"
        );
    }

    #[test]
    fn generate_lima_yaml_contains_essentials() {
        let yaml = generate_lima_yaml(4, "4GiB");
        assert!(yaml.contains("cpus: 4"));
        assert!(yaml.contains(r#"memory: "4GiB""#));
        assert!(yaml.contains("noble-server-cloudimg"));
        // user-v2 gives VM-to-VM networking with no socket_vmnet / sudo.
        assert!(yaml.contains("lima: user-v2"));
        assert!(yaml.contains("runc"));
        // Binaries are now built locally and copied in — not downloaded.
        assert!(!yaml.contains("github.com/reliaburger"));
        assert!(!yaml.contains("curl -fsSL -o /usr/local/bin"));
    }

    #[test]
    fn agent_launches_in_cluster_mode() {
        // The agent must start with --cluster or it ignores [cluster] config.
        let launch = agent_launch_cmd("runc");
        assert!(launch.contains("--cluster"));
        assert!(launch.contains("--config /etc/reliaburger/node.toml"));
    }

    #[test]
    fn agent_launch_ranks_bun_below_workloads_for_the_oom_killer() {
        // A dev node has no systemd unit, so the launch itself must lower
        // Bun's score as the shipped units' `OOMScoreAdjust=-900` does,
        // before Bun starts, so Bun and only Bun inherits it (#984).
        let launch = agent_launch_cmd("runc");
        let lowered = launch
            .find("echo -900 > '/proc/self/oom_score_adj'")
            .expect(&launch);
        assert!(
            lowered < launch.find("nohup bun").expect(&launch),
            "{launch}"
        );
    }

    /// A fake `limactl` that runs `limactl shell NODE sudo bash -c LAUNCH`
    /// as plain `bash -c LAUNCH` on this machine, with a fake `bun` first on
    /// its `PATH`. The fake `bun` records its PID and sleeps, standing in
    /// for an agent that runs until the VM stops.
    fn fake_lima(dir: &std::path::Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let write_script = |name: &str, body: String| {
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        write_script(
            "bun",
            format!(
                "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
                dir.join("bun.pid").display()
            ),
        );
        write_script(
            "limactl",
            format!(
                "#!/bin/sh\nPATH='{}':\"$PATH\"\nexport PATH\nshift 3\nexec \"$@\"\n",
                dir.display()
            ),
        )
    }

    /// Kill the fake `bun` a test started, once it has written its PID.
    fn kill_fake_bun(dir: &std::path::Path) {
        let pid_file = dir.join("bun.pid");
        for _ in 0..50 {
            if let Ok(pid) = std::fs::read_to_string(&pid_file) {
                let _ = std::process::Command::new("kill").arg(pid.trim()).status();
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    #[tokio::test]
    async fn starting_an_agent_returns_while_bun_keeps_running() {
        // `limactl shell` returns only when every copy of its output pipe is
        // closed. The launch used to background the whole `echo && bun`
        // list, so a subshell holding that pipe waited on Bun for ever and
        // `relish dev create` hung at "starting bun agents" (#2975).
        let dir = tempfile::tempdir().unwrap();
        let limactl = fake_lima(dir.path());
        let launch = agent_launch_script(
            "process",
            &dir.path().join("oom_score_adj"),
            &dir.path().join("bun.log"),
        );
        let started = std::time::Instant::now();
        let result = start_agent_with(
            limactl.to_str().unwrap(),
            "reliaburger-dev-1",
            &launch,
            std::time::Duration::from_secs(10),
        )
        .await;
        let elapsed = started.elapsed();
        kill_fake_bun(dir.path());
        result.unwrap();
        assert!(elapsed < std::time::Duration::from_secs(5), "{elapsed:?}");
        let oom = std::fs::read_to_string(dir.path().join("oom_score_adj")).unwrap();
        assert_eq!(oom.trim(), "-900");
    }

    #[tokio::test]
    async fn a_launch_that_hangs_fails_at_the_deadline() {
        // Whatever holds the pipe, `create` must fail with an error rather
        // than sit at "starting bun agents" for ever.
        let dir = tempfile::tempdir().unwrap();
        let limactl = fake_lima(dir.path());
        let started = std::time::Instant::now();
        let error = start_agent_with(
            limactl.to_str().unwrap(),
            "reliaburger-dev-1",
            "exec sleep 30",
            std::time::Duration::from_millis(500),
        )
        .await
        .unwrap_err();
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert!(error.to_string().contains("reliaburger-dev-1"), "{error}");
    }

    #[tokio::test]
    async fn a_failed_oom_score_write_fails_the_launch_instead_of_starting_bun() {
        // Bun must never run at the default OOM score (#984), and the error
        // must reach `create` now that the write no longer runs in the
        // background.
        let dir = tempfile::tempdir().unwrap();
        let limactl = fake_lima(dir.path());
        let launch = agent_launch_script(
            "process",
            &dir.path().join("missing").join("oom_score_adj"),
            &dir.path().join("bun.log"),
        );
        let result = start_agent_with(
            limactl.to_str().unwrap(),
            "reliaburger-dev-1",
            &launch,
            std::time::Duration::from_secs(10),
        )
        .await;
        assert!(result.is_err());
        assert!(!dir.path().join("bun.pid").exists());
    }

    #[test]
    fn agent_launch_honours_the_chosen_runtime() {
        assert!(agent_launch_cmd("runc").contains("--runtime runc"));
        assert!(agent_launch_cmd("process").contains("--runtime process"));
    }

    #[test]
    fn generate_node_config_first_node_has_empty_join() {
        let config = generate_node_config("dev", "reliaburger-1", "192.168.105.2", None, PEERS);
        assert!(config.contains("join = []"));
        assert!(config.contains("gossip_port = 9443"));
        assert!(config.contains(r#"name = "reliaburger-1""#));
        assert!(config.contains("[cluster]\nname = \"dev\""));
        // Advertises its own reachable IP so cluster subsystems don't bind loopback.
        assert!(config.contains(r#"advertise_address = "192.168.105.2""#));
    }

    #[test]
    fn generate_node_config_subsequent_node_joins_first() {
        let config = generate_node_config(
            "dev",
            "reliaburger-2",
            "192.168.105.3",
            Some("192.168.105.2"),
            PEERS,
        );
        assert!(config.contains(r#"join = ["192.168.105.2:9443"]"#));
        assert!(config.contains(r#"name = "reliaburger-2""#));
        assert!(config.contains(r#"advertise_address = "192.168.105.3""#));
    }

    #[test]
    fn generate_node_config_includes_master_key_path_for_all_nodes() {
        let first = generate_node_config("dev", "reliaburger-1", "192.168.105.2", None, PEERS);
        let joiner = generate_node_config(
            "dev",
            "reliaburger-2",
            "192.168.105.3",
            Some("192.168.105.2"),
            PEERS,
        );
        for config in [first, joiner] {
            assert!(config.contains("[security]"));
            assert!(config.contains(r#"master_key_path = "/etc/reliaburger/master.key""#));
        }
    }

    #[test]
    fn generate_node_config_requires_mtls_with_the_enrolled_identity() {
        let first = generate_node_config("dev", "reliaburger-1", "192.168.105.2", None, PEERS);
        let joiner = generate_node_config(
            "dev",
            "reliaburger-2",
            "192.168.105.3",
            Some("192.168.105.2"),
            PEERS,
        );
        for text in [first, joiner] {
            assert!(!text.contains("PLAINTEXT"), "{text}");
            let config = crate::config::node::NodeConfig::parse(&text).unwrap();
            assert!(config.security.require_mtls);
            assert!(!config.security.allow_insecure_cluster);
            assert_eq!(
                config.security.identity_dir.as_deref(),
                Some(std::path::Path::new(GUEST_IDENTITY_DIR))
            );
        }
    }

    #[test]
    fn generate_node_config_admits_every_dev_node_as_a_bootstrap_peer() {
        // A joiner reaches the first node's API to enrol before it's a
        // member, so the perimeter must already know every dev node.
        let text = generate_node_config("dev", "reliaburger-1", "192.168.105.2", None, PEERS);
        let config = crate::config::node::NodeConfig::parse(&text).unwrap();
        let expected: Vec<String> = PEERS.iter().map(|peer| peer.to_string()).collect();
        assert_eq!(config.security.bootstrap_peers, expected);
    }

    #[test]
    fn dev_security_comes_from_the_quickstart_bootstrap_and_is_reused_on_retry() {
        let root = tempfile::tempdir().unwrap();
        let directory = security_directory(root.path(), "dev");
        let first = prepare_security(&directory, "dev", "reliaburger-dev-1").unwrap();
        for file in ["master.key", "security-bootstrap.json", "admin.token"] {
            assert!(directory.join(file).is_file(), "{file} missing");
        }
        let token = std::fs::read(directory.join("admin.token")).unwrap();
        let second = prepare_security(&directory, "dev", "reliaburger-dev-1").unwrap();
        assert_eq!(first.root_fingerprint, second.root_fingerprint);
        assert_eq!(std::fs::read(directory.join("admin.token")).unwrap(), token);
    }

    #[test]
    fn a_dev_cluster_names_its_administrator_token_after_the_cluster() {
        let root = tempfile::tempdir().unwrap();
        let directory = security_directory(root.path(), "lab");
        prepare_security(&directory, "lab", "reliaburger-lab-1").unwrap();
        let bytes = std::fs::read(directory.join("security-bootstrap.json")).unwrap();
        let state: crate::sesame::types::SecurityState = serde_json::from_slice(&bytes).unwrap();
        let names: Vec<&str> = state
            .api_tokens
            .iter()
            .map(|token| token.name.as_str())
            .collect();
        assert_eq!(names, vec!["dev-lab-admin"]);
    }

    #[test]
    fn destroying_a_dev_cluster_forgets_its_security_material() {
        let root = tempfile::tempdir().unwrap();
        let directory = security_directory(root.path(), "dev");
        prepare_security(&directory, "dev", "reliaburger-dev-1").unwrap();
        remove_security(&directory);
        assert!(!directory.exists());
    }

    #[test]
    fn only_the_bootstrap_node_receives_the_identity_and_bootstrap_state() {
        let root = tempfile::tempdir().unwrap();
        let directory = security_directory(root.path(), "dev");
        prepare_security(&directory, "dev", "reliaburger-dev-1").unwrap();
        let first = node_security_files(&directory, 0);
        let joiner = node_security_files(&directory, 1);
        let destinations = |files: &[GuestFile]| {
            files
                .iter()
                .map(|f| f.destination.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(destinations(&joiner), vec!["/etc/reliaburger/master.key"]);
        let first_destinations = destinations(&first);
        assert!(first_destinations.contains(&"/etc/reliaburger/security-bootstrap.json".into()));
        assert_eq!(
            first_destinations.last().map(String::as_str),
            Some("/etc/reliaburger/identity/bundle.committed"),
            "the identity commit marker goes last"
        );
        assert!(first.iter().chain(&joiner).all(|file| file.mode == 0o600));
        assert!(first.iter().all(|file| file.source.is_file()));
    }

    #[test]
    fn guest_relish_reaches_the_local_api_over_mtls_with_the_admin_token() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("context.json");
        guest_context("dev", "rbrg_secret").save(&path).unwrap();
        let context = crate::relish::local_context::LocalContext::load(&path)
            .unwrap()
            .unwrap();
        assert_eq!(context.endpoint, "https://127.0.0.1:9117");
        assert_eq!(context.token, "rbrg_secret");
        assert_eq!(context.ca_cert, std::path::Path::new(GUEST_ROOT_CA));
    }

    #[test]
    fn joiners_enrol_through_the_first_node_with_a_token_bound_to_their_name() {
        let mint = join_token_command("reliaburger-dev-1", "reliaburger-dev-2");
        assert_eq!(
            mint,
            [
                "shell",
                "reliaburger-dev-1",
                "relish",
                "join-token",
                "create",
                "--node-id",
                "reliaburger-dev-2",
                "--ttl",
                "5m",
            ]
        );
        let join = join_command("reliaburger-dev-2", "sha256:abc", "192.168.105.2");
        assert_eq!(
            &join[..5],
            ["shell", "reliaburger-dev-2", "sudo", "sh", "-c"]
        );
        assert!(join[5].contains("relish join --token-file"));
        assert_eq!(
            &join[6..],
            [
                "sh",
                "reliaburger-dev-2",
                "sha256:abc",
                "https://192.168.105.2:9117"
            ]
        );
    }

    #[test]
    fn generate_node_config_includes_bootstrap_path_only_for_first_node() {
        let first = generate_node_config("dev", "reliaburger-1", "192.168.105.2", None, PEERS);
        assert!(
            first.contains(r#"bootstrap_path = "/etc/reliaburger/security-bootstrap.json""#),
            "bootstrap node must load the security bootstrap"
        );
    }

    #[test]
    fn generate_node_config_omits_bootstrap_path_for_joiners() {
        let joiner = generate_node_config(
            "dev",
            "reliaburger-2",
            "192.168.105.3",
            Some("192.168.105.2"),
            PEERS,
        );
        assert!(
            !joiner.contains("bootstrap_path"),
            "joiners get SecurityState from Raft, not a local bootstrap file"
        );
    }

    #[test]
    fn cluster_state_round_trip() {
        let cluster = DevCluster {
            name: "test".to_string(),
            nodes: vec![
                DevNode {
                    name: "reliaburger-1".to_string(),
                    ip: Some("192.168.105.2".to_string()),
                    cpus: 2,
                    memory: "2GiB".to_string(),
                },
                DevNode {
                    name: "reliaburger-2".to_string(),
                    ip: Some("192.168.105.3".to_string()),
                    cpus: 2,
                    memory: "2GiB".to_string(),
                },
            ],
            runtime: "process".to_string(),
        };

        let json = serde_json::to_string(&cluster).unwrap();
        let decoded: DevCluster = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.name, "test");
        assert_eq!(decoded.nodes.len(), 2);
        assert_eq!(decoded.nodes[0].ip.as_deref(), Some("192.168.105.2"));
        assert_eq!(decoded.runtime, "process");
    }

    #[test]
    fn test_vm_yaml_has_rust_provisioning() {
        let yaml = generate_test_vm_yaml();
        assert!(yaml.contains("rustup"));
        assert!(yaml.contains("runc"));
    }

    #[test]
    fn yaml_generation_for_different_sizes() {
        for (cpus, mem) in [(1, "1GiB"), (2, "2GiB"), (4, "8GiB")] {
            let yaml = generate_lima_yaml(cpus, mem);
            assert!(yaml.contains(&format!("cpus: {cpus}")));
            assert!(yaml.contains(mem));
        }
    }

    /// #1566: every `relish dev` report, as `-o json` prints it.
    #[test]
    fn dev_reports_as_json() {
        let cluster = DevCluster {
            name: "default".to_string(),
            nodes: vec![DevNode {
                name: "reliaburger-default-1".to_string(),
                ip: Some("192.168.105.2".to_string()),
                cpus: 2,
                memory: "2GiB".to_string(),
            }],
            runtime: "runc".to_string(),
        };
        insta::assert_snapshot!("create", json(&DevClusterReport::new(&cluster, true, None)));
        let mut status = DevClusterReport::new(&cluster, false, None);
        status.ready = None;
        status.nodes[0].vm_status = Some("Running".to_string());
        insta::assert_snapshot!("status", json(&status));
        insta::assert_snapshot!(
            "stop",
            json(&DevClusterReport::new(
                &cluster,
                false,
                Some(DevAction::Stopped)
            ))
        );
        insta::assert_snapshot!(
            "test",
            json(&TestRun {
                filter: Some("gossip"),
                passed: true,
            })
        );
        insta::assert_snapshot!(
            "disk",
            json(&BuildVmReport {
                vm: TEST_VM_NAME,
                exists: true,
                output: "=== Filesystem ===\n".to_string(),
            })
        );
        insta::assert_snapshot!(
            "keygen",
            json(&ReleaseKeyReport {
                private_key: std::path::Path::new("keys/release.key"),
                public_key_file: std::path::Path::new("keys/release.pub"),
                public_key: "ed25519:abc",
            })
        );
        insta::assert_snapshot!(
            "countersign",
            json(&SignatureReport {
                signature: std::path::Path::new("bun.sig"),
                sha256: "ab12",
                external_public_key: Some("ed25519:def"),
            })
        );
    }

    fn json<T: serde::Serialize + std::fmt::Display>(value: &T) -> String {
        crate::relish::output::format_output(value, crate::relish::OutputFormat::Json).unwrap()
    }
}
