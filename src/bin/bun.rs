//! Bun — the Reliaburger node agent.
//!
//! Runs on every node in the cluster. Manages container lifecycle,
//! health checks, and reports state to the cluster leader.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use clap::Parser;
use tokio::sync::{RwLock, mpsc};
use tokio_util::sync::CancellationToken;

use reliaburger::bun::agent::BunAgent;
use reliaburger::bun::api;
use reliaburger::config::node::NodeConfig;
use reliaburger::grill::port::PortAllocator;
use reliaburger::grill::{AnyGrill, DetectedRuntime, ProcessGrill, detect_runtime};
use reliaburger::ketchup::log_store::LogStore;
use reliaburger::mayo::alert::AlertEvaluator;
use reliaburger::mayo::collector::SystemCollector;
use reliaburger::mayo::store::MayoStore;
use reliaburger::mayo::webhook::{WebhookDispatcher, gather_latest_values};
use reliaburger::pickle::api::PickleState;
use reliaburger::pickle::store::BlobStore;
use reliaburger::pickle::types::ManifestCatalog;

#[derive(Parser)]
#[command(
    name = "bun",
    version = reliaburger::upgrade::version::VERSION_LINE.as_str(),
    about = "Reliaburger node agent"
)]
struct Cli {
    /// Print supported protocol and state formats without opening runtime state.
    #[arg(long)]
    compatibility: bool,

    /// Path to node configuration file.
    #[arg(long)]
    config: Option<PathBuf>,

    /// Listen address for the local API.
    #[arg(long, default_value = "127.0.0.1:9117")]
    listen: String,

    /// Runtime to use: auto, process, runc or mixed (Linux).
    #[arg(long, value_enum, default_value_t = RuntimeChoice::Auto)]
    runtime: RuntimeChoice,

    /// Join/form a cluster using the `[cluster]` config (gossip membership).
    /// Without this flag, bun runs as a single node, as before.
    /// Container clusters require rootful Linux Runc; rootless Runc is standalone only.
    #[arg(long)]
    cluster: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

/// Subcommands `bun` answers to besides running as an agent.
/// The runtime `--runtime` names. Clap refuses any other value before Bun
/// does anything, so a typo can't leave a state marker behind.
// For the Rust reader: `ValueEnum` lets clap parse the flag straight into
// this enum, listing the variants (in kebab-case) in `--help`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum RuntimeChoice {
    /// runc when it's installed (Linux), with host processes; else process.
    Auto,
    /// Host processes only.
    Process,
    /// runc containers only (Linux).
    Runc,
    /// runc containers and host processes (Linux).
    Mixed,
    /// Apple Container directly: refused, with what to run instead.
    Apple,
}

impl std::fmt::Display for RuntimeChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            RuntimeChoice::Auto => "auto",
            RuntimeChoice::Process => "process",
            RuntimeChoice::Runc => "runc",
            RuntimeChoice::Mixed => "mixed",
            RuntimeChoice::Apple => "apple",
        })
    }
}

#[derive(clap::Subcommand)]
enum Command {
    /// Internal foreground-process owner; runs before Tokio starts.
    #[command(name = "__process-owner", hide = true)]
    ProcessOwner {
        /// Private execution-generation directory.
        #[arg(long)]
        directory: PathBuf,
        /// Exact generation selected before launching the helper.
        #[arg(long)]
        generation: String,
        /// Reparent the durable owner before acknowledging the launcher.
        #[arg(long)]
        detach: bool,
        /// Run the workload under a writer lease that runs out at this
        /// boot-clock time, in nanoseconds (#2114). Never on disk.
        #[arg(long, requires = "writer_lease_epoch")]
        writer_lease_ns: Option<u64>,
        /// The ownership epoch the writer lease is for (#2114).
        #[arg(long, requires = "writer_lease_ns")]
        writer_lease_epoch: Option<u64>,
        /// The recovery epoch of the council that granted the writer lease
        /// (#3294). The owner takes no extension from an older council.
        #[arg(long, default_value_t = 0)]
        writer_lease_recovery_epoch: u64,
        /// The cgroup to empty if this owner dies while the leased
        /// workload runs (#3269): a runc container's. Defaults to the
        /// workload's own cgroup.
        #[arg(long, requires = "writer_lease_ns")]
        writer_lease_cgroup: Option<PathBuf>,
    },
    /// Internal workload activation gate; never executes before durable ownership.
    #[command(name = "__process-exec-gate", hide = true)]
    ProcessExecutionGate {
        /// Private execution-generation directory.
        #[arg(long)]
        directory: PathBuf,
    },
    /// Internal rootless helper: pin verified namespaces before executing slirp.
    #[cfg(target_os = "linux")]
    #[command(name = "__rootless-network", hide = true)]
    RootlessNetwork {
        #[arg(long)]
        launcher: PathBuf,
        #[arg(long)]
        container_pid: u32,
        #[arg(long)]
        api_socket: PathBuf,
    },
    /// Internal OCI hook: keep the payload behind network readiness.
    #[cfg(target_os = "linux")]
    #[command(name = "__rootless-network-gate", hide = true)]
    RootlessNetworkGate {
        #[arg(long)]
        directory: PathBuf,
        #[arg(long)]
        instance: String,
    },
    /// Appliance OS steps (`relish manual appliance`).
    #[command(subcommand)]
    Appliance(ApplianceCommand),
    /// Run the built-in test workload.
    ///
    /// The same server the library exposes, shipped inside `bun` so every
    /// cluster node carries the test workload without pulling an image. The
    /// standalone `testapp` binary is the same code; this subcommand means a
    /// node needs nothing but `bun` on its PATH.
    Testapp {
        /// Behaviour: healthy, unhealthy-after, hang, exit-after, slow, alloc,
        /// shop-web, shop-db, loadgen (the agent benchmark's shop, set up by
        /// environment variables).
        #[arg(long, default_value = "healthy")]
        mode: String,
        /// Port to listen on.
        #[arg(long, default_value = "8080")]
        port: u16,
        /// Request count for unhealthy-after and exit-after.
        #[arg(long, default_value = "5")]
        count: u32,
        /// Delay in milliseconds for slow mode.
        #[arg(long, default_value = "3000")]
        delay: u64,
        /// Resident megabytes for alloc mode.
        #[arg(long, default_value = "64")]
        alloc_mib: usize,
    },
    /// Remove this node's pinned eBPF hooks and maps, as part of taking
    /// Reliaburger off the machine.
    ///
    /// Run it as root after stopping Bun and its workloads, and before
    /// deleting the data directory. A stop keeps the pins on purpose, so
    /// surviving workloads stay isolated and the next Bun adopts them; this
    /// is the step that ends that. It refuses while a Bun runs on the data
    /// directory. Afterwards no Bun starts on that data directory again:
    /// delete it.
    Retire {
        /// The data directory to retire, instead of `[storage] data` from
        /// `--config`. Without `--config`, the cgroup comes from the data
        /// directory's own ownership record.
        #[arg(long)]
        data: Option<PathBuf>,
    },
    /// Find leftover pinned eBPF hooks on this host and remove the orphaned ones.
    ///
    /// Lists every /sys/fs/bpf/reliaburger-* directory with who owns it:
    /// live (a running Bun), stopped (kept for the next start), orphaned
    /// (its data directory is provably gone), unverifiable (its data
    /// directory can't be seen, perhaps unmounted) or unrecorded. Removes
    /// only the orphaned ones, after asking. Run it as root.
    Cleanup {
        /// Remove orphaned pins. Required: it's the only cleanup there is.
        #[arg(long, required = true)]
        orphans: bool,
        /// Remove them without asking.
        #[arg(long)]
        yes: bool,
        /// Look at this pin directory only. For tests, which must not sweep
        /// other tests' pins.
        #[arg(long, hide = true)]
        pin_directory: Option<PathBuf>,
    },
    /// Internal node-pressure worker. Not part of Bun's public CLI.
    #[command(name = "__node-pressure-helper", hide = true)]
    NodePressureHelper {
        /// Dedicated cgroup prepared by the parent Bun.
        #[arg(long)]
        cgroup: PathBuf,
        /// Bun PID used to close the parent-death-signal race.
        #[arg(long)]
        parent_pid: u32,
        /// Kernel ID of the Bun thread which created this helper.
        #[arg(long)]
        parent_tid: u32,
        /// Total-node memory-usage target, recomputed after joining the cgroup.
        #[arg(long)]
        memory_percentage: u8,
        /// Number of CPU-burning worker threads.
        #[arg(long)]
        cpu_workers: usize,
    },
}

/// `bun appliance ...`: what an appliance runs before and beside the agent.
#[derive(clap::Subcommand)]
enum ApplianceCommand {
    /// Prepare this node from its seed: install the bootstrap material, or
    /// enrol and fetch the master key, then write node.toml. Run by
    /// reliaburger-seed.service before the agent.
    Prepare,
    /// Show this node's dashboard on the terminal it runs on: status,
    /// metrics, workloads, the cluster, versions and logs. Read-only.
    /// reliaburger-console.service runs it on tty1.
    Console,
}

/// Warn about pins another Bun left under bpffs, next to this Bun's `own`
/// pin directory. Their hooks stay attached and act on every connect, and
/// one whose data directory was deleted has no owner that will ever remove
/// them (#3025).
#[cfg(all(feature = "ebpf", target_os = "linux"))]
fn warn_about_foreign_pins(own: &std::path::Path) {
    let Some(bpffs) = own.parent() else {
        return;
    };
    match reliaburger::onion::ebpf::loader::foreign_pin_directories(bpffs, own) {
        Ok(foreign) => {
            for path in foreign {
                reliaburger::diag!(
                    "bun: warning: {} holds eBPF hooks another Bun pinned; they stay attached \
                     and see every connect on this host. If no other Bun runs here, nothing \
                     owns them: remove them with `sudo rm -r {}`",
                    path.display(),
                    path.display()
                );
            }
        }
        Err(error) => reliaburger::diag!(
            "bun: cannot look for other Buns' eBPF pins under {}: {error}",
            bpffs.display()
        ),
    }
}

/// The address `[network] advertise_address` names, as an address or the
/// address part of `address:port`.
fn advertised_ip(config: &NodeConfig) -> Option<std::net::IpAddr> {
    let configured = config.network.advertise_address.as_deref()?;
    configured.parse::<std::net::IpAddr>().ok().or_else(|| {
        configured
            .parse::<std::net::SocketAddr>()
            .ok()
            .map(|address| address.ip())
    })
}

/// Build cluster startup parameters from node config.
///
/// Gossip binds/advertises on `advertise_address` (falling back to
/// loopback for single-host testing) at `cluster.gossip_port`; seeds are the
/// parseable `cluster.join` addresses. An empty seed list means this is the
/// first/bootstrap node.
fn cluster_params_from_config(
    config: &NodeConfig,
) -> anyhow::Result<reliaburger::cluster::runtime::ClusterParams> {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use anyhow::Context;
    use reliaburger::sesame::bootstrap;

    let ip = advertised_ip(config).unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let gossip_addr = SocketAddr::new(ip, config.cluster.gossip_port);

    let seeds = resolve_join_seeds(&config.cluster.join)?;

    let node_name = config
        .node
        .name
        .clone()
        .unwrap_or_else(|| format!("node-{}", config.cluster.gossip_port));

    // Load security material if the config points at it. A node told to load
    // secrets that are missing, malformed, or world-readable fails loudly here
    // rather than silently booting without CA material.
    let wrapping_ikm = config
        .security
        .master_key_path
        .as_deref()
        .map(|path| {
            bootstrap::load_master_key(path)
                .with_context(|| format!("failed to load master key from {}", path.display()))
        })
        .transpose()?;
    let bootstrap_security_state = config
        .security
        .bootstrap_path
        .as_deref()
        .map(|path| {
            bootstrap::load_bootstrap_state(path)
                .map(Box::new)
                .with_context(|| {
                    format!("failed to load security bootstrap from {}", path.display())
                })
        })
        .transpose()?;

    // Only feed the identity into the runtime when mTLS is actually
    // requested. Otherwise a node that merely has an identity on disk would
    // silently run mTLS transports while the mode-matrix warning says it is
    // plaintext. The identity is still loaded separately for that warning.
    let identity = if config.security.require_mtls {
        load_node_identity(config)?
    } else {
        None
    };

    if let Some(identity) = &identity
        && identity.snapshot().node_id != node_name
    {
        anyhow::bail!(
            "configured node name differs from its certificate identity; fresh enrolment is required"
        );
    }

    Ok(reliaburger::cluster::runtime::ClusterParams {
        node_name,
        gossip_addr,
        raft_port: config.cluster.raft_port,
        reporting_port: config.cluster.reporting_port,
        // The CLI can override the API listen port; main() re-sets this
        // after parsing `--listen`, before the runtime starts.
        api_port: 9117,
        reporting_config: config.reporting_tree.clone(),
        seeds,
        wrapping_ikm,
        bootstrap_security_state,
        bootstrap_council_size: config.cluster.council_size,
        data_dir: config.storage.data.clone(),
        // The MayoStore doesn't exist yet when params are built; the
        // caller sets it before starting the runtime.
        mayo: None,
        // Clamp to ≥1s: a zero period makes `tokio::time::interval` panic (OBS4).
        rollup_interval: std::time::Duration::from_secs(config.metrics.rollup_interval_secs.max(1)),
        identity,
        backup: config.cluster.backup.clone(),
        labels: config.node.labels.clone(),
        // Wired in by the caller (run) once the disk-pressure channel exists.
        self_disk_pressured_rx: None,
        job_capabilities_rx: None,
        ingress: config.ingress.enabled,
        readiness: None,
        recovery_probe_window: config
            .cluster
            .recovery_probe_window_secs
            .map(std::time::Duration::from_secs),
        council_size_cap: None,
    })
}

/// Assemble Pickle's live listener, membership and catalogue evidence.
/// `self_id` always counts as live: this node's own copies can answer.
/// `needs_mtls` says the cluster is plaintext, so the registry can't forward.
/// `api_listen_mismatch` says the API listener misses the advertise address,
/// so replication can't reach this node's own API either (#3032).
#[allow(clippy::too_many_arguments)]
async fn current_registry_capability(
    bind: reliaburger::pickle::capability::RegistryBindPlan,
    tls: bool,
    needs_mtls: bool,
    api_listen_mismatch: Option<reliaburger::pickle::capability::ApiListenMismatch>,
    p2p_enabled: bool,
    redundancy_target: u32,
    membership: Option<
        &tokio::sync::watch::Receiver<Vec<reliaburger::mustard::membership::MembershipSnapshot>>,
    >,
    council: Option<&Arc<reliaburger::council::CouncilNode>>,
    catalog: &Arc<RwLock<ManifestCatalog>>,
    self_id: u64,
) -> reliaburger::pickle::capability::RegistryCapabilityEvidence {
    let live_nodes = match membership {
        Some(receiver) => {
            reliaburger::cluster::identity::live_registry_nodes(&receiver.borrow(), self_id)
        }
        None => std::collections::BTreeSet::from([self_id]),
    };
    let authoritative;
    let local;
    let catalog: &reliaburger::pickle::types::ManifestCatalog = if let Some(council) = council {
        authoritative = council.manifest_catalog().await;
        &authoritative
    } else {
        local = catalog.read().await;
        &local
    };
    reliaburger::pickle::capability::RegistryCapabilityEvidence {
        needs_mtls,
        api_listen_mismatch,
        ..reliaburger::pickle::capability::registry_capability_evidence(
            bind,
            true,
            tls,
            p2p_enabled,
            redundancy_target,
            &live_nodes,
            catalog,
        )
    }
}

/// The directory this node reads/writes its identity from: the configured
/// `[security] identity_dir`, or `{storage.data}/identity` by default.
fn node_identity_dir(config: &NodeConfig) -> std::path::PathBuf {
    config
        .security
        .identity_dir
        .clone()
        .unwrap_or_else(|| reliaburger::sesame::identity_store::identity_dir(&config.storage.data))
}

/// Load this node's mTLS identity from disk, if one has been installed.
fn load_node_identity(
    config: &NodeConfig,
) -> anyhow::Result<Option<reliaburger::sesame::credentials::LiveNodeIdentity>> {
    use anyhow::Context;
    let dir = node_identity_dir(config);
    let identity = reliaburger::sesame::identity_store::load(&dir)
        .with_context(|| format!("failed to load node identity from {}", dir.display()))?;
    identity
        .map(|_| {
            reliaburger::sesame::credentials::LiveNodeIdentity::load(&dir).with_context(|| {
                format!("failed to load live node identity from {}", dir.display())
            })
        })
        .transpose()
}

/// Stable archive ownership must survive a node restart without depending on
/// its human label or local path. Enrolled nodes use their cluster trust root
/// and certificate node ID. Plaintext nodes persist an opaque owner alongside
/// their state; restoring a remote archive also requires restoring this file.
fn configured_metrics_archive_owner(config: &NodeConfig) -> anyhow::Result<String> {
    if config.metrics.object_store_url.is_empty() {
        return Ok(String::new());
    }
    metrics_archive_owner(config, &config.storage.data)
}

fn metrics_archive_owner(
    config: &NodeConfig,
    data_base: &std::path::Path,
) -> anyhow::Result<String> {
    use anyhow::Context;
    use sha2::{Digest, Sha256};
    use std::io::Write;
    if let Some(live) = load_node_identity(config)? {
        let identity = live.snapshot();
        return Ok(format!(
            "tls:{}:{}",
            hex::encode(Sha256::digest(&identity.root_ca_der)),
            identity.node_id
        ));
    }
    let path = data_base.join("metrics-archive-owner");
    std::fs::create_dir_all(data_base)
        .with_context(|| format!("create archive owner directory {}", data_base.display()))?;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut file) => {
            let owner = format!("{:032x}", rand::random::<u128>());
            file.write_all(owner.as_bytes())?;
            file.sync_all()?;
            std::fs::File::open(data_base)?.sync_all()?;
            Ok(format!("plain:{owner}"))
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let owner = std::fs::read_to_string(&path)
                .with_context(|| format!("read archive owner {}", path.display()))?;
            if owner.len() != 32 || !owner.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                anyhow::bail!(
                    "invalid metrics archive owner in {}; restore the node state backup",
                    path.display()
                );
            }
            std::fs::File::open(&path)?.sync_all()?;
            std::fs::File::open(data_base)?.sync_all()?;
            Ok(format!("plain:{owner}"))
        }
        Err(error) => {
            Err(error).with_context(|| format!("persist archive owner {}", path.display()))
        }
    }
}

/// Enforce the `require_mtls` mode matrix before the cluster starts.
///
/// With `require_mtls` set and no identity on disk, the node cannot speak the
/// internal transports, so it refuses to start. The message differs by role:
/// a bootstrap node (no seeds) needs `relish init`; a joiner (seeds set) needs
/// `relish join` and a restart.
fn enforce_mtls_mode(
    config: &NodeConfig,
    params: &reliaburger::cluster::runtime::ClusterParams,
) -> anyhow::Result<()> {
    if !config.security.require_mtls || params.identity.is_some() {
        return Ok(());
    }
    let dir = node_identity_dir(config).display().to_string();
    if params.seeds.is_empty() {
        anyhow::bail!(
            "[security] require_mtls is set but no identity was found at {dir}: \
             run `relish init` on the bootstrap node first"
        );
    }
    anyhow::bail!(
        "[security] require_mtls is set but this node has no identity yet at {dir}: \
         run `relish join --token <token> --node-id {} --ca-fingerprint <root-ca-fingerprint> <member-api-url>` to enrol, then restart bun",
        params.node_name
    );
}

/// Fail closed on unauthenticated cluster transports (C7).
///
/// With `require_mtls` off, gossip carries no HMAC and the Raft/reporting
/// listeners are plaintext. On a routable advertise address any host that can
/// reach those ports could inject Raft RPCs, forge state reports, or gossip a
/// poison leader hint. Loopback-only plaintext clusters (single-host dev) are
/// safe; a routable plaintext cluster must be an explicit, acknowledged choice
/// rather than the silent default of an omitted `[security]` section.
fn enforce_cluster_transport_security(
    config: &NodeConfig,
    params: &reliaburger::cluster::runtime::ClusterParams,
) -> anyhow::Result<()> {
    // mTLS (identity present) or an explicit acknowledgement both permit start.
    if config.security.require_mtls || config.security.allow_insecure_cluster {
        return Ok(());
    }
    let ip = params.gossip_addr.ip();
    if ip.is_loopback() {
        return Ok(());
    }
    anyhow::bail!(
        "refusing to bind unauthenticated cluster transports on routable address {ip}: \
         [security] require_mtls is false, so gossip, Raft and reporting would run in the clear \
         and any host reaching these ports could poison consensus. Enable mTLS (`relish init`), \
         advertise a loopback address for single-host testing, or set \
         [security] allow_insecure_cluster = true to accept plaintext on this network."
    );
}

/// Schedulable node capacity: system totals minus the `[resources]`
/// reservation. Read once at startup.
fn node_capacity(config: &NodeConfig) -> (u32, u32) {
    use reliaburger::config::types::{parse_byte_size, parse_cpu_millicores};

    let system = sysinfo::System::new_all();
    let total_cpu_millicores = (system.cpus().len() as u64) * 1000;
    let total_memory_mb = system.total_memory() / (1024 * 1024);

    let reserved_cpu = parse_cpu_millicores(&config.resources.reserved_cpu).unwrap_or(0);
    let reserved_memory_mb =
        parse_byte_size(&config.resources.reserved_memory).unwrap_or(0) / (1024 * 1024);

    (
        total_cpu_millicores.saturating_sub(reserved_cpu) as u32,
        total_memory_mb.saturating_sub(reserved_memory_mb) as u32,
    )
}

/// How often the security refresh runs when nothing wakes it sooner: the
/// leader's view for a node with no Raft seat, the CRL and the trust set.
const SECURITY_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// How long shutdown waits for the rollup flush task's final flush. A
/// flush is one Parquet file and two fsyncs; this only stops a wedged disk
/// from hanging shutdown.
const FINAL_ROLLUP_FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long shutdown waits, after the agent has stopped, for the council's
/// stop: Raft's shutdown, then one pointer write and its fsync (#3017). The
/// stop began with the agent's, so this is extra time only on a slow disk;
/// it only stops a wedged one from hanging shutdown.
const COUNCIL_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Wait for the next security refresh: the tick, or a change to the API
/// tokens this node's replica applied, whichever comes first. Before the
/// wake-up, a token created on the leader was refused here as "invalid
/// token" for up to one interval. A closed channel leaves only the tick:
/// `select!` skips a branch whose pattern doesn't match, so it can't spin.
async fn next_security_refresh(
    ticker: &mut tokio::time::Interval,
    token_updates: &mut tokio::sync::watch::Receiver<Vec<reliaburger::sesame::types::ApiToken>>,
) {
    tokio::select! {
        _ = ticker.tick() => {}
        Ok(()) = token_updates.changed() => {}
    }
}

/// Overwrite the auth token store with the current API tokens from Raft.
///
/// Called on startup, whenever the replica's tokens change, and every few
/// seconds, so a token created via `relish token create` reaches this node
/// without restarting the agent. The node that answered a create, rotate or
/// revoke has already changed its store itself.
async fn refresh_token_store(
    store: &reliaburger::sesame::auth::TokenStore,
    council: &reliaburger::council::CouncilNode,
) {
    let seen = store.read().await.clone();
    let tokens = council.api_tokens().await;
    replace_tokens_unless_changed(store, &seen, tokens).await;
}

/// For a node with no Raft seat, fetch the leader's view of the security
/// state, so the token, CRL and trust refreshes have something to read
/// (#1477). A node whose replica holds the state does nothing. A failure
/// keeps the last view, as a follower that can't reach quorum keeps its
/// replica, and is logged once until it changes.
async fn refresh_leader_security_view(
    council: &reliaburger::council::CouncilNode,
    client: Option<&reliaburger::sesame::security_view::SecurityViewClient>,
    directory: Option<
        &tokio::sync::watch::Receiver<reliaburger::mustard::directory::NodeDirectory>,
    >,
    last_error: &mut Option<String>,
) {
    let (Some(client), Some(directory)) = (client, directory) else {
        return;
    };
    if council.holds_security_state().await {
        return;
    }
    let metrics = council.metrics();
    let leader = reliaburger::cluster::directory::leader_api_target(Some(&metrics), directory);
    let result = match leader {
        Some((leader, address)) => client.fetch(council, &leader.0, address).await,
        None => Err("no council leader is known yet".to_string()),
    };
    match result {
        Ok(view) => {
            council.adopt_leader_security_view(view).await;
            if last_error.take().is_some() {
                reliaburger::diag_stdout!("bun: fetched the leader's security view");
            }
        }
        Err(error) => {
            if last_error.as_ref() != Some(&error) {
                reliaburger::diag!(
                    "bun: no Raft seat, and the leader's security view is unavailable \
                     (keeping the last one): {error}"
                );
                *last_error = Some(error);
            }
        }
    }
}

/// Replace the store's tokens, unless the store no longer holds `seen`, what
/// it held before `tokens` was read from the replica.
///
/// A handler that changed the store in between has newer news than `tokens`,
/// and writing them over it could put a revoked token back for five seconds,
/// so this tick does nothing and the next one catches up. Comparing here
/// avoids holding the store's write lock across the replica read, which waits
/// for Raft's apply and snapshot builds, with every authenticated request
/// queued behind it.
async fn replace_tokens_unless_changed(
    store: &reliaburger::sesame::auth::TokenStore,
    seen: &[reliaburger::sesame::types::ApiToken],
    tokens: Vec<reliaburger::sesame::types::ApiToken>,
) {
    let mut current = store.write().await;
    if current.as_slice() == seen {
        *current = tokens;
    }
}

/// Reserve a port without accepting connections during cluster bootstrap.
async fn reserve_api_socket(listen: &str) -> anyhow::Result<tokio::net::TcpSocket> {
    let addresses = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::net::lookup_host(listen),
    )
    .await
    .context("timed out resolving Bun API address")??;
    let mut last_error = std::io::Error::other("no addresses resolved");
    for address in addresses {
        let socket = if address.is_ipv4() {
            tokio::net::TcpSocket::new_v4()?
        } else {
            tokio::net::TcpSocket::new_v6()?
        };
        // Reuse lets a restart rebind a fixed port past TIME_WAIT. With port
        // zero it also lets Linux pick an ephemeral port another reuse socket
        // holds, and the later listen() fails with EADDRINUSE.
        socket.set_reuseaddr(address.port() != 0)?;
        match socket.bind(address) {
            Ok(()) => return Ok(socket),
            Err(error) => last_error = error,
        }
    }
    Err(last_error).with_context(|| format!("failed to bind Bun API on {listen}"))
}

/// Bind Pickle's registry listener.
///
/// A taken port must say which listener and address it was: a bare
/// "Address already in use" left a failed upgrade boot with nothing to go on
/// (#3080).
async fn bind_registry_listener(
    address: std::net::SocketAddr,
) -> anyhow::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind(address)
        .await
        .with_context(|| format!("failed to bind the Pickle registry on {address}"))
}

/// Keep the public listener closed while a joining node receives Raft credentials.
async fn await_api_credentials(
    store: &reliaburger::sesame::auth::TokenStore,
    listen: &str,
    deadline: std::time::Duration,
) -> anyhow::Result<()> {
    if !store.read().await.is_empty() || refuse_open_non_loopback_bind(listen).is_ok() {
        return Ok(());
    }
    reliaburger::diag_stdout!(
        "bun: waiting for replicated API credentials before opening {listen}"
    );
    tokio::time::timeout(deadline, async {
        loop {
            if !store.read().await.is_empty() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .context("timed out waiting for replicated API credentials; public listener remains closed")
}

/// Refuse to bind a token-less (wide-open) API beyond literal loopback (AUTH3).
///
/// During bootstrap, only an IP-literal loopback address is unambiguously safe.
/// Hostnames are rejected too: resolving one here and binding it later creates
/// a time-of-check/time-of-use gap, and accepting an unresolved name was the
/// standalone-mode authentication bypass this guard exists to prevent.
fn refuse_open_non_loopback_bind(listen: &str) -> anyhow::Result<()> {
    let address = listen.parse::<std::net::SocketAddr>().map_err(|_| {
        anyhow::anyhow!(
            "refusing API listener {listen:?} while the API has an empty token store: \
             bootstrap requires an IP-literal loopback address such as 127.0.0.1:9117 \
             or [::1]:9117; hostnames aren't accepted because their resolution can change"
        )
    })?;
    if address.ip().is_loopback() {
        return Ok(());
    }
    anyhow::bail!(
        "refusing API listener {address} while the API has an empty token store: \
         bootstrap requires an IP-literal loopback address such as 127.0.0.1:9117 \
         or [::1]:9117; initialise an authenticated cluster and create the first \
         admin token before using a non-loopback --listen address"
    )
}

/// Copy the CRL and the trust set from the council's state into the
/// verifiers, the security refresh's job on every tick (F04 R2).
///
/// The CRL goes into the shared handle every verifier reads. The trust set
/// goes into the live identity, which persists it and publishes it to every
/// listener and client built from it. A failure keeps the old trust set and
/// is logged once until it changes, not every five seconds.
async fn refresh_crl_and_trust(
    council: &reliaburger::council::CouncilNode,
    crl: Option<&reliaburger::sesame::mtls::CrlHandle>,
    identity: Option<&reliaburger::sesame::credentials::LiveNodeIdentity>,
    last_error: &mut Option<String>,
) {
    let state = council.security_state().await;
    if let Some(crl) = crl {
        crl.update(state.crl.clone());
    }
    let Some(identity) = identity else {
        return;
    };
    match identity.adopt_council_trust(&state).await {
        Ok(true) => {
            let trust = identity.snapshot();
            reliaburger::diag_stdout!(
                "bun: installed the council's trust set: {} Node CA(s), {} root(s)",
                trust.trust.node_cas.len(),
                trust.trust.roots.len()
            );
            *last_error = None;
        }
        Ok(false) => *last_error = None,
        Err(error) => {
            let error = error.to_string();
            if last_error.as_ref() != Some(&error) {
                reliaburger::diag!("bun: WARNING: keeping the current trust set: {error}");
                *last_error = Some(error);
            }
        }
    }
}

/// Build the ingress TLS cert resolver from the cluster Ingress CA (M8).
///
/// Returns `None` — falling back to a self-signed `localhost` cert — when the
/// Ingress CA or the wrapping IKM is unavailable, or reconstruction fails. A
/// warning is logged so the operator knows `tls = "cluster"` routes are not
/// yet cluster-signed.
///
/// `lifetime` is this node's ingress leaf lifetime: 90 days unless
/// `[security] leaf_lifetime_override_secs` shortens it. Each node mints its
/// own ingress leaves, so its own config decides.
async fn build_ingress_cert_resolver(
    council: &std::sync::Arc<reliaburger::council::CouncilNode>,
    routing_table: std::sync::Arc<tokio::sync::RwLock<reliaburger::wrapper::routing::RoutingTable>>,
    lifetime: std::time::Duration,
) -> Option<std::sync::Arc<dyn rustls::server::ResolvesServerCert>> {
    use reliaburger::sesame::types::CaRole;

    let ikm = council.wrapping_ikm()?;
    let state = council.security_state().await;
    let ingress_ca = state.active_ca(CaRole::Ingress)?;
    let (keypair, params) = match reliaburger::sesame::ca::ca_signing_material(ingress_ca, ikm) {
        Ok(material) => material,
        Err(e) => {
            reliaburger::diag!(
                "bun: WARNING: could not load the Ingress CA ({e}); \
                 `tls = \"cluster\"` routes will use a self-signed cert"
            );
            return None;
        }
    };
    let (default_cert, default_key) =
        reliaburger::wrapper::tls::generate_self_signed_cert().ok()?;
    match reliaburger::wrapper::tls::IngressCertResolver::new(
        keypair,
        params,
        rustls::pki_types::CertificateDer::from(ingress_ca.certificate_der.clone()),
        lifetime,
        routing_table.read().await.certificate_modes(),
        vec![default_cert],
        default_key,
    ) {
        Ok(resolver) => Some(std::sync::Arc::new(resolver)),
        Err(e) => {
            reliaburger::diag!("bun: WARNING: could not build the ingress cert resolver ({e})");
            None
        }
    }
}

/// Rebuild the ingress resolver when the active Ingress CA changes, so
/// `tls = "cluster"` routes mint their next leaf from the new CA without a
/// restart (F04 R2). Checks on the security refresh's five-second cadence.
async fn reload_ingress_resolver_on_ca_change(
    council: std::sync::Arc<reliaburger::council::CouncilNode>,
    routing_table: std::sync::Arc<tokio::sync::RwLock<reliaburger::wrapper::routing::RoutingTable>>,
    lifetime: std::time::Duration,
    resolver: std::sync::Arc<reliaburger::wrapper::tls::ReloadableCertResolver>,
    mut serial: Option<reliaburger::sesame::types::SerialNumber>,
    shutdown: tokio_util::sync::CancellationToken,
) {
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(5));
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = ticker.tick() => {}
        }
        let active = council
            .security_state()
            .await
            .active_ca(reliaburger::sesame::types::CaRole::Ingress)
            .map(|ca| ca.serial);
        if active == serial {
            continue;
        }
        // Remember the serial whether or not the rebuild works: a failure is
        // logged by the builder, and retrying every tick would only repeat it.
        serial = active;
        if let Some(inner) =
            build_ingress_cert_resolver(&council, routing_table.clone(), lifetime).await
        {
            resolver.replace(inner);
            reliaburger::diag_stdout!(
                "bun: ingress now signs `tls = \"cluster\"` leaves with the rotated Ingress CA"
            );
        }
    }
}

/// Run the built-in test workload until interrupted.
async fn run_testapp(
    mode: &str,
    port: u16,
    count: u32,
    delay_ms: u64,
    alloc_mib: usize,
) -> anyhow::Result<()> {
    reliaburger::bun::testapp::run_until_interrupted(mode, port, count, delay_ms, alloc_mib)
        .await
        .map_err(|e| anyhow::anyhow!(e))
}

fn main() -> anyhow::Result<()> {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            // A flag the new release renamed or removed stops it right here,
            // so a fresh self-upgrade counts this boot first (#2415). Help
            // and version output are not boots.
            if error.use_stderr() {
                count_upgrade_boot(&std::env::args().collect::<Vec<_>>());
            }
            error.exit()
        }
    };
    if cli.compatibility {
        // The version too, so an upgrade can check a binary is the release
        // it's labelled as (#2403).
        let version = std::env::current_exe()
            .map(|exe| reliaburger::upgrade::resolve_running_version(&exe))
            .unwrap_or_else(|_| reliaburger::upgrade::version::compiled_version());
        reliaburger::diag_stdout!(
            "{}",
            serde_json::to_string(&reliaburger::upgrade::CompatibilityAnswer::this_binary(
                version
            ))?
        );
        return Ok(());
    }

    match &cli.command {
        Some(Command::ProcessOwner {
            directory,
            generation,
            detach,
            writer_lease_ns,
            writer_lease_epoch,
            writer_lease_recovery_epoch,
            writer_lease_cgroup,
        }) => {
            let writer_lease =
                writer_lease_epoch
                    .zip(*writer_lease_ns)
                    .map(
                        |(epoch, expires_ns)| reliaburger::moves::writer_lease::LeasedStart {
                            lease: reliaburger::moves::writer_lease::WriterLease {
                                epoch,
                                expires_ns,
                                recovery_epoch: *writer_lease_recovery_epoch,
                            },
                            cgroup: writer_lease_cgroup.clone(),
                        },
                    );
            if *detach {
                return reliaburger::grill::process_owner::launch_detached_owner(
                    directory,
                    generation,
                    writer_lease,
                )
                .map_err(Into::into);
            }
            return reliaburger::grill::process_owner::run_owner_generation(
                directory,
                generation,
                writer_lease,
            )
            .map_err(Into::into);
        }
        // Operator steps on a stopped node: no runtime, no agent.
        Some(Command::Retire { data }) => {
            return retire_kernel_policy(
                cli.config.as_deref(),
                data.as_deref(),
                &mut std::io::stdout(),
            );
        }
        Some(Command::Cleanup {
            orphans: _,
            yes,
            pin_directory,
        }) => {
            use reliaburger::onion::kernel_owners;
            use std::io::IsTerminal;
            let host = CleanupHost {
                bpffs: std::path::Path::new(kernel_owners::BPFFS_ROOT),
                prefix: kernel_owners::PIN_PREFIX,
                records: std::path::Path::new(kernel_owners::RECORD_DIRECTORY),
                only: pin_directory.as_deref(),
                terminal: std::io::stdin().is_terminal(),
            };
            return cleanup_orphaned_pins(
                &host,
                *yes,
                &mut std::io::stdin().lock(),
                &mut std::io::stdout(),
            );
        }
        Some(Command::ProcessExecutionGate { directory }) => {
            return reliaburger::grill::process_owner::run_execution_gate(directory)
                .map_err(Into::into);
        }
        #[cfg(target_os = "linux")]
        Some(Command::RootlessNetwork {
            launcher,
            container_pid,
            api_socket,
        }) => {
            return reliaburger::grill::rootless::run_owned_helper(
                launcher,
                *container_pid,
                api_socket,
            )
            .map_err(Into::into);
        }
        #[cfg(target_os = "linux")]
        Some(Command::RootlessNetworkGate {
            directory,
            instance,
        }) => {
            return reliaburger::grill::rootless::run_network_hook(directory, instance)
                .map_err(Into::into);
        }
        _ => {}
    }

    // The helper must not construct Tokio's multi-thread runtime: those
    // threads would join the pressure cgroup too and blur ownership. Handle
    // this internal mode synchronously, then build the normal agent runtime.
    if let Some(Command::NodePressureHelper {
        cgroup,
        parent_pid,
        parent_tid,
        memory_percentage,
        cpu_workers,
    }) = &cli.command
    {
        return reliaburger::smoker::node_pressure::run_helper(
            cgroup,
            *parent_pid,
            *parent_tid,
            *memory_percentage,
            *cpu_workers,
        )
        .map_err(anyhow::Error::msg);
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    limit_malloc_arenas();
    // From here on, diagnostics go through a writer thread, so a slow
    // stderr can't hold a runtime worker (#2592).
    if let Err(error) = reliaburger::diag::start() {
        eprintln!("bun: warning: diagnostics write directly to stderr: {error}");
    }
    // A page of Bun's code that isn't in memory holds whichever worker runs
    // it next (#2726). The lock reads all of it in on a thread of its own,
    // started before any worker, so startup doesn't wait for the disk.
    // Only the node agent: the testapp and appliance steps have no loop.
    // node.toml can turn it off (#2757); run_agent reads the file again
    // below and refuses one that doesn't parse.
    if cli.command.is_none() {
        let wanted = reliaburger::bun::resident_code::wanted_by(cli.config.as_deref());
        reliaburger::bun::resident_code::keep_code_resident(wanted);
    }
    let runtime = reliaburger::bun::runtime_threads::agent_runtime()
        .map_err(|error| anyhow::anyhow!("failed to construct Tokio runtime: {error}"))?;
    let result = runtime.block_on(run_agent(cli));
    // Bounded: a wedged blocking task mustn't keep a Bun that has taken
    // SIGTERM running for good (#3017). The tasks the runtime stops on its
    // way down may still print.
    let patience = reliaburger::bun::runtime_threads::SHUTDOWN_PATIENCE;
    if reliaburger::bun::runtime_threads::shut_down(runtime, patience) {
        reliaburger::diag!(
            "bun: blocking work was still running {patience:?} after the agent stopped; \
             exiting without it"
        );
    }
    reliaburger::diag::flush(reliaburger::diag::FLUSH_PATIENCE);
    result
}

/// Start the agent loop's stall watchdog, unless `threshold_ms` is 0. A
/// watchdog that can't start is reported and Bun runs without it.
fn start_loop_watchdog(
    loop_meter: &reliaburger::bun::loop_meter::LoopTurnMeter,
    threshold_ms: u64,
) -> Option<reliaburger::bun::loop_watchdog::LoopWatchdog> {
    use reliaburger::bun::loop_watchdog::{LoopWatchdog, WatchdogSettings};
    if threshold_ms == 0 {
        return None;
    }
    let settings = WatchdogSettings::with_threshold(std::time::Duration::from_millis(threshold_ms));
    match LoopWatchdog::spawn_to_stderr(loop_meter.heartbeat(), settings) {
        Ok(watchdog) => Some(watchdog),
        Err(error) => {
            reliaburger::diag!("bun: agent loop stall watchdog not started: {error}");
            None
        }
    }
}

/// Cap glibc's malloc arenas before the runtime starts its threads.
///
/// glibc hands busy threads their own arena (up to eight per core) and keeps
/// freed memory in each one. On a busy job node that held Bun's resident
/// memory at 600 to 770 MiB, while live data was under 200 MiB: with two
/// arenas, the same five-minute host-job run ended at about 190 MiB and ran
/// as many jobs. An operator's own `MALLOC_ARENA_MAX` still wins.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn limit_malloc_arenas() {
    if std::env::var_os("MALLOC_ARENA_MAX").is_some() {
        return;
    }
    // SAFETY: mallopt only tunes the allocator, and runs here before Bun
    // starts any other thread. A value glibc rejects is reported by the return
    // value, which we can ignore: the default arenas simply stay in place.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
}

/// Resolve the configured `cluster.join` seeds to socket addresses.
///
/// Each entry is resolved with `tokio::net::lookup_host`, so both IP literals
/// (`10.0.1.5:9100`) and `hostname:port` forms work — the old code parsed only
/// `SocketAddr`, so a hostname seed was silently dropped. If seeds were
/// configured but none resolved, this errors rather than letting the node fall
/// back to bootstrapping a brand-new cluster (H4): a typo or transient DNS
/// failure must fail loudly, not quietly split-brain.
fn resolve_join_seeds(join: &[String]) -> anyhow::Result<Vec<std::net::SocketAddr>> {
    use std::net::ToSocketAddrs;
    let mut seeds = Vec::new();
    for entry in join {
        match entry.to_socket_addrs() {
            Ok(addrs) => seeds.extend(addrs),
            Err(error) => {
                reliaburger::diag!("warning: cluster.join seed {entry:?} did not resolve: {error}");
            }
        }
    }
    if !join.is_empty() && seeds.is_empty() {
        anyhow::bail!(
            "cluster.join lists {} seed(s) but none resolved to an address; \
             refusing to bootstrap a new cluster — check the addresses and DNS",
            join.len()
        );
    }
    Ok(seeds)
}

async fn prepare_storage_directory(
    configured: &std::path::Path,
    fallback: &std::path::Path,
    label: &str,
) -> anyhow::Result<PathBuf> {
    match tokio::fs::create_dir_all(configured).await {
        Ok(()) => Ok(configured.to_path_buf()),
        Err(primary_error) => {
            tokio::fs::create_dir_all(fallback).await.with_context(|| {
                format!(
                    "failed to create {label} directory {} ({primary_error}) or fallback {}",
                    configured.display(),
                    fallback.display()
                )
            })?;
            reliaburger::diag!(
                "bun: using fallback {label} store at {} (cannot create {}: {primary_error})",
                fallback.display(),
                configured.display()
            );
            Ok(fallback.to_path_buf())
        }
    }
}

async fn storage_directory(configured: &std::path::Path, label: &str) -> anyhow::Result<PathBuf> {
    let fallback = dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp/reliaburger"))
        .join("reliaburger")
        .join(label);
    prepare_storage_directory(configured, &fallback, label).await
}

/// `bun retire`: remove this node's pinned eBPF hooks and maps (#3033).
///
/// Claims `<data>/kernel-policy` (a running Bun holds it, so this refuses
/// rather than pull hooks from under one), unpins every link and map through
/// the same retirement the kernel tests cover, removes the owner record and
/// the then-empty pin directory. Without `--config` the cgroup comes from
/// the ownership manifest, so `--data` alone works on any node.
fn retire_kernel_policy(
    config: Option<&std::path::Path>,
    data: Option<&std::path::Path>,
    out: &mut dyn std::io::Write,
) -> anyhow::Result<()> {
    use reliaburger::onion::kernel_owners;
    let loaded = match config {
        Some(path) => Some(
            NodeConfig::from_file(path)
                .map_err(|e| anyhow::anyhow!("failed to load config: {e}"))?,
        ),
        None => None,
    };
    let configured_data = loaded
        .as_ref()
        .map(|config| config.storage.data.clone())
        .unwrap_or_else(|| NodeConfig::default().storage.data);
    let data = data.unwrap_or(&configured_data);
    let state = data.join("kernel-policy");
    if !state.try_exists()? {
        writeln!(
            out,
            "bun: {} holds no kernel policy; nothing to retire",
            data.display()
        )?;
        return Ok(());
    }
    let data = std::fs::canonicalize(data)
        .with_context(|| format!("cannot resolve {}", data.display()))?;
    let state = data.join("kernel-policy");
    if kernel_owners::owner_lock_held(&state)
        .with_context(|| format!("cannot check who holds {}", state.display()))?
    {
        anyhow::bail!(
            "a running Bun holds {}; stop it first (systemctl stop reliaburger)",
            data.display()
        );
    }
    let cgroup = match &loaded {
        Some(config) => config.ebpf.cgroup_path.clone(),
        None => kernel_owners::recorded_cgroup(&state)
            .with_context(|| format!("cannot read the cgroup from {}", state.display()))?,
    };
    let pins = kernel_owners::pin_directory_for(&data);
    retire_pins(&cgroup, &state, &pins)?;
    writeln!(
        out,
        "bun: retired the eBPF hooks and maps of {} ({}); delete the data directory next",
        data.display(),
        pins.display()
    )?;
    Ok(())
}

#[cfg(all(feature = "ebpf", target_os = "linux"))]
fn retire_pins(
    cgroup: &std::path::Path,
    state: &std::path::Path,
    pins: &std::path::Path,
) -> anyhow::Result<()> {
    use reliaburger::onion::ebpf::loader::OnionEbpf;
    let retired = OnionEbpf::retire_owned_state(cgroup, state, pins).map_err(|error| {
        anyhow::anyhow!(
            "cannot retire the kernel policy in {}: {error}",
            state.display()
        )
    });
    finish_retirement(retired, state, pins)
}

/// Remove the empty pin directory once retirement has unpinned everything:
/// when it succeeded, or when it failed only after the manifest said
/// `Retired` (removing the owner record). Any other failure leaves it, so a
/// Bun that started in between keeps the directory it's about to pin into
/// (#3055).
#[cfg_attr(not(all(feature = "ebpf", target_os = "linux")), allow(dead_code))]
fn finish_retirement(
    retired: anyhow::Result<()>,
    state: &std::path::Path,
    pins: &std::path::Path,
) -> anyhow::Result<()> {
    if retired.is_ok() || reliaburger::onion::kernel_owners::retirement_finished(state) {
        let removed = match std::fs::remove_dir(pins) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        };
        retired?;
        return removed.with_context(|| format!("cannot remove {}", pins.display()));
    }
    retired
}

#[cfg(not(all(feature = "ebpf", target_os = "linux")))]
fn retire_pins(
    _cgroup: &std::path::Path,
    state: &std::path::Path,
    _pins: &std::path::Path,
) -> anyhow::Result<()> {
    anyhow::bail!(
        "{} holds kernel policy, and this bun has no Linux eBPF support to retire it",
        state.display()
    )
}

/// Where `bun cleanup` looks, and who answers its question.
struct CleanupHost<'a> {
    /// The BPF filesystem, and the prefix of Bun's pin directories in it.
    bpffs: &'a std::path::Path,
    prefix: &'a str,
    /// The owner record directory.
    records: &'a std::path::Path,
    /// Only this pin directory (hidden `--pin-directory`): a test cleans up
    /// its own pins without sweeping its neighbours'.
    only: Option<&'a std::path::Path>,
    /// Whether stdin is a terminal someone can answer on.
    terminal: bool,
}

/// `bun cleanup --orphans`: list every Bun pin directory on this host with
/// its owner, and remove the orphaned ones (#3033).
fn cleanup_orphaned_pins(
    host: &CleanupHost<'_>,
    confirmed: bool,
    input: &mut dyn std::io::BufRead,
    out: &mut dyn std::io::Write,
) -> anyhow::Result<()> {
    use reliaburger::onion::kernel_owners::{self, PinOwner};
    let directories = match host.only {
        Some(directory) => vec![directory.to_path_buf()],
        None => kernel_owners::list_pin_directories(host.bpffs, host.prefix)
            .context("cannot list the eBPF pin directories")?,
    };
    let found = kernel_owners::survey_directories(host.records, directories);
    if found.is_empty() {
        writeln!(out, "bun: no Reliaburger eBPF pins on this host")?;
        return Ok(());
    }
    for (directory, owner) in &found {
        writeln!(out, "{}  {owner}", directory.display())?;
        match owner {
            PinOwner::Unrecorded => writeln!(
                out,
                "    if no Bun on this host made these, remove them with: sudo rm -r {}",
                directory.display()
            )?,
            PinOwner::Unverifiable { data_directory } => writeln!(
                out,
                "    if {} is really gone, not just unmounted, remove these with: sudo rm -r {}",
                data_directory.display(),
                directory.display()
            )?,
            _ => {}
        }
    }
    let orphans: Vec<_> = found
        .iter()
        .filter(|(_, owner)| matches!(owner, PinOwner::Orphaned { .. }))
        .map(|(directory, _)| directory)
        .collect();
    if orphans.is_empty() {
        writeln!(out, "bun: no orphaned pins to remove")?;
        return Ok(());
    }
    if !confirmed {
        if !host.terminal {
            anyhow::bail!(
                "{} orphaned pin directories; rerun with --yes to remove them",
                orphans.len()
            );
        }
        write!(
            out,
            "Remove {} orphaned pin directories? [y/N] ",
            orphans.len()
        )?;
        out.flush()?;
        let mut answer = String::new();
        input.read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            writeln!(out, "bun: nothing removed")?;
            return Ok(());
        }
    }
    let mut failed = 0;
    for directory in orphans {
        // Checked again under the record's lock: a Bun may have started.
        match kernel_owners::remove_orphan(host.records, directory) {
            Ok(PinOwner::Orphaned { .. }) => writeln!(out, "removed {}", directory.display())?,
            Ok(owner) => writeln!(out, "kept {}  {owner}", directory.display())?,
            Err(error) => {
                failed += 1;
                writeln!(out, "cannot remove {}: {error}", directory.display())?;
            }
        }
    }
    if failed > 0 {
        anyhow::bail!("{failed} orphaned pin directories could not be removed");
    }
    Ok(())
}

/// Count this boot against an in-flight self-upgrade, and exec the previous
/// version if the new one has used up its attempts (#2415).
///
/// Runs before the config is read, so it needs nothing but the executable
/// and the command line. A failure here is reported and left to startup
/// recovery: never stop a boot over upgrade bookkeeping.
fn count_upgrade_boot(original_argv: &[String]) -> reliaburger::upgrade::manager::EarlyBoot {
    use reliaburger::upgrade::manager::{self, EarlyBoot};
    let Ok(exe_path) = std::env::current_exe() else {
        return EarlyBoot::Uncounted;
    };
    let running_version = reliaburger::upgrade::resolve_running_version(&exe_path);
    // BLOCKING-OK: startup, before the agent loop or any workload runs
    match manager::count_upgrade_boot(&exe_path, &running_version) {
        Ok(EarlyBoot::ExecPrevious { symlink }) => {
            // Only returns on error; on success the process is replaced.
            let error = manager::exec_symlink(&symlink, original_argv);
            reliaburger::diag!("bun: warning: cannot exec the previous version: {error}");
            EarlyBoot::Uncounted
        }
        Ok(early) => early,
        Err(error) => {
            reliaburger::diag!("bun: warning: cannot count this boot of an upgrade: {error}");
            EarlyBoot::Uncounted
        }
    }
}

/// Is there a `{exe}{suffix}` file next to the resolved executable? The
/// self-upgrade tests poison a version this way.
fn debug_sidecar_exists(exe_path: &std::path::Path, suffix: &str) -> bool {
    // BLOCKING-OK: startup, before the agent loop or any workload runs
    let Ok(resolved) = std::fs::canonicalize(exe_path) else {
        return false;
    };
    let mut name = resolved
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(suffix);
    resolved.with_file_name(name).exists()
}

async fn run_agent(cli: Cli) -> anyhow::Result<()> {
    // `bun testapp` never becomes an agent — it's the workload, not the
    // orchestrator. Handle it before any node config is touched.
    if let Some(Command::Testapp {
        mode,
        port,
        count,
        delay,
        alloc_mib,
    }) = &cli.command
    {
        return run_testapp(mode, *port, *count, *delay, *alloc_mib).await;
    }
    // The appliance's own steps, before (prepare) or beside (console) an agent.
    if let Some(Command::Appliance(command)) = &cli.command {
        let paths = reliaburger::appliance::Paths::system();
        return match command {
            ApplianceCommand::Prepare => reliaburger::appliance::prepare::run(&paths)
                .await
                .map(|_| ())
                .map_err(|e| anyhow::anyhow!("reliaburger: {e}")),
            ApplianceCommand::Console => reliaburger::appliance::console::run(&paths)
                .await
                .map_err(|e| anyhow::anyhow!("console: {e}")),
        };
    }

    // Catch SIGUSR2 first, before anything slow: its default action ends the
    // process, and an operator may send it as soon as Bun's pid exists
    // (#2946). The points themselves start once the shutdown token does.
    #[cfg(unix)]
    let malloc_point_requests = reliaburger::bun::malloc_trim::listen_for_points();

    // Resolve the running version from the real executable path (not argv[0]):
    // in debug builds a `.version` sidecar next to the binary can override it,
    // which is how self-upgrade integration tests fake old/new versions.
    let exe_path = std::env::current_exe()
        .map_err(|e| anyhow::anyhow!("failed to resolve current executable path: {e}"))?;
    let running_version = reliaburger::upgrade::resolve_running_version(&exe_path);
    reliaburger::diag_stdout!(
        "bun: reliaburger node agent {}",
        reliaburger::upgrade::version::describe(
            &running_version,
            reliaburger::upgrade::version::build_commit()
        )
    );
    // Count a fresh self-upgrade's boot before anything here can fail: a
    // release that can't read this node's config must still revert by
    // itself (#2415).
    let original_argv: Vec<String> = std::env::args().collect();
    let early_boot = count_upgrade_boot(&original_argv);

    // Debug-only test hook: a `{exe}.fail-early` sidecar makes this process
    // exit before it reads its config, as a release that rejects it would.
    // Release builds never contain this branch.
    if cfg!(debug_assertions) && debug_sidecar_exists(&exe_path, ".fail-early") {
        reliaburger::diag!("bun: fail-early sidecar present; exiting (test hook)");
        reliaburger::diag::exit(101);
    }

    // A rootless runc cluster is a contradiction between the command line
    // and the host, so refuse it before loading config or touching storage.
    // Refusing later left a state marker and upload lock behind, and Tokio's
    // shutdown then waited for the self-upgrade hash of Bun's own binary:
    // up to 16 s for a debug build on a loaded host (#813).
    #[cfg(target_os = "linux")]
    if cli.cluster {
        let rootless = reliaburger::grill::rootless::is_rootless();
        let runc_installed = rootless
            && cli.runtime == RuntimeChoice::Auto
            && matches!(detect_runtime().await, DetectedRuntime::Runc { .. });
        refuse_rootless_cluster(cli.runtime, rootless, runc_installed)?;
    }

    // Load node config
    let config = if let Some(ref path) = cli.config {
        NodeConfig::from_file(path).map_err(|e| anyhow::anyhow!("failed to load config: {e}"))?
    } else {
        NodeConfig::default()
    };

    // Create the store before any subsystem side effects. Standalone mode has
    // no council from which it could load an existing token, so its bootstrap
    // listener policy is already known and can fail immediately. Cluster mode
    // checks the same store after Raft security state has populated it below.
    let api_token_store = reliaburger::sesame::auth::new_token_store();
    if !cli.cluster {
        refuse_open_non_loopback_bind(&cli.listen)?;
    }

    // Validate the reconstruction thresholds and backup settings before we
    // build anything on top of them (12b.2 D21/CP12): a nonsensical coverage
    // or a zero backup interval must fail loudly at startup, not silently
    // misbehave later.
    config
        .reconstruction
        .validate()
        .map_err(|e| anyhow::anyhow!("invalid config: {e}"))?;
    config
        .cluster
        .backup
        .validate()
        .map_err(|e| anyhow::anyhow!("invalid config: {e}"))?;
    config
        .cluster
        .validate()
        .map_err(|e| anyhow::anyhow!("invalid config: {e}"))?;
    // A zero alert interval would panic `tokio::time::interval` at startup
    // (OBS4); reject it here with a clear message.
    config
        .alerts
        .validate()
        .map_err(|e| anyhow::anyhow!("invalid config: {e}"))?;
    config
        .ingress
        .validate()
        .map_err(|e| anyhow::anyhow!("invalid config: {e}"))?;
    // Whole-config validation (H1): absolute storage paths, a sane port range,
    // upgrade retention/boot budgets, reserved-resource parsing, the
    // dns-without-ebpf black hole, and zero-valued metric/log intervals. These
    // checks existed but were never run, so a bad value failed opaquely later.
    config.validate().map_err(|e| match &cli.config {
        Some(path) => anyhow::anyhow!("invalid config in {}: {e}", path.display()),
        None => anyhow::anyhow!("invalid config: {e}"),
    })?;
    // Log and metric caps must fit the disk they bound (#678).
    let data_filesystem =
        reliaburger::bun::disk_pressure::FilesystemUsage::of(&config.storage.data)
            .with_context(|| format!("cannot measure {}", config.storage.data.display()))?;
    config
        .validate_storage_caps(data_filesystem.total_bytes)
        .map_err(|e| anyhow::anyhow!("invalid config: {e}"))?;

    // Create port allocator from config. It never hands out a port Bun
    // itself serves on, even one inside the range that isn't listening yet.
    let api_listen_port = cli
        .listen
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse::<u16>().ok())
        .filter(|port| *port != 0);
    let port_allocator = PortAllocator::new(
        config.network.port_range.start,
        config.network.port_range.end,
    )
    .excluding(config.service_ports().into_iter().chain(api_listen_port));

    // Writable base for node-local runtime state (instance records,
    // upgrade markers). Prefers the configured data dir, falls back to the
    // user data dir like the metrics/logs stores below.
    // BLOCKING-OK: startup, before the agent loop or any workload runs
    let data_base = if std::fs::create_dir_all(&config.storage.data).is_ok() {
        config.storage.data.clone()
    } else {
        let fallback = dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("/tmp/reliaburger"))
            .join("reliaburger");
        // BLOCKING-OK: startup, before the agent loop or any workload runs
        std::fs::create_dir_all(&fallback)
            .map_err(|e| anyhow::anyhow!("failed to create data directory: {e}"))?;
        fallback
    };

    let compatibility_directory = data_base.clone();
    tokio::task::spawn_blocking(move || {
        reliaburger::compatibility::ensure_state_compatible(&compatibility_directory)
    })
    .await
    .context("state compatibility check failed")??;

    // Recover temporary uploads before any registry or replication writer starts.
    // `execv` runs no destructors: after a self-upgrade the old image's lock
    // lives on in any child another thread was forking at that moment, until
    // that child's own `exec`, so wait a little before calling it busy (#1198).
    let pickle_dir = storage_directory(&config.storage.images, "images").await?;
    let blob_store = Arc::new(BlobStore::new(&pickle_dir));
    let _upload_owner = blob_store
        .claim_upload_directory(UPLOAD_OWNER_WAIT)
        .await
        .context("cannot recover registry upload ownership")?;
    blob_store
        .configure_storage_limit(
            reliaburger::config::types::parse_byte_size(&config.images.max_storage)
                .context("invalid images.max_storage")?,
        )
        .await
        .context("cannot account physical image storage")?;
    blob_store
        .configure_file_limit(config.images.max_files)
        .context("cannot set images.max_files")?;

    // Instance records + process log files ({data}/instances). Started
    // workloads are recorded here so a future bun process (crash restart or
    // self-upgrade exec) adopts them instead of restarting them.
    let instances_dir = data_base.join("instances");
    // BLOCKING-OK: startup, before the agent loop or any workload runs
    std::fs::create_dir_all(&instances_dir)
        .map_err(|e| anyhow::anyhow!("failed to create instances directory: {e}"))?;

    // Self-upgrade: build the manager and run startup recovery BEFORE any
    // subsystem starts. A crash-looping new version reverts here; a freshly
    // swapped-in version gets a verification marker to prove itself against.
    let upgrade_manager = match reliaburger::upgrade::manager::UpgradeManager::new(
        &config.upgrades,
        &data_base,
        &exe_path,
        running_version.clone(),
        original_argv,
    ) {
        Ok(manager) => Some(manager),
        Err(e) => {
            reliaburger::diag!("bun: warning: self-upgrade unavailable: {e}");
            None
        }
    };
    let mut upgrade_verify = None;
    if let Some(manager) = &upgrade_manager {
        use reliaburger::upgrade::manager::StartupAction;
        match manager.startup_action(&early_boot) {
            Ok(StartupAction::Continue { verify }) => upgrade_verify = verify,
            Ok(StartupAction::ExecPrevious) => {
                // Only returns on error; on success the process is replaced.
                let error = manager.exec_current_symlink();
                anyhow::bail!("failed to exec previous version during revert: {error}");
            }
            Err(e) => reliaburger::diag!("bun: warning: upgrade startup recovery failed: {e}"),
        }
        // Hash our own binary now, off the request path. `/v1/version`
        // reports the digest, and a joiner's compatibility check gives up
        // after 10 s; hashing a debug Bun on that first request took longer
        // on a loaded host (#765). The task ends once the digest is cached.
        manager.spawn_running_binary_hash();
    }

    // Debug-only test hook: a `{exe}.fail-boot` sidecar next to the resolved
    // binary makes this process exit now, simulating a broken release. It
    // runs AFTER startup recovery so each failed boot burns an attempt and
    // the crash-loop revert machinery gets exercised for real. Release
    // builds never contain this branch.
    if cfg!(debug_assertions) && debug_sidecar_exists(&exe_path, ".fail-boot") {
        reliaburger::diag!("bun: fail-boot sidecar present; exiting (test hook)");
        reliaburger::diag::exit(101);
    }

    // Select runtime
    let runtime = select_runtime(
        cli.runtime,
        &instances_dir,
        &pickle_dir,
        &config.images.mirrors,
        config.runtime.stop_confirmation_timeout(),
    )
    .await?;
    // Housekeeping before recovery: a failure leaves files, never a workload.
    if let Err(error) = runtime.remove_owner_leftovers().await {
        reliaburger::diag!("bun: cannot tidy runtime owner leftovers: {error}");
    }
    #[cfg(target_os = "linux")]
    let (durable_discovery, durable_kernel) = match &runtime {
        AnyGrill::Runc(runtime) if runtime.is_rootless() => {
            if cli.cluster {
                // Refused at start-up already; this guards a host whose
                // runc appeared between that check and runtime selection.
                anyhow::bail!(ROOTLESS_CLUSTER_UNSUPPORTED);
            }
            (true, false)
        }
        AnyGrill::Runc(_) => (config.ebpf.enabled, config.ebpf.enabled),
        #[cfg(target_os = "linux")]
        AnyGrill::Mixed(runtime) if runtime.container().is_rootless() => {
            if cli.cluster {
                // Refused at start-up already; this guards a host whose
                // runc appeared between that check and runtime selection.
                anyhow::bail!(ROOTLESS_CLUSTER_UNSUPPORTED);
            }
            (true, false)
        }
        #[cfg(target_os = "linux")]
        AnyGrill::Mixed(_) => (config.ebpf.enabled, config.ebpf.enabled),
        _ => (false, false),
    };
    #[cfg(not(target_os = "linux"))]
    let (durable_discovery, durable_kernel) = (false, false);
    if (!durable_kernel && data_base.join("kernel-policy").try_exists()?)
        || (!durable_discovery && data_base.join("discovery").try_exists()?)
    {
        anyhow::bail!(
            "durable ownership requires its original runtime and enforcement mode; refusing a mode change"
        );
    }
    // DNS is a workload capability, not a best-effort side task. Select the
    // runtime first so we can derive its reachable resolver address, give the
    // runtime that resolver, and only then route a previous runtime's
    // launches, which recorded it (#839). Bind both sockets before starting
    // the agent, reporting readiness or adopting any surviving workloads.
    let (runtime, workload_dns) = prepare_runtime(runtime, &config.dns).await?;
    let (bound_dns, dns_capability) = bind_workload_dns(workload_dns).await?;
    // Remember which runtime we settled on — `/v1/capabilities` reports it,
    // and several test cases are runtime-specific.
    let runtime_kind = match &runtime {
        AnyGrill::Process(_) => "process",
        #[cfg(target_os = "linux")]
        AnyGrill::Runc(_) => "runc",
        #[cfg(target_os = "linux")]
        AnyGrill::Mixed(_) => "runc+process",
        #[cfg(target_os = "macos")]
        AnyGrill::Apple(_) => "apple",
    };
    // Under ProcessGrill an app's `image` is a placeholder nobody pulls, so
    // there's nothing to bind to a digest at apply (F03 U1, decision 5).
    let runtime_pulls_images = !matches!(runtime, AnyGrill::Process(_));
    let runtime_version = runtime_version(runtime_kind).await;
    // A runc that can lose a fast exec's exit (runc#5208) works, because
    // the exec helper answers for it, but the node's log should say so
    // once (#2897). `relish wtf` says it too.
    if matches!(runtime_kind, "runc" | "runc+process")
        && let Some(note) = runtime_version
            .as_deref()
            .and_then(reliaburger::grill::runc_version::fast_exec_exit_note)
    {
        reliaburger::diag!("bun: note: {note}");
    }
    let host_kernel = host_kernel().await;
    // Image-store handle for installing the cluster P2P image source
    // once the registry and catalog exist — the runtime is selected
    // long before them, so the source is injected late via a OnceLock
    // slot shared by ImageStore clones.
    let cluster_image_store = runtime.image_store();
    if let Some(store) = &cluster_image_store {
        store
            .set_blob_store(Arc::clone(&blob_store))
            .map_err(anyhow::Error::msg)?;
    }

    // Create command channel
    let (cmd_tx, cmd_rx) = mpsc::channel(256);

    // Create shutdown token
    let shutdown = CancellationToken::new();
    // Startup failures must also stop the tasks already launched.
    let _shutdown_guard = shutdown.clone().drop_guard();
    // Give glibc's kept free memory back every ten minutes, so resident
    // memory follows the live heap (#1936). A no-op off glibc.
    tokio::spawn(reliaburger::bun::malloc_trim::run_malloc_trim_loop(
        shutdown.clone(),
    ));
    // `kill -USR2` asks for malloc_stats and a trim now (#2946). The
    // handler went in at the top of run_agent; signals since then wait.
    #[cfg(unix)]
    if let Some(requests) = malloc_point_requests {
        tokio::spawn(reliaburger::bun::malloc_trim::run_point_loop(
            requests,
            shutdown.clone(),
            reliaburger::bun::malloc_trim::point_now,
        ));
    }
    let readiness = reliaburger::bun::readiness::ReadinessTracker::new();
    for name in ["agent", "api", "registry"] {
        readiness.register(name, true).await;
    }
    if config.dns.enabled {
        readiness.register("dns", true).await;
    }
    let mut ingress_cluster_tls_ready = false;
    let mut service_endpoints = reliaburger::bun::capabilities::ServiceEndpoints::default();
    if config.ingress.enabled {
        readiness.register("ingress", true).await;
    }

    // Mayo store first: the cluster runtime's rollup worker reads it, so
    // it must exist before the runtime starts.
    let metrics_dir = storage_directory(&config.storage.metrics, "metrics").await?;
    // With `[metrics] object_store_url` set, metrics are persisted to and
    // queried from an object store (s3://, gs://, file://) so they survive node
    // loss (H8); otherwise Parquet stays in the local metrics dir.
    // BLOCKING-OK: startup, before the agent loop or any workload runs
    let archive_owner = configured_metrics_archive_owner(&config)?;
    let mut metrics_store = MayoStore::open_for_node(
        metrics_dir,
        Some(config.metrics.object_store_url.as_str()),
        &archive_owner,
    )
    .await
    .map_err(|e| anyhow::anyhow!("failed to open metrics store: {e}"))?;
    // A lite node keeps a smaller unflushed buffer (#2561).
    metrics_store.set_max_pending_rows(config.resources.profile.metrics_max_pending_rows());
    let mayo_store = Arc::new(RwLock::new(metrics_store));

    // Create the agent (extract deploy history handle before spawning).
    // In cluster mode, start the cluster runtime (gossip, …) and build the
    // agent with a real ClusterHandle. `held_cluster_runtime` holds resources
    // that must outlive the agent; shutdown waits for its council to stop.
    let agent_shutdown = shutdown.clone();
    // Channel carrying container log lines from the agent's per-instance
    // forwarders into the LogStore (drained below, once the store exists).
    let (log_tx, mut log_rx) =
        tokio::sync::mpsc::channel::<reliaburger::ketchup::types::LogRecord>(1024);
    let node_name = config
        .node
        .name
        .clone()
        .unwrap_or_else(|| format!("node-{}", config.cluster.gossip_port));
    // Reserve the actual port before publishing cluster endpoints, including
    // when the OS selects port zero. Do not listen until credentials are ready.
    let api_socket = reserve_api_socket(&cli.listen).await?;
    let api_port = api_socket.local_addr()?.port();

    // Disk-pressure resignation signal (12b.2 T3): the disk-pressure loop below
    // publishes this node's own sustained-pressure verdict here; in cluster mode
    // the runtime advertises it over gossip so the leader resigns and replaces a
    // pressured voter. Created before the cluster block so the receiver can ride
    // into ClusterParams.
    let (disk_pressured_tx, disk_pressured_rx) = tokio::sync::watch::channel(false);
    // The kinds of job this node runs (#788), published once the task
    // executor exists further down and advertised over gossip, so the leader
    // refuses a run no live node could take at submission.
    let (job_capabilities_tx, job_capabilities_rx) = tokio::sync::watch::channel(None);

    // Why the council's Raft core stopped, when it stops on its own (#480).
    // Set once by the watchdog below; bun then shuts down and exits non-zero.
    let raft_failure: Arc<std::sync::OnceLock<String>> = Arc::new(std::sync::OnceLock::new());
    let mut held_cluster_runtime;
    // Cloned out of the ClusterHandle before it's moved into the agent, so the
    // API router can expose council-backed endpoints (JWKS, tokens, secrets).
    let mut api_council: Option<Arc<reliaburger::council::CouncilNode>> = None;
    // Shared CRL for the internal mTLS verifiers, refreshed from Raft state.
    let mut crl_refresh: Option<reliaburger::sesame::mtls::CrlHandle> = None;
    // This node's mTLS identity, when the cluster runs mTLS. Drives the API
    // listener TLS and the cluster HTTP client (peer calls over https).
    let mut api_identity: Option<reliaburger::sesame::credentials::LiveNodeIdentity> = None;
    // The leader-side rollup store, exposed at /v1/metrics/cluster.
    let mut api_rollup_store = None;
    // Gossip membership for the pickle replication loop (cluster only).
    let mut replication_membership = None;
    let mut registry_directory = None;
    let mut expected_council = None;
    // Address peers use for this node, captured before ClusterParams moves.
    let mut registry_cluster_advertise = None;
    // The API listener, when it doesn't cover the advertised API address
    // (#3032). Cluster mode only: a standalone node advertises nothing.
    let mut api_listen_mismatch = None;
    // Peer API addresses for cross-node fan-out and apply forwarding.
    let mut api_membership: Option<Arc<RwLock<Vec<api::NodeMembershipInfo>>>> = None;
    let mut api_known_members: Option<api::KnownMembers> = None;
    // Gossip's own counters, for `GET /v1/cluster/summary`.
    let mut api_gossip_stats: Option<reliaburger::mustard::stats::GossipStats> = None;
    let mut api_backup_monitor: Option<reliaburger::council::backup::BackupMonitor> = None;
    // Handles the orchestration tasks need, captured before the
    // ClusterHandle moves into the agent (spawned further down, once
    // the service token exists).
    let mut orchestration = None;
    let mut upgrade_rejoin_rx = None;
    let mut upgrade_council_metrics = None;
    let mut agent = if cli.cluster {
        let mut params = cluster_params_from_config(&config)?;
        registry_cluster_advertise = Some(params.gossip_addr.ip());
        params.mayo = Some(Arc::clone(&mayo_store));
        params.self_disk_pressured_rx = Some(disk_pressured_rx.clone());
        params.job_capabilities_rx = Some(job_capabilities_rx.clone());
        params.readiness = Some(readiness.clone());
        // Advertised via the gossip directory (12b.2): peers reach this
        // node's API at the port it actually listens on, not a derived one.
        params.api_port = api_port;
        // Peers, and this node's own Pickle replication, call the API at the
        // advertise address. A first node must listen on loopback until its
        // first token exists, so warn rather than refuse.
        api_listen_mismatch = reliaburger::pickle::capability::ApiListenMismatch::check(
            api_socket.local_addr()?,
            params.gossip_addr.ip(),
        );
        if let Some(mismatch) = api_listen_mismatch {
            reliaburger::diag!("bun: WARNING — {mismatch}");
        }

        // Mode matrix: with require_mtls set, a node must have an identity on
        // disk before it can speak the internal transports. Refuse to start
        // otherwise, with the command that fixes it.
        enforce_mtls_mode(&config, &params)?;
        // Fail closed on plaintext cluster transports bound to a routable
        // address unless the operator explicitly accepted it.
        enforce_cluster_transport_security(&config, &params)?;
        if durable_discovery && params.identity.is_none() {
            anyhow::bail!("durable clustered discovery requires an enrolled node identity");
        }
        api_identity = params.identity.clone();
        if params.identity.is_some() {
            reliaburger::diag_stdout!(
                "bun: mTLS enabled on the Raft RPC, reporting and API transports"
            );
        } else if config.security.require_mtls {
            unreachable!("enforce_mtls_mode rejects require_mtls without an identity");
        } else {
            reliaburger::diag!(
                "bun: WARNING — DEVELOPMENT-ONLY plaintext cluster transports are enabled because \
                 [security] require_mtls is false. Do not use this configuration on a shared or \
                 production network."
            );
        }

        reliaburger::diag_stdout!(
            "bun: cluster mode — gossip on {}, {} seed(s)",
            params.gossip_addr,
            params.seeds.len()
        );
        let (handle, cluster_runtime) =
            reliaburger::cluster::runtime::start(params, agent_shutdown.clone())
                .await
                .map_err(|e| anyhow::anyhow!("failed to start cluster runtime: {e}"))?;
        upgrade_rejoin_rx = Some(cluster_runtime.gossip_rejoined_rx.clone());
        upgrade_council_metrics = handle.raft_metrics_rx.clone();
        api_rollup_store = Some(Arc::clone(&cluster_runtime.rollup_store));
        api_council = handle.council.clone();
        // A Raft core that stops on a storage error never restarts in process
        // (#480). Shut down and exit non-zero instead of serving as a voter
        // that no longer applies: systemd restarts bun, and the new core
        // catches up from the leader once the disk has room again.
        if let Some(council) = &handle.council {
            let metrics = council.raft().metrics();
            let watchdog_shutdown = shutdown.clone();
            let failure = Arc::clone(&raft_failure);
            tokio::spawn(async move {
                let stopped = reliaburger::cluster::runtime::raft_core_stopped(
                    metrics,
                    watchdog_shutdown.clone(),
                )
                .await;
                if let Some(reason) = stopped {
                    reliaburger::diag!(
                        "bun: council Raft core stopped: {reason}; shutting down so the service manager restarts bun"
                    );
                    let _ = failure.set(reason);
                    watchdog_shutdown.cancel();
                }
            });
        }
        crl_refresh = Some(handle.crl_handle.clone());
        // Cloned before the handle moves into the agent: the pickle
        // replication loop derives its peer list from gossip.
        replication_membership = Some(handle.membership_rx.clone());
        registry_directory = Some(cluster_runtime.directory_rx.clone());
        expected_council = Some(cluster_runtime.expected_council.clone());
        api_gossip_stats = Some(cluster_runtime.gossip_stats.clone());
        api_backup_monitor = Some(reliaburger::council::backup::BackupMonitor(
            cluster_runtime.backup_rx.clone(),
        ));
        orchestration = Some((
            handle.membership_rx.clone(),
            handle.raft_metrics_rx.clone(),
            cluster_runtime.aggregated_rx.clone(),
            cluster_runtime.directory_rx.clone(),
            cluster_runtime.roster_rx.clone(),
        ));
        held_cluster_runtime = Some(cluster_runtime);
        BunAgent::with_cluster(
            runtime,
            port_allocator,
            cmd_rx,
            agent_shutdown,
            handle,
            config.cluster.name.clone(),
        )
    } else {
        held_cluster_runtime = None;
        BunAgent::new(runtime, port_allocator, cmd_rx, agent_shutdown)
    };
    let mut events = reliaburger::bun::events::EventStore::new();
    // The audit trail is durable and bounded on its own, so a busy job
    // queue can't push it out of the event ring's memory (#685). A node
    // that can't open it still runs; `GET /v1/audit` says it keeps no log.
    let audit_directory = data_base.join(reliaburger::bun::audit::AUDIT_DIRECTORY);
    match reliaburger::bun::audit::AuditLog::open(
        audit_directory.clone(),
        reliaburger::bun::audit::AuditLimits::from_total(config.storage.audit_max_bytes),
    ) {
        Ok(log) => events.set_audit_log(log),
        Err(error) => reliaburger::diag!(
            "bun: audit log at {} unavailable, audit records stay in memory only: {error}",
            audit_directory.display()
        ),
    }
    let event_store = Arc::new(RwLock::new(events));
    agent.set_event_store(Arc::clone(&event_store));
    // Each node caps every route's request body at its own setting, and the
    // agent says so when a route asks for more (#1215).
    if config.ingress.enabled {
        agent.set_ingress_body_cap(config.ingress.max_request_body_bytes as u64);
    }
    let loop_meter = agent.loop_meter();
    // A std thread that snapshots every Bun thread when a loop turn stalls
    // (#1707). It lives as long as this binding: to the end of the run.
    let _loop_watchdog = start_loop_watchdog(&loop_meter, config.node.loop_stall_snapshot_ms);
    // `/v1/status` reads the loop's published snapshot through this.
    let status_reader = agent.status_reader();
    // How this node reaches peer agent APIs: https + CA trust under mTLS,
    // plain http otherwise. Shared by the API fan-out, batch/build dispatch,
    // placement reconciler and upgrade orchestrator.
    let cluster_http = match &api_identity {
        // A fresh connection pool after each leaf renewal (#2713).
        Some(identity) => reliaburger::cluster::ClusterHttp::live(
            identity.clone(),
            crl_refresh.clone().unwrap_or_default(),
        )
        .map_err(|e| anyhow::anyhow!("failed to build cluster HTTP client: {e}"))?,
        None => reliaburger::cluster::ClusterHttp::plaintext(),
    };

    // The Pickle registry gains TLS under the same condition (REG4), so the
    // scheme is derived from it once, here, and threaded to everything that
    // addresses the registry — the API state, the P2P/heal peer URLs and the
    // build-context transfers (O2). Deriving it in two places is how they
    // drift apart.
    let registry_over_tls = api_identity.is_some();
    let registry_scheme = if registry_over_tls { "https" } else { "http" };

    // O3: the upgrade manager fetches binaries from a peer's Pickle, so it
    // needs the same scheme and CA-trusting client. It is built before the
    // identity is known, hence the late injection rather than a `new`
    // parameter. Integrity never depended on this — the sha256 gate and the
    // embedded release signature run on every path — but a plaintext fetch
    // simply fails against a TLS-only registry.
    let upgrade_manager = upgrade_manager.map(|m| m.with_cluster_http(cluster_http.clone()));

    // Batch scheduling (F1) reads capacities from the same aggregated
    // view the deploy scheduler uses; None standalone.
    let api_aggregated_rx = orchestration.as_ref().map(|(_, _, rx, _, _)| rx.clone());

    // Report real schedulable capacity to the cluster (L6: StateReports
    // used to carry zeroes).
    let (capacity_cpu, capacity_memory) = node_capacity(&config);
    agent.set_node_capacity(capacity_cpu, capacity_memory);
    let execution_budget = agent.execution_budget();

    // Thread the `[process_workloads]` policy into the supervisor (D17/H8).
    // Without this the supervisor keeps its deny-by-default constructor
    // policy and an operator's allowlist would be silently ignored — a
    // config deploy could run an arbitrary host binary through ProcessGrill.
    agent.set_process_config(config.process_workloads.clone());
    // `PROVIDER[...]` env values resolve only through the providers
    // `[secret_providers.*]` names (#1123).
    agent.set_secret_providers(reliaburger::sesame::secret_provider::SecretProviders::new(
        config.secret_providers.clone(),
    ));
    // Host-path sources are refused unless `[storage] allowed_host_paths`
    // covers them, and never reach the node's own directories.
    agent.set_host_path_policy(
        reliaburger::bun::host_paths::HostPathPolicy::from_node_config(&config),
    );
    // Runtime knobs are refused unless `[runtime]` lists each one (#1122).
    // Naming an escape-hatch capability is allowed, but loudly.
    let runtime_allowlist = config.runtime.knob_allowlist();
    for capability in runtime_allowlist.escape_capabilities() {
        reliaburger::diag!(
            "bun: warning: [runtime] allowed_capabilities lists {capability}, which gives a \
             container near-root power over its own namespaces; apps whose tokens carry \
             host-exec may ask for it"
        );
    }
    agent.set_runtime_allowlist(runtime_allowlist);
    // Bound fault durations by the `[smoker]` policy (default + maximum).
    agent.configure_perimeter(
        vec![
            config.cluster.gossip_port,
            config.cluster.raft_port,
            config.cluster.reporting_port,
        ],
        api_port,
        config.security.bootstrap_peers.clone(),
        config.security.operator_cidrs.clone(),
    );
    agent.set_smoker_config(config.smoker.to_smoker_config());
    agent.set_node_leaf_lifetime(config.security.node_leaf_lifetime());
    agent.set_stop_confirmation_timeout(config.runtime.stop_confirmation_timeout());
    let node_pressure_available = agent.configure_node_pressure(
        reliaburger::smoker::node_pressure::NodePressureLimits {
            max_cpu_percentage: config.testing.max_node_pressure_cpu_percent,
            max_memory_percentage: config.testing.max_node_pressure_memory_percent,
        },
        exe_path.clone(),
    );

    // Detect GPUs and record what this node can enforce, so the supervisor
    // refuses a GPU request or rootless resource limit it can't back (D15/M22)
    // instead of silently scheduling under weaker guarantees.
    let gpu_count = if config.resources.gpu_enabled {
        use reliaburger::bun::GpuDetector;
        reliaburger::bun::NvidiaGpuDetector.detect().len() as u32
    } else {
        0
    };
    if config.resources.gpu_enabled {
        reliaburger::diag_stdout!("bun: GPU support enabled, {gpu_count} device(s) detected");
    }
    #[cfg(target_os = "linux")]
    let rootless = reliaburger::grill::rootless::is_rootless();
    #[cfg(not(target_os = "linux"))]
    let rootless = false;
    agent.set_platform_capabilities(reliaburger::bun::supervisor::PlatformCapabilities {
        gpu_count,
        gpu_enabled: config.resources.gpu_enabled,
        rootless,
        egress: Default::default(),
        dns: dns_capability,
    });
    // Wire [storage] volumes — the agent constructors default it, which
    // left the config key dead (review M21's second half).
    agent.set_volumes_dir(config.storage.volumes.clone());

    // Probe the kernel's executor support once, on the blocking pool. It
    // creates and removes a scratch cgroup the first time; every later
    // call, including the job runtime's on the agent loop, reads the
    // cached answer (#1887).
    #[cfg(target_os = "linux")]
    tokio::task::spawn_blocking(reliaburger::grill::kernel::executor_support)
        .await
        .context("kernel executor probe")?;

    // Settle any snapshot restore a previous Bun died in the middle of,
    // before anything can snapshot, mount or adopt those volumes. A volume
    // recovery can't settle keeps its journal, so it refuses to mount.
    // Then delete the half-made snapshots of creates it died in (#695).
    let recovery_dir = config.storage.volumes.clone();
    let (unsettled, interrupted) = tokio::task::spawn_blocking(move || {
        let snapshots = reliaburger::grill::snapshot::SnapshotManager::new(recovery_dir);
        (snapshots.recover_restores(), snapshots.sweep_interrupted())
    })
    .await
    .context("snapshot restore recovery task")?;
    for error in unsettled.iter().chain(&interrupted.errors) {
        reliaburger::diag!("bun: {error}");
    }
    for path in &interrupted.removed {
        reliaburger::diag!("bun: deleted interrupted snapshot {}", path.display());
    }
    for path in &interrupted.unexplained {
        reliaburger::diag!(
            "bun: {} is a snapshot subvolume with no metadata and no intent; it is never \
             listed, uploaded or pruned",
            path.display()
        );
    }

    // Volume archives are sealed with the master key, for this cluster
    // (#2115): the scheduled snapshots seal with it, and a restore that
    // targets this node opens with it.
    let seal = api_council
        .as_ref()
        .and_then(|council| council.wrapping_ikm().copied())
        .zip(api_identity.as_ref().and_then(|identity| {
            reliaburger::grill::archive::cluster_identity(&identity.snapshot().root_ca_der)
        }))
        .map(|(master_key, cluster)| {
            std::sync::Arc::new(reliaburger::grill::archive::ArchiveSeal::new(
                master_key, cluster,
            ))
        });
    reliaburger::moves::restore::set_archive_seal(&node_name, seal.clone());

    // Scheduled volume snapshots ([storage.snapshots], Phase 12 E3).
    if config.storage.snapshots.interval_secs > 0 {
        tokio::spawn(reliaburger::bun::snapshot_worker::run_snapshot_loop(
            config.storage.volumes.clone(),
            config.storage.snapshots.clone(),
            node_name.clone(),
            // A node in a cluster snapshots what the leader places on it
            // (#3367); a Bun on its own, everything it holds.
            if orchestration.is_some() {
                reliaburger::bun::snapshot_worker::Membership::Cluster
            } else {
                reliaburger::bun::snapshot_worker::Membership::Standalone
            },
            seal,
            shutdown.clone(),
        ));
    }

    // L8: load and attach the eBPF data path (Onion connect rewrite,
    // Smoker network faults, Sesame egress). Linux + `ebpf` feature only.
    // Durable kernel ownership requires all hooks before recovery. A load
    // failure must not start an agent that can forget original policy owners.
    agent.set_ebpf_sweep_interval(config.ebpf.sweep_interval_secs);
    // Egress allowlists always permit the resolver workloads use, so a
    // workload can resolve the names on its list.
    if let Some(bound) = &bound_dns
        && let std::net::SocketAddr::V4(resolver) = bound.local_addr()?
    {
        agent.set_workload_dns(*resolver.ip());
    }
    // Observed, not configured: `enabled = true` with a failed load means no
    // enforcement, and a capability report must say so.
    // `mut` only matters on an `ebpf` build — the assignment below lives
    // inside a `#[cfg(feature = "ebpf")]` block, so a default build never
    // writes to it and would warn.
    #[cfg_attr(not(all(feature = "ebpf", target_os = "linux")), allow(unused_mut))]
    let mut ebpf_loaded = false;
    if config.ebpf.enabled {
        #[cfg(all(feature = "ebpf", target_os = "linux"))]
        {
            use reliaburger::onion::ebpf::loader::OnionEbpf;
            let loaded = if durable_kernel {
                // BLOCKING-OK: startup, before the agent loop or any workload runs
                let directory = std::fs::canonicalize(&data_base)?;
                let pins = reliaburger::onion::kernel_owners::pin_directory_for(&directory);
                // BLOCKING-OK: startup, one directory listing on bpffs
                warn_about_foreign_pins(&pins);
                let cgroup = config.ebpf.cgroup_path.clone();
                let program = config.ebpf.resolve_program_dir();
                tokio::task::spawn_blocking(move || {
                    OnionEbpf::load_owned(
                        program.as_deref(),
                        &cgroup,
                        &directory.join("kernel-policy"),
                        &pins,
                    )
                })
                .await
                .context("kernel ownership recovery task failed")?
            } else {
                match config.ebpf.resolve_program_dir() {
                    Some(program_dir) => OnionEbpf::load(&program_dir, &config.ebpf.cgroup_path),
                    None => OnionEbpf::load_embedded(&config.ebpf.cgroup_path),
                }
            };
            match loaded {
                Ok(ebpf) => {
                    reliaburger::diag!(
                        "bun: eBPF data path loaded (attached={})",
                        ebpf.is_attached()
                    );
                    if durable_kernel
                        && !(ebpf.is_attached()
                            && ebpf.connect6_attached()
                            && ebpf.sendmsg4_attached()
                            && ebpf.sendmsg6_attached())
                    {
                        anyhow::bail!("durable kernel ownership did not confirm every hook");
                    }
                    ebpf_loaded = ebpf.is_attached();
                    agent
                        .set_onion_ebpf(Arc::new(tokio::sync::Mutex::new(ebpf)))
                        .await;
                }
                Err(error) if durable_kernel => {
                    return Err(
                        anyhow::anyhow!(error).context("cannot recover durable kernel policy")
                    );
                }
                Err(error) => reliaburger::diag!(
                    "bun: failed to load eBPF data path: {error}; continuing without enforcement"
                ),
            }
        }
        #[cfg(not(all(feature = "ebpf", target_os = "linux")))]
        reliaburger::diag!(
            "bun: [ebpf] enabled but this binary lacks Linux eBPF support; \
             network faults and egress allowlists are NOT enforced"
        );
    }

    if durable_kernel && !ebpf_loaded {
        anyhow::bail!("durable discovery requires a binary with working Linux eBPF support");
    }

    // Derive the internal service token from the shared master key, so bun's own
    // cross-node fan-out calls authenticate as the system principal on peers.
    let service_token = api_council
        .as_ref()
        .and_then(|c| c.wrapping_ikm())
        .map(reliaburger::sesame::token::derive_service_token)
        .transpose()?;

    if durable_discovery && cli.cluster && service_token.is_none() {
        anyhow::bail!("durable clustered discovery requires the cluster service authority");
    }

    // A clustered node with no master key cannot mint a service token, so its
    // registry writes and cross-node replication silently 401 forever. Warn
    // loudly rather than let the operator discover it only when a build or a
    // heal quietly fails (B3).
    if cli.cluster && service_token.is_none() {
        reliaburger::diag!(
            "bun: WARNING: clustered node started without [security] master_key_path. \
             Registry writes (rbrg build), cross-node image replication and self-upgrade \
             binary fetches authenticate with the internal service token derived from that \
             key — without it they will fail with 401. Set [security] master_key_path on \
             every node in the cluster."
        );
    }

    // Present the service token as the bearer on self-upgrade binary fetches:
    // on a routable cluster the registry requires a principal for reads (B2).
    let upgrade_manager = upgrade_manager.map(|m| m.with_bearer(service_token.clone()));

    // Gossip membership watch for the upgrade orchestrator's live-voter
    // quorum check (UPG1). Captured out of `orchestration` before the
    // refresher task consumes its copy, so it outlives that block.
    let mut upgrade_membership_rx: Option<
        tokio::sync::watch::Receiver<Vec<reliaburger::mustard::membership::MembershipSnapshot>>,
    > = None;

    let mut capacity_admission = None;
    let mut address_link: Option<reliaburger::bun::addresses::HttpLeaderLink> = None;
    let mut address_handover: Option<reliaburger::bun::addresses::HandoverHandle> = None;
    // L1 orchestration: the leader schedules desired apps into
    // placements, every node keeps a fresh peer-API table, and every
    // node reconciles its instances against its assignments.
    // The leader's loop judges a drain by the API's members and the
    // task-array service, which are built further down; it gets the handle
    // now and they go in once they exist (#659).
    let drain_view = reliaburger::cluster::orchestrate::DrainView::default();
    if let Some((membership_rx, metrics_rx, aggregated_rx, directory_rx, roster_rx)) = orchestration
    {
        upgrade_membership_rx = Some(membership_rx.clone());
        // The autoscaler leaves starting instances out of its averages
        // (#634), and the reports say which they are.
        let autoscaler_reports = aggregated_rx.clone();
        let standby_reports = aggregated_rx.clone();
        if let Some(council) = &api_council {
            capacity_admission = Some(reliaburger::cluster::orchestrate::spawn_leader_scheduler(
                Arc::clone(council),
                membership_rx.clone(),
                aggregated_rx,
                reliaburger::cluster::orchestrate::LeaderSchedulerSettings {
                    dns_required: config.dns.enabled,
                    reconstruction: config.reconstruction.clone(),
                    stale_node_grace: std::time::Duration::from_secs(
                        config.reporting_tree.stale_node_grace_secs,
                    ),
                    report_interval: std::time::Duration::from_secs(
                        config.reporting_tree.report_interval_secs,
                    ),
                    drain_view: drain_view.clone(),
                    volume_transport: reliaburger::moves::serving::VolumeTransferPolicy::transport(
                        Some(&reliaburger::moves::serving::VolumeTransferPolicy {
                            allow_insecure: config.security.allow_insecure_volume_transfer,
                        }),
                        cluster_http.scheme() == "https",
                    ),
                },
                Some(readiness.clone()),
                Some(Arc::clone(&event_store)),
                shutdown.clone(),
            ));
            // L3: leader-only autoscale loop, feeding on the same rollup
            // store /v1/metrics/cluster serves.
            if let Some(rollup_store) = &api_rollup_store {
                reliaburger::cluster::orchestrate::spawn_autoscaler(
                    Arc::clone(council),
                    Arc::clone(rollup_store),
                    autoscaler_reports.clone(),
                    std::time::Duration::from_secs(30),
                    Some(Arc::clone(&event_store)),
                    shutdown.clone(),
                );
            }
        }

        // Peer API ports are derived from gossip ports by fixed offset
        // (uniform ports in production; distinct blocks on single-host
        // clusters).
        let gossip_to_api_offset = api_port as i32 - config.cluster.gossip_port as i32;
        let membership_table: Arc<RwLock<Vec<api::NodeMembershipInfo>>> =
            Arc::new(RwLock::new(Vec::new()));
        api_membership = Some(Arc::clone(&membership_table));
        let known_members = api::KnownMembers::default();
        api_known_members = Some(known_members.clone());
        // The refresher reads gossip's roster, not the live-only watch the
        // scheduler uses: telling a member that left from one that died is
        // what lets the known table forget the first and keep the second.
        let mut refresher_rx = roster_rx.clone();
        let refresher_crl = crl_refresh.clone();
        // Each node advertises its real API endpoint over gossip (the
        // directory, 12b.2). Prefer that authoritative `api_address`: a
        // single host can run several nodes on distinct, independently
        // chosen gossip/API ports, so the local node's fixed
        // gossip→API offset is NOT a peer's offset. The offset is only a
        // fallback for a peer whose directory extension hasn't arrived yet.
        let mut refresher_directory_rx = directory_rx.clone();
        let refresher_shutdown = shutdown.clone();
        tokio::spawn(async move {
            // Expiry and retirement change nothing gossip publishes: a reaped
            // member is already gone from the roster. Re-check on a slow tick.
            let mut expiry = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                use reliaburger::mustard::state::NodeState;
                // Copy the roster out before borrowing the directory: two
                // `watch` borrows held at once can deadlock (#1433).
                let members = refresher_rx.borrow().clone();
                let roster: Vec<api::RosterMember> = {
                    let directory = refresher_directory_rx.borrow();
                    members
                        .iter()
                        .map(|m| api::RosterMember {
                            info: api::NodeMembershipInfo::from_gossip(
                                m,
                                &directory,
                                gossip_to_api_offset,
                            ),
                            gossip_address: m.address,
                            state: m.state,
                            incarnation: m.incarnation,
                            labels: m.labels.clone(),
                        })
                        .collect()
                };
                // Live members for fan-out; every known member for the relay,
                // fault reversal and the nodes listing, which must reach and
                // report a node-killed peer, and for the log query, which
                // asks suspect members too and names a dead one (#2926).
                let live: Vec<api::NodeMembershipInfo> = roster
                    .iter()
                    .filter(|member| member.state == NodeState::Alive)
                    .map(|member| member.info.clone())
                    .collect();
                *membership_table.write().await = live;
                let retired = refresher_crl
                    .as_ref()
                    .map(|crl| crl.retired_node_ids())
                    .unwrap_or_default();
                known_members
                    .refresh(roster, &retired, std::time::Instant::now())
                    .await;
                tokio::select! {
                    _ = refresher_shutdown.cancelled() => break,
                    _ = expiry.tick() => {}
                    changed = refresher_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                    changed = refresher_directory_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                }
            }
        });

        if let Some(metrics_rx) = metrics_rx {
            agent.set_workload_csr_client(
                reliaburger::cluster::workload_identity::WorkloadCsrClient::new(
                    cluster_http.clone().with_bearer(service_token.clone()),
                    metrics_rx.clone(),
                    directory_rx.clone(),
                    api_port as i32 - config.cluster.raft_port as i32,
                ),
            );
            agent.set_producer_release_client(
                reliaburger::cluster::producer::ProducerReleaseClient::new(
                    cluster_http.clone().with_bearer(service_token.clone()),
                    metrics_rx.clone(),
                    directory_rx.clone(),
                    api_port as i32 - config.cluster.raft_port as i32,
                ),
            );
            // Failover addresses (#2109): every node runs the leader's
            // loop, and an ingress node renews with whoever leads.
            if let Some(council) = &api_council {
                tokio::spawn(reliaburger::bun::addresses::run_address_leader(
                    Arc::clone(council),
                    reliaburger::meat::NodeId(node_name.clone()),
                    shutdown.clone(),
                ));
                // Cold moves (#657): every node runs the leader's loop.
                tokio::spawn(reliaburger::bun::moves::run_move_leader(
                    Arc::clone(council),
                    roster_rx.clone(),
                    shutdown.clone(),
                ));
                // Standby copies (#2114): so does the standby's.
                tokio::spawn(reliaburger::bun::standby::run_standby_leader(
                    Arc::clone(council),
                    membership_rx.clone(),
                    standby_reports.clone(),
                    shutdown.clone(),
                ));
                // Failover (#2114): and the failover's.
                tokio::spawn(reliaburger::bun::failover::run_failover_leader(
                    Arc::clone(council),
                    membership_rx.clone(),
                    standby_reports.clone(),
                    reliaburger::moves::writer_lease::FailoverTimings::default(),
                    shutdown.clone(),
                ));
            }
            address_link = Some(reliaburger::bun::addresses::HttpLeaderLink::new(
                cluster_http.clone().with_bearer(service_token.clone()),
                metrics_rx.clone(),
                directory_rx.clone(),
                api_port as i32 - config.cluster.raft_port as i32,
            ));
            // Writer leases (#2114): renew the leases on this node's
            // standby-protected replicas, on a task of their own. With no
            // boot identity there's no per-boot record of the newest
            // council (#3313), so no lease is asked for, and no protected
            // app starts here.
            match reliaburger::bun::writer_leases::RecoveryEpochRecord::for_this_boot(
                &config.storage.data,
            ) {
                Ok(record) => {
                    tokio::spawn(reliaburger::bun::writer_leases::run_writer_lease_renewals(
                        reliaburger::bun::addresses::HttpLeaderLink::new(
                            cluster_http.clone().with_bearer(service_token.clone()),
                            metrics_rx.clone(),
                            directory_rx.clone(),
                            api_port as i32 - config.cluster.raft_port as i32,
                        ),
                        record,
                        node_name.clone(),
                        cmd_tx.clone(),
                        shutdown.clone(),
                    ));
                }
                Err(error) => {
                    reliaburger::diag!(
                        "writer lease: can't read this boot's identity ({error}); asking for \
                         no writer lease, so no app with a standby starts on this node"
                    );
                }
            }
            // The reconciler checks it before a source stops anything (#657).
            reliaburger::moves::serving::set_transfer_policy(
                &node_name,
                reliaburger::moves::serving::VolumeTransferPolicy {
                    allow_insecure: config.security.allow_insecure_volume_transfer,
                },
            );
            reliaburger::cluster::orchestrate::spawn_placement_reconciler(
                node_name.clone(),
                metrics_rx,
                directory_rx,
                api_port as i32 - config.cluster.raft_port as i32,
                service_token.clone(),
                cmd_tx.clone(),
                shutdown.clone(),
                cluster_http.clone(),
                Some(data_base.clone()),
                config.runtime.stop_confirmation_timeout(),
                Some(Arc::clone(&event_store)),
            );
        }
    }

    // Appliance OS updates (W6): on an appliance, the slot this node stages
    // updates into. The leader's rollout loop starts with the task-array
    // service, below.
    match reliaburger::upgrade::keys::release_keys(&config.upgrades) {
        Ok(keys) => {
            if let Some(slot) = reliaburger::os::slot::OsSlot::detect(keys) {
                reliaburger::os::slot::install(slot);
                // An appliance is named after its node, nodes claimed
                // before 0.3.5 included (#2604), and its data volume says
                // it holds a node, so netboot asks before wiping it (#2885).
                tokio::task::spawn_blocking(|| {
                    let paths = reliaburger::appliance::Paths::system();
                    reliaburger::appliance::prepare::name_host(&paths);
                    reliaburger::appliance::prepare::mark_node_disk(&paths);
                });
            }
        }
        Err(error) => reliaburger::diag!("bun: OS updates disabled: {error}"),
    }

    // Rolling-upgrade orchestrator: dormant unless this node is the Raft
    // leader with an active upgrade in DesiredState (Phase 14). Needs the
    // gossip membership watch to count live voters for quorum (UPG1); it
    // only runs in cluster mode, where that watch is always present.
    if let (Some(council), Some(membership_rx)) =
        (api_council.clone(), upgrade_membership_rx.clone())
    {
        let control = reliaburger::upgrade::orchestrator::HttpNodeControl::with_http(
            service_token.clone(),
            cluster_http.clone(),
        );
        let orchestrator_cancel = shutdown.clone();
        let orchestrator_node = node_name.clone();
        tokio::spawn(async move {
            reliaburger::upgrade::orchestrator::run_orchestrator(
                council,
                control,
                orchestrator_node,
                membership_rx,
                orchestrator_cancel,
            )
            .await;
        });
    }

    // Seed the auth token store from the council's SecurityState and keep it
    // refreshed. The middleware reads this store; without the refresh, a token
    // created after startup would never engage enforcement (the ≤5 s lag is
    // deliberate).
    // Every mode owns the explicit store created before subsystem startup.
    // Previously standalone mode used `None`, while router construction
    // silently replaced it with a fresh empty store. The listener guard then
    // saw `None` and skipped the check needed to contain that open router.
    if let Some(council) = &api_council {
        // A node with no Raft seat reads the leader's view of the security
        // state instead of its own empty replica (#1477).
        let view_client = match (
            &api_identity,
            &crl_refresh,
            service_token.as_deref(),
            &expected_council,
        ) {
            (Some(identity), Some(crl), Some(token), Some(expected)) => {
                match reliaburger::sesame::security_view::SecurityViewClient::new(
                    identity,
                    crl.clone(),
                    token,
                    expected.clone(),
                ) {
                    Ok(client) => Some(Arc::new(client)),
                    Err(error) => {
                        reliaburger::diag!(
                            "bun: WARNING: cannot fetch the leader's security view: {error}"
                        );
                        None
                    }
                }
            }
            _ => None,
        };
        let mut view_error = None;
        refresh_leader_security_view(
            council,
            view_client.as_deref(),
            registry_directory.as_ref(),
            &mut view_error,
        )
        .await;
        refresh_token_store(&api_token_store, council).await;
        let mut trust_error = None;
        refresh_crl_and_trust(
            council,
            crl_refresh.as_ref(),
            api_identity.as_ref(),
            &mut trust_error,
        )
        .await;

        let refresh_store = Arc::clone(&api_token_store);
        let refresh_council = Arc::clone(council);
        let refresh_crl = crl_refresh.clone();
        let refresh_identity = api_identity.clone();
        let refresh_view_client = view_client.clone();
        let refresh_directory = registry_directory.clone();
        reliaburger::bun::readiness::spawn_reconstructible(
            "security-refresh",
            false,
            readiness.clone(),
            shutdown.clone(),
            reliaburger::bun::readiness::RestartBudget {
                max_restarts: 3,
                retry_delay: std::time::Duration::from_secs(1),
                recovery_deadline: std::time::Duration::from_secs(30),
                shutdown_deadline: std::time::Duration::from_secs(5),
            },
            move |attempt_shutdown, ready| {
                let refresh_store = Arc::clone(&refresh_store);
                let refresh_council = Arc::clone(&refresh_council);
                let refresh_crl = refresh_crl.clone();
                let refresh_identity = refresh_identity.clone();
                let refresh_view_client = refresh_view_client.clone();
                let refresh_directory = refresh_directory.clone();
                async move {
                    let mut trust_error = None;
                    let mut view_error = None;
                    // Subscribed before the first refresh, so a token applied
                    // between the two still wakes the loop.
                    let mut token_updates = refresh_council.api_token_updates();
                    refresh_leader_security_view(
                        &refresh_council,
                        refresh_view_client.as_deref(),
                        refresh_directory.as_ref(),
                        &mut view_error,
                    )
                    .await;
                    refresh_token_store(&refresh_store, &refresh_council).await;
                    refresh_crl_and_trust(
                        &refresh_council,
                        refresh_crl.as_ref(),
                        refresh_identity.as_ref(),
                        &mut trust_error,
                    )
                    .await;
                    let mut ticker = tokio::time::interval(SECURITY_REFRESH_INTERVAL);
                    ready.ready();
                    loop {
                        tokio::select! {
                            _ = attempt_shutdown.cancelled() => break,
                            _ = next_security_refresh(&mut ticker, &mut token_updates) => {
                                refresh_leader_security_view(
                                    &refresh_council,
                                    refresh_view_client.as_deref(),
                                    refresh_directory.as_ref(),
                                    &mut view_error,
                                )
                                .await;
                                refresh_token_store(&refresh_store, &refresh_council).await;
                                // Same tick refreshes the CRL so a revoked peer is
                                // refused on its next handshake, and the trust set
                                // so a rotated CA is accepted on it (≤5 s lag).
                                refresh_crl_and_trust(
                                    &refresh_council,
                                    refresh_crl.as_ref(),
                                    refresh_identity.as_ref(),
                                    &mut trust_error,
                                )
                                .await;
                            }
                        }
                    }
                    Ok(())
                }
            },
        );
        if config.security.require_mtls && !config.cluster.join.is_empty() {
            await_api_credentials(
                &api_token_store,
                &cli.listen,
                std::time::Duration::from_secs(30),
            )
            .await?;
        }

        // Leader-only: remove agent leases whose time has passed, with a
        // `lease.expired` audit record each (#1686).
        reliaburger::bun::lease_reaper::spawn_lease_reaper(
            Arc::clone(council),
            Some(Arc::clone(&event_store)),
            node_name.clone(),
            shutdown.clone(),
        );
        // Leader-only: expire, compact and auto-approve agent proposals
        // (#1682), with their audit records.
        reliaburger::bun::proposals::spawn_proposal_reaper(
            Arc::clone(council),
            Some(Arc::clone(&event_store)),
            node_name.clone(),
            shutdown.clone(),
        );
        // Leader-only: the cluster's ACME client (#1667). It seeds the
        // cluster's settings from this node's [ingress] and orders
        // certificates for `tls = "acme"` routes. Followers tick and wait.
        // Reads `acme_ca_root` from disk: off the runtime (review L9).
        let acme_ingress = config.ingress.clone();
        let acme_local = match tokio::task::spawn_blocking(move || acme_ingress.acme_settings())
            .await
        {
            Ok(Ok(settings)) => settings,
            Ok(Err(error)) => {
                reliaburger::diag!(
                    "bun: WARNING: ignoring this node's [ingress] ACME settings: {error}"
                );
                None
            }
            Err(error) => {
                reliaburger::diag!("bun: WARNING: reading the [ingress] ACME settings: {error}");
                None
            }
        };
        // Before the CA validates, the leader checks every node's plain
        // ingress listener answers the challenge, seatless nodes included
        // (#2751). Nodes advertise their API address over gossip; the
        // ingress listens on the same address, on this cluster's port.
        let acme_probe = registry_directory.clone().and_then(|directory| {
            let http_port = config.ingress.http_port;
            reliaburger::bun::acme::IngressProbe::new(move || {
                directory
                    .borrow()
                    .endpoints
                    .values()
                    .map(|endpoints| {
                        std::net::SocketAddr::new(endpoints.api_address.ip(), http_port)
                    })
                    .collect()
            })
            .map_err(|error| reliaburger::diag!("bun: WARNING: no ACME ingress probe: {error}"))
            .ok()
        });
        tokio::spawn(reliaburger::bun::acme::run_acme_loop(
            Arc::clone(council),
            acme_local,
            acme_probe,
            shutdown.clone(),
        ));
        // Leader-only: drop tokens a day past their expiry, never the last
        // Admin (F05 I2). Followers tick too, and do nothing.
        tokio::spawn(reliaburger::bun::token_sweep::run_token_sweep_loop(
            Arc::clone(council),
            Some(Arc::clone(&event_store)),
            node_name.clone(),
            shutdown.clone(),
        ));
        // Leader-only: give each namespace that opted in with
        // `secret_key = true` its first key, re-sealing its values (F05 I4).
        tokio::spawn(reliaburger::bun::namespace_keys::run_namespace_key_loop(
            Arc::clone(council),
            Some(Arc::clone(&event_store)),
            node_name.clone(),
            shutdown.clone(),
        ));
    }
    // Create the log store before the agent adopts anything: its checkpoint
    // tells each adopted instance's forwarder where to resume (#308). (The
    // Mayo store was created above, before the cluster runtime that its
    // rollup worker feeds from.)
    let logs_dir = storage_directory(&config.storage.logs, "logs").await?;

    // Create Arrow/DataFusion log store (SQL queries over logs)
    let log_store_dir = logs_dir.join("parquet");
    tokio::fs::create_dir_all(&log_store_dir)
        .await
        .with_context(|| format!("failed to create log store at {}", log_store_dir.display()))?;
    // Seed the log store with startup events so it's never empty
    let mut log_store_inner = LogStore::new(log_store_dir);
    log_store_inner.append(
        "bun",
        "system",
        reliaburger::ketchup::types::LogStream::Stdout,
        &format!(
            "reliaburger node agent {} started",
            reliaburger::upgrade::version::describe(
                &reliaburger::upgrade::version::compiled_version(),
                reliaburger::upgrade::version::build_commit()
            )
        ),
    );
    log_store_inner.append(
        "bun",
        "system",
        reliaburger::ketchup::types::LogStream::Stdout,
        &format!("runtime: {}", cli.runtime),
    );
    let log_store = Arc::new(RwLock::new(log_store_inner));
    let capture_offsets = log_store.read().await.capture_offsets();
    agent.set_log_sink(log_tx, capture_offsets);
    agent.set_readiness_tracker(readiness.clone());
    agent.set_trust_policy(config.images.trust_policy.clone());
    // F03 U3: an upstream rule with `require_signatures` needs the image's
    // cosign `.sig`, read through the pull-through cache once it exists
    // (below) or straight from the registry. Only where the runtime pulls
    // images, like digest binding.
    let signature_source = runtime_pulls_images.then(|| {
        let credentials = reliaburger::pickle::upstream::resolve_credentials(
            &config.images.external_registries,
            |name| std::env::var(name).ok(),
        );
        reliaburger::pickle::cosign::SignatureSource::new(
            Arc::new(reliaburger::pickle::upstream::OciUpstream::new(
                credentials.clone(),
            )),
            Arc::new(reliaburger::pickle::upstream::OciUpstream::insecure_http(
                credentials,
            )),
        )
    });
    if let Some(source) = &signature_source {
        agent.set_signature_source(source.clone());
    }
    agent.set_records_dir(instances_dir.clone());
    if durable_discovery {
        let directory = data_base.join("discovery");
        if cli.cluster {
            use sha2::{Digest, Sha256};
            let identity = api_identity
                .as_ref()
                .context("durable consumer recovery requires an enrolled identity")?
                .snapshot();
            agent
                .recover_consumer_ownership(
                    &directory,
                    reliaburger::bun::consumer_owners::ConsumerIdentity {
                        node_id: reliaburger::meat::NodeId::new(&identity.node_id),
                        cluster_identity: Sha256::digest(&identity.root_ca_der).into(),
                    },
                )
                .await
                .context("cannot recover durable consumer ownership")?;
        } else {
            agent
                .recover_discovery_ownership(&directory)
                .await
                .context("cannot recover durable discovery ownership")?;
        }
    }
    if let Some(manager) = upgrade_manager.clone() {
        agent.set_upgrade_manager(manager);
    }
    // Adopt workloads that survived a previous bun process (restart or
    // self-upgrade exec) BEFORE the agent loop starts reconciling.
    agent.adopt_recorded_instances().await?;
    let task_runner = agent.delegated_task_runner(&data_base)?;
    let forgotten = task_runner.forget_retired_executors().await;
    if forgotten > 0 {
        reliaburger::diag!("bun: forgot {forgotten} retired executor identities");
    }
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    let task_runner = if let Some(kernel) = agent.delegated_namespace_kernel() {
        task_runner.with_namespace_policy(
            reliaburger::bun::task_namespace::TaskNamespacePolicy::recover(
                kernel,
                &data_base,
                agent.delegated_network(),
                agent.workload_dns(),
            )
            .await?,
        )
    } else {
        task_runner
    };
    let deploy_history = agent.deploy_history_handle();

    // Onion DNS: start the .internal responder when [dns] enables it,
    // resolving from the agent's service-map snapshots.
    if let Some(bound_dns) = bound_dns {
        let service_map_rx = agent.service_map_watch();
        let dns_faults_rx = agent.dns_faults_watch();
        let dns_shutdown = shutdown.clone();
        let dns_addr = bound_dns.local_addr()?;
        reliaburger::diag_stdout!("bun: dns responder ready on {dns_addr}");
        let server = reliaburger::bun::readiness::spawn_owned(
            "dns",
            true,
            readiness.clone(),
            dns_shutdown.clone(),
            {
                let owner_shutdown = dns_shutdown.clone();
                move |ready| async move {
                    ready.ready();
                    bound_dns
                        .run(service_map_rx, dns_faults_rx, owner_shutdown)
                        .await;
                }
            },
        );
        tokio::spawn(async move {
            let outcome = server.await;
            if !dns_shutdown.is_cancelled() {
                match outcome {
                    Ok(()) => reliaburger::diag!("bun: dns responder stopped unexpectedly"),
                    Err(error) => reliaburger::diag!("bun: dns responder task failed: {error}"),
                }
                // Readiness cannot remain true after a critical resolver task
                // exits. Stop the node so gossip/report staleness withdraws
                // the capability instead of scheduling more workloads here.
                dns_shutdown.cancel();
            }
        });
    }

    // For the metrics collection loop, which starts after the agent has
    // moved into its own task. Only a node that serves ingress counts
    // requests per app.
    let collection_routes = config.ingress.enabled.then(|| agent.routing_table_handle());

    // Wrapper ingress: bind the HTTP(S) listeners when [ingress] enables
    // them, sharing the routing table the agent rebuilds on deploys.
    if config.ingress.enabled {
        let routing_table = agent.routing_table_handle();
        // Share the agent's drain tracker with the proxy so retiring backends
        // drain in-flight traffic before the container is killed (DEP5).
        let drains = agent.drains_handle();
        let wrapper_config = config.ingress.to_wrapper_config();
        let ingress_shutdown = shutdown.clone();
        // Active L7 health probes (E): probe each backend off-band and flip its
        // local-health verdict, so ingress fails away from a backend that's up
        // per the service map but not actually answering.
        let probe_routing = routing_table.clone();
        let probe_shutdown = shutdown.clone();
        // Wire the cluster Ingress CA into TLS so `tls = "cluster"` routes are
        // served a cluster-signed cert per SNI (M8), not a self-signed
        // `localhost` cert. Available only in cluster mode (a council + the
        // wrapping IKM to unwrap the Ingress CA key). `tls = "explicit"`
        // routes get the `[ingress]` disk pair instead (#2011).
        let ingress_resolver: Option<std::sync::Arc<dyn rustls::server::ResolvesServerCert>> =
            match &api_council {
                Some(council) => {
                    let lifetime = config.security.ingress_leaf_lifetime();
                    let serial = council
                        .security_state()
                        .await
                        .active_ca(reliaburger::sesame::types::CaRole::Ingress)
                        .map(|ca| ca.serial);
                    match build_ingress_cert_resolver(council, routing_table.clone(), lifetime)
                        .await
                    {
                        Some(inner) => {
                            // The listener keeps this one resolver; an Ingress
                            // CA rotation swaps what's inside it (F04 R2).
                            let reloadable = std::sync::Arc::new(
                                reliaburger::wrapper::tls::ReloadableCertResolver::new(inner),
                            );
                            tokio::spawn(reload_ingress_resolver_on_ca_change(
                                std::sync::Arc::clone(council),
                                routing_table.clone(),
                                lifetime,
                                std::sync::Arc::clone(&reloadable),
                                serial,
                                shutdown.clone(),
                            ));
                            Some(reloadable)
                        }
                        None => None,
                    }
                }
                None => None,
            };
        ingress_cluster_tls_ready = ingress_resolver.is_some();
        // Every node answers the leader's ACME challenges on port 80 from
        // its own replica (#1667).
        let acme_updates =
            api_council
                .as_ref()
                .map(|council| reliaburger::wrapper::acme::IngressAcme {
                    updates: council.acme_updates(),
                    wrapping_key: council.wrapping_ikm().copied(),
                });
        let bound = reliaburger::wrapper::proxy::bind_proxy_with_acme(
            wrapper_config,
            routing_table,
            Some(drains),
            ingress_resolver,
            acme_updates,
            Some(agent.view_lease_handle()),
            ingress_shutdown,
        )
        .await
        .map_err(|e| anyhow::anyhow!("failed to bind ingress listeners: {e}"))?;
        // An ingress node in a cluster may hold a failover address (#2109).
        if let Some(link) = address_link.take() {
            let (declared_tx, declared_rx) =
                tokio::sync::watch::channel(std::collections::BTreeSet::new());
            agent.follow_failover_addresses(
                declared_rx,
                vec![bound.http_addr.port(), bound.https_addr.port()],
            );
            let view_lease = agent.view_lease_handle();
            let mut settings = reliaburger::bun::addresses::HolderSettings::new(
                reliaburger::meat::NodeId(node_name.clone()),
            );
            settings.address_interface = config.ingress.address_interface.clone();
            // A stalled agent loop is reported apart: the Wrapper still
            // serves, so the leader moves the address only to a node that
            // can take it.
            let loop_stalled = reliaburger::bun::addresses::stalled_loop_check(
                loop_meter.heartbeat(),
                reliaburger::bun::addresses::STALLED_LOOP_UNREADY,
            );
            settings.unready = Arc::new(move || {
                (view_lease.is_enforced() && !view_lease.is_valid())
                    .then(|| "this node's view of the cluster has lapsed".to_string())
            });
            settings.stalled = loop_stalled;
            settings.in_flight = bound.in_flight();
            settings.connection_drain = Some(bound.connection_drain());
            settings.ingress_http_port = Some(bound.http_addr.port());
            settings.declared = Some(Arc::new(declared_tx));
            #[cfg(target_os = "linux")]
            let (handover, _) = {
                if reliaburger::grill::rootless::is_rootless() {
                    settings.cannot_hold = Some(
                        "Bun runs rootless: holding an address needs CAP_NET_ADMIN and CAP_NET_RAW"
                            .to_string(),
                    );
                }
                reliaburger::bun::addresses::spawn_address_holder(
                    reliaburger::bun::addresses::HolderTask::new(
                        settings,
                        link,
                        Arc::new(reliaburger::address::layer::LinuxLayer::new()),
                    ),
                    shutdown.clone(),
                )
            };
            #[cfg(not(target_os = "linux"))]
            let (handover, _) = {
                settings.cannot_hold = Some("failover addresses need Linux".to_string());
                reliaburger::bun::addresses::spawn_address_holder(
                    reliaburger::bun::addresses::HolderTask::new(
                        settings,
                        link,
                        Arc::new(reliaburger::address::layer::UnsupportedLayer),
                    ),
                    shutdown.clone(),
                )
            };
            agent.set_address_handover(handover.clone());
            address_handover = Some(handover);
        }
        service_endpoints.ingress_http = Some(format!("http://{}", bound.http_addr));
        service_endpoints.ingress_https = Some(format!("https://{}", bound.https_addr));
        reliaburger::diag_stdout!(
            "bun: ingress listening on http {} / https {}",
            bound.http_addr,
            bound.https_addr
        );
        reliaburger::bun::readiness::spawn_owned(
            "ingress",
            true,
            readiness.clone(),
            shutdown.clone(),
            move |ready| async move {
                ready.ready();

                if let Err(e) = bound.serve().await {
                    reliaburger::diag!("bun: ingress proxy exited with error: {e}");
                }
            },
        );
        tokio::spawn(reliaburger::wrapper::routing::run_health_probes(
            probe_routing,
            reliaburger::wrapper::routing::HealthProbeConfig::default(),
            probe_shutdown,
        ));
    }

    // The loop is what supervises every workload: if it ends, Bun exits and
    // the service manager starts one that adopts them (#2379).
    let owner_failure = reliaburger::bun::readiness::OwnerFailure::default();
    let agent_handle = reliaburger::bun::readiness::spawn_fatal_owned(
        "agent",
        true,
        readiness.clone(),
        shutdown.clone(),
        Arc::clone(&owner_failure),
        move |ready| async move {
            agent.run_with_readiness(ready).await;
        },
    );

    // Tasks that feed the metric/log buffers. They must stop before the final
    // shutdown flush, or a last record can be appended *after* the flush and
    // lost (M22) — the join set above doesn't cover them, so we abort them
    // explicitly just before flushing.
    let mut feeder_handles: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    // Drain container log lines from the agent into the LogStore. The store
    // skips lines it already holds, which a forwarder re-reads after a restart.
    // A busy buffer wakes the flush task early (#2057), so a burst reaches
    // Parquet long before the buffer's caps shed anything.
    let log_flush_now = Arc::new(tokio::sync::Notify::new());
    {
        let drain_store = Arc::clone(&log_store);
        let flush_now = Arc::clone(&log_flush_now);
        feeder_handles.push(tokio::spawn(async move {
            while let Some(rec) = log_rx.recv().await {
                let flush_wanted = {
                    let mut store = drain_store.write().await;
                    store.ingest(&rec);
                    store.flush_wanted()
                };
                if flush_wanted {
                    flush_now.notify_one();
                }
            }
        }));
    }

    reliaburger::diag_stdout!("bun: observability enabled (metrics + logs + alerts)");

    // Spawn metrics collection task
    let collection_mayo = Arc::clone(&mayo_store);
    // Clamp to ≥1s: a zero period makes `tokio::time::interval` panic (OBS4).
    let collection_interval = config.metrics.collection_interval_secs.max(1);
    let collection_shutdown = shutdown.clone();
    let collection_cmd_tx = cmd_tx.clone();
    let collection_node = node_name.clone();
    let collection_loop_meter = Arc::clone(&loop_meter);
    // Job counters and usage for the attempts this node runs, shared by the
    // task-array executor (which counts), this loop (which exports and
    // measures) and `relish top` (which reads the latest usage).
    let job_telemetry = Arc::new(reliaburger::mayo::job_metrics::JobTelemetry::default());
    let collection_jobs = Arc::clone(&job_telemetry);
    let collection_logs = Arc::clone(&log_store);
    feeder_handles.push(tokio::spawn(async move {
        // Off the runtime: the first refresh reads every process on the host.
        let Ok(mut collector) = tokio::task::spawn_blocking(SystemCollector::new).await else {
            reliaburger::diag!("bun: metrics collector failed to start");
            return;
        };
        let mut job_cgroups = reliaburger::mayo::job_metrics::CgroupCpu::default();
        let mut instance_cgroups = reliaburger::mayo::job_metrics::CgroupCpu::default();
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(collection_interval));
        let mut flush_schedule = reliaburger::mayo::flush_schedule::FlushSchedule::new(
            reliaburger::mayo::flush_schedule::METRICS_FLUSH_INTERVAL,
            reliaburger::mayo::flush_schedule::METRICS_FLUSH_ROWS,
            std::time::Instant::now(),
        );
        loop {
            tokio::select! {
                _ = collection_shutdown.cancelled() => break,
                _ = tick.tick() => {
                    collector = match collector.refreshed().await {
                        Ok(collector) => collector,
                        // A panic in sysinfo took the collector with it.
                        Err(error) => {
                            reliaburger::diag!("bun: metrics refresh failed: {error}");
                            match tokio::task::spawn_blocking(SystemCollector::new).await {
                                Ok(collector) => collector,
                                Err(_) => break,
                            }
                        }
                    };
                    let mut samples = collector.collect_node_metrics();

                    // Per-app metrics (OBS3): ask the agent for its running
                    // instances and collect per-process CPU/memory for each one
                    // with a PID, labelled `namespace/app`. Without this only
                    // node-level metrics existed, so the autoscaler and the
                    // per-app dashboards had no signal. The labelling itself
                    // lives in `collect_instance_metrics` so it's unit-tested,
                    // and the cluster tests drive this same call.
                    samples.extend(
                        collector
                            .collect_agent_instance_metrics(
                                &collection_cmd_tx,
                                &collection_node,
                                &mut instance_cgroups,
                            )
                            .await,
                    );

                    // Job counters and histograms for the attempts this node
                    // ran, and CPU and memory for the ones running now,
                    // labelled by namespace, definition, profile and node only.
                    samples.extend(collection_jobs.samples(&collection_node));
                    samples.extend(collection_jobs.sample_usage(
                        &collector,
                        &mut job_cgroups,
                        &collection_node,
                    ));

                    // Ingress metrics (E): fold the wrapper's process-global
                    // request counters into the same time series.
                    let ingress =
                        reliaburger::wrapper::metrics::global_ingress_metrics().snapshot();
                    for (name, value) in [
                        ("ingress_requests_total", ingress.total),
                        ("ingress_requests_in_flight", ingress.in_flight),
                        ("ingress_responses_1xx", ingress.status_1xx),
                        ("ingress_responses_2xx", ingress.status_2xx),
                        ("ingress_responses_3xx", ingress.status_3xx),
                        ("ingress_responses_4xx", ingress.status_4xx),
                        ("ingress_responses_5xx", ingress.status_5xx),
                    ] {
                        samples.push(reliaburger::mayo::collector::CollectedMetric {
                            key: reliaburger::mayo::types::MetricKey::simple(name),
                            value: value as f64,
                        });
                    }

                    // The same per app, for the apps this node routes to.
                    if let Some(routes) = &collection_routes {
                        let routed = routes.read().await.routed_apps();
                        samples.extend(
                            reliaburger::wrapper::app_metrics::global_app_metrics().samples(
                                &collection_node,
                                &routed,
                                std::time::Instant::now(),
                            ),
                        );
                    }

                    // Log lines the log store dropped because its buffer
                    // was full (#2057): zero unless it fell behind.
                    samples.push(reliaburger::mayo::collector::CollectedMetric {
                        key: reliaburger::mayo::types::MetricKey::simple(
                            "ketchup_log_lines_dropped_total",
                        ),
                        value: collection_logs.read().await.dropped_lines() as f64,
                    });

                    // How long the agent loop's turns take, by branch. A long
                    // turn holds every caller, so this is the loop's health.
                    samples.extend(collection_loop_meter.samples());

                    // How old each standby copy this node is the home of
                    // is (#2114), for the `standby_stale` rule.
                    samples.extend(reliaburger::standby::gauge::samples(&collection_node));

                    // The leader's withdrawal ledger (zero on followers).
                    for (name, value) in
                        reliaburger::cluster::orchestrate::withdrawal_ledger_gauge().samples()
                    {
                        samples.push(reliaburger::mayo::collector::CollectedMetric {
                            key: reliaburger::mayo::types::MetricKey::simple(name),
                            value,
                        });
                    }

                    let buffered = {
                        let mut store = collection_mayo.write().await;
                        for m in &samples {
                            store.insert_now(&m.key, m.value);
                        }
                        store.buffer_len()
                    };

                    // Flush to Parquet every ten minutes, or sooner once the
                    // buffer is large (#2587); queries read the buffer
                    // meanwhile. `flush_off_lock` drains under a brief lock
                    // then writes outside it, so queries don't starve (OBS5).
                    let now = std::time::Instant::now();
                    if flush_schedule.due(now, buffered) {
                        let result =
                            reliaburger::mayo::store::flush_off_lock(&collection_mayo).await;
                        if let Err(e) = &result {
                            reliaburger::diag!("bun: metrics flush error: {e}");
                        }
                        flush_schedule.attempted(now, result.is_ok());
                    }
                }
            }
        }
    }));

    // Scrape this node's own instances of apps that declare `metrics` (Z6.5).
    // The loop asks the agent for targets over the command channel and does
    // the HTTP work itself, so a slow or hung app never stalls the agent.
    // Each request is bounded by half the interval (at most 5 s), so a sweep
    // finishes before the next one is due.
    {
        let scrape_mayo = Arc::clone(&mayo_store);
        let interval =
            std::time::Duration::from_secs(config.metrics.app_scrape_interval_secs.max(1));
        let timeout = (interval / 2).clamp(
            std::time::Duration::from_millis(500),
            std::time::Duration::from_secs(5),
        );
        let scrape_shutdown = shutdown.clone();
        let scrape_cmd_tx = cmd_tx.clone();
        let scrape_node = node_name.clone();
        feeder_handles.push(tokio::spawn(async move {
            let client = reliaburger::http_client::builder()
                .timeout(timeout)
                .build()
                .unwrap_or_default();
            let mut tick = tokio::time::interval(interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = scrape_shutdown.cancelled() => break,
                    _ = tick.tick() => {
                        let (response, targets) = tokio::sync::oneshot::channel();
                        if scrape_cmd_tx
                            .send(reliaburger::bun::agent::AgentCommand::ScrapeTargets { response })
                            .await
                            .is_err()
                        {
                            break;
                        }
                        let Ok(targets) = targets.await else { continue };
                        if targets.is_empty() {
                            continue;
                        }
                        reliaburger::mayo::scrape::scrape_app_targets(
                            &scrape_mayo,
                            &client,
                            &targets,
                            &scrape_node,
                            timeout,
                        )
                        .await;
                    }
                }
            }
        }));
    }

    // Spawn Prometheus scrape task (E). Only when targets are configured —
    // an empty list means scraping is disabled and no loop is spawned.
    if !config.metrics.scrape_targets.is_empty() {
        let scrape_mayo = Arc::clone(&mayo_store);
        let scrape_interval = config.metrics.scrape_interval_secs.max(1);
        let scrape_shutdown = shutdown.clone();
        let scrape_targets: Vec<(String, String)> = config
            .metrics
            .scrape_targets
            .iter()
            .map(|t| (t.job.clone(), t.url.clone()))
            .collect();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(scrape_interval));
            loop {
                tokio::select! {
                    _ = scrape_shutdown.cancelled() => break,
                    _ = tick.tick() => {
                        reliaburger::mayo::scrape::scrape_once(&scrape_mayo, &scrape_targets).await;
                    }
                }
            }
        });
    }

    // Spawn log store flush task: every 60s, and whenever the buffer asks.
    // After a failed flush only the tick retries, so a full disk doesn't
    // turn every ingested line into another failing flush.
    let log_flush_store = Arc::clone(&log_store);
    let log_flush_shutdown = shutdown.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        let mut flush_failing = false;
        loop {
            tokio::select! {
                _ = log_flush_shutdown.cancelled() => break,
                _ = tick.tick() => {}
                _ = log_flush_now.notified(), if !flush_failing => {}
            }
            // Drain under the lock, write off it (M7): the sync Parquet
            // encode + fsync no longer runs while the write lock is held,
            // so log appends and queries aren't starved during a flush.
            flush_failing =
                match reliaburger::ketchup::log_store::flush_shared(&log_flush_store).await {
                    Ok(_) => false,
                    Err(e) => {
                        reliaburger::diag!("bun: log flush error: {e}");
                        true
                    }
                };
        }
    });

    // Spawn rollup store flush task (H6). The aggregator only ingests cluster
    // rollups into memory; without this a restart loses all rollup history, the
    // 1M-row buffer cap silently drops the oldest data, and the rollup-retention
    // prune finds no Parquet to act on. Check once a minute, flush every ten
    // minutes or sooner once the buffer is large (#2587), and once more on a
    // graceful shutdown so the last window survives.
    let rollup_flush_handle = api_rollup_store.clone().map(|rollup_store| {
        let rollup_flush_shutdown = shutdown.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
            tick.tick().await; // skip the immediate first tick
            let mut flush_schedule = reliaburger::mayo::flush_schedule::FlushSchedule::new(
                reliaburger::mayo::flush_schedule::ROLLUP_FLUSH_INTERVAL,
                reliaburger::mayo::flush_schedule::ROLLUP_FLUSH_ROWS,
                std::time::Instant::now(),
            );
            loop {
                tokio::select! {
                    _ = rollup_flush_shutdown.cancelled() => {
                        if let Err(e) = reliaburger::mayo::rollup_store::flush_off_lock(&rollup_store).await {
                            reliaburger::diag!("bun: final rollup flush error: {e}");
                        }
                        break;
                    }
                    _ = tick.tick() => {
                        let buffered = rollup_store.read().await.buffer_len();
                        let now = std::time::Instant::now();
                        if !flush_schedule.due(now, buffered) {
                            continue;
                        }
                        // The write runs outside the store lock, so the
                        // aggregator's ingest and queries go on (#2443).
                        let result = reliaburger::mayo::rollup_store::flush_off_lock(&rollup_store).await;
                        if let Err(e) = &result {
                            reliaburger::diag!("bun: rollup flush error: {e}");
                        }
                        flush_schedule.attempted(now, result.is_ok());
                    }
                }
            }
        })
    });

    // Metrics retention (H7). Prune Parquet whose newest datapoint is older
    // than the configured window, keyed on the data's own timestamp (O12) — not
    // the file mtime the disk-pressure path uses, which a touch/copy or clock
    // skew can push forward and so silently drop in-range data. Disk-pressure
    // relief (`check_and_relieve`) stays separate for emergency reclamation.
    if config.metrics.retention_days > 0 {
        let retention_mayo = Arc::clone(&mayo_store);
        let retention_days = config.metrics.retention_days;
        let retention_shutdown = shutdown.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(3600));
            tick.tick().await; // skip the immediate first tick
            loop {
                tokio::select! {
                    _ = retention_shutdown.cancelled() => break,
                    _ = tick.tick() => {
                        let now_secs = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs();
                        let before = now_secs.saturating_sub(u64::from(retention_days) * 86_400);
                        let store = retention_mayo.read().await;
                        match store.prune(before).await {
                            Ok(n) if n > 0 => reliaburger::diag_stdout!(
                                "bun: metrics retention pruned {n} file(s) older than {retention_days}d"
                            ),
                            Ok(_) => {}
                            Err(e) => reliaburger::diag!("bun: metrics retention prune error: {e}"),
                        }
                    }
                }
            }
        });
    }

    // Spawn log export task (if configured)
    if let Some(ref export_path) = config.logs.export_path {
        let export_store = Arc::clone(&log_store);
        let export_shutdown = shutdown.clone();
        let export_dest = export_path.clone();
        // Clamp to ≥1s: a zero period makes `tokio::time::interval` panic (OBS4).
        let export_interval =
            std::time::Duration::from_secs(config.logs.export_interval_secs.max(1));
        let node_id = config
            .node
            .name
            .clone()
            .unwrap_or_else(|| "local".to_string());
        reliaburger::diag_stdout!(
            "bun: log export enabled → {export_dest} (every {}s)",
            config.logs.export_interval_secs
        );
        tokio::spawn(async move {
            use reliaburger::ketchup::export::{ExportCheckpoint, export_logs};
            let mut tick = tokio::time::interval(export_interval);
            // Skip first tick (fires immediately)
            tick.tick().await;
            let mut checkpoint = ExportCheckpoint::default();
            loop {
                tokio::select! {
                    _ = export_shutdown.cancelled() => break,
                    _ = tick.tick() => {
                        let data_dir = export_store.read().await.data_dir().to_path_buf();
                        match export_logs(&data_dir, &export_dest, &node_id, &mut checkpoint).await {
                            Ok(result) if result.files_exported > 0 => {
                                reliaburger::diag_stdout!("bun: exported {} log file(s) to {}", result.files_exported, export_dest);
                            }
                            // Disk-pressure relief (or a manual export) holds the
                            // checkpoint and is shipping these same files; the
                            // next tick picks up anything it missed.
                            Err(reliaburger::ketchup::types::KetchupError::ExportBusy) => {}
                            Err(e) => reliaburger::diag!("bun: log export error: {e}"),
                            _ => {}
                        }
                    }
                }
            }
        });
    }

    // Spawn disk pressure check task (every 5 minutes)
    // Exports un-exported files before pruning, so data is never lost.
    // A failing export holds that store's retention; `relish wtf` reports
    // it from these holds (#2062).
    let export_holds = reliaburger::bun::diagnostics::ExportHolds::default();
    {
        let dp_export_holds = export_holds.clone();
        let dp_log_store = Arc::clone(&log_store);
        let dp_mayo_store = Arc::clone(&mayo_store);
        let dp_shutdown = shutdown.clone();
        let log_export_path = config.logs.export_path.clone();
        let log_max_bytes = config.logs.max_storage_mb * 1024 * 1024;
        let log_retention_days = config.logs.retention_days;
        let metrics_export_path = config.metrics.export_path.clone();
        let metrics_max_bytes = config.metrics.max_storage_mb * 1024 * 1024;
        let metrics_retention_days = config.metrics.retention_days;
        let dp_node_id = config
            .node
            .name
            .clone()
            .unwrap_or_else(|| "local".to_string());
        let dp_pressured_tx = disk_pressured_tx.clone();
        // Resignation follows the filesystem the Raft log lives on (#510).
        let dp_raft_dir = config.storage.data.join("raft");
        // Rollup retention (E): expire aggregated rollups older than the
        // configured window. Only present in cluster mode; 0 hours = keep all.
        let dp_rollup_store = api_rollup_store.clone();
        let rollup_retention_hours = config.metrics.rollup_retention_hours;
        tokio::spawn(async move {
            use reliaburger::bun::disk_pressure::{
                DiskPressureResignation, FilesystemUsage, ResignationVerdict, check_and_relieve,
            };
            use reliaburger::ketchup::export::ExportCheckpoint;
            let tick_period = std::time::Duration::from_secs(300);
            let mut tick = tokio::time::interval(tick_period);
            // Council resignation waits for two sustained ticks (~10 min) over
            // the threshold before advertising, so a transient spike doesn't
            // churn the council (12b.2 T3).
            let mut resignation = DiskPressureResignation::new(tick_period * 2);
            tick.tick().await; // skip first immediate tick

            let log_store_guard = dp_log_store.read().await;
            let log_data_dir = log_store_guard.data_dir().to_path_buf();
            drop(log_store_guard);
            let mut log_checkpoint = ExportCheckpoint::default();

            let mayo_store_guard = dp_mayo_store.read().await;
            let mayo_data_dir = mayo_store_guard.data_dir().to_path_buf();
            drop(mayo_store_guard);
            let mut mayo_checkpoint = ExportCheckpoint::default();

            loop {
                tokio::select! {
                    _ = dp_shutdown.cancelled() => break,
                    _ = tick.tick() => {
                        // Check log disk pressure
                        let log_result = check_and_relieve(
                            &log_data_dir,
                            log_export_path.as_deref(),
                            &dp_node_id,
                            &mut log_checkpoint,
                            log_max_bytes,
                            log_retention_days,
                        )
                        .await;
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs();
                        dp_export_holds.record("logs", log_result.export_error.is_some(), now);
                        if let Some(error) = &log_result.export_error {
                            reliaburger::diag!(
                                "bun: log export failed during disk pressure: {error}; \
                                 no log files are pruned until an export works"
                            );
                        }
                        if log_result.files_pruned > 0 {
                            reliaburger::diag_stdout!(
                                "bun: disk pressure — pruned {} log file(s), reclaimed {} bytes",
                                log_result.files_pruned, log_result.bytes_reclaimed
                            );
                        }

                        // Check metrics disk pressure
                        let metrics_result = check_and_relieve(
                            &mayo_data_dir,
                            metrics_export_path.as_deref(),
                            &dp_node_id,
                            &mut mayo_checkpoint,
                            metrics_max_bytes,
                            metrics_retention_days,
                        )
                        .await;
                        dp_export_holds.record(
                            "metrics",
                            metrics_result.export_error.is_some(),
                            now,
                        );
                        if let Some(error) = &metrics_result.export_error {
                            reliaburger::diag!(
                                "bun: metrics export failed during disk pressure: {error}; \
                                 no metrics files are pruned until an export works"
                            );
                        }
                        if metrics_result.files_pruned > 0 {
                            reliaburger::diag_stdout!(
                                "bun: disk pressure — pruned {} metrics file(s), reclaimed {} bytes",
                                metrics_result.files_pruned, metrics_result.bytes_reclaimed
                            );
                        }

                        // Rollup retention (E): drop aggregated rollups older
                        // than the configured window (0 hours keeps all).
                        if let Some(rollup) = &dp_rollup_store
                            && rollup_retention_hours > 0
                        {
                            let retention = std::time::Duration::from_secs(
                                rollup_retention_hours as u64 * 3600,
                            );
                            match rollup
                                .read()
                                .await
                                .prune_expired(std::time::SystemTime::now(), retention)
                                .await
                            {
                                Ok(pruned) if pruned > 0 => {
                                    reliaburger::diag_stdout!("bun: pruned {pruned} expired rollup(s)");
                                }
                                Ok(_) => {}
                                Err(e) => reliaburger::diag!("bun: rollup prune error: {e}"),
                            }
                        }

                        // Council resignation (12b.2 T3): a voter resigns when
                        // the filesystem under its Raft log is nearly full, the
                        // point where appends start failing. The stores'
                        // `max_storage_mb` caps are retention limits that
                        // export-and-prune enforce above; a store over its cap
                        // on a mostly empty disk is no reason to resign (#510).
                        let council_disk = match FilesystemUsage::measure(&dp_raft_dir).await {
                            Ok(usage) => Some(usage),
                            Err(error) => {
                                reliaburger::diag!(
                                    "bun: could not measure disk usage under {}: {error}",
                                    dp_raft_dir.display()
                                );
                                None
                            }
                        };
                        let over_threshold = council_disk.is_some_and(|usage| usage.is_pressured());
                        let verdict = resignation.observe(over_threshold, std::time::Instant::now());
                        let should_resign = verdict == ResignationVerdict::Resign;
                        if *dp_pressured_tx.borrow() != should_resign {
                            if let (true, Some(usage)) = (should_resign, council_disk) {
                                reliaburger::diag_stdout!(
                                    "bun: sustained disk pressure on {} ({}% used, {} bytes free) — advertising council resignation",
                                    dp_raft_dir.display(),
                                    usage.used_percent(),
                                    usage.available_bytes
                                );
                            } else {
                                reliaburger::diag_stdout!("bun: disk pressure cleared — withdrawing council resignation");
                            }
                            let _ = dp_pressured_tx.send(should_resign);
                        }
                    }
                }
            }
        });
    }

    // Start the API server.
    //
    // AUTH3 fail-closed: an empty user-token store leaves the API wide open
    // (the middleware's bootstrap window). That's fine on loopback, but a
    // routable listener would expose every administrative route. Standalone
    // has already checked this before subsystem startup; this second boundary
    // covers the token state loaded from Raft in cluster mode.
    let no_tokens = api_token_store.read().await.is_empty();
    if no_tokens {
        refuse_open_non_loopback_bind(&cli.listen)?;
    }
    let listener = api_socket
        .listen(1024)
        .with_context(|| format!("failed to listen for Bun API on {}", cli.listen))?;
    reliaburger::diag_stdout!("bun: API server listening on {}", listener.local_addr()?);

    // L10: the catalog used to be `default()` on every boot — image
    // metadata evaporated on restart. Load the persisted copy; a
    // corrupt file aborts startup rather than silently orphaning blobs.
    // Persist the catalog under `data_base` — the resolved writable base — not
    // `config.storage.data` directly (M22). When storage.data is unwritable the
    // node falls back to a user data dir; writing the catalog to the raw
    // storage.data would then fail every GC/manifest persist at runtime.
    let catalog_path = data_base.join("pickle-catalog.json");
    let loaded_catalog = ManifestCatalog::load_from(&catalog_path)
        .map_err(|e| anyhow::anyhow!("failed to load pickle catalog: {e}"))?;
    if !loaded_catalog.manifests.is_empty() {
        reliaburger::diag_stdout!(
            "bun: pickle catalog loaded ({} manifests)",
            loaded_catalog.manifests.len()
        );
    }
    let pickle_catalog: Arc<RwLock<ManifestCatalog>> = Arc::new(RwLock::new(loaded_catalog));

    // Create the alert evaluator (shared between the API and the
    // evaluation loop so /v1/alerts always reflects current state).
    // Firing alerts survive a restart, so a condition that clears while
    // Bun is down still gets its resolve sent (#2478).
    let alerts_state_path = data_base.join("alerts-firing.json");
    let alerts: Option<Arc<RwLock<AlertEvaluator>>> = if config.metrics.alerts_enabled {
        let mut evaluator = AlertEvaluator::with_thresholds(&config.alerts.thresholds);
        // BLOCKING-OK: startup, before the evaluation loop runs; one small file
        let restored = evaluator.restore_firing(&alerts_state_path);
        if restored > 0 {
            reliaburger::diag_stdout!("bun: {restored} firing alert(s) restored");
        }
        // A restored standby alert whose series this node no longer writes
        // ends on a 0 at the first collection tick (review of #3364).
        reliaburger::standby::gauge::remember_written(&node_name, evaluator.firing_series());
        Some(Arc::new(RwLock::new(evaluator)))
    } else {
        None
    };

    // Cloned for the GC task (asks the agent for actively deployed images).
    let gc_cmd_tx = cmd_tx.clone();

    // F03 U1: an apply this node leads binds each image tag to the digest it
    // names now, so every node, restart and replacement pulls the same
    // bytes. Only when this node's own runtime pulls images; a cluster runs
    // one runtime kind, so the leader's speaks for every node. Loopback
    // registries are asked over plain HTTP, the way the runtime pulls them.
    let image_binder = runtime_pulls_images.then(|| {
        let credentials = reliaburger::pickle::upstream::resolve_credentials(
            &config.images.external_registries,
            |name| std::env::var(name).ok(),
        );
        reliaburger::pickle::binding::ImageBinder::new(
            Arc::new(reliaburger::pickle::upstream::OciUpstream::new(
                credentials.clone(),
            )),
            Arc::new(reliaburger::pickle::upstream::OciUpstream::insecure_http(
                credentials,
            )),
        )
        .with_policy(config.images.trust_policy.clone())
    });

    // GitOps (L13, #693): every cluster node runs the sync loop. The
    // configuration lives in Raft, so a leader without its own [gitops]
    // still syncs the cluster's repository; a node's [gitops] only seeds
    // Raft when the cluster has none. The API gets a webhook sender that
    // nudges the loop, and this node's local-config check for `relish wtf`.
    // The webhook validator authenticates public webhook POSTs by the
    // cluster's `webhook_secret` HMAC (GIT3), taken from Raft on each
    // request; with no secret anywhere the public route fails closed.
    let mut gitops_webhook_validator = None;
    let mut gitops_local_check = None;
    let gitops_webhook_tx = if let Some(council) = api_council.clone() {
        let (webhook_tx, webhook_rx) = mpsc::channel::<()>(16);
        let local = config.gitops.clone();
        let validator = match &local {
            Some(gitops) => match gitops.webhook_secret.as_deref() {
                Some(secret) => reliaburger::lettuce::webhook::WebhookValidator::new(
                    secret,
                    gitops.webhook_rate_limit,
                ),
                None => reliaburger::lettuce::webhook::WebhookValidator::unkeyed(
                    gitops.webhook_rate_limit,
                ),
            },
            None => reliaburger::lettuce::webhook::WebhookValidator::unkeyed(10),
        };
        gitops_webhook_validator = Some(std::sync::Arc::new(tokio::sync::Mutex::new(validator)));
        let sync = reliaburger::lettuce::runner::spawn_gitops_sync(
            council,
            local,
            webhook_rx,
            config.storage.data.clone(),
            shutdown.clone(),
            image_binder.clone(),
        );
        gitops_local_check = Some(sync.local_check);
        reliaburger::diag_stdout!(
            "bun: gitops sync loop started (it syncs only if the cluster has a [gitops] configuration)"
        );
        Some(webhook_tx)
    } else {
        None
    };

    // The upgrade verification below starts after the API task, by which
    // point `cmd_tx` has moved into the API state. Only a replacement that
    // has something to verify keeps a sender for it.
    let upgrade_verify_tx = upgrade_verify.as_ref().map(|_| cmd_tx.clone());

    // Cluster apps live in Raft; jobs always belong to the receiving node.
    let local_lease_file = if api_council.is_some() {
        "node-test-leases.json"
    } else {
        "test-leases.json"
    };
    let local_test_leases = reliaburger::testkit::lease::LocalLeaseStore::open(
        config.storage.data.join(local_lease_file),
    )
    .await
    .map_err(|error| anyhow::anyhow!("failed to open test lease store: {error}"))?;
    // Delegated tasks share the agent runtime and resource commitments;
    // detailed outcomes remain in durable worker ledgers.
    let task_arrays = Arc::new(
        reliaburger::bun::task_array_leader::TaskArrayService::new(Some(Arc::new(
            reliaburger::bun::task_array_node::TaskArrayNode::new(
                reliaburger::bun::task_array_node::TaskArrayNodeConfig::for_data_dir(
                    &data_base,
                    config.process_workloads.clone(),
                ),
                reliaburger::bun::task_array_node::NodeRunner::Owned(Box::new(task_runner)),
            )
            .with_budget(execution_budget)
            .with_telemetry(Arc::clone(&job_telemetry))
            // A stopping Bun starts no new attempts, so the stop window
            // can't use up a task's retries (#1965). Running attempts
            // carry on: the restart's ledger and replay cover them.
            .with_draining(shutdown.child_token()),
        )))
        .with_job_notifier(WebhookDispatcher::new(
            reliaburger::http_client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .unwrap_or_default(),
            config.alerts.destinations.clone(),
            config.cluster.name.clone(),
        ))
        .with_trust_policy(config.images.trust_policy.clone())
        .with_signature_source(signature_source.clone())
        .with_storage(&data_base)
        .await?,
    );
    // A clustered node's leader loop can now tell when a draining node has
    // emptied: which members have gone, and the chunks each still runs.
    if let Some(known_members) = &api_known_members {
        drain_view.set(known_members.clone(), Some(Arc::clone(&task_arrays)));
    }
    if let Some(node) = &task_arrays.node {
        job_capabilities_tx.send_replace(Some(node.job_capabilities()));
    }
    // The leader's OS rollout loop (W6), beside the orchestrator. It reads
    // the task-array leader's live job-chunk counts, so it's spawned once
    // that service exists (#661, #3098).
    if let (Some(council), Some(membership_rx), Some(aggregated_rx), Some(known_members)) = (
        api_council.clone(),
        upgrade_membership_rx.clone(),
        api_aggregated_rx.clone(),
        api_known_members.clone(),
    ) {
        let control = reliaburger::os::rollout::HttpOsControl::new(
            cluster_http.clone(),
            service_token.clone(),
        );
        tokio::spawn(reliaburger::os::rollout::run_rollout(
            council,
            control,
            node_name.clone(),
            reliaburger::os::rollout::LeaderViews {
                membership_rx,
                aggregated_rx,
                task_arrays: Arc::clone(&task_arrays),
                known_members,
            },
            shutdown.clone(),
        ));
    }
    // A job lease's cleanup stops and forgets its jobs in these arrays.
    let local_lease_reaper = reliaburger::testkit::lease::spawn_local_lease_reaper(
        local_test_leases.clone(),
        cmd_tx.clone(),
        Some(Arc::clone(&task_arrays)),
        shutdown.clone(),
    );
    let cluster_lease_reaper = api_council.as_ref().map(|council| {
        reliaburger::testkit::lease::spawn_cluster_lease_reaper(
            Arc::clone(council),
            shutdown.clone(),
        )
    });
    let lease_reaper_handle = async move {
        let _ = local_lease_reaper.await;
        if let Some(handle) = cluster_lease_reaper {
            let _ = handle.await;
        }
    };

    // What this node can actually do, for `/v1/capabilities` (Phase 15).
    // Everything here is observed at startup rather than assumed: a
    // capability report that overstates is worse than none, because it turns
    // "this cluster can't" into "this test mysteriously fails".
    let diagnostic_storage_paths = [
        ("data", &config.storage.data),
        ("images", &config.storage.images),
        ("logs", &config.storage.logs),
        ("metrics", &config.storage.metrics),
        ("volumes", &config.storage.volumes),
    ]
    .into_iter()
    .map(
        |(domain, path)| reliaburger::bun::diagnostics::DiagnosticStoragePath {
            domain: domain.to_string(),
            path: path.clone(),
        },
    )
    .collect();
    let mut registry_bind = reliaburger::pickle::capability::plan_registry_bind(
        &config.images.registry_bind,
        config.images.registry_port,
        registry_cluster_advertise,
    )
    .map_err(|error| anyhow::anyhow!("invalid Pickle registry listener: {error}"))?;
    let pickle_listener = bind_registry_listener(registry_bind.listen_addr).await?;
    registry_bind.listen_addr = pickle_listener.local_addr()?;
    let registry_addr = registry_bind.listen_addr;
    service_endpoints.registry = Some(format!("{registry_scheme}://{registry_addr}"));
    let static_capabilities = reliaburger::bun::capabilities::StaticCapabilities {
        service_endpoints,
        node_id: node_name.clone(),
        cluster_name: config.cluster.name.clone(),
        cluster_mode: cli.cluster,
        environment: config.cluster.environment.clone(),
        container_runtime: runtime_kind.to_string(),
        runtime_version,
        rootless,
        kernel: host_kernel,
        architecture: std::env::consts::ARCH.to_string(),
        // Whether the programs actually loaded and attached, not merely
        // whether the operator asked for them.
        ebpf: ebpf_loaded,
        ingress: config.ingress.enabled,
        ingress_cluster_tls: ingress_cluster_tls_ready,
        ingress_explicit_tls: config.ingress.tls_cert.is_some() && config.ingress.tls_key.is_some(),
        // The perimeter firewall is Linux-only and disabled in rootless
        // mode, matching `BunAgent`'s own `perimeter_config` decision.
        firewall: {
            #[cfg(target_os = "linux")]
            {
                !reliaburger::grill::rootless::is_rootless()
            }
            #[cfg(not(target_os = "linux"))]
            {
                false
            }
        },
        // Identity work dead-ends without a wrapping IKM to unwrap CA keys
        // with, so that — not config — is the real signal.
        identity: api_council
            .as_ref()
            .and_then(|council| council.wrapping_ikm())
            .is_some(),
        // Host execution is deny-by-default: an empty allowlist refuses
        // every process workload.
        process_workloads: host_workloads_enabled(runtime_kind, &config.process_workloads),
        // CPU/memory/disk faults need writable cgroup v2 control files.
        cgroup_faults: {
            #[cfg(target_os = "linux")]
            {
                !rootless && std::path::Path::new("/sys/fs/cgroup/cgroup.controllers").exists()
            }
            #[cfg(not(target_os = "linux"))]
            {
                false
            }
        },
        node_pressure: node_pressure_available,
        registry_signatures_required: config.images.trust_policy.require_signatures,
        image_mirrors: config.images.mirrors.clone(),
        diagnostics: reliaburger::bun::diagnostics::DiagnosticStaticEvidence {
            storage_paths: diagnostic_storage_paths,
            node_certificate: None,
            export_holds: export_holds.clone(),
            image_store: cluster_image_store
                .as_ref()
                .map(reliaburger::grill::ImageStore::status)
                .unwrap_or_default(),
            archives_volumes: config.storage.snapshots.interval_secs > 0
                && config.storage.snapshots.upload_url.is_some(),
        },
        test_policy: config.testing.clone(),
        token_lifetime: config.security.token_lifetime(),
        profile: config.resources.profile,
        spec_redaction: config.security.spec_redaction,
        app_scrape_interval_secs: config.metrics.app_scrape_interval_secs,
    };

    // Enable workload-JWT bearer authentication when the cluster has an OIDC
    // signing config (PKI10): a workload presenting a cluster-minted identity
    // token authenticates to the API as itself, confined read-only to its own
    // app/namespace. Absent an OIDC config (single-node / pre-init) this stays
    // `None` and the token/session paths are unchanged.
    let jwt_verifier = match &api_council {
        Some(council) => council
            .security_state()
            .await
            .oidc_signing_config
            .clone()
            .map(|oidc| {
                reliaburger::sesame::auth::WorkloadJwtVerifier::new(oidc, &config.cluster.name)
            }),
        None => None,
    };
    // The verifier's keys follow the council, on the token store's 5 s
    // cadence: after `relish identity rotate-signing-key` the new key's
    // tokens verify here, and the old key's stop once its window ends (#709).
    // Clones share the keys, so refreshing this one refreshes the router's.
    if let (Some(verifier), Some(council)) = (jwt_verifier.clone(), api_council.clone()) {
        let shutdown = shutdown.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(5));
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = ticker.tick() => {
                        let state = council.security_state().await;
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map_or(0, |elapsed| elapsed.as_secs());
                        verifier.refresh(&state, now);
                    }
                }
            }
        });
    }

    let leader_directory = registry_directory.clone().map(api::LeaderDirectory);
    let registry_forwarder = if let Some(directory) = registry_directory {
        // Like `cluster_http`, a fresh connection pool after each leaf
        // renewal, so a proposal never goes out with a retired leaf (#2713).
        let http = match &api_identity {
            Some(identity) => reliaburger::cluster::ClusterHttp::live(
                identity.clone(),
                crl_refresh.clone().unwrap_or_default(),
            )?,
            None => reliaburger::cluster::ClusterHttp::plaintext_with_client(
                reliaburger::http_client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()?,
            ),
        }
        .with_bearer(service_token.clone());
        Some(reliaburger::pickle::authority::RegistryForwarder::new(
            http, directory,
        ))
    } else {
        None
    };
    // The leader's registry endpoints accept only mTLS node certificates, so
    // a plaintext cluster's registry can't forward or replicate (#792). Say
    // so once here; the reaper and `relish wtf` carry it on.
    let registry_needs_mtls = registry_forwarder
        .as_ref()
        .is_some_and(|forwarder| forwarder.requires_mtls());
    if registry_needs_mtls {
        reliaburger::diag!(
            "bun: WARNING — {}",
            reliaburger::pickle::types::PickleError::RegistryNeedsMtls
        );
    }

    let app = api::router_with_upgrade(
        cmd_tx,
        Some(Arc::clone(&mayo_store)),
        Some(Arc::clone(&log_store)),
        Some(deploy_history),
        Some(Arc::clone(&pickle_catalog)),
        alerts.clone(),
        api_council.clone(),
        Some(api_token_store.clone()),
        service_token.clone(),
        api_rollup_store,
        api_membership.clone(),
        gitops_webhook_tx,
        gitops_webhook_validator,
        api_port,
        Some(event_store),
        upgrade_manager.clone().map(Arc::new),
        // Batch capacity (F1): the leader's aggregated worker reports.
        api_aggregated_rx.clone(),
        config.cluster.name.clone(),
        Some(node_name.clone()),
        reliaburger::bun::build_runner::BuildSettings::new(
            config.images.build_timeout_secs,
            &config.storage.data.join("buildah"),
            config.images.build_cache_max_bytes,
        ),
        cluster_http.clone(),
        config.images.registry_port,
        registry_scheme,
        config.images.max_context_bytes,
        // Signing becomes part of a build's terminal state under a
        // signature-requiring trust policy (12b.2 JOB7).
        config.images.trust_policy.require_signatures,
        static_capabilities,
        readiness.clone(),
        Some(local_test_leases.clone()),
        jwt_verifier,
        Some(status_reader),
        Some(Arc::clone(&task_arrays)),
    );
    // Whether this node moves volumes without node certificates (#657, S2-4),
    // as source and leader (the reconciler reads the same value).
    let transfer_policy = reliaburger::moves::serving::VolumeTransferPolicy {
        allow_insecure: config.security.allow_insecure_volume_transfer,
    };
    let app = app.layer(axum::Extension(transfer_policy));
    let app = match &registry_forwarder {
        Some(forwarder) => app.layer(axum::Extension(
            reliaburger::pickle::authority::RegistryReadAuthority {
                forwarder: forwarder.clone(),
                node_id: reliaburger::cluster::identity::raft_id_from_name(&node_name),
            },
        )),
        None => app,
    };
    // An upgrade hands this node's failover addresses over before its exec
    // (#2109).
    let app = match &address_handover {
        Some(handover) => app.layer(axum::Extension(handover.clone())),
        None => app,
    };
    let app = match capacity_admission {
        Some(admission) => app.layer(axum::Extension(admission)),
        None => app,
    };
    let app = match image_binder {
        Some(binder) => app.layer(axum::Extension(binder)),
        None => app,
    };
    let app = match gitops_local_check {
        Some(check) => app.layer(axum::Extension(api::GitOpsLocalCheck(check))),
        None => app,
    };
    let app = match api_known_members {
        Some(known) => app.layer(axum::Extension(known)),
        None => app,
    };
    let app = match api_gossip_stats {
        Some(stats) => app.layer(axum::Extension(stats)),
        None => app,
    };
    let app = match api_backup_monitor {
        Some(monitor) => app.layer(axum::Extension(monitor)),
        None => app,
    };
    let app = match leader_directory {
        Some(directory) => app.layer(axum::Extension(directory)),
        None => app,
    };
    let app = match &api_identity {
        Some(identity) => app.layer(axum::Extension(identity.clone())),
        None => app,
    };
    // The leader signs renewals with its own configured lifetime.
    let app = app.layer(axum::Extension(
        reliaburger::sesame::renewal::NodeLeafLifetime(config.security.node_leaf_lifetime()),
    ));
    let app = match (
        &api_identity,
        &api_council,
        &api_membership,
        service_token.as_deref(),
    ) {
        (Some(identity), Some(council), Some(membership), Some(token)) => {
            let (worker, monitor) = reliaburger::sesame::renewal_worker::NodeRenewalWorker::new(
                identity.clone(),
                crl_refresh.clone().unwrap_or_default(),
                token,
            )
            .map_err(|error| anyhow::anyhow!("failed to prepare node renewal: {error}"))?;
            let worker = match config.security.leaf_lifetime_override_secs {
                Some(seconds) => {
                    worker.with_leaf_lifetime_ceiling(std::time::Duration::from_secs(seconds))
                }
                None => worker,
            };
            // The leaf names the address the issuer sees a renewal come from
            // (#1508). A leader renews its own leaf through this API, so it
            // reaches it at its advertised address rather than loopback,
            // which no certificate names.
            let advertised = advertised_ip(&config)
                .filter(|address| reliaburger::sesame::ca::names_a_machine(*address));
            let worker = match advertised {
                Some(address) => worker.with_address(address),
                None => worker,
            };
            let mut local_api = listener.local_addr()?;
            if local_api.ip().is_unspecified() {
                local_api.set_ip(advertised.unwrap_or(if local_api.is_ipv6() {
                    std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
                } else {
                    std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
                }));
            }
            let council = council.clone();
            let membership = membership.clone();
            let renewal_shutdown = shutdown.clone();
            reliaburger::bun::readiness::spawn_owned(
                "node-identity-renewal",
                false,
                readiness.clone(),
                shutdown.clone(),
                move |ready| async move {
                    ready.ready();
                    worker
                        .run(council, membership, local_api, renewal_shutdown)
                        .await;
                },
            );
            app.layer(axum::Extension(monitor))
        }
        _ => app,
    };
    let server_shutdown = shutdown.clone();
    // Serve the API over TLS when this node has an mTLS identity; the listener
    // accepts client certs optionally, so relish and browsers connect with a
    // bearer token / cookie over TLS while node-to-node calls may present a
    // node cert.
    let api_acceptor = match &api_identity {
        Some(identity) => {
            let crl = crl_refresh.clone().unwrap_or_default();
            let cfg = reliaburger::sesame::mtls::build_live_api_server_config(identity, crl)
                .map_err(|e| anyhow::anyhow!("failed to build API TLS config: {e}"))?;
            Some(tokio_rustls::TlsAcceptor::from(cfg))
        }
        None => None,
    };
    // A lite node caps the connections its API holds open (#2561); a
    // standard node's semaphore has every permit tokio allows, so no cap.
    let api_connections = Arc::new(tokio::sync::Semaphore::new(
        config
            .resources
            .profile
            .api_max_connections()
            .unwrap_or(tokio::sync::Semaphore::MAX_PERMITS),
    ));
    let server_handle = reliaburger::bun::readiness::spawn_owned(
        "api",
        true,
        readiness.clone(),
        shutdown.clone(),
        move |ready| async move {
            ready.ready();

            let timeouts = reliaburger::sesame::connection::ConnectionTimeouts::PRODUCTION;
            match api_acceptor {
                Some(acceptor) => {
                    reliaburger::sesame::connection::serve_router_over_tls_capped(
                        listener,
                        acceptor,
                        app,
                        timeouts,
                        api_connections,
                        server_shutdown,
                    )
                    .await
                }
                None => {
                    reliaburger::sesame::connection::serve_router_plain_capped(
                        listener,
                        app,
                        timeouts,
                        api_connections,
                        server_shutdown,
                    )
                    .await
                }
            }
        },
    );

    // A freshly swapped-in version must prove itself: after the boot grace
    // period, ask the agent to verify that every pre-upgrade workload
    // survived, then commit (or flag revert and exit).
    // Gossip proof is independent of local API health and restored
    // membership; a node that was the only member when the upgrade started
    // shows its own council leadership instead (#2607).
    // Both clocks start once the replacement can answer for itself: its API
    // task is spawned above, and `/v1/version` reports the binary hash the
    // boot task is still computing. A debug Bun's hash took longer than the
    // whole rejoin deadline under load, so nobody could see the replacement
    // before it reverted (#771).
    if let (Some(marker), Some(verify_tx)) = (upgrade_verify.take(), upgrade_verify_tx) {
        let grace = std::time::Duration::from_secs(config.upgrades.boot_grace_secs);
        let rejoin_timeout = std::time::Duration::from_secs(config.upgrades.gossip_rejoin_secs);
        let answering_manager = upgrade_manager.clone();
        tokio::spawn(async move {
            let answerable = async move {
                if let Some(manager) = answering_manager {
                    manager.running_binary_sha256().await;
                }
            };
            // What proves the rejoin comes from the membership recorded
            // when the upgrade started: a node that was alone then may
            // prove itself by leading its own council (#2607).
            let evidence = reliaburger::upgrade::rejoin::RejoinEvidence::for_marker(
                marker.membership_at_start,
                upgrade_rejoin_rx,
                upgrade_council_metrics,
            );
            let rejoin = reliaburger::upgrade::rejoin::verify_after_answerable(
                answerable,
                grace,
                evidence,
                rejoin_timeout,
            )
            .await;
            let (tx, rx) = tokio::sync::oneshot::channel();
            if verify_tx
                .send(reliaburger::bun::agent::AgentCommand::UpgradeVerify {
                    marker,
                    rejoin,
                    response: tx,
                })
                .await
                .is_ok()
            {
                let _ = rx.await;
            }
        });
    }

    // Spawn alert evaluation + webhook dispatch task
    if let Some(ref alert_evaluator) = alerts {
        let eval_mayo = Arc::clone(&mayo_store);
        let eval_alerts = Arc::clone(alert_evaluator);
        let eval_shutdown = shutdown.clone();
        let eval_interval = config.alerts.evaluation_interval_secs;
        let eval_state_path = alerts_state_path.clone();
        let cluster_name = config.cluster.name.clone();

        let webhook_client = reliaburger::http_client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        let dispatcher = WebhookDispatcher::new(
            webhook_client,
            config.alerts.destinations.clone(),
            cluster_name,
        );

        if !config.alerts.destinations.is_empty() {
            reliaburger::diag_stdout!(
                "bun: alert webhooks enabled ({} destination(s), every {}s)",
                config.alerts.destinations.len(),
                eval_interval,
            );
        }

        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(eval_interval));
            loop {
                tokio::select! {
                    _ = eval_shutdown.cancelled() => break,
                    _ = tick.tick() => {
                        let now_secs = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs();
                        let latest = gather_latest_values(&eval_mayo, now_secs).await;

                        let (transitions, firing) = {
                            let mut eval = eval_alerts.write().await;
                            let transitions = eval.evaluate(&latest);
                            let firing = (!transitions.is_empty()).then(|| eval.firing_records());
                            (transitions, firing)
                        };
                        // Saved whenever the firing set changed, before the
                        // next evaluation, so saves can't land out of order.
                        if let Some(firing) = firing {
                            let path = eval_state_path.clone();
                            let saved = tokio::task::spawn_blocking(move || firing.save(&path)).await;
                            if let Ok(Err(error)) = saved {
                                reliaburger::diag!("bun: saving firing alerts to {}: {error}", eval_state_path.display());
                            }
                        }

                        // One task per evaluation, not per transition; the
                        // dispatcher bounds how many posts run at once (#2387).
                        if !transitions.is_empty() {
                            let d = dispatcher.clone();
                            tokio::spawn(async move {
                                d.dispatch_all(transitions).await;
                            });
                        }
                    }
                }
            }
        });
    }

    // Start the Pickle OCI registry server using the ownership claimed at startup.
    let node_raft_id = reliaburger::cluster::identity::raft_id_from_name(&node_name);

    // Registry writes reuse the cluster's existing auth material (REG4):
    // the same token store and service token that guard the agent API. In
    // single-node/tokenless mode the empty-store bootstrap rule keeps writes
    // open, but the API listener above is restricted to literal loopback.
    let registry_auth = Some(reliaburger::sesame::auth::AuthState::new(
        Arc::clone(&api_token_store),
        service_token.clone(),
    ));
    // Physical payloads, including temporary uploads and runtime pulls, share
    // the configured BlobStore cap. Untagged-image expiry bounds growth.
    let registry_quota = reliaburger::pickle::registry_auth::QuotaConfig::default();
    let upload_sessions = reliaburger::pickle::registry_auth::UploadSessions::new(
        reliaburger::pickle::registry_auth::DEFAULT_UPLOAD_TTL,
    );
    let pickle_state = PickleState {
        store: Arc::clone(&blob_store),
        catalog: Arc::clone(&pickle_catalog),
        node_raft_id,
        council: api_council.clone(),
        forwarder: registry_forwarder,
        test_leases: local_test_leases.clone(),
        repository_writers: Default::default(),
        persist_path: Some(catalog_path.clone()),
        auth: registry_auth,
        // O1: reads stay open on the loopback default (a local pull needs no
        // token) and require a principal anywhere a stranger could reach the
        // actual selected listener.
        require_read_auth: !registry_bind.listen_addr.ip().is_loopback(),
        // Only the literal loopback standalone listener gets an open first-push
        // window. Cluster mode fails closed even when its master key is absent.
        allow_unauthenticated_bootstrap: registry_cluster_advertise.is_none()
            && registry_bind.listen_addr.ip().is_loopback(),
        quota: registry_quota,
        sessions: upload_sessions.clone(),
    };
    // `registry_over_tls` / `registry_scheme` are derived once, up where
    // `cluster_http` is built (REG4/O2): peers must be addressed as https and
    // the replication / P2P client must trust the cluster CA when the
    // registry runs over TLS.
    //
    // The registry replication/P2P client presents the internal service token
    // as a bearer: Pickle authorises node-to-node writes by that token, not by
    // the client certificate, so it is required even under mTLS (M2).
    //
    // Under mTLS it follows the node's live identity, as `cluster_http` does,
    // and starts a new connection pool when the node renews its leaf, so no
    // P2P pull, replica copy or heal request goes out on a connection that
    // handshook with a leaf from a retired Node CA (#2770). Its users take a
    // client from it per request rather than keeping one.
    let registry_client = match &api_identity {
        Some(identity) => reliaburger::cluster::ClusterHttp::live_with_default_bearer(
            identity.clone(),
            crl_refresh.clone().unwrap_or_default(),
            service_token.as_deref(),
        )
        .map_err(|e| anyhow::anyhow!("failed to build registry mTLS client: {e}"))?,
        None => reliaburger::cluster::ClusterHttp::plaintext_with_client(
            reliaburger::sesame::mtls::build_bearer_http_client(service_token.as_deref())
                .map_err(|e| anyhow::anyhow!("failed to build registry client: {e}"))?,
        ),
    };

    // Cluster-first image pulls (Phase 12 C2): the grill consults the
    // Pickle catalog before any external registry, filling layers from
    // peers in parallel. Standalone nodes get local-catalog resolution
    // (no peers) — the only way locally-pushed images deploy at all.
    if let Some(image_store) = &cluster_image_store {
        // Upstream registry credentials come from the environment
        // (variable named by [images] external_registries
        // password_secret); unresolvable entries degrade to anonymous.
        let credentials = reliaburger::pickle::upstream::resolve_credentials(
            &config.images.external_registries,
            |name| std::env::var(name).ok(),
        );
        let cluster_source = std::sync::Arc::new(reliaburger::pickle::p2p::ClusterSource {
            state: pickle_state.clone(),
            members: replication_membership.clone(),
            registry_port: config.images.registry_port,
            peer_scheme: registry_scheme.to_string(),
            concurrency: config.images.p2p_concurrency,
            client: registry_client.clone(),
            upstream: Some(std::sync::Arc::new(
                reliaburger::pickle::upstream::OciUpstream::new(credentials)
                    .with_mirrors(config.images.mirrors.clone()),
            )),
            pull_through: config.images.pull_through,
            cache_recheck_secs: config.images.cache_recheck_secs,
            fill_locks: Default::default(),
        });
        if let Some(source) = &signature_source {
            source.use_cache(cluster_source.clone());
        }
        image_store.set_cluster_source(cluster_source);
    }

    let registry_lease_state = pickle_state.clone();
    let registry_lease_shutdown = shutdown.clone();
    let registry_lease_handle = reliaburger::bun::readiness::spawn_owned(
        "registry-lease-cleanup",
        true,
        readiness.clone(),
        shutdown.clone(),
        move |ready| async move {
            ready.ready();
            registry_lease_state
                .run_registry_lease_reaper(registry_lease_shutdown)
                .await;
        },
    );

    // The leader's heal asks this node to copy images straight from their
    // holders (#697); it pulls with the same authenticated cluster client.
    let pickle_app = reliaburger::pickle::api::router(pickle_state.clone()).layer(axum::Extension(
        reliaburger::pickle::replication::ReplicaClient(registry_client.clone()),
    ));
    // Describe the listener honestly (B3). A clustered listener authenticates
    // writes (service token or a Deployer bearer) and, on a routable bind,
    // reads too — regardless of TLS. Only the literal loopback standalone
    // listener is genuinely open.
    let transport = if registry_over_tls {
        "TLS"
    } else {
        "plaintext"
    };
    let auth = if registry_cluster_advertise.is_some() {
        if registry_bind.listen_addr.ip().is_loopback() {
            "authenticated writes"
        } else {
            "authenticated writes and reads"
        }
    } else {
        "unauthenticated (loopback only)"
    };
    reliaburger::diag_stdout!(
        "bun: Pickle registry listening on {registry_addr} ({transport}, {auth})"
    );

    if registry_cluster_advertise.is_some()
        && registry_addr.ip().to_string() != config.images.registry_bind
    {
        reliaburger::diag_stdout!(
            "bun: Pickle registry derived peer-reachable bind {registry_addr} from cluster advertise address"
        );
    }

    let registry_p2p_enabled =
        replication_membership.is_some() && config.images.p2p_concurrency > 0;
    readiness
        .set_registry(
            current_registry_capability(
                registry_bind,
                registry_over_tls,
                registry_needs_mtls,
                api_listen_mismatch,
                registry_p2p_enabled,
                config.images.redundancy,
                replication_membership.as_ref(),
                api_council.as_ref(),
                &pickle_catalog,
                node_raft_id,
            )
            .await,
        )
        .await;
    let registry_evidence_readiness = readiness.clone();
    let registry_evidence_catalog = Arc::clone(&pickle_catalog);
    let registry_evidence_membership = replication_membership.clone();
    let registry_evidence_council = api_council.clone();
    let registry_evidence_shutdown = shutdown.clone();
    let registry_redundancy = config.images.redundancy;
    let registry_evidence_handle = reliaburger::bun::readiness::spawn_owned(
        "registry-evidence",
        false,
        readiness.clone(),
        shutdown.clone(),
        move |ready| async move {
            ready.ready();

            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(5));
            loop {
                tokio::select! {
                    _ = registry_evidence_shutdown.cancelled() => break,
                    _ = ticker.tick() => {
                        let evidence = current_registry_capability(
                            registry_bind,
                            registry_over_tls,
                            registry_needs_mtls,
                            api_listen_mismatch,
                            registry_p2p_enabled,
                            registry_redundancy,
                            registry_evidence_membership.as_ref(),
                            registry_evidence_council.as_ref(),
                            &registry_evidence_catalog,
                            node_raft_id,
                        ).await;
                        registry_evidence_readiness.set_registry(evidence).await;
                    }
                }
            }
        },
    );

    // Sweep expired upload sessions and their temp files (REG8) so an
    // abandoned push doesn't leak a temp forever.
    {
        let sweep_sessions = upload_sessions.clone();
        let sweep_store = Arc::clone(&blob_store);
        let sweep_shutdown = shutdown.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(300));
            loop {
                tokio::select! {
                    _ = sweep_shutdown.cancelled() => break,
                    _ = ticker.tick() => {
                        for (id, error) in sweep_sessions.cleanup_expired(
                            &sweep_store, std::time::SystemTime::now(),
                        ).await {
                            reliaburger::diag!("pickle: upload {id} cleanup will retry: {error}");
                        }
                    }
                }
            }
        });
    }

    // Serve the registry over TLS when this node has an mTLS identity,
    // reusing the same server config as the agent API (REG4). Client certs
    // are optional — node-to-node replication presents the service token
    // inside TLS, exactly like the API's node-to-node fan-out.
    let pickle_acceptor = match (&api_identity, registry_over_tls) {
        (Some(identity), true) => {
            let crl = crl_refresh.clone().unwrap_or_default();
            // Fail closed, as the API does: a registry that silently fell
            // back to plaintext would carry tokens and images in the clear.
            let cfg = reliaburger::sesame::mtls::build_live_api_server_config(identity, crl)
                .map_err(|e| anyhow::anyhow!("failed to build registry TLS config: {e}"))?;
            Some(tokio_rustls::TlsAcceptor::from(cfg))
        }
        _ => None,
    };

    let pickle_shutdown = shutdown.clone();
    let pickle_handle = reliaburger::bun::readiness::spawn_owned(
        "registry",
        true,
        readiness.clone(),
        shutdown.clone(),
        move |ready| async move {
            ready.ready();

            let timeouts = reliaburger::sesame::connection::ConnectionTimeouts::PRODUCTION;
            match pickle_acceptor {
                Some(acceptor) => {
                    reliaburger::sesame::connection::serve_router_over_tls(
                        pickle_listener,
                        acceptor,
                        pickle_app,
                        timeouts,
                        pickle_shutdown,
                    )
                    .await
                }
                None => {
                    reliaburger::sesame::connection::serve_router_plain(
                        pickle_listener,
                        pickle_app,
                        timeouts,
                        pickle_shutdown,
                    )
                    .await
                }
            }
        },
    );

    // Scheduled image GC (L10/M2): two-phase — nominate candidates,
    // let the arbiter (Raft in cluster mode, the local catalog's same
    // rule otherwise) approve, then delete only what was approved.
    {
        use reliaburger::pickle::gc::{GcConfig, gc_candidates};

        let gc_store = Arc::clone(&blob_store);
        let gc_catalog = Arc::clone(&pickle_catalog);
        let gc_registry = pickle_state.clone();
        let gc_council = api_council.clone();
        let gc_retain =
            std::time::Duration::from_secs(u64::from(config.images.gc_retain_days) * 86_400);
        let gc_shutdown = shutdown.clone();
        let gc_keep_tags = config.images.tag_retention();
        let gc_config = GcConfig {
            retain_days: config.images.gc_retain_days,
            node_id: node_raft_id,
            orphan_grace: std::time::Duration::from_secs(3600),
            pinned_digests: Default::default(),
        };
        let gc_interval = std::time::Duration::from_secs(
            u64::from(config.images.gc_interval_hours.max(1)) * 3600,
        );

        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(gc_interval);
            ticker.tick().await; // skip the immediate first tick
            loop {
                tokio::select! {
                    _ = gc_shutdown.cancelled() => break,
                    _ = ticker.tick() => {}
                }

                // Actively deployed images are never collected. If the agent
                // can't tell us which images are active (its task died, or the
                // reply was dropped), skip this sweep entirely (M22): treating
                // the failure as "no images are active" — the old
                // `unwrap_or_default()` — would collect every layer of every
                // running workload.
                let (tx, rx) = tokio::sync::oneshot::channel();
                if gc_cmd_tx
                    .send(reliaburger::bun::agent::AgentCommand::ActiveImages { response: tx })
                    .await
                    .is_err()
                {
                    reliaburger::diag!(
                        "bun: GC skipped — agent unavailable to report active images"
                    );
                    continue;
                }
                let active = match rx.await {
                    Ok(active) => active,
                    Err(_) => {
                        reliaburger::diag!("bun: GC skipped — active-image query dropped");
                        continue;
                    }
                };

                // Tag retention first (#2539): tags beyond each
                // repository's newest `keep_tags` lose their tag, so the
                // expiry below picks their images up `gc_retain_days` later.
                if let Some(keep) = gc_keep_tags {
                    match gc_registry
                        .prune_tags(
                            reliaburger::pickle::types::unix_millis(std::time::SystemTime::now()),
                            keep,
                            &active,
                        )
                        .await
                    {
                        Ok(pruned) if !pruned.is_empty() => {
                            reliaburger::diag_stdout!("bun: untagged {} old tag(s)", pruned.len());
                        }
                        Ok(_) => {}
                        Err(error) => reliaburger::diag!("bun: tag retention will retry: {error}"),
                    }
                }

                // Expiry next (#697): untagged manifests older than
                // `gc_retain_days` leave the catalogue (through Raft on the
                // leader, locally standalone), so this sweep can reclaim
                // their layers. Images running here count as pinned.
                let pinned: std::collections::HashSet<String> = active
                    .iter()
                    .filter_map(|image| reliaburger::pickle::types::image_pin_digest(image))
                    .map(str::to_string)
                    .collect();
                match gc_registry
                    .expire_untagged_manifests(
                        reliaburger::pickle::types::unix_millis(std::time::SystemTime::now()),
                        gc_retain,
                        &pinned,
                    )
                    .await
                {
                    Ok(expired) if !expired.is_empty() => {
                        reliaburger::diag_stdout!(
                            "bun: expired {} untagged image(s)",
                            expired.len()
                        );
                    }
                    Ok(_) => {}
                    Err(error) => reliaburger::diag!("bun: image expiry will retry: {error}"),
                }

                // Phase 1: nominate (fs walk off the runtime) against the
                // authoritative catalogue. A worker's local view only knows
                // its own pushes, and its stale tags would keep expired
                // layers forever, so it nominates freely and lets the
                // arbiter refuse anything still referenced.
                let catalog_snapshot = match (&gc_council, gc_registry.forwarder.is_some()) {
                    (Some(council), _) => council.manifest_catalog().await,
                    (None, true) => Arc::default(),
                    (None, false) => Arc::new(gc_catalog.read().await.clone()),
                };
                let store = Arc::clone(&gc_store);
                let mut gc_cfg = gc_config.clone();
                // An active upgrade's binaries are untracked blobs nodes still
                // need (#2419). The arbiter keeps them as well; this only
                // saves nominating them.
                if let Some(council) = &gc_council {
                    gc_cfg.pinned_digests = council
                        .read_desired(|state| {
                            state
                                .active_upgrade
                                .as_ref()
                                .map(reliaburger::upgrade::types::ClusterUpgradeState::binary_digests)
                                .unwrap_or_default()
                        })
                        .await;
                }
                let nominated = tokio::task::spawn_blocking(move || {
                    gc_candidates(&store, &catalog_snapshot, &active, &gc_cfg)
                })
                .await;
                let Ok(Ok(nominated)) = nominated else {
                    continue;
                };
                let Some(report) = nominated.report(gc_config.node_id) else {
                    continue;
                };

                let deleted = match gc_registry.collect_garbage(report).await {
                    Ok(deleted) => deleted,
                    Err(error) => {
                        reliaburger::diag!(
                            "bun: GC retained blobs after failed transaction: {error}"
                        );
                        continue;
                    }
                };
                if !deleted.is_empty() {
                    reliaburger::diag_stdout!("bun: gc removed {} blob(s)", deleted.len());
                }
            }
        });
    }

    // Pickle heal loop (L10 + Phase 12 B5): leader-only loop that keeps
    // every manifest's layers on at least `[images] redundancy` live nodes.
    // The tick body lives in `pickle::replication::heal_tick` — rarest
    // first, capped per tick, counting only live holders, and asking each
    // chosen node to copy straight from a holder (#697) — so it is testable
    // without a running binary.
    if let (Some(council), Some(membership_rx)) = (api_council.clone(), replication_membership) {
        let repl_registry = pickle_state.clone();
        let repl_shutdown = shutdown.clone();
        let redundancy = config.images.redundancy.max(1);
        let registry_port = config.images.registry_port;
        // Peers and the client must match the registry's scheme/TLS (REG4).
        let heal_scheme = registry_scheme.to_string();
        let heal_client = registry_client.clone();

        tokio::spawn(async move {
            let client = heal_client;
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = repl_shutdown.cancelled() => break,
                    _ = ticker.tick() => {}
                }
                if !council.is_leader().await {
                    continue;
                }

                let catalog = council.manifest_catalog().await;
                let (peers, live) = {
                    let members = membership_rx.borrow();
                    (
                        reliaburger::cluster::identity::pickle_peers_scheme(
                            &members,
                            registry_port,
                            &heal_scheme,
                        ),
                        reliaburger::cluster::identity::live_registry_nodes(
                            &members,
                            repl_registry.node_raft_id,
                        ),
                    )
                };
                if peers.len() < 2 {
                    continue; // nobody to replicate to
                }

                let outcome = reliaburger::pickle::replication::heal_tick(
                    &catalog,
                    &repl_registry,
                    &peers,
                    &live,
                    redundancy,
                    10,
                    // Per tick, so a tick after a renewal starts a new pool.
                    &client.client(),
                )
                .await;

                for error in &outcome.errors {
                    reliaburger::diag!("bun: pickle heal: {error}");
                }
            }
        });
    }

    // Wait for SIGINT or SIGTERM. Handling SIGTERM matters under systemd/docker
    // stop — without it the agent was killed before shutdown_all ran, orphaning
    // every workload process.
    let signal_shutdown = shutdown.clone();
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sigterm = match signal(SignalKind::terminate()) {
                Ok(s) => s,
                Err(e) => {
                    reliaburger::diag!("bun: failed to install SIGTERM handler: {e}");
                    tokio::signal::ctrl_c().await.ok();
                    signal_shutdown.cancel();
                    return;
                }
            };
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            tokio::signal::ctrl_c().await.ok();
        }
        reliaburger::diag_stdout!("\nbun: received shutdown signal");
        // Hand any failover address over while Wrapper and the council
        // still run, so the next node takes it in a couple of seconds
        // instead of after the lease (#2109).
        if let Some(handover) = &address_handover {
            handover
                .hand_over(
                    reliaburger::address::ReleaseReason::Stopping,
                    reliaburger::bun::addresses::HANDOVER_WAIT,
                )
                .await;
        }
        signal_shutdown.cancel();
    });

    // Wait for everything to finish
    let _ = tokio::join!(
        agent_handle,
        server_handle,
        pickle_handle,
        registry_evidence_handle,
        registry_lease_handle,
        lease_reaper_handle
    );

    // OBS7: the flush loops break on cancellation and drop whatever they'd
    // buffered since their last flush, up to ten minutes of metrics (#2587).
    // Force one final flush of both stores so it is durable, not lost on a
    // clean stop.
    //
    // First stop the tasks that feed those buffers (M22): the join set above
    // doesn't cover the log-drain and metrics-collection tasks, so without this
    // one of them could append a record *after* the final flush and lose it.
    // Abort (rather than await) so a wedged feeder can't hang shutdown.
    for handle in &feeder_handles {
        handle.abort();
    }
    if let Err(e) = reliaburger::mayo::store::flush_off_lock(&mayo_store).await {
        reliaburger::diag!("bun: final metrics flush error: {e}");
    }
    if let Err(e) = reliaburger::ketchup::log_store::flush_shared(&log_store).await {
        reliaburger::diag!("bun: final log flush error: {e}");
    }
    // The rollup flush task writes its own final flush on cancellation, and
    // the council's stop writes its last committed pointer (#2437); both
    // began when shutdown was cancelled. Wait for them here: main's runtime
    // teardown is bounded, and a write it cuts off is lost, up to ten minutes
    // of rollups (#2587) or the pointer `relish council recover` replays to
    // (#3017). Each wait is bounded too, so only a wedged disk is left to
    // that teardown.
    let rollup_flushed = async {
        if let Some(handle) = rollup_flush_handle
            && tokio::time::timeout(FINAL_ROLLUP_FLUSH_TIMEOUT, handle)
                .await
                .is_err()
        {
            reliaburger::diag!("bun: final rollup flush did not finish in time");
        }
    };
    let council_stopped = async {
        if let Some(cluster_runtime) = &mut held_cluster_runtime
            && !cluster_runtime
                .council_stop
                .wait(COUNCIL_STOP_TIMEOUT)
                .await
        {
            reliaburger::diag!(
                "bun: the council did not stop in time; its last committed pointer may not be on disk"
            );
        }
    };
    tokio::join!(rollup_flushed, council_stopped);
    drop(held_cluster_runtime);
    reliaburger::diag_stdout!("bun: shutdown complete");
    if let Some(reason) = raft_failure.get() {
        anyhow::bail!("council Raft core stopped: {reason}");
    }
    if let Some(reason) = owner_failure.get() {
        anyhow::bail!("{reason}");
    }

    Ok(())
}

/// How long startup waits for the registry upload lock before refusing to
/// start beside another owner.
const UPLOAD_OWNER_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

const APPLE_RUNTIME_DEFERRED: &str = "direct Apple Container is disabled for 0.1.0; use the managed Linux VM with `relish setup --quickstart`";

/// Why a node that would run rootless runc can't start with `--cluster`.
#[cfg(target_os = "linux")]
const ROOTLESS_CLUSTER_UNSUPPORTED: &str = "rootless runc clusters are unsupported in 0.1.0; run standalone without --cluster \
     or use rootful Linux Runc with eBPF for a container cluster \
     (relish setup --quickstart provisions a managed Linux VM on macOS)";

/// Refuse a cluster node whose `--runtime` selection would be rootless runc.
///
/// `rootless` says whether Bun lacks root, and `runc_installed` whether
/// `auto` would pick runc. Both are facts about the command line and the
/// host, so the refusal can come before Bun touches any state (#813).
#[cfg(target_os = "linux")]
fn refuse_rootless_cluster(
    selection: RuntimeChoice,
    rootless: bool,
    runc_installed: bool,
) -> anyhow::Result<()> {
    let selects_runc = match selection {
        RuntimeChoice::Runc | RuntimeChoice::Mixed => true,
        RuntimeChoice::Auto => runc_installed,
        RuntimeChoice::Process | RuntimeChoice::Apple => false,
    };
    if rootless && selects_runc {
        anyhow::bail!(ROOTLESS_CLUSTER_UNSUPPORTED);
    }
    Ok(())
}

async fn select_runtime(
    name: RuntimeChoice,
    instances_dir: &std::path::Path,
    image_directory: &std::path::Path,
    mirrors: &reliaburger::grill::ImageMirrors,
    stop_confirmation: std::time::Duration,
) -> anyhow::Result<AnyGrill> {
    #[cfg(not(target_os = "linux"))]
    let _ = (image_directory, mirrors, stop_confirmation);
    match name {
        RuntimeChoice::Auto => {
            // Both runtimes use durable owners, so launches remain
            // discoverable even before agent adoption is recorded.
            let runtime = match detect_runtime().await {
                DetectedRuntime::Process => AnyGrill::Process(ProcessGrill::with_owner(
                    instances_dir.to_path_buf(),
                    std::env::current_exe()?,
                )),
                #[cfg(target_os = "linux")]
                DetectedRuntime::Runc { rootless } => AnyGrill::with_host_processes(
                    create_runc_runtime(instances_dir, image_directory, rootless, mirrors)?
                        .with_stop_confirmation_timeout(stop_confirmation),
                    instances_dir,
                    std::env::current_exe()?,
                ),
            };
            let kind = match &runtime {
                AnyGrill::Process(_) => "process",
                #[cfg(target_os = "linux")]
                AnyGrill::Runc(_) => "runc",
                #[cfg(target_os = "linux")]
                AnyGrill::Mixed(_) => "runc+process",
                #[cfg(target_os = "macos")]
                AnyGrill::Apple(_) => "apple-container",
            };
            reliaburger::diag_stdout!("bun: auto-detected runtime: {kind}");
            Ok(runtime)
        }
        RuntimeChoice::Process => {
            reliaburger::diag_stdout!("bun: using process runtime");
            Ok(AnyGrill::Process(ProcessGrill::with_owner(
                instances_dir.to_path_buf(),
                std::env::current_exe()?,
            )))
        }
        #[cfg(target_os = "linux")]
        RuntimeChoice::Runc | RuntimeChoice::Mixed => {
            let is_rootless = reliaburger::grill::rootless::is_rootless();
            let mode = if is_rootless { "rootless" } else { "root" };
            reliaburger::diag_stdout!("bun: using {name} runtime ({mode})");
            let grill = create_runc_runtime(instances_dir, image_directory, is_rootless, mirrors)?
                .with_stop_confirmation_timeout(stop_confirmation);
            if name == RuntimeChoice::Mixed {
                Ok(AnyGrill::with_host_processes(
                    grill,
                    instances_dir,
                    std::env::current_exe()?,
                ))
            } else {
                Ok(AnyGrill::Runc(grill))
            }
        }
        RuntimeChoice::Apple => anyhow::bail!(APPLE_RUNTIME_DEFERRED),
        #[cfg(not(target_os = "linux"))]
        RuntimeChoice::Runc | RuntimeChoice::Mixed => {
            anyhow::bail!("the {name} runtime needs Linux; use --runtime process here")
        }
    }
}

#[cfg(target_os = "linux")]
fn create_runc_runtime(
    instances_dir: &std::path::Path,
    image_directory: &std::path::Path,
    rootless: bool,
    mirrors: &reliaburger::grill::ImageMirrors,
) -> anyhow::Result<reliaburger::grill::runc::RuncGrill> {
    // Runtime ownership must follow the node's actual storage directories,
    // including configured paths and explicit storage fallback selection.
    let runtime_directory = instances_dir.join("runc");
    Ok(reliaburger::grill::runc::RuncGrill::new(
        runtime_directory.join("bundles"),
        reliaburger::grill::ImageStore::new(image_directory.to_path_buf())
            .with_mirrors(mirrors.clone()),
        rootless,
        runtime_directory.join("state"),
        std::env::current_exe()?,
    )?)
}

// Host workloads are refused under mount isolation until #714 implements it,
// so a node with it on doesn't advertise them.
fn host_workloads_enabled(
    runtime: &str,
    policy: &reliaburger::config::process_workloads::ProcessWorkloadsConfig,
) -> bool {
    matches!(runtime, "process" | "runc+process")
        && !policy.allowed_binaries.is_empty()
        && !policy.mount_isolation
}

async fn runtime_version(runtime: &str) -> Option<String> {
    match runtime {
        "process" => Some(env!("CARGO_PKG_VERSION").to_string()),
        "runc" | "runc+process" => bounded_version_command("runc", &["--version"]).await,
        "apple" => bounded_version_command("container", &["--version"]).await,
        _ => None,
    }
}

async fn host_kernel() -> String {
    bounded_version_command("uname", &["-sr"])
        .await
        .unwrap_or_else(|| std::env::consts::OS.to_string())
}

async fn bounded_version_command(program: &str, arguments: &[&str]) -> Option<String> {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        tokio::process::Command::new(program)
            .args(arguments)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout)
        .ok()?
        .lines()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.trim().to_string())
}

/// A workload resolver the runtime was configured with, not yet bound.
struct WorkloadDns {
    config: reliaburger::onion::dns::DnsConfig,
    nameserver: std::net::Ipv4Addr,
    freebind: bool,
}

/// Make the selected runtime the one Bun will run with, before anything reads
/// its launches.
///
/// Two steps, in this order. First the runtime gets its workload resolver,
/// which is part of the configuration every runc launch records. Then the
/// mixed runtime routes the launches a previous single runtime left behind
/// (#823). Routing reads the runc launch journal, which refuses a live launch
/// recorded under a different configuration, so routing before the resolver
/// is set refuses every container a runc node started with DNS on (#839).
async fn prepare_runtime(
    runtime: AnyGrill,
    section: &reliaburger::config::node::DnsSection,
) -> anyhow::Result<(AnyGrill, Option<WorkloadDns>)> {
    let (runtime, dns) = configure_dns_runtime(runtime, section)?;
    route_previous_runtime_launches(&runtime).await?;
    Ok((runtime, dns))
}

/// Route each launch from a previous single runtime to the backend that owns
/// it, when the node now runs the mixed runtime (#823).
async fn route_previous_runtime_launches(runtime: &AnyGrill) -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    if let AnyGrill::Mixed(mixed) = runtime {
        let routed = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            mixed.route_unrouted_launches(),
        )
        .await
        .context("timed out routing launches from the previous runtime")?
        .context("cannot route launches from the previous runtime")?;
        if !routed.is_empty() {
            reliaburger::diag!(
                "bun: routed {} launch(es) from the previous runtime: {}",
                routed.len(),
                routed
                    .iter()
                    .map(|id| id.0.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = runtime;
    Ok(())
}

/// Give the selected runtime its `.internal` resolver address.
///
/// Rootful runc is the only runtime whose transparent resolver path is
/// implemented today. Its workload address is the node-side veth gateway;
/// `IP_FREEBIND` lets Bun bind that exact address before the first container
/// network creates it. Other runtime/address combinations fail before the
/// agent can create or adopt a workload. With DNS off there is no resolver.
fn configure_dns_runtime(
    runtime: AnyGrill,
    section: &reliaburger::config::node::DnsSection,
) -> anyhow::Result<(AnyGrill, Option<WorkloadDns>)> {
    if !section.enabled {
        return Ok((runtime, None));
    }

    let mut config = section.to_dns_config()?;
    if config.listen_addr.port() != 53 {
        anyhow::bail!(
            "dns.listen {} is unsupported for workloads: resolv.conf cannot express a port other than 53",
            config.listen_addr
        );
    }

    let (runtime, nameserver, freebind) = configure_workload_dns(runtime, config.listen_addr)?;
    #[cfg(target_os = "linux")]
    if let Some(grill) = runtime.runc_runtime() {
        config.source_namespaces = grill.dns_source_namespaces();
    }
    if config.listen_addr.ip().is_unspecified() {
        config.listen_addr.set_ip(nameserver.into());
    }
    // Only now is the address workloads query known; forwarding to it would
    // loop every external lookup back into this responder.
    let own_listen = config.listen_addr;
    config.upstreams.retain(|upstream| *upstream != own_listen);
    if config.upstreams.is_empty() {
        anyhow::bail!(
            "dns: every upstream resolver is this node's own DNS address {own_listen}; set [dns] upstream"
        );
    }
    Ok((
        runtime,
        Some(WorkloadDns {
            config,
            nameserver,
            freebind,
        }),
    ))
}

/// Bind the `.internal` resolver's sockets before Bun reports readiness.
async fn bind_workload_dns(
    dns: Option<WorkloadDns>,
) -> anyhow::Result<(
    Option<reliaburger::onion::dns::BoundDnsResponder>,
    reliaburger::onion::dns::DnsCapability,
)> {
    let Some(WorkloadDns {
        config,
        nameserver,
        freebind,
    }) = dns
    else {
        return Ok((None, Default::default()));
    };
    #[cfg(target_os = "linux")]
    let bound = if freebind {
        reliaburger::onion::dns::BoundDnsResponder::bind_freebind(config)
    } else {
        reliaburger::onion::dns::BoundDnsResponder::bind(config).await
    };
    #[cfg(not(target_os = "linux"))]
    let bound = {
        let _ = freebind;
        reliaburger::onion::dns::BoundDnsResponder::bind(config).await
    };
    let bound = bound.map_err(|error| {
        anyhow::anyhow!("failed to bind DNS responder before readiness: {error}")
    })?;
    reliaburger::diag_stdout!("bun: workloads use DNS nameserver {nameserver}");
    let capability = reliaburger::onion::dns::DnsCapability {
        enabled: true,
        ready: true,
        ipv4: true,
        ipv6: false,
        workload_reachable: true,
    };
    Ok((Some(bound), capability))
}

#[cfg(target_os = "linux")]
fn configure_workload_dns(
    runtime: AnyGrill,
    listen_addr: std::net::SocketAddr,
) -> anyhow::Result<(AnyGrill, std::net::Ipv4Addr, bool)> {
    use std::net::IpAddr;

    match runtime {
        AnyGrill::Mixed(grill) => {
            let (configured, nameserver, freebind) =
                configure_workload_dns(AnyGrill::Runc(grill.container().clone()), listen_addr)?;
            let AnyGrill::Runc(container) = configured else {
                anyhow::bail!("DNS changed the selected container backend");
            };
            Ok((
                AnyGrill::Mixed(grill.with_container(container)),
                nameserver,
                freebind,
            ))
        }
        AnyGrill::Runc(grill) => {
            let Some(gateway) = grill.dns_gateway_address() else {
                anyhow::bail!(
                    "dns is enabled but rootless runc has no supervised workload-reachable resolver path"
                );
            };
            let nameserver = match listen_addr.ip() {
                IpAddr::V4(ip) if ip.is_unspecified() => gateway,
                IpAddr::V4(ip) if ip.is_loopback() => anyhow::bail!(
                    "dns.listen {} is host loopback and cannot be reached from a runc network namespace; use 0.0.0.0:53 or a reachable host IPv4 address",
                    listen_addr
                ),
                IpAddr::V4(ip) => ip,
                IpAddr::V6(_) => anyhow::bail!(
                    "dns.listen {} is IPv6-only but runc workload DNS is IPv4-only",
                    listen_addr
                ),
            };
            let freebind = listen_addr.ip().is_unspecified() || listen_addr.ip() == gateway;
            Ok((
                AnyGrill::Runc(grill.with_dns_nameserver(nameserver)),
                nameserver,
                freebind,
            ))
        }
        AnyGrill::Process(_) => anyhow::bail!(
            "dns is enabled but ProcessGrill does not install a supervised resolver into workloads"
        ),
    }
}

#[cfg(target_os = "macos")]
fn configure_workload_dns(
    runtime: AnyGrill,
    _listen_addr: std::net::SocketAddr,
) -> anyhow::Result<(AnyGrill, std::net::Ipv4Addr, bool)> {
    match runtime {
        AnyGrill::Apple(_) => anyhow::bail!(
            "dns is enabled but Apple Container resolver injection is not implemented"
        ),
        AnyGrill::Process(_) => anyhow::bail!(
            "dns is enabled but ProcessGrill does not install a supervised resolver into workloads"
        ),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn configure_workload_dns(
    runtime: AnyGrill,
    _listen_addr: std::net::SocketAddr,
) -> anyhow::Result<(AnyGrill, std::net::Ipv4Addr, bool)> {
    match runtime {
        AnyGrill::Process(_) => anyhow::bail!(
            "dns is enabled but ProcessGrill does not install a supervised resolver into workloads"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn no_help_text_cites_an_issue() {
        use clap::CommandFactory;
        let found = reliaburger::relish::command_reference::issue_citations(&mut Cli::command());
        assert!(found.is_empty(), "{}", found.join("\n"));
    }

    #[tokio::test]
    async fn ephemeral_api_port_is_reserved_without_address_reuse() {
        let socket = reserve_api_socket("127.0.0.1:0").await.unwrap();
        assert!(!socket.reuseaddr().unwrap());
        assert_ne!(socket.local_addr().unwrap().port(), 0);
        socket.listen(1).unwrap();
    }

    #[tokio::test]
    async fn fixed_api_port_is_reserved_with_address_reuse_for_restarts() {
        // Leased: a port from `bind(0)` is released before the reservation
        // binds it, and can be another process's by then (#3030).
        let port = reliaburger::testkit::ports::reserve_port_block(1).unwrap();
        let socket = reserve_api_socket(&format!("127.0.0.1:{port}"))
            .await
            .unwrap();
        assert!(socket.reuseaddr().unwrap());
    }

    #[tokio::test]
    async fn a_taken_registry_port_names_the_registry_and_its_address() {
        let holder = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = holder.local_addr().unwrap();
        let error = bind_registry_listener(address).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("failed to bind the Pickle registry on {address}")
        );
        let source = error.root_cause().downcast_ref::<std::io::Error>().unwrap();
        assert_eq!(source.kind(), std::io::ErrorKind::AddrInUse);
    }

    #[test]
    fn cleanup_needs_orphans_and_retire_takes_a_data_directory() {
        let error = Cli::try_parse_from(["bun", "cleanup"]).err().unwrap();
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        let cli = Cli::try_parse_from(["bun", "cleanup", "--orphans", "--yes"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Cleanup {
                orphans: true,
                yes: true,
                pin_directory: None
            })
        ));
        let cli = Cli::try_parse_from(["bun", "retire", "--data", "/srv/rb"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Retire { data: Some(ref data) }) if data == std::path::Path::new("/srv/rb")
        ));
        let cli = Cli::try_parse_from(["bun", "--config", "/etc/n.toml", "retire"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Retire { data: None })));
        assert_eq!(cli.config.unwrap(), PathBuf::from("/etc/n.toml"));
    }

    #[test]
    fn retiring_a_data_directory_with_no_kernel_policy_does_nothing() {
        let data = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        retire_kernel_policy(None, Some(data.path()), &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("nothing to retire"), "{out}");
    }

    /// A running Bun holds the ownership lock: retire says so, instead of a
    /// claim error, and touches nothing.
    #[test]
    fn retire_refuses_while_a_bun_holds_the_data_directory() {
        let data = tempfile::tempdir().unwrap();
        let state = data.path().join("kernel-policy");
        std::fs::create_dir(&state).unwrap();
        std::fs::write(state.join("owner.lock"), "").unwrap();
        let _held = reliaburger::file_lock::FileLock::try_lock(
            std::fs::File::open(state.join("owner.lock")).unwrap(),
        )
        .unwrap();
        let error = retire_kernel_policy(None, Some(data.path()), &mut Vec::new())
            .unwrap_err()
            .to_string();
        assert!(error.contains("a running Bun holds"), "{error}");
    }

    /// Without `--config`, the cgroup comes from the manifest; with no
    /// manifest to read, retire says so rather than guess a default.
    #[test]
    fn retire_without_config_needs_the_manifests_cgroup() {
        let data = tempfile::tempdir().unwrap();
        std::fs::create_dir(data.path().join("kernel-policy")).unwrap();
        let error = format!(
            "{:#}",
            retire_kernel_policy(None, Some(data.path()), &mut Vec::new()).unwrap_err()
        );
        assert!(error.contains("cannot read the cgroup"), "{error}");
        assert!(!error.contains("stop"), "{error}");
    }

    /// A host in a temporary directory with one orphaned pin directory and
    /// one stopped one.
    struct PinHost {
        root: tempfile::TempDir,
    }

    impl PinHost {
        fn new() -> Self {
            use reliaburger::onion::kernel_owners::claim_record;
            let root = tempfile::tempdir().unwrap();
            std::fs::create_dir(root.path().join("bpf")).unwrap();
            for name in ["gone", "kept"] {
                let pins = root.path().join("bpf").join(format!("reliaburger-{name}"));
                std::fs::create_dir(&pins).unwrap();
                std::fs::write(pins.join("onion_connect_link"), "pin").unwrap();
                let state = root.path().join(name).join("kernel-policy");
                std::fs::create_dir_all(&state).unwrap();
                std::fs::write(
                    state.join("owner.json"),
                    serde_json::json!({ "pin_directory": pins }).to_string(),
                )
                .unwrap();
                drop(claim_record(&root.path().join("records"), &pins, &state).unwrap());
            }
            std::fs::remove_dir_all(root.path().join("gone")).unwrap();
            Self { root }
        }

        fn pins(&self, name: &str) -> PathBuf {
            self.root
                .path()
                .join("bpf")
                .join(format!("reliaburger-{name}"))
        }

        fn run(
            &self,
            confirmed: bool,
            terminal: bool,
            answer: &str,
        ) -> (anyhow::Result<()>, String) {
            self.run_only(None, confirmed, terminal, answer)
        }

        fn run_only(
            &self,
            only: Option<&std::path::Path>,
            confirmed: bool,
            terminal: bool,
            answer: &str,
        ) -> (anyhow::Result<()>, String) {
            let bpffs = self.root.path().join("bpf");
            let records = self.root.path().join("records");
            let host = CleanupHost {
                bpffs: &bpffs,
                prefix: "reliaburger-",
                records: &records,
                only,
                terminal,
            };
            let mut out = Vec::new();
            let result = cleanup_orphaned_pins(&host, confirmed, &mut answer.as_bytes(), &mut out);
            (result, String::from_utf8(out).unwrap())
        }
    }

    #[test]
    fn cleanup_with_no_terminal_and_no_yes_refuses_and_removes_nothing() {
        let host = PinHost::new();
        let (result, out) = host.run(false, false, "");
        assert!(result.unwrap_err().to_string().contains("--yes"));
        assert!(out.contains("orphaned") && out.contains("stopped"), "{out}");
        assert!(host.pins("gone").exists());
    }

    #[test]
    fn cleanup_asks_and_a_no_keeps_everything() {
        let host = PinHost::new();
        let (result, out) = host.run(false, true, "n\n");
        result.unwrap();
        assert!(
            out.contains("Remove 1 orphaned pin directories? [y/N]"),
            "{out}"
        );
        assert!(out.contains("nothing removed"), "{out}");
        assert!(host.pins("gone").exists());
    }

    #[test]
    fn cleanup_removes_only_the_orphan_on_a_yes() {
        let host = PinHost::new();
        let (result, out) = host.run(false, true, "y\n");
        result.unwrap();
        assert!(
            out.contains(&format!("removed {}", host.pins("gone").display())),
            "{out}"
        );
        assert!(!host.pins("gone").exists());
        assert!(host.pins("kept").join("onion_connect_link").exists());
    }

    #[test]
    fn cleanup_with_yes_removes_without_asking() {
        let host = PinHost::new();
        let (result, out) = host.run(true, false, "");
        result.unwrap();
        assert!(!out.contains("[y/N]"), "{out}");
        assert!(!host.pins("gone").exists());
    }

    /// One orphan that can't be removed fails the command, after trying
    /// the rest.
    #[test]
    fn cleanup_reports_a_removal_that_failed() {
        let host = PinHost::new();
        std::fs::create_dir(host.pins("gone").join("nested")).unwrap();
        let (result, out) = host.run(true, false, "");
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("1 orphaned pin directories could not be removed")
        );
        assert!(out.contains("cannot remove"), "{out}");
    }

    /// The hidden `--pin-directory` looks at that directory only.
    #[test]
    fn cleanup_of_one_pin_directory_leaves_the_others() {
        let host = PinHost::new();
        let (result, out) = host.run_only(Some(&host.pins("kept")), true, false, "");
        result.unwrap();
        assert!(!out.contains("reliaburger-gone"), "{out}");
        assert!(out.contains("no orphaned pins"), "{out}");
        assert!(host.pins("gone").exists());
        let (result, out) = host.run_only(Some(&host.pins("gone")), true, false, "");
        result.unwrap();
        assert!(out.contains("removed"), "{out}");
        assert!(!host.pins("gone").exists());
    }

    /// Pins whose data directory can't be seen are kept, with the way out
    /// for when it really is gone (#3055).
    #[test]
    fn cleanup_says_how_to_remove_unverifiable_pins_by_hand() {
        let host = PinHost::new();
        let record = host.root.path().join("records/reliaburger-gone");
        let mut written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        written["devices"] = serde_json::json!([1, 2, 2]);
        std::fs::write(&record, serde_json::to_vec(&written).unwrap()).unwrap();
        let (result, out) = host.run(true, false, "");
        result.unwrap();
        assert!(out.contains("unverifiable"), "{out}");
        assert!(
            out.contains(&format!(
                "is really gone, not just unmounted, remove these with: sudo rm -r {}",
                host.pins("gone").display()
            )),
            "{out}"
        );
        assert!(host.pins("gone").exists());
    }

    #[test]
    fn a_finished_retirement_removes_the_empty_pin_directory() {
        let root = tempfile::tempdir().unwrap();
        let pins = root.path().join("pins");
        std::fs::create_dir(&pins).unwrap();
        finish_retirement(Ok(()), &root.path().join("state"), &pins).unwrap();
        assert!(!pins.exists());
    }

    /// A failure before the manifest says Retired leaves the pin directory:
    /// a Bun starting in that moment is about to pin into it (#3055).
    #[test]
    fn a_failed_retirement_keeps_the_pin_directory_unless_retired() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("kernel-policy");
        std::fs::create_dir(&state).unwrap();
        let pins = root.path().join("pins");
        std::fs::create_dir(&pins).unwrap();
        let failed = || Err(anyhow::anyhow!("claim refused"));
        std::fs::write(state.join("owner.json"), r#"{"phase":"Preparing"}"#).unwrap();
        assert!(finish_retirement(failed(), &state, &pins).is_err());
        assert!(pins.exists());
        // Only the owner record was left: the pins are gone, so is the
        // directory, and the error still says what failed.
        std::fs::write(state.join("owner.json"), r#"{"phase":"Retired"}"#).unwrap();
        let error = finish_retirement(failed(), &state, &pins).unwrap_err();
        assert!(error.to_string().contains("claim refused"));
        assert!(!pins.exists());
    }

    #[test]
    fn cleanup_with_nothing_pinned_says_so() {
        let host = PinHost::new();
        std::fs::remove_dir_all(host.root.path().join("bpf")).unwrap();
        let (result, out) = host.run(false, false, "");
        result.unwrap();
        assert!(out.contains("no Reliaburger eBPF pins"), "{out}");
    }

    /// A misspelt runtime is refused by clap, before Bun does any work.
    #[test]
    fn an_unknown_runtime_is_refused_while_parsing_the_flags() {
        let error = Cli::try_parse_from(["bun", "--runtime", "rnuc"])
            .err()
            .expect("rnuc isn't a runtime");
        assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
        let cli = Cli::try_parse_from(["bun", "--runtime", "mixed"]).unwrap();
        assert_eq!(cli.runtime, RuntimeChoice::Mixed);
        let cli = Cli::try_parse_from(["bun"]).unwrap();
        assert_eq!(cli.runtime, RuntimeChoice::Auto);
    }

    #[tokio::test]
    async fn apple_selection_explains_the_linux_vm_release_profile() {
        let root = tempfile::tempdir().unwrap();
        let error = select_runtime(
            RuntimeChoice::Apple,
            root.path(),
            root.path(),
            &Default::default(),
            std::time::Duration::from_secs(10),
        )
        .await
        .err()
        .expect("direct Apple Container must be unavailable for 0.1.0");
        let message = error.to_string();
        assert!(message.contains("0.1.0"), "{message}");
        assert!(message.contains("managed Linux VM"), "{message}");
        assert!(message.contains("relish setup --quickstart"), "{message}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rootless_cluster_is_refused_for_every_selection_that_picks_runc() {
        for (selection, runc_installed) in [
            (RuntimeChoice::Runc, false),
            (RuntimeChoice::Mixed, false),
            (RuntimeChoice::Auto, true),
        ] {
            let error = refuse_rootless_cluster(selection, true, runc_installed)
                .expect_err("rootless runc cannot join a cluster");
            assert_eq!(
                error.to_string(),
                ROOTLESS_CLUSTER_UNSUPPORTED,
                "{selection}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rootless_cluster_is_allowed_when_no_rootless_runc_is_selected() {
        // Rootful runc, the process runtime, and `auto` without runc all
        // cluster; Apple fails later with its own message.
        for (selection, rootless, runc_installed) in [
            (RuntimeChoice::Runc, false, true),
            (RuntimeChoice::Mixed, false, true),
            (RuntimeChoice::Auto, false, true),
            (RuntimeChoice::Process, true, true),
            (RuntimeChoice::Auto, true, false),
            (RuntimeChoice::Apple, true, true),
        ] {
            refuse_rootless_cluster(selection, rootless, runc_installed).unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn explicit_runc_disables_host_execution_and_mixed_enables_both() {
        use reliaburger::grill::{Grill, records::RuntimeKind};
        let root = tempfile::tempdir().unwrap();
        for (mode, host) in [(RuntimeChoice::Runc, false), (RuntimeChoice::Mixed, true)] {
            let runtime = select_runtime(
                mode,
                &root.path().join(mode.to_string()),
                &root.path().join("images"),
                &Default::default(),
                std::time::Duration::from_secs(10),
            )
            .await
            .unwrap();
            assert_eq!(
                runtime.supports_runtime(RuntimeKind::Process),
                host,
                "{mode}"
            );
            assert!(runtime.supports_runtime(RuntimeKind::Runc));
            let policy = reliaburger::config::process_workloads::ProcessWorkloadsConfig {
                allowed_binaries: vec!["/bin/true".into()],
                mount_isolation: false,
            };
            let name = if host { "runc+process" } else { "runc" };
            assert_eq!(host_workloads_enabled(name, &policy), host);
            assert!(!host_workloads_enabled(name, &Default::default()));
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn runc_selection_uses_the_nodes_private_image_storage() {
        let root = tempfile::tempdir().unwrap();
        let runtime = select_runtime(
            RuntimeChoice::Runc,
            &root.path().join("instances"),
            &root.path().join("custom-images"),
            &Default::default(),
            std::time::Duration::from_secs(10),
        )
        .await
        .unwrap();
        let store = runtime.image_store().unwrap();
        let image = reliaburger::grill::image::ImageReference::parse("alpine:3.19").unwrap();
        assert!(
            store
                .rootfs_path(&image)
                .starts_with(root.path().join("custom-images")),
            "runc ignored the configured node storage: {:?}",
            store.rootfs_path(&image)
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn configured_runc_nodes_keep_prepared_bundles_separate() {
        use reliaburger::grill::{Grill, InstanceId};
        let root = tempfile::tempdir().unwrap();
        let id = InstanceId("default__storage-0".into());
        let mut paths = Vec::new();
        for node in ["first", "second"] {
            let instances = root.path().join(node).join("instances");
            let runtime = create_runc_runtime(
                &instances,
                &root.path().join(node).join("images"),
                true,
                &Default::default(),
            )
            .unwrap();
            let spec: reliaburger::grill::oci::OciSpec = serde_json::from_value(serde_json::json!({
                "root": {"path": "/", "readonly": true},
                "process": {"args": [node], "env": [], "cwd": "/", "user": {"uid": 0, "gid": 0}},
                "mounts": [], "linux": {"namespaces": []}
            })).unwrap();
            runtime.create(&id, &spec).await.unwrap();
            let bundle = instances.join("runc/bundles").join(&id.0);
            assert!(bundle.join("rootfs").is_dir());
            assert!(instances.join("runc/state").is_dir());
            paths.push((node, bundle.join("config.json")));
        }
        for (node, path) in paths {
            let spec: serde_json::Value =
                serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            assert_eq!(spec["process"]["args"], serde_json::json!([node]));
        }
    }

    #[tokio::test]
    async fn storage_directory_preserves_configured_path_and_reports_both_failures() {
        let temp = tempfile::tempdir().unwrap();
        let configured = temp.path().join("configured");
        let fallback = temp.path().join("fallback");
        assert_eq!(
            prepare_storage_directory(&configured, &fallback, "metrics")
                .await
                .unwrap(),
            configured
        );
        assert!(!fallback.exists());
        tokio::fs::remove_dir(&configured).await.unwrap();
        tokio::fs::write(&configured, "occupied").await.unwrap();
        assert_eq!(
            prepare_storage_directory(&configured, &fallback, "metrics")
                .await
                .unwrap(),
            fallback
        );
        tokio::fs::remove_dir(&fallback).await.unwrap();
        tokio::fs::write(&fallback, "occupied").await.unwrap();
        let error = prepare_storage_directory(&configured, &fallback, "metrics")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("configured"));
        assert!(error.contains("fallback"));
        assert!(error.contains("metrics"));
    }

    #[test]
    fn host_workloads_are_not_advertised_under_mount_isolation() {
        // Host apps and jobs are refused under mount isolation (#714), so
        // `relish test` must skip their cases instead of waiting on them (#777).
        let mut policy = reliaburger::config::process_workloads::ProcessWorkloadsConfig {
            allowed_binaries: vec!["/bin/true".into()],
            mount_isolation: false,
        };
        assert!(host_workloads_enabled("process", &policy));
        policy.mount_isolation = true;
        assert!(!host_workloads_enabled("process", &policy));
        assert!(!host_workloads_enabled("runc+process", &policy));
    }

    #[test]
    fn resolve_join_seeds_handles_empty_and_ip_literals() {
        // No seeds → no error, empty list (the node bootstraps a new cluster).
        assert!(resolve_join_seeds(&[]).unwrap().is_empty());
        // An IP literal resolves without touching DNS.
        let seeds = resolve_join_seeds(&["127.0.0.1:9100".to_string()]).unwrap();
        assert_eq!(seeds.len(), 1);
        assert_eq!(
            seeds[0],
            "127.0.0.1:9100".parse::<std::net::SocketAddr>().unwrap()
        );
    }

    #[test]
    fn resolve_join_seeds_errors_when_configured_seeds_all_fail() {
        // A seed with no port can't resolve; configured-but-unresolvable seeds
        // must fail loudly rather than silently bootstrap a new cluster (H4).
        let result = resolve_join_seeds(&["missing-port-entry".to_string()]);
        assert!(result.is_err(), "expected an error, got {result:?}");
    }

    #[test]
    fn process_runtime_refuses_dns_before_workload_creation() {
        let runtime = AnyGrill::Process(ProcessGrill::new());
        let error = configure_workload_dns(runtime, "127.0.0.53:53".parse().unwrap())
            .err()
            .expect("ProcessGrill has no resolver injection path");
        assert!(error.to_string().contains("ProcessGrill"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rootful_runc_derives_gateway_nameserver_for_wildcard_listener() {
        let temp = tempfile::tempdir().unwrap();
        let grill = reliaburger::grill::runc::RuncGrill::new(
            temp.path().join("bundles"),
            reliaburger::grill::ImageStore::new(temp.path().join("images")),
            false,
            temp.path().join("state"),
            std::env::current_exe().unwrap(),
        )
        .unwrap();
        let expected = grill.dns_gateway_address().unwrap();

        let (_, nameserver, freebind) =
            configure_workload_dns(AnyGrill::Runc(grill), "0.0.0.0:53".parse().unwrap())
                .expect("rootful runc wildcard listener should be reachable");
        assert_eq!(nameserver, expected);
        assert!(freebind);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rootful_runc_refuses_host_loopback_nameserver() {
        let temp = tempfile::tempdir().unwrap();
        let grill = reliaburger::grill::runc::RuncGrill::new(
            temp.path().join("bundles"),
            reliaburger::grill::ImageStore::new(temp.path().join("images")),
            false,
            temp.path().join("state"),
            std::env::current_exe().unwrap(),
        )
        .unwrap();

        let error = configure_workload_dns(AnyGrill::Runc(grill), "127.0.0.53:53".parse().unwrap())
            .err()
            .expect("host loopback is isolated from the workload namespace");
        assert!(error.to_string().contains("host loopback"));
    }

    /// The DNS section a node with `[dns] enabled = true` runs with.
    #[cfg(target_os = "linux")]
    fn dns_section(enabled: bool) -> reliaburger::config::node::DnsSection {
        reliaburger::config::node::DnsSection {
            enabled,
            ..Default::default()
        }
    }

    /// Record a live runc launch the way a `--runtime runc` Bun did: under
    /// the runtime configuration that Bun computed, resolver included. The
    /// journal is runc's own; nothing here needs root or a runc binary.
    #[cfg(target_os = "linux")]
    async fn record_runc_launch(
        instances: &std::path::Path,
        images: &std::path::Path,
        nameserver: Option<std::net::Ipv4Addr>,
        id: &reliaburger::grill::InstanceId,
    ) {
        use reliaburger::grill::runc_intent::{IntentConfiguration, IntentJournal};
        let hostname =
            std::fs::read_to_string("/etc/hostname").unwrap_or_else(|_| "localhost".to_string());
        let bundles = std::path::absolute(instances.join("runc").join("bundles")).unwrap();
        std::fs::create_dir_all(&bundles).unwrap();
        let journal = IntentJournal::new(
            bundles.join(".intents"),
            IntentConfiguration {
                bundle_directory: bundles,
                state_directory: std::path::absolute(instances.join("runc").join("state")).unwrap(),
                image_directory: std::path::absolute(images).unwrap(),
                runc_program: "runc".into(),
                rootless: false,
                dns_nameserver: nameserver,
                node_index: reliaburger::grill::netns::node_index_from_id(hostname.trim()),
            },
        );
        let job: reliaburger::config::job::JobSpec =
            toml::from_str("image='alpine:3.20'\ncommand=['/bin/sleep','60']").unwrap();
        let spec = reliaburger::grill::generate_job_oci_spec(
            "frontend",
            "default",
            &job,
            "/sys/fs/cgroup/reliaburger/default/frontend/2",
            None,
        );
        journal
            .claim(id, None)
            .await
            .unwrap()
            .publish(&spec)
            .await
            .unwrap();
    }

    /// The runtimes a `--runtime runc` and a `--runtime mixed` Bun build
    /// from the same node.toml, before DNS configures either.
    #[cfg(target_os = "linux")]
    fn runc_and_mixed(
        instances: &std::path::Path,
        images: &std::path::Path,
    ) -> (AnyGrill, AnyGrill) {
        let mirrors = reliaburger::grill::ImageMirrors::default();
        let runc = || create_runc_runtime(instances, images, false, &mirrors).unwrap();
        let mixed =
            AnyGrill::with_host_processes(runc(), instances, std::env::current_exe().unwrap());
        (AnyGrill::Runc(runc()), mixed)
    }

    /// #839: a runc node with DNS on records its resolver in every launch.
    /// Restarted with `--runtime mixed`, Bun routed those launches before it
    /// gave the runtime its resolver, so the runc journal refused each one
    /// and Bun crash-looped. Routing has to see the configuration Bun runs.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn runc_launches_with_dns_are_routed_once_the_mixed_runtime_has_its_resolver() {
        use reliaburger::grill::Grill;
        let temp = tempfile::tempdir().unwrap();
        let (instances, images) = (temp.path().join("instances"), temp.path().join("images"));
        let id = reliaburger::grill::InstanceId("default__frontend-2".into());
        let section = dns_section(true);

        let (runc, mixed) = runc_and_mixed(&instances, &images);
        let (runc, _) = configure_dns_runtime(runc, &section).unwrap();
        let nameserver = runc.runc_runtime().unwrap().dns_gateway_address();
        record_runc_launch(&instances, &images, nameserver, &id).await;
        // The runc Bun itself reads the launch back: the recorded
        // configuration is the one a runc Bun computes.
        assert_eq!(runc.launch_inventory().await.unwrap().unwrap().len(), 1);

        // A mixed runtime without its resolver is not the one Bun runs.
        assert!(
            route_previous_runtime_launches(&mixed).await.is_err(),
            "the journal accepted a launch recorded under another resolver"
        );

        let (mixed, dns) = prepare_runtime(mixed, &section).await.unwrap();
        assert!(dns.is_some());
        let launches = mixed.launch_inventory().await.unwrap().unwrap();
        assert_eq!(launches.len(), 1);
        assert_eq!(launches[0].instance_id, id);
    }

    /// With DNS off neither runtime has a resolver, and routing still works.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn runc_launches_without_dns_are_routed_by_the_mixed_runtime() {
        use reliaburger::grill::Grill;
        let temp = tempfile::tempdir().unwrap();
        let (instances, images) = (temp.path().join("instances"), temp.path().join("images"));
        let id = reliaburger::grill::InstanceId("default__frontend-2".into());
        let section = dns_section(false);

        let (runc, mixed) = runc_and_mixed(&instances, &images);
        record_runc_launch(&instances, &images, None, &id).await;
        assert_eq!(runc.launch_inventory().await.unwrap().unwrap().len(), 1);

        let (mixed, dns) = prepare_runtime(mixed, &section).await.unwrap();
        assert!(dns.is_none());
        let launches = mixed.launch_inventory().await.unwrap().unwrap();
        assert_eq!(launches.len(), 1);
        assert_eq!(launches[0].instance_id, id);
    }

    use reliaburger::council::CouncilNode;
    use reliaburger::council::log_store::MemLogStore;
    use reliaburger::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use reliaburger::council::state_machine::CouncilStateMachine;
    use reliaburger::council::types::{CouncilConfig, CouncilNodeInfo, RaftRequest};
    use reliaburger::sesame::token::create_token;
    use reliaburger::sesame::types::{ApiRole, TokenScope};

    #[test]
    fn bind_check_refuses_open_non_loopback() {
        // A wide-open API on a routable address must be refused (AUTH3).
        let err = refuse_open_non_loopback_bind("10.0.0.5:9117").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("empty token store"), "message was: {msg}");
        assert!(msg.contains("IP-literal loopback"), "message was: {msg}");
    }

    #[test]
    fn bind_check_allows_loopback() {
        // Loopback is the bootstrap path: the operator mints the first token
        // locally, so a token-less loopback bind is fine.
        refuse_open_non_loopback_bind("127.0.0.1:9117").unwrap();
        refuse_open_non_loopback_bind("[::1]:9117").unwrap();
    }

    #[test]
    fn bind_check_refuses_hostnames() {
        // Even localhost is rejected during the empty-token window: resolving
        // and checking it separately from bind would introduce a TOCTOU gap.
        let err = refuse_open_non_loopback_bind("localhost:9117").unwrap_err();
        assert!(err.to_string().contains("hostnames aren't accepted"));
    }

    #[tokio::test]
    async fn public_listener_waits_for_replicated_tokens() {
        let store = reliaburger::sesame::auth::new_token_store();
        let incoming = store.clone();
        let token = create_token("admin", ApiRole::Admin, TokenScope::default(), None)
            .unwrap()
            .token;
        let replicate = async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            incoming.write().await.push(token);
        };
        // The test proves the listener waits, not how fast: 1 s against a
        // 100 ms poll left a busy host little room (#2955).
        let (result, ()) = tokio::join!(
            await_api_credentials(&store, "0.0.0.0:9117", std::time::Duration::from_secs(10)),
            replicate
        );
        result.unwrap();
        assert!(!store.read().await.is_empty());
    }

    #[tokio::test]
    async fn missing_replicated_credentials_fail_closed_within_deadline() {
        let store = reliaburger::sesame::auth::new_token_store();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            await_api_credentials(&store, "0.0.0.0:9117", std::time::Duration::from_millis(20)),
        )
        .await
        .unwrap();
        assert!(result.unwrap_err().to_string().contains("API credentials"));
        await_api_credentials(&store, "127.0.0.1:9117", std::time::Duration::ZERO)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn refresh_token_store_overwrites_with_current_raft_tokens() {
        // A single-node in-memory council, initialised as leader.
        let raft_router = InMemoryRaftRouter::new();
        let network = InMemoryRaftNetworkFactory::new(1, raft_router.clone());
        let council = CouncilNode::new(
            1,
            CouncilConfig::default(),
            network,
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap();
        raft_router.register(1, &council).await;
        let mut members = BTreeMap::new();
        members.insert(
            1,
            CouncilNodeInfo {
                addr: "127.0.0.1:9444".parse().unwrap(),
                name: "n1".into(),
            },
        );
        council.initialize(members).await.unwrap();

        let store = reliaburger::sesame::auth::new_token_store();
        // Empty to start.
        refresh_token_store(&store, &council).await;
        assert!(store.read().await.is_empty());

        // Create a token in Raft, then refresh: the store picks it up.
        let created = create_token("ci", ApiRole::Deployer, TokenScope::default(), None).unwrap();
        council
            .write(RaftRequest::CreateApiToken(created.token))
            .await
            .unwrap();
        refresh_token_store(&store, &council).await;

        let tokens = store.read().await;
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].name, "ci");
    }

    /// A token created on the leader was refused by every other node until
    /// its next 5 s refresh (the gym's partitioned-node runs, 9 Nov). A change
    /// to the replica's tokens now wakes the refresh at once; the tick stays
    /// for what the replica doesn't announce, and carries on alone if the
    /// announcements stop.
    #[tokio::test(start_paused = true)]
    async fn a_token_change_wakes_the_security_refresh_before_its_tick() {
        let created =
            create_token("agent", ApiRole::ReadOnly, TokenScope::default(), None).unwrap();
        let (sender, mut updates) = tokio::sync::watch::channel(Vec::new());
        let mut ticker = tokio::time::interval(SECURITY_REFRESH_INTERVAL);
        ticker.tick().await;
        let started = tokio::time::Instant::now();

        sender.send_replace(vec![created.token]);
        next_security_refresh(&mut ticker, &mut updates).await;
        assert_eq!(started.elapsed(), std::time::Duration::ZERO);

        // Nothing changed since: the tick.
        next_security_refresh(&mut ticker, &mut updates).await;
        assert_eq!(started.elapsed(), SECURITY_REFRESH_INTERVAL);

        // A closed channel neither spins nor stops the tick.
        drop(sender);
        next_security_refresh(&mut ticker, &mut updates).await;
        assert_eq!(started.elapsed(), SECURITY_REFRESH_INTERVAL * 2);
    }

    /// #1506: a refresh reads the replica first and writes the store second.
    /// A revoke that lands between the two must not be undone, or the revoked
    /// token works here for another five seconds.
    #[tokio::test]
    async fn a_refresh_that_read_before_a_revoke_leaves_the_store_alone() {
        let revoked = create_token("ci", ApiRole::Deployer, TokenScope::default(), None).unwrap();
        let root = create_token("root", ApiRole::Admin, TokenScope::default(), None).unwrap();
        let store = reliaburger::sesame::auth::new_token_store();
        *store.write().await = vec![root.token.clone(), revoked.token.clone()];

        // What the refresh saw and read before the revoke, then the revoke.
        let seen = store.read().await.clone();
        let replica_before_the_revoke = seen.clone();
        store.write().await.retain(|token| token.name != "ci");

        replace_tokens_unless_changed(&store, &seen, replica_before_the_revoke).await;

        let tokens = store.read().await;
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].name, "root");
    }

    /// The ordinary tick: nothing touched the store, so the replica wins.
    #[tokio::test]
    async fn a_refresh_replaces_a_store_nothing_changed() {
        let created = create_token("ci", ApiRole::Deployer, TokenScope::default(), None).unwrap();
        let store = reliaburger::sesame::auth::new_token_store();
        let seen = store.read().await.clone();

        replace_tokens_unless_changed(&store, &seen, vec![created.token.clone()]).await;

        assert_eq!(*store.read().await, vec![created.token]);
    }

    /// A config with require_mtls but no identity on disk.
    fn mtls_config_without_identity() -> (NodeConfig, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = NodeConfig::default();
        config.security.require_mtls = true;
        // Point the data dir at an empty temp dir so no identity is found.
        config.storage.data = dir.path().to_path_buf();
        (config, dir)
    }

    #[test]
    fn require_mtls_without_identity_refuses_to_bootstrap() {
        let (config, _dir) = mtls_config_without_identity();
        let params = cluster_params_from_config(&config).unwrap();
        assert!(params.identity.is_none());
        assert!(params.seeds.is_empty(), "bootstrap node has no seeds");

        let err = enforce_mtls_mode(&config, &params).unwrap_err();
        assert!(
            err.to_string().contains("relish init"),
            "bootstrap error should point at `relish init`, got: {err}"
        );
    }

    #[test]
    fn require_mtls_without_identity_tells_a_joiner_to_enrol() {
        let (mut config, _dir) = mtls_config_without_identity();
        config.cluster.join = vec!["127.0.0.1:9443".to_string()];
        let params = cluster_params_from_config(&config).unwrap();
        assert!(!params.seeds.is_empty(), "joiner has a seed");

        let err = enforce_mtls_mode(&config, &params).unwrap_err();
        assert!(
            err.to_string().contains("relish join"),
            "joiner error should point at `relish join`, got: {err}"
        );
    }

    #[test]
    fn changing_a_node_name_requires_fresh_enrolment() {
        let dir = tempfile::tempdir().unwrap();
        reliaburger::relish::commands::init_with_throwaway_root(
            dir.path(),
            "secure-test",
            "old-worker",
        )
        .unwrap();
        let mut config = NodeConfig::from_file(&dir.path().join("reliaburger.toml")).unwrap();
        config.node.name = Some("fresh-worker".into());
        let error = cluster_params_from_config(&config)
            .err()
            .expect("renaming the config must not reuse the old identity");
        assert!(error.to_string().contains("identity"));
    }

    #[test]
    fn normal_init_config_loads_the_generated_identity_for_mtls() {
        let dir = tempfile::tempdir().unwrap();
        reliaburger::relish::commands::init_with_throwaway_root(
            dir.path(),
            "secure-test",
            "node-secure",
        )
        .unwrap();
        let config = NodeConfig::from_file(&dir.path().join("reliaburger.toml")).unwrap();

        assert!(config.security.require_mtls);
        let params = cluster_params_from_config(&config).unwrap();
        let identity = params
            .identity
            .as_ref()
            .expect("normal init should produce loadable mTLS identity parameters");
        assert_eq!(identity.snapshot().node_id, "node-secure");
        enforce_mtls_mode(&config, &params).unwrap();
    }

    fn plaintext_cluster_config(advertise: &str) -> NodeConfig {
        let mut config = NodeConfig::default();
        config.security.require_mtls = false;
        config.network.advertise_address = Some(advertise.to_string());
        config
    }

    #[test]
    fn plaintext_cluster_on_a_routable_address_is_refused_without_ack() {
        let config = plaintext_cluster_config("192.0.2.10");
        let params = cluster_params_from_config(&config).unwrap();
        let err = enforce_cluster_transport_security(&config, &params).unwrap_err();
        assert!(
            err.to_string().contains("allow_insecure_cluster")
                && err.to_string().contains("192.0.2.10"),
            "routable plaintext cluster must be refused with guidance, got: {err}"
        );
    }

    #[test]
    fn plaintext_cluster_on_loopback_is_allowed() {
        // Single-host dev/test: loopback plaintext is not network-reachable.
        let config = plaintext_cluster_config("127.0.0.1");
        let params = cluster_params_from_config(&config).unwrap();
        enforce_cluster_transport_security(&config, &params).unwrap();
    }

    #[test]
    fn plaintext_cluster_on_a_routable_address_is_allowed_with_explicit_ack() {
        let mut config = plaintext_cluster_config("192.0.2.10");
        config.security.allow_insecure_cluster = true;
        let params = cluster_params_from_config(&config).unwrap();
        enforce_cluster_transport_security(&config, &params).unwrap();
    }

    #[test]
    fn mtls_cluster_on_a_routable_address_needs_no_insecure_ack() {
        let mut config = plaintext_cluster_config("192.0.2.10");
        config.security.require_mtls = true; // identity handling is enforce_mtls_mode's job
        let params = cluster_params_from_config(&config).unwrap();
        enforce_cluster_transport_security(&config, &params).unwrap();
    }

    #[test]
    fn development_plaintext_init_sets_the_insecure_cluster_ack() {
        let dir = tempfile::tempdir().unwrap();
        let operator = reliaburger::sesame::age_classic::generate_identity();
        reliaburger::relish::commands::init_with_security(
            dir.path(),
            "dev",
            "node-01",
            reliaburger::relish::commands::InitSecurityMode::DevelopmentPlaintext,
            &reliaburger::relish::ca_cmd::InitRootBackup {
                path: dir.path().join("root-backup.age"),
                target: reliaburger::relish::ca_cmd::BackupTarget::Recipient(
                    operator.to_public().to_string(),
                ),
            },
            reliaburger::relish::OutputFormat::Human,
        )
        .unwrap();
        let config = NodeConfig::from_file(&dir.path().join("reliaburger.toml")).unwrap();
        assert!(!config.security.require_mtls);
        assert!(
            config.security.allow_insecure_cluster,
            "development-plaintext init must acknowledge insecure cluster transports"
        );
    }

    #[test]
    fn mtls_mode_accepts_a_bootstrap_node_that_opts_into_plaintext() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = NodeConfig::default();
        config.storage.data = dir.path().to_path_buf();
        // Plaintext is an explicit opt-in, never the default.
        config.security.require_mtls = false;
        let params = cluster_params_from_config(&config).unwrap();
        assert!(enforce_mtls_mode(&config, &params).is_ok());
    }

    #[test]
    fn a_default_cluster_config_without_an_identity_refuses_and_names_relish_init() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = NodeConfig::default();
        config.storage.data = dir.path().to_path_buf();
        let params = cluster_params_from_config(&config).unwrap();
        let err = enforce_mtls_mode(&config, &params).unwrap_err();
        assert!(
            err.to_string().contains("relish init"),
            "an omitted [security] section must fail closed, got: {err}"
        );
    }
    #[tokio::test]
    async fn api_tls_connection_drains_inflight_work_before_retiring() {
        use reliaburger::sesame::connection::{
            MAX_TLS_CONNECTION_LIFETIME, TLS_CONNECTION_DRAIN_GRACE,
        };
        use std::sync::Arc;
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let started = Arc::new(tokio::sync::Notify::new());
        let finish = Arc::new(tokio::sync::Notify::new());
        let route_started = started.clone();
        let route_finish = finish.clone();
        let router = axum::Router::new().route(
            "/slow",
            axum::routing::get(move || {
                let started = route_started.clone();
                let finish = route_finish.clone();
                async move {
                    started.notify_one();
                    finish.notified().await;
                    axum::http::StatusCode::NO_CONTENT
                }
            }),
        );
        let (certificate, key) = reliaburger::wrapper::tls::generate_self_signed_cert().unwrap();
        let config =
            reliaburger::wrapper::tls::build_tls_config(vec![certificate.clone()], key).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(reliaburger::sesame::connection::serve_router_over_tls(
            listener,
            tokio_rustls::TlsAcceptor::from(config),
            router,
            reliaburger::sesame::connection::ConnectionTimeouts::PRODUCTION,
            shutdown.clone(),
        ));
        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate).unwrap();
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            reliaburger::tls_provider::ring(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        let mut stream = connector
            .connect(
                rustls::pki_types::ServerName::try_from("localhost").unwrap(),
                tokio::net::TcpStream::connect(address).await.unwrap(),
            )
            .await
            .unwrap();
        stream
            .write_all(b"GET /slow HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), started.notified())
            .await
            .unwrap();
        tokio::time::pause();
        tokio::time::advance(
            MAX_TLS_CONNECTION_LIFETIME - TLS_CONNECTION_DRAIN_GRACE + Duration::from_secs(1),
        )
        .await;
        tokio::task::yield_now().await;
        tokio::time::resume();
        finish.notify_one();
        let mut headers = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !headers.ends_with(b"\r\n\r\n") {
                assert!(headers.len() < 4096);
                headers.push(stream.read_u8().await.unwrap());
            }
        })
        .await
        .unwrap();
        assert!(
            headers.starts_with(b"HTTP/1.1 204"),
            "inflight work must finish during the drain grace"
        );
        let retired = tokio::time::timeout(Duration::from_secs(3), stream.read_u8()).await;
        assert!(
            retired.is_ok(),
            "the drained connection must close without waiting for another request"
        );
        assert!(retired.unwrap().is_err());
        shutdown.cancel();
    }
    #[tokio::test]
    async fn api_tls_exposes_only_the_certificate_from_the_actual_handshake() {
        use reliaburger::sesame::{
            ca, identity_store::NodeIdentity, mtls, renewal::TlsPeerCertificate,
            types::SerialNumber,
        };
        let hierarchy = ca::generate_ca_hierarchy("peer-extension", b"test-ikm").unwrap();
        let identity = |node: &str, serial| {
            let (certificate_der, private_key_der, serial) = ca::issue_node_cert(
                node,
                SerialNumber(serial),
                &hierarchy.node.signing_keypair,
                &hierarchy.node.certificate_params,
            )
            .unwrap();
            NodeIdentity {
                node_id: node.into(),
                certificate_der,
                private_key_der,
                serial,
                ca_generation: 0,
                trust: reliaburger::sesame::trust::TrustSet::single(
                    hierarchy.node.ca.certificate_der.clone(),
                    hierarchy.root.ca.certificate_der.clone(),
                ),
                node_ca_der: hierarchy.node.ca.certificate_der.clone(),
                root_ca_der: hierarchy.root.ca.certificate_der.clone(),
                not_before: std::time::SystemTime::UNIX_EPOCH,
                not_after: std::time::SystemTime::UNIX_EPOCH,
            }
        };
        let server = identity("server", 10);
        let client = identity("client", 11);
        let router = axum::Router::new().route(
            "/peer",
            axum::routing::get(
                |peer: Option<axum::Extension<TlsPeerCertificate>>| async move {
                    peer.map(|peer| {
                        reliaburger::sesame::cert::serial_from_der(&peer.0.0)
                            .unwrap()
                            .0
                            .to_string()
                    })
                    .unwrap_or_else(|| "anonymous".into())
                },
            ),
        );
        let config = mtls::build_api_server_config(&server, mtls::CrlHandle::default()).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://{}/peer", listener.local_addr().unwrap());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(reliaburger::sesame::connection::serve_router_over_tls(
            listener,
            tokio_rustls::TlsAcceptor::from(config),
            router,
            reliaburger::sesame::connection::ConnectionTimeouts::PRODUCTION,
            shutdown.clone(),
        ));
        let http = mtls::build_cluster_http_client(&client, mtls::CrlHandle::default()).unwrap();
        assert_eq!(
            http.get(&url)
                .timeout(std::time::Duration::from_secs(5))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "11"
        );
        let anonymous = mtls::build_ca_pinned_client(server.trust.clone()).unwrap();
        assert_eq!(
            anonymous
                .get(&url)
                .header("x-client-certificate", "11")
                .header("x-node-id", "client")
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "anonymous"
        );
        shutdown.cancel();
    }
    #[test]
    fn metrics_archive_owners_survive_restarts_and_plaintext_label_changes() {
        let root = tempfile::tempdir().unwrap();
        let mut config = NodeConfig::default();
        config.storage.data = root.path().to_path_buf();
        config.node.name = Some("same-label".into());
        let first = metrics_archive_owner(&config, &root.path().join("first")).unwrap();
        let second = metrics_archive_owner(&config, &root.path().join("second")).unwrap();
        assert_ne!(
            first, second,
            "duplicate human labels must not share archives"
        );
        config.node.name = Some("renamed-label".into());
        assert_eq!(
            metrics_archive_owner(&config, &root.path().join("first")).unwrap(),
            first
        );
        let backup = root.path().join("recovered");
        std::fs::create_dir(&backup).unwrap();
        std::fs::copy(
            root.path().join("first/metrics-archive-owner"),
            backup.join("metrics-archive-owner"),
        )
        .unwrap();
        assert_eq!(metrics_archive_owner(&config, &backup).unwrap(), first);
    }

    #[test]
    fn metrics_archive_owner_refuses_corruption_and_failed_persistence() {
        let root = tempfile::tempdir().unwrap();
        let mut config = NodeConfig::default();
        config.storage.data = root.path().to_path_buf();
        std::fs::write(root.path().join("metrics-archive-owner"), "partial").unwrap();
        assert!(
            metrics_archive_owner(&config, root.path())
                .unwrap_err()
                .to_string()
                .contains("invalid metrics archive owner")
        );
        let blocked = root.path().join("regular-file");
        std::fs::write(&blocked, "blocked").unwrap();
        assert!(metrics_archive_owner(&config, &blocked).is_err());
    }

    #[test]
    fn remote_plaintext_owners_refuse_configured_paths_that_would_share_a_fallback() {
        let root = tempfile::tempdir().unwrap();
        let shared_fallback = root.path().join("shared-user-fallback");
        let mut first = NodeConfig::default();
        first.node.name = Some("first-node".into());
        // A valid, explicitly configured empty identity directory lets a
        // plaintext node reach the storage fallback instead of failing an
        // unrelated identity lookup under the blocked data path.
        let identities = root.path().join("empty-identities");
        std::fs::create_dir(&identities).unwrap();
        first.security.identity_dir = Some(identities);
        first.metrics.object_store_url = "s3://bucket/archive".into();
        first.storage.data = root.path().join("blocked-first");
        std::fs::write(&first.storage.data, "not a directory").unwrap();
        let mut second = first.clone();
        second.node.name = Some("second-node".into());
        second.storage.data = root.path().join("blocked-second");
        std::fs::write(&second.storage.data, "not a directory").unwrap();
        // A per-user fallback would choose the same archive identity for two
        // distinct nodes. Remote production startup refuses both configured paths.
        assert_eq!(
            metrics_archive_owner(&first, &shared_fallback).unwrap(),
            metrics_archive_owner(&second, &shared_fallback).unwrap()
        );
        assert!(configured_metrics_archive_owner(&first).is_err());
        assert!(configured_metrics_archive_owner(&second).is_err());
        first.metrics.object_store_url.clear();
        assert!(
            configured_metrics_archive_owner(&first).unwrap().is_empty(),
            "local metrics keep their existing fallback behavior"
        );
    }

    #[test]
    fn enrolled_metrics_archive_owner_uses_the_root_and_certificate_node_id() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        reliaburger::relish::commands::init_with_throwaway_root(
            first.path(),
            "first-cluster",
            "shared-label",
        )
        .unwrap();
        reliaburger::relish::commands::init_with_throwaway_root(
            second.path(),
            "second-cluster",
            "shared-label",
        )
        .unwrap();
        let config_one = NodeConfig::from_file(&first.path().join("reliaburger.toml")).unwrap();
        let config_two = NodeConfig::from_file(&second.path().join("reliaburger.toml")).unwrap();
        let one = metrics_archive_owner(&config_one, first.path()).unwrap();
        let two = metrics_archive_owner(&config_two, second.path()).unwrap();
        assert_ne!(one, two);
        assert!(one.ends_with(":shared-label"));
        assert_eq!(
            metrics_archive_owner(&config_one, first.path()).unwrap(),
            one
        );
        assert!(!first.path().join("metrics-archive-owner").exists());
    }

    #[test]
    fn enrolled_metrics_archive_owner_survives_leaf_renewal_and_uses_certificate_node_id() {
        use reliaburger::sesame::{ca, identity_store, types::SerialNumber};
        let directory = tempfile::tempdir().unwrap();
        let mut config = NodeConfig::default();
        config.storage.data = directory.path().to_path_buf();
        config.node.name = Some("first-human-label".into());
        let hierarchy = ca::generate_ca_hierarchy("archive-owner", b"archive-owner-test").unwrap();
        let issue = |node_id: &str, serial| {
            let (certificate_der, private_key_der, serial) = ca::issue_node_cert(
                node_id,
                SerialNumber(serial),
                &hierarchy.node.signing_keypair,
                &hierarchy.node.certificate_params,
            )
            .unwrap();
            identity_store::NodeIdentity {
                node_id: node_id.into(),
                certificate_der,
                private_key_der,
                serial,
                ca_generation: 0,
                trust: reliaburger::sesame::trust::TrustSet::single(
                    hierarchy.node.ca.certificate_der.clone(),
                    hierarchy.root.ca.certificate_der.clone(),
                ),
                node_ca_der: hierarchy.node.ca.certificate_der.clone(),
                root_ca_der: hierarchy.root.ca.certificate_der.clone(),
                not_before: std::time::SystemTime::UNIX_EPOCH,
                not_after: std::time::SystemTime::UNIX_EPOCH,
            }
        };
        let identity = node_identity_dir(&config);
        let original = issue("certificate-node", 100);
        identity_store::save(&identity, &original).unwrap();
        let owner = metrics_archive_owner(&config, directory.path()).unwrap();
        config.node.name = Some("renamed-human-label".into());
        let renewed = issue("certificate-node", 101);
        assert_ne!(renewed.certificate_der, original.certificate_der);
        identity_store::save(&identity, &renewed).unwrap();
        assert_eq!(
            metrics_archive_owner(&config, directory.path()).unwrap(),
            owner,
            "renewing a leaf under the same root and NodeId must reopen its archive"
        );
        identity_store::save(&identity, &issue("another-certificate-node", 102)).unwrap();
        assert_ne!(
            metrics_archive_owner(&config, directory.path()).unwrap(),
            owner,
            "human labels must not select the archive for a different certificate NodeId"
        );
        assert!(!directory.path().join("metrics-archive-owner").exists());
    }
}
