//! Managed cluster creation, secure enrolment and application verification.

use super::{
    artifacts,
    download::Downloader,
    lima::{GuestFile, Lima},
    progress::{Progress, Stage, Step, Timings},
    provision,
    report::{LaptopFacts, SetupReport},
    security::{self, Bootstrap},
    state::{ClusterSpec, NodePhase, NodeState, Operation},
};
use crate::{
    bun::agent::CouncilStatus,
    relish::{
        client::BunClient,
        local_context::LocalContext,
        output::{self, OutputFormat},
    },
    upgrade::BinaryVersion,
};
use anyhow::{Context, Result, bail};
use futures_util::{StreamExt, stream::FuturesUnordered};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

/// Choices for creating or resuming one laptop cluster.
pub struct Options {
    /// Stable cluster name.
    pub name: String,
    /// One or three VMs.
    pub nodes: usize,
    /// First host API port.
    pub api_port: u16,
    /// Browser-facing HTTP ingress port.
    pub ingress_port: u16,
    /// Host port forwarded to Pickle on the first node.
    pub registry_port: u16,
    /// Explicit development-only directory containing prebuilt Linux bun and relish.
    pub development_binaries: Option<PathBuf>,
    /// HTTPS directory containing unchanged signed release candidate assets.
    pub release_mirror: Option<String>,
    /// Print every step's timing, not just the per-stage summary.
    pub timings: bool,
    /// What every node is sized for: `lite` for 1 GiB VMs (#2561).
    pub profile: crate::config::node::NodeProfile,
    /// Lines for people, or the [`SetupReport`] as JSON or YAML with the
    /// progress on standard error.
    pub output: OutputFormat,
}

/// The API endpoint in the saved context, when it can be read.
pub(super) async fn saved_endpoint(path: &Path) -> Option<String> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        LocalContext::load(&path)
            .ok()
            .flatten()
            .map(|context| context.endpoint)
    })
    .await
    .ok()
    .flatten()
}

/// How long a download attempt may go without receiving a byte before it is
/// dropped and retried from where it got to.
const DOWNLOAD_STALL: Duration = Duration::from_secs(30);

/// Backstop for all downloads together. A transfer that keeps making progress
/// is left alone until then, and its partial file survives for a re-run.
const DOWNLOAD_DEADLINE: Duration = Duration::from_secs(30 * 60);

/// Budget for everything after the downloads: VMs, nodes, quorum and demo.
/// A laptop's VMs run its own architecture.
const ARCH: &str = std::env::consts::ARCH;
const CLUSTER_DEADLINE: Duration = Duration::from_secs(300);

/// Refuse to fetch release binaries for a development build.
///
/// A build from main carries a `-dev` version (`0.2.0-dev`) and speaks
/// main's cluster formats. No release of that version exists, and the last
/// published one speaks older formats, so there is nothing right to
/// download: such a build has to bring its own nodes. A pre-release from an
/// explicit mirror (a release candidate) is fine.
pub(super) fn check_release_source(
    version: &BinaryVersion,
    development_binaries: bool,
    release_mirror: bool,
) -> Result<()> {
    if version.is_pre_release() && !development_binaries && !release_mirror {
        bail!(
            "relish {version} is a development build, and no release of it exists to \
             download; build Linux bun and relish and pass --development-binaries <dir> \
             (see docs/quickstart.md, \"Development qualification\"), or install a \
             released relish"
        );
    }
    Ok(())
}

/// Create or resume a cluster, preserving checkpoints. Building the cluster
/// has a five-minute deadline; downloads have their own, because their speed
/// depends on the network rather than on us.
pub async fn run(options: Options) -> Result<()> {
    if options.release_mirror.is_some() && options.development_binaries.is_some() {
        bail!("a release mirror cannot be combined with development binaries");
    }
    let version = env!("CARGO_PKG_VERSION").parse::<BinaryVersion>()?;
    check_release_source(
        &version,
        options.development_binaries.is_some(),
        options.release_mirror.is_some(),
    )?;
    let local_image =
        artifacts::development_guest_image_from_env(options.development_binaries.is_some())?;
    let mut downloader = Downloader::new(DOWNLOAD_STALL)?;
    if let Some(mirror) = &options.release_mirror {
        downloader = downloader.with_release_mirror(&version, mirror)?;
        eprintln!("using an explicit release mirror with checksum and signature verification");
    }
    let root = crate::relish::local_context::root_directory()?;
    let spec = ClusterSpec {
        name: options.name,
        nodes: options.nodes,
        version,
        api_port: options.api_port,
        ingress_port: options.ingress_port,
        registry_port: options.registry_port,
        ssh: Vec::new(),
        profile: options.profile,
    };
    let (mut operation, bootstrap, _setup_lock) = open_operation(&root, spec).await?;
    super::preflight::socket_paths(&root, operation.state.nodes.iter().map(|node| &node.name))?;
    let progress = Progress::for_output(options.output);
    let result = setup(
        &root,
        &mut operation,
        &bootstrap,
        options.development_binaries.as_deref(),
        local_image.as_ref(),
        &downloader,
        &progress,
    )
    .await;
    let timings = progress.finish().await;
    output::progress(options.output, timings.summary());
    if options.timings {
        output::progress(
            options.output,
            format!("every step (duration, start offset):\n{}", timings.table()),
        );
    }
    let report = TimingsReport {
        schema: 1,
        version: env!("CARGO_PKG_VERSION"),
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        nodes: operation.state.spec.nodes,
        development_binaries: options.development_binaries.is_some(),
        succeeded: result.is_ok(),
        timings: &timings,
    };
    let timings_path = operation.directory.join("timings.json");
    // Timings are a diagnostic; failing to save them mustn't fail setup.
    match save_timings(&timings_path, &report).await {
        Ok(()) => output::progress(
            options.output,
            format!("timings saved to {}", timings_path.display()),
        ),
        Err(error) => eprintln!("could not save timings: {error:#}"),
    }
    match result {
        Ok(()) => {
            let context = root.join("context.json");
            // Straight after install.sh, `relish` may not be on PATH yet.
            let relish = crate::relish::install::invocation();
            // BLOCKING-OK: relish CLI: a one-shot read of the context setup just saved
            let warning = crate::relish::overrides::warning_after_saving(
                &context,
                &crate::relish::overrides::Environment::from_process(),
            );
            if let Some(warning) = &warning {
                eprintln!("warning: {warning}");
            }
            let report = SetupReport::laptop(LaptopFacts {
                operation: &operation,
                timings: &timings,
                api: saved_endpoint(&context).await,
                context,
                timings_file: timings_path,
                relish: &relish,
                root_backup: bootstrap.root_backup.clone(),
            })
            .with_override_warning(warning, options.output);
            output::print_output(&report, options.output)?;
            Ok(())
        }
        Err(error) => Err(error.context(format!(
            "setup stopped; checkpoints are in {}. Re-run the same setup command to resume",
            operation.directory.display()
        ))),
    }
}

/// Lock an operation, refuse another cluster's working context, and prepare credentials
/// once. The returned lock keeps a second setup out of this state directory.
pub(super) async fn open_operation(
    root: &Path,
    spec: ClusterSpec,
) -> Result<(Operation, Bootstrap, crate::file_lock::FileLock)> {
    let operation_root = root.to_owned();
    tokio::task::spawn_blocking(move || -> Result<_> {
        let operation = Operation::open(&operation_root, &spec)?;
        let mut lock_options = std::fs::OpenOptions::new();
        lock_options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            lock_options.mode(0o600);
        }
        let setup_lock = crate::file_lock::FileLock::try_lock(
            lock_options.open(operation_root.join("setup.lock"))?,
        )
        .context("another managed setup is using this state directory")?;
        // A context whose files are gone is replaced when setup saves its
        // own; only a working one belongs to someone (#2162).
        if LocalContext::load(&operation_root.join("context.json"))?.is_some_and(|context| {
            context.owner != operation.state.id && context.missing_file().is_none()
        }) {
            bail!("another cluster owns the active context; use a separate RELIABURGER_HOME for a second cluster");
        }
        let bootstrap = security::prepare(&operation)?;
        Ok((operation, bootstrap, setup_lock))
    })
    .await?
}

/// What `timings.json` in the cluster directory holds after every run.
#[derive(serde::Serialize)]
struct TimingsReport<'a> {
    schema: u32,
    version: &'static str,
    os: &'static str,
    arch: &'static str,
    nodes: usize,
    development_binaries: bool,
    succeeded: bool,
    #[serde(flatten)]
    timings: &'a Timings,
}

async fn save_timings(path: &Path, report: &TimingsReport<'_>) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(report)?;
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        crate::sesame::identity::atomic_write_mode(&path, &bytes, Some(0o600))
    })
    .await??;
    Ok(())
}

/// Check the host, fetch everything, then build the cluster, each under its deadline.
async fn setup(
    root: &Path,
    operation: &mut Operation,
    bootstrap: &Bootstrap,
    development: Option<&Path>,
    local_image: Option<&artifacts::LocalGuestImage>,
    downloader: &Downloader,
    progress: &Progress,
) -> Result<()> {
    let host = progress.step(Stage::Host, "check host");
    host.record(super::preflight::host(root).await)?;
    let artifacts = tokio::time::timeout(
        DOWNLOAD_DEADLINE,
        prepare_artifacts(
            root,
            &operation.state.spec.version,
            development,
            local_image,
            downloader,
            progress,
        ),
    )
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "downloads did not finish within {} minutes; partial files are kept and a re-run resumes them",
            DOWNLOAD_DEADLINE.as_secs() / 60
        )
    })??;
    tokio::time::timeout(
        CLUSTER_DEADLINE,
        build_cluster(root, operation, bootstrap, &artifacts, progress),
    )
    .await
    .map_err(|_| anyhow::anyhow!("building the cluster took longer than five minutes"))?
}

/// Verified local inputs for building the cluster.
struct Artifacts {
    lima: Lima,
    image: PathBuf,
    bun: PathBuf,
    relish: PathBuf,
}

/// Fetch Lima, the guest image and the Linux binaries concurrently.
async fn prepare_artifacts(
    root: &Path,
    version: &BinaryVersion,
    development: Option<&Path>,
    local_image: Option<&artifacts::LocalGuestImage>,
    downloader: &Downloader,
    progress: &Progress,
) -> Result<Artifacts> {
    let cache = root.join("cache");
    tokio::fs::create_dir_all(&cache).await?;
    let binaries = async {
        if let Some(directory) = development {
            progress.note(
                "development binaries selected explicitly; this run does not qualify a published release",
            );
            let step = progress.step(Stage::Download, "use development binaries");
            let result = async {
                let bun = tokio::fs::canonicalize(directory.join("bun")).await?;
                let relish = tokio::fs::canonicalize(directory.join("relish")).await?;
                Ok::<_, anyhow::Error>((bun, relish))
            }
            .await;
            return step.record(result);
        }
        let bun = progress.step(Stage::Download, "download bun");
        let relish = progress.step(Stage::Download, "download relish");
        tokio::try_join!(
            async {
                bun.record(artifacts::binary(&cache, version, "bun", ARCH, downloader, &bun).await)
            },
            async {
                relish.record(
                    artifacts::binary(&cache, version, "relish", ARCH, downloader, &relish).await,
                )
            }
        )
    };
    let image = async {
        if let Some(local) = local_image {
            progress.note(
                "development guest image selected explicitly; this run does not qualify a release image",
            );
            let step = progress.step(Stage::Download, "use local guest image");
            return step.record(local.verified().await);
        }
        let step = progress.step(Stage::Download, "download guest image");
        let result = if development.is_some() {
            // Development runs have no release to take a built image from, so
            // they boot the stock Ubuntu image it's built from, and the VM
            // installs the packages at first boot.
            async {
                let source = artifacts::guest_image(std::env::consts::ARCH)?.source;
                let path = cache.join(&source.file);
                downloader
                    .fetch(
                        &source.url,
                        &source.sha256,
                        &path,
                        2 * 1024 * 1024 * 1024,
                        Some(&step),
                    )
                    .await?;
                Ok::<_, anyhow::Error>(path)
            }
            .await
        } else {
            artifacts::image(&cache, version, downloader, &step).await
        };
        step.record(result)
    };
    let tooling = async {
        let step = progress.step(
            Stage::Download,
            format!("install Lima {}", artifacts::LIMA_VERSION),
        );
        step.record(artifacts::tooling(root, downloader, &step).await)
    };
    let (lima, image, (bun, relish)) = tokio::try_join!(tooling, image, binaries)?;
    Ok(Artifacts {
        lima,
        image,
        bun,
        relish,
    })
}

/// Boot, configure and verify the cluster from verified local inputs.
async fn build_cluster(
    root: &Path,
    operation: &mut Operation,
    bootstrap: &Bootstrap,
    artifacts: &Artifacts,
    progress: &Progress,
) -> Result<()> {
    let spec = operation.state.spec.clone();
    let Artifacts {
        lima,
        image,
        bun,
        relish,
    } = artifacts;
    let mut statuses = Vec::new();
    for node in &operation.state.nodes {
        statuses.push(lima.status(&node.name).await?);
    }
    let to_start = statuses
        .iter()
        .filter(|status| status.as_deref() != Some("Running"))
        .count();
    let to_create = statuses.iter().filter(|status| status.is_none()).count();
    super::preflight::resources(to_start, to_create, root, spec.profile).await?;
    // Lima checks for its shared SSH key before taking a lock, so concurrent
    // first starts can overwrite each other's key. Create it ourselves first.
    lima.ensure_user_key().await?;
    let mut boots = FuturesUnordered::new();
    let nodes = operation.state.nodes.clone();
    for (index, node) in nodes.into_iter().enumerate() {
        let config_path = operation.directory.join(format!("{}.yaml", node.name));
        let yaml = provision::vm_config(
            image.to_str().context("non-UTF-8 image cache path")?,
            std::env::consts::ARCH,
            spec.api_port + index as u16,
            (index == 0).then_some(spec.ingress_port),
            (index == 0).then_some(spec.registry_port),
            spec.profile,
        )?;
        tokio::fs::write(&config_path, yaml).await?;
        let mut ports = vec![spec.api_port + index as u16];
        if index == 0 {
            ports.extend([spec.ingress_port, spec.registry_port]);
        }
        let step = progress.step(Stage::Boot, format!("boot VM {}", index + 1));
        boots.push(boot_vm(
            lima.clone(),
            node,
            index,
            statuses[index].clone(),
            config_path,
            ports,
            step,
        ));
        // The first start also launches Lima's shared network daemon, which
        // Lima does not guard against a concurrent second launch. Peers start
        // as soon as it runs, while the first VM is still booting.
        if index == 0 && to_start > 1 {
            wait_for_shared_network(lima, &mut boots, operation).await?;
        }
    }
    while let Some(result) = boots.next().await {
        record_boot(operation, result?).await?;
    }
    let peers: Vec<_> = operation
        .state
        .nodes
        .iter()
        .filter_map(|node| node.address)
        .collect();
    let first_address = operation.state.nodes[0]
        .address
        .context("bootstrap VM has no address")?;
    let endpoint = format!("https://127.0.0.1:{}", spec.api_port);
    let client = bootstrap.client(&endpoint)?;
    let service_path = operation.directory.join("reliaburger.service");
    tokio::fs::write(&service_path, provision::SERVICE).await?;
    let setup = NodeSetup {
        lima,
        progress,
        spec: &spec,
        bootstrap,
        client: &client,
        directory: operation.directory.clone(),
        sources: NodeSources {
            bun,
            relish,
            service: &service_path,
            security: &bootstrap.directory,
        },
        peers: &peers,
        first_address,
    };
    {
        // Peers enrol through the first node, so it must be ready first. The
        // rest configure concurrently; each writes only its own checkpoint.
        let checkpoints = tokio::sync::Mutex::new(&mut *operation);
        configure_node(&setup, 0, &checkpoints).await?;
        let mut peers: FuturesUnordered<_> = (1..spec.nodes)
            .map(|index| configure_node(&setup, index, &checkpoints))
            .collect();
        while let Some(result) = peers.next().await {
            result?;
        }
    }
    let names: Vec<_> = operation
        .state
        .nodes
        .iter()
        .map(|node| node.name.clone())
        .collect();
    let quorum = progress.step(Stage::Verify, "form council quorum");
    quorum.record(wait_for_quorum(&client, &names).await)?;
    let demo_step = progress.step(Stage::Verify, "run hello through ingress");
    let result = async {
        let demo = demo_config(spec.ingress_port, "localhost");
        tokio::fs::write(operation.directory.join("hello.toml"), &demo).await?;
        client.apply(&crate::config::Config::parse(&demo)?).await?;
        probe_demo(spec.ingress_port, "localhost").await
    }
    .await;
    demo_step.record(result)?;
    let context = LocalContext {
        schema: 1,
        owner: operation.state.id.clone(),
        endpoint,
        other_endpoints: Vec::new(),
        last_answered: None,
        token: tokio::fs::read_to_string(bootstrap.directory.join("admin.token")).await?,
        ca_cert: bootstrap.directory.join("identity/root-ca.crt"),
        service_endpoints: crate::bun::capabilities::ServiceEndpoints {
            registry: Some(format!("https://127.0.0.1:{}", spec.registry_port)),
            ingress_http: Some(format!("http://127.0.0.1:{}", spec.ingress_port)),
            ingress_https: None,
        },
    };
    save_context(context, root.join("context.json")).await
}

/// Save setup's context at `path`, and say so if it replaced another
/// cluster's context whose files were gone (#2162).
pub(super) async fn save_context(context: LocalContext, path: PathBuf) -> Result<()> {
    let replaced = tokio::task::spawn_blocking(move || context.save(&path)).await??;
    if let Some(replaced) = replaced {
        eprintln!(
            "replaced the relish context for {}, which no longer worked: {} is gone",
            replaced.owner,
            replaced.missing.display()
        );
    }
    Ok(())
}

/// Everything shared by the per-node configuration steps.
struct NodeSetup<'a> {
    lima: &'a Lima,
    progress: &'a Progress,
    spec: &'a ClusterSpec,
    bootstrap: &'a Bootstrap,
    client: &'a BunClient,
    directory: PathBuf,
    sources: NodeSources<'a>,
    peers: &'a [std::net::Ipv4Addr],
    first_address: std::net::Ipv4Addr,
}

/// Host files installed on every node.
pub(super) struct NodeSources<'a> {
    pub(super) bun: &'a Path,
    pub(super) relish: &'a Path,
    pub(super) service: &'a Path,
    /// The private bootstrap directory: master key and first identity.
    pub(super) security: &'a Path,
}

/// Save one node's checkpoint while other nodes configure concurrently.
pub(super) async fn checkpoint(
    operation: &tokio::sync::Mutex<&mut Operation>,
    index: usize,
    phase: NodePhase,
) -> Result<()> {
    let mut operation = operation.lock().await;
    operation.state.nodes[index].phase = phase;
    operation.save_async().await?;
    Ok(())
}

/// The files a node needs, in install order. The first node also gets the
/// cluster's bootstrap identity, with its commit marker last, just as the
/// local identity store writes it.
pub(super) fn node_files(
    sources: &NodeSources<'_>,
    index: usize,
    config: PathBuf,
) -> Vec<GuestFile> {
    let mut files = vec![
        GuestFile::executable(sources.bun.to_owned(), "/usr/local/bin/bun"),
        GuestFile::executable(sources.relish.to_owned(), "/usr/local/bin/relish"),
        GuestFile::private(config, "/etc/reliaburger/node.toml"),
        GuestFile {
            mode: 0o644,
            ..GuestFile::private(
                sources.service.to_owned(),
                "/etc/systemd/system/reliaburger.service",
            )
        },
    ];
    files.extend(
        security::node_security_files(sources.security, index)
            .into_iter()
            .map(|(source, destination)| GuestFile::private(source, &destination)),
    );
    files
}

/// Install, enrol and start one node, then wait until it's ready.
async fn configure_node(
    setup: &NodeSetup<'_>,
    index: usize,
    operation: &tokio::sync::Mutex<&mut Operation>,
) -> Result<()> {
    let node = operation.lock().await.state.nodes[index].clone();
    let lima = setup.lima;
    let number = index + 1;
    if node.phase != NodePhase::Started {
        let step = setup
            .progress
            .step(Stage::Configure, format!("install files on node {number}"));
        let result = async {
            let config = provision::node_config(
                &setup.spec.name,
                &node.name,
                node.address.context("VM has no address")?,
                (index > 0).then_some(setup.first_address),
                setup.peers,
                setup.spec.profile,
            )?;
            let config_path = setup.directory.join(format!("{}.toml", node.name));
            tokio::fs::write(&config_path, config).await?;
            lima.install_files(&node.name, node_files(&setup.sources, index, config_path))
                .await
        }
        .await;
        step.record(result)?;
        checkpoint(operation, index, NodePhase::Configured).await?;
        if index > 0 {
            let step = setup
                .progress
                .step(Stage::Configure, format!("enrol node {number}"));
            step.record(enrol(setup, &node.name, &step).await)?;
        }
        checkpoint(operation, index, NodePhase::Enrolled).await?;
    }
    let step = setup
        .progress
        .step(Stage::Configure, format!("start node {number}"));
    let result = async {
        if node.phase != NodePhase::Started {
            lima.command(&[
                "shell",
                &node.name,
                "sudo",
                "sh",
                "-c",
                "systemctl daemon-reload && systemctl enable --now reliaburger.service",
            ])
            .await?;
            checkpoint(operation, index, NodePhase::Started).await?;
        } else {
            lima.command(&[
                "shell",
                &node.name,
                "sudo",
                "systemctl",
                "start",
                "reliaburger.service",
            ])
            .await?;
        }
        let node_client = setup.bootstrap.client(&format!(
            "https://127.0.0.1:{}",
            setup.spec.api_port + index as u16
        ))?;
        crate::relish::readiness::wait_for_node(&node_client, Duration::from_secs(45)).await?;
        let version: BinaryVersion = node_client.node_version().await?.parse()?;
        if version != setup.spec.version {
            bail!(
                "VM {} is running {version}, expected {}",
                node.name,
                setup.spec.version
            );
        }
        Ok(())
    }
    .await;
    step.record(result)
}

/// Guest script that stores a join token from standard input only for as
/// long as `relish join` needs it. Arguments: node name, CA fingerprint, URL.
pub(crate) const JOIN_SCRIPT: &str = "set -eu\numask 077\ntoken=/etc/reliaburger/join.token\n\
trap 'rm -f -- \"$token\"' EXIT\ncat > \"$token\"\n\
/usr/local/bin/relish join --token-file \"$token\" --node-id \"$1\" \
--identity-dir /etc/reliaburger/identity --ca-fingerprint \"$2\" \"$3\"\n";

/// Enrol a peer through the first node, unless it already has an identity.
async fn enrol(setup: &NodeSetup<'_>, name: &str, step: &Step) -> Result<()> {
    let lima = setup.lima;
    let enrolled = lima
        .command(&[
            "shell",
            name,
            "sudo",
            "test",
            "-f",
            "/etc/reliaburger/identity/bundle.committed",
        ])
        .await
        .is_ok();
    if enrolled {
        step.note("already enrolled");
        return Ok(());
    }
    let token = setup.client.join_token_create(name, 300).await?;
    // One file per node, because peers enrol concurrently.
    let token_path = setup.directory.join(format!("{name}.join-token"));
    let result = async {
        let path = token_path.clone();
        tokio::task::spawn_blocking(move || {
            crate::sesame::identity::atomic_write_mode(&path, token.as_bytes(), Some(0o600))
        })
        .await??;
        let input = tokio::fs::File::open(&token_path).await?.into_std().await;
        lima.command_with_input(
            &[
                "shell",
                name,
                "sudo",
                "sh",
                "-c",
                JOIN_SCRIPT,
                "sh",
                name,
                &setup.bootstrap.root_fingerprint,
                &format!("https://{}:9117", setup.first_address),
            ],
            input,
        )
        .await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let _ = tokio::fs::remove_file(&token_path).await;
    result
}

/// Create, restart or adopt one owned VM and return its shared address.
async fn boot_vm(
    lima: Lima,
    node: NodeState,
    index: usize,
    status: Option<String>,
    config_path: PathBuf,
    ports: Vec<u16>,
    step: Step,
) -> Result<(usize, std::net::Ipv4Addr)> {
    let result = async {
        start_vm(&lima, &node, status.as_deref(), &config_path, &ports, &step).await?;
        lima.wait_for_guest(&node.name).await?;
        Ok((index, lima.address(&node.name).await?))
    }
    .await;
    step.record(result)
}

async fn start_vm(
    lima: &Lima,
    node: &NodeState,
    status: Option<&str>,
    config_path: &Path,
    ports: &[u16],
    step: &Step,
) -> Result<()> {
    if status != Some("Running") {
        super::preflight::ports(ports).await?;
    }
    let name = node.name.as_str();
    match status {
        None if node.phase != NodePhase::Planned => bail!(
            "owned VM {name} disappeared; refusing to create a replacement cluster implicitly"
        ),
        None => {
            let config = config_path.to_str().context("invalid VM config path")?;
            let create = ["start", "--tty=false", &format!("--name={name}"), config];
            start_watched(lima, name, &create, BOOT_SILENCE, step).await?;
        }
        Some("Running") if !lima.console_started(name).await => {
            // A previous run left a VM whose console stayed silent; see BOOT_SILENCE.
            step.note(SILENT_VM_RESTARTED);
            lima.restart(name).await?;
        }
        Some("Running") => step.note("already running"),
        Some("Stopped") => {
            step.note("restarted");
            let start = ["start", "--tty=false", name];
            start_watched(lima, name, &start, BOOT_SILENCE, step).await?;
        }
        Some(status) => bail!("VM {name} is in unexpected state {status}",),
    }
    Ok(())
}

/// The Lima VM driver a quickstart VM runs under (`vmType` in its config).
#[derive(Debug, Clone, Copy)]
enum VmType {
    /// Apple's Virtualization.framework, on macOS.
    Vz,
    /// QEMU, everywhere else.
    Qemu,
}

/// The driver this host's quickstart VMs use; `provision::vm_config` picks
/// the same one.
const HOST_VM_TYPE: VmType = if cfg!(target_os = "macos") {
    VmType::Vz
} else {
    VmType::Qemu
};

/// How long a VM may print nothing on its console once Lima has started it.
///
/// Apple's Virtualization.framework occasionally starts a VM that never
/// boots, about one start in 25 on the Mac Studio (#2229): Lima reports it
/// running, one vCPU spins at 100 %, the console stays empty and SSH never
/// answers, even with plain `limactl start` and no Reliaburger involved. The
/// first console output is the login prompt (the kernel writes to `tty1`
/// and `ttyAMA0`, which a vz VM doesn't have), and in 49 healthy vz boots it
/// came within 9.3 s of the VM starting; the stuck VMs stayed silent. QEMU
/// boots more slowly and wasn't measured, so it keeps the original minute.
const fn boot_silence(vm_type: VmType) -> Duration {
    match vm_type {
        VmType::Vz => Duration::from_secs(30),
        VmType::Qemu => Duration::from_secs(60),
    }
}

/// The boot silence for this host's VMs; see [`boot_silence`].
const BOOT_SILENCE: Duration = boot_silence(HOST_VM_TYPE);

/// The step note when the watchdog restarts a VM. It says what was seen, not
/// why: a VM that never booted (#2229) and the stock Ubuntu image's first-boot
/// NIC rename stall on a development run look the same from the host.
const SILENT_VM_RESTARTED: &str = "restarted a VM whose console went silent";

/// Run a Lima start command, and if the VM's console is still silent
/// `silence` after Lima's host agent started it, force it off and start it
/// once more without the watchdog.
async fn start_watched(
    lima: &Lima,
    name: &str,
    args: &[&str],
    silence: Duration,
    step: &Step,
) -> Result<()> {
    let start = lima.command(args);
    let watchdog = async {
        // Disk preparation comes first and its length depends on the disk,
        // so the clock starts with the boot, not with the command.
        while !lima.host_agent_started(name).await {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        tokio::time::sleep(silence).await;
        if lima.console_started(name).await {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        result = start => return result.map(drop),
        () = watchdog => {}
    }
    // Dropping the start command above killed limactl; the VM itself is
    // still registered with Lima, so stop it by name and start it again.
    step.note(SILENT_VM_RESTARTED);
    lima.restart(name).await
}

/// Wait until Lima's shared network runs, or the first boot finishes.
async fn wait_for_shared_network<F>(
    lima: &Lima,
    boots: &mut FuturesUnordered<F>,
    operation: &mut Operation,
) -> Result<()>
where
    F: std::future::Future<Output = Result<(usize, std::net::Ipv4Addr)>>,
{
    let network = async {
        while !lima.shared_network_running().await {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };
    tokio::select! {
        Some(result) = boots.next() => record_boot(operation, result?).await,
        () = network => Ok(()),
    }
}

async fn record_boot(
    operation: &mut Operation,
    (index, address): (usize, std::net::Ipv4Addr),
) -> Result<()> {
    let node = &mut operation.state.nodes[index];
    if node.address.is_some_and(|previous| previous != address) && node.phase == NodePhase::Started
    {
        bail!(
            "VM {} changed its shared address; refusing to resume with stale peer configuration",
            node.name
        );
    }
    node.address = Some(address);
    if node.phase == NodePhase::Planned {
        node.phase = NodePhase::Created;
    }
    operation.save_async().await?;
    Ok(())
}

/// A full council of owned nodes: one member per machine, up to the council's
/// cap of seven, every one of them a machine this setup owns, and an owned
/// leader. Machines past the cap run without a seat.
fn quorum_ready(names: &[String], council: &CouncilStatus) -> bool {
    let seats = names
        .len()
        .min(crate::council::selection::CouncilSelectionConfig::default().max_council_size);
    council
        .leader
        .as_ref()
        .is_some_and(|leader| names.contains(leader))
        && council.members.len() == seats
        && council
            .members
            .iter()
            .all(|member| names.contains(&member.name))
}

pub(super) async fn wait_for_quorum(client: &BunClient, names: &[String]) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            if let (Ok(council), Ok(nodes)) = (client.council().await, client.nodes().await)
                && quorum_ready(names, &council)
                && names.iter().all(|name| {
                    nodes
                        .iter()
                        .any(|node| &node.node_id == name && node.state == "alive")
                })
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .context("owned nodes did not form a healthy council quorum")?;
    Ok(())
}

/// The page `hello` serves: what a first visitor sees in the browser.
const WELCOME_PAGE: &str = include_str!("welcome.html");
/// The heading `probe_demo` looks for, so a page some other app served
/// doesn't count as `hello` answering.
const WELCOME_HEADING: &str = "<h1>Reliaburger is running</h1>";

pub(super) fn demo_config(ingress_port: u16, host: &str) -> String {
    format!(
        r#"[app.hello]
image = "{}"
command = ["/bin/sh", "-c", "echo hello-started; exec httpd -f -p 8080 -h /www"]
port = 8080
replicas = 1
[app.hello.health]
path = "/"
interval = 1
timeout = 1
threshold_healthy = 1
[app.hello.ingress]
host = "{}"
[app.hello.env]
PATH = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
[[app.hello.config_file]]
path = "/www/index.html"
content = '''
{}'''
"#,
        crate::testkit::PINNED_TEST_WORKLOAD_IMAGE.replacen(
            "docker.io/library/",
            "public.ecr.aws/docker/library/",
            1
        ),
        host,
        WELCOME_PAGE.replace("{{SEE_THE_BURGER}}", &see_the_burger(ingress_port, host))
    )
}

/// The welcome page's pointer to the burger example. `burger.localhost`
/// resolves only on the machine running the browser, which is the cluster
/// on a laptop; on servers, `host` is a machine's address, and the burger is
/// reached through its ingress with the burger's host name.
fn see_the_burger(ingress_port: u16, host: &str) -> String {
    if host == "localhost" {
        return format!(
            "open\n      <a href=\"http://burger.localhost:{ingress_port}\">burger.localhost:{ingress_port}</a>"
        );
    }
    let address = match ingress_port {
        80 => format!("http://{host}"),
        port => format!("http://{host}:{port}"),
    };
    format!(
        "ask any machine's ingress for it:\n      <code>curl -H 'Host: burger.localhost' {address}</code>"
    )
}

pub(super) async fn probe_demo(port: u16, host: &str) -> Result<()> {
    let client = crate::http_client::builder()
        .timeout(Duration::from_secs(3))
        .build()?;
    tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            if let Ok(response) = client
                .get(format!("http://127.0.0.1:{port}/"))
                .header("Host", host)
                .send()
                .await
                && response.status().is_success()
                && response
                    .text()
                    .await
                    .is_ok_and(|body| body.contains(WELCOME_HEADING))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .context("hello container did not answer through the host ingress port")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bun::agent::{CouncilMemberInfo, CouncilStatus};

    fn spec() -> ClusterSpec {
        ClusterSpec {
            name: "lab".into(),
            nodes: 1,
            version: env!("CARGO_PKG_VERSION").parse().unwrap(),
            api_port: 19117,
            ingress_port: 18080,
            registry_port: 15050,
            ssh: Vec::new(),
            profile: crate::config::node::NodeProfile::Standard,
        }
    }

    /// Save a context for another cluster in `root`, trusting `ca_cert`.
    fn save_other_context(root: &Path, ca_cert: PathBuf) {
        LocalContext {
            schema: 1,
            owner: "bare-metal/old".into(),
            endpoint: "https://192.168.1.99:9117".into(),
            other_endpoints: Vec::new(),
            last_answered: None,
            token: "rbrg_old".into(),
            ca_cert,
            service_endpoints: Default::default(),
        }
        .save(&root.join("context.json"))
        .unwrap();
    }

    #[tokio::test]
    async fn setup_refuses_a_working_context_for_another_cluster() {
        let root = tempfile::tempdir().unwrap();
        let ca_cert = root.path().join("old-ca.crt");
        std::fs::write(&ca_cert, b"old cluster ca").unwrap();
        save_other_context(root.path(), ca_cert);
        let refused = open_operation(root.path(), spec()).await.err().unwrap();
        assert!(
            refused.to_string().contains("another cluster owns"),
            "{refused}"
        );
    }

    /// The old cluster's directory was deleted, so its context can't work
    /// and setup takes its place (#2162).
    #[tokio::test]
    async fn setup_goes_ahead_over_a_context_whose_files_are_gone() {
        let root = tempfile::tempdir().unwrap();
        save_other_context(root.path(), root.path().join("deleted/root-ca.crt"));
        assert!(open_operation(root.path(), spec()).await.is_ok());
    }

    #[test]
    fn a_dev_version_without_development_binaries_is_refused() {
        let dev: BinaryVersion = "0.2.0-dev".parse().unwrap();
        let refused = check_release_source(&dev, false, false).unwrap_err();
        assert!(
            refused.to_string().contains("--development-binaries"),
            "{refused}"
        );
        // With its own nodes, or a candidate mirror, it may go ahead.
        assert!(check_release_source(&dev, true, false).is_ok());
        assert!(check_release_source(&dev, false, true).is_ok());
        // A release downloads its own release.
        let release: BinaryVersion = "0.2.0".parse().unwrap();
        assert!(check_release_source(&release, false, false).is_ok());
    }

    #[test]
    fn readiness_requires_every_owned_voter_and_an_owned_leader() {
        let names = vec!["one".into(), "two".into(), "three".into()];
        let mut council = CouncilStatus {
            leader: Some("one".into()),
            ..Default::default()
        };
        assert!(!quorum_ready(&names, &council));
        council.members = names
            .iter()
            .enumerate()
            .map(|(index, name)| CouncilMemberInfo {
                raft_id: index as u64,
                name: name.clone(),
                address: "192.168.104.1:9444".into(),
                voter: true,
            })
            .collect();
        assert!(quorum_ready(&names, &council));
        council.leader = Some("foreign".into());
        assert!(!quorum_ready(&names, &council));
    }

    /// The council caps at seven members, so an eight-machine setup waited
    /// for an eighth seat that never comes and gave up after 45 s, with the
    /// cluster healthy. Seven owned members are a full council; a foreign
    /// one, or fewer than seven, still aren't.
    #[test]
    fn readiness_of_more_machines_than_the_council_cap_wants_a_full_council() {
        let names: Vec<String> = (1..=8).map(|index| format!("node-{index}")).collect();
        let member = |name: &str| CouncilMemberInfo {
            raft_id: 0,
            name: name.into(),
            address: "192.168.104.1:9444".into(),
            voter: true,
        };
        let mut council = CouncilStatus {
            leader: Some("node-1".into()),
            members: names
                .iter()
                .filter(|name| *name != "node-3")
                .map(|name| member(name))
                .collect(),
            ..Default::default()
        };
        assert!(quorum_ready(&names, &council));
        council.members.pop();
        assert!(!quorum_ready(&names, &council), "six of seven seats");
        council.members.push(member("foreign"));
        assert!(
            !quorum_ready(&names, &council),
            "a member setup doesn't own"
        );
    }

    #[test]
    fn only_the_first_node_receives_the_bootstrap_identity_with_its_marker_last() {
        let sources = NodeSources {
            bun: Path::new("/host/bun"),
            relish: Path::new("/host/relish"),
            service: Path::new("/host/reliaburger.service"),
            security: Path::new("/host/security"),
        };
        let first = node_files(&sources, 0, "/host/one.toml".into());
        assert_eq!(
            first.last().unwrap().destination,
            "/etc/reliaburger/identity/bundle.committed"
        );
        assert!(
            first
                .iter()
                .any(|file| file.destination.ends_with("security-bootstrap.json"))
        );
        let peer = node_files(&sources, 1, "/host/two.toml".into());
        assert!(
            peer.iter()
                .all(|file| !file.destination.contains("identity")
                    && !file.destination.contains("security-bootstrap"))
        );
        for files in [&first, &peer] {
            for file in files.iter() {
                let expected = match file.destination.as_str() {
                    "/usr/local/bin/bun" | "/usr/local/bin/relish" => 0o755,
                    "/etc/systemd/system/reliaburger.service" => 0o644,
                    _ => 0o600,
                };
                assert_eq!(file.mode, expected, "{}", file.destination);
            }
        }
    }

    /// A stand-in `limactl` that logs its arguments; a create never returns,
    /// and writes a console line first only when `boots` is true. It runs
    /// through `/bin/sh`, so no new executable waits for macOS's first-launch
    /// assessment inside the watchdog (#517, #762).
    fn fake_lima(home: &Path, boots: bool) -> Lima {
        let script = home.join("limactl");
        let console = if boots {
            "mkdir -p \"$LIMA_HOME/vm\"; echo login > \"$LIMA_HOME/vm/serialv.log\"; exit 0"
        } else {
            "mkdir -p \"$LIMA_HOME/vm\"; : > \"$LIMA_HOME/vm/ha.pid\"; sleep 30"
        };
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$*\" >> \"$LIMA_HOME/calls\"\n\
                 case \"$3\" in --name=*) {console};; esac\n"
            ),
        )
        .unwrap();
        Lima::shell_script(script, Duration::from_secs(5)).with_home(home.to_owned())
    }

    #[tokio::test]
    async fn a_vm_that_never_prints_to_its_console_is_restarted_once() {
        let home = tempfile::tempdir().unwrap();
        let lima = fake_lima(home.path(), false);
        let step = super::super::progress::tests_support::detached_step();
        let create = ["start", "--tty=false", "--name=vm", "vm.yaml"];
        start_watched(&lima, "vm", &create, Duration::from_millis(200), &step)
            .await
            .unwrap();
        let calls = std::fs::read_to_string(home.path().join("calls")).unwrap();
        // The restart polls `list` while it starts; only the VM commands matter.
        assert_eq!(
            calls
                .lines()
                .filter(|call| !call.starts_with("list"))
                .collect::<Vec<_>>(),
            [
                "start --tty=false --name=vm vm.yaml",
                "stop --force vm",
                "start --tty=false vm"
            ]
        );
    }

    /// A stand-in `limactl` that models Lima's shared `user-v2` daemon: a
    /// create starts it and never boots, `stop` tears it down once no VM is
    /// `Running`, and a `start` fails if the daemon it found (or launched) is
    /// torn down while the VM is still coming up. Stops finish 0, 0.3 and 0.6 seconds after they
    /// begin, so three concurrent restarts reliably take the daemon away
    /// from the first VM's start, as in issue #333.
    fn fake_lima_with_shared_network(home: &Path) -> Lima {
        let script = home.join("limactl");
        std::fs::write(
            &script,
            r#"#!/bin/sh
echo "$*" >> "$LIMA_HOME/calls"
net="$LIMA_HOME/user-v2_fd.sock"
case "$1" in
start)
  case "$3" in --name=*)
    mkdir -p "$LIMA_HOME/${3#--name=}"; : > "$LIMA_HOME/${3#--name=}/ha.pid"
    [ -e "$net" ] || echo $$ > "$net"
    echo Running > "$LIMA_HOME/${3#--name=}.status"; exec sleep 30;;
  esac
  [ -e "$net" ] || echo $$ > "$net"
  daemon=$(cat "$net")
  sleep 1
  if [ "$(cat "$net" 2>/dev/null)" != "$daemon" ]; then
    echo "dial unix $net: connect: no such file or directory" >&2; exit 1
  fi
  echo Running > "$LIMA_HOME/$3.status";;
stop)
  case "$3" in vm1) sleep 0;; vm2) sleep 0.3;; *) sleep 0.6;; esac
  echo Stopped > "$LIMA_HOME/$3.status"
  grep -q Running "$LIMA_HOME"/*.status || rm -f "$net";;
list)
  for file in "$LIMA_HOME"/*.status; do
    printf '{"name":"%s","status":"%s"}\n' "$(basename "$file" .status)" "$(cat "$file")"
  done;;
esac
"#,
        )
        .unwrap();
        Lima::shell_script(script, Duration::from_secs(10)).with_home(home.to_owned())
    }

    #[tokio::test]
    async fn silent_vms_restart_one_at_a_time_so_the_shared_network_survives() {
        let home = tempfile::tempdir().unwrap();
        let lima = fake_lima_with_shared_network(home.path());
        let boot = |name: &'static str| {
            let lima = lima.clone();
            async move {
                let step = super::super::progress::tests_support::detached_step();
                let name_flag = format!("--name={name}");
                let create = ["start", "--tty=false", &name_flag, "vm.yaml"];
                start_watched(&lima, name, &create, Duration::from_millis(200), &step).await
            }
        };
        let (one, two, three) = tokio::join!(boot("vm1"), boot("vm2"), boot("vm3"));
        for result in [one, two, three] {
            result.unwrap();
        }
        for name in ["vm1", "vm2", "vm3"] {
            assert_eq!(lima.status(name).await.unwrap().as_deref(), Some("Running"));
        }
    }

    #[tokio::test]
    async fn a_vm_that_boots_is_left_alone() {
        let home = tempfile::tempdir().unwrap();
        let lima = fake_lima(home.path(), true);
        let step = super::super::progress::tests_support::detached_step();
        let create = ["start", "--tty=false", "--name=vm", "vm.yaml"];
        // The create exits as soon as it has written its console line, so a
        // long silence costs nothing here. 200 ms wasn't always enough for
        // the shell and `mkdir` to run on a host at load average 40 (#762).
        start_watched(&lima, "vm", &create, Duration::from_secs(10), &step)
            .await
            .unwrap();
        assert!(lima.console_started("vm").await);
        let calls = std::fs::read_to_string(home.path().join("calls")).unwrap();
        assert_eq!(calls.lines().count(), 1, "{calls}");
    }

    #[test]
    fn a_vz_vm_gets_thirty_seconds_of_console_silence() {
        assert_eq!(boot_silence(VmType::Vz), Duration::from_secs(30));
    }

    #[test]
    fn a_qemu_vm_keeps_a_minute_of_console_silence() {
        assert_eq!(boot_silence(VmType::Qemu), Duration::from_secs(60));
    }

    #[test]
    fn the_boot_silence_follows_the_vm_type_this_host_runs() {
        let expected = if cfg!(target_os = "macos") {
            Duration::from_secs(30)
        } else {
            Duration::from_secs(60)
        };
        assert_eq!(BOOT_SILENCE, expected);
    }

    /// The watchdog also fires on the stock image's known first-boot NIC
    /// stall, where the VM did boot, so the note says what was seen (#2346).
    #[test]
    fn the_watchdog_note_names_the_silent_console_not_a_failed_boot() {
        assert_eq!(
            SILENT_VM_RESTARTED,
            "restarted a VM whose console went silent"
        );
    }

    #[tokio::test]
    async fn disk_preparation_does_not_count_towards_the_boot_silence() {
        let home = tempfile::tempdir().unwrap();
        let script = home.path().join("limactl");
        // Lima prepares the disk for 1.5 s, then its host agent starts the VM.
        // The console line comes before `ha.pid`, so a watchdog timed from
        // the host agent always finds it, while one timed from the command
        // fires at 1 s into a silent console.
        std::fs::write(
            &script,
            "#!/bin/sh\necho \"$*\" >> \"$LIMA_HOME/calls\"\n\
             case \"$3\" in --name=*)\n\
               sleep 1.5; mkdir -p \"$LIMA_HOME/vm\"\n\
               echo login > \"$LIMA_HOME/vm/serialv.log\"; : > \"$LIMA_HOME/vm/ha.pid\"\n\
               sleep 1; exit 0;;\n\
             esac\n",
        )
        .unwrap();
        let lima =
            Lima::shell_script(script, Duration::from_secs(10)).with_home(home.path().into());
        let step = super::super::progress::tests_support::detached_step();
        let create = ["start", "--tty=false", "--name=vm", "vm.yaml"];
        start_watched(&lima, "vm", &create, Duration::from_secs(1), &step)
            .await
            .unwrap();
        let calls = std::fs::read_to_string(home.path().join("calls")).unwrap();
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            ["start --tty=false --name=vm vm.yaml"]
        );
    }

    #[tokio::test]
    async fn timings_file_records_the_run_and_every_step() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("timings.json");
        let timings = Timings {
            total_seconds: 12.5,
            steps: Vec::new(),
        };
        let report = TimingsReport {
            schema: 1,
            version: "0.1.0",
            os: "macos",
            arch: "aarch64",
            nodes: 3,
            development_binaries: true,
            succeeded: false,
            timings: &timings,
        };
        save_timings(&path, &report).await.unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["schema"], 1);
        assert_eq!(saved["succeeded"], false);
        assert_eq!(saved["total_seconds"], 12.5);
        assert!(saved["steps"].as_array().unwrap().is_empty());
    }

    #[test]
    fn demo_is_a_pinned_container_with_health_and_browser_ingress() {
        let config = crate::config::Config::parse(&demo_config(18080, "localhost")).unwrap();
        let app = &config.app["hello"];
        assert!(
            app.image
                .as_ref()
                .unwrap()
                .starts_with("public.ecr.aws/docker/library/busybox@sha256:")
        );
        assert_eq!(app.command[0], "/bin/sh");
        assert!(app.env.contains_key("PATH"));
        assert_eq!(app.ingress.as_ref().unwrap().host, "localhost");
        assert_eq!(app.health.as_ref().unwrap().path.as_deref(), Some("/"));
    }

    /// The cluster refuses what validation refuses, so a demo that only
    /// parses can still stop the quickstart at its last step.
    #[test]
    fn demo_passes_the_validation_the_api_applies() {
        let config = crate::config::Config::parse(&demo_config(18080, "localhost")).unwrap();
        config.validate_intrinsic().unwrap();
    }

    #[test]
    fn hello_serves_the_welcome_page_from_a_config_file() {
        let config = crate::config::Config::parse(&demo_config(18080, "localhost")).unwrap();
        let app = &config.app["hello"];
        assert!(app.command[2].contains("-h /www"));
        let [page] = app.config_file.as_slice() else {
            panic!("hello needs exactly one config file");
        };
        assert_eq!(page.path, std::path::Path::new("/www/index.html"));
        assert!(page.content.as_ref().unwrap().contains(WELCOME_HEADING));
    }

    #[test]
    fn the_welcome_page_links_the_burger_on_this_clusters_ingress_port() {
        let demo = demo_config(28080, "localhost");
        assert!(demo.contains("http://burger.localhost:28080"));
        assert!(!demo.contains("INGRESS_PORT"));
        assert!(!demo.contains("{{"));
    }

    /// `burger.localhost` only resolves on the machine running the browser,
    /// so on a cluster of servers the page shows how to reach the burger
    /// through a machine's address instead of a link that can't work.
    #[test]
    fn the_welcome_page_on_servers_reaches_the_burger_through_a_machine() {
        let demo = demo_config(80, "10.0.0.1");
        assert!(
            demo.contains("curl -H 'Host: burger.localhost' http://10.0.0.1"),
            "{demo}"
        );
        assert!(!demo.contains("href=\"http://burger.localhost"));
        assert!(!demo.contains("{{"));
        crate::config::Config::parse(&demo).unwrap();
    }

    /// The page may link out, but it has to render whole on a laptop with no
    /// network, so nothing on it loads from anywhere else.
    #[test]
    fn the_welcome_page_loads_nothing_from_elsewhere() {
        for external in ["src=", "<link", "<script", "url(", "@import"] {
            assert!(
                !WELCOME_PAGE.contains(external),
                "the welcome page has {external:?}"
            );
        }
    }
}
