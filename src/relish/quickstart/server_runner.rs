//! `relish setup --ssh`: a cluster on Linux machines you already have.
//!
//! The same steps as the managed laptop cluster, on real machines: nothing
//! changes anywhere until every machine has passed its checks, each node's
//! progress is checkpointed so a re-run resumes, and credentials stay on the
//! operator's machine. It's a flow of its own rather than a mode of
//! [`super::runner`], so this can't disturb the laptop path.

use std::collections::BTreeSet;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use super::{
    artifacts,
    download::Downloader,
    lima::GuestFile,
    progress::{Progress, Stage, Step},
    provision,
    report::{ServerFacts, SetupReport},
    runner::{
        JOIN_SCRIPT, NodeSources, check_release_source, checkpoint, demo_config, node_files,
        open_operation, probe_demo, save_context, saved_endpoint, wait_for_quorum,
    },
    security::Bootstrap,
    server::{Facts, PACKAGES, PREFLIGHT},
    ssh::{
        HostKey, HostKeyProblem, HostKeyRefused, RunAs, Ssh, SshTarget, Tunnel, host_key_problem,
    },
    state::{ClusterSpec, NodePhase, Operation},
};
use crate::relish::{
    CommandOutcome, RelishError,
    agent::{AgentError, BuildInfo, CommandName, Envelope, ErrorCode},
    client::BunClient,
    local_context::LocalContext,
    output::{self, OutputFormat},
};
use crate::upgrade::BinaryVersion;

/// One command on a machine, which for `apt-get` can take minutes.
const COMMAND_DEADLINE: Duration = Duration::from_secs(600);
const DOWNLOAD_STALL: Duration = Duration::from_secs(30);
/// Bun's API, and the ports setup tunnels to on the first machine.
const API_PORT: u16 = 9117;
const INGRESS_PORT: u16 = 80;
const REGISTRY_PORT: u16 = 5050;

/// Choices for creating or resuming a cluster on existing machines.
pub struct Options {
    /// Stable cluster name.
    pub name: String,
    /// The machines, the first of which bootstraps the cluster.
    pub targets: Vec<SshTarget>,
    /// Addresses peers should use, one per machine, overriding detection.
    pub advertise: Vec<Ipv4Addr>,
    /// First loopback port setup tunnels each machine's API through.
    pub api_port: u16,
    /// Loopback port setup tunnels the first machine's ingress through.
    pub ingress_port: u16,
    /// Directory of explicitly supplied Linux binaries.
    pub development_binaries: Option<PathBuf>,
    /// HTTPS directory of unchanged signed release candidate assets.
    pub release_mirror: Option<String>,
    /// What every node is sized for: `lite` for 1 GiB machines (#2561).
    pub profile: crate::config::node::NodeProfile,
    /// `--accept-new-host-keys`: record a machine's unknown SSH host key
    /// on first contact; a changed one is still refused (#2557, gap 1).
    pub accept_new_host_keys: bool,
    /// Lines for people, or the [`SetupReport`] as JSON or YAML with the
    /// progress on standard error.
    pub output: OutputFormat,
}

/// The shell that installs what a node needs from the distribution.
///
/// A new cloud machine may still be running cloud-init, which installs
/// packages of its own, and two `apt-get`s fight over its lock. So it waits
/// for cloud-init first, whatever cloud-init's verdict: exit 2 is "done,
/// with warnings", often from the provider's own config (#2557).
fn package_script() -> String {
    format!(
        "set -eu\nexport DEBIAN_FRONTEND=noninteractive\n\
         if command -v cloud-init >/dev/null 2>&1; then \
         cloud-init status --wait >/dev/null 2>&1 || true; fi\n\
         apt-get update -qq\napt-get install -y -qq {}\n",
        PACKAGES.join(" ")
    )
}

/// Bun's versioned path, which self-upgrade and rollback expect behind a
/// `bun` symlink.
fn versioned_bun(version: &BinaryVersion) -> String {
    format!("bun-{version}")
}

/// A node's files, as on a laptop VM but with Bun in its versioned path.
fn server_files(
    sources: &NodeSources<'_>,
    index: usize,
    config: PathBuf,
    version: &BinaryVersion,
) -> Vec<GuestFile> {
    let bun = format!("/usr/local/bin/{}", versioned_bun(version));
    node_files(sources, index, config)
        .into_iter()
        .map(|file| {
            if file.destination == "/usr/local/bin/bun" {
                GuestFile {
                    destination: bun.clone(),
                    ..file
                }
            } else {
                file
            }
        })
        .collect()
}

/// One machine's pre-flight: its destination, what it reported (with
/// whatever else was read alongside), and whether this operation already
/// changed it.
type MachineCheck<T> = (SshTarget, Result<(Facts, T)>, bool);

/// What every machine reported, or everything wrong with them. A changed
/// host key stays findable with [`host_key_problem`] whatever else is
/// wrong, so the answer gets its own error code; an unknown one does only
/// when unknown keys are every problem, since its hint, "run it again with
/// the flag", fixes nothing else (#2938).
fn judge<T>(reports: &[MachineCheck<T>], profile: crate::config::node::NodeProfile) -> Result<()> {
    let mut problems = Vec::new();
    let mut host_keys = Vec::new();
    for (target, checked, resuming) in reports {
        match checked {
            Ok((facts, _)) => problems.extend(
                facts
                    .problems(*resuming, profile)
                    .into_iter()
                    .map(|problem| format!("{target} {problem}")),
            ),
            Err(error) => {
                host_keys.push(host_key_problem(error));
                problems.push(format!("{error:#}"));
            }
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    let message = format!(
        "nothing was changed on any machine. Fix these and run the same command again:\n  {}",
        problems.join("\n  ")
    );
    let only_unknown_keys = host_keys.len() == problems.len()
        && host_keys
            .iter()
            .all(|problem| *problem == Some(HostKeyProblem::Unknown));
    let problem = if host_keys.contains(&Some(HostKeyProblem::Changed)) {
        Some(HostKeyProblem::Changed)
    } else if only_unknown_keys {
        Some(HostKeyProblem::Unknown)
    } else {
        None
    };
    Err(match problem {
        Some(problem) => HostKeyRefused { problem, message }.into(),
        None => anyhow::anyhow!(message),
    })
}

/// Say what's needed when `ssh` couldn't get in to `target`, which is
/// usually first contact.
fn connection_hint(target: &SshTarget, error: anyhow::Error) -> anyhow::Error {
    if let Some(problem) = host_key_problem(&error) {
        return error.context(super::ssh::host_key_hint(problem, target));
    }
    let text = format!("{error:#}");
    if text.contains("Permission denied") {
        return error.context("ssh couldn't log in without a password; load a key into your agent");
    }
    error
}

/// Everything shared by the per-node steps.
struct Setup<'a> {
    ssh: &'a Ssh,
    progress: &'a Progress,
    spec: ClusterSpec,
    bootstrap: &'a Bootstrap,
    directory: PathBuf,
    service: PathBuf,
    binaries: &'a [(String, PathBuf, PathBuf)],
    arches: Vec<String>,
    peers: Vec<Ipv4Addr>,
    operator: Option<Ipv4Addr>,
}

impl<'a> Setup<'a> {
    /// Gather what every node's steps share, once [`prepare`] has checked the
    /// machines and recorded their addresses.
    async fn new(
        ssh: &'a Ssh,
        progress: &'a Progress,
        operation: &Operation,
        bootstrap: &'a Bootstrap,
        facts: &[Facts],
        binaries: &'a [(String, PathBuf, PathBuf)],
    ) -> Result<Self> {
        let service = operation.directory.join("reliaburger.service");
        tokio::fs::write(&service, provision::SERVICE).await?;
        let operator = facts.first().context("no machines")?.operator;
        if operator.is_none() {
            progress.note("couldn't tell this machine's address; relish will need an SSH tunnel");
        }
        Ok(Self {
            ssh,
            progress,
            spec: operation.state.spec.clone(),
            bootstrap,
            directory: operation.directory.clone(),
            service,
            binaries,
            arches: facts.iter().map(|facts| facts.arch.clone()).collect(),
            peers: operation
                .state
                .nodes
                .iter()
                .filter_map(|n| n.address)
                .collect(),
            operator,
        })
    }
}

impl Setup<'_> {
    fn sources(&self, index: usize) -> Result<NodeSources<'_>> {
        let (_, bun, relish) = self
            .binaries
            .iter()
            .find(|(arch, _, _)| *arch == self.arches[index])
            .context("no binaries for this machine's architecture")?;
        Ok(NodeSources {
            bun,
            relish,
            service: &self.service,
            security: &self.bootstrap.directory,
        })
    }

    fn tunnel_endpoint(&self, index: usize) -> String {
        format!("https://127.0.0.1:{}", self.spec.api_port + index as u16)
    }
}

/// Install a node's files and start it, then wait until it's ready. `client`
/// reaches the first node, which peers enrol through; the first has no one to
/// enrol through and returns the tunnel the rest will use.
async fn configure(
    setup: &Setup<'_>,
    index: usize,
    client: Option<&BunClient>,
    operation: &tokio::sync::Mutex<&mut Operation>,
) -> Result<Tunnel> {
    let node = operation.lock().await.state.nodes[index].clone();
    let target = &setup.spec.ssh[index];
    let number = index + 1;
    let version = &setup.spec.version;
    let phase = |phase| node.phase as u8 >= phase as u8;
    if !phase(NodePhase::Created) {
        let step = setup.progress.step(
            Stage::Configure,
            format!("install packages on node {number}"),
        );
        step.record(setup.ssh.root_script(target, &package_script(), &[]).await)?;
        checkpoint(operation, index, NodePhase::Created).await?;
    }
    if !phase(NodePhase::Configured) {
        let step = setup
            .progress
            .step(Stage::Configure, format!("install files on node {number}"));
        let result = async {
            let config = provision::server_node_config(
                &setup.spec.name,
                &node.name,
                node.address.context("machine has no address")?,
                (index > 0).then_some(setup.peers[0]),
                &setup.peers,
                setup.operator,
                setup.spec.profile,
            )?;
            let config_path = setup.directory.join(format!("{}.toml", node.name));
            tokio::fs::write(&config_path, config).await?;
            let files = server_files(&setup.sources(index)?, index, config_path, version);
            setup.ssh.install_files(target, files).await?;
            let link = format!("ln -sfn '{}' /usr/local/bin/bun\n", versioned_bun(version));
            setup.ssh.root_script(target, &link, &[]).await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        step.record(result)?;
        checkpoint(operation, index, NodePhase::Configured).await?;
    }
    if !phase(NodePhase::Enrolled) {
        if let Some(client) = client {
            let step = setup
                .progress
                .step(Stage::Configure, format!("enrol node {number}"));
            step.record(enrol(setup, client, target, &node.name, &step).await)?;
        }
        checkpoint(operation, index, NodePhase::Enrolled).await?;
    }
    let step = setup
        .progress
        .step(Stage::Configure, format!("start node {number}"));
    let result = async {
        let start = "systemctl daemon-reload && systemctl enable --now reliaburger.service";
        setup.ssh.root_script(target, start, &[]).await?;
        checkpoint(operation, index, NodePhase::Started).await?;
        let local_port = setup.spec.api_port + index as u16;
        let tunnel = setup.ssh.tunnel(target, local_port, API_PORT).await?;
        let node_client = setup.bootstrap.client(&setup.tunnel_endpoint(index))?;
        crate::relish::readiness::wait_for_node(&node_client, Duration::from_secs(60)).await?;
        let running: BinaryVersion = node_client.node_version().await?.parse()?;
        if running != *version {
            bail!("{target} is running {running}, expected {version}");
        }
        Ok(tunnel)
    }
    .await;
    step.record(result)
}

/// Enrol a peer through the first node, unless it already has an identity.
async fn enrol(
    setup: &Setup<'_>,
    client: &BunClient,
    target: &SshTarget,
    name: &str,
    step: &Step,
) -> Result<()> {
    let committed = "test -f /etc/reliaburger/identity/bundle.committed";
    if setup.ssh.root_script(target, committed, &[]).await.is_ok() {
        step.note("already enrolled");
        return Ok(());
    }
    let token = client.join_token_create(name, 300).await?;
    let token_path = setup.directory.join(format!("{name}.join-token"));
    let result = async {
        let path = token_path.clone();
        tokio::task::spawn_blocking(move || {
            crate::sesame::identity::atomic_write_mode(&path, token.as_bytes(), Some(0o600))
        })
        .await??;
        let input = tokio::fs::File::open(&token_path).await?.into_std().await;
        let url = format!("https://{}:{API_PORT}", setup.peers[0]);
        let args = [
            name,
            setup.bootstrap.root_fingerprint.as_str(),
            url.as_str(),
        ];
        setup
            .ssh
            .root_script_with_input(target, JOIN_SCRIPT, &args, input)
            .await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let _ = tokio::fs::remove_file(&token_path).await;
    result
}

/// What [`prepare`] found: each machine's facts and host key, in `--ssh`
/// order, and the binaries for each architecture among them.
struct Prepared {
    facts: Vec<Facts>,
    host_keys: Vec<HostKey>,
    binaries: Vec<(String, PathBuf, PathBuf)>,
}

/// Run pre-flight on `target`, and read its host key before and after that
/// first contact, which records it with `--accept-new-host-keys`.
async fn check_machine(ssh: &Ssh, target: &SshTarget) -> Result<(Facts, HostKey)> {
    let (report, host_key) = ssh
        .first_contact(target, PREFLIGHT, &[], RunAs::User)
        .await
        .map_err(|error| connection_hint(target, error))?;
    Ok((Facts::parse(&report), host_key))
}

/// Check every machine, then fetch binaries for each architecture among them.
async fn prepare(
    root: &Path,
    ssh: &Ssh,
    operation: &mut Operation,
    advertise: &[Ipv4Addr],
    development: Option<&Path>,
    downloader: &Downloader,
    progress: &Progress,
) -> Result<Prepared> {
    let spec = operation.state.spec.clone();
    let step = progress.step(Stage::Host, "check machines");
    let checks =
        futures_util::future::join_all(spec.ssh.iter().map(|target| check_machine(ssh, target)))
            .await;
    let reports: Vec<_> = spec
        .ssh
        .iter()
        .zip(checks)
        .zip(&operation.state.nodes)
        .map(|((target, facts), node)| (target.clone(), facts, node.phase != NodePhase::Planned))
        .collect();
    step.record(judge(&reports, spec.profile))?;
    let (facts, host_keys): (Vec<Facts>, Vec<HostKey>) = reports
        .into_iter()
        .map(|(_, checked, _)| checked)
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .unzip();
    for (target, key) in spec.ssh.iter().zip(&host_keys) {
        if key.newly_accepted {
            progress.note(format!(
                "{target}: accepted its new SSH host key {}",
                key.fingerprints.join(", ")
            ));
        }
    }
    for (index, facts) in facts.iter().enumerate() {
        let address = match advertise.get(index) {
            Some(address) => *address,
            None => facts.cluster_address(&spec.ssh[index])?,
        };
        operation.state.nodes[index].address = Some(address);
    }
    operation.save_async().await?;
    let peers: Vec<_> = operation
        .state
        .nodes
        .iter()
        .filter_map(|n| n.address)
        .collect();
    for (target, facts) in spec.ssh.iter().zip(&facts) {
        for warning in facts.warnings(&peers) {
            progress.note(format!("{target}: {warning}"));
        }
    }
    if spec.nodes.is_multiple_of(2) {
        progress.note(
            "an even number of machines tolerates no more failures than one fewer; an odd number is better",
        );
    }
    let cache = root.join("cache");
    tokio::fs::create_dir_all(&cache).await?;
    let arches: BTreeSet<&String> = facts.iter().map(|facts| &facts.arch).collect();
    let mut binaries = Vec::new();
    for arch in arches {
        let step = progress.step(Stage::Download, format!("binaries for {arch}"));
        let fetched = match development {
            Some(directory) => Ok((
                tokio::fs::canonicalize(directory.join("bun")).await?,
                tokio::fs::canonicalize(directory.join("relish")).await?,
            )),
            None => {
                async {
                    let version = &spec.version;
                    let bun =
                        artifacts::binary(&cache, version, "bun", arch, downloader, &step).await?;
                    let relish =
                        artifacts::binary(&cache, version, "relish", arch, downloader, &step)
                            .await?;
                    Ok::<_, anyhow::Error>((bun, relish))
                }
                .await
            }
        };
        let (bun, relish) = step.record(fetched)?;
        binaries.push((arch.clone(), bun, relish));
    }
    Ok(Prepared {
        facts,
        host_keys,
        binaries,
    })
}

/// Configure every machine, then prove the cluster runs a container.
///
/// Returns the warnings for the report: what to tell the operator when this
/// machine can't reach the API directly, which the rest of `relish` needs
/// once setup's tunnels close, and Pickle still copying the demo's image
/// when setup stopped waiting for it.
async fn build(
    root: &Path,
    ssh: &Ssh,
    operation: &mut Operation,
    bootstrap: &Bootstrap,
    facts: &[Facts],
    binaries: &[(String, PathBuf, PathBuf)],
    progress: &Progress,
) -> Result<Vec<String>> {
    let setup = Setup::new(ssh, progress, operation, bootstrap, facts, binaries).await?;
    let spec = setup.spec.clone();
    let names: Vec<_> = operation
        .state
        .nodes
        .iter()
        .map(|n| n.name.clone())
        .collect();
    let first = spec.ssh.first().context("no machines")?;
    let client = bootstrap.client(&setup.tunnel_endpoint(0))?;
    let mut warnings = Vec::new();
    {
        // Peers enrol through the first node, so it must be ready first.
        let checkpoints = tokio::sync::Mutex::new(&mut *operation);
        let _first_tunnel = configure(&setup, 0, None, &checkpoints).await?;
        let results = futures_util::future::join_all(
            (1..spec.nodes).map(|index| configure(&setup, index, Some(&client), &checkpoints)),
        )
        .await;
        let _tunnels = results.into_iter().collect::<Result<Vec<_>>>()?;
        let quorum = progress.step(Stage::Verify, "form council quorum");
        quorum.record(wait_for_quorum(&client, &names).await)?;
        let demo_step = progress.step(Stage::Verify, "run hello through ingress");
        let result = async {
            let demo = demo_config(INGRESS_PORT, &first.host);
            tokio::fs::write(setup.directory.join("hello.toml"), &demo).await?;
            client.apply(&crate::config::Config::parse(&demo)?).await?;
            let _ingress = ssh.tunnel(first, spec.ingress_port, INGRESS_PORT).await?;
            probe_demo(spec.ingress_port, &first.host).await
        }
        .await;
        demo_step.record(result)?;
        let pickle_step = progress.step(Stage::Verify, "Pickle copies the demo's image");
        let copied = wait_for_pickle(&client, spec.nodes, PICKLE_DEADLINE).await;
        pickle_step.record(Ok::<_, anyhow::Error>(()))?;
        warnings.extend(copied);
    }
    let context = machines_context(
        &operation.state.id,
        &spec.ssh,
        tokio::fs::read_to_string(bootstrap.directory.join("admin.token")).await?,
        bootstrap.directory.join("identity/root-ca.crt"),
    )?;
    let endpoint = context.endpoint.clone();
    save_context(context, root.join("context.json")).await?;
    let direct = bootstrap.client(&endpoint)?;
    let reachable = tokio::time::timeout(Duration::from_secs(5), direct.node_version()).await;
    if !matches!(reachable, Ok(Ok(_))) {
        // First: until it's dealt with, nothing else in the report works.
        warnings.insert(
            0,
            format!(
                "the cluster is up, but relish on this machine can't reach its API at \
                 {endpoint}, and every relish command needs it.\n{}",
                unreachable_api_advice(first, spec.api_port, &bootstrap.directory, setup.operator)
            ),
        );
    }
    Ok(warnings)
}

/// How long setup waits for Pickle to hold every layer of the demo's image
/// on as many nodes as it should. The 0.3.6 session saw it settle within
/// two minutes (#2557, gap 6).
const PICKLE_DEADLINE: Duration = Duration::from_secs(180);

/// Wait until every node's Pickle is ready, reachable and holds each layer
/// it knows as often as it should, so `relish wtf` straight after setup
/// doesn't report a registry that is only still copying (#2557, gap 6).
///
/// One node has nothing to copy to. A cluster that's still copying at
/// `deadline` isn't broken, so that's a warning for the report, not a
/// failed setup.
async fn wait_for_pickle(client: &BunClient, nodes: usize, deadline: Duration) -> Option<String> {
    if nodes < 2 {
        return None;
    }
    let settled = tokio::time::timeout(deadline, async {
        loop {
            if let Ok(Ok(report)) =
                tokio::time::timeout(Duration::from_secs(10), client.cluster_capabilities()).await
                && pickle_settled(&report)
            {
                return;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    })
    .await;
    settled.err().map(|_| {
        format!(
            "Pickle was still copying the demo's image between nodes after {} s, so `relish wtf` \
             may say \"Pickle is degraded\" until it finishes, usually within minutes",
            deadline.as_secs()
        )
    })
}

/// Whether every node's Pickle is ready, reachable, and missing no copy it
/// could make. A node whose registry is off has nothing to copy.
fn pickle_settled(report: &crate::bun::capabilities::ClusterCapabilityReport) -> bool {
    use crate::bun::capabilities::CollectedNodeCapability;
    !report.nodes.is_empty()
        && report.nodes.iter().all(|node| match node {
            CollectedNodeCapability::Evidence { report, .. } if !report.registry => true,
            CollectedNodeCapability::Evidence { report, .. } => {
                report.placement.as_ref().is_some_and(|placement| {
                    let registry = &placement.registry;
                    registry.ready
                        && registry.peer_reachable
                        && (!registry.redundancy_possible || registry.under_replicated_layers == 0)
                })
            }
            CollectedNodeCapability::Unknown { .. } => false,
        })
}

/// The relish context for the cluster on `machines`: the first machine's
/// API, then every other machine's, which relish tries in order when the
/// first doesn't answer (#2241).
fn machines_context(
    owner: &str,
    machines: &[SshTarget],
    token: String,
    ca_cert: PathBuf,
) -> Result<LocalContext> {
    let (first, others) = machines.split_first().context("no machines")?;
    let api = |machine: &SshTarget| format!("https://{}:{API_PORT}", machine.host);
    Ok(LocalContext {
        schema: 1,
        owner: owner.to_string(),
        endpoint: api(first),
        other_endpoints: others.iter().map(api).collect(),
        last_answered: None,
        token,
        ca_cert,
        service_endpoints: crate::bun::capabilities::ServiceEndpoints {
            registry: Some(format!("https://{}:{REGISTRY_PORT}", first.host)),
            ingress_http: Some(format!("http://{}", first.host)),
            ingress_https: None,
        },
    })
}

/// How an operator gets `relish` through to the API on `first`, once setup's
/// own tunnels have closed.
///
/// `operator` is the address `first` saw setup connect from, which Bun's
/// perimeter already admits; without it only a tunnel or a config change
/// helps. `security` holds the cluster CA and admin token a tunnelled
/// `relish` needs, because an explicit endpoint doesn't use the saved
/// context's credentials. `local_port` is the port setup tunnelled the
/// first machine's API through, so it's free here.
pub(crate) fn unreachable_api_advice(
    first: &SshTarget,
    local_port: u16,
    security: &Path,
    operator: Option<Ipv4Addr>,
) -> String {
    let host = &first.host;
    let cause = match operator {
        Some(operator) => format!(
            "Bun on {host} already admits {operator}, the address setup saw this machine \
             connect from, so a firewall is dropping TCP port {API_PORT}. Open that port on \
             {host} to {operator} (with UFW: `sudo ufw allow proto tcp from {operator} to any \
             port {API_PORT}`) and in any cloud firewall in front of it. If this machine's \
             address has changed since setup, tunnel instead."
        ),
        None => format!(
            "Setup couldn't tell this machine's address, so Bun on {host} doesn't admit it. \
             Add the address to `operator_cidrs` in /etc/reliaburger/node.toml on {host}, run \
             `sudo systemctl restart reliaburger.service`, and open TCP port {API_PORT} to it."
        ),
    };
    let port = if first.port == 22 {
        String::new()
    } else {
        format!(" -p {}", first.port)
    };
    let destination = match &first.user {
        Some(user) => format!("{user}@{host}"),
        None => host.clone(),
    };
    let security = security.display();
    format!(
        "{cause}\nOr tunnel through SSH, which needs no firewall change:\n  \
         ssh -f -N -L {local_port}:127.0.0.1:{API_PORT}{port} {destination}\n  \
         export RELIABURGER_ENDPOINT=https://127.0.0.1:{local_port}\n  \
         export RELIABURGER_CA_CERT='{security}/identity/root-ca.crt'\n  \
         export RELIABURGER_TOKEN=\"$(cat '{security}/admin.token')\"\n\
         (docs/linux-servers.md, section 5.3)"
    )
}

/// What to tell someone whose `relish` couldn't reach the active cluster,
/// when `relish setup --ssh` built it; `None` for any other cluster.
pub fn unreachable_hint() -> Option<String> {
    let root = crate::relish::local_context::root_directory().ok()?;
    unreachable_hint_in(&root)
}

fn unreachable_hint_in(root: &Path) -> Option<String> {
    let context = LocalContext::load(&root.join("context.json")).ok()??;
    let (directory, state) = super::state::find_owned(root, &context.owner)?;
    let first = state.spec.ssh.first()?;
    let config = directory.join(format!("{}.toml", state.nodes.first()?.name));
    Some(format!(
        "relish can't reach the API of cluster {} at {}, a machine `relish setup --ssh` set up.\n{}",
        state.spec.name,
        context.endpoint,
        unreachable_api_advice(
            first,
            state.spec.api_port,
            &directory.join("security"),
            saved_operator(&config),
        )
    ))
}

/// The operator address setup admitted in the first node's config, if any.
fn saved_operator(config: &Path) -> Option<Ipv4Addr> {
    let text = std::fs::read_to_string(config).ok()?;
    let config: crate::config::node::NodeConfig = toml::from_str(&text).ok()?;
    let cidr = config.security.operator_cidrs.first()?;
    cidr.strip_suffix("/32")?.parse().ok()
}

/// What [`provision_cluster`] tells the report.
struct Provisioned {
    /// Anything to deal with first.
    warnings: Vec<String>,
    /// Each machine's SSH host key, in `--ssh` order.
    host_keys: Vec<HostKey>,
}

/// Check every machine, then configure them and prove the cluster works:
/// everything `relish setup --ssh` does to machines, through `ssh`.
async fn provision_cluster(
    root: &Path,
    ssh: &Ssh,
    operation: &mut Operation,
    bootstrap: &Bootstrap,
    options: &Options,
    downloader: &Downloader,
    progress: &Progress,
) -> Result<Provisioned> {
    let Prepared {
        facts,
        host_keys,
        binaries,
    } = prepare(
        root,
        ssh,
        operation,
        &options.advertise,
        options.development_binaries.as_deref(),
        downloader,
        progress,
    )
    .await?;
    let mut warnings = build(root, ssh, operation, bootstrap, &facts, &binaries, progress).await?;
    warnings.extend(Facts::no_builder_warning(&facts));
    Ok(Provisioned {
        warnings,
        host_keys,
    })
}

/// `relish setup --ssh` as the command line gives it, before parsing.
pub struct Request {
    /// The machines, comma separated, as `--ssh` names them.
    pub machines: String,
    /// `--advertise` lists, each comma separated.
    pub advertise: Vec<String>,
    /// Stable cluster name.
    pub name: String,
    /// First loopback port setup tunnels each machine's API through.
    pub api_port: u16,
    /// Loopback port setup tunnels the first machine's ingress through.
    pub ingress_port: u16,
    /// Directory of explicitly supplied Linux binaries.
    pub development_binaries: Option<PathBuf>,
    /// HTTPS directory of unchanged signed release candidate assets.
    pub release_mirror: Option<String>,
    /// What every node is sized for.
    pub profile: crate::config::node::NodeProfile,
    /// `--accept-new-host-keys`.
    pub accept_new_host_keys: bool,
    /// Lines for people, or the agent envelope.
    pub output: OutputFormat,
}

/// Why setup stopped, with the envelope's code.
struct Stopped {
    code: ErrorCode,
    error: anyhow::Error,
}

impl Stopped {
    fn usage(error: anyhow::Error) -> Self {
        Self {
            code: ErrorCode::Usage,
            error,
        }
    }
}

/// The options `request` describes, or why they're wrong.
fn options_from(request: Request) -> Result<Options> {
    let targets = super::ssh::parse_targets(&request.machines)?;
    let advertise = request
        .advertise
        .iter()
        .flat_map(|list| list.split(','))
        .map(str::parse)
        .collect::<Result<Vec<Ipv4Addr>, _>>()?;
    if request.release_mirror.is_some() && request.development_binaries.is_some() {
        bail!("a release mirror cannot be combined with development binaries");
    }
    if !advertise.is_empty() && advertise.len() != targets.len() {
        bail!("--advertise needs one address for each machine, in the same order");
    }
    Ok(Options {
        name: request.name,
        targets,
        advertise,
        api_port: request.api_port,
        ingress_port: request.ingress_port,
        development_binaries: request.development_binaries,
        release_mirror: request.release_mirror,
        profile: request.profile,
        accept_new_host_keys: request.accept_new_host_keys,
        output: request.output,
    })
}

/// Run `relish setup --ssh` as `relish` does: the report's lines, or with
/// `-o json` or `yaml` the `relish.agent` envelope on stdout, for a failure
/// too, with the envelope's exit code (#2557, gap 3). Progress goes to
/// stderr then.
pub async fn run_command(request: Request) -> Result<CommandOutcome, RelishError> {
    let output = request.output;
    let result = match options_from(request) {
        Ok(options) => run(options).await,
        Err(error) => Err(Stopped::usage(error)),
    };
    if output == OutputFormat::Human {
        let report =
            result.map_err(|stopped| RelishError::InitFailed(format!("{:#}", stopped.error)))?;
        output::print_output(&report, output)?;
        return Ok(CommandOutcome::Clean);
    }
    let (envelope, code) = match result {
        Ok(report) => (
            serde_json::to_value(report.into_envelope()).map_err(RelishError::SerialiseJson)?,
            0,
        ),
        Err(stopped) => {
            let mut error = AgentError::new(stopped.code, format!("{:#}", stopped.error));
            match stopped.code {
                ErrorCode::SetupStopped => {
                    error = error.with_hint(
                        "fix what the message names, then run the same command again: it resumes",
                    );
                }
                ErrorCode::HostKeyUnknown => {
                    error = error.with_hint(HOST_KEY_UNKNOWN_HINT);
                }
                ErrorCode::HostKeyChanged => {
                    error = error.with_hint(HOST_KEY_CHANGED_HINT);
                }
                _ => {}
            }
            let envelope =
                Envelope::<()>::failed(CommandName::SetupSsh, BuildInfo::current(), error);
            let code = envelope.exit_status().code();
            (
                serde_json::to_value(envelope).map_err(RelishError::SerialiseJson)?,
                code,
            )
        }
    };
    super::server_removal::print_envelope(&envelope, output)?;
    Ok(CommandOutcome::Exited(code))
}

/// The envelope's hint when setup or its removal met a machine whose host
/// key this computer has never seen.
pub(super) const HOST_KEY_UNKNOWN_HINT: &str = "ask your human to compare each machine's SSH host key fingerprint with its console or the \
     provider's panel; with their yes, run the same command with --accept-new-host-keys";

/// The envelope's hint when a machine's host key changed.
pub(super) const HOST_KEY_CHANGED_HINT: &str = "a recorded host key changed, and no flag accepts that: tell your human, who checks the \
     machine before anyone removes the old key";

/// The envelope's code for a refused host key.
pub(super) fn host_key_code(problem: HostKeyProblem) -> ErrorCode {
    match problem {
        HostKeyProblem::Unknown => ErrorCode::HostKeyUnknown,
        HostKeyProblem::Changed => ErrorCode::HostKeyChanged,
    }
}

/// Build or resume a cluster on the machines in `options`, and say what it
/// built.
async fn run(options: Options) -> Result<SetupReport, Stopped> {
    let version = env!("CARGO_PKG_VERSION")
        .parse::<BinaryVersion>()
        .map_err(|error| Stopped::usage(error.into()))?;
    check_release_source(
        &version,
        options.development_binaries.is_some(),
        options.release_mirror.is_some(),
    )
    .map_err(Stopped::usage)?;
    let stopped = |error: anyhow::Error| Stopped {
        code: ErrorCode::SetupStopped,
        error,
    };
    let mut downloader = Downloader::new(DOWNLOAD_STALL).map_err(stopped)?;
    if let Some(mirror) = &options.release_mirror {
        downloader = downloader
            .with_release_mirror(&version, mirror)
            .map_err(Stopped::usage)?;
    }
    let root =
        crate::relish::local_context::root_directory().map_err(|error| stopped(error.into()))?;
    let spec = ClusterSpec {
        name: options.name.clone(),
        nodes: options.targets.len(),
        version,
        api_port: options.api_port,
        ingress_port: options.ingress_port,
        registry_port: 15050,
        ssh: options.targets.clone(),
        profile: options.profile,
    };
    let (mut operation, bootstrap, _setup_lock) =
        open_operation(&root, spec).await.map_err(stopped)?;
    let ssh = Ssh::new(COMMAND_DEADLINE).accepting_new_host_keys(options.accept_new_host_keys);
    let progress = Progress::for_output(options.output);
    let result = provision_cluster(
        &root,
        &ssh,
        &mut operation,
        &bootstrap,
        &options,
        &downloader,
        &progress,
    )
    .await;
    let timings = progress.finish().await;
    output::progress(options.output, timings.summary());
    let provisioned = result.map_err(|error| {
        let code = host_key_problem(&error).map_or(ErrorCode::SetupStopped, host_key_code);
        Stopped {
            code,
            error: error.context(format!(
                "setup stopped; checkpoints are in {}. Run the same setup command to resume",
                operation.directory.display()
            )),
        }
    })?;
    let context = root.join("context.json");
    let relish = crate::relish::install::invocation();
    // BLOCKING-OK: relish CLI: a one-shot read of the context setup just saved
    let warning = crate::relish::overrides::warning_after_saving(
        &context,
        &crate::relish::overrides::Environment::from_process(),
    );
    if let Some(warning) = &warning {
        eprintln!("warning: {warning}");
    }
    Ok(SetupReport::servers(ServerFacts {
        operation: &operation,
        timings: &timings,
        api: saved_endpoint(&context).await,
        context,
        back_up: bootstrap.directory.clone(),
        warnings: provisioned.warnings,
        host_keys: provisioned.host_keys,
        relish: &relish,
        root_backup: bootstrap.root_backup.clone(),
    })
    .with_override_warning(warning, options.output))
}

#[cfg(test)]
mod tests {
    use super::super::ssh::test_support::{HOST_KEY_CHECKS, HOST_KEYS, OTHER_TYPE, REINSTALLED};
    use super::*;

    fn version() -> BinaryVersion {
        "0.2.6".parse().unwrap()
    }

    fn sources(directory: &Path) -> Vec<GuestFile> {
        let bun = directory.join("bun");
        let sources = NodeSources {
            bun: &bun,
            relish: &bun,
            service: &bun,
            security: directory,
        };
        server_files(&sources, 0, directory.join("node.toml"), &version())
    }

    #[test]
    fn the_context_setup_writes_lists_every_machines_api_first_one_first() {
        let machines: Vec<SshTarget> = ["root@203.0.113.1", "203.0.113.2", "u@203.0.113.3:2222"]
            .iter()
            .map(|text| text.parse().unwrap())
            .collect();

        let context = machines_context(
            "ssh-lab",
            &machines,
            "rbrg_admin".into(),
            PathBuf::from("/ca.crt"),
        )
        .unwrap();

        assert_eq!(context.endpoint, "https://203.0.113.1:9117");
        assert_eq!(
            context.other_endpoints,
            vec!["https://203.0.113.2:9117", "https://203.0.113.3:9117"]
        );
        assert_eq!(context.last_answered, None);
        assert_eq!(
            context.service_endpoints.registry.as_deref(),
            Some("https://203.0.113.1:5050")
        );
    }

    #[test]
    fn bun_installs_under_its_version_for_self_upgrade() {
        let directory = tempfile::tempdir().unwrap();
        let files = sources(directory.path());
        let destinations: Vec<_> = files.iter().map(|file| file.destination.as_str()).collect();
        assert!(
            destinations
                .contains(&format!("/usr/local/bin/{}", versioned_bun(&version())).as_str())
        );
        assert!(!destinations.contains(&"/usr/local/bin/bun"));
        assert!(destinations.contains(&"/usr/local/bin/relish"));
    }

    #[test]
    fn packages_come_from_the_runbook_without_prompting() {
        let script = package_script();
        assert!(script.contains("DEBIAN_FRONTEND=noninteractive"));
        assert!(script.contains("apt-get install -y"));
        assert!(script.contains("runc") && script.contains("nftables"));
    }

    #[test]
    fn every_problem_on_every_machine_is_reported_at_once() {
        let target = |text: &str| -> SshTarget { text.parse().unwrap() };
        let error = judge(
            &[
                (target("u@a"), Ok((Facts::parse("sudo=yes"), ())), false),
                (
                    target("u@b"),
                    Err(anyhow::anyhow!("u@b: no route to host")),
                    false,
                ),
            ],
            crate::config::node::NodeProfile::Standard,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("nothing was changed"), "{error}");
        assert!(error.contains("u@a runs"), "{error}");
        assert!(error.contains("u@a doesn't run systemd"), "{error}");
        assert!(error.contains("u@b: no route to host"), "{error}");
    }

    /// `host_key_unknown`'s hint says "run it again with the flag", which
    /// can't fix low memory on another machine. Only when host keys are the
    /// whole problem is that the answer; a changed key, which needs a
    /// person whatever else is wrong, still outranks everything. Every
    /// problem is listed either way (#2938).
    #[test]
    fn an_unknown_host_key_is_the_answer_only_when_it_is_the_only_problem() {
        let target = |text: &str| -> SshTarget { text.parse().unwrap() };
        let refused = |host: &str, problem| -> Result<(Facts, ())> {
            Err(HostKeyRefused {
                problem,
                message: format!("u@{host}: Host key verification failed."),
            }
            .into())
        };
        let healthy = "os=ubuntu\nkernel=6.8.0-45-generic\narch=aarch64\ncpus=4\n\
                       memory_kib=8000000\ndisk_kib=40000000\ncgroup2=yes\nsystemd=yes\n\
                       sudo=yes\naddresses=10.0.0.1\n";
        let judged = |b: Result<(Facts, ())>, c: Result<(Facts, ())>| {
            judge(
                &[
                    (target("u@a"), Ok((Facts::parse(healthy), ())), false),
                    (target("u@b"), b, false),
                    (target("u@c"), c, false),
                ],
                crate::config::node::NodeProfile::Standard,
            )
            .unwrap_err()
        };
        let low_memory = || Ok((Facts::parse(&healthy.replace("8000000", "100000")), ()));

        let error = judged(refused("b", HostKeyProblem::Unknown), low_memory());
        let message = format!("{error:#}");
        assert_eq!(host_key_problem(&error), None, "{message}");
        assert!(
            message.contains("u@b: Host key verification failed"),
            "{message}"
        );
        assert!(message.contains("u@c has"), "{message}");

        let error = judged(
            refused("b", HostKeyProblem::Unknown),
            refused("c", HostKeyProblem::Unknown),
        );
        assert_eq!(host_key_problem(&error), Some(HostKeyProblem::Unknown));

        let error = judged(refused("b", HostKeyProblem::Changed), low_memory());
        assert_eq!(host_key_problem(&error), Some(HostKeyProblem::Changed));
        let error = judged(
            refused("b", HostKeyProblem::Changed),
            refused("c", HostKeyProblem::Unknown),
        );
        assert_eq!(host_key_problem(&error), Some(HostKeyProblem::Changed));
    }

    #[test]
    fn a_host_key_or_login_failure_says_what_to_do() {
        let target: SshTarget = "u@a".parse().unwrap();
        let hint = |error: anyhow::Error| format!("{:#}", connection_hint(&target, error));
        let unknown = hint(
            HostKeyRefused {
                problem: HostKeyProblem::Unknown,
                message: "u@a: Host key verification failed.".to_string(),
            }
            .into(),
        );
        assert!(unknown.contains("--accept-new-host-keys"), "{unknown}");
        assert!(!unknown.contains("by hand"), "{unknown}");
        let text = |text: &str| hint(anyhow::anyhow!(text.to_owned()));
        assert!(text("Permission denied (publickey).").contains("load a key"));
        assert_eq!(text("no route to host"), "no route to host");
    }

    /// A node's capability report with Pickle in the state `registry`.
    async fn node_with(
        name: &str,
        registry: crate::pickle::capability::RegistryCapabilityEvidence,
    ) -> crate::bun::capabilities::CollectedNodeCapability {
        let tracker = crate::bun::readiness::ReadinessTracker::new();
        tracker.set_registry(registry).await;
        crate::bun::capabilities::CollectedNodeCapability::Evidence {
            node_id: name.to_string(),
            address: format!("{name}:9117"),
            report: Box::new(crate::bun::capabilities::ClusterCapabilities {
                registry: true,
                placement: Some(tracker.capability_snapshot().await),
                ..Default::default()
            }),
            unread: Vec::new(),
        }
    }

    fn report(
        nodes: Vec<crate::bun::capabilities::CollectedNodeCapability>,
    ) -> crate::bun::capabilities::ClusterCapabilityReport {
        crate::bun::capabilities::ClusterCapabilityReport {
            schema_version: 3,
            collected_by: "node-1".to_string(),
            observed_at_unix_ms: 1,
            deadline_at_unix_ms: 2,
            nodes,
        }
    }

    /// Setup waits until every node's Pickle has copied what it should, so
    /// `relish wtf` right after setup doesn't call it degraded (#2557,
    /// gap 6).
    #[tokio::test]
    async fn pickle_has_settled_only_when_every_node_holds_enough_copies() {
        let settled = crate::pickle::capability::RegistryCapabilityEvidence {
            ready: true,
            peer_reachable: true,
            redundancy_target: 2,
            known_nodes: 3,
            redundancy_possible: true,
            under_replicated_layers: 0,
            ..Default::default()
        };
        let copying = crate::pickle::capability::RegistryCapabilityEvidence {
            under_replicated_layers: 5,
            ..settled.clone()
        };
        let all = report(vec![
            node_with("node-1", settled.clone()).await,
            node_with("node-2", settled.clone()).await,
        ]);
        assert!(pickle_settled(&all));
        let one_copying = report(vec![
            node_with("node-1", settled.clone()).await,
            node_with("node-2", copying).await,
        ]);
        assert!(!pickle_settled(&one_copying));
        let unknown = report(vec![
            node_with("node-1", settled).await,
            crate::bun::capabilities::CollectedNodeCapability::Unknown {
                node_id: "node-2".to_string(),
                address: "node-2:9117".to_string(),
                reason: "deadline expired".to_string(),
            },
        ]);
        assert!(!pickle_settled(&unknown));
        assert!(!pickle_settled(&report(Vec::new())));
    }

    #[test]
    fn the_demo_answers_on_the_first_machines_name() {
        let demo = demo_config(INGRESS_PORT, "10.0.0.1");
        let config = crate::config::Config::parse(&demo).unwrap();
        config.validate_intrinsic().unwrap();
        assert_eq!(
            config.app["hello"].ingress.as_ref().unwrap().host,
            "10.0.0.1"
        );
    }

    /// Stands in for `ssh` to a set of machines, as `fake_lima` does for
    /// `limactl`. It logs `<host> <user|root> <step>` for every call, names
    /// the step from the script it was sent, and plays the machine's part:
    /// a pre-flight report from `facts/<host>` (with `used=yes` once files
    /// are installed there), the list of files it was sent, and a peer that
    /// already holds an identity, so enrolment needs no API. Any step fails
    /// while `fail/<host>-<step>` exists.
    ///
    /// It plays OpenSSH's host-key checks too, with
    /// [`HOST_KEY_CHECKS`]: each machine offers the key in
    /// `offered/<host>`, `known_hosts` is this computer's record, `-G`
    /// points at it, and `StrictHostKeyChecking=accept-new` records an
    /// unknown key but never replaces a changed one.
    ///
    /// It can't stand in for Bun, so a tunnel to a node's API always closes:
    /// that's where these tests stop. Readiness, the council and the demo
    /// need a real cluster (`scripts/release/qualify-ssh-setup.sh`).
    const FAKE_SSH: &str = r#"tunnel=no
config=no
accept=no
while [ "$1" != -- ]; do
  case "$1" in
    -N) tunnel=yes;;
    -G) config=yes;;
    StrictHostKeyChecking=accept-new) accept=yes;;
  esac
  shift
done
shift
host=${1#*@}
remote=$2
if [ "$config" = yes ]; then
  ssh_config "$host"
  exit 0
fi
check_host_key "$host" "$accept" || exit 255
machine="$FAKE/machines/$host"
mkdir -p "$machine"
case "$remote" in "sudo -n "*) as=root;; *) as=user;; esac
if [ "$tunnel" = yes ]; then step=tunnel
else
  case "$remote" in
    *os-release*) step=preflight;;
    *apt-get*) step=packages;;
    *rb-install*) step=files;;
    *"ln -sfn"*) step=link;;
    *bundle.committed*) step=enrolled;;
    *systemctl*) step=start;;
    *) step=unknown;;
  esac
fi
echo "$host $as $step" >> "$FAKE/calls"
if [ -e "$FAKE/fail/$host-$step" ]; then echo "$step failed on $host" >&2; exit 1; fi
case "$step" in
  preflight) cat "$FAKE/facts/$host"; [ -e "$machine/etc" ] && echo used=yes;;
  files) mkdir -p "$machine/etc"; tar -t -f - > "$machine/files";;
  tunnel) echo "no Bun here" >&2; exit 255;;
esac
exit 0
"#;

    const HOSTS: [&str; 3] = ["a", "b", "c"];

    /// Three fake machines, and a `RELIABURGER_HOME` to set them up from.
    struct Machines {
        fake: tempfile::TempDir,
        home: tempfile::TempDir,
        ssh: Ssh,
        api_port: u16,
    }

    impl Machines {
        fn new() -> Self {
            let fake = tempfile::tempdir().unwrap();
            let script = fake.path().join("ssh");
            let preamble = format!("FAKE='{0}'\nkeys='{0}'\n", fake.path().display());
            std::fs::write(&script, format!("{preamble}{HOST_KEY_CHECKS}{FAKE_SSH}")).unwrap();
            for directory in ["facts", "fail", "bin", "offered"] {
                std::fs::create_dir(fake.path().join(directory)).unwrap();
            }
            // Every machine is known here, as after a first `ssh` by hand.
            let mut known_hosts = String::new();
            for (host, (key, _)) in HOSTS.iter().zip(HOST_KEYS) {
                std::fs::write(fake.path().join("offered").join(host), key).unwrap();
                known_hosts.push_str(&format!("{host} {key}\n"));
            }
            std::fs::write(fake.path().join("known_hosts"), known_hosts).unwrap();
            for (index, host) in HOSTS.iter().enumerate() {
                let facts = format!(
                    "os=ubuntu\nkernel=6.8.0-45-generic\narch=aarch64\ncpus=4\n\
                     memory_kib=8000000\ndisk_kib=40000000\ncgroup2=yes\nsystemd=yes\n\
                     sudo=yes\naddresses=10.0.0.{}\noperator=10.0.0.50\n",
                    index + 1
                );
                std::fs::write(fake.path().join("facts").join(host), facts).unwrap();
            }
            for binary in ["bun", "relish"] {
                std::fs::write(fake.path().join("bin").join(binary), binary).unwrap();
            }
            // Nothing may listen on any machine's port, so a tunnel can't seem
            // to open by accident. A port from `bind(0)` is in the ephemeral
            // range, where the next outgoing connections on the host land:
            // one of those, or a listener another test bound there, answered
            // a tunnel's probe, and the test waited out the 60 s readiness
            // deadline (#1608). Below the ephemeral ranges of both macOS
            // (49152) and Linux (32768), only a fixed port collides, and the
            // integration fixtures keep theirs in 27000..30000.
            let api_port = std::iter::repeat_with(|| rand::random_range(20_000..27_000))
                .find(|base: &u16| {
                    (*base..*base + HOSTS.len() as u16)
                        .all(|port| std::net::TcpListener::bind(("127.0.0.1", port)).is_ok())
                })
                .unwrap();
            Self {
                ssh: Ssh::shell_script(script, Duration::from_secs(10), ""),
                fake,
                home: tempfile::tempdir().unwrap(),
                api_port,
            }
        }

        fn options(&self) -> Options {
            Options {
                name: "servers".into(),
                targets: HOSTS
                    .iter()
                    .map(|host| format!("u@{host}").parse().unwrap())
                    .collect(),
                advertise: Vec::new(),
                api_port: self.api_port,
                ingress_port: 18080,
                development_binaries: Some(self.fake.path().join("bin")),
                release_mirror: None,
                profile: crate::config::node::NodeProfile::Standard,
                accept_new_host_keys: false,
                output: OutputFormat::Human,
            }
        }

        fn spec(&self) -> ClusterSpec {
            let options = self.options();
            ClusterSpec {
                name: options.name,
                nodes: options.targets.len(),
                version: env!("CARGO_PKG_VERSION").parse().unwrap(),
                api_port: options.api_port,
                ingress_port: options.ingress_port,
                registry_port: 15050,
                ssh: options.targets,
                profile: options.profile,
            }
        }

        /// What `run` does after parsing its options, up to the first tunnel.
        async fn set_up(&self) -> Result<Vec<String>> {
            let options = self.options();
            let (mut operation, bootstrap, _lock) =
                open_operation(self.home.path(), self.spec()).await?;
            let progress = super::super::progress::tests_support::silent();
            let downloader = Downloader::new(DOWNLOAD_STALL)?;
            let result = provision_cluster(
                self.home.path(),
                &self.ssh,
                &mut operation,
                &bootstrap,
                &options,
                &downloader,
                &progress,
            )
            .await;
            progress.finish().await;
            result.map(|provisioned| provisioned.warnings)
        }

        /// This computer forgets `host`'s key, as if it had never met it.
        fn forget_host_key(&self, host: &str) {
            let path = self.fake.path().join("known_hosts");
            let kept: String = std::fs::read_to_string(&path)
                .unwrap()
                .lines()
                .filter(|line| !line.starts_with(&format!("{host} ")))
                .map(|line| format!("{line}\n"))
                .collect();
            std::fs::write(path, kept).unwrap();
        }

        /// `host` offers another key, as a reinstalled machine (or someone
        /// in the middle) does.
        fn change_host_key(&self, host: &str) {
            self.offer(host, REINSTALLED);
        }

        /// `host` offers the key `HOST_KEYS[index]`.
        fn offer(&self, host: &str, index: usize) {
            let path = self.fake.path().join("offered").join(host);
            std::fs::write(path, HOST_KEYS[index].0).unwrap();
        }

        fn fail(&self, host: &str, step: &str) {
            std::fs::write(self.fake.path().join(format!("fail/{host}-{step}")), "").unwrap();
        }

        fn recover(&self, host: &str, step: &str) {
            std::fs::remove_file(self.fake.path().join(format!("fail/{host}-{step}"))).unwrap();
        }

        /// Every call so far, then forget them.
        fn take_calls(&self) -> Vec<String> {
            let path = self.fake.path().join("calls");
            let calls = std::fs::read_to_string(&path).unwrap_or_default();
            let _ = std::fs::remove_file(path);
            calls.lines().map(str::to_owned).collect()
        }

        /// The steps one machine was asked to do, in order.
        fn steps_on(calls: &[String], host: &str) -> Vec<String> {
            calls
                .iter()
                .filter_map(|call| call.strip_prefix(&format!("{host} ")))
                .map(str::to_owned)
                .collect()
        }

        fn phases(&self) -> Vec<NodePhase> {
            let operation = Operation::load(self.home.path(), "servers").unwrap();
            operation
                .state
                .nodes
                .iter()
                .map(|node| node.phase)
                .collect()
        }

        fn installed(&self, host: &str) -> String {
            std::fs::read_to_string(self.fake.path().join("machines").join(host).join("files"))
                .unwrap_or_default()
        }
    }

    fn stopped_at_the_tunnel(error: &anyhow::Error) -> bool {
        format!("{error:#}").contains("the tunnel to port 9117 closed")
    }

    /// Every machine gets the same steps in the same order, after every
    /// machine has passed pre-flight. `build` runs them for the first node
    /// and then the rest; here each node runs on its own, so a missing Bun
    /// on the first doesn't stop the others.
    #[tokio::test]
    async fn each_machine_is_checked_then_set_up_step_by_step() {
        let machines = Machines::new();
        let (mut operation, bootstrap, _lock) =
            open_operation(machines.home.path(), machines.spec())
                .await
                .unwrap();
        let progress = super::super::progress::tests_support::silent();
        let downloader = Downloader::new(DOWNLOAD_STALL).unwrap();
        let options = machines.options();
        let Prepared {
            facts, binaries, ..
        } = prepare(
            machines.home.path(),
            &machines.ssh,
            &mut operation,
            &[],
            options.development_binaries.as_deref(),
            &downloader,
            &progress,
        )
        .await
        .unwrap();
        let addresses: Vec<_> = operation.state.nodes.iter().map(|n| n.address).collect();
        assert_eq!(
            addresses,
            ["10.0.0.1", "10.0.0.2", "10.0.0.3"].map(|a| Some(a.parse().unwrap()))
        );
        let setup = Setup::new(
            &machines.ssh,
            &progress,
            &operation,
            &bootstrap,
            &facts,
            &binaries,
        )
        .await
        .unwrap();
        let client = bootstrap.client(&setup.tunnel_endpoint(0)).unwrap();
        let checkpoints = tokio::sync::Mutex::new(&mut operation);
        for index in 0..HOSTS.len() {
            let client = (index > 0).then_some(&client);
            let error = tokio::time::timeout(
                Duration::from_secs(30),
                configure(&setup, index, client, &checkpoints),
            )
            .await
            .unwrap_or_else(|_| panic!("node {} never stopped at its tunnel", index + 1))
            .unwrap_err();
            assert!(stopped_at_the_tunnel(&error), "{error:#}");
        }
        // Release the operation lock, which `phases` takes.
        drop(operation);
        progress.finish().await;

        let calls = machines.take_calls();
        let first_change = calls.iter().position(|call| call.contains(" root "));
        let last_check = calls.iter().rposition(|call| call.ends_with("preflight"));
        assert!(last_check < first_change, "{calls:#?}");
        assert_eq!(
            Machines::steps_on(&calls, "a"),
            [
                "user preflight",
                "root packages",
                "root files",
                "root link",
                "root start",
                "user tunnel"
            ]
        );
        for host in ["b", "c"] {
            assert_eq!(
                Machines::steps_on(&calls, host),
                [
                    "user preflight",
                    "root packages",
                    "root files",
                    "root link",
                    "root enrolled",
                    "root start",
                    "user tunnel"
                ],
                "{host}"
            );
        }
        assert_eq!(machines.phases(), [NodePhase::Started; 3]);
        let bun = format!("usr/local/bin/{}", versioned_bun(&machines.spec().version));
        for host in HOSTS {
            let installed = machines.installed(host);
            assert!(installed.contains(&bun), "{host}: {installed}");
            assert!(installed.contains("etc/reliaburger/node.toml"), "{host}");
            assert!(installed.contains("etc/reliaburger/master.key"), "{host}");
        }
        // Only the first node is handed the cluster's first identity.
        assert!(machines.installed("a").contains("security-bootstrap.json"));
        assert!(!machines.installed("b").contains("security-bootstrap.json"));
    }

    #[tokio::test]
    async fn a_machine_that_fails_preflight_means_no_machine_is_touched() {
        let machines = Machines::new();
        let facts = machines.fake.path().join("facts/b");
        let report = std::fs::read_to_string(&facts).unwrap();
        std::fs::write(&facts, format!("{report}disk_kib=1000\n")).unwrap();
        machines.fail("c", "preflight");

        let error = format!("{:#}", machines.set_up().await.unwrap_err());
        assert!(
            error.contains("nothing was changed on any machine"),
            "{error}"
        );
        assert!(error.contains("u@b has 0 GiB free"), "{error}");
        assert!(error.contains("preflight failed on c"), "{error}");
        let calls = machines.take_calls();
        let mut checked: Vec<_> = calls.iter().map(String::as_str).collect();
        checked.sort_unstable();
        assert_eq!(
            checked,
            ["a user preflight", "b user preflight", "c user preflight"]
        );
        assert_eq!(machines.phases(), [NodePhase::Planned; 3]);
    }

    /// A machine this computer has never met stops setup before anything
    /// changes, with its own code and a hint that names the flag, not
    /// "connect to it once by hand" (#2557, gap 1).
    #[tokio::test]
    async fn an_unknown_host_key_stops_setup_and_names_the_flag() {
        let machines = Machines::new();
        machines.forget_host_key("b");
        let error = machines.set_up().await.unwrap_err();
        assert_eq!(host_key_problem(&error), Some(HostKeyProblem::Unknown));
        let message = format!("{error:#}");
        assert!(message.contains("nothing was changed"), "{message}");
        assert!(message.contains("--accept-new-host-keys"), "{message}");
        assert!(
            message.contains("Host key verification failed"),
            "{message}"
        );
        let calls = machines.take_calls();
        assert!(calls.iter().all(|call| call.ends_with("user preflight")));
        assert!(
            !calls.iter().any(|call| call.starts_with("b ")),
            "{calls:?}"
        );
        assert_eq!(machines.phases(), [NodePhase::Planned; 3]);
    }

    /// With the flag, the first contact records a new machine's key, and
    /// setup says which keys it accepted, with their fingerprints, and
    /// which it already knew.
    #[tokio::test]
    async fn with_the_flag_a_new_host_key_is_recorded_and_reported() {
        let mut machines = Machines::new();
        machines.forget_host_key("b");
        machines.ssh = machines.ssh.clone().accepting_new_host_keys(true);
        let (mut operation, _bootstrap, _lock) =
            open_operation(machines.home.path(), machines.spec())
                .await
                .unwrap();
        let progress = super::super::progress::tests_support::silent();
        let downloader = Downloader::new(DOWNLOAD_STALL).unwrap();
        let prepared = prepare(
            machines.home.path(),
            &machines.ssh,
            &mut operation,
            &[],
            machines.options().development_binaries.as_deref(),
            &downloader,
            &progress,
        )
        .await
        .unwrap();
        progress.finish().await;
        let keys: Vec<(Vec<String>, bool)> = prepared
            .host_keys
            .into_iter()
            .map(|key| (key.fingerprints, key.newly_accepted))
            .collect();
        assert_eq!(
            keys,
            [
                (vec![HOST_KEYS[0].1.to_string()], false),
                (vec![HOST_KEYS[1].1.to_string()], true),
                (vec![HOST_KEYS[2].1.to_string()], false),
            ]
        );
        let known = std::fs::read_to_string(machines.fake.path().join("known_hosts")).unwrap();
        assert!(known.contains(&format!("b {}", HOST_KEYS[1].0)), "{known}");
    }

    /// A key that changed since this computer recorded it is refused even
    /// with the flag, and the recorded key stays.
    #[tokio::test]
    async fn a_changed_host_key_is_refused_even_with_the_flag() {
        let mut machines = Machines::new();
        machines.change_host_key("a");
        machines.ssh = machines.ssh.clone().accepting_new_host_keys(true);
        let error = machines.set_up().await.unwrap_err();
        assert_eq!(host_key_problem(&error), Some(HostKeyProblem::Changed));
        let message = format!("{error:#}");
        assert!(
            message.contains("never replaces a recorded key"),
            "{message}"
        );
        assert!(message.contains("ssh-keygen -R a"), "{message}");
        let known = std::fs::read_to_string(machines.fake.path().join("known_hosts")).unwrap();
        assert!(known.contains(&format!("a {}", HOST_KEYS[0].0)), "{known}");
        assert!(!known.contains(HOST_KEYS[REINSTALLED].0), "{known}");
        assert_eq!(machines.phases(), [NodePhase::Planned; 3]);
    }

    /// A machine this computer knows, offering a key of a type nothing is
    /// recorded for, is a changed key, with the flag or without: someone in
    /// the middle may offer only a type the operator never recorded. The
    /// flag never applies to a machine with recorded keys, so it isn't
    /// recorded, and the hint doesn't offer the flag as the way out (#2938).
    #[tokio::test]
    async fn a_known_machine_offering_a_key_of_another_type_is_refused_as_changed() {
        for accept in [true, false] {
            let mut machines = Machines::new();
            machines.offer("a", OTHER_TYPE);
            machines.ssh = machines.ssh.clone().accepting_new_host_keys(accept);
            let error = machines.set_up().await.unwrap_err();
            let message = format!("{error:#}");
            assert_eq!(
                host_key_problem(&error),
                Some(HostKeyProblem::Changed),
                "accept={accept}: {message}"
            );
            assert!(
                message.contains("never replaces a recorded key"),
                "{message}"
            );
            assert!(message.contains(HOST_KEYS[0].1), "{message}");
            let known = std::fs::read_to_string(machines.fake.path().join("known_hosts")).unwrap();
            assert!(!known.contains(HOST_KEYS[OTHER_TYPE].0), "{known}");
            assert_eq!(machines.phases(), [NodePhase::Planned; 3]);
        }
    }

    /// The package step waits for cloud-init first, so a new cloud machine's
    /// own `apt-get` and setup's don't fight over the lock (#2557).
    #[test]
    fn the_package_step_waits_for_cloud_init_before_apt() {
        let script = package_script();
        let wait = script.find("cloud-init status --wait").unwrap();
        assert!(wait < script.find("apt-get update").unwrap(), "{script}");
        assert!(script.contains("command -v cloud-init"), "{script}");
    }

    #[tokio::test]
    async fn a_rerun_after_a_failure_resumes_without_redoing_finished_steps() {
        let machines = Machines::new();
        machines.fail("a", "link");
        let error = machines.set_up().await.unwrap_err();
        assert!(
            format!("{error:#}").contains("link failed on a"),
            "{error:#}"
        );
        let calls = machines.take_calls();
        assert_eq!(
            Machines::steps_on(&calls, "a"),
            ["user preflight", "root packages", "root files", "root link"]
        );
        assert_eq!(machines.phases()[0], NodePhase::Created);

        // The machine now has /etc/reliaburger, which pre-flight accepts
        // because this operation put it there.
        machines.recover("a", "link");
        let error = machines.set_up().await.unwrap_err();
        assert!(stopped_at_the_tunnel(&error), "{error:#}");
        let calls = machines.take_calls();
        assert_eq!(
            Machines::steps_on(&calls, "a"),
            [
                "user preflight",
                "root files",
                "root link",
                "root start",
                "user tunnel"
            ]
        );
        assert_eq!(machines.phases()[0], NodePhase::Started);

        // Once started, a rerun only restarts the service and reconnects.
        machines.set_up().await.unwrap_err();
        let calls = machines.take_calls();
        assert_eq!(
            Machines::steps_on(&calls, "a"),
            ["user preflight", "root start", "user tunnel"]
        );
    }

    #[tokio::test]
    async fn a_new_setup_refuses_machines_another_setup_started() {
        let machines = Machines::new();
        machines.set_up().await.unwrap_err();
        machines.take_calls();
        let elsewhere = Machines {
            fake: machines.fake,
            home: tempfile::tempdir().unwrap(),
            ssh: machines.ssh,
            api_port: machines.api_port,
        };
        let error = format!("{:#}", elsewhere.set_up().await.unwrap_err());
        assert!(
            error.contains("u@a already has /etc/reliaburger"),
            "{error}"
        );
        let calls = elsewhere.take_calls();
        assert!(calls.iter().all(|call| call.ends_with("user preflight")));
    }

    #[test]
    fn unreachable_api_advice_names_the_address_to_open_and_the_tunnel() {
        let security = Path::new("/home/me/.reliaburger/clusters/servers/security");
        let first: SshTarget = "ubuntu@203.0.113.10:2222".parse().unwrap();
        let advice = unreachable_api_advice(
            &first,
            19117,
            security,
            Some("198.51.100.7".parse().unwrap()),
        );
        assert!(
            advice.contains("sudo ufw allow proto tcp from 198.51.100.7 to any port 9117"),
            "{advice}"
        );
        assert!(advice.contains("Open that port on 203.0.113.10 to 198.51.100.7"));
        assert!(
            advice.contains("ssh -f -N -L 19117:127.0.0.1:9117 -p 2222 ubuntu@203.0.113.10\n"),
            "{advice}"
        );
        assert!(advice.contains("export RELIABURGER_ENDPOINT=https://127.0.0.1:19117\n"));
        assert!(advice.contains(&format!(
            "RELIABURGER_CA_CERT='{}/identity/root-ca.crt'",
            security.display()
        )));
        assert!(advice.contains(&format!("cat '{}/admin.token'", security.display())));
        assert!(advice.contains("section 5.3"));

        let unknown = unreachable_api_advice(&"node-1".parse().unwrap(), 19117, security, None);
        assert!(unknown.contains("doesn't admit it"), "{unknown}");
        assert!(unknown.contains("operator_cidrs"), "{unknown}");
        assert!(unknown.contains("ssh -f -N -L 19117:127.0.0.1:9117 node-1\n"));
        assert!(!unknown.contains("ufw"), "{unknown}");
    }

    /// After setup, `relish` on a machine a firewall keeps out of port 9117
    /// prints this under its error, naming the address setup admitted.
    #[tokio::test]
    async fn an_unreachable_ssh_cluster_says_what_to_open_or_how_to_tunnel() {
        let machines = Machines::new();
        machines.set_up().await.unwrap_err();
        let root = machines.home.path();
        assert!(unreachable_hint_in(root).is_none(), "no context, no hint");

        let operation = Operation::load(root, "servers").unwrap();
        let mut context = LocalContext {
            schema: 1,
            owner: operation.state.id.clone(),
            endpoint: "https://a:9117".into(),
            other_endpoints: Vec::new(),
            last_answered: None,
            token: "rbrg_private".into(),
            ca_cert: operation.directory.join("security/identity/root-ca.crt"),
            service_endpoints: Default::default(),
        };
        drop(operation);
        context.save(&root.join("context.json")).unwrap();
        let hint = unreachable_hint_in(root).unwrap();
        assert!(
            hint.starts_with("relish can't reach the API of cluster servers at https://a:9117"),
            "{hint}"
        );
        assert!(hint.contains("from 10.0.0.50 to any port 9117"), "{hint}");
        let tunnel = format!("ssh -f -N -L {}:127.0.0.1:9117 u@a", machines.api_port);
        assert!(hint.contains(&tunnel), "{hint}");
        assert!(
            !hint.contains("rbrg_private"),
            "the token stays in its file"
        );

        std::fs::remove_file(root.join("context.json")).unwrap();
        context.owner = "f".repeat(32);
        context.save(&root.join("context.json")).unwrap();
        assert!(
            unreachable_hint_in(root).is_none(),
            "another cluster's context"
        );
    }
}
