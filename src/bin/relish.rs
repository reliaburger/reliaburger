//! Relish — the Reliaburger CLI.
//!
//! Command-line interface for managing a Reliaburger cluster.
//! Launches a TUI when invoked with no arguments.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use reliaburger::relish::OutputFormat;
use reliaburger::relish::commands;

#[derive(Parser)]
#[command(
    name = "relish",
    version = reliaburger::upgrade::version::VERSION_LINE.as_str(),
    about = "Reliaburger CLI"
)]
struct Cli {
    /// Output format: human, json, or yaml. Every command takes json and
    /// yaml except the interactive ones, which refuse them.
    #[arg(short = 'o', long, default_value = "human", global = true)]
    output: OutputFormat,

    /// API token for authenticating to the agent. Overrides `RELIABURGER_TOKEN`.
    #[arg(long, global = true)]
    token: Option<String>,

    /// Path to the cluster CA certificate (PEM). When set, the CLI reaches
    /// the agent API over HTTPS. Overrides `RELIABURGER_CA_CERT`.
    #[arg(long, global = true)]
    ca_cert: Option<PathBuf>,

    /// Bun API base URL. Overrides `RELIABURGER_ENDPOINT`, the saved
    /// context's endpoints (whose other nodes it falls over to when the
    /// first doesn't answer) and the default local address
    /// (`http[s]://127.0.0.1:9117`).
    #[arg(long, global = true, value_parser = parse_endpoint)]
    endpoint: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

fn parse_severity(value: &str) -> Result<reliaburger::bun::events::EventSeverity, String> {
    serde_json::from_value(serde_json::Value::String(value.to_string()))
        .map_err(|_| format!("{value:?} isn't a severity: use info, warning or critical"))
}

fn parse_endpoint(value: &str) -> Result<String, String> {
    reliaburger::relish::client::validate_endpoint(value).map_err(|error| error.to_string())?;
    Ok(value.trim_end_matches('/').to_string())
}

// Separating this parser keeps Clap's generated enum parser within the ordinary
// Rust test-thread stack even as the scenario arguments grow.
#[derive(clap::Args)]
struct BenchOptions {
    /// Timed job scenario instead of the ordinary suite (60s, concurrency 27).
    #[arg(long, value_enum, conflicts_with_all = ["quick", "capacity", "disruptive", "yes"])]
    scenario: Option<reliaburger::relish::bench_jobs::JobScenario>,
    /// Measurement window for job scenarios; positive drain follows it.
    #[arg(long, default_value_t = 60, requires = "scenario", value_parser = clap::value_parser!(u32).range(1..=86400))]
    seconds: u32,
    /// Per-node job cap, or local child cap for the VM baseline.
    #[arg(long, default_value_t = 27, requires = "scenario", value_parser = clap::value_parser!(u32).range(1..=256))]
    concurrency: u32,
    /// Per-command CPU request in millicores; limit is one core, memory 32Mi.
    #[arg(long, default_value_t = 25, requires = "scenario", value_parser = clap::value_parser!(u32).range(1..=1000))]
    cpu_request: u32,
    /// Digest-pinned BusyBox image for container job scenarios.
    #[arg(long, default_value = reliaburger::relish::bench_jobs::DEFAULT_IMAGE, requires = "scenario")]
    image: String,
    /// BusyBox override: workers default to /bin/busybox; baseline extracts the pinned image.
    #[arg(long, env = "RELIABURGER_BENCH_EXEC", requires = "scenario")]
    exec: Option<PathBuf>,
    /// Namespace for this benchmark's own job submission.
    #[arg(long, default_value = "default", requires = "scenario")]
    namespace: String,
    /// Save strict JSON evidence without overwriting an existing file.
    #[arg(long, env = "RELIABURGER_BENCH_REPORT", requires = "scenario")]
    report: Option<PathBuf>,
    /// Abbreviated suite for development and CI.
    #[arg(long)]
    quick: bool,
    /// Compare with a previous JSON benchmark report (a suite report, or a
    /// `--report` file from the same job scenario).
    #[arg(long)]
    compare: Option<PathBuf>,
    /// Largest drop in a job scenario's rate, in percent, that `--compare` passes.
    #[arg(long, default_value_t = reliaburger::relish::bench_jobs::DEFAULT_TOLERANCE_PERCENT, requires_all = ["scenario", "compare"], value_parser = clap::value_parser!(u32).range(1..=90))]
    tolerance: u32,
    /// Deliberately schedule minimal workloads until the cluster is full.
    #[arg(long, requires = "yes")]
    capacity: bool,
    /// Include the leader-failure reconstruction benchmark.
    #[arg(long, requires = "yes")]
    disruptive: bool,
    /// Acknowledge capacity saturation and disruptive benchmark effects.
    #[arg(long)]
    yes: bool,
}

// Its own parser, boxed, like `BenchOptions`: inline fields would grow the
// generated `Command` parser past the test-thread stack.
// `relish run`, boxed to keep the generated `Command` parser
// small (see `AuditOptions`).
#[derive(clap::Args)]
struct RunOptions {
    /// Name for the array (required: task arrays are the only kind of
    /// run so far).
    #[arg(long = "batch", value_name = "NAME")]
    batch: String,
    /// Number of tasks; one uses the same indexed executor.
    #[arg(long, default_value_t = 1)]
    count: u32,
    /// Register a durable UTC cron schedule (five fields, or a macro such
    /// as @daily) instead of running now.
    #[arg(long)]
    schedule: Option<String>,
    /// Host binary every task runs.
    #[arg(long, required_unless_present = "image", conflicts_with = "image")]
    exec: Option<PathBuf>,
    /// OCI image executed by the owned Linux runtime.
    #[arg(long, required_unless_present = "exec", conflicts_with = "exec")]
    image: Option<String>,
    /// Job backend: runc (default), process (requires --exec), or shared-runc.
    #[arg(long, value_enum, default_value_t = reliaburger::config::job::JobRuntime::Runc)]
    runtime: reliaburger::config::job::JobRuntime,
    /// CPU request-limit range, such as 250m-500m.
    #[arg(long)]
    cpu: Option<String>,
    /// Memory request-limit range, such as 64Mi-128Mi.
    #[arg(long)]
    memory: Option<String>,
    /// Tasks per chunk: the unit the cluster hands to nodes.
    #[arg(long, default_value_t = reliaburger::meat::task_array::DEFAULT_CHUNK_SIZE)]
    chunk: u32,
    /// Attempts per task before it counts as failed.
    #[arg(long, default_value_t = reliaburger::meat::task_array::DEFAULT_MAX_ATTEMPTS)]
    max_attempts: u8,
    /// Stop the whole array once more than this many tasks have failed.
    #[arg(long)]
    max_failed: Option<u32>,
    /// Per-attempt timeout, in seconds; 0 means no deadline.
    #[arg(long, default_value_t = reliaburger::meat::task_array::DEFAULT_TASK_TIMEOUT_SECS)]
    timeout: u32,
    /// Most tasks one node runs at once (default: 256, bounded by requests).
    #[arg(long)]
    concurrency: Option<u32>,
    /// Namespace the array belongs to.
    #[arg(short = 'n', long, default_value = "default")]
    namespace: String,
    /// An environment variable for every task (repeatable).
    #[arg(long = "env", value_name = "KEY=VALUE")]
    env: Vec<String>,
    /// Reuse the key printed by an earlier submission that timed out.
    #[arg(long, value_name = "KEY")]
    idempotency_key: Option<String>,
    /// Arguments after `--`; `{index}` becomes the task's index.
    #[arg(last = true)]
    args: Vec<String>,
}

/// `relish setup --profile`: what each node is sized for (#2561).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum SetupProfile {
    /// 2 GiB of memory or more.
    Standard,
    /// 1 GiB of memory.
    Lite,
}

impl From<SetupProfile> for reliaburger::config::node::NodeProfile {
    fn from(profile: SetupProfile) -> Self {
        match profile {
            SetupProfile::Standard => Self::Standard,
            SetupProfile::Lite => Self::Lite,
        }
    }
}

// `relish setup`, boxed to keep the generated `Command` parser
// small (see `AuditOptions`).
#[derive(clap::Args)]
#[command(group(clap::ArgGroup::new("managed").args(["quickstart", "ssh"]).multiple(false)))]
struct SetupOptions {
    /// Boot a secure managed Linux cluster and verify a sample container.
    #[arg(long, conflicts_with_all = ["dir", "release_url", "binary_dir"])]
    quickstart: bool,
    /// Build a cluster on Linux machines you already have: user@host,user@host,...
    #[arg(long, value_name = "MACHINES", conflicts_with_all = ["dir", "release_url", "binary_dir"])]
    ssh: Option<String>,
    /// The address peers should use for each machine, comma separated, in the same order.
    #[arg(long, value_name = "ADDRESSES", requires = "ssh")]
    advertise: Option<String>,
    /// The cluster's name: `laptop` for a laptop cluster, `servers` for one
    /// built over SSH.
    #[arg(long, requires = "managed")]
    name: Option<String>,
    #[arg(long, requires = "quickstart", conflicts_with = "ssh")]
    nodes: Option<usize>,
    #[arg(long, requires = "managed")]
    api_port: Option<u16>,
    #[arg(long, requires = "managed")]
    ingress_port: Option<u16>,
    /// Host port forwarded to the managed Pickle registry (default: 15050).
    #[arg(long, requires = "quickstart")]
    registry_port: Option<u16>,
    /// Use explicitly supplied Linux binaries for development before a release exists.
    ///
    /// Development only: such a run never qualifies a release. With
    /// --quickstart, also set RELIABURGER_DEV_GUEST_IMAGE=<absolute path> and
    /// RELIABURGER_DEV_GUEST_IMAGE_SHA256=<hex> to boot a locally built guest
    /// image, checked against that digest, instead of the stock Ubuntu image.
    /// A quickstart refuses those variables without this flag.
    #[arg(long, requires = "managed")]
    development_binaries: Option<PathBuf>,
    /// HTTPS directory containing unchanged signed release candidate assets.
    #[arg(long, requires = "managed", conflicts_with = "development_binaries")]
    release_mirror: Option<String>,
    /// Also print every setup step's timing (always saved as timings.json).
    #[arg(long, requires = "quickstart")]
    timings: bool,
    /// What each node is sized for: `standard` (2 GiB), or `lite` for 1 GiB
    /// VMs or machines, with coarser metrics.
    #[arg(long, requires = "managed", value_enum, default_value_t = SetupProfile::Standard)]
    profile: SetupProfile,
    /// Remove the cluster from the --ssh machines instead, and this
    /// machine's state for it. Asks first, unless --yes.
    #[arg(
        long,
        requires = "ssh",
        conflicts_with_all = ["quickstart", "advertise", "api_port", "ingress_port", "development_binaries", "release_mirror"]
    )]
    remove: bool,
    /// Trust a --ssh machine's SSH host key the first time this computer
    /// meets it, and record it in your known_hosts (OpenSSH's
    /// StrictHostKeyChecking=accept-new). Only a machine with no recorded
    /// key: a key that changed since it was recorded is still refused, and so
    /// is a known machine's key of another type. The report lists each
    /// fingerprint: compare them with the machines' consoles.
    #[arg(long, requires = "ssh", conflicts_with = "quickstart")]
    accept_new_host_keys: bool,

    /// Accept the default answer to every question (non-interactive).
    #[arg(long)]
    yes: bool,
    /// Directory to write reliaburger.toml into.
    #[arg(long, default_value = ".")]
    dir: PathBuf,
    /// Release metadata URL.
    #[arg(long, default_value = reliaburger::relish::upgrade::DEFAULT_RELEASE_URL)]
    release_url: String,
    /// Directory to install the bun binary into
    /// (default: ~/.reliaburger/bin).
    #[arg(long)]
    binary_dir: Option<PathBuf>,
}

// `relish logs`, boxed to keep the generated `Command` parser
// small (see `AuditOptions`).
#[derive(clap::Args)]
struct LogsOptions {
    /// App or job name.
    name: String,
    /// Show only the last N lines.
    #[arg(long)]
    tail: Option<usize>,
    /// Follow log output (stream new lines as they appear).
    #[arg(long, short = 'f')]
    follow: bool,
    /// Keep lines matching this regular expression (`error|warn`).
    #[arg(long)]
    grep: Option<String>,
    /// Show logs since this time (e.g. "1h", "30m", epoch seconds).
    #[arg(long)]
    since: Option<String>,
    /// Show logs up to this time (e.g. "10m", epoch seconds); not with
    /// --follow.
    #[arg(long)]
    until: Option<String>,
    /// Show only this instance's lines (e.g. default__web-2).
    #[arg(long)]
    instance: Option<String>,
    /// Show only one stream: stdout or stderr; not with --follow.
    #[arg(long)]
    stream: Option<String>,
    /// Filter structured JSON logs by field (key=value).
    #[arg(long)]
    json_field: Option<String>,
    /// Namespace the app lives in (as derived by `compile` from its
    /// directory). Defaults to "default".
    #[arg(long, default_value = "default")]
    namespace: String,
}

// `relish test`, boxed to keep the generated `Command` parser
// small (see `AuditOptions`).
#[derive(clap::Args)]
struct TestOptions {
    /// Comma-separated groups or exact case names (scenario names with --chaos). Omit for all.
    #[arg(long)]
    filter: Option<String>,
    /// Maximum concurrently running tests.
    #[arg(long, default_value_t = 4)]
    parallel: usize,
    /// Per-test timeout, e.g. "120s", "5m".
    #[arg(long, default_value = "120s")]
    timeout: String,
    /// Run the chaos suite instead of the integration suite.
    #[arg(long)]
    chaos: bool,
    /// Confirm real fault injection without granting server authority.
    #[arg(long, requires = "chaos")]
    yes: bool,
    /// Acceptance profile: development, full-runc, full-apple, process-grill, or move (conformance).
    #[arg(long, default_value = "development")]
    profile: String,
    /// Readable rbtest-* prefix; each case receives a unique suffix.
    #[arg(long)]
    namespace: Option<String>,
}

/// `relish gym`.
#[derive(clap::Subcommand)]
enum GymAction {
    /// Deploy the gym's apps into a staging namespace, break them, run your agent, score it and clean up.
    Run(Box<GymRunOptions>),
    /// List the scenarios: what each deploys, breaks and scores.
    List,
    /// The recording `relish` a solver runs (used by `relish gym run`).
    #[command(hide = true)]
    Record {
        /// The call log to append to.
        #[arg(long)]
        log: PathBuf,
        /// The `relish` arguments to run.
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// The built-in baseline solver (run by `relish gym run --solver baseline`).
    #[command(hide = true)]
    Baseline,
}

/// `relish gym run`, boxed to keep the generated `Command` parser small.
#[derive(clap::Args)]
struct GymRunOptions {
    /// The staging namespace to work in. Required; never `default`.
    #[arg(long)]
    namespace: String,
    /// `baseline` (a scripted playbook built in), or `command:PROGRAM ARGS` for your agent.
    #[arg(long, default_value = "baseline")]
    solver: String,
    /// A scenario to run; repeat for more. Omit for all of them.
    #[arg(long = "scenario")]
    scenarios: Vec<String>,
    /// Runs per scenario.
    #[arg(long, default_value_t = 1)]
    runs: u32,
    /// The solver's budget per run, e.g. "10m".
    #[arg(long, default_value = reliaburger::relish::gym::DEFAULT_TIMEOUT)]
    timeout: String,
    /// A new directory for report.md, report.json and each run's evidence.
    #[arg(long)]
    out: Option<PathBuf>,
    /// The image the gym's apps run on a container runtime (default a pinned BusyBox).
    #[arg(long)]
    image: Option<String>,
    /// Agree to deploy and break the gym's apps in an empty or gym-only namespace.
    #[arg(long)]
    yes: bool,
    /// Agree to run in a namespace holding other workloads: the namespace name again.
    #[arg(long, value_name = "NAMESPACE")]
    confirm_namespace: Option<String>,
}

// `relish path`, boxed to keep the generated `Command` parser
// small (see `AuditOptions`).
#[derive(clap::Args)]
struct PathOptions {
    /// Source application name.
    source: String,
    /// Source namespace.
    #[arg(long, default_value = "default")]
    namespace: String,
    /// Destination application, hostname or IP address.
    #[arg(long)]
    to: String,
    /// Namespace of an internal destination.
    #[arg(long, default_value = "default")]
    to_namespace: String,
    /// Destination port. Internal services derive it when omitted.
    #[arg(long)]
    port: Option<u16>,
    /// Repeat the TCP connect this many times (1-10) and report how many
    /// succeeded and how long they took.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=10))]
    count: u32,
}

// `relish join`, boxed to keep the generated `Command` parser
// small (see `AuditOptions`).
#[derive(clap::Args)]
struct JoinOptions {
    /// Join token issued by `relish init` or `relish join-token create`.
    #[arg(
        long,
        required_unless_present = "token_file",
        conflicts_with = "token_file"
    )]
    token: Option<String>,
    /// Read the join token from a private file instead of command-line arguments.
    #[arg(long, conflicts_with = "token")]
    token_file: Option<PathBuf>,
    /// API address of an existing cluster member, e.g.
    /// `https://10.0.1.5:9117` (bare host:port assumes https).
    addr: String,
    /// This node's identifier (the certificate's common name).
    #[arg(long)]
    node_id: String,
    /// Directory to write the received identity into. Defaults to
    /// `identity` in the current directory (matching `relish init`).
    #[arg(long)]
    identity_dir: Option<std::path::PathBuf>,
    /// Pin the cluster's root CA fingerprint (`sha256:...`, printed by
    /// `relish init`). A member offering a different root CA is refused
    /// before the token is sent. Required unless
    /// `--insecure-trust-first-ca` is given.
    #[arg(long, required_unless_present = "insecure_trust_first_ca")]
    ca_fingerprint: Option<String>,
    /// Trust whatever root CA the member offers, unverified, and send it the
    /// join token. Someone on the path can then capture the token. Prefer
    /// `--ca-fingerprint`.
    #[arg(long, conflicts_with = "ca_fingerprint")]
    insecure_trust_first_ca: bool,
}

// `relish metrics`, boxed to keep the generated `Command` parser
// small (see `AuditOptions`).
#[derive(clap::Args)]
struct MetricsOptions {
    /// App name.
    app: String,
    /// Namespace the app lives in.
    #[arg(long, default_value = "default")]
    namespace: String,
    /// One metric to show per instance (a histogram by its base name).
    #[arg(long)]
    name: Option<String>,
    /// How far back to look (e.g. "90s", "15m", "1h").
    #[arg(long, default_value = "15m")]
    since: String,
    /// A histogram percentile to show, from 0 to 1 (0.99 is p99).
    /// Repeat for several; the default is p50, p95 and p99.
    #[arg(long = "quantile", value_name = "Q", value_parser = reliaburger::relish::metrics_cmd::parse_quantile)]
    quantile: Vec<f64>,
    /// Latency against load: the window's whole minutes grouped by request
    /// rate, with p50 and p99 for each rate band, from the app's latency
    /// histogram (or the one `--name` names).
    #[arg(long)]
    by_load: bool,
}

// `relish init`, boxed to keep the generated `Command` parser
// small (see `AuditOptions`).
#[derive(clap::Args)]
struct InitOptions {
    /// Directory to create config files in.
    #[arg(default_value = ".")]
    dir: PathBuf,
    /// Cluster name.
    #[arg(long, default_value = "default")]
    cluster_name: String,
    /// Node ID for this node.
    #[arg(long, default_value = "node-01")]
    node_id: String,
    /// Generate a development-only config whose internal cluster
    /// transports are plaintext. Never use this on a shared network.
    #[arg(long)]
    development_plaintext: bool,
    /// Where to write the root CA backup, the only copy of the root key.
    /// Put it off this node, such as on a USB stick. At a terminal you're
    /// asked if it's missing; without one it's required.
    #[arg(long)]
    root_backup: Option<PathBuf>,
    /// Seal the backup to this age public key (`age1...`) instead of a
    /// passphrase.
    #[arg(long, conflicts_with = "passphrase_file")]
    recipient: Option<String>,
    /// Read the backup's passphrase from the first line of this file instead
    /// of asking.
    #[arg(long)]
    passphrase_file: Option<PathBuf>,
}

// `relish wtf`, boxed to keep the generated `Command` parser
// small (see `AuditOptions`).
#[derive(clap::Args)]
struct WtfOptions {
    /// Scope application checks and log correlation to one app.
    #[arg(long)]
    app: Option<String>,
    /// Re-run diagnosis every `--interval` seconds until Ctrl-C.
    #[arg(long)]
    watch: bool,
    /// Seconds between `--watch` collections.
    #[arg(long, default_value_t = 30, requires = "watch", value_parser = clap::value_parser!(u64).range(1..))]
    interval: u64,
    /// Print only the counts and what isn't OK, each with its next step.
    #[arg(long, conflicts_with = "explain")]
    short: bool,
    /// Explain every check: what it found, what exactly it tests, and
    /// where the manual covers it.
    #[arg(long)]
    explain: bool,
}

// `FaultAction::NodePressure`, boxed to keep the generated `Command` parser
// small (see `AuditOptions`).
#[derive(clap::Args)]
struct FaultNodePressureArgs {
    /// Target node name.
    target: String,
    /// Total-node CPU percentage to consume (e.g. "80%").
    #[arg(long, default_value = "0%")]
    cpu: String,
    /// Total-node memory-usage target (e.g. "90%").
    #[arg(long, default_value = "0%")]
    memory: String,
    /// Pressure duration (default: 10m).
    #[arg(long)]
    duration: Option<String>,
    /// Allow targeting the cluster leader.
    #[arg(long)]
    include_leader: bool,
    /// Why you're injecting the fault, shown by `relish fault list` and kept
    /// in the audit record (at most 256 characters).
    #[arg(long, value_parser = reliaburger::relish::fault::parse_reason)]
    reason: Option<String>,
    /// Override the node-percentage safety rail.
    #[arg(long)]
    override_safety: bool,
    /// Confirm that capacity saturation is intentional.
    #[arg(long)]
    acknowledge: bool,
}

// `FaultAction::NodeKill`, boxed to keep the generated `Command` parser
// small (see `AuditOptions`).
#[derive(clap::Args)]
struct FaultNodeKillArgs {
    /// Target node name.
    target: String,
    /// Kill duration (default: 10m).
    #[arg(long)]
    duration: Option<String>,
    /// Also stop all containers on the node.
    #[arg(long)]
    containers: bool,
    /// Allow targeting the cluster leader.
    #[arg(long)]
    include_leader: bool,
    /// Why you're injecting the fault, shown by `relish fault list` and kept
    /// in the audit record (at most 256 characters).
    #[arg(long, value_parser = reliaburger::relish::fault::parse_reason)]
    reason: Option<String>,
    /// Override the node-percentage safety rail.
    #[arg(long)]
    override_safety: bool,
    /// Confirm that this destructive node operation is intentional.
    #[arg(long)]
    acknowledge: bool,
}

// `FaultAction::NodeDrain`, boxed to keep the generated `Command` parser
// small (see `AuditOptions`).
#[derive(clap::Args)]
struct FaultNodeDrainArgs {
    /// Target node name.
    target: String,
    /// Drain duration (default: 10m).
    #[arg(long)]
    duration: Option<String>,
    /// Allow targeting the cluster leader.
    #[arg(long)]
    include_leader: bool,
    /// Why you're injecting the fault, shown by `relish fault list` and kept
    /// in the audit record (at most 256 characters).
    #[arg(long, value_parser = reliaburger::relish::fault::parse_reason)]
    reason: Option<String>,
    /// Override the node-percentage safety rail.
    #[arg(long)]
    override_safety: bool,
    /// Confirm that this destructive node operation is intentional.
    #[arg(long)]
    acknowledge: bool,
}

// `FaultAction::Delay`, boxed to keep the generated `Command` parser
// small (see `AuditOptions`).
#[derive(clap::Args)]
struct FaultDelayArgs {
    /// Target service name.
    target: String,
    /// Delay duration (e.g. "200ms", "1s").
    delay: String,
    /// Jitter (e.g. "50ms").
    #[arg(long)]
    jitter: Option<String>,
    /// Only delay traffic from this app (in the target's namespace).
    #[arg(long)]
    from: Option<String>,
    /// Fault duration (default: 10m).
    #[arg(long)]
    duration: Option<String>,
    #[command(flatten)]
    targeting: reliaburger::relish::fault::FaultTargeting,
}

// `FaultAction::DiskIo`, boxed to keep the generated `Command` parser
// small (see `AuditOptions`).
#[derive(clap::Args)]
struct FaultDiskIoArgs {
    /// Target service name.
    target: String,
    /// I/O bandwidth limit (e.g. "10mbps").
    limit: String,
    /// Only throttle writes.
    #[arg(long)]
    write_only: bool,
    /// Fault duration (default: 10m).
    #[arg(long)]
    duration: Option<String>,
    #[command(flatten)]
    targeting: reliaburger::relish::fault::FaultTargeting,
}

// `FaultAction::Cpu`, boxed to keep the generated `Command` parser
// small (see `AuditOptions`).
#[derive(clap::Args)]
struct FaultCpuArgs {
    /// Target service name.
    target: String,
    /// Share of the service's CPU to take away (e.g. "50%" leaves it half).
    percentage: String,
    /// Cores the percentage is counted from (default: as many as the
    /// service has).
    #[arg(long)]
    cores: Option<u32>,
    /// Fault duration (default: 10m).
    #[arg(long)]
    duration: Option<String>,
    #[command(flatten)]
    targeting: reliaburger::relish::fault::FaultTargeting,
}

// Filters for `relish events`, boxed for the same reason.
#[derive(clap::Args)]
struct EventsOptions {
    /// Only this app's events.
    #[arg(long)]
    app: Option<String>,
    /// Only events at least this severe: info, warning or critical.
    #[arg(long, value_parser = parse_severity)]
    severity: Option<reliaburger::bun::events::EventSeverity>,
    /// How many of the newest matching events to show (each node keeps its
    /// newest 1024).
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..=10000))]
    limit: u32,
}

// Filters for `relish audit`.
#[derive(clap::Args)]
struct AuditOptions {
    /// Records at or after this time: epoch seconds, or a duration
    /// before now (e.g. "30m", "2h", "7d").
    #[arg(long)]
    since: Option<String>,
    /// Records at or before this time, in the same forms as --since.
    #[arg(long)]
    until: Option<String>,
    /// One action (e.g. "app.deleted"), or a family ("fault.*").
    #[arg(long)]
    action: Option<String>,
    /// A token name or principal id.
    #[arg(long)]
    principal: Option<String>,
    /// Only actions on this app or job, including an apply that listed it
    /// with others.
    #[arg(long)]
    app: Option<String>,
    /// Only actions on this namespace.
    #[arg(long)]
    namespace: Option<String>,
    /// Only actions by this kind of principal: human, agent, workload,
    /// system, policy or unknown.
    #[arg(long)]
    principal_kind: Option<reliaburger::sesame::types::PrincipalKind>,
    /// Only records about this proposal: its own, and the app records its
    /// apply or undo wrote.
    #[arg(long)]
    proposal: Option<u64>,
    /// How many of the newest records to show (default 100, at most 10000).
    #[arg(long)]
    limit: Option<usize>,
    /// Read every node's log, not just this node's, merged by time.
    #[arg(long)]
    cluster: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Launch the interactive terminal UI.
    Tui,
    /// Open a read-only web dashboard through the current authenticated context.
    Dashboard {
        /// Loopback port; zero chooses an available port.
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Print the browser link without launching a browser.
        #[arg(long)]
        no_open: bool,
    },
    /// Apply a Reliaburger TOML or Kubernetes YAML manifest.
    ///
    /// Kubernetes YAML (a document with `apiVersion` and `kind`) is imported
    /// in memory; its migration report goes to stderr.
    #[command(group(clap::ArgGroup::new("manifest").required(true)))]
    Apply {
        /// Manifest path, https:// URL, or `-` for standard input.
        #[arg(group = "manifest", value_name = "PATH_OR_URL")]
        path: Option<String>,
        /// Manifest path, https:// URL, or `-` for standard input (the
        /// kubectl spelling).
        #[arg(
            short = 'f',
            long = "file",
            group = "manifest",
            value_name = "PATH_OR_URL"
        )]
        file: Option<String>,
        /// Show the plan without deploying (exits 0 even with no agent).
        #[arg(long)]
        dry_run: bool,
        /// Request another job run; unresolved outcomes require grant-specific replay.
        #[arg(long, conflicts_with = "dry_run")]
        rerun_jobs: bool,
        /// Break any agent lease on the app in your way (audited); without
        /// it, someone else's lease refuses the change, naming them.
        #[arg(long)]
        break_lease: bool,
        /// Build the file's `[build.*]` sections first, as `relish build`
        /// does, and apply only if every one of them built. The file must
        /// be a local one. With --dry-run, say what it would build.
        #[arg(long, conflicts_with = "rerun_jobs")]
        build: bool,
        /// Return once every app in the file runs its replicas, passes its
        /// health checks and has finished rolling out, printing progress.
        /// Exits 1 when one isn't ready in time, naming it and why; 3, 4 or
        /// 5 when the apply itself failed.
        #[arg(long, conflicts_with_all = ["dry_run", "rerun_jobs"])]
        wait: bool,
        /// How long --wait waits, as `90s`, `5m` or `1h` (default 5m).
        #[arg(long, requires = "wait", value_name = "DURATION", value_parser = parse_wait_timeout)]
        timeout: Option<std::time::Duration>,
    },
    /// Is the cluster all right? One screen: a verdict, then one line per part
    /// of the cluster with the command that lists the detail.
    Status {
        /// Skip `relish wtf`'s checks, which otherwise run with a 2 s budget.
        #[arg(long)]
        quick: bool,
        /// Exit 1 when the cluster is DEGRADED and 2 when it's DOWN, for
        /// scripts and monitoring. With no answer it exits 3 (couldn't reach
        /// or authenticate), 4 (refused) or 5 (anything else), with or
        /// without it.
        #[arg(long)]
        check: bool,
        /// Count only this namespace's apps, as `relish apps --namespace`
        /// lists them.
        #[arg(short = 'n', long)]
        namespace: Option<String>,
    },
    /// List apps with their state, problems first; with NAME, that app's
    /// instances.
    Apps {
        /// List this app's instances instead.
        name: Option<String>,
        /// Only apps in this namespace.
        #[arg(short = 'n', long)]
        namespace: Option<String>,
        /// Only apps that aren't running and ready.
        #[arg(long)]
        unhealthy: bool,
        /// Only apps with an instance on this node.
        #[arg(long)]
        node: Option<String>,
        /// List every instance of every app, one row each.
        #[arg(long, conflicts_with = "name")]
        instances: bool,
        /// Show NAME's spec as the cluster runs it, instead of its
        /// instances: plain configuration values are shown; secret values
        /// (by name or shape) read `[redacted]`. A read-only token may.
        #[arg(long, requires = "name", conflicts_with_all = ["unhealthy", "node"])]
        spec: bool,
    },
    /// Stream logs from an app or job.
    Logs(Box<LogsOptions>),
    /// Copy a node's Parquet log files here, or have it ship them to object storage.
    #[command(name = "logs-export")]
    LogsExport {
        /// Export this local Parquet directory without contacting an agent.
        #[arg(long)]
        source: Option<PathBuf>,
        /// A directory on the machine running relish, or an s3:// or gs:// URL
        /// the node writes to with its own credentials. Files land under
        /// <DEST>/<node>/.
        #[arg(long)]
        dest: PathBuf,
        /// Node name for a local store's files. A running agent uses its own.
        #[arg(long, default_value = "local")]
        node_id: String,
    },
    /// Search exported Parquet log archives with SQL.
    #[command(name = "logs-search")]
    LogsSearch {
        /// An exported Parquet directory, or an s3:// or gs:// URL read with
        /// this environment's credentials (AWS_* or GOOGLE_*).
        source: String,
        /// SQL query against the `logs` table.
        sql: String,
    },
    /// Show every workload on every node, with its latest CPU, memory, CPU throttling and request rate beside p50 and p99.
    Top,
    /// Show an app's own Prometheus metrics, scraped by the nodes running it.
    ///
    /// Without --name, lists every metric with one number: a gauge's value,
    /// a counter's rate, a histogram's mean. With --name, one line per
    /// instance with a sparkline.
    Metrics(Box<MetricsOptions>),
    /// Run a command inside a running instance, streaming its output, and
    /// exit with its exit code. `-it` gives it your terminal:
    /// `relish exec -it web -- sh` is a shell.
    ///
    /// For example, `relish exec web -- ls -l /data` lists a directory in
    /// an instance of web. relish's own flags go before the app name;
    /// after it, `--` starts the command, and everything from there on is
    /// the command's. Leave `--` out and the command still starts at its
    /// first word, but relish reads a flag before that word as its own.
    ///
    /// Without --instance, relish picks a running instance on the node
    /// you're connected to, or else on the lowest-named node that runs
    /// one, so the app can be on any node. It takes a Deployer token, with
    /// `exec` permission on the app if the token has a permission block.
    ///
    /// relish exits with the command's own exit code, 130 when Ctrl-C ends
    /// a session without -t, and 1 when it can't run the command at all,
    /// with an `error:` line. A command that isn't there also exits 1.
    ///
    /// With `-o json` the command runs once, without stdin or a terminal,
    /// for at most five minutes, and its output (up to 1 MiB) comes back
    /// when it exits, in the agent envelope: `ok` is true when it ran,
    /// whatever its exit code, and false, with `error.code` and an exit of
    /// 2 to 5, when relish couldn't run it. `-i` and `-t` don't go with
    /// `-o json`. `relish manual deploy-an-app` has the rest.
    ///
    /// To read an app's configuration without exec, use
    /// `relish apps NAME --spec` or `relish agent spec NAME`.
    Exec {
        /// Send your stdin to the command.
        #[arg(short = 'i', long)]
        interactive: bool,
        /// Give the command a terminal; your own goes into raw mode, so
        /// Ctrl-C and Ctrl-D reach the command. Needs stdin to be a terminal.
        #[arg(short = 't', long)]
        tty: bool,
        /// Run in this instance instead of any running one: its full id
        /// (`default__web-1`, as `relish apps APP` lists them), `web-1`, or
        /// just `1`.
        #[arg(long)]
        instance: Option<String>,
        /// App name.
        app: String,
        /// Namespace the app lives in (as derived by `compile` from its
        /// directory). Defaults to "default".
        #[arg(long, default_value = "default")]
        namespace: String,
        /// The command to run and its arguments, after `--`.
        #[arg(trailing_var_arg = true, required = true)]
        command: Vec<String>,
    },
    /// Forward a local port to a port of one running instance, tunnelled
    /// over the API connection. TCP only; it runs until Ctrl-C, or until
    /// the instance stops or is replaced.
    ///
    /// For example, `relish port-forward shop/api 8080:80` makes
    /// localhost:8080 reach port 80 of an api instance in namespace shop.
    /// It takes a Deployer token with `exec` permission on the app. A host
    /// app (`exec` or `script`) forwards only its own `port`, so an app
    /// that declares none can't be forwarded. `relish manual networking`
    /// has the rest.
    #[command(name = "port-forward")]
    PortForward {
        /// `<namespace>/<app>[:instance]`. The instance is its id, its id
        /// without the namespace (`web-1`) or its ordinal (`1`); without one,
        /// the lowest-named running instance. Without a namespace, relish
        /// looks in --namespace, which is `default` unless you set it.
        target: String,
        /// `<local>:<remote>`, `<port>` for the same port on both ends, or
        /// `:<remote>` for any free local port.
        ports: String,
        /// Namespace for a target that doesn't name one.
        #[arg(long, default_value = "default")]
        namespace: String,
        /// Local address to listen on.
        #[arg(long, default_value = "127.0.0.1")]
        address: std::net::IpAddr,
    },
    /// Show every instance of an app across the cluster, with its node.
    Inspect {
        /// Resource name.
        name: String,
    },
    /// Scale an app to zero, keeping its configuration; `relish apply` starts it again.
    Stop {
        /// App name.
        app: String,
        /// Namespace the app lives in (as derived by `compile` from its
        /// directory). Defaults to "default".
        #[arg(long, default_value = "default")]
        namespace: String,
        /// Break any agent lease on the app in your way (audited); without
        /// it, someone else's lease refuses the change, naming them.
        #[arg(long)]
        break_lease: bool,
    },
    /// Set an app's replica count. It lasts until the app's file is applied
    /// again, which puts back the file's count.
    Scale {
        /// App name.
        app: String,
        /// The new count, at least 1 (`relish stop` scales to zero).
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        replicas: u32,
        /// Namespace the app lives in. Defaults to "default".
        #[arg(long, default_value = "default")]
        namespace: String,
        /// Scale only if the app has this many replicas now, so you don't
        /// overwrite someone else's scale.
        #[arg(long)]
        current_replicas: Option<u32>,
        /// Scale an app GitOps manages. The next sync puts back the
        /// repository's count.
        #[arg(long)]
        force: bool,
        /// Break any agent lease on the app in your way (audited); without
        /// it, someone else's lease refuses the change, naming them.
        #[arg(long)]
        break_lease: bool,
    },
    /// Change one of an app's settings without a manifest, as a deploy.
    Set {
        #[command(subcommand)]
        action: SetAction,
    },
    /// Remove an app from the cluster; each node then stops its instances.
    Delete {
        /// App name.
        app: String,
        /// Namespace the app lives in. Defaults to "default".
        #[arg(long, default_value = "default")]
        namespace: String,
        /// Delete an app GitOps manages. The next sync recreates it while
        /// the repository declares it.
        #[arg(long)]
        force: bool,
        /// Break any agent lease on the app in your way (audited); without
        /// it, someone else's lease refuses the change, naming them.
        #[arg(long)]
        break_lease: bool,
    },
    /// Take an app back from the controller that owns it, so `relish apply` and GitOps manage it again (owner or admin).
    Release {
        /// App name.
        app: String,
        /// Namespace the app lives in. Defaults to "default".
        #[arg(long, default_value = "default")]
        namespace: String,
        /// Break any agent lease on the app in your way (audited); without
        /// it, someone else's lease refuses the change, naming them.
        #[arg(long)]
        break_lease: bool,
    },
    /// Initialise a new cluster (generates CAs, age keypair, node identity).
    Init(Box<InitOptions>),
    /// List cluster nodes: gossip state, version, usage and what's allocated.
    Nodes {
        /// Only nodes that aren't alive, are cordoned or are under disk
        /// pressure.
        #[arg(long)]
        unhealthy: bool,
    },
    /// Keep new work off a node; what it already runs stays.
    Cordon {
        /// The node, as `relish nodes` names it.
        node: String,
    },
    /// Empty a node for maintenance: cordon it, move what can restart
    /// elsewhere, and name what can't.
    ///
    /// Each replica's replacement starts on another node before the old
    /// one stops, so no app drops below its replica count less its
    /// `max_unavailable`. An app whose data is on the node (a managed
    /// volume or a host path) blocks the drain by name; `--force` stops it
    /// and leaves its data where it is. A replica no other node can take
    /// is listed as waiting, with the scheduler's reason; `--force`, run
    /// once it waits, stops it too, and its app runs short until `relish
    /// uncordon`. Waits until the node is drained, the timeout passes or
    /// only blocked work is left; only a drained node exits 0. The node stays cordoned until `relish uncordon`. With
    /// `--move-volumes`, apps with a managed volume move cold instead of
    /// blocking it.
    #[command(args_conflicts_with_subcommands = true, arg_required_else_help = true)]
    Drain {
        #[command(subcommand)]
        action: Option<DrainAction>,
        /// The node to drain.
        node: Option<String>,
        /// How long the drain may take before it counts as timed out (30m,
        /// 1h, 90s). A timed-out drain leaves the node cordoned and stops
        /// nothing.
        #[arg(long, default_value = "30m")]
        timeout: String,
        /// Stop the workloads that can't move, leaving their data on the
        /// node, and the replicas listed as waiting because no other node
        /// can take them, whose apps then run short. They stay stopped
        /// until `relish uncordon`.
        #[arg(long)]
        force: bool,
        /// Start the drain and return without following it.
        #[arg(long)]
        no_wait: bool,
        // Cold volume moves are #657.
        /// Move apps with a managed volume cold: each stops, its volume
        /// travels to another node, and it starts there. Without it
        /// they block the drain. A host path still blocks it.
        #[arg(long)]
        move_volumes: bool,
    },
    /// Put a node back into service: end its drain and clear your cordon.
    Uncordon {
        /// The node.
        node: String,
    },
    /// Permanently retire a stopped or fenced node; return requires fresh enrolment.
    DecommissionNode {
        /// Old cluster identity to retire permanently.
        node_id: String,
        /// Confirm the node's workloads have been stopped or fenced externally.
        #[arg(long, required = true)]
        workloads_stopped: bool,
        /// Why the node was stopped or fenced.
        #[arg(long)]
        reason: String,
    },
    /// Show the council (Raft) on every node, or recover from full loss.
    Council {
        #[command(subcommand)]
        action: Option<CouncilCommand>,
    },
    /// Join an existing cluster.
    Join(Box<JoinOptions>),
    /// Resolve a service name to its VIP and backends.
    Resolve {
        /// Service name (e.g. "redis").
        name: String,
        /// The service's namespace. Needed when the name exists in more
        /// than one.
        #[arg(long)]
        namespace: Option<String>,
    },
    /// Show the ingress routing table as the answering node serves it,
    /// with each route's request body limit there.
    Routes,
    /// Inject faults for chaos testing (Smoker).
    Fault {
        #[command(subcommand)]
        action: FaultAction,
    },
    /// Show who did what: the durable audit log of applies, deletes, execs,
    /// upgrades, faults, tokens and the other changes to the cluster.
    Audit(Box<AuditOptions>),
    /// Show the cluster's recent events: deploys, restarts, health, faults,
    /// tokens, secrets and audited operations, newest last.
    Events(Box<EventsOptions>),
    /// What changed in a window, newest first: events (with the decisions
    /// they record), the audit log, OS rollouts' steps and an app's deploys.
    Timeline(Box<reliaburger::relish::agent::timeline::TimelineArgs>),
    /// List the managed volumes on every node and whether an app still
    /// claims each, or remove one that no app does.
    Volumes {
        #[command(subcommand)]
        action: Option<VolumesAction>,
        /// Only this namespace.
        #[arg(short = 'n', long)]
        namespace: Option<String>,
        /// Only volumes no app claims.
        #[arg(long)]
        orphaned: bool,
    },
    /// Manage volume snapshots (Btrfs-backed volumes only).
    Snapshot {
        #[command(subcommand)]
        action: SnapshotAction,
    },
    /// Trigger a rolling deploy for an app.
    Deploy {
        /// Path to a TOML config file.
        path: PathBuf,
        /// Show the plan without deploying (exits 0 even with no agent).
        #[arg(long)]
        dry_run: bool,
        /// Break any agent lease on the app in your way (audited); without
        /// it, someone else's lease refuses the change, naming them.
        #[arg(long)]
        break_lease: bool,
    },
    /// Cancel a node-local deploy and wait for its current work to finish.
    CancelDeploy {
        /// Operation ID from the apply stream or deploy-operation API.
        operation_id: String,
    },
    /// Show deploy history for an app, from every node.
    History {
        /// App name.
        app: String,
        /// Namespace the app lives in. Defaults to "default".
        #[arg(long, default_value = "default")]
        namespace: String,
    },
    /// Rollback an app to the previous version.
    Rollback {
        /// App name.
        app: String,
        /// Namespace the app lives in (as derived by `compile` from its
        /// directory). Defaults to "default".
        #[arg(long, default_value = "default")]
        namespace: String,
        /// Roll back an app GitOps manages. The next sync puts back what
        /// the repository declares.
        #[arg(long)]
        force: bool,
        /// Break any agent lease on the app in your way (audited); without
        /// it, someone else's lease refuses the change, naming them.
        #[arg(long)]
        break_lease: bool,
    },
    /// Validate a config file without deploying.
    Lint {
        /// Path to a TOML config file.
        path: PathBuf,
    },
    /// Compile configs into a single resolved output.
    ///
    /// Merges all .toml files, applies _defaults.toml fields to apps
    /// missing them, and derives namespaces from subdirectory names.
    /// Recurses into subdirectories.
    Compile {
        /// Path to a TOML file or directory of TOML files.
        path: PathBuf,
    },
    /// Show structural diff between two configs.
    Diff {
        /// First config path (old).
        path_a: PathBuf,
        /// Second config path (new). If omitted, diffs against empty.
        path_b: Option<PathBuf>,
    },
    /// Format a TOML config file with canonical ordering.
    Fmt {
        /// Path to a TOML config file.
        path: PathBuf,
        /// Check formatting without modifying the file.
        #[arg(long)]
        check: bool,
    },
    /// Convert Kubernetes YAML manifests or a Compose file to Reliaburger TOML.
    ///
    /// The TOML goes to stdout and the report (what converted, what it
    /// approximated, what it dropped) to stderr: `relish import -f
    /// compose.yaml > stack.toml`, read the report, then `relish apply
    /// stack.toml`. `relish apply` doesn't read a Compose file itself.
    ///
    /// To move a Reliaburger cluster's configuration to another cluster, see
    /// `relish cluster export` instead.
    #[cfg(feature = "kubernetes")]
    Import {
        /// Kubernetes YAML files, or one Compose file, to import.
        #[arg(short = 'f', long = "file", required = true)]
        files: Vec<PathBuf>,
        /// Exit non-zero if anything is approximated or dropped.
        #[arg(long)]
        strict: bool,
    },
    /// Export Reliaburger TOML to Kubernetes YAML manifests.
    #[cfg(feature = "kubernetes")]
    Export {
        /// Path to a Reliaburger TOML config file.
        #[arg(short = 'f', long = "file")]
        file: PathBuf,
        /// Exit non-zero if anything is unsupported or not exported.
        #[arg(long)]
        strict: bool,
    },
    /// List images in the Pickle registry, or delete a tag.
    // `relish image` is the appliance OS command, so the registry's
    // `image delete` spelling lives there as a subcommand, not an alias.
    Images {
        #[command(subcommand)]
        action: Option<ImagesAction>,
    },
    /// Build an OCI image and push to Pickle.
    Build {
        /// Path to a TOML config file with [build.*] sections.
        path: PathBuf,
        /// Upload the context to the Pickle registry on this port of this
        /// host. Default: the managed context's registry forward (15050 on
        /// a quickstart), else 5050.
        #[arg(long)]
        registry_port: Option<u16>,
        /// Give up waiting after this many seconds (the server-side
        /// build timeout is 900s; the margin covers queueing).
        #[arg(long, default_value_t = 960)]
        timeout: u64,
    },
    /// List bounded job run summaries and rates, or durable definitions with their last outcomes.
    Jobs {
        #[arg(long)]
        definitions: bool,
    },
    /// Submit a batch of jobs, or manage a task array.
    #[command(args_conflicts_with_subcommands = true, arg_required_else_help = true)]
    Batch {
        #[command(subcommand)]
        action: Option<BatchAction>,
        /// Path to a TOML config file with [job.*] sections.
        path: Option<PathBuf>,
        /// Reuse the key printed by an earlier submission that timed out, so
        /// the retry returns its runs instead of admitting the jobs again.
        #[arg(long, value_name = "KEY")]
        idempotency_key: Option<String>,
    },
    /// Run a resource-aware task array from an image or allowlisted host binary.
    ///
    /// Every task runs the same command with `{index}` in its arguments
    /// replaced by its own index, from 0 to COUNT-1, and gets
    /// RELIABURGER_TASK_INDEX, RELIABURGER_TASK_COUNT,
    /// RELIABURGER_TASK_ATTEMPT and RELIABURGER_BATCH_ID in its
    /// environment. With --image, the tasks run in containers; with
    /// --runtime process --exec, the binary must be in the nodes'
    /// [process_workloads] allowed_binaries.
    ///
    /// Tasks run at least once, not exactly once: a task that finished
    /// just before its node crashed can run again. Make tasks safe to
    /// repeat.
    ///
    /// Each submission prints an idempotency key before it is sent. If the
    /// submission times out, retry with --idempotency-key KEY: the cluster
    /// returns the run it already admitted rather than starting a second.
    Run(Box<RunOptions>),
    /// Show the progress of a submitted batch.
    #[command(name = "batch-status")]
    BatchStatus {
        /// Batch id from `relish batch`.
        id: u64,
        /// Poll until the batch reaches a terminal state.
        #[arg(long)]
        wait: bool,
        /// Give up waiting after this many seconds. This only bounds the
        /// wait: the run keeps going, under its own per-attempt timeout.
        #[arg(long, default_value_t = 3660)]
        timeout: u64,
    },
    /// Manage secrets (encrypt values for use in app configs).
    Secret {
        #[command(subcommand)]
        action: SecretAction,
    },
    /// Show or change the cluster's GitOps configuration.
    Gitops {
        #[command(subcommand)]
        action: GitopsAction,
    },
    /// Show the cluster's ACME directory, contact and account, and each
    /// `tls = "acme"` host's certificate dates and last failure (no keys),
    /// or change the settings: with --set, replace them from a TOML file's
    /// `[ingress]` section (admin only).
    Acme {
        /// A TOML file with an `[ingress]` section naming `acme_contact`,
        /// such as a node's `node.toml`. Its `acme_ca_root` is read here and
        /// sent as PEM.
        #[arg(long, value_name = "FILE")]
        set: Option<PathBuf>,
    },
    /// List, take, renew, release or break leases on apps and namespaces,
    /// which keep agents and people from changing the same thing at once.
    Lease {
        #[command(subcommand)]
        action: LeaseAction,
    },
    /// List, show, approve or reject the changes agents propose. Approving
    /// applies it; each shows its blast radius and undo command first.
    Proposal {
        #[command(subcommand)]
        action: ProposalAction,
    },
    /// Put an applied proposal back, if nothing has changed its apps since.
    Undo {
        /// The proposal's number.
        id: u64,
        /// Don't ask first (required with -o json).
        #[arg(long)]
        yes: bool,
    },
    /// List, audit or delete the cluster's policies, or test policies offline.
    Policy {
        #[command(subcommand)]
        action: PolicyAction,
    },
    /// Move one replica of an app, and its volumes, to another node (admin
    /// only): it stops on its node and starts fresh on the target, keeping
    /// its name, service and DNS. `move status` follows moves, `move cancel`
    /// stops one before it activates.
    #[command(args_conflicts_with_subcommands = true)]
    Move {
        #[command(subcommand)]
        action: Option<MoveAction>,
        /// The app, as NAMESPACE/APP (or APP in `default`).
        target: Option<String>,
        /// The node to move the replica to.
        #[arg(long)]
        to: Option<String>,
        /// Which replica, by ordinal; may be left out when the app has one.
        #[arg(long)]
        replica: Option<u32>,
    },
    /// The cluster's failover addresses: who holds each, and moving or
    /// removing one.
    Addresses {
        #[command(subcommand)]
        action: Option<AddressesAction>,
    },
    /// Back up the cluster's root CA, check the backup, and rotate intermediates.
    Ca {
        #[command(subcommand)]
        action: CaAction,
    },
    /// Rotate the key that signs workload identity tokens.
    Identity {
        #[command(subcommand)]
        action: IdentityAction,
    },
    /// Manage API tokens.
    Token {
        #[command(subcommand)]
        action: TokenAction,
    },
    /// Create a cluster of bare-metal appliances (`relish manual appliance`),
    /// or export a cluster's configuration and import it into another.
    Cluster {
        #[command(subcommand)]
        action: ClusterAction,
    },
    /// Appliance OS images: download, write to a disk, and seed machines.
    Image {
        #[command(subcommand)]
        action: ImageAction,
    },
    /// Unclaimed appliances on the LAN: list them, or claim them with seeds
    /// over the network.
    Machines {
        #[command(subcommand)]
        action: Option<MachinesAction>,
        /// How long to listen for machines' announcements, in seconds.
        #[arg(long, default_value_t = 3)]
        wait: u64,
    },
    /// Install appliances over the network: ProxyDHCP, TFTP and HTTP for
    /// the OS that `relish image download` saved.
    ///
    /// Needs root (UDP 67, 69 and 4011). It never hands out addresses, so
    /// your router keeps doing DHCP; it answers only the boot part, and only
    /// serves files whose signature and hashes it checked.
    Netboot {
        /// The directory `relish image download --dir` wrote.
        dir: PathBuf,
        /// The interface on your LAN (default: the one with the default route).
        #[arg(long, conflicts_with = "address")]
        interface: Option<String>,
        /// This machine's address on your LAN, instead of --interface.
        #[arg(long)]
        address: Option<std::net::Ipv4Addr>,
        /// The port for HTTP (the installer and the disk image).
        #[arg(long, default_value_t = reliaburger::relish::netboot::DEFAULT_HTTP_PORT)]
        http_port: u16,
        /// Answer only this machine (repeat for more).
        #[arg(long = "mac", value_name = "MAC", value_parser = parse_mac)]
        macs: Vec<reliaburger::relish::netboot::MacAddress>,
        /// Stop after this long (s, m, h or d).
        #[arg(long = "for", value_name = "DURATION", default_value = "1h", value_parser = parse_netboot_duration)]
        duration: std::time::Duration,
        /// Also trust this Ed25519 public key (PEM), such as a lab build's
        /// spike-signing-key.pub.pem.
        #[arg(long, value_name = "PEM")]
        key: Option<PathBuf>,
        /// Install again on machines that installed from here already,
        /// once each in this run. A machine an earlier --reinstall run
        /// installed in the last 24 hours gets exit instead, so starting
        /// the same command again doesn't wipe and reinstall it twice.
        #[arg(long)]
        reinstall: bool,
        /// With --reinstall, install again on the machines an earlier
        /// --reinstall run installed in the last 24 hours too.
        #[arg(long, requires = "reinstall")]
        reinstall_again: bool,
        /// Wipe this machine's disk without asking if it isn't blank
        /// (repeat for more), unless it holds a node's data. Other used
        /// disks, and a node's, are wiped only after a yes at this
        /// terminal; with no terminal, they're left alone.
        #[arg(long = "wipe", value_name = "MAC", value_parser = parse_mac)]
        wipe: Vec<reliaburger::relish::netboot::MacAddress>,
        /// Which iPXE build PXE firmware gets: snp drives the network card
        /// through the firmware's own driver; full brings iPXE's drivers,
        /// for firmware whose network stack misbehaves.
        #[arg(long, value_name = "BUILD", default_value = "snp", value_parser = parse_ipxe)]
        ipxe: reliaburger::relish::netboot::IpxeBuild,
        /// A DHCP server on this machine hands out the addresses (dnsmasq
        /// on a lab Mac, image/lab/mac/): answer PXE on UDP 4011 only and
        /// leave UDP 67 to it. It must send option 60 PXEClient.
        #[arg(long)]
        mode_dhcp_proxy: bool,
        /// Have each install send the machine's kernel and boot logs here
        /// over UDP 6666, from the installer on and on every boot after,
        /// and print them as `log <mac>:` lines: all of them, or with
        /// --stream-logs=units only the boot units' lines (installer, boot
        /// check, bun, seed, clock wait) and kernel panics. Every line goes
        /// to DIR/logs/<mac>.log either way. The lines cross the LAN in
        /// cleartext.
        #[arg(
            long,
            value_name = "WHICH",
            value_enum,
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "all"
        )]
        stream_logs: Option<reliaburger::relish::netboot::netlog::StreamLogs>,
        /// Trust only this key (ed25519:BASE64) instead of the release keys.
        /// Debug builds only, for tests.
        #[arg(long, hide = true)]
        trust_key: Option<String>,
    },
    /// The appliance OS across the cluster: what each node runs, and
    /// rolling a new version out node by node.
    Os {
        #[command(subcommand)]
        action: OsAction,
    },
    /// Manage short-lived node-enrolment tokens.
    JoinToken {
        #[command(subcommand)]
        action: JoinTokenAction,
    },
    /// Sign a Pickle-hosted image with your own key so `require_signatures`
    /// admits it.
    ///
    /// The image's tag is resolved to its manifest digest and the digest is
    /// signed on this machine; only the signature and public key go to the
    /// cluster. Nodes admit the image when their `[images.trust_policy] keys`
    /// lists the public key. Create a key with `relish sign keygen --out PATH`.
    #[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
    Sign {
        #[command(subcommand)]
        action: Option<SignAction>,
        /// Image in the Pickle registry: a tag ("myapp:v1"), a pinned
        /// reference ("myapp@sha256:…") or a manifest digest ("sha256:…").
        #[arg(required = true)]
        image: Option<String>,
        /// ECDSA P-256 private key (PKCS#8 PEM) to sign with.
        #[arg(long, required = true)]
        key: Option<PathBuf>,
    },
    /// Manage a local dev cluster (Lima VMs).
    Dev {
        #[command(subcommand)]
        action: DevAction,
    },
    /// Roll a new bun binary across the cluster, or back.
    Upgrade {
        #[command(subcommand)]
        action: UpgradeAction,
    },
    /// Check the cluster runs exactly the published release: each node's bun
    /// and this relish, by SHA-256 and release signature.
    Verify(Box<reliaburger::relish::agent::verify::VerifyArgs>),
    /// Read the built-in manual (searchable TUI; --web for the browser).
    Manual {
        /// Serve the manual as one HTML page and open the browser.
        #[arg(long)]
        web: bool,
        /// Port for --web (0 picks an ephemeral port).
        #[arg(long, default_value_t = 8642)]
        port: u16,
        /// Open this chapter, e.g. `tour` or `chaos`.
        #[arg(conflicts_with = "web")]
        chapter: Option<String>,
        #[command(subcommand)]
        action: Option<ManualAction>,
    },
    /// Browse and fuzzy-search the source this binary was built from.
    Source {
        /// Open with this search query pre-seeded (e.g. "ebpf").
        query: Option<String>,
    },
    /// Remove the CLI, its PATH link, the managed Lima tools and the image cache.
    Uninstall {
        /// Don't ask for confirmation (required without a terminal).
        #[arg(long)]
        yes: bool,
    },
    /// Manage a laptop cluster created by setup --quickstart.
    Local {
        #[arg(value_enum)]
        action: LocalAction,
        /// One node to start or stop: its name as `relish nodes` shows it,
        /// its number (1, 2, 3) or `node-N`. Omit to act on every node.
        node: Option<String>,
        #[arg(long, default_value = "laptop")]
        name: String,
        /// Confirm destroying the cluster, stopping node 1 (which carries the
        /// CLI endpoint and ingress) or stopping a node the quorum needs.
        #[arg(long)]
        yes: bool,
    },
    /// Guided setup: detect or install bun, then write a starter config.
    Setup(Box<SetupOptions>),
    /// Run the built-in integration test suite against the cluster.
    Test(Box<TestOptions>),
    /// Test your own agent on your own cluster: break a staging namespace in known ways, run the agent, score it.
    Gym {
        #[command(subcommand)]
        action: GymAction,
    },
    /// Run reproducible performance benchmarks against the real data plane.
    Bench(Box<BenchOptions>),
    /// Diagnose cluster health and correlate likely causes.
    Wtf(Box<WtfOptions>),
    /// Walk the network path from a workload to a destination, hop by hop.
    ///
    /// Checks DNS, the service VIP, the eBPF service map, the firewall, active
    /// faults and a real TCP connect from inside the source workload.
    Path(Box<PathOptions>),
    /// Commands for LLM agents: one JSON envelope, bounded, never interactive.
    Agent(Box<reliaburger::relish::agent::AgentOptions>),
    /// Serve the `relish agent` commands as read-only MCP tools over stdio.
    ///
    /// For an agent's MCP client to start, as in `claude mcp add reliaburger
    /// -- relish mcp`. No network listener, no write tools.
    Mcp(Box<reliaburger::relish::mcp::McpOptions>),
}

#[derive(Subcommand)]
enum ManualAction {
    /// Write the embedded example configs into a directory.
    Examples {
        /// Target directory (an examples/ tree is created inside).
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
}

#[derive(Subcommand)]
enum CouncilCommand {
    /// Show every node's view of the council (the default).
    ///
    /// One row per node: role, recovery epoch, term, log position,
    /// membership and reachability, asked through this node's relay. Above
    /// it: the newest epoch, the leader and quorum. Nodes that didn't answer
    /// are listed, and fenced nodes, split epochs or a second leader are
    /// called out.
    Status,
    /// Recover a cluster whose entire council was lost.
    ///
    /// Run this against a STOPPED surviving node. It restores the desired
    /// state from a sealed backup (or, on a former voter, from its own
    /// snapshot and committed Raft log), moves the dead cluster's Raft
    /// directory aside, and stamps a fresh recovery epoch. Starting the node
    /// afterwards re-bootstraps a single-voter council that the reconciler
    /// regrows. Writes made after the restored state are lost.
    Recover {
        /// The node's data directory (`[storage] data`), whose `raft/`
        /// subdirectory is recovered in place.
        #[arg(long)]
        data_dir: std::path::PathBuf,
        /// Restore from a sealed backup at this object-store URL
        /// (`file://`, `s3://`, `gs://`). Omit to restore from the node's own
        /// snapshot and committed Raft log under `data_dir`. Credentials and
        /// region come from the backend's standard environment variables
        /// (`AWS_*`, `GOOGLE_*`). Without `--backup`, the newest backup
        /// that unseals is restored; unusable ones are skipped and logged.
        #[arg(long)]
        from: Option<String>,
        /// Restore exactly this backup object (a name from `relish council
        /// backups`) instead of the newest usable one.
        #[arg(long, requires = "from")]
        backup: Option<String>,
        /// Path to the cluster master key file (32-byte hex), needed to
        /// unseal a backup or read an encrypted Raft log. Defaults to
        /// `/etc/reliaburger/master.key`.
        #[arg(long)]
        master_key: Option<std::path::PathBuf>,
        /// The API port the cluster's nodes listen on. Before recovering,
        /// relish asks every voter the restored state names, on this port,
        /// whether it still serves a council.
        #[arg(long, default_value_t = 9117)]
        api_port: u16,
        /// Skip the safety checks: the probe of the old voters, and the
        /// refusal to recover a data directory another recovery already
        /// fenced. Only pass this when you are certain every voter is gone;
        /// recovering a live cluster splits the brain.
        #[arg(long)]
        force: bool,
        /// A recovery identity from `relish council recovery-identity`, for
        /// a new machine with no node identity. Recovery checks this
        /// cluster's root signed it and that it hasn't expired (by this
        /// machine's clock), issues the machine a node certificate from the
        /// restored Node CA, revokes the recovery identity in the recovered
        /// council so it won't take it again, and records the use in this
        /// node's audit log. A council restored from an older backup could
        /// still take it until it expires.
        #[arg(long, requires = "master_key")]
        recovery_identity: Option<std::path::PathBuf>,
        /// Where to write the node identity `--recovery-identity` issues:
        /// the node's `[security] identity_dir`. Defaults to `identity/`
        /// under `--data-dir`. It must not hold an identity already.
        #[arg(long, requires = "recovery_identity")]
        identity_dir: Option<std::path::PathBuf>,
    },
    /// Sign a recovery identity offline, from the root CA backup.
    ///
    /// For a cluster that lost every machine: a new machine has no node
    /// identity, and no member is left to issue one. Run this on your own
    /// machine, where the root backup lives; it never contacts a cluster.
    /// It writes a short-lived certificate, signed by the root, that names
    /// one node and carries no private key, so nothing can use it for TLS.
    /// Copy it to the first new machine and pass it to `relish council
    /// recover --recovery-identity`, the only command that accepts it.
    ///
    /// It's the operator's signed consent to a recovery, not a lock:
    /// whoever holds a council backup and the master key can issue node
    /// certificates without it.
    RecoveryIdentity {
        /// The sealed root backup `relish init` or `relish ca backup` wrote.
        #[arg(long)]
        root_backup: PathBuf,
        /// The node the new machine becomes: an old node's name, or a new one.
        #[arg(long)]
        node_id: String,
        /// Where to write the recovery identity (owner-only; must not exist).
        #[arg(long)]
        out: PathBuf,
        /// How long it stays usable, by the recovering machine's clock: an
        /// integer followed by m, h or d (1m to 7d). An hour by default,
        /// because a council restored from a backup older than its use would
        /// still take it until then.
        #[arg(long, default_value = "1h", value_parser = parse_recovery_identity_ttl)]
        ttl: u64,
        /// Read the backup's passphrase from the first line of this file
        /// instead of asking.
        #[arg(long, conflicts_with = "identity")]
        passphrase_file: Option<PathBuf>,
        /// Your age identity file, for a backup sealed with `--recipient`.
        #[arg(long)]
        identity: Option<PathBuf>,
    },
    /// List the sealed council backups at an object-store URL.
    ///
    /// Newest first, in the order `council recover --from` tries them:
    /// by recovery epoch, then Raft term, then log index. The names are
    /// what `council recover --backup` takes. Needs no master key.
    Backups {
        /// The backup destination (`file://`, `s3://`, `gs://`).
        #[arg(long)]
        from: String,
    },
    /// Re-enrol a voter fenced out by `council recover`.
    ///
    /// Run this against the STOPPED fenced node. It removes the replaced
    /// council's Raft state from the data directory, so the next start joins
    /// the current council as a fresh member.
    ReEnrol {
        /// The node's data directory (`[storage] data`).
        #[arg(long)]
        data_dir: std::path::PathBuf,
        /// Re-enrol even though the node isn't fenced: for an old voter on a
        /// stale epoch that never heard of the recovery.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum UpgradeAction {
    /// Check for available updates.
    Check {
        /// Release metadata URL.
        #[arg(long, default_value = reliaburger::relish::upgrade::DEFAULT_RELEASE_URL)]
        url: String,
    },
    /// Start a rolling upgrade (network: pass a version; air-gapped:
    /// pass --binary).
    Start {
        /// Target version, e.g. v0.2.0 (downloads via the release metadata).
        version: Option<String>,
        /// Local binary to upgrade from instead (expects {path}.sig).
        #[arg(long)]
        binary: Option<std::path::PathBuf>,
        /// Signature envelope path: the countersigned `.sig` for --binary
        /// (default: {binary}.sig), or for the version form when the nodes
        /// share one platform.
        #[arg(long)]
        sig: Option<std::path::PathBuf>,
        /// Your external (operator) private key: countersign each downloaded
        /// release binary with it before pushing (version form).
        #[arg(long, conflicts_with = "sig")]
        external_key: Option<std::path::PathBuf>,
        /// Worker upgrade parallelism.
        #[arg(long, default_value = "1")]
        parallel: u32,
        /// Registry (host:port) relish pushes the binary to AND nodes fetch
        /// it from. By default relish pushes through this connection's
        /// registry (a quickstart host forward, or the API host) and tells
        /// nodes to fetch from the connected node's cluster address.
        #[arg(long)]
        registry: Option<String>,
        /// Release metadata URL.
        #[arg(long, default_value = reliaburger::relish::upgrade::DEFAULT_RELEASE_URL)]
        url: String,
        /// Per-node API address override, node_id=host:port (repeatable).
        #[arg(long = "node-address")]
        node_addresses: Vec<String>,
        /// Allow a target version older than what the nodes run. For
        /// returning to a version you rolled forward from, prefer
        /// `relish upgrade rollback`.
        #[arg(long)]
        allow_downgrade: bool,
    },
    /// Preview the rolling order and estimated duration.
    Plan {
        /// Target version (display only).
        version: String,
        /// Plan for a hypothetical cluster of this size instead of the
        /// live one.
        #[arg(long)]
        cluster_size: Option<usize>,
        /// Worker upgrade parallelism.
        #[arg(long, default_value = "1")]
        parallel: u32,
    },
    /// Show upgrade progress.
    Status,
    /// Roll back to a previous version (cluster: version required).
    Rollback {
        version: Option<String>,
        /// Per-node API address override, node_id=host:port (repeatable).
        #[arg(long = "node-address")]
        node_addresses: Vec<String>,
    },
    /// Resume a paused upgrade.
    Resume,
    /// End a paused upgrade in which no node has moved. When some nodes
    /// already swapped, use `rollback <version>` instead.
    Abort,
    /// Move an upgrade marker a node can't read to a new name beside it,
    /// so the node takes upgrades again. Nothing is deleted; the node
    /// refuses if it can read its marker. Admin only; audited.
    SetAside {
        /// The node whose marker to set aside.
        #[arg(long, value_name = "NODE")]
        node: String,
        /// Don't ask first.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum TokenAction {
    /// Create a new API token.
    Create {
        /// Token name (e.g. "ci-deploy").
        #[arg(long)]
        name: String,
        /// Role: admin, deployer, or read-only.
        #[arg(long, default_value = "read-only")]
        role: String,
        /// Restrict to specific apps (comma-separated).
        #[arg(long)]
        apps: Option<String>,
        /// Restrict to specific namespaces (comma-separated).
        #[arg(long)]
        namespaces: Option<String>,
        /// TTL in days (e.g. 30). Without it, deployer and read-only tokens
        /// get the cluster's default lifetime (90 days unless
        /// `[security.tokens] default_ttl` says otherwise); admin tokens
        /// don't expire.
        #[arg(long, conflicts_with = "no_expiry")]
        ttl_days: Option<u64>,
        /// Never expire, instead of the default lifetime.
        #[arg(long)]
        no_expiry: bool,
        /// Give the token the `[permission]` spec already keyed by its name.
        /// Without this, creating a token under such a name is refused.
        #[arg(long)]
        inherit_permissions: bool,
        /// An agent's token: it proposes changes and never makes them.
        /// Read-only unless --role deployer; never admin; 8h unless --ttl.
        #[arg(long, conflicts_with_all = ["ttl_days", "no_expiry"])]
        agent: bool,
        /// How long the agent token lives, e.g. 8h (at most 168h).
        #[arg(long, requires = "agent", value_parser = parse_agent_token_ttl)]
        ttl: Option<std::time::Duration>,
        /// Let the agent token inject and clear workload faults in its
        /// namespaces, under the agent rails (needs --agent, --role deployer
        /// and --namespaces).
        #[arg(long, requires_all = ["agent", "namespaces"])]
        faults: bool,
    },
    /// List all API tokens with their scope, expiry, last use and fault grant.
    List,
    /// Revoke an API token by name.
    Revoke {
        /// Token name to revoke.
        name: String,
    },
    /// Give a token a new secret under the same name. The old secret keeps
    /// working for the grace period, then stops.
    Rotate {
        /// Token name to rotate.
        name: String,
        /// Hours the old secret keeps working (default 24). 0 ends it at
        /// once, for a leaked secret.
        #[arg(long)]
        grace_hours: Option<u64>,
    },
}

#[derive(Subcommand)]
enum SignAction {
    /// Generate an image signing key and print the public key line for
    /// `[images.trust_policy] keys`.
    Keygen {
        /// Where to write the private key (PKCS#8 PEM, mode 0600). Refuses
        /// to overwrite an existing file.
        #[arg(long)]
        out: PathBuf,
    },
}

#[derive(Subcommand)]
enum ClusterAction {
    /// Create a cluster for appliance machines: its PKI and admin token on
    /// this machine, and a seed per machine for an RBSEED stick.
    Create {
        /// The only kind of cluster this creates (laptop clusters are
        /// `relish local`).
        #[arg(long, required = true)]
        bare_metal: bool,
        /// Directory for the cluster's secrets, seeds and fleet list.
        directory: PathBuf,
        /// The cluster's name; machines become <name>-1, <name>-2, ...
        #[arg(long)]
        name: String,
        /// Address or network relish runs from (repeatable).
        #[arg(long = "operator", required = true)]
        operators: Vec<String>,
        /// The LAN machines added later join from (for example 192.168.1.0/24).
        #[arg(long)]
        network: Option<String>,
        /// Admit workload and node faults, as the laptop quickstart does.
        #[arg(long)]
        faults: bool,
        /// Public key for root SSH on lab images (which have sshd).
        #[arg(long)]
        ssh_key: Option<PathBuf>,
        /// How long the seeds' join tokens stay valid (s, m, h or d; at most 7d).
        #[arg(long, default_value = "7d", value_parser = parse_seed_ttl)]
        ttl: u64,
        /// Operator countersignature key for cluster bun upgrades.
        #[arg(long)]
        external_signing_key: Option<String>,
        /// How many voters the council grows to: an odd number from 1 to 7.
        #[arg(long, value_name = "N", default_value = "5")]
        council_size: reliaburger::council::CouncilSize,
        /// Don't wait for confirmation that the master key is backed up
        /// (required without a terminal).
        #[arg(long)]
        yes: bool,
        /// Each machine as MAC@IP, node 1 first.
        #[arg(required = true, value_parser = parse_machine)]
        machines: Vec<(String, std::net::IpAddr)>,
    },
    /// Write the cluster's apps, scheduled jobs, namespaces, permissions,
    /// policies and failover addresses as `relish apply` TOML, to carry
    /// them to a fresh cluster. Changes nothing on the cluster, and says what it left out.
    ///
    /// It needs an Admin token for the whole cluster, and a cluster: a
    /// standalone node has nothing to export. To carry secrets, make a key
    /// once with `relish secret keygen --out export.key` and pass the
    /// public key it prints: `relish cluster export prod-export --seal-to
    /// age1…`. Then, against the new cluster, run `relish cluster import
    /// prod-export --key export.key`. `relish manual operations` has the
    /// whole walk.
    Export {
        /// Directory to write; it must be empty or not exist yet.
        directory: PathBuf,
        /// Seal secrets to this age public key (from `relish secret
        /// keygen`); without it, secrets are left out.
        #[arg(long, value_name = "PUBLIC_KEY")]
        seal_to: Option<String>,
    },
    /// Apply a `relish cluster export` directory to this cluster.
    ///
    /// It applies to whichever cluster this relish talks to, so check
    /// `relish status` names the new one first. It takes a token that may
    /// apply everything in the export (an Admin token on a new cluster).
    /// `--key` opens sealed secrets and seals each to the new cluster's key;
    /// a missing or wrong key is refused before anything is applied.
    /// Running it again is safe, though apps with secrets roll again.
    Import {
        /// The directory `relish cluster export` wrote.
        directory: PathBuf,
        /// The private key the export's secrets are sealed to.
        #[arg(long, value_name = "FILE")]
        key: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ImageAction {
    /// Download the newest OS build for every architecture and check it against the release key.
    Download {
        /// Only this architecture, x86_64 or aarch64 (repeat for more; default: every one the release has).
        #[arg(long = "arch", value_name = "ARCH", value_parser = reliaburger::relish::image::parse_arch)]
        arches: Vec<reliaburger::relish::netboot::Arch>,
        /// Where to save it (as <dir>/<arch>/, the layout a netboot server serves).
        #[arg(long, default_value = "os")]
        dir: PathBuf,
        /// Also fetch the pieces only OS updates use (the UKI and /usr images).
        #[arg(long)]
        all: bool,
        /// Channel to read instead of the published one.
        #[arg(long, default_value = reliaburger::relish::image::CHANNEL_URL, value_parser = reliaburger::relish::image::parse_channel_url)]
        channel: String,
        /// Check the channel against this Ed25519 public key (PEM) instead
        /// of the release keys, such as a CI lab build's
        /// lab-signing-key.pub.pem.
        #[arg(long, value_name = "PEM")]
        key: Option<PathBuf>,
    },
    /// Write a disk image (.raw or .raw.zst) onto a device, erasing it.
    Write {
        image: PathBuf,
        device: PathBuf,
        /// Confirm that everything on the device may be erased.
        #[arg(long)]
        yes: bool,
    },
    /// Write seeds for machines joining a running bare-metal cluster.
    Seed {
        /// The directory `relish cluster create --bare-metal` made.
        directory: PathBuf,
        /// How long the join tokens stay valid (s, m, h or d; at most 7d).
        #[arg(long, default_value = "7d", value_parser = parse_seed_ttl)]
        ttl: u64,
        /// Public key for root SSH on lab images.
        #[arg(long)]
        ssh_key: Option<PathBuf>,
        /// Each machine as MAC@IP.
        #[arg(required = true, value_parser = parse_machine)]
        machines: Vec<(String, std::net::IpAddr)>,
    },
    /// Delete a registry tag: the same as `relish images delete`.
    Delete {
        /// The tag to delete, as `repository:tag` (e.g. `team/web:v1`).
        reference: String,
    },
}

#[derive(Subcommand)]
enum OsAction {
    /// Each node's OS version, and the newest release.
    List {
        /// Channel to read instead of the published one.
        #[arg(long, default_value = reliaburger::relish::image::CHANNEL_URL, value_parser = reliaburger::relish::image::parse_channel_url)]
        channel: String,
        /// Check the channel against this Ed25519 public key (PEM) instead
        /// of the release keys, such as a CI lab build's
        /// lab-signing-key.pub.pem.
        #[arg(long, value_name = "PEM")]
        key: Option<PathBuf>,
    },
    /// Roll an OS version across the cluster, one node at a time: workers,
    /// then the council, the leader last. Each node's workloads move off
    /// before it reboots.
    Upgrade {
        /// The version (default: the newest release).
        version: Option<String>,
        /// Channel the nodes read the release from.
        #[arg(long, default_value = reliaburger::relish::image::CHANNEL_URL, value_parser = reliaburger::relish::image::parse_channel_url)]
        channel: String,
        /// Check the channel and the release's SHA256SUMS against this
        /// Ed25519 public key (PEM) instead of the release keys, such as a
        /// CI lab build's lab-signing-key.pub.pem. Nodes still check the
        /// release against the key their own image carries.
        #[arg(long, value_name = "PEM")]
        key: Option<PathBuf>,
        /// Allow a version older than what nodes run.
        #[arg(long)]
        allow_downgrade: bool,
    },
    /// The rollout in progress, or the last one.
    Status,
    /// The cluster's `[appliance]` settings, such as whether the console
    /// invaders' kill mode is on, or change them: with --set, replace them
    /// with a file's `[appliance]` section (admin only; audited; a key left
    /// out is off).
    Settings {
        /// TOML file with an `[appliance]` section, such as
        /// `console_chaos = true`.
        #[arg(long, value_name = "FILE")]
        set: Option<PathBuf>,
    },
    /// Carry on with a paused rollout, retrying the node that stopped it.
    Resume {
        /// Reboot this node without waiting on its stalled drain any more:
        /// what still runs there goes down with the node. Audited.
        #[arg(long, value_name = "NODE")]
        skip_drain: Option<String>,
    },
    /// Stop the rollout; nodes keep the version they're on.
    Abort,
    /// Where each appliance sends its kernel and boot logs over UDP, or
    /// change it: with --to, to that machine from now on, where `relish
    /// machines logs` or `relish netboot --stream-logs` shows them; with
    /// --off, nowhere. The lines cross the LAN in cleartext. Each node keeps
    /// the setting on its ESP, so it holds across reboots and OS updates.
    BootLogs {
        /// Send them to this machine: an IPv4 address, and a UDP port if
        /// not 6666.
        #[arg(long, value_name = "ADDRESS[:PORT]", conflicts_with = "off")]
        to: Option<reliaburger::os::netlog::NetlogTarget>,
        /// Stop sending them.
        #[arg(long)]
        off: bool,
        /// Only this node (repeatable). Default: every node.
        #[arg(long = "node", value_name = "NODE")]
        nodes: Vec<String>,
    },
    /// Move a saved OS update state a node can't read to a new name
    /// beside it, so the node takes OS updates again. Nothing is deleted;
    /// the node refuses if it can read its state. Admin only; audited.
    SetAside {
        /// The node whose saved state to set aside.
        #[arg(long, value_name = "NODE")]
        node: String,
        /// Don't ask first.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum MachinesAction {
    /// Claim machines: compare each one's claim key with its console, then
    /// send it a seed, joining it to the cluster in DIRECTORY (or, with
    /// --create, making a new cluster there from them).
    Claim {
        /// The cluster directory (`relish cluster create --bare-metal`'s).
        directory: PathBuf,
        /// Create a new cluster named --name from these machines, node 1 first.
        #[arg(long, requires_all = ["name", "operators"])]
        create: bool,
        /// The new cluster's name (with --create).
        #[arg(long)]
        name: Option<String>,
        /// Address or network relish runs from (with --create; repeatable).
        #[arg(long = "operator")]
        operators: Vec<String>,
        /// The LAN machines added later join from (with --create).
        #[arg(long)]
        network: Option<String>,
        /// Admit workload and node faults (with --create).
        #[arg(long)]
        faults: bool,
        /// Operator countersignature key for cluster bun upgrades (with --create).
        #[arg(long)]
        external_signing_key: Option<String>,
        /// How many voters the new council grows to: an odd number from 1 to 7 (with --create; default 5).
        #[arg(long, value_name = "N", requires = "create")]
        council_size: Option<reliaburger::council::CouncilSize>,
        /// Public key for root SSH on lab images.
        #[arg(long)]
        ssh_key: Option<PathBuf>,
        /// How long join tokens stay valid (s, m, h or d; at most 7d).
        #[arg(long, default_value = "1h", value_parser = parse_seed_ttl)]
        ttl: u64,
        /// Don't ask to compare claim keys with the machines' consoles.
        #[arg(long)]
        trust_lan: bool,
        /// Don't wait for confirmation that the new cluster's master key is
        /// backed up (with --create; required without a terminal).
        #[arg(long, requires = "create")]
        yes: bool,
        /// Each machine by MAC (found over mDNS) or address.
        #[arg(required = true)]
        machines: Vec<String>,
    },
    /// Print the kernel and boot logs machines send over the network (UDP
    /// 6666), as `relish netboot --stream-logs` does, without serving
    /// anything. Runs until Ctrl-C.
    Logs {
        /// The interface on your LAN (default: the one with the default route).
        #[arg(long)]
        interface: Option<String>,
        /// Also append each machine's lines to DIR/logs/<machine>.log (the
        /// netboot directory, say).
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
    },
}

fn parse_machine(value: &str) -> Result<(String, std::net::IpAddr), String> {
    reliaburger::relish::bare_metal::parse_machine(value)
}

fn parse_mac(value: &str) -> Result<reliaburger::relish::netboot::MacAddress, String> {
    value
        .parse()
        .map_err(|e: reliaburger::relish::netboot::NetbootError| e.to_string())
}

fn parse_ipxe(value: &str) -> Result<reliaburger::relish::netboot::IpxeBuild, String> {
    value
        .parse()
        .map_err(|e: reliaburger::relish::netboot::NetbootError| e.to_string())
}

/// `relish apply --timeout`: `90s`, `5m`, `1h` or bare seconds, more than
/// zero.
fn parse_wait_timeout(value: &str) -> Result<std::time::Duration, String> {
    match reliaburger::meat::deploy_types::parse_duration(value) {
        Some(duration) if !duration.is_zero() => Ok(duration),
        Some(_) => Err("must be longer than zero".to_string()),
        None => Err(format!(
            "{value:?} isn't a duration: write it as 90s, 5m or 1h"
        )),
    }
}

fn parse_netboot_duration(value: &str) -> Result<std::time::Duration, String> {
    reliaburger::relish::netboot::parse_duration(value).map_err(|e| e.to_string())
}

/// `relish netboot`: work out the keys and the interface, then serve.
#[allow(clippy::too_many_arguments)]
async fn netboot(
    dir: PathBuf,
    interface: Option<String>,
    address: Option<std::net::Ipv4Addr>,
    http_port: u16,
    macs: Vec<reliaburger::relish::netboot::MacAddress>,
    duration: std::time::Duration,
    key: Option<PathBuf>,
    reinstall: bool,
    reinstall_again: bool,
    wipe: Vec<reliaburger::relish::netboot::MacAddress>,
    ipxe: reliaburger::relish::netboot::IpxeBuild,
    dhcp: reliaburger::relish::netboot::DhcpSetup,
    stream_logs: Option<reliaburger::relish::netboot::netlog::StreamLogs>,
    trust_key: Option<String>,
) -> Result<(), reliaburger::relish::RelishError> {
    use reliaburger::relish::netboot::{self, InterfaceChoice, NetbootOptions};
    let pem = key.as_deref().map(std::fs::read_to_string).transpose()?;
    let keys = netboot::trusted_keys(pem.as_deref(), trust_key.as_deref())?;
    let interface = match (interface, address) {
        (Some(name), _) => InterfaceChoice::Named(name),
        (None, Some(address)) => InterfaceChoice::Address(address),
        (None, None) => InterfaceChoice::DefaultRoute,
    };
    netboot::run(NetbootOptions {
        directory: dir,
        interface,
        http_port,
        allowed: macs,
        duration,
        keys,
        reinstall,
        reinstall_again,
        wipe,
        ipxe,
        dhcp,
        stream_logs,
    })
    .await?;
    Ok(())
}

fn parse_seed_ttl(value: &str) -> Result<u64, String> {
    let (digits, multiplier) = match value.as_bytes().last().copied() {
        Some(b's') => (&value[..value.len() - 1], 1_u64),
        Some(b'm') => (&value[..value.len() - 1], 60_u64),
        Some(b'h') => (&value[..value.len() - 1], 3_600_u64),
        Some(b'd') => (&value[..value.len() - 1], 86_400_u64),
        _ => return Err("TTL must end in s, m, h or d (for example 7d)".to_string()),
    };
    let seconds = digits
        .parse::<u64>()
        .map_err(|_| "TTL must start with a whole number".to_string())?
        .checked_mul(multiplier)
        .ok_or_else(|| "TTL is too large".to_string())?;
    let max = reliaburger::sesame::join::MAX_SEED_JOIN_TOKEN_TTL.as_secs();
    if !(1..=max).contains(&seconds) {
        return Err("TTL must be between 1s and 7d".to_string());
    }
    Ok(seconds)
}

#[derive(Subcommand)]
enum JoinTokenAction {
    /// Create a single-use token for enrolling one node.
    Create {
        /// The node id this token may enrol. The joining node must present
        /// exactly this id (`relish join --node-id <id>`); the token cannot be
        /// used for any other node.
        #[arg(long)]
        node_id: String,
        /// Lifetime: an integer followed by s, m or h (1s to 1h).
        #[arg(long, default_value = "15m", value_parser = parse_join_token_ttl)]
        ttl: u64,
    },
    /// List join tokens: node id, expiry and whether each has been used.
    List,
    /// Revoke every unused join token for a node id.
    Revoke {
        /// The node id whose unused tokens to revoke.
        node_id: String,
    },
}

fn parse_recovery_identity_ttl(value: &str) -> Result<u64, String> {
    let (digits, multiplier) = match value.as_bytes().last().copied() {
        Some(b'm') => (&value[..value.len() - 1], 60_u64),
        Some(b'h') => (&value[..value.len() - 1], 3_600_u64),
        Some(b'd') => (&value[..value.len() - 1], 86_400_u64),
        _ => return Err("TTL must end in m, h or d (for example 24h)".to_string()),
    };
    let seconds = digits
        .parse::<u64>()
        .map_err(|_| "TTL must start with a whole number".to_string())?
        .checked_mul(multiplier)
        .ok_or_else(|| "TTL is too large".to_string())?;
    use reliaburger::sesame::recovery_identity::{MAX_LIFETIME, MIN_LIFETIME};
    if !(MIN_LIFETIME.as_secs()..=MAX_LIFETIME.as_secs()).contains(&seconds) {
        return Err("TTL must be between 1m and 7d".to_string());
    }
    Ok(seconds)
}

fn parse_join_token_ttl(value: &str) -> Result<u64, String> {
    let (digits, multiplier) = match value.as_bytes().last().copied() {
        Some(b's') => (&value[..value.len() - 1], 1_u64),
        Some(b'm') => (&value[..value.len() - 1], 60_u64),
        Some(b'h') => (&value[..value.len() - 1], 3_600_u64),
        _ => return Err("TTL must end in s, m or h (for example 15m)".to_string()),
    };
    let amount = digits
        .parse::<u64>()
        .map_err(|_| "TTL must start with a whole number".to_string())?;
    let seconds = amount
        .checked_mul(multiplier)
        .ok_or_else(|| "TTL is too large".to_string())?;
    let min = reliaburger::sesame::join::MIN_JOIN_TOKEN_TTL.as_secs();
    let max = reliaburger::sesame::join::MAX_JOIN_TOKEN_TTL.as_secs();
    if !(min..=max).contains(&seconds) {
        return Err("TTL must be between 1s and 1h".to_string());
    }
    Ok(seconds)
}

#[derive(Subcommand)]
enum DrainAction {
    /// Where a node's drain stands: what's moving, what blocks it, what a
    /// forced drain stopped, and the job work it waits for.
    Status {
        /// The node.
        node: String,
    },
}

#[derive(Subcommand)]
enum BatchAction {
    /// Submit a compact TOML manifest containing mixed resource profiles.
    Submit {
        path: PathBuf,
        /// Validate the manifest locally without submitting work.
        #[arg(long)]
        dry_run: bool,
        /// Reuse the key printed by an earlier submission that timed out, so
        /// the retry returns its runs instead of admitting the manifest again.
        #[arg(long, value_name = "KEY", conflicts_with = "dry_run")]
        idempotency_key: Option<String>,
    },
    /// Acknowledge repeating side effects for the exact unknown owner grants.
    Replay {
        id: u64,
        #[arg(long)]
        node: String,
        #[arg(long)]
        grant_digest: String,
        #[arg(long, required = true)]
        acknowledge_side_effects: bool,
    },
    /// Watch rates, bounded profile summaries and duration distributions.
    Watch {
        id: u64,
        #[arg(long, default_value_t = 3600)]
        timeout: u64,
    },
    /// Cancel an array or mixed manifest and retire its active attempts.
    Cancel {
        /// Batch id from `relish run --batch`.
        id: u64,
    },
    /// Read a bounded indexed page of accepted task outcomes.
    Results {
        /// Batch id from `relish run --batch`.
        id: u64,
        /// Only the tasks that failed.
        #[arg(long)]
        failed: bool,
        /// Most rows to show.
        #[arg(long, default_value_t = reliaburger::bun::task_array_api::DEFAULT_RESULT_ROWS)]
        limit: usize,
        /// Cursor returned by the previous page.
        #[arg(long)]
        after: Option<u32>,
        /// Look up one task directly.
        #[arg(long, conflicts_with = "after")]
        index: Option<u32>,
    },
    /// Print a task's retained output (the first and last 2 KiB): any
    /// singleton's, or a failed task's in a larger array.
    Logs {
        /// Batch id from `relish run --batch`.
        id: u64,
        /// The task's index.
        #[arg(long)]
        index: u32,
    },
}

#[derive(Subcommand)]
enum GitopsAction {
    /// Show the cluster's GitOps configuration, sync status and what GitOps
    /// owns. Credentials are never shown.
    Status,
    /// Replace the cluster's GitOps configuration from a TOML file holding
    /// a `[gitops]` section (admin only; audited). Credentials in it are
    /// sealed with the cluster master key before they reach Raft.
    Set {
        /// TOML file with a `[gitops]` section, such as a node's `node.toml`.
        path: PathBuf,
    },
    /// Turn GitOps off for the whole cluster (admin only; audited). What
    /// GitOps wrote stays in place.
    Disable,
}

#[derive(Subcommand)]
enum MoveAction {
    /// One move, or every move the cluster keeps, newest first. Leads with
    /// the outcome: source, target, phase and what's unresolved.
    Status {
        /// The move's id, such as m3.
        id: Option<String>,
    },
    /// Cancel a move before it activates (admin only): the replica stays
    /// on its source. After activation the target's copy is the current
    /// one, and the council refuses.
    Cancel {
        /// The move's id, such as m3.
        id: String,
    },
    /// Release a move's hold on its replica after it activated (admin
    /// only): one that needs recovery, or one waiting on its target. The
    /// replica stays where it's placed and is scheduled as usual from then
    /// on.
    Resolve {
        /// The move's id, such as m3.
        id: String,
    },
}

#[derive(Subcommand)]
enum AddressesAction {
    /// Hand an address over to another node (admin only), gracefully:
    /// the holder drains, gives it up, and the leader grants it on.
    Move {
        /// The address's name.
        name: String,
        /// The node to hand it to; the best eligible node when left out.
        #[arg(long)]
        to: Option<String>,
    },
    /// Remove an address (admin only). Its holder gives it up first.
    Remove {
        /// The address's name.
        name: String,
    },
}

#[derive(Subcommand)]
enum PolicyAction {
    /// List the cluster's policies, with their action and rule.
    List,
    /// Delete a policy (admin only; audited). Policies never judge
    /// policies, so this works even when one refuses every app.
    Delete {
        /// The policy's name.
        name: String,
    },
    /// List the committed apps and jobs the cluster's policies would now
    /// refuse, warn about or record. Changes nothing: a new policy never
    /// touches running work.
    Audit,
    /// Judge the apps and jobs in some files by the policies in them,
    /// offline, the way the cluster would. Exits non-zero when an apply
    /// would be refused.
    Test {
        /// A TOML file of policies, apps or both. Repeat for more files.
        #[arg(short = 'f', long = "file", required = true)]
        files: Vec<PathBuf>,
        /// How the change arrives, as a policy sees it in `source`.
        #[arg(long, value_enum, default_value_t = PolicySourceArg::Apply)]
        source: PolicySourceArg,
        /// The token name a policy sees in `caller.name`.
        #[arg(long, default_value = "ci")]
        caller: String,
        /// The role a policy sees in `caller.role`.
        #[arg(long, value_enum, default_value_t = PolicyRoleArg::Deployer)]
        role: PolicyRoleArg,
        /// Judge this proposal's JSON (`relish proposal show ID -o json`)
        /// by the guardrails in the files, instead of their apps and jobs.
        #[arg(long, value_name = "FILE")]
        proposal: Option<PathBuf>,
    },
}

/// `relish proposal`'s subcommands.
#[derive(Subcommand)]
enum ProposalAction {
    /// Every proposal you can see, newest first.
    List,
    /// One proposal: summary, undo, findings, blast radius, diff, reason.
    Show {
        /// The proposal's number.
        id: u64,
    },
    /// Approve a proposal, which applies it at once. You can't approve your
    /// own, and need deployer rights over every app it touches.
    Approve {
        /// The proposal's number.
        id: u64,
        /// Don't ask first (required with -o json).
        #[arg(long)]
        yes: bool,
    },
    /// Reject a pending proposal.
    Reject {
        /// The proposal's number.
        id: u64,
        /// Why, for the author and the audit log.
        #[arg(long, default_value = "")]
        reason: String,
    },
}

/// `relish lease`'s subcommands.
#[derive(Subcommand)]
enum LeaseAction {
    /// List the leases held now: target, holder, time left and purpose.
    List,
    /// Take a lease to keep agents out while you work; renews one you hold.
    Take {
        #[command(flatten)]
        target: reliaburger::relish::agent::lease::TargetArgs,
        /// What you're doing, for whoever finds it held.
        #[arg(long, default_value = "")]
        purpose: String,
        /// How long to hold it: 30s to 15m; 2m when left out.
        #[arg(long = "for", value_parser = parse_lease_ttl)]
        ttl: Option<std::time::Duration>,
    },
    /// Extend a lease you hold.
    Renew {
        #[command(flatten)]
        target: reliaburger::relish::agent::lease::TargetArgs,
        /// The new lifetime from now: 30s to 15m; 2m when left out.
        #[arg(long = "for", value_parser = parse_lease_ttl)]
        ttl: Option<std::time::Duration>,
    },
    /// Give up a lease you hold.
    Release {
        #[command(flatten)]
        target: reliaburger::relish::agent::lease::TargetArgs,
    },
    /// End someone else's lease (deployer or above over the target; audited).
    Break {
        #[command(flatten)]
        target: reliaburger::relish::agent::lease::TargetArgs,
    },
}

fn parse_agent_token_ttl(value: &str) -> Result<std::time::Duration, String> {
    let ttl =
        reliaburger::relish::fault::parse_duration(value).map_err(|error| error.to_string())?;
    if ttl.is_zero() || ttl > std::time::Duration::from_secs(7 * 24 * 60 * 60) {
        return Err(format!("{value} is outside 1s to 168h"));
    }
    Ok(ttl)
}

fn parse_lease_ttl(value: &str) -> Result<std::time::Duration, String> {
    reliaburger::relish::agent::lease::parse_ttl(value)
}

/// `relish policy test --source`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum PolicySourceArg {
    Apply,
    Gitops,
}

/// `relish policy test --role`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum PolicyRoleArg {
    Admin,
    Deployer,
    ReadOnly,
}

#[derive(Subcommand)]
enum SetAction {
    /// Set or unset an app's environment variables. It's a deploy like any
    /// other: the cluster changes the app's stored spec and rolls it out,
    /// and `relish history` and the audit log show it. It lasts until the
    /// app's file is applied again, which puts back the file's env. Output
    /// names the keys, never their values.
    Env {
        /// App name.
        app: String,
        /// Keys to add or change, as KEY=VALUE. A value of `ENC[AGE:...]`
        /// (from `relish secret encrypt`) stays encrypted. A plain value
        /// shows in the process list and shell history, so encrypt secrets.
        #[arg(
            value_name = "KEY=VALUE",
            value_parser = commands::parse_env_assignment,
            required_unless_present = "unset"
        )]
        assignments: Vec<(String, String)>,
        /// A key to remove; repeat it for more.
        #[arg(long, value_name = "KEY")]
        unset: Vec<String>,
        /// Namespace the app lives in. Defaults to "default".
        #[arg(long, default_value = "default")]
        namespace: String,
        /// Change an app GitOps manages. The next sync puts back the
        /// repository's env.
        #[arg(long)]
        force: bool,
        /// Break any agent lease on the app in your way (audited); without
        /// it, someone else's lease refuses the change, naming them.
        #[arg(long)]
        break_lease: bool,
    },
}

#[derive(Subcommand)]
enum SecretAction {
    /// Print the cluster's age public key (for `relish secret encrypt`).
    ///
    /// Asks the configured cluster for its active key, using the same
    /// endpoint, token and CA as every other command. Pass the directory
    /// `relish init` wrote to read the key from disk instead, with no
    /// cluster running.
    Pubkey {
        /// Read the key offline from this `relish init` directory.
        dir: Option<PathBuf>,
        /// Print this namespace's own key instead, for a namespace that set
        /// `secret_key = true`.
        #[arg(long, conflicts_with = "dir")]
        namespace: Option<String>,
    },
    /// Encrypt a plaintext value for use in app config ENC[AGE:...] fields.
    ///
    /// The value comes from `--value-file`, or from standard input when
    /// neither it nor VALUE is given (asked for without echo at a terminal).
    /// One trailing newline is dropped, so `echo` and `printf` both work.
    Encrypt {
        /// The age public key (from `relish secret pubkey`).
        #[arg(long)]
        pubkey: String,
        /// The plaintext value to encrypt. An argument shows in the process
        /// list and shell history: prefer --value-file or standard input
        /// for a real secret.
        value: Option<String>,
        /// Read the value from this file instead.
        #[arg(long, conflicts_with = "value")]
        value_file: Option<PathBuf>,
    },
    /// Write a new age key pair for `relish cluster export --seal-to`.
    ///
    /// The private key goes to the file, readable by you only; the public
    /// key is printed. `age-keygen` writes the same format.
    Keygen {
        /// File for the private key; it must not exist yet.
        #[arg(long)]
        out: PathBuf,
    },
    /// Rotate the secret encryption key (start or finalise).
    ///
    /// Rotates the cluster key, or with `--namespace` that namespace's own
    /// key. Either way it takes an Admin token scoped to the whole cluster.
    Rotate {
        /// Finalise rotation: remove old read-only keypair.
        #[arg(long)]
        finalize: bool,
        /// Rotate this namespace's own key instead of the cluster key.
        #[arg(long)]
        namespace: Option<String>,
    },
}

#[derive(Subcommand)]
enum IdentityAction {
    /// Sign workload identity tokens with a new key.
    ///
    /// The cluster makes a new signing key and signs every new workload
    /// token with it. The old key stays in the JWKS and keeps verifying for
    /// 75 minutes, long enough for every token it signed to expire, so
    /// running workloads carry on and pick up new tokens on their usual
    /// refresh. Then the cluster retires it. Needs an unscoped Admin token
    /// with cluster-wide `admin` permission, run against the council leader.
    RotateSigningKey,
}

#[derive(Subcommand)]
enum CaAction {
    /// Re-seal a root CA backup to a new passphrase or age recipient.
    ///
    /// `relish init` wrote the backup, the only copy of the root key; no node
    /// holds it, so this reads nothing but the backup in `--from`. The new
    /// copy goes to `--out`, sealed to a passphrase (asked at the terminal,
    /// twice) or, with `--recipient`, to your age public key, never to a
    /// cluster key. It's checked before it's reported, and never overwrites
    /// a file.
    Backup {
        /// The backup to re-seal.
        #[arg(long)]
        from: PathBuf,
        /// Where to write the re-sealed backup (created owner-only).
        #[arg(long)]
        out: PathBuf,
        /// Read `--from`'s passphrase from the first line of this file
        /// instead of asking.
        #[arg(long, conflicts_with = "identity")]
        passphrase_file: Option<PathBuf>,
        /// Your age identity file, when `--from` is sealed to a recipient.
        #[arg(long)]
        identity: Option<PathBuf>,
        /// Seal the new copy to this age public key (`age1...`) instead of a
        /// passphrase.
        #[arg(long, conflicts_with = "new_passphrase_file")]
        recipient: Option<String>,
        /// Read the new copy's passphrase from the first line of this file
        /// instead of asking.
        #[arg(long)]
        new_passphrase_file: Option<PathBuf>,
    },
    /// Check a root CA backup offline.
    ///
    /// Opens the backup and checks that the key matches the certificate,
    /// that the root hasn't expired and that its fingerprint is the one
    /// your cluster's nodes pin (printed by `relish init` and `relish join`).
    Verify {
        /// The sealed backup `relish ca backup` wrote.
        file: PathBuf,
        /// The cluster's root CA fingerprint (`sha256:...`).
        #[arg(long)]
        fingerprint: String,
        /// Read the passphrase from the first line of this file instead of
        /// asking.
        #[arg(long, conflicts_with = "identity")]
        passphrase_file: Option<PathBuf>,
        /// Your age identity file, for a backup sealed with `--recipient`.
        #[arg(long)]
        identity: Option<PathBuf>,
    },
    /// Rotate an intermediate CA, signing the new one with your root backup.
    ///
    /// The cluster makes the new key and sends a CSR. `relish` opens the
    /// backup here, checks it is the root the cluster trusts, signs the CSR
    /// and sends back only the certificate: the root key never leaves this
    /// machine. Both CAs are trusted until you finalise. Node leaves are
    /// re-issued at once, one node at a time; workload leaves move within
    /// their hour; ingress certificates are re-minted from the new CA.
    ///
    /// Run it again with `--finalize` to retire the old CA. That's refused
    /// until every node trusts the new CA and holds a leaf from it (Node), or
    /// until the old CA's leaves have expired (Workload, Ingress).
    Rotate {
        /// The intermediate to rotate.
        #[arg(long, value_enum)]
        role: CaRotationRole,
        /// The sealed root backup `relish ca backup` wrote.
        #[arg(long, required_unless_present = "finalize")]
        root_backup: Option<PathBuf>,
        /// Retire the old CA instead of starting a rotation.
        #[arg(long, conflicts_with_all = ["root_backup", "passphrase_file", "identity"])]
        finalize: bool,
        /// Read the backup's passphrase from the first line of this file
        /// instead of asking.
        #[arg(long, conflicts_with = "identity")]
        passphrase_file: Option<PathBuf>,
        /// Your age identity file, for a backup sealed with `--recipient`.
        #[arg(long)]
        identity: Option<PathBuf>,
    },
}

/// The intermediates `relish ca rotate` can rotate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum CaRotationRole {
    Node,
    Workload,
    Ingress,
}

impl From<CaRotationRole> for reliaburger::sesame::types::CaRole {
    fn from(role: CaRotationRole) -> Self {
        match role {
            CaRotationRole::Node => Self::Node,
            CaRotationRole::Workload => Self::Workload,
            CaRotationRole::Ingress => Self::Ingress,
        }
    }
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum LocalAction {
    Status,
    Start,
    Stop,
    Destroy,
}

#[derive(Subcommand)]
enum ImagesAction {
    /// Delete a tag (`repository:tag`). The image stays pullable by digest
    /// until it has been untagged for `[images] gc_retain_days`; then it
    /// expires, unless an app or job pins it, and GC reclaims its layers.
    Delete {
        /// The tag to delete, as `repository:tag` (e.g. `team/web:v1`).
        reference: String,
    },
}

#[derive(Subcommand)]
enum DevAction {
    /// Create a new dev cluster.
    Create {
        /// Number of nodes.
        #[arg(long, default_value = "3")]
        nodes: usize,
        /// CPUs per node.
        #[arg(long, default_value = "2")]
        cpus: usize,
        /// Memory per node (e.g. "2GiB").
        #[arg(long, default_value = "2GiB")]
        memory: String,
        /// Container runtime each node runs. `process` runs workloads as host
        /// processes, which the built-in `relish test` suite needs.
        #[arg(long, default_value = "runc", value_parser = ["runc", "process"])]
        runtime: String,
        /// Cluster name.
        #[arg(default_value = "default")]
        name: String,
        /// Pre-built Linux `bun` binary to install (skips the in-VM build).
        #[arg(long)]
        bun: Option<std::path::PathBuf>,
        /// Pre-built Linux `relish` binary to install (skips the in-VM build).
        #[arg(long)]
        relish: Option<std::path::PathBuf>,
    },
    /// Show dev cluster status.
    Status {
        /// Cluster name.
        #[arg(default_value = "default")]
        name: String,
    },
    /// Open a shell on a node.
    Shell {
        /// Node name (e.g. reliaburger-1).
        node: String,
    },
    /// Stop a dev cluster (VMs stay on disk).
    Stop {
        /// Cluster name.
        #[arg(default_value = "default")]
        name: String,
    },
    /// Start a stopped dev cluster.
    Start {
        /// Cluster name.
        #[arg(default_value = "default")]
        name: String,
    },
    /// Destroy a dev cluster (delete all VMs).
    Destroy {
        /// Cluster name.
        #[arg(default_value = "default")]
        name: String,
    },
    /// Run tests in a Linux VM (all Linux-gated tests enabled).
    Test {
        /// Optional test name filter (passed to cargo test).
        filter: Option<String>,
        /// Delete and recreate the test VM before running tests.
        #[arg(long)]
        recreate: bool,
    },
    /// Show disk usage in the test VM.
    Disk,
    /// Clean cargo build artefacts in the test VM.
    Clean,
    /// Generate an Ed25519 release signing keypair.
    Keygen {
        /// Output directory for release.key / release.pub.
        #[arg(long)]
        out: std::path::PathBuf,
    },
    /// Sign a binary, producing a detached .sig envelope.
    SignBinary {
        /// PKCS#8 Ed25519 private key (release key).
        #[arg(long)]
        key: std::path::PathBuf,
        /// Optional second key for the external signature.
        #[arg(long)]
        external_key: Option<std::path::PathBuf>,
        /// Where to write the envelope (default: {binary}.sig).
        #[arg(long)]
        out: Option<std::path::PathBuf>,
        /// Binary to sign.
        binary: std::path::PathBuf,
    },
    /// Add your external signature to a release binary's .sig envelope,
    /// keeping the release signature as it is (no release key needed).
    CountersignBinary {
        /// PKCS#8 Ed25519 private key (DER), e.g. from `relish dev keygen`
        /// or `openssl genpkey -algorithm ed25519 -outform DER`.
        #[arg(long)]
        external_key: std::path::PathBuf,
        /// The release envelope to countersign (default: {binary}.sig).
        #[arg(long)]
        sig: Option<std::path::PathBuf>,
        /// Where to write the countersigned envelope (default: over --sig).
        #[arg(long)]
        out: Option<std::path::PathBuf>,
        /// Binary the envelope belongs to.
        binary: std::path::PathBuf,
    },
}

#[derive(Subcommand)]
enum VolumesAction {
    /// Remove one managed volume, and its data, for good, after asking.
    /// Refused while an app is placed with it or waits to start on it; a
    /// stopped app's volume may go, and the app then starts on an empty one.
    Delete {
        /// The app the volume was made for.
        app: String,
        /// The volume's container mount path, exactly as `relish volumes`
        /// lists it (e.g. /data). No patterns.
        volume: String,
        /// Namespace (default: "default").
        #[arg(short = 'n', long, default_value = "default")]
        namespace: String,
        /// The node that holds the copy to remove. Needed when several
        /// nodes hold one; otherwise found from `relish volumes`.
        #[arg(long)]
        node: Option<String>,
        /// Don't ask first (required with -o json or without a terminal).
        #[arg(long)]
        yes: bool,
    },
    /// Start a standby-protected app on its standby's newest cut now,
    /// without waiting for the leader's two minutes. Only for a home you
    /// know is powered off: this doesn't wait for its writer lease to run
    /// out, so a home that's only paused or cut off would write beside it.
    Failover {
        /// The app.
        app: String,
        /// Namespace (default: "default").
        #[arg(short = 'n', long, default_value = "default")]
        namespace: String,
        /// The node to start it on: its standby, which must hold a whole
        /// cut. Left out, the standby.
        #[arg(long)]
        to: Option<String>,
        /// Your word that the home is powered off, not paused or cut off
        /// (required with -o json or without a terminal).
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum SnapshotAction {
    /// Snapshot an app's managed volumes.
    Create {
        /// App name.
        app: String,
        /// Namespace (default: "default").
        #[arg(short = 'n', long, default_value = "default")]
        namespace: String,
        /// Snapshot one volume (container mount path, e.g. /data);
        /// omitted = every volume of the app (never a copy a move kept
        /// aside, such as a tombstone).
        #[arg(long)]
        volume: Option<String>,
        /// Custom snapshot name (default: unix-seconds timestamp).
        #[arg(long)]
        name: Option<String>,
    },
    /// List an app's snapshots, newest first.
    ///
    /// With `--from`, list the archives an object store holds for the app
    /// instead: from every node, newest first, read from their manifests.
    /// Needs no master key and no running cluster.
    List {
        /// App name.
        app: String,
        /// Namespace (default: "default").
        #[arg(short = 'n', long, default_value = "default")]
        namespace: String,
        /// An object store the snapshot schedule uploads to (`file://`,
        /// `s3://`, `gs://`), as `[storage.snapshots] upload_url` names it.
        #[arg(long)]
        from: Option<String>,
    },
    /// Restore a snapshot over its live volume (stop the app first).
    ///
    /// With `--from`, restore the app's volumes from archives in an object
    /// store instead, onto any node: a cold move whose source is the
    /// archive. The app must be stopped, or its home dead; it starts on the
    /// node once the archives are in. `relish move status` follows it.
    Restore {
        /// App name.
        app: String,
        /// Snapshot name (without `--from`).
        #[arg(required_unless_present = "from")]
        name: Option<String>,
        /// An object store the snapshot schedule uploads to (`file://`,
        /// `s3://`, `gs://`).
        #[arg(long, conflicts_with = "name")]
        from: Option<String>,
        /// The manifest (or archive) key of the archive to restore, as
        /// `relish snapshot list --from` shows it; once per volume. Omitted
        /// = the newest readable archive of each volume.
        #[arg(long, requires = "from")]
        archive: Vec<String>,
        /// The node to restore onto. Omitted = the leader picks a node the
        /// app fits on.
        #[arg(long, requires = "from")]
        to: Option<String>,
        /// State that the app's home NODE is powered off. Needed when gossip
        /// can't see the home: a node cut off from the cluster may still run
        /// the app, and the restore goes on without its fence only on your
        /// word.
        #[arg(long = reliaburger::moves::restore::NODE_IS_OFF, value_name = "NODE", requires = "from")]
        node_is_off: Option<String>,
        /// Namespace (default: "default").
        #[arg(short = 'n', long, default_value = "default")]
        namespace: String,
        /// Volume to restore (container mount path, e.g. /data);
        /// required when several volumes share the snapshot name.
        #[arg(long)]
        volume: Option<String>,
    },
    /// Rehearse a recovery: restore the app's archives into an isolated
    /// scratch copy, start it, check it, and remove it.
    ///
    /// The copy runs in a test lease's own namespace with no ingress, its
    /// egress denied and none of the app's secrets; the app itself, its
    /// volume and its service are never touched. The report says the
    /// archives' recovery point, how long the restore, the start and the
    /// check took, and whether the copy was confirmed gone. Exits non-zero
    /// when the rehearsal fails; run it from a cron job to rehearse on a
    /// schedule.
    Rehearse {
        /// App name.
        app: String,
        /// The object store the snapshot schedule uploads to (`file://`,
        /// `s3://`, `gs://`).
        #[arg(long)]
        from: String,
        /// The manifest (or archive) key of the archive to rehearse, as
        /// `relish snapshot list --from` shows it; once per volume.
        /// Omitted = the newest readable archive of each volume.
        #[arg(long)]
        archive: Vec<String>,
        /// A command to run inside the copy once it's up, e.g.
        /// `--validate pg_isready`; exit status 0 passes. Omitted = the
        /// copy passes once it runs and passes its own health check.
        #[arg(long, num_args = 1.., allow_hyphen_values = true)]
        validate: Option<Vec<String>>,
        /// Run the copy with the app's own egress instead of denying it:
        /// for a node that can't enforce an egress allowlist, or an app
        /// that must reach something to start.
        #[arg(long)]
        allow_egress: bool,
        /// How long to wait for the copy to run, in seconds.
        #[arg(long, default_value_t = 600)]
        timeout: u64,
        /// Namespace (default: "default").
        #[arg(short = 'n', long, default_value = "default")]
        namespace: String,
    },
    /// List the recovery rehearsals the cluster keeps, newest first: the
    /// last five of each app.
    Rehearsals {
        /// Only this app's.
        app: Option<String>,
        /// Namespace (default: "default").
        #[arg(short = 'n', long, default_value = "default")]
        namespace: String,
    },
    /// Delete a snapshot.
    Delete {
        /// App name.
        app: String,
        /// Snapshot name.
        name: String,
        /// Namespace (default: "default").
        #[arg(short = 'n', long, default_value = "default")]
        namespace: String,
        /// Volume whose snapshot to delete (container mount path);
        /// required when several volumes share the snapshot name.
        #[arg(long)]
        volume: Option<String>,
    },
}

#[derive(Subcommand)]
enum FaultAction {
    /// Add latency to connections to a service.
    Delay(Box<FaultDelayArgs>),
    /// Fail a percentage of connections.
    Drop {
        /// Target service name.
        target: String,
        /// Drop percentage (e.g. "10%").
        percentage: String,
        /// Fault duration (default: 10m).
        #[arg(long)]
        duration: Option<String>,
        #[command(flatten)]
        targeting: reliaburger::relish::fault::FaultTargeting,
    },
    /// Return NXDOMAIN for DNS resolution.
    Dns {
        /// Target service name.
        target: String,
        /// Fault type: "nxdomain".
        fault_type: String,
        /// Fault duration (default: 10m).
        #[arg(long)]
        duration: Option<String>,
        #[command(flatten)]
        targeting: reliaburger::relish::fault::FaultTargeting,
    },
    /// Block traffic between services.
    Partition {
        /// Target service name.
        target: String,
        /// Source service to block traffic from.
        #[arg(long)]
        from: Option<String>,
        /// Fault duration (default: 10m).
        #[arg(long)]
        duration: Option<String>,
        #[command(flatten)]
        targeting: reliaburger::relish::fault::FaultTargeting,
    },
    // Bandwidth faults are #366.
    /// Throttle bandwidth to a service (not implemented yet: Bun refuses it).
    Bandwidth {
        /// Target service name.
        target: String,
        /// Bandwidth limit (e.g. "1mbps").
        limit: String,
        /// Fault duration (default: 10m).
        #[arg(long)]
        duration: Option<String>,
        #[command(flatten)]
        targeting: reliaburger::relish::fault::FaultTargeting,
    },
    /// Cap a service's CPU, so it gets less than it's entitled to.
    Cpu(Box<FaultCpuArgs>),
    /// Push memory usage toward a service's limit.
    Memory {
        /// Target service name.
        target: String,
        /// Memory fill percentage (e.g. "90%").
        value: String,
        /// Fault duration (default: 10m).
        #[arg(long)]
        duration: Option<String>,
        #[command(flatten)]
        targeting: reliaburger::relish::fault::FaultTargeting,
    },
    /// Throttle disk I/O for a service.
    DiskIo(Box<FaultDiskIoArgs>),
    /// Kill instances of a service, or running attempts of a job (SIGKILL).
    Kill {
        /// Target service or job name.
        target: String,
        /// Number of instances or attempts to kill (0 = all).
        #[arg(long, default_value = "1")]
        count: u32,
        #[command(flatten)]
        targeting: reliaburger::relish::fault::FaultTargeting,
    },
    /// Freeze instances of a service, or running attempts of a job (SIGSTOP).
    Pause {
        /// Target service or job name.
        target: String,
        /// Fault duration (default: 10m).
        #[arg(long)]
        duration: Option<String>,
        #[command(flatten)]
        targeting: reliaburger::relish::fault::FaultTargeting,
    },
    /// Resume (unfreeze) previously paused instances of a service.
    Resume {
        /// Target service name.
        target: String,
        #[command(flatten)]
        targeting: reliaburger::relish::fault::FaultTargeting,
    },
    /// Simulate graceful node departure.
    NodeDrain(Box<FaultNodeDrainArgs>),
    /// Simulate abrupt node failure.
    NodeKill(Box<FaultNodeKillArgs>),
    /// Consume bounded CPU and memory capacity on one node.
    NodePressure(Box<FaultNodePressureArgs>),
    /// List all active faults.
    List,
    /// Clear faults: every one your token may clear, one by id (on every
    /// node it's on), or a service's. Says what it cleared.
    Clear {
        /// Fault id or service name to clear. Omit it to clear every
        /// fault your token may clear: all of them unscoped, only its own
        /// scoped. Node faults are cleared only by id.
        target: Option<String>,
        /// Namespace to clear in. With a service, omit it to clear the
        /// service in every namespace (needs an unscoped token). With no
        /// target, it clears only that namespace's faults.
        #[arg(short = 'n', long)]
        namespace: Option<String>,
        /// Clear only on this node. With a fault id, the node holding it,
        /// when the same id is on two nodes.
        #[arg(long)]
        node: Option<String>,
        /// Confirm the clear. A clear never prompts, so this is accepted
        /// and changes nothing; `--acknowledge` is the same flag.
        #[arg(long, short = 'y', visible_alias = "acknowledge")]
        yes: bool,
    },
    /// Run a scripted chaos scenario from a TOML file.
    #[command(visible_alias = "run")]
    Scenario {
        /// Path to the scenario TOML file.
        path: PathBuf,
        /// Print the scenario plan without executing.
        #[arg(long)]
        dry_run: bool,
        /// Speed multiplier (e.g. 2.0 = double speed).
        #[arg(long, default_value = "1.0")]
        speed: f64,
        /// Confirm that this scenario may inject its workload faults.
        #[arg(long)]
        acknowledge: bool,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => return parse_failure(error),
    };
    // Parse, then stop: tests/suite/website.rs checks the documented tour
    // commands against this exact parser without running any of them.
    if std::env::var_os("RELISH_PARSE_ONLY").is_some() {
        return ExitCode::SUCCESS;
    }

    // Record the global connection overrides before any client is built.
    reliaburger::relish::client::set_cli_token(cli.token.clone());
    reliaburger::relish::client::set_cli_ca_cert(cli.ca_cert.clone());
    let endpoint = reliaburger::relish::client::set_cli_endpoint(cli.endpoint.clone());
    reliaburger::relish::client::record_environment();
    if let Some(Command::Agent(options)) = &cli.command {
        return run_agent(options, endpoint.err()).await;
    }
    if let Err(reason) = endpoint {
        eprintln!("error: {reason}");
        return ExitCode::FAILURE;
    }

    // Bare `relish` is `relish tui`, so `relish -o json` is refused the same
    // way: before the TUI's own no-terminal check (#1569) can say something
    // less to the point.
    let command = cli.command.unwrap_or(Command::Tui);
    if let Some(reason) = output_refusal(&command, cli.output) {
        eprintln!("error: {reason}");
        // A usage error, like clap's own.
        return ExitCode::from(2);
    }

    let result = match command {
        Command::Tui => reliaburger::relish::tui::run().await,
        Command::Apply {
            ref path,
            ref file,
            dry_run,
            rerun_jobs,
            break_lease,
            build,
            wait,
            timeout,
        } => match reliaburger::relish::manifest::ManifestSource::parse(
            // The ArgGroup makes exactly one of the two present.
            path.as_deref().or(file.as_deref()).unwrap_or_default(),
        ) {
            Err(error) => Err(error),
            Ok(source) if build && dry_run => {
                reliaburger::relish::apply_build::dry_run(&source, cli.output).await
            }
            Ok(source) if build => {
                use reliaburger::relish::{apply_build, apply_wait};
                let wait = wait.then_some(timeout);
                // Exits as `--wait` does: 1 only for "applied, not ready".
                return match apply_build::run(&source, cli.output, break_lease, wait).await {
                    Err(error) => {
                        report(&error);
                        ExitCode::from(apply_wait::failure_exit_code(&error))
                    }
                    outcome => finish_outcome(outcome),
                };
            }
            Ok(source) if wait => {
                use reliaburger::relish::apply_wait;
                // Without --timeout the wait outlives the slowest app's
                // rollout (apply_wait::default_timeout).
                // Like `status`: a failure exits 3, 4 or 5, never 1, which
                // means "applied, not ready in time".
                return match apply_wait::run(&source, cli.output, break_lease, timeout).await {
                    Err(error) => {
                        report(&error);
                        ExitCode::from(apply_wait::failure_exit_code(&error))
                    }
                    outcome => finish_outcome(outcome),
                };
            }
            Ok(source) if rerun_jobs => commands::rerun_jobs(&source, cli.output).await,
            Ok(source) => commands::apply(&source, cli.output, dry_run, break_lease).await,
        },
        Command::Status {
            quick,
            check,
            ref namespace,
        } => {
            use reliaburger::relish::status_cmd;
            let outcome = status_cmd::run(status_cmd::StatusArgs {
                quick,
                check,
                namespace: namespace.clone(),
                output: cli.output,
            })
            .await;
            // No answer exits 3 (unreachable), as the JSON envelope does,
            // never 1, which `--check` keeps for DEGRADED (#2013).
            return match outcome {
                Err(error) => {
                    report(&error);
                    ExitCode::from(status_cmd::no_answer_exit_code(&error))
                }
                outcome => finish_outcome(outcome),
            };
        }
        Command::Apps {
            ref name,
            ref namespace,
            unhealthy,
            ref node,
            instances,
            spec,
        } => {
            reliaburger::relish::apps_cmd::run(
                reliaburger::relish::apps_cmd::AppsArgs {
                    name: name.clone(),
                    namespace: namespace.clone(),
                    unhealthy,
                    node: node.clone(),
                    instances,
                    spec,
                },
                cli.output,
            )
            .await
        }
        Command::Dashboard { port, no_open } => {
            reliaburger::relish::dashboard::run(port, no_open).await
        }
        Command::Logs(options) => {
            let LogsOptions {
                ref name,
                tail,
                follow,
                ref grep,
                ref since,
                ref until,
                ref instance,
                ref stream,
                ref json_field,
                ref namespace,
            } = *options;
            commands::logs(
                name,
                namespace,
                commands::LogFlags {
                    tail,
                    follow,
                    grep: grep.clone(),
                    since: since.clone(),
                    until: until.clone(),
                    instance: instance.clone(),
                    stream: stream.clone(),
                    json_field: json_field.clone(),
                },
                cli.output,
            )
            .await
        }
        Command::LogsExport {
            ref source,
            ref dest,
            ref node_id,
        } => commands::logs_export(dest, node_id, source.as_deref(), cli.output).await,
        Command::LogsSearch {
            ref source,
            ref sql,
        } => commands::logs_search(source, sql, cli.output).await,
        Command::Top => commands::top(cli.output).await,
        Command::Metrics(options) => {
            let MetricsOptions {
                ref app,
                ref namespace,
                ref name,
                ref since,
                ref quantile,
                by_load,
            } = *options;
            reliaburger::relish::metrics_cmd::metrics(
                app,
                namespace,
                name.as_deref(),
                since,
                quantile,
                by_load,
                cli.output,
            )
            .await
        }
        Command::Exec {
            interactive,
            tty,
            ref instance,
            ref app,
            ref command,
            ref namespace,
        } => {
            let options = commands::ExecOptions {
                stdin: interactive,
                tty,
                instance: instance.clone(),
            };
            return finish_outcome(
                commands::exec(app, command, namespace, &options, cli.output).await,
            );
        }
        Command::PortForward {
            ref target,
            ref ports,
            ref namespace,
            address,
        } => {
            return finish_outcome(
                reliaburger::relish::port_forward::port_forward(
                    target, ports, address, namespace, cli.output,
                )
                .await,
            );
        }
        Command::Inspect { ref name } => commands::inspect(name, cli.output).await,
        Command::Stop {
            ref app,
            ref namespace,
            break_lease,
        } => commands::stop(app, namespace, break_lease, cli.output).await,
        Command::Scale {
            ref app,
            replicas,
            ref namespace,
            current_replicas,
            force,
            break_lease,
        } => {
            commands::scale(
                app,
                namespace,
                replicas,
                current_replicas,
                force,
                break_lease,
                cli.output,
            )
            .await
        }
        Command::Set {
            action:
                SetAction::Env {
                    ref app,
                    ref assignments,
                    ref unset,
                    ref namespace,
                    force,
                    break_lease,
                },
        } => {
            let change = commands::EnvChange {
                app: app.clone(),
                namespace: namespace.clone(),
                set: assignments.clone(),
                unset: unset.clone(),
                force,
            };
            commands::set_env(&change, break_lease, cli.output).await
        }
        Command::Delete {
            ref app,
            ref namespace,
            force,
            break_lease,
        } => commands::delete(app, namespace, force, break_lease, cli.output).await,
        Command::Release {
            ref app,
            ref namespace,
            break_lease,
        } => commands::release(app, namespace, break_lease, cli.output).await,
        Command::Init(options) => {
            use std::io::IsTerminal as _;
            let InitOptions {
                dir,
                cluster_name,
                node_id,
                development_plaintext,
                root_backup,
                recipient,
                passphrase_file,
            } = *options;
            reliaburger::relish::ca_cmd::InitRootBackup::from_flags(
                root_backup,
                recipient,
                passphrase_file,
                std::io::stdin().is_terminal(),
                || {
                    eprint!(
                        "The root CA key goes only into a backup you keep off this node.\n\
                         Where should it go (for example /media/usb/{cluster_name}-root.age)? "
                    );
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line).map(|_| line)
                },
            )
            .and_then(|backup| {
                commands::init_with_security(
                    &dir,
                    &cluster_name,
                    &node_id,
                    if development_plaintext {
                        commands::InitSecurityMode::DevelopmentPlaintext
                    } else {
                        commands::InitSecurityMode::MutualTls
                    },
                    &backup,
                    cli.output,
                )
            })
        }
        Command::Nodes { unhealthy } => {
            reliaburger::relish::nodes_cmd::run(unhealthy, cli.output).await
        }
        Command::Cordon { node } => reliaburger::relish::drain_cmd::cordon(&node, cli.output).await,
        Command::Uncordon { node } => {
            reliaburger::relish::drain_cmd::uncordon(&node, cli.output).await
        }
        Command::Drain {
            action: Some(DrainAction::Status { node }),
            ..
        } => reliaburger::relish::drain_cmd::status(&node, cli.output).await,
        Command::Drain {
            action: None,
            node,
            timeout,
            force,
            no_wait,
            move_volumes,
        } => match (node, reliaburger::relish::fault::parse_duration(&timeout)) {
            (None, _) => Err(reliaburger::relish::RelishError::InvalidArgument {
                argument: "node".into(),
                reason: "name the node to drain: relish drain <node>".into(),
            }),
            (Some(_), Err(error)) => Err(error),
            (Some(node), Ok(timeout)) => {
                let options = reliaburger::relish::drain_cmd::DrainOptions {
                    timeout,
                    force,
                    no_wait,
                    move_volumes,
                };
                reliaburger::relish::drain_cmd::drain(&node, &options, cli.output).await
            }
        },
        Command::DecommissionNode {
            node_id,
            workloads_stopped,
            reason,
        } => commands::decommission_node(&node_id, workloads_stopped, &reason, cli.output).await,
        Command::Council { ref action } => match action {
            None | Some(CouncilCommand::Status) => commands::council(cli.output).await,
            Some(CouncilCommand::ReEnrol { data_dir, force }) => {
                commands::council_reenrol(data_dir, *force, cli.output)
            }
            Some(CouncilCommand::Backups { from }) => {
                commands::council_backups(from, cli.output).await
            }
            Some(CouncilCommand::Recover {
                data_dir,
                from,
                backup,
                master_key,
                api_port,
                force,
                recovery_identity,
                identity_dir,
            }) => {
                commands::council_recover(
                    data_dir,
                    from.as_deref(),
                    backup.as_deref(),
                    master_key.as_deref(),
                    *api_port,
                    *force,
                    recovery_identity
                        .as_deref()
                        .map(|path| commands::RecoveryIdentityUse {
                            file: path,
                            identity_dir: identity_dir.as_deref(),
                        }),
                    cli.output,
                )
                .await
            }
            Some(CouncilCommand::RecoveryIdentity {
                root_backup,
                node_id,
                out,
                ttl,
                passphrase_file,
                identity,
            }) => {
                use reliaburger::relish::ca_cmd::{BackupKey, PassphraseSource};
                let key = BackupKey {
                    passphrase: match passphrase_file {
                        Some(path) => PassphraseSource::File(path.clone()),
                        None => PassphraseSource::Prompt,
                    },
                    identity: identity.clone(),
                };
                reliaburger::relish::ca_cmd::council_recovery_identity(
                    root_backup,
                    &key,
                    node_id,
                    std::time::Duration::from_secs(*ttl),
                    out,
                    cli.output,
                )
            }
        },
        Command::Join(options) => {
            let JoinOptions {
                ref token,
                ref token_file,
                ref addr,
                ref node_id,
                ref identity_dir,
                ref ca_fingerprint,
                insecure_trust_first_ca: _,
            } = *options;
            async {
                let token = match (token, token_file) {
                    (Some(token), None) => token.clone(),
                    (None, Some(path)) => commands::read_join_token(path).await?,
                    _ => {
                        return Err(reliaburger::relish::RelishError::JoinFailed(
                            "provide exactly one of --token and --token-file".into(),
                        ));
                    }
                };
                commands::join(
                    &token,
                    addr,
                    node_id,
                    identity_dir.as_deref(),
                    ca_fingerprint.as_deref(),
                    cli.output,
                )
                .await
            }
            .await
        }
        Command::Resolve {
            ref name,
            ref namespace,
        } => commands::resolve(name, namespace.as_deref(), cli.output).await,
        Command::Routes => commands::routes(cli.output).await,
        Command::Volumes {
            action: None,
            ref namespace,
            orphaned,
        } => {
            reliaburger::relish::volumes_cmd::list(
                &reliaburger::relish::volumes_cmd::VolumesArgs {
                    namespace: namespace.clone(),
                    orphaned,
                },
                cli.output,
            )
            .await
        }
        Command::Volumes {
            action:
                Some(VolumesAction::Delete {
                    ref app,
                    ref volume,
                    ref namespace,
                    ref node,
                    yes,
                }),
            ..
        } => {
            reliaburger::relish::volumes_cmd::delete(
                &reliaburger::relish::volumes_cmd::DeleteArgs {
                    app: app.clone(),
                    namespace: namespace.clone(),
                    path: volume.clone(),
                    node: node.clone(),
                    yes,
                },
                cli.output,
            )
            .await
        }
        Command::Volumes {
            action:
                Some(VolumesAction::Failover {
                    ref app,
                    ref namespace,
                    ref to,
                    yes,
                }),
            ..
        } => {
            reliaburger::relish::volumes_cmd::failover(
                &reliaburger::relish::volumes_cmd::FailoverArgs {
                    app: app.clone(),
                    namespace: namespace.clone(),
                    to: to.clone(),
                    yes,
                },
                cli.output,
            )
            .await
        }
        Command::Snapshot { ref action } => match action {
            SnapshotAction::Create {
                app,
                namespace,
                volume,
                name,
            } => {
                commands::snapshot_create(
                    app,
                    namespace,
                    volume.as_deref(),
                    name.as_deref(),
                    cli.output,
                )
                .await
            }
            SnapshotAction::List {
                app,
                namespace,
                from: Some(from),
            } => commands::snapshot_list_from(app, namespace, from, cli.output).await,
            SnapshotAction::List {
                app,
                namespace,
                from: None,
            } => commands::snapshot_list(app, namespace, cli.output).await,
            SnapshotAction::Restore {
                app,
                name: _,
                from: Some(from),
                archive,
                to,
                node_is_off,
                namespace,
                volume: _,
            } => {
                commands::snapshot_restore_from(
                    app,
                    namespace,
                    from,
                    archive,
                    to.as_deref(),
                    node_is_off.as_deref(),
                    cli.output,
                )
                .await
            }
            SnapshotAction::Restore {
                app,
                name,
                from: None,
                namespace,
                volume,
                ..
            } => {
                let name = name.as_deref().unwrap_or_default();
                commands::snapshot_restore(app, namespace, name, volume.as_deref(), cli.output)
                    .await
            }
            SnapshotAction::Rehearse {
                app,
                from,
                archive,
                validate,
                allow_egress,
                timeout,
                namespace,
            } => {
                reliaburger::relish::rehearse::snapshot_rehearse(
                    &reliaburger::relish::rehearse::RehearseOptions {
                        app: app.clone(),
                        namespace: namespace.clone(),
                        from: from.clone(),
                        archives: archive.clone(),
                        validate: validate.clone(),
                        allow_egress: *allow_egress,
                        timeout: std::time::Duration::from_secs(*timeout),
                    },
                    cli.output,
                )
                .await
            }
            SnapshotAction::Rehearsals { app, namespace } => {
                reliaburger::relish::rehearse::snapshot_rehearsals(
                    app.as_deref(),
                    namespace,
                    cli.output,
                )
                .await
            }
            SnapshotAction::Delete {
                app,
                name,
                namespace,
                volume,
            } => {
                commands::snapshot_delete(app, namespace, name, volume.as_deref(), cli.output).await
            }
        },
        Command::Audit(options) => {
            let AuditOptions {
                since,
                until,
                action,
                principal,
                app,
                namespace,
                principal_kind,
                proposal,
                limit,
                cluster,
            } = *options;
            reliaburger::relish::audit_cmd::audit(
                reliaburger::relish::audit_cmd::AuditFlags {
                    since,
                    until,
                    action,
                    principal,
                    app,
                    namespace,
                    principal_kind,
                    proposal,
                    limit,
                    cluster,
                },
                cli.output,
            )
            .await
        }
        Command::Events(options) => {
            let EventsOptions {
                app,
                severity,
                limit,
            } = *options;
            reliaburger::relish::events_cmd::events(
                reliaburger::relish::events_cmd::EventsFilter {
                    limit: limit as usize,
                    app,
                    severity,
                },
                cli.output,
            )
            .await
        }
        Command::Timeline(args) => {
            reliaburger::relish::agent::timeline::human(&args, cli.output).await
        }
        Command::Fault { ref action } => match action {
            FaultAction::Delay(options) => {
                let FaultDelayArgs {
                    target,
                    delay,
                    jitter,
                    from,
                    duration,
                    targeting,
                } = &**options;
                reliaburger::relish::fault::delay(
                    target,
                    delay,
                    jitter.as_deref(),
                    from.as_deref(),
                    duration,
                    targeting,
                    cli.output,
                )
                .await
            }
            FaultAction::Drop {
                target,
                percentage,
                duration,
                targeting,
            } => {
                reliaburger::relish::fault::drop_fault(
                    target, percentage, duration, targeting, cli.output,
                )
                .await
            }
            FaultAction::Dns {
                target,
                fault_type,
                duration,
                targeting,
            } => {
                reliaburger::relish::fault::dns(target, fault_type, duration, targeting, cli.output)
                    .await
            }
            FaultAction::Partition {
                target,
                from,
                duration,
                targeting,
            } => {
                reliaburger::relish::fault::partition(
                    target,
                    from.as_deref(),
                    duration,
                    targeting,
                    cli.output,
                )
                .await
            }
            FaultAction::Bandwidth {
                target,
                limit,
                duration,
                targeting,
            } => {
                reliaburger::relish::fault::bandwidth(
                    target, limit, duration, targeting, cli.output,
                )
                .await
            }
            FaultAction::Cpu(options) => {
                let FaultCpuArgs {
                    target,
                    percentage,
                    cores,
                    duration,
                    targeting,
                } = &**options;
                reliaburger::relish::fault::cpu(
                    target, percentage, *cores, duration, targeting, cli.output,
                )
                .await
            }
            FaultAction::Memory {
                target,
                value,
                duration,
                targeting,
            } => {
                reliaburger::relish::fault::memory(target, value, duration, targeting, cli.output)
                    .await
            }
            FaultAction::DiskIo(options) => {
                let FaultDiskIoArgs {
                    target,
                    limit,
                    write_only,
                    duration,
                    targeting,
                } = &**options;
                reliaburger::relish::fault::disk_io(
                    target,
                    limit,
                    *write_only,
                    duration,
                    targeting,
                    cli.output,
                )
                .await
            }
            FaultAction::Kill {
                target,
                count,
                targeting,
            } => reliaburger::relish::fault::kill(target, *count, targeting, cli.output).await,
            FaultAction::Pause {
                target,
                duration,
                targeting,
            } => reliaburger::relish::fault::pause(target, duration, targeting, cli.output).await,
            FaultAction::Resume { target, targeting } => {
                reliaburger::relish::fault::resume(target, targeting, cli.output).await
            }
            FaultAction::NodeDrain(options) => {
                let FaultNodeDrainArgs {
                    target,
                    duration,
                    include_leader,
                    reason,
                    override_safety,
                    acknowledge,
                } = &**options;
                reliaburger::relish::fault::node_drain(
                    target,
                    duration,
                    *include_leader,
                    reason.as_deref(),
                    *override_safety,
                    *acknowledge,
                    cli.output,
                )
                .await
            }
            FaultAction::NodeKill(options) => {
                let FaultNodeKillArgs {
                    target,
                    duration,
                    containers,
                    include_leader,
                    reason,
                    override_safety,
                    acknowledge,
                } = &**options;
                reliaburger::relish::fault::node_kill(
                    target,
                    duration,
                    *containers,
                    *include_leader,
                    reason.as_deref(),
                    *override_safety,
                    *acknowledge,
                    cli.output,
                )
                .await
            }
            FaultAction::NodePressure(options) => {
                let FaultNodePressureArgs {
                    target,
                    cpu,
                    memory,
                    duration,
                    include_leader,
                    reason,
                    override_safety,
                    acknowledge,
                } = &**options;
                reliaburger::relish::fault::node_pressure(
                    target,
                    cpu,
                    memory,
                    duration,
                    *include_leader,
                    reason.as_deref(),
                    *override_safety,
                    *acknowledge,
                    cli.output,
                )
                .await
            }
            FaultAction::List => reliaburger::relish::fault::list(cli.output).await,
            FaultAction::Clear {
                target,
                namespace,
                node,
                yes,
            } => {
                reliaburger::relish::fault::clear(
                    target.clone(),
                    namespace.as_deref(),
                    node.as_deref(),
                    *yes,
                    cli.output,
                )
                .await
            }
            FaultAction::Scenario {
                path,
                dry_run,
                speed,
                acknowledge,
            } => {
                reliaburger::relish::fault::scenario(
                    path,
                    *dry_run,
                    *speed,
                    *acknowledge,
                    cli.output,
                )
                .await
            }
        },
        Command::Deploy {
            ref path,
            dry_run,
            break_lease,
        } => commands::deploy(path, cli.output, dry_run, break_lease).await,
        Command::CancelDeploy { ref operation_id } => {
            commands::cancel_deploy(operation_id, cli.output).await
        }
        Command::History {
            ref app,
            ref namespace,
        } => commands::history(app, namespace, cli.output).await,
        Command::Rollback {
            ref app,
            ref namespace,
            force,
            break_lease,
        } => commands::rollback(app, namespace, force, break_lease, cli.output).await,
        Command::Lint { ref path } => commands::lint(path, cli.output),
        Command::Compile { ref path } => commands::compile(path, cli.output),
        Command::Diff {
            ref path_a,
            ref path_b,
        } => commands::diff(path_a, path_b.as_deref(), cli.output),
        Command::Fmt { ref path, check } => commands::fmt(path, check, cli.output),
        #[cfg(feature = "kubernetes")]
        Command::Import { ref files, strict } => {
            commands::import_manifests(files, strict, cli.output)
        }
        #[cfg(feature = "kubernetes")]
        Command::Export { ref file, strict } => commands::export_k8s(file, strict, cli.output),
        Command::Images { action: None } => commands::images(cli.output).await,
        Command::Images {
            action: Some(ImagesAction::Delete { reference }),
        } => commands::image_delete(&reference, cli.output).await,
        Command::Build {
            ref path,
            registry_port,
            timeout,
        } => commands::build(path, registry_port, timeout, cli.output).await,
        Command::Batch {
            action,
            path,
            idempotency_key,
        } => match (action, path) {
            (
                Some(BatchAction::Submit {
                    path,
                    dry_run,
                    idempotency_key,
                }),
                _,
            ) => commands::submit_task_manifest(&path, cli.output, dry_run, idempotency_key).await,
            (Some(BatchAction::Watch { id, timeout }), _) => {
                commands::watch_task_batch(id, timeout, cli.output).await
            }
            (
                Some(BatchAction::Replay {
                    id,
                    node,
                    grant_digest,
                    ..
                }),
                _,
            ) => commands::replay_job(id, &node, &grant_digest, cli.output).await,
            (Some(BatchAction::Cancel { id }), _) => commands::batch_cancel(id, cli.output).await,
            (
                Some(BatchAction::Results {
                    id,
                    failed,
                    limit,
                    after,
                    index,
                }),
                _,
            ) => commands::batch_results(id, failed, limit, after, index, cli.output).await,
            (Some(BatchAction::Logs { id, index }), _) => {
                commands::batch_task_logs(id, index, cli.output).await
            }
            (None, Some(path)) => commands::batch(&path, idempotency_key, cli.output).await,
            (None, None) => Err(reliaburger::relish::RelishError::InvalidFlag {
                flag: "file".to_string(),
                reason: "give a [job.*] TOML file, or one of: cancel, results, logs".to_string(),
            }),
        },
        Command::Jobs { definitions } => commands::jobs(definitions, cli.output).await,
        Command::Run(options) => {
            let RunOptions {
                runtime,
                schedule,
                batch,
                count,
                exec,
                image,
                cpu,
                memory,
                chunk,
                max_attempts,
                max_failed,
                timeout,
                concurrency,
                namespace,
                env,
                idempotency_key,
                args,
            } = *options;
            commands::run_task_array(
                commands::TaskArrayRun {
                    runtime,
                    schedule,
                    name: batch,
                    namespace,
                    exec,
                    image,
                    cpu,
                    memory,
                    args,
                    env,
                    spec: reliaburger::meat::task_array::TaskArraySpec {
                        count,
                        chunk_size: chunk,
                        max_attempts,
                        max_failed_indexes: max_failed,
                        task_timeout_secs: timeout,
                        per_node_concurrency: concurrency,
                    },
                    idempotency_key,
                },
                cli.output,
            )
            .await
        }
        Command::BatchStatus { id, wait, timeout } => {
            commands::batch_status(id, wait, timeout, cli.output).await
        }
        Command::Secret { action } => match &action {
            SecretAction::Pubkey { dir, namespace } => {
                commands::secret_pubkey(dir.as_deref(), namespace.as_deref(), cli.output).await
            }
            SecretAction::Encrypt {
                pubkey,
                value,
                value_file,
            } => match (value, value_file) {
                (Some(value), _) => Ok(value.clone()),
                (None, Some(path)) => commands::read_secret_value_file(path),
                (None, None) => commands::read_secret_value_stdin(),
            }
            .and_then(|value| commands::secret_encrypt(pubkey, &value, cli.output)),
            SecretAction::Rotate {
                finalize,
                namespace,
            } => commands::secret_rotate(*finalize, namespace.as_deref(), cli.output).await,
            SecretAction::Keygen { out } => reliaburger::relish::cluster_export::keygen(out)
                .map_err(Into::into)
                .and_then(|report| reliaburger::relish::output::print_output(&report, cli.output)),
        },
        Command::Acme { set: None } => commands::acme_status(cli.output).await,
        Command::Acme { set: Some(path) } => commands::acme_set(&path, cli.output).await,
        Command::Gitops { action } => match &action {
            GitopsAction::Status => commands::gitops_status(cli.output).await,
            GitopsAction::Set { path } => commands::gitops_set(path, cli.output).await,
            GitopsAction::Disable => commands::gitops_disable(cli.output).await,
        },
        Command::Proposal { action } => {
            use reliaburger::relish::proposal_cmd;
            match action {
                ProposalAction::List => proposal_cmd::proposal_list(cli.output).await,
                ProposalAction::Show { id } => proposal_cmd::proposal_show(id, cli.output).await,
                ProposalAction::Approve { id, yes } => {
                    proposal_cmd::proposal_approve(id, yes, cli.output).await
                }
                ProposalAction::Reject { id, reason } => {
                    proposal_cmd::proposal_reject(id, &reason, cli.output).await
                }
            }
        }
        Command::Undo { id, yes } => {
            reliaburger::relish::proposal_cmd::undo(id, yes, cli.output).await
        }
        Command::Lease { action } => {
            use reliaburger::relish::lease_cmd;
            match &action {
                LeaseAction::List => lease_cmd::lease_list(cli.output).await,
                LeaseAction::Take {
                    target,
                    purpose,
                    ttl,
                } => lease_cmd::lease_take(target, purpose, *ttl, cli.output).await,
                LeaseAction::Renew { target, ttl } => {
                    lease_cmd::lease_renew(target, *ttl, cli.output).await
                }
                LeaseAction::Release { target } => {
                    lease_cmd::lease_release(target, cli.output).await
                }
                LeaseAction::Break { target } => lease_cmd::lease_break(target, cli.output).await,
            }
        }
        Command::Move {
            action,
            target,
            to,
            replica,
        } => match (&action, target.as_deref(), to.as_deref()) {
            (Some(MoveAction::Status { id }), _, _) => {
                reliaburger::relish::move_cmd::move_status(id.as_deref(), cli.output).await
            }
            (Some(MoveAction::Cancel { id }), _, _) => {
                reliaburger::relish::move_cmd::move_cancel(id, cli.output).await
            }
            (Some(MoveAction::Resolve { id }), _, _) => {
                reliaburger::relish::move_cmd::move_resolve(id, cli.output).await
            }
            // Only cold moves exist, so there's no --mode to pick one.
            (None, Some(target), Some(to)) => {
                reliaburger::relish::move_cmd::move_request(
                    target,
                    to,
                    replica,
                    reliaburger::moves::MoveMode::Cold,
                    cli.output,
                )
                .await
            }
            (None, _, _) => Err(reliaburger::relish::RelishError::InvalidArgument {
                argument: "TARGET".into(),
                reason: "name the app and where it goes: relish move NAMESPACE/APP --to NODE"
                    .into(),
            }),
        },
        Command::Addresses { action } => match &action {
            None => reliaburger::relish::addresses_cmd::addresses_list(cli.output).await,
            Some(AddressesAction::Move { name, to }) => {
                reliaburger::relish::addresses_cmd::addresses_move(name, to.as_deref(), cli.output)
                    .await
            }
            Some(AddressesAction::Remove { name }) => {
                reliaburger::relish::addresses_cmd::addresses_remove(name, cli.output).await
            }
        },
        Command::Policy { action } => match &action {
            PolicyAction::List => reliaburger::relish::policy_cmd::policy_list(cli.output).await,
            PolicyAction::Audit => reliaburger::relish::policy_cmd::policy_audit(cli.output).await,
            PolicyAction::Delete { name } => {
                reliaburger::relish::policy_cmd::policy_delete(name, cli.output).await
            }
            PolicyAction::Test {
                files,
                source,
                caller,
                role,
                proposal,
            } => {
                let identity = reliaburger::relish::policy_cmd::TestIdentity {
                    caller: caller.clone(),
                    role: match role {
                        PolicyRoleArg::Admin => reliaburger::sesame::types::ApiRole::Admin,
                        PolicyRoleArg::Deployer => reliaburger::sesame::types::ApiRole::Deployer,
                        PolicyRoleArg::ReadOnly => reliaburger::sesame::types::ApiRole::ReadOnly,
                    },
                    source: match (proposal, source) {
                        (Some(_), _) => reliaburger::policy::Source::Proposal,
                        (None, PolicySourceArg::Apply) => reliaburger::policy::Source::Apply,
                        (None, PolicySourceArg::Gitops) => reliaburger::policy::Source::GitOps,
                    },
                };
                match proposal {
                    Some(proposal) => reliaburger::relish::policy_cmd::policy_test_proposal(
                        files, proposal, &identity, cli.output,
                    ),
                    None => {
                        reliaburger::relish::policy_cmd::policy_test(files, &identity, cli.output)
                    }
                }
            }
        },
        Command::Identity { action } => match action {
            IdentityAction::RotateSigningKey => {
                reliaburger::relish::ca_cmd::identity_rotate_signing_key(cli.output).await
            }
        },
        Command::Ca { action } => match &action {
            CaAction::Backup {
                from,
                out,
                passphrase_file,
                identity,
                recipient,
                new_passphrase_file,
            } => {
                use reliaburger::relish::ca_cmd::{BackupKey, BackupTarget, PassphraseSource};
                let passphrase = |file: &Option<PathBuf>| match file {
                    Some(path) => PassphraseSource::File(path.clone()),
                    None => PassphraseSource::Prompt,
                };
                let target = match recipient {
                    Some(recipient) => BackupTarget::Recipient(recipient.clone()),
                    None => BackupTarget::Passphrase(passphrase(new_passphrase_file)),
                };
                reliaburger::relish::ca_cmd::ca_backup(
                    from,
                    &BackupKey {
                        passphrase: passphrase(passphrase_file),
                        identity: identity.clone(),
                    },
                    out,
                    &target,
                    cli.output,
                )
            }
            CaAction::Verify {
                file,
                fingerprint,
                passphrase_file,
                identity,
            } => {
                use reliaburger::relish::ca_cmd::PassphraseSource;
                let passphrase = match passphrase_file {
                    Some(path) => PassphraseSource::File(path.clone()),
                    None => PassphraseSource::Prompt,
                };
                reliaburger::relish::ca_cmd::ca_verify(
                    file,
                    fingerprint,
                    &passphrase,
                    identity.as_deref(),
                    cli.output,
                )
            }
            CaAction::Rotate {
                role,
                root_backup,
                finalize,
                passphrase_file,
                identity,
            } => {
                use reliaburger::relish::ca_cmd::PassphraseSource;
                let role = (*role).into();
                match (finalize, root_backup) {
                    (true, _) => {
                        reliaburger::relish::ca_cmd::ca_rotate_finalize(role, cli.output).await
                    }
                    (false, Some(root_backup)) => {
                        let passphrase = match passphrase_file {
                            Some(path) => PassphraseSource::File(path.clone()),
                            None => PassphraseSource::Prompt,
                        };
                        reliaburger::relish::ca_cmd::ca_rotate(
                            role,
                            root_backup,
                            &passphrase,
                            identity.as_deref(),
                            cli.output,
                        )
                        .await
                    }
                    (false, None) => Err(reliaburger::relish::RelishError::InvalidFlag {
                        flag: "root-backup".to_string(),
                        reason: "a rotation needs the root backup to sign with".to_string(),
                    }),
                }
            }
        },
        Command::Token { action } => match &action {
            TokenAction::Create {
                name,
                role,
                apps,
                namespaces,
                ttl_days,
                no_expiry,
                inherit_permissions,
                agent,
                ttl,
                faults,
            } => {
                use reliaburger::relish::client::{TokenLifetime, TokenRequest};
                let split = |list: &Option<String>| {
                    list.as_ref()
                        .map(|list| list.split(',').map(|s| s.trim().to_string()).collect())
                };
                let lifetime = match (ttl, ttl_days, no_expiry) {
                    (Some(ttl), _, _) => TokenLifetime::Seconds(ttl.as_secs()),
                    (None, Some(days), _) => TokenLifetime::Days(*days),
                    (None, None, true) => TokenLifetime::Never,
                    (None, None, false) => TokenLifetime::Default,
                };
                commands::token_create(
                    &TokenRequest {
                        name: name.clone(),
                        role: role.clone(),
                        apps: split(apps),
                        namespaces: split(namespaces),
                        lifetime,
                        inherit_permissions: *inherit_permissions,
                        agent: *agent,
                        faults: *faults,
                    },
                    cli.output,
                )
                .await
            }
            TokenAction::List => commands::token_list(cli.output).await,
            TokenAction::Revoke { name } => commands::token_revoke(name, cli.output).await,
            TokenAction::Rotate { name, grace_hours } => {
                commands::token_rotate(name, *grace_hours, cli.output).await
            }
        },
        Command::Cluster {
            action:
                ClusterAction::Create {
                    bare_metal: _,
                    directory,
                    name,
                    operators,
                    network,
                    faults,
                    ssh_key,
                    ttl,
                    external_signing_key,
                    council_size,
                    yes,
                    machines,
                },
        } => match (
            ssh_key.as_deref().map(std::fs::read).transpose(),
            reliaburger::relish::local_context::root_directory(),
        ) {
            (Err(error), _) => Err(error.into()),
            (_, Err(error)) => Err(error),
            (Ok(ssh_key), Ok(state_root)) => reliaburger::relish::bare_metal::run_create(
                &reliaburger::relish::bare_metal::CreateOptions {
                    directory,
                    cluster: name,
                    machines,
                    operators,
                    network,
                    faults,
                    ssh_key,
                    token_ttl: std::time::Duration::from_secs(ttl),
                    external_signing_key,
                    council_size,
                    root_backup_keys:
                        reliaburger::relish::quickstart::security::root_backup_keys_in(&state_root),
                },
                yes,
                cli.output,
            ),
        },
        Command::Cluster {
            action: ClusterAction::Export { directory, seal_to },
        } => {
            let client = reliaburger::relish::client::BunClient::default_local();
            match reliaburger::relish::cluster_export::export(
                &client,
                &directory,
                seal_to.as_deref(),
            )
            .await
            {
                Ok(report) => reliaburger::relish::output::print_output(&report, cli.output),
                Err(error) => Err(error),
            }
        }
        Command::Cluster {
            action: ClusterAction::Import { directory, key },
        } => {
            let client = reliaburger::relish::client::BunClient::default_local();
            match reliaburger::relish::cluster_export::import(&client, &directory, key.as_deref())
                .await
            {
                Ok(report) => reliaburger::relish::output::print_output(&report, cli.output),
                Err(error) => Err(error),
            }
        }
        Command::Image { action } => match action {
            ImageAction::Download {
                arches,
                dir,
                all,
                channel,
                key,
            } => match reliaburger::relish::image::ChannelTrust::from_key_file(key.as_deref()) {
                Err(error) => Err(error),
                Ok(trust) => {
                    reliaburger::relish::image::download(
                        &channel, &arches, &dir, all, &trust, cli.output,
                    )
                    .await
                }
            },
            ImageAction::Write { image, device, yes } => {
                reliaburger::relish::image::write(&image, &device, yes).and_then(|written| {
                    reliaburger::relish::output::print_output(&written, cli.output)
                })
            }
            ImageAction::Delete { reference } => {
                commands::image_delete(&reference, cli.output).await
            }
            ImageAction::Seed {
                directory,
                ttl,
                ssh_key,
                machines,
            } => match ssh_key.as_deref().map(std::fs::read).transpose() {
                Err(error) => Err(error.into()),
                Ok(ssh_key) => {
                    reliaburger::relish::bare_metal::run_add(
                        &directory,
                        &machines,
                        std::time::Duration::from_secs(ttl),
                        ssh_key,
                        cli.output,
                    )
                    .await
                }
            },
        },
        Command::Machines { action, wait } => match action {
            None => reliaburger::relish::machines::browse(std::time::Duration::from_secs(wait))
                .and_then(|machines| {
                    reliaburger::relish::output::print_output(
                        &reliaburger::relish::machines::MachineList(machines),
                        cli.output,
                    )
                }),
            Some(MachinesAction::Logs { interface, dir }) => {
                let choice = match interface {
                    Some(name) => reliaburger::relish::netboot::InterfaceChoice::Named(name),
                    None => reliaburger::relish::netboot::InterfaceChoice::DefaultRoute,
                };
                reliaburger::relish::netboot::netlog::run_listener(&choice, dir)
                    .await
                    .map_err(Into::into)
            }
            Some(MachinesAction::Claim {
                directory,
                create,
                name,
                operators,
                network,
                faults,
                external_signing_key,
                council_size,
                ssh_key,
                ttl,
                trust_lan,
                yes,
                machines,
            }) => match ssh_key.as_deref().map(std::fs::read).transpose() {
                Err(error) => Err(error.into()),
                Ok(ssh_key) => {
                    reliaburger::relish::machines::run_claim(
                        &reliaburger::relish::machines::ClaimOptions {
                            directory,
                            targets: machines,
                            create: create.then(|| reliaburger::relish::machines::NewCluster {
                                name: name.unwrap_or_default(),
                                operators,
                                network,
                                faults,
                                external_signing_key,
                                council_size: council_size
                                    .unwrap_or(reliaburger::council::CouncilSize::APPLIANCE),
                                yes,
                            }),
                            token_ttl: std::time::Duration::from_secs(ttl),
                            ssh_key,
                            trust_lan,
                        },
                    )
                    .await
                }
            },
        },
        Command::Netboot {
            dir,
            interface,
            address,
            http_port,
            macs,
            duration,
            key,
            reinstall,
            reinstall_again,
            wipe,
            ipxe,
            mode_dhcp_proxy,
            stream_logs,
            trust_key,
        } => {
            let dhcp = if mode_dhcp_proxy {
                reliaburger::relish::netboot::DhcpSetup::ThisMachine
            } else {
                reliaburger::relish::netboot::DhcpSetup::Router
            };
            netboot(
                dir,
                interface,
                address,
                http_port,
                macs,
                duration,
                key,
                reinstall,
                reinstall_again,
                wipe,
                ipxe,
                dhcp,
                stream_logs,
                trust_key,
            )
            .await
        }
        Command::Os { action } => match action {
            OsAction::List { channel, key } => {
                match reliaburger::relish::image::ChannelTrust::from_key_file(key.as_deref()) {
                    Err(error) => Err(error),
                    Ok(trust) => reliaburger::relish::os::list(&channel, &trust, cli.output).await,
                }
            }
            OsAction::Upgrade {
                version,
                channel,
                key,
                allow_downgrade,
            } => match reliaburger::relish::image::ChannelTrust::from_key_file(key.as_deref()) {
                Err(error) => Err(error),
                Ok(trust) => {
                    reliaburger::relish::os::upgrade(
                        version,
                        &channel,
                        &trust,
                        allow_downgrade,
                        cli.output,
                    )
                    .await
                }
            },
            OsAction::Status => reliaburger::relish::os::status(cli.output).await,
            OsAction::Settings { set: None } => reliaburger::relish::os::settings(cli.output).await,
            OsAction::Settings { set: Some(path) } => {
                reliaburger::relish::os::set_settings(&path, cli.output).await
            }
            OsAction::Resume { skip_drain } => {
                reliaburger::relish::os::resume(skip_drain.as_deref(), cli.output).await
            }
            OsAction::Abort => reliaburger::relish::os::abort(cli.output).await,
            OsAction::BootLogs { to, off, nodes } => {
                reliaburger::relish::os::boot_logs(
                    reliaburger::relish::os::BootLogsRequest::from_flags(to, off),
                    &nodes,
                    cli.output,
                )
                .await
            }
            OsAction::SetAside { node, yes } => {
                reliaburger::relish::set_aside::set_aside(
                    reliaburger::relish::set_aside::Record::OsUpdateState,
                    &node,
                    yes,
                    cli.output,
                )
                .await
            }
        },
        Command::JoinToken { action } => match &action {
            JoinTokenAction::List => commands::join_token_list(cli.output).await,
            JoinTokenAction::Revoke { node_id } => {
                commands::join_token_revoke(node_id, cli.output).await
            }
            JoinTokenAction::Create { node_id, ttl } => {
                commands::join_token_create(node_id, *ttl, cli.output).await
            }
        },
        Command::Sign {
            ref action,
            ref image,
            ref key,
        } => match (action, image, key) {
            (Some(SignAction::Keygen { out }), _, _) => commands::sign_keygen(out, cli.output),
            (None, Some(image), Some(key)) => commands::sign(image, key, cli.output).await,
            // clap enforces IMAGE and --key whenever no subcommand is given.
            (None, _, _) => Err(reliaburger::relish::RelishError::InvalidFlag {
                flag: "key".to_string(),
                reason: "relish sign needs IMAGE and --key PATH".to_string(),
            }),
        },
        Command::Dev { action } => match &action {
            DevAction::Create {
                nodes,
                cpus,
                memory,
                runtime,
                name,
                bun,
                relish,
            } => {
                reliaburger::relish::dev::create(
                    name,
                    *nodes,
                    *cpus,
                    memory,
                    runtime,
                    bun.clone(),
                    relish.clone(),
                    cli.output,
                )
                .await
            }
            DevAction::Status { name } => reliaburger::relish::dev::status(name, cli.output).await,
            DevAction::Shell { node } => reliaburger::relish::dev::shell(node).await,
            DevAction::Stop { name } => reliaburger::relish::dev::stop(name, cli.output).await,
            DevAction::Start { name } => reliaburger::relish::dev::start(name, cli.output).await,
            DevAction::Destroy { name } => {
                reliaburger::relish::dev::destroy(name, cli.output).await
            }
            DevAction::Test { filter, recreate } => {
                reliaburger::relish::dev::test(filter.as_deref(), *recreate, cli.output).await
            }
            DevAction::Disk => reliaburger::relish::dev::disk(cli.output).await,
            DevAction::Clean => reliaburger::relish::dev::clean(cli.output).await,
            DevAction::Keygen { out } => reliaburger::relish::dev::keygen(out, cli.output),
            DevAction::SignBinary {
                key,
                external_key,
                out,
                binary,
            } => reliaburger::relish::dev::sign_binary(
                key,
                binary,
                external_key.as_deref(),
                out.as_deref(),
                cli.output,
            ),
            DevAction::CountersignBinary {
                external_key,
                sig,
                out,
                binary,
            } => reliaburger::relish::dev::countersign_binary(
                external_key,
                binary,
                sig.as_deref(),
                out.as_deref(),
                cli.output,
            )
            .map(|_| ()),
        },
        Command::Upgrade { action } => {
            let client = reliaburger::relish::client::BunClient::default_local();
            match action {
                UpgradeAction::Check { url } => {
                    reliaburger::relish::upgrade::check(&client, &url, cli.output).await
                }
                UpgradeAction::Start {
                    version,
                    binary,
                    sig,
                    external_key,
                    parallel,
                    registry,
                    url,
                    node_addresses,
                    allow_downgrade,
                } => {
                    reliaburger::relish::upgrade::start(
                        &client,
                        reliaburger::relish::upgrade::StartArgs {
                            version,
                            binary,
                            sig,
                            external_key,
                            parallel,
                            registry,
                            metadata_url: url,
                            node_addresses,
                            allow_downgrade,
                        },
                        cli.output,
                    )
                    .await
                }
                UpgradeAction::Plan {
                    version,
                    cluster_size,
                    parallel,
                } => {
                    reliaburger::relish::upgrade::plan(
                        &client,
                        &version,
                        cluster_size,
                        parallel,
                        cli.output,
                    )
                    .await
                }
                UpgradeAction::Status => {
                    reliaburger::relish::upgrade::status(&client, cli.output).await
                }
                UpgradeAction::Rollback {
                    version,
                    node_addresses,
                } => {
                    reliaburger::relish::upgrade::rollback(
                        &client,
                        version,
                        node_addresses,
                        cli.output,
                    )
                    .await
                }
                UpgradeAction::Resume => {
                    reliaburger::relish::upgrade::resume(&client, cli.output).await
                }
                UpgradeAction::Abort => {
                    reliaburger::relish::upgrade::abort(&client, cli.output).await
                }
                UpgradeAction::SetAside { node, yes } => {
                    reliaburger::relish::set_aside::set_aside(
                        reliaburger::relish::set_aside::Record::UpgradeMarker,
                        &node,
                        yes,
                        cli.output,
                    )
                    .await
                }
            }
        }
        Command::Manual {
            web,
            port,
            ref chapter,
            ref action,
        } => match action {
            Some(ManualAction::Examples { dir }) => {
                reliaburger::relish::manual::examples(dir, cli.output)
            }
            None if web => reliaburger::relish::manual::web::serve(port).await,
            None => reliaburger::relish::manual::run(chapter.as_deref()).await,
        },
        Command::Source { query } => reliaburger::relish::source::run(query).await,
        Command::Uninstall { yes } => reliaburger::relish::uninstall::run(yes, cli.output)
            .map_err(Into::into)
            .and_then(|report| reliaburger::relish::output::print_output(&report, cli.output)),
        Command::Local {
            action,
            node,
            name,
            yes,
        } => {
            use reliaburger::relish::quickstart::lifecycle::{self, Action};
            let action = match action {
                LocalAction::Status => Action::Status,
                LocalAction::Start => Action::Start,
                LocalAction::Stop => Action::Stop,
                LocalAction::Destroy => Action::Destroy,
            };
            let outcome =
                lifecycle::run_command(action, &name, node.as_deref(), yes, cli.output).await;
            // A cluster that doesn't exist exits 5, as `not_found` does in
            // the agent envelope; any other failure exits 1 (#2577).
            return match outcome {
                Err(error) => {
                    report(&error);
                    ExitCode::from(lifecycle::failure_exit_code(&error))
                }
                outcome => finish_outcome(outcome),
            };
        }
        Command::Setup(options) => {
            let SetupOptions {
                quickstart,
                ssh,
                advertise,
                name,
                nodes,
                api_port,
                ingress_port,
                registry_port,
                development_binaries,
                release_mirror,
                timings,
                profile,
                remove,
                accept_new_host_keys,
                yes,
                ref dir,
                ref release_url,
                ref binary_dir,
            } = *options;
            if remove && let Some(machines) = &ssh {
                use reliaburger::relish::quickstart::{server_removal, ssh::parse_targets};
                let targets = match parse_targets(machines) {
                    Ok(targets) => targets,
                    Err(error) => {
                        return finish(Err(reliaburger::relish::RelishError::SetupRemove(
                            format!("{error:#}"),
                        )));
                    }
                };
                return finish_outcome(
                    server_removal::run(server_removal::Options {
                        name: name.unwrap_or_else(|| "servers".into()),
                        targets,
                        confirmed: yes,
                        accept_new_host_keys,
                        output: cli.output,
                    })
                    .await,
                );
            }
            if let Some(machines) = ssh {
                use reliaburger::relish::quickstart::server_runner;
                return finish_outcome(
                    server_runner::run_command(server_runner::Request {
                        machines,
                        advertise: advertise.into_iter().collect(),
                        name: name.unwrap_or_else(|| "servers".into()),
                        api_port: api_port.unwrap_or(19117),
                        ingress_port: ingress_port.unwrap_or(18080),
                        development_binaries,
                        release_mirror,
                        profile: profile.into(),
                        accept_new_host_keys,
                        output: cli.output,
                    })
                    .await,
                );
            } else if quickstart {
                reliaburger::relish::quickstart::runner::run(
                    reliaburger::relish::quickstart::runner::Options {
                        name: name.unwrap_or_else(|| "laptop".into()),
                        nodes: nodes.unwrap_or(3),
                        api_port: api_port.unwrap_or(19117),
                        ingress_port: ingress_port.unwrap_or(18080),
                        registry_port: registry_port.unwrap_or(15050),
                        development_binaries,
                        release_mirror,
                        timings,
                        profile: profile.into(),
                        output: cli.output,
                    },
                )
                .await
                .map_err(|error| reliaburger::relish::RelishError::InitFailed(format!("{error:#}")))
            } else {
                reliaburger::relish::setup::run(reliaburger::relish::setup::SetupOptions {
                    yes,
                    dir: dir.clone(),
                    release_url: release_url.clone(),
                    binary_dir: binary_dir.clone(),
                })
                .await
            }
        }
        Command::Gym { action } => {
            use reliaburger::relish::gym;
            return match action {
                GymAction::Run(options) => {
                    let GymRunOptions {
                        namespace,
                        solver,
                        scenarios,
                        runs,
                        timeout,
                        out,
                        image,
                        yes,
                        confirm_namespace,
                    } = *options;
                    finish_outcome(
                        gym::run(gym::RunArgs {
                            namespace,
                            solver,
                            scenarios,
                            runs,
                            timeout,
                            out,
                            image,
                            yes,
                            confirm_namespace,
                            output: cli.output,
                        })
                        .await,
                    )
                }
                GymAction::List => finish_outcome(
                    gym::list(cli.output).map(|()| reliaburger::relish::CommandOutcome::Clean),
                ),
                GymAction::Record { log, args } => {
                    finish_outcome(gym::record_call(log, args).await)
                }
                GymAction::Baseline => finish_outcome(
                    gym::baseline()
                        .await
                        .map(|()| reliaburger::relish::CommandOutcome::Clean),
                ),
            };
        }
        Command::Test(options) => {
            let TestOptions {
                filter,
                parallel,
                timeout,
                chaos,
                yes,
                profile,
                namespace,
            } = *options;
            // `relish test` reports pass/fail through its exit code, so it
            // bypasses the plain `finish` and maps a CommandOutcome instead.
            return finish_outcome(
                reliaburger::relish::test_cmd::run(reliaburger::relish::test_cmd::TestArgs {
                    filter,
                    parallel,
                    timeout,
                    chaos,
                    yes,
                    profile,
                    namespace,
                    output: cli.output,
                })
                .await,
            );
        }
        Command::Bench(options) => {
            let BenchOptions {
                scenario,
                seconds,
                concurrency,
                cpu_request,
                image,
                exec,
                namespace,
                report,
                quick,
                compare,
                tolerance,
                capacity,
                disruptive,
                yes,
            } = *options;
            if let Some(scenario) = scenario {
                return finish_outcome(
                    reliaburger::relish::bench_jobs::run(
                        reliaburger::relish::bench_jobs::JobBenchArgs {
                            scenario,
                            seconds,
                            concurrency,
                            cpu_request,
                            image,
                            exec,
                            namespace,
                            report,
                            compare,
                            tolerance_percent: tolerance,
                            output: cli.output,
                        },
                    )
                    .await,
                );
            }
            return finish_outcome(
                reliaburger::relish::bench_cmd::run(reliaburger::relish::bench_cmd::BenchArgs {
                    quick,
                    compare,
                    capacity,
                    disruptive,
                    yes,
                    output: cli.output,
                })
                .await,
            );
        }
        Command::Verify(args) => {
            return finish_outcome(
                reliaburger::relish::agent::verify::run_human(&args, cli.output).await,
            );
        }
        Command::Wtf(options) => {
            let WtfOptions {
                app,
                watch,
                interval,
                short,
                explain,
            } = *options;
            use reliaburger::relish::wtf_cmd::WtfView;
            let view = match (short, explain) {
                (true, _) => WtfView::Short,
                (_, true) => WtfView::Explain,
                _ => WtfView::Table,
            };
            return finish_outcome(
                reliaburger::relish::wtf_cmd::run(reliaburger::relish::wtf_cmd::WtfArgs {
                    app,
                    watch,
                    interval: std::time::Duration::from_secs(interval),
                    output: cli.output,
                    view,
                })
                .await,
            );
        }
        Command::Path(options) => {
            let PathOptions {
                source,
                namespace,
                to,
                to_namespace,
                port,
                count,
            } = *options;
            return finish_outcome(
                reliaburger::relish::path_cmd::run(reliaburger::relish::path_cmd::PathArgs {
                    source,
                    source_namespace: namespace,
                    destination: to,
                    destination_namespace: to_namespace,
                    port,
                    count,
                    output: cli.output,
                })
                .await,
            );
        }
        // Handled before the endpoint check above, so an invalid endpoint
        // still answers with an envelope; this arm only keeps the match whole.
        Command::Agent(options) => return run_agent(&options, None).await,
        Command::Mcp(options) => reliaburger::relish::mcp::run(&options).await,
    };

    finish(result)
}

/// Map a diagnostic command's outcome to a process exit code.
///
/// A `RelishError` is a tool failure (exit 1). A `CommandOutcome` is the tool
/// succeeding and *reporting*: clean (0), problems found (1) or warnings (3).
fn finish_outcome(
    result: Result<reliaburger::relish::CommandOutcome, reliaburger::relish::RelishError>,
) -> ExitCode {
    match result {
        Ok(outcome) => ExitCode::from(outcome.exit_code()),
        Err(e) => {
            report(&e);
            ExitCode::FAILURE
        }
    }
}

/// Why `command` can't honour `output`, when it can't.
///
/// `--output` is global, so clap accepts it everywhere. Every command prints
/// JSON and YAML except the interactive ones, which would otherwise ignore
/// `-o json` and hand a script a screen it can't parse, so they refuse.
fn output_refusal(command: &Command, output: OutputFormat) -> Option<String> {
    let format = match output {
        OutputFormat::Human => return None,
        OutputFormat::Json => "json",
        OutputFormat::Yaml => "yaml",
    };
    match output_support(command) {
        OutputSupport::Structured => None,
        OutputSupport::Interactive => Some(format!(
            "this command is interactive, so it has no {format} output; drop --output (or -o)"
        )),
    }
}

/// What a command can print when asked for `--output json` or `yaml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputSupport {
    /// It prints JSON and YAML when asked.
    Structured,
    /// It takes over the terminal or a browser, or asks its questions as it
    /// goes, so there's no result to print as data.
    Interactive,
}

/// Whether `command` prints JSON and YAML when asked. Every command is
/// listed, so a new one has to decide, and
/// `every_command_prints_json_unless_listed_as_an_exception` holds the
/// exceptions to a written list.
fn output_support(command: &Command) -> OutputSupport {
    use OutputSupport::{Interactive, Structured};
    match command {
        // `manual examples` writes files; the rest is the reader, or the
        // browser with `--web`.
        Command::Manual {
            action: Some(ManualAction::Examples { .. }),
            ..
        } => Structured,
        Command::Dev {
            action: DevAction::Shell { .. },
        } => Interactive,
        // `--quickstart` and `--ssh` never ask anything, so an agent can run
        // them and quote what they built; the guided setup asks as it goes.
        Command::Setup(options) if options.quickstart || options.ssh.is_some() => Structured,
        // A claim waits for a person to compare each machine's claim key
        // with its console; netboot serves installs until it's stopped.
        Command::Machines {
            action: Some(MachinesAction::Claim { .. } | MachinesAction::Logs { .. }),
            ..
        }
        | Command::Netboot { .. } => Interactive,
        Command::Tui
        | Command::Dashboard { .. }
        | Command::Manual { .. }
        | Command::Source { .. }
        | Command::Setup(_) => Interactive,
        // Agent commands print only JSON, so `-o` is accepted and ignored:
        // refusing it would fail an agent over a flag that can't change
        // anything.
        Command::Agent(_) => Structured,
        // MCP is JSON-RPC whatever `-o` says, as `agent` is JSON.
        Command::Mcp(_) => Structured,
        Command::Apply { .. }
        | Command::Council { .. }
        | Command::Images { .. }
        | Command::Volumes { .. }
        | Command::Batch { .. }
        | Command::Gitops { .. }
        | Command::Acme { .. }
        | Command::Policy { .. }
        | Command::Addresses { .. }
        | Command::Move { .. }
        | Command::Lease { .. }
        | Command::Proposal { .. }
        | Command::Undo { .. }
        | Command::Token { .. }
        | Command::Upgrade { .. }
        | Command::Verify(_)
        | Command::Status { .. }
        | Command::Apps { .. }
        | Command::Top
        | Command::Metrics(_)
        | Command::Nodes { .. }
        | Command::DecommissionNode { .. }
        | Command::Cordon { .. }
        | Command::Drain { .. }
        | Command::Uncordon { .. }
        | Command::Resolve { .. }
        | Command::Audit(_)
        | Command::Events(_)
        | Command::Timeline(_)
        | Command::Deploy { .. }
        | Command::CancelDeploy { .. }
        | Command::History { .. }
        | Command::Jobs { .. }
        | Command::BatchStatus { .. }
        | Command::Test(_)
        | Command::Gym { .. }
        | Command::Bench(_)
        | Command::Wtf(_)
        | Command::Path(_)
        | Command::Logs(_)
        | Command::Inspect { .. }
        | Command::Routes
        | Command::Fault { .. }
        | Command::Rollback { .. }
        | Command::Lint { .. }
        | Command::Local { .. }
        | Command::LogsExport { .. }
        | Command::LogsSearch { .. }
        | Command::Exec { .. }
        | Command::PortForward { .. }
        | Command::Stop { .. }
        | Command::Scale { .. }
        | Command::Set { .. }
        | Command::Delete { .. }
        | Command::Release { .. }
        | Command::Init(_)
        | Command::Join(_)
        | Command::Snapshot { .. }
        | Command::Compile { .. }
        | Command::Diff { .. }
        | Command::Fmt { .. }
        | Command::Build { .. }
        | Command::Run(_)
        | Command::Secret { .. }
        | Command::Ca { .. }
        | Command::Identity { .. }
        | Command::JoinToken { .. }
        | Command::Sign { .. }
        | Command::Dev { .. }
        | Command::Uninstall { .. }
        | Command::Cluster { .. }
        | Command::Image { .. }
        | Command::Machines { .. }
        | Command::Os { .. } => Structured,
        #[cfg(feature = "kubernetes")]
        Command::Import { .. } | Command::Export { .. } => Structured,
    }
}

/// What `relish` does when clap rejects the command line.
///
/// For `relish agent` the answer is still an envelope on stdout, with the
/// `usage` code and exit 2, because an agent parses stdout and nothing else.
/// Help (`--help`) and `--version` print as usual. Everything else gets
/// clap's own message on stderr and clap's exit code. An unknown command
/// is never answered with a mutating one (#1093).
fn parse_failure(mut error: clap::Error) -> ExitCode {
    use clap::error::ErrorKind;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let is_help = matches!(
        error.kind(),
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
    );
    let lead = reliaburger::relish::unknown_command::keep_read_only_suggestions(&mut error, &args);
    if is_help || !reliaburger::relish::agent::invoked(&args) {
        error.exit();
    }
    let rendered = reliaburger::relish::agent::usage_failure(
        &args,
        &error.render().to_string(),
        lead.as_deref(),
    );
    print_agent(rendered)
}

/// Run a `relish agent` command. `endpoint_error` is why `--endpoint` or
/// `RELIABURGER_ENDPOINT` was refused, when it was.
async fn run_agent(
    options: &reliaburger::relish::agent::AgentOptions,
    endpoint_error: Option<reliaburger::relish::client::EndpointError>,
) -> ExitCode {
    use reliaburger::relish::agent;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rerun = agent::rerun_command(&args);
    let rendered = match endpoint_error {
        Some(reason) => agent::failure(
            options.command.name(),
            agent::AgentError::new(agent::ErrorCode::Usage, reason.to_string())
                .with_hint("pass an https:// endpoint, or http:// to a loopback address"),
            options.max_bytes(),
            &rerun,
        ),
        None => agent::run(options, &rerun).await,
    };
    print_agent(rendered)
}

/// Print an agent command's envelope and end with its exit code.
fn print_agent(rendered: reliaburger::relish::agent::Rendered) -> ExitCode {
    use std::io::Write;
    // A reader that hung up (a closed pipe) can't be told anything more;
    // the exit code still says how the command went.
    let _ = std::io::stdout().lock().write_all(rendered.json.as_bytes());
    ExitCode::from(rendered.exit.code())
}

fn finish(result: Result<(), reliaburger::relish::RelishError>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            report(&e);
            ExitCode::FAILURE
        }
    }
}

/// Print a command's error, with what to do when the agent it needed was out
/// of reach on a cluster `relish setup --ssh` built: there, the usual cause is
/// a firewall between this machine and port 9117, not a stopped Bun. A name
/// that doesn't resolve or a certificate relish doesn't trust has its own fix
/// in the error, and the firewall advice would only mislead.
fn report(error: &reliaburger::relish::RelishError) {
    use reliaburger::relish::{RelishError, UnreachableCause};
    eprintln!("error: {error}");
    // A 401 while RELIABURGER_* variables override the saved context is
    // most often a shell still set up for another cluster (#2595).
    if matches!(error, RelishError::ApiError { status: 401, .. })
        && let Some(hint) = reliaburger::relish::client::auth_failure_hint()
    {
        eprintln!("{hint}");
    }
    if matches!(
        error,
        RelishError::AgentUnreachable {
            cause: UnreachableCause::Refused | UnreachableCause::TimedOut,
            ..
        } | RelishError::NoEndpointAnswered { .. }
    ) && !reliaburger::relish::client::endpoint_overridden()
        && let Some(hint) = reliaburger::relish::quickstart::server_runner::unreachable_hint()
    {
        eprintln!("{hint}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    struct ParsedCli {
        command: Command,
        output: OutputFormat,
        token: Option<String>,
    }

    /// What relish answers to the command line `line` (without `relish`):
    /// clap's rendered error after the read-only filter, and the hint lead.
    fn answer_unknown(line: &str) -> (String, Option<String>) {
        use reliaburger::relish::unknown_command::keep_read_only_suggestions;
        let args: Vec<String> = line.split_whitespace().map(String::from).collect();
        let mut error =
            match Cli::try_parse_from(std::iter::once("relish".to_string()).chain(args.clone())) {
                Ok(_) => panic!("{line} parsed"),
                Err(error) => error,
            };
        let lead = keep_read_only_suggestions(&mut error, &args);
        (error.render().to_string(), lead)
    }

    /// Every top-level command that changes the cluster or local files.
    const MUTATING: &[&str] = &[
        "apply",
        "move",
        "proposal",
        "undo",
        "exec",
        // Changes nothing, but opens a way into an instance with exec's
        // authority, so an unknown command must never be answered with it.
        "port-forward",
        "stop",
        "scale",
        "set",
        "delete",
        "release",
        "init",
        "decommission-node",
        "cordon",
        "drain",
        "uncordon",
        "council",
        "join",
        "fault",
        "snapshot",
        "deploy",
        "cancel-deploy",
        "rollback",
        "fmt",
        "import",
        "images",
        // `volumes` lists, but `volumes delete` removes data for good.
        "volumes",
        "build",
        "batch",
        "run",
        "secret",
        "gitops",
        "acme",
        "addresses",
        "policy",
        "lease",
        "ca",
        "token",
        "join-token",
        "sign",
        "dev",
        "upgrade",
        "uninstall",
        "local",
        "setup",
        "test",
        "gym",
        "bench",
        // The appliance commands: each changes keys, disks or nodes, or
        // serves the network, beside any listing it does.
        "identity",
        "cluster",
        "image",
        "machines",
        "netboot",
        "os",
    ];

    /// `deploys` is closest to `deploy`, a write, and `depoly` to `deploy`
    /// too. (`apps` was, before it became a command of its own, #1093.)
    /// `deploys` now gets the read-only command for what it meant (#2828).
    #[test]
    fn a_word_closest_to_a_write_never_suggests_a_mutating_command() {
        for line in ["deploys", "deploys show", "-o json deploys"] {
            let (text, lead) = answer_unknown(line);
            for mutating in MUTATING {
                assert!(!text.contains(&format!("'{mutating}'")), "{line}: {text}");
            }
            assert!(text.contains("`relish timeline`"), "{line}: {text}");
            assert_eq!(
                lead.as_deref(),
                Some("did you mean relish timeline (what changed, deploys included)?")
            );
        }
        let (text, lead) = answer_unknown("depoly");
        assert!(!text.contains("'deploy'"), "{text}");
        assert_eq!(lead.as_deref(), Some("start with relish status;"));
    }

    /// The commands a small model invented in the agent benchmark (#1679)
    /// each get the exact command that does what it meant (#2828). clap
    /// sent `faults` to `audit` and `versions` to `verify`.
    #[test]
    fn a_guessed_command_gets_the_exact_command() {
        for (line, run) in [
            (
                "get app reports -n default -o yaml",
                "relish agent spec reports",
            ),
            ("get app web", "relish agent spec web"),
            ("app show billing", "relish apps billing"),
            ("node gym-1", "relish nodes"),
            ("versions", "relish nodes"),
            ("faults", "relish fault list"),
            (
                "explain --placement ledger",
                "relish agent explain --placement ledger",
            ),
            ("explain node-dead", "relish agent explain node-dead"),
            ("agent apps", "relish apps -o json"),
            ("agent apps web", "relish apps web -o json"),
            ("agent nodes", "relish nodes -o json"),
            ("agent status", "relish agent context"),
            ("agent deploys web", "relish agent timeline --app web"),
        ] {
            let (text, lead) = answer_unknown(line);
            let lead = lead.unwrap_or_else(|| panic!("{line}: {text}"));
            assert!(
                lead.starts_with(&format!("did you mean {run} (")),
                "{line}: {lead}"
            );
            assert!(text.contains(&format!("`{run}`")), "{line}: {text}");
            assert!(
                !text.contains("'audit'") && !text.contains("'verify'"),
                "{line}: {text}"
            );
        }
    }

    #[test]
    fn a_typo_of_a_read_only_command_still_suggests_it() {
        let (text, lead) = answer_unknown("statsu");
        assert!(
            text.contains("a similar subcommand exists: 'status'"),
            "{text}"
        );
        assert_eq!(lead.as_deref(), Some("did you mean relish status?"));
    }

    #[test]
    fn a_typo_of_a_mutating_command_suggests_nothing_mutating() {
        for line in ["aply", "deplyo", "rollbak", "delte"] {
            let (text, _) = answer_unknown(line);
            for mutating in MUTATING {
                assert!(!text.contains(&format!("'{mutating}'")), "{line}: {text}");
            }
        }
    }

    #[test]
    fn an_unknown_agent_command_gets_a_usage_envelope_with_a_read_only_hint() {
        use reliaburger::relish::agent::usage_failure;
        for (line, lead) in [
            (
                "agent apps",
                "did you mean relish apps -o json (every app)?",
            ),
            ("agent contxt", "did you mean relish agent context?"),
            ("-o json agent contxt", "did you mean relish agent context?"),
            ("agent reprt", "start with relish agent context;"),
        ] {
            let (text, got) = answer_unknown(line);
            assert_eq!(got.as_deref(), Some(lead), "{line}: {text}");
            let args: Vec<String> = line.split_whitespace().map(String::from).collect();
            let rendered = usage_failure(&args, &text, got.as_deref());
            assert_eq!(rendered.exit.code(), 2);
            let value: serde_json::Value = serde_json::from_str(&rendered.json).unwrap();
            assert_eq!(value["error"]["code"], "usage");
            let hint = value["error"]["hint"].as_str().unwrap();
            assert!(hint.starts_with(lead), "{hint}");
            assert!(
                !text.contains("'report'") && !text.contains("'patch'"),
                "{text}"
            );
        }
    }

    #[test]
    fn the_read_only_lists_name_real_commands_and_no_mutating_one() {
        use reliaburger::relish::unknown_command::{READ_ONLY_AGENT_COMMANDS, READ_ONLY_COMMANDS};
        let cli = <Cli as clap::CommandFactory>::command();
        let top: Vec<&str> = cli.get_subcommands().map(|c| c.get_name()).collect();
        for name in READ_ONLY_COMMANDS {
            assert!(
                *name == "help" || top.contains(name),
                "{name} isn't a command"
            );
            assert!(!MUTATING.contains(name), "{name} is mutating");
        }
        // Every command is classified, so a new one makes this fail until
        // someone decides which list it belongs in.
        for name in &top {
            assert!(
                READ_ONLY_COMMANDS.contains(name)
                    || MUTATING.contains(name)
                    || ["tui", "dashboard", "logs-export", "export", "source", "mcp"]
                        .contains(name),
                "classify {name} as read-only or mutating"
            );
        }
        let agent = cli.find_subcommand("agent").unwrap();
        let agent: Vec<&str> = agent.get_subcommands().map(|c| c.get_name()).collect();
        for name in READ_ONLY_AGENT_COMMANDS {
            assert!(
                *name == "help" || agent.contains(name),
                "agent {name} isn't a command"
            );
        }
        for name in ["report", "patch", "setup", "lease"] {
            assert!(!READ_ONLY_AGENT_COMMANDS.contains(&name));
        }
    }

    fn parse(args: &[&str]) -> Result<ParsedCli, clap::Error> {
        Cli::try_parse_from(args).map(|cli| ParsedCli {
            command: cli.command.expect("test supplies a subcommand"),
            output: cli.output,
            token: cli.token,
        })
    }

    #[test]
    fn an_empty_channel_is_refused_at_parse_time() {
        // `--channel "$channel"` with the variable unset (#2604) printed
        // "error: : builder error" once the request was built.
        for args in [
            &["relish", "os", "upgrade", "--channel", ""][..],
            &["relish", "os", "list", "--channel", " "],
            &["relish", "image", "download", "--channel", ""],
        ] {
            let error = match Cli::try_parse_from(args) {
                Err(error) => error.to_string(),
                Ok(_) => panic!("{args:?} parsed"),
            };
            assert!(error.contains("--channel"), "{error}");
        }
        assert!(Cli::try_parse_from(["relish", "os", "upgrade"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "relish",
                "os",
                "upgrade",
                "--channel",
                "http://192.168.105.2:8000/os-channel/os-channel.json"
            ])
            .is_ok()
        );
        // URL syntax is the HTTP client's to judge: the manual's snippets
        // pass `--channel "$channel"`, which the doc-snippet test parses as is.
        assert!(Cli::try_parse_from(["relish", "os", "list", "--channel", "$channel"]).is_ok());
    }

    #[test]
    fn common_job_commands_accept_singletons_schedules_and_explicit_replay() {
        assert!(
            Cli::try_parse_from([
                "relish",
                "run",
                "--batch",
                "single",
                "--exec",
                "/bin/true",
                "--schedule",
                "* * * * *"
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["relish", "jobs", "--definitions"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "relish",
                "batch",
                "replay",
                "1",
                "--node",
                "lost",
                "--grant-digest",
                "digest",
                "--acknowledge-side-effects"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "relish",
                "batch",
                "replay",
                "1",
                "--node",
                "lost",
                "--grant-digest",
                "digest"
            ])
            .is_err()
        );
    }

    /// The concept budget (#1681): resource kinds, commands and flags an
    /// agent has to learn, held to `docs/testing/concept-budget.json`.
    /// `relish agent guide`'s byte budget has its own test,
    /// `the_agent_chapter_fits_the_guides_default_budget`.
    #[test]
    fn the_concept_counts_match_their_budget() {
        use clap::CommandFactory;
        use reliaburger::relish::concept_budget::{
            BUDGET_FILE, ConceptBudget, ConceptCounts, count_commands, struct_field_names,
        };

        let kinds = struct_field_names::<reliaburger::config::Config>().unwrap();
        let measured = ConceptCounts {
            resource_kinds: kinds.len(),
            commands: count_commands(&Cli::command()),
        };
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(BUDGET_FILE);
        let budget = ConceptBudget::parse(&std::fs::read_to_string(&path).unwrap())
            .unwrap_or_else(|e| panic!("{BUDGET_FILE}: {e}"));
        let problems = budget.compare(&measured);
        assert!(
            problems.is_empty(),
            "the concept budget moved (kinds: {}; {} commands, {} hidden; {} flags, {} distinct):\n{}",
            kinds.join(", "),
            measured.commands.commands,
            measured.commands.hidden_commands,
            measured.commands.flags,
            measured.commands.distinct_flags,
            problems.join("\n")
        );
    }

    /// The manual reference's command list is rendered from `Cli`. With
    /// `RELIABURGER_UPDATE_REFERENCE` set (`make reference-commands`), this
    /// test rewrites the region instead of checking it.
    // Import and export only exist with the default `kubernetes` feature, so
    // the reference describes that build.
    #[cfg(feature = "kubernetes")]
    #[test]
    fn reference_command_list_matches_the_cli() {
        use clap::CommandFactory;
        use reliaburger::relish::command_reference::{
            Availability, GROUPS, REFERENCE_CHAPTER, REGENERATE_COMMAND, render, replace_region,
        };
        use reliaburger::relish::released_cli::ReleasedCli;

        let repository = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let reference_path = repository.join(REFERENCE_CHAPTER);
        let reference = std::fs::read_to_string(&reference_path).unwrap();
        // Commands the installer's release lacks are labelled with this
        // build's version (0.2.0-dev labels them "0.2.0").
        let released = ReleasedCli::parse(
            &std::fs::read_to_string(repository.join("scripts/release/released-cli.tsv")).unwrap(),
        )
        .unwrap();
        let upcoming = env!("CARGO_PKG_VERSION").split('-').next().unwrap();
        let availability = Availability {
            released: &released,
            label: released.unreleased_label(upcoming),
        };
        let section =
            render(&Cli::command(), GROUPS, Some(&availability)).unwrap_or_else(|e| panic!("{e}"));
        let updated = replace_region(&reference, &section).unwrap_or_else(|e| panic!("{e}"));

        if std::env::var_os("RELIABURGER_UPDATE_REFERENCE").is_some() {
            std::fs::write(&reference_path, &updated).unwrap();
            return;
        }
        assert!(
            updated == reference,
            "{REFERENCE_CHAPTER}'s relish command list is out of date; run `{REGENERATE_COMMAND}`"
        );
    }

    #[test]
    fn identity_rotate_signing_key_parses_and_takes_no_arguments() {
        let cli = Cli::try_parse_from(["relish", "identity", "rotate-signing-key"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Identity {
                action: IdentityAction::RotateSigningKey
            })
        ));
        assert!(Cli::try_parse_from(["relish", "identity", "rotate-signing-key", "now"]).is_err());
    }

    #[test]
    fn ca_backup_rewraps_from_an_existing_backup_and_never_reads_a_node() {
        let cli = Cli::try_parse_from([
            "relish", "ca", "backup", "--from", "old.age", "--out", "new.age",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Ca {
                action: CaAction::Backup {
                    recipient: None,
                    new_passphrase_file: None,
                    passphrase_file: None,
                    identity: None,
                    ref from,
                    ..
                }
            }) if from == std::path::Path::new("old.age")
        ));
        // There's no node directory to read from any more.
        assert!(Cli::try_parse_from(["relish", "ca", "backup", "--out", "new.age"]).is_err());
        assert!(
            Cli::try_parse_from([
                "relish",
                "ca",
                "backup",
                "--from",
                "old.age",
                "--out",
                "new.age",
                "--dir",
                "/etc/reliaburger",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "relish",
                "ca",
                "backup",
                "--from",
                "old.age",
                "--out",
                "new.age",
                "--recipient",
                "age1example",
                "--new-passphrase-file",
                "p",
            ])
            .is_err()
        );
    }

    #[test]
    fn init_takes_where_the_root_backup_goes_and_its_seal() {
        let cli = Cli::try_parse_from([
            "relish",
            "init",
            "--root-backup",
            "/media/usb/root.age",
            "--passphrase-file",
            "p",
        ])
        .unwrap();
        let Some(Command::Init(options)) = cli.command else {
            panic!("not init")
        };
        assert_eq!(
            options.root_backup.as_deref(),
            Some(std::path::Path::new("/media/usb/root.age"))
        );
        assert!(
            Cli::try_parse_from([
                "relish",
                "init",
                "--recipient",
                "age1example",
                "--passphrase-file",
                "p",
            ])
            .is_err()
        );
    }

    #[test]
    fn ca_rotate_needs_a_root_backup_unless_finalising() {
        assert!(
            Cli::try_parse_from(["relish", "ca", "rotate", "--role", "node"]).is_err(),
            "a rotation is signed with the root backup"
        );
        assert!(
            Cli::try_parse_from(["relish", "ca", "rotate", "--role", "root", "--finalize"])
                .is_err(),
            "the root isn't an intermediate"
        );
        let cli = Cli::try_parse_from([
            "relish",
            "ca",
            "rotate",
            "--role",
            "workload",
            "--root-backup",
            "root.age",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Ca {
                action: CaAction::Rotate {
                    role: CaRotationRole::Workload,
                    root_backup: Some(_),
                    finalize: false,
                    ..
                }
            })
        ));
        let cli = Cli::try_parse_from(["relish", "ca", "rotate", "--role", "node", "--finalize"])
            .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Ca {
                action: CaAction::Rotate {
                    role: CaRotationRole::Node,
                    root_backup: None,
                    finalize: true,
                    ..
                }
            })
        ));
        assert!(
            Cli::try_parse_from([
                "relish",
                "ca",
                "rotate",
                "--role",
                "node",
                "--finalize",
                "--root-backup",
                "root.age",
            ])
            .is_err(),
            "finalising signs nothing"
        );
    }

    #[test]
    fn ca_verify_needs_the_clusters_fingerprint() {
        assert!(Cli::try_parse_from(["relish", "ca", "verify", "root.age"]).is_err());
        let cli = Cli::try_parse_from([
            "relish",
            "ca",
            "verify",
            "root.age",
            "--fingerprint",
            "sha256:abc",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Ca {
                action: CaAction::Verify { ref fingerprint, .. }
            }) if fingerprint == "sha256:abc"
        ));
    }

    #[test]
    fn secret_pubkey_asks_the_cluster_unless_given_an_init_directory() {
        let cli = Cli::try_parse_from(["relish", "secret", "pubkey"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Secret {
                action: SecretAction::Pubkey {
                    dir: None,
                    namespace: None
                }
            })
        ));
        let cli = Cli::try_parse_from(["relish", "secret", "pubkey", "cluster"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Secret {
                action: SecretAction::Pubkey { dir: Some(ref dir), namespace: None }
            }) if dir == std::path::Path::new("cluster")
        ));
    }

    #[test]
    fn appliance_clusters_default_to_five_council_voters() {
        use reliaburger::council::CouncilSize;
        let create = |extra: &[&str]| {
            let mut args = vec![
                "relish",
                "cluster",
                "create",
                "--bare-metal",
                "lab",
                "--name",
                "lab",
                "--operator",
                "10.42.0.1",
            ];
            args.extend_from_slice(extra);
            args.push("d8:9e:f3:00:00:01@10.42.0.11");
            Cli::try_parse_from(args).map(|cli| match cli.command {
                Some(Command::Cluster {
                    action: ClusterAction::Create { council_size, .. },
                }) => council_size,
                _ => panic!("not cluster create"),
            })
        };
        assert_eq!(create(&[]).unwrap(), CouncilSize::APPLIANCE);
        assert_eq!(create(&["--council-size", "3"]).unwrap().get(), 3);
        for bad in ["4", "0", "9", "five"] {
            let error = create(&["--council-size", bad]).err().unwrap().to_string();
            assert!(error.contains("--council-size"), "{bad}: {error}");
        }
        let even = create(&["--council-size", "4"]).err().unwrap().to_string();
        assert!(even.contains("pick an odd size from 1 to 7"), "{even}");

        let claim = |extra: &[&str]| {
            let mut args = vec!["relish", "machines", "claim", "lab"];
            args.extend_from_slice(extra);
            args.push("10.42.0.11");
            Cli::try_parse_from(args).map(|cli| match cli.command {
                Some(Command::Machines {
                    action: Some(MachinesAction::Claim { council_size, .. }),
                    ..
                }) => council_size,
                _ => panic!("not machines claim"),
            })
        };
        let new = ["--create", "--name", "lab", "--operator", "10.42.0.1"];
        assert_eq!(claim(&new).unwrap(), None, "the default is applied later");
        let mut sized = new.to_vec();
        sized.extend(["--council-size", "7"]);
        assert_eq!(claim(&sized).unwrap().map(CouncilSize::get), Some(7));
        let mut even = new.to_vec();
        even.extend(["--council-size", "6"]);
        assert!(claim(&even).is_err());
        assert!(
            claim(&["--council-size", "5"]).is_err(),
            "a council size only means something with --create"
        );
    }

    #[test]
    fn yes_skips_the_master_key_backup_question_and_needs_create_on_a_claim() {
        let create = |extra: &[&str]| {
            let mut args = vec![
                "relish",
                "cluster",
                "create",
                "--bare-metal",
                "lab",
                "--name",
                "lab",
                "--operator",
                "10.42.0.1",
            ];
            args.extend_from_slice(extra);
            args.push("d8:9e:f3:00:00:01@10.42.0.11");
            match Cli::try_parse_from(args).unwrap().command {
                Some(Command::Cluster {
                    action: ClusterAction::Create { yes, .. },
                }) => yes,
                _ => panic!("not cluster create"),
            }
        };
        assert!(!create(&[]));
        assert!(create(&["--yes"]));

        let claim = |extra: &[&str]| {
            let mut args = vec!["relish", "machines", "claim", "lab"];
            args.extend_from_slice(extra);
            args.push("10.42.0.11");
            Cli::try_parse_from(args).map(|cli| match cli.command {
                Some(Command::Machines {
                    action: Some(MachinesAction::Claim { yes, .. }),
                    ..
                }) => yes,
                _ => panic!("not machines claim"),
            })
        };
        let new = ["--create", "--name", "lab", "--operator", "10.42.0.1"];
        assert!(!claim(&new).unwrap());
        let mut confirmed = new.to_vec();
        confirmed.push("--yes");
        assert!(claim(&confirmed).unwrap());
        assert!(
            claim(&["--yes"]).is_err(),
            "--yes only answers the backup question --create asks"
        );
    }

    #[test]
    fn image_download_takes_every_architecture_unless_arch_is_repeated() {
        use reliaburger::relish::netboot::Arch;
        let arches = |args: &[&str]| match Cli::try_parse_from(args).unwrap().command {
            Some(Command::Image {
                action: ImageAction::Download { arches, .. },
            }) => arches,
            _ => panic!("not image download"),
        };
        assert!(arches(&["relish", "image", "download"]).is_empty());
        assert_eq!(
            arches(&[
                "relish", "image", "download", "--arch", "x86_64", "--arch", "aarch64"
            ]),
            [Arch::X86_64, Arch::Arm64]
        );
        assert!(
            Cli::try_parse_from(["relish", "image", "download", "--arch", "x86_64,aarch64"])
                .is_err()
        );
    }

    #[test]
    fn image_download_and_os_list_take_a_lab_key_but_default_to_the_release_keys() {
        let download = |args: &[&str]| match parse(args).unwrap().command {
            Command::Image {
                action: ImageAction::Download { key, .. },
            } => key,
            _ => panic!("not image download"),
        };
        assert_eq!(download(&["relish", "image", "download"]), None);
        assert_eq!(
            download(&["relish", "image", "download", "--key", "lab.pem"]),
            Some(PathBuf::from("lab.pem"))
        );
        let list = |args: &[&str]| match parse(args).unwrap().command {
            Command::Os {
                action: OsAction::List { key, .. },
            } => key,
            _ => panic!("not os list"),
        };
        assert_eq!(list(&["relish", "os", "list"]), None);
        assert_eq!(
            list(&["relish", "os", "list", "--key", "lab.pem"]),
            Some(PathBuf::from("lab.pem"))
        );
    }

    /// Both set-asides name their node, and neither takes a path: the
    /// node moves only its own marker or saved state.
    #[test]
    fn set_aside_names_a_node_and_takes_no_path() {
        match parse(&["relish", "upgrade", "set-aside", "--node", "w1"])
            .unwrap()
            .command
        {
            Command::Upgrade {
                action: UpgradeAction::SetAside { node, yes },
            } => assert_eq!((node.as_str(), yes), ("w1", false)),
            _ => panic!("not upgrade set-aside"),
        }
        match parse(&["relish", "os", "set-aside", "--node", "home-2", "--yes"])
            .unwrap()
            .command
        {
            Command::Os {
                action: OsAction::SetAside { node, yes },
            } => assert_eq!((node.as_str(), yes), ("home-2", true)),
            _ => panic!("not os set-aside"),
        }
        for refused in [
            &["relish", "upgrade", "set-aside"][..],
            &["relish", "os", "set-aside"],
            &["relish", "os", "set-aside", "--node", "w1", "/etc/passwd"],
            &[
                "relish",
                "upgrade",
                "set-aside",
                "--node",
                "w1",
                "--file",
                "x",
            ],
        ] {
            assert!(parse(refused).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn os_boot_logs_takes_a_target_or_off_but_not_both() {
        let boot_logs = |args: &[&str]| match parse(args).unwrap().command {
            Command::Os {
                action: OsAction::BootLogs { to, off, nodes },
            } => (to.map(|t| t.to_string()), off, nodes),
            _ => panic!("not os boot-logs"),
        };
        assert_eq!(
            boot_logs(&["relish", "os", "boot-logs"]),
            (None, false, vec![])
        );
        assert_eq!(
            boot_logs(&["relish", "os", "boot-logs", "--to", "10.42.0.1"]),
            (Some("10.42.0.1:6666".to_string()), false, vec![])
        );
        assert_eq!(
            boot_logs(&[
                "relish",
                "os",
                "boot-logs",
                "--off",
                "--node",
                "home-1",
                "--node",
                "home-2"
            ]),
            (None, true, vec!["home-1".to_string(), "home-2".to_string()])
        );
        assert!(parse(&["relish", "os", "boot-logs", "--to", "10.42.0.1", "--off"]).is_err());
        assert!(parse(&["relish", "os", "boot-logs", "--to", "laptop.local"]).is_err());
        assert!(parse(&["relish", "os", "boot-logs", "--to", "10.42.0.1:0"]).is_err());
    }

    #[test]
    fn os_upgrade_takes_a_lab_key_with_or_without_a_version() {
        let upgrade = |args: &[&str]| match parse(args).unwrap().command {
            Command::Os {
                action: OsAction::Upgrade { version, key, .. },
            } => (version, key),
            _ => panic!("not os upgrade"),
        };
        assert_eq!(
            upgrade(&["relish", "os", "upgrade", "--key", "lab.pem"]),
            (None, Some(PathBuf::from("lab.pem")))
        );
        assert_eq!(
            upgrade(&["relish", "os", "upgrade", "2026.41.8"]),
            (Some("2026.41.8".to_string()), None)
        );
        // A named version reads no channel, but relish still checks that
        // release's signed SHA256SUMS for its bun's formats (#2566), and a
        // lab build signs them with its own key.
        assert_eq!(
            upgrade(&["relish", "os", "upgrade", "2026.41.8", "--key", "lab.pem"]),
            (
                Some("2026.41.8".to_string()),
                Some(PathBuf::from("lab.pem"))
            )
        );
    }

    #[test]
    fn secret_pubkey_and_rotate_take_a_namespace() {
        let cli =
            Cli::try_parse_from(["relish", "secret", "pubkey", "--namespace", "team-a"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Secret {
                action: SecretAction::Pubkey { dir: None, namespace: Some(ref namespace) }
            }) if namespace == "team-a"
        ));
        // The offline bootstrap only holds the cluster key.
        assert!(
            Cli::try_parse_from([
                "relish",
                "secret",
                "pubkey",
                "cluster",
                "--namespace",
                "team-a"
            ])
            .is_err()
        );
        let cli = Cli::try_parse_from([
            "relish",
            "secret",
            "rotate",
            "--finalize",
            "--namespace",
            "team-a",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Secret {
                action: SecretAction::Rotate { finalize: true, namespace: Some(ref namespace) }
            }) if namespace == "team-a"
        ));
    }

    #[test]
    fn job_rerun_requires_an_explicit_flag_and_conflicts_with_dry_run() {
        let cli = Cli::try_parse_from(["relish", "apply", "jobs.toml", "--rerun-jobs"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Apply {
                rerun_jobs: true,
                ..
            })
        ));
        assert!(
            Cli::try_parse_from(["relish", "apply", "jobs.toml", "--rerun-jobs", "--dry-run"])
                .is_err()
        );
    }

    #[test]
    fn decommission_requires_explicit_workload_attestation_and_reason() {
        assert!(
            Cli::try_parse_from([
                "relish",
                "decommission-node",
                "worker",
                "--reason",
                "maintenance"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "relish",
                "decommission-node",
                "worker",
                "--workloads-stopped"
            ])
            .is_err()
        );
        assert!(matches!(
            Cli::try_parse_from([
                "relish",
                "decommission-node",
                "worker",
                "--workloads-stopped",
                "--reason",
                "maintenance"
            ])
            .unwrap()
            .command,
            Some(Command::DecommissionNode {
                workloads_stopped: true,
                ..
            })
        ));
    }

    #[test]
    fn cordon_drain_and_uncordon_parse() {
        assert!(matches!(
            Cli::try_parse_from(["relish", "cordon", "node-2"])
                .unwrap()
                .command,
            Some(Command::Cordon { ref node }) if node == "node-2"
        ));
        assert!(matches!(
            Cli::try_parse_from(["relish", "uncordon", "node-2"])
                .unwrap()
                .command,
            Some(Command::Uncordon { ref node }) if node == "node-2"
        ));
        assert!(matches!(
            Cli::try_parse_from(["relish", "drain", "node-2", "--timeout", "5m", "--force"])
                .unwrap()
                .command,
            Some(Command::Drain {
                action: None,
                node: Some(ref node),
                ref timeout,
                force: true,
                no_wait: false,
                move_volumes: false,
            }) if node == "node-2" && timeout == "5m"
        ));
        assert!(matches!(
            Cli::try_parse_from(["relish", "drain", "node-2", "--move-volumes"])
                .unwrap()
                .command,
            Some(Command::Drain {
                action: None,
                node: Some(ref node),
                move_volumes: true,
                force: false,
                ..
            }) if node == "node-2"
        ));
        assert!(matches!(
            Cli::try_parse_from(["relish", "drain", "status", "node-2"])
                .unwrap()
                .command,
            Some(Command::Drain {
                action: Some(DrainAction::Status { ref node }),
                ..
            }) if node == "node-2"
        ));
        // A drain names its node.
        assert!(Cli::try_parse_from(["relish", "drain"]).is_err());
    }

    #[test]
    fn dashboard_accepts_a_port_and_headless_browser_mode() {
        let cli =
            Cli::try_parse_from(["relish", "dashboard", "--port", "18117", "--no-open"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Dashboard {
                port: 18117,
                no_open: true
            })
        ));
    }

    #[test]
    fn bare_relish_and_tui_are_valid_entry_points() {
        let bare = Cli::try_parse_from(["relish"]).unwrap();
        assert!(bare.command.is_none());
        let tui = Cli::try_parse_from(["relish", "tui"]).unwrap();
        assert!(matches!(tui.command, Some(Command::Tui)));
    }

    #[test]
    fn audit_flags_parse() {
        let cli = parse(&[
            "relish",
            "audit",
            "--since",
            "2h",
            "--action",
            "fault.*",
            "--principal",
            "alice",
            "--namespace",
            "team-a",
            "--limit",
            "50",
            "--cluster",
        ])
        .unwrap();
        let Command::Audit(options) = cli.command else {
            panic!("expected relish audit");
        };
        let AuditOptions {
            since,
            action,
            principal,
            namespace,
            limit,
            cluster,
            ..
        } = *options;
        assert_eq!(since.as_deref(), Some("2h"));
        assert_eq!(action.as_deref(), Some("fault.*"));
        assert_eq!(principal.as_deref(), Some("alice"));
        assert_eq!(namespace.as_deref(), Some("team-a"));
        assert_eq!(limit, Some(50));
        assert!(cluster);
    }

    /// #1682's design: what agents did, and everything one proposal wrote.
    #[test]
    fn audit_filters_by_principal_kind_and_proposal() {
        let cli = parse(&[
            "relish",
            "audit",
            "--principal-kind",
            "agent",
            "--proposal",
            "17",
        ])
        .unwrap();
        let Command::Audit(options) = cli.command else {
            panic!("expected relish audit");
        };
        assert_eq!(
            options.principal_kind,
            Some(reliaburger::sesame::types::PrincipalKind::Agent)
        );
        assert_eq!(options.proposal, Some(17));
        let refused = parse(&["relish", "audit", "--principal-kind", "robot"])
            .err()
            .expect("an unknown kind is refused")
            .to_string();
        assert!(
            refused.contains("human, agent, workload, system, policy, unknown"),
            "{refused}"
        );
    }

    #[test]
    fn fault_run_is_an_alias_for_scenario() {
        let via_alias = parse(&["relish", "fault", "run", "scenario.toml"]).unwrap();
        assert!(matches!(
            via_alias.command,
            Command::Fault {
                action: FaultAction::Scenario { .. }
            }
        ));
    }

    #[test]
    fn fault_targeting_flags_parse() {
        let cli = parse(&[
            "relish",
            "fault",
            "delay",
            "redis",
            "200ms",
            "--instance",
            "redis-1",
            "--node",
            "node-2",
            "--reason",
            "game-day",
            "--override-safety",
            "--acknowledge",
        ])
        .unwrap();
        match cli.command {
            Command::Fault {
                action: FaultAction::Delay(options),
            } => {
                let FaultDelayArgs { targeting, .. } = *options;
                assert_eq!(targeting.instance.as_deref(), Some("redis-1"));
                assert_eq!(targeting.node.as_deref(), Some("node-2"));
                assert_eq!(targeting.reason.as_deref(), Some("game-day"));
                assert!(targeting.override_safety);
                assert!(targeting.acknowledge);
            }
            _ => panic!("expected a fault delay command"),
        }
    }

    #[test]
    fn fault_clear_and_resume_parse() {
        let clear_by_name = parse(&["relish", "fault", "clear", "redis"]).unwrap();
        assert!(matches!(
            clear_by_name.command,
            Command::Fault {
                action: FaultAction::Clear {
                    target: Some(ref t),
                    ..
                }
            } if t == "redis"
        ));
        let resume = parse(&["relish", "fault", "resume", "redis"]).unwrap();
        assert!(matches!(
            resume.command,
            Command::Fault {
                action: FaultAction::Resume { .. }
            }
        ));
    }

    #[test]
    fn parse_test_command_defaults_and_flags() {
        let bare = parse(&["relish", "test"]).unwrap();
        assert!(matches!(
            bare.command,
            Command::Test(ref options)
                if options.filter.is_none()
                    && options.parallel == 4
                    && !options.chaos
                    && options.profile == "development"
                    && options.namespace.is_none()
        ));

        let full = parse(&[
            "relish",
            "test",
            "--filter",
            "scheduling,firewall",
            "--parallel",
            "8",
            "--timeout",
            "5m",
            "--chaos",
            "--profile",
            "full-runc",
            "--namespace",
            "rbtest-fixed",
        ])
        .unwrap();
        match full.command {
            Command::Test(options) => {
                let TestOptions {
                    filter,
                    parallel,
                    timeout,
                    chaos,
                    yes,
                    profile,
                    namespace,
                } = *options;
                assert_eq!(filter.as_deref(), Some("scheduling,firewall"));
                assert_eq!(parallel, 8);
                assert_eq!(timeout, "5m");
                assert!(chaos);
                assert!(!yes);
                assert_eq!(profile, "full-runc");
                assert_eq!(namespace.as_deref(), Some("rbtest-fixed"));
            }
            _ => panic!("expected a Test command"),
        }
    }

    #[test]
    fn job_bench_scenarios_have_usable_defaults_and_bounded_overrides() {
        use reliaburger::relish::bench_jobs::JobScenario;
        for (name, expected) in [
            ("jobs-containers", JobScenario::Containers),
            ("jobs-shared-containers", JobScenario::SharedContainers),
            ("jobs-host-processes", JobScenario::HostProcesses),
            ("jobs-vm-baseline", JobScenario::VmBaseline),
        ] {
            let cli = parse(&["relish", "bench", "--scenario", name]).unwrap();
            let Command::Bench(options) = cli.command else {
                panic!("expected bench");
            };
            assert!(matches!(*options, BenchOptions {
                scenario: Some(scenario), seconds: 60, concurrency: 27,
                cpu_request: 25, exec: None, ..
            } if scenario == expected));
        }
        for args in [
            vec!["--seconds", "0"],
            vec!["--seconds", "86401"],
            vec!["--concurrency", "0"],
            vec!["--concurrency", "257"],
            vec!["--cpu-request", "0"],
            vec!["--cpu-request", "1001"],
            vec!["--quick"],
            vec!["--tolerance", "0"],
            vec!["--tolerance", "91"],
            vec!["--tolerance", "20"],
            vec!["--capacity", "--yes"],
            vec!["--disruptive", "--yes"],
        ] {
            let mut command = vec!["relish", "bench", "--scenario", "jobs-shared-containers"];
            command.extend(args);
            assert!(parse(&command).is_err(), "{command:?}");
        }
        assert!(parse(&["relish", "bench", "--seconds", "20"]).is_err());
        assert!(
            parse(&[
                "relish",
                "bench",
                "--compare",
                "old.json",
                "--tolerance",
                "20"
            ])
            .is_err()
        );
        let cli = parse(&[
            "relish",
            "bench",
            "--scenario",
            "jobs-host-processes",
            "--compare",
            "baseline.json",
            "--tolerance",
            "15",
        ])
        .unwrap();
        let Command::Bench(options) = cli.command else {
            panic!("expected bench");
        };
        assert!(matches!(
            *options,
            BenchOptions {
                compare: Some(ref path),
                tolerance: 15,
                ..
            } if path == std::path::Path::new("baseline.json")
        ));
        let cli = parse(&[
            "relish",
            "bench",
            "--scenario=jobs-shared-containers",
            "--seconds",
            "10",
            "--concurrency",
            "8",
        ])
        .unwrap();
        let Command::Bench(options) = cli.command else {
            panic!("expected bench");
        };
        assert!(matches!(
            *options,
            BenchOptions {
                seconds: 10,
                concurrency: 8,
                ..
            }
        ));
    }

    #[test]
    fn parse_bench_command_defaults_and_explicit_risk_flags() {
        let bare = parse(&["relish", "bench"]).unwrap();
        let Command::Bench(options) = bare.command else {
            panic!("expected bench");
        };
        assert!(matches!(
            *options,
            BenchOptions {
                quick: false,
                compare: None,
                capacity: false,
                disruptive: false,
                yes: false,
                scenario: None,
                ..
            }
        ));
        assert!(parse(&["relish", "bench", "--capacity"]).is_err());
        assert!(parse(&["relish", "bench", "--disruptive"]).is_err());

        let full = parse(&[
            "relish",
            "bench",
            "--quick",
            "--compare",
            "base.json",
            "--capacity",
            "--disruptive",
            "--yes",
        ])
        .unwrap();
        let Command::Bench(options) = full.command else {
            panic!("expected bench");
        };
        assert!(matches!(
            *options,
            BenchOptions {
                quick: true,
                compare: Some(ref path),
                capacity: true,
                disruptive: true,
                yes: true,
                scenario: None,
                ..
            } if path == std::path::Path::new("base.json")
        ));
    }

    #[test]
    fn parse_wtf_scope_watch_and_machine_output() {
        let bare = parse(&["relish", "wtf"]).unwrap();
        assert!(matches!(
            bare.command,
            Command::Wtf(ref options)
                if options.app.is_none() && !options.watch && options.interval == 30
        ));

        let scoped = parse(&[
            "relish", "--output", "json", "wtf", "--app", "payments", "--watch",
        ])
        .unwrap();
        assert_eq!(scoped.output, OutputFormat::Json);
        assert!(matches!(
            scoped.command,
            Command::Wtf(ref options)
                if options.app.as_deref() == Some("payments")
                    && options.watch
                    && options.interval == 30
        ));

        let fast = parse(&["relish", "wtf", "--watch", "--interval", "5"]).unwrap();
        assert!(matches!(
            fast.command,
            Command::Wtf(ref options) if options.watch && options.interval == 5
        ));
        assert!(parse(&["relish", "wtf", "--interval", "5"]).is_err());
        assert!(parse(&["relish", "wtf", "--watch", "--interval", "0"]).is_err());
    }

    #[test]
    fn parse_wtf_short_and_explain_but_not_both() {
        let short = parse(&["relish", "wtf", "--short", "--watch", "--app", "api"]).unwrap();
        assert!(matches!(
            short.command,
            Command::Wtf(ref options) if options.short && !options.explain && options.watch
        ));
        let explain = parse(&["relish", "wtf", "--explain"]).unwrap();
        assert!(matches!(
            explain.command,
            Command::Wtf(ref options) if options.explain && !options.short
        ));
        let both = parse(&["relish", "wtf", "--short", "--explain"]);
        assert!(both.is_err(), "--short and --explain must conflict");
    }

    #[test]
    fn parse_path_namespaces_port_and_machine_output() {
        let parsed = parse(&[
            "relish",
            "--output",
            "yaml",
            "path",
            "api",
            "--namespace",
            "frontend",
            "--to",
            "db",
            "--to-namespace",
            "storage",
            "--port",
            "5432",
        ])
        .unwrap();
        assert_eq!(parsed.output, OutputFormat::Yaml);
        assert!(matches!(
            parsed.command,
            Command::Path(options)
                if options.source == "api"
                    && options.namespace == "frontend"
                    && options.to == "db"
                    && options.to_namespace == "storage"
                    && options.port == Some(5432)
                    && options.count == 1
        ));
    }

    #[test]
    fn path_count_repeats_the_connect_up_to_ten_times() {
        let parsed = parse(&[
            "relish", "path", "frontend", "--to", "redis", "--count", "10",
        ])
        .unwrap();
        assert!(matches!(parsed.command, Command::Path(ref options) if options.count == 10));
        assert!(
            parse(&[
                "relish", "path", "frontend", "--to", "redis", "--count", "0"
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "relish", "path", "frontend", "--to", "redis", "--count", "11"
            ])
            .is_err()
        );
    }

    #[test]
    fn trace_is_not_a_subcommand() {
        assert!(parse(&["relish", "trace", "frontend", "--to", "redis"]).is_err());
    }

    #[test]
    fn test_command_has_no_client_side_production_override_but_accepts_consent() {
        assert!(parse(&["relish", "test", "--override"]).is_err());
        let parsed = parse(&["relish", "test", "--chaos", "--yes"]).unwrap();
        assert!(matches!(
            parsed.command,
            Command::Test(ref options) if options.chaos && options.yes
        ));
    }

    #[test]
    fn parse_apply_command() {
        let cli = parse(&["relish", "apply", "config.toml"]).unwrap();
        assert!(
            matches!(cli.command, Command::Apply { ref path, file: None, dry_run: false, rerun_jobs: false, break_lease: false, build: false, wait: false, timeout: None } if path.as_deref() == Some("config.toml"))
        );
    }

    /// Z1.4: `-f` takes a path or URL, the kubectl way; the positional
    /// form keeps working, and exactly one of them is required.
    #[test]
    fn parse_apply_file_flag_and_url() {
        for flag in ["-f", "--file"] {
            let cli = parse(&["relish", "apply", flag, "app.yaml"]).unwrap();
            assert!(
                matches!(cli.command, Command::Apply { path: None, ref file, .. } if file.as_deref() == Some("app.yaml"))
            );
        }
        let url = "https://reliaburger.com/demo/podinfo.yaml";
        let cli = parse(&["relish", "apply", "-f", url, "--dry-run"]).unwrap();
        assert!(
            matches!(cli.command, Command::Apply { ref file, dry_run: true, .. } if file.as_deref() == Some(url))
        );
        assert!(
            parse(&["relish", "apply"]).is_err(),
            "a manifest is required"
        );
        assert!(
            parse(&["relish", "apply", "a.toml", "-f", "b.yaml"]).is_err(),
            "one manifest at a time"
        );
    }

    /// #2240: `--wait` takes no value, so `apply --wait app.toml` reads
    /// the file as the manifest; `--timeout` bounds it and needs it.
    #[test]
    fn parse_apply_build_alone_with_wait_and_with_dry_run() {
        for (flags, waits, dry) in [
            (vec!["--build"], false, false),
            (vec!["--build", "--wait", "--timeout", "90s"], true, false),
            (vec!["--build", "--dry-run"], false, true),
        ] {
            let args: Vec<&str> = ["relish", "apply", "app.toml"]
                .into_iter()
                .chain(flags)
                .collect();
            let cli = parse(&args).unwrap();
            assert!(
                matches!(cli.command, Command::Apply { build: true, wait, dry_run, .. } if wait == waits && dry_run == dry)
            );
        }
        // A job's rerun applies nothing, so there's nothing to build for.
        let rerun = ["relish", "apply", "app.toml", "--build", "--rerun-jobs"];
        assert!(parse(&rerun).is_err());
    }

    #[test]
    fn parse_apply_wait_and_its_timeout() {
        let cli = parse(&["relish", "apply", "--wait", "app.toml"]).unwrap();
        assert!(
            matches!(cli.command, Command::Apply { ref path, wait: true, timeout: None, .. } if path.as_deref() == Some("app.toml"))
        );
        let cli = parse(&["relish", "apply", "app.toml", "--wait", "--timeout", "90s"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Apply { wait: true, timeout: Some(timeout), .. } if timeout == std::time::Duration::from_secs(90)
        ));
        let cli = parse(&["relish", "apply", "app.toml", "--wait", "--timeout", "10m"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Apply { timeout: Some(timeout), .. } if timeout == std::time::Duration::from_secs(600)
        ));
        for refused in [
            &["relish", "apply", "app.toml", "--timeout", "5m"][..],
            &["relish", "apply", "app.toml", "--wait", "--timeout", "soon"],
            &["relish", "apply", "app.toml", "--wait", "--timeout", "0s"],
            &["relish", "apply", "app.toml", "--wait", "--dry-run"],
            &["relish", "apply", "app.toml", "--wait", "--rerun-jobs"],
        ] {
            assert!(parse(refused).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn parse_apply_dry_run_flag() {
        let cli = parse(&["relish", "apply", "config.toml", "--dry-run"]).unwrap();
        assert!(matches!(cli.command, Command::Apply { dry_run: true, .. }));
    }

    #[test]
    fn parse_logs_filter_flags() {
        let cli = parse(&[
            "relish",
            "logs",
            "web",
            "--grep",
            "error",
            "--since",
            "5m",
            "--json-field",
            "level=warn",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Logs(ref options)
                if options.grep.as_deref() == Some("error")
                    && options.since.as_deref() == Some("5m")
                    && options.json_field.as_deref() == Some("level=warn")
        ));
    }

    /// Every command a `relish status` line can point at is one this CLI
    /// parses, so a hint can't name a command that doesn't exist.
    #[test]
    fn every_status_hint_is_a_real_command() {
        for hint in reliaburger::relish::status_cmd::HINTS {
            let words: Vec<&str> = hint.split_whitespace().collect();
            assert_eq!(words[0], "relish", "{hint}");
            if let Err(error) = Cli::try_parse_from(&words) {
                panic!("`{hint}` doesn't parse: {error}");
            }
        }
    }

    #[test]
    fn parse_status_command() {
        let cli = parse(&["relish", "status"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Status {
                quick: false,
                check: false,
                namespace: None,
            }
        ));
    }

    /// #2878: `status` takes `-n/--namespace`, as `apps` does.
    #[test]
    fn status_and_apps_take_a_namespace_with_n() {
        for args in [
            &["relish", "status", "-n", "shop"][..],
            &["relish", "status", "--namespace", "shop"],
        ] {
            let cli = parse(args).unwrap();
            assert!(
                matches!(
                    cli.command,
                    Command::Status { namespace: Some(ref namespace), .. } if namespace == "shop"
                ),
                "{args:?}"
            );
        }
        let cli = parse(&["relish", "apps", "-n", "shop"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Apps { namespace: Some(ref namespace), .. } if namespace == "shop"
        ));
    }

    #[test]
    fn delete_parses_app_and_namespace() {
        let cli = parse(&["relish", "delete", "web", "--namespace", "team-a"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Delete { ref app, ref namespace, force: false, break_lease: false } if app == "web" && namespace == "team-a"
        ));
    }

    /// #2176: `relish scale` takes the count as `--replicas`, as `kubectl
    /// scale` does, refuses zero (that's `relish stop`), and takes the
    /// precondition, `--force` and `--break-lease`.
    #[test]
    fn scale_takes_a_positive_count_and_its_flags() {
        let cli = parse(&["relish", "scale", "web", "--replicas", "3"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Scale { ref app, replicas: 3, ref namespace, current_replicas: None, force: false, break_lease: false }
                if app == "web" && namespace == "default"
        ));
        let cli = parse(&[
            "relish",
            "scale",
            "web",
            "--replicas",
            "2",
            "--namespace",
            "shop",
            "--current-replicas",
            "1",
            "--force",
            "--break-lease",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Scale {
                replicas: 2,
                current_replicas: Some(1),
                force: true,
                break_lease: true,
                ..
            }
        ));
        assert!(parse(&["relish", "scale", "web", "--replicas", "0"]).is_err());
        assert!(parse(&["relish", "scale", "web"]).is_err());
    }

    /// #2858: `relish set env` takes KEY=VALUE pairs, `--unset` keys, or
    /// both, and refuses a command that names neither or a pair with no
    /// `=`.
    #[test]
    fn set_env_takes_pairs_and_unsets() {
        let cli = parse(&[
            "relish",
            "set",
            "env",
            "web",
            "POOL_SIZE=12",
            "URL=a=b",
            "--unset",
            "DEBUG",
            "--namespace",
            "shop",
        ])
        .unwrap();
        let Command::Set {
            action:
                SetAction::Env {
                    app,
                    assignments,
                    unset,
                    namespace,
                    force: false,
                    break_lease: false,
                },
        } = cli.command
        else {
            panic!("not set env");
        };
        assert_eq!(app, "web");
        assert_eq!(namespace, "shop");
        assert_eq!(
            assignments,
            [
                ("POOL_SIZE".to_string(), "12".to_string()),
                ("URL".to_string(), "a=b".to_string())
            ]
        );
        assert_eq!(unset, ["DEBUG"]);
        assert!(parse(&["relish", "set", "env", "web", "--unset", "DEBUG"]).is_ok());
        assert!(parse(&["relish", "set", "env", "web"]).is_err());
        assert!(parse(&["relish", "set", "env", "web", "POOL_SIZE"]).is_err());
        let cli = parse(&[
            "relish",
            "set",
            "env",
            "web",
            "A=1",
            "--force",
            "--break-lease",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Set {
                action: SetAction::Env {
                    force: true,
                    break_lease: true,
                    ..
                }
            }
        ));
    }

    /// #693: `--force` deletes or rolls back an app that GitOps manages.
    #[test]
    fn delete_and_rollback_take_force() {
        let cli = parse(&["relish", "delete", "web", "--force"]).unwrap();
        assert!(matches!(cli.command, Command::Delete { force: true, .. }));
        let cli = parse(&["relish", "rollback", "web", "--force"]).unwrap();
        assert!(matches!(cli.command, Command::Rollback { force: true, .. }));
    }

    #[test]
    fn acme_shows_or_sets() {
        let cli = parse(&["relish", "acme", "--set", "node.toml"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Acme { set: Some(ref path) } if path == std::path::Path::new("node.toml")
        ));
        let cli = parse(&["relish", "acme", "-o", "json"]).unwrap();
        assert!(matches!(cli.command, Command::Acme { set: None }));
    }

    #[test]
    fn gitops_subcommands_parse() {
        let cli = parse(&["relish", "gitops", "set", "node.toml"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Gitops { action: GitopsAction::Set { ref path } } if path == std::path::Path::new("node.toml")
        ));
        let cli = parse(&["relish", "gitops", "disable"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Gitops {
                action: GitopsAction::Disable
            }
        ));
    }

    #[test]
    fn parse_namespace_flag_threads_through_app_commands() {
        // M21: logs/exec/stop/rollback accept --namespace so an app in a
        // non-default namespace can be managed, defaulting to "default".
        let cli = parse(&["relish", "stop", "web", "--namespace", "team-a"]).unwrap();
        assert!(matches!(cli.command, Command::Stop { namespace, .. } if namespace == "team-a"));
        let cli = parse(&["relish", "rollback", "web"]).unwrap();
        assert!(
            matches!(cli.command, Command::Rollback { namespace, .. } if namespace == "default")
        );
        let cli = parse(&["relish", "exec", "web", "--namespace", "team-a", "sh"]).unwrap();
        assert!(matches!(cli.command, Command::Exec { namespace, .. } if namespace == "team-a"));
    }

    #[test]
    fn exec_flags_parse_like_docker() {
        let cli = parse(&["relish", "exec", "-it", "web", "--", "sh"]).unwrap();
        match cli.command {
            Command::Exec {
                interactive,
                tty,
                instance,
                app,
                command,
                ..
            } => {
                assert!(interactive && tty);
                assert_eq!(instance, None);
                assert_eq!(app, "web");
                assert_eq!(command, vec!["sh"]);
            }
            _ => panic!("expected Exec command"),
        }
        let cli = parse(&[
            "relish",
            "exec",
            "-i",
            "--instance",
            "default__web-1",
            "web",
            "cat",
        ])
        .unwrap();
        match cli.command {
            Command::Exec {
                interactive,
                tty,
                instance,
                command,
                ..
            } => {
                assert!(interactive && !tty);
                assert_eq!(instance.as_deref(), Some("default__web-1"));
                assert_eq!(command, vec!["cat"]);
            }
            _ => panic!("expected Exec command"),
        }
        // A flag after the app belongs to the command, as with `docker exec`.
        let cli = parse(&["relish", "exec", "web", "ls", "-t"]).unwrap();
        match cli.command {
            Command::Exec { tty, command, .. } => {
                assert!(!tty);
                assert_eq!(command, vec!["ls", "-t"]);
            }
            _ => panic!("expected Exec command"),
        }
    }

    #[test]
    fn parse_exec_with_trailing_args() {
        let cli = parse(&["relish", "exec", "web", "sh", "-c", "ls"]).unwrap();
        match cli.command {
            Command::Exec { app, command, .. } => {
                assert_eq!(app, "web");
                assert_eq!(command, vec!["sh", "-c", "ls"]);
            }
            _ => panic!("expected Exec command"),
        }
    }

    #[test]
    fn output_flag_json() {
        let cli = parse(&["relish", "--output", "json", "status"]).unwrap();
        assert_eq!(cli.output, OutputFormat::Json);
    }

    #[test]
    fn output_flag_yaml() {
        let cli = parse(&["relish", "--output", "yaml", "status"]).unwrap();
        assert_eq!(cli.output, OutputFormat::Yaml);
    }

    #[test]
    fn default_output_is_human() {
        let cli = parse(&["relish", "status"]).unwrap();
        assert_eq!(cli.output, OutputFormat::Human);
    }

    #[test]
    fn parse_init_command() {
        let cli = parse(&["relish", "init"]).unwrap();
        match cli.command {
            Command::Init(options) => {
                let InitOptions {
                    ref dir,
                    ref cluster_name,
                    ref node_id,
                    development_plaintext,
                    ref root_backup,
                    ref recipient,
                    ref passphrase_file,
                } = *options;
                assert!(root_backup.is_none() && recipient.is_none() && passphrase_file.is_none());
                assert_eq!(dir.to_str(), Some("."));
                assert_eq!(cluster_name, "default");
                assert_eq!(node_id, "node-01");
                assert!(!development_plaintext);
            }
            _ => panic!("expected Init command"),
        }
    }

    #[test]
    fn parse_init_with_dir() {
        let cli = parse(&["relish", "init", "/tmp/myproject"]).unwrap();
        assert!(
            matches!(cli.command, Command::Init(ref options) if options.dir.to_str() == Some("/tmp/myproject"))
        );
    }

    #[test]
    fn parse_init_with_cluster_name() {
        let cli = parse(&["relish", "init", "--cluster-name", "prod"]).unwrap();
        match cli.command {
            Command::Init(options) => assert_eq!(options.cluster_name, "prod"),
            _ => panic!("expected Init command"),
        }
    }

    #[test]
    fn parse_init_requires_an_explicit_development_plaintext_flag() {
        let cli = parse(&["relish", "init", "--development-plaintext"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Init(ref options) if options.development_plaintext
        ));
    }

    #[test]
    fn parse_sign_takes_an_image_and_a_key() {
        let cli = parse(&["relish", "sign", "myapp:v1", "--key", "ci.pem"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Sign { action: None, image: Some(ref image), key: Some(ref key) }
                if image == "myapp:v1" && key == &PathBuf::from("ci.pem")
        ));
    }

    #[test]
    fn parse_sign_requires_a_key() {
        assert!(parse(&["relish", "sign", "myapp:v1"]).is_err());
        assert!(parse(&["relish", "sign", "--key", "ci.pem"]).is_err());
    }

    #[test]
    fn parse_sign_keygen_needs_no_image() {
        let cli = parse(&["relish", "sign", "keygen", "--out", "ci.pem"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Sign { action: Some(SignAction::Keygen { ref out }), .. }
                if out == &PathBuf::from("ci.pem")
        ));
    }

    #[test]
    fn parse_nodes_command() {
        let cli = parse(&["relish", "nodes"]).unwrap();
        assert!(matches!(cli.command, Command::Nodes { unhealthy: false }));
    }

    #[test]
    fn parse_council_command() {
        let cli = parse(&["relish", "council"]).unwrap();
        assert!(matches!(cli.command, Command::Council { action: None }));
        let cli = parse(&["relish", "council", "status", "--output", "json"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Council {
                action: Some(CouncilCommand::Status)
            }
        ));
    }

    #[test]
    fn parse_council_reenrol_command() {
        let cli = parse(&[
            "relish",
            "council",
            "re-enrol",
            "--data-dir",
            "/var/lib/reliaburger/data",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Council {
                action: Some(CouncilCommand::ReEnrol { force: false, .. })
            }
        ));
    }

    #[test]
    fn parse_council_recovery_identity_command() {
        let cli = parse(&[
            "relish",
            "council",
            "recovery-identity",
            "--root-backup",
            "root.age",
            "--node-id",
            "node-01",
            "--out",
            "recovery.pem",
            "--ttl",
            "2d",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Council {
                action: Some(CouncilCommand::RecoveryIdentity { ttl: 172_800, .. })
            }
        ));
        for ttl in ["30s", "8d", "0m"] {
            assert!(
                parse(&[
                    "relish",
                    "council",
                    "recovery-identity",
                    "--root-backup",
                    "root.age",
                    "--node-id",
                    "node-01",
                    "--out",
                    "recovery.pem",
                    "--ttl",
                    ttl,
                ])
                .is_err(),
                "{ttl}"
            );
        }
    }

    #[test]
    fn council_recover_with_a_recovery_identity_needs_the_master_key() {
        let without = parse(&[
            "relish",
            "council",
            "recover",
            "--data-dir",
            "/var/lib/reliaburger/data",
            "--from",
            "file:///backups",
            "--recovery-identity",
            "recovery.pem",
        ]);
        assert!(without.is_err());
        let with = parse(&[
            "relish",
            "council",
            "recover",
            "--data-dir",
            "/var/lib/reliaburger/data",
            "--from",
            "file:///backups",
            "--master-key",
            "/etc/reliaburger/master.key",
            "--recovery-identity",
            "recovery.pem",
            "--identity-dir",
            "/etc/reliaburger/identity",
        ])
        .unwrap();
        assert!(matches!(
            with.command,
            Command::Council {
                action: Some(CouncilCommand::Recover {
                    recovery_identity: Some(_),
                    identity_dir: Some(_),
                    ..
                })
            }
        ));
    }

    #[test]
    fn parse_council_recover_command() {
        let cli = parse(&[
            "relish",
            "council",
            "recover",
            "--data-dir",
            "/var/lib/reliaburger/data",
            "--from",
            "file:///var/backups/council",
            "--force",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Council {
                action: Some(CouncilCommand::Recover { force: true, .. })
            }
        ));
    }

    #[test]
    fn parse_council_recover_of_a_named_backup_needs_its_destination() {
        let cli = parse(&[
            "relish",
            "council",
            "recover",
            "--data-dir",
            "/var/lib/reliaburger/data",
            "--from",
            "s3://backups/council",
            "--backup",
            "council-e1.backup",
        ])
        .unwrap();
        let Command::Council {
            action: Some(CouncilCommand::Recover { backup, .. }),
        } = cli.command
        else {
            panic!("expected council recover");
        };
        assert_eq!(backup.as_deref(), Some("council-e1.backup"));
        assert!(
            parse(&[
                "relish",
                "council",
                "recover",
                "--data-dir",
                "/d",
                "--backup",
                "council-e1.backup",
            ])
            .is_err()
        );
    }

    #[test]
    fn parse_snapshot_list_from_an_object_store() {
        let cli = parse(&[
            "relish",
            "snapshot",
            "list",
            "db",
            "-n",
            "prod",
            "--from",
            "s3://b/volumes",
        ])
        .unwrap();
        let Command::Snapshot {
            action:
                SnapshotAction::List {
                    app,
                    namespace,
                    from,
                },
        } = cli.command
        else {
            panic!("expected snapshot list");
        };
        assert_eq!((app.as_str(), namespace.as_str()), ("db", "prod"));
        assert_eq!(from.as_deref(), Some("s3://b/volumes"));
    }

    #[test]
    fn parse_council_backups_command() {
        let cli = parse(&["relish", "council", "backups", "--from", "gs://b/council"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Council {
                action: Some(CouncilCommand::Backups { .. })
            }
        ));
        assert!(parse(&["relish", "council", "backups"]).is_err());
    }

    #[test]
    fn parse_release_mirror_requires_managed_signed_quickstart() {
        assert!(
            parse(&[
                "relish",
                "setup",
                "--quickstart",
                "--release-mirror",
                "https://example.com/candidate/"
            ])
            .is_ok()
        );
        assert!(
            parse(&[
                "relish",
                "setup",
                "--release-mirror",
                "https://example.com/candidate/"
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "relish",
                "setup",
                "--quickstart",
                "--release-mirror",
                "https://example.com/candidate/",
                "--development-binaries",
                "/tmp/binaries"
            ])
            .is_err()
        );
    }

    #[test]
    fn parse_managed_quickstart_and_explicit_destroy() {
        assert!(parse(&["relish", "setup", "--quickstart", "--nodes", "3"]).is_ok());
        assert!(parse(&["relish", "setup", "--quickstart", "--timings"]).is_ok());
        assert!(parse(&["relish", "setup", "--timings"]).is_err());
        assert!(parse(&["relish", "local", "status"]).is_ok());
        let cli = parse(&["relish", "local", "stop", "node-3"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Local { node: Some(ref node), yes: false, .. } if node == "node-3"
        ));
        let cli = parse(&["relish", "local", "start", "2", "--name", "demo"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Local { node: Some(ref node), ref name, .. } if node == "2" && name == "demo"
        ));
        assert!(parse(&["relish", "local", "stop", "1", "--yes"]).is_ok());
        assert!(parse(&["relish", "local", "destroy", "--name", "laptop", "--yes"]).is_ok());
        assert!(parse(&["relish", "setup", "--nodes", "3"]).is_err());
        assert!(parse(&["relish", "setup", "--ssh", "u@a,u@b,u@c"]).is_ok());
        assert!(parse(&["relish", "setup", "--ssh", "u@a", "--name", "lab"]).is_ok());
        assert!(parse(&["relish", "setup", "--advertise", "10.0.0.1"]).is_err());
        assert!(parse(&["relish", "setup", "--ssh", "u@a", "--quickstart"]).is_err());
        assert!(parse(&["relish", "setup", "--ssh", "u@a", "--nodes", "3"]).is_err());
        // #2574: --remove names the machines setup used, and nothing that
        // only building a cluster needs.
        let cli = parse(&["relish", "setup", "--ssh", "u@a", "--remove", "--yes"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Setup(ref options) if options.remove && options.yes
        ));
        assert!(parse(&["relish", "setup", "--remove"]).is_err());
        // #2557, gap 1: trusting a new host key goes with --ssh, building
        // or removing, and nothing else.
        for args in [
            &["relish", "setup", "--ssh", "u@a", "--accept-new-host-keys"][..],
            &[
                "relish",
                "setup",
                "--ssh",
                "u@a",
                "--remove",
                "--accept-new-host-keys",
            ],
        ] {
            let cli = parse(args).unwrap();
            assert!(matches!(
                cli.command,
                Command::Setup(ref options) if options.accept_new_host_keys
            ));
        }
        assert!(parse(&["relish", "setup", "--quickstart", "--accept-new-host-keys"]).is_err());
        assert!(parse(&["relish", "setup", "--accept-new-host-keys"]).is_err());
        assert!(parse(&["relish", "setup", "--quickstart", "--remove"]).is_err());
        for flag in [
            ["--advertise", "10.0.0.1"],
            ["--api-port", "9000"],
            ["--release-mirror", "https://example.com"],
        ] {
            let mut args = vec!["relish", "setup", "--ssh", "u@a", "--remove"];
            args.extend(flag);
            assert!(parse(&args).is_err(), "{flag:?}");
        }
    }

    /// #2561: `--profile` goes with either setup path and nothing else.
    #[test]
    fn parse_setup_profile() {
        for managed in [["--quickstart", "--nodes"], ["--ssh", "u@a"]] {
            let mut args = vec!["relish", "setup", managed[0]];
            if managed[0] == "--quickstart" {
                args.extend(["--nodes", "1"]);
            } else {
                args.push(managed[1]);
            }
            args.extend(["--profile", "lite"]);
            let cli = parse(&args).unwrap();
            assert!(matches!(
                cli.command,
                Command::Setup(ref options) if options.profile == SetupProfile::Lite
            ));
        }
        let cli = parse(&["relish", "setup", "--quickstart"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Setup(ref options) if options.profile == SetupProfile::Standard
        ));
        assert!(parse(&["relish", "setup", "--profile", "lite"]).is_err());
        assert!(parse(&["relish", "setup", "--quickstart", "--profile", "tiny"]).is_err());
        assert_eq!(
            reliaburger::config::node::NodeProfile::from(SetupProfile::Lite),
            reliaburger::config::node::NodeProfile::Lite
        );
    }

    /// Every `relish ...` command quoted in backticks in `source`, outside
    /// its `#[cfg(test)]` items, cut before its first argument placeholder or flag.
    fn quoted_relish_commands(source: &str) -> Vec<Vec<String>> {
        let code = reliaburger::relish::agent::source::production_lines(source).join("\n");
        code.match_indices("`relish ")
            .map(|(start, opening)| {
                let rest = &code[start + opening.len()..];
                let end = rest.find(['`', '\n']).unwrap_or(rest.len());
                rest[..end]
                    .split_whitespace()
                    .take_while(|word| {
                        !word.starts_with('-') && !word.contains(['<', '[', '{', '"', '\\'])
                    })
                    .map(str::to_string)
                    .collect()
            })
            .collect()
    }

    #[test]
    fn every_command_a_wtf_suggestion_names_exists() {
        // `relish wtf` advised `relish pickle gc`, which has never existed,
        // and agents run what `relish agent diagnose` suggests (#2468).
        let sources = [
            ("wtf/diagnose.rs", include_str!("../relish/wtf/diagnose.rs")),
            ("wtf_cmd.rs", include_str!("../relish/wtf_cmd.rs")),
            (
                "agent/diagnose.rs",
                include_str!("../relish/agent/diagnose.rs"),
            ),
        ];
        let root = <Cli as clap::CommandFactory>::command();
        let mut checked = 0;
        for (file, source) in sources {
            for words in quoted_relish_commands(source) {
                let mut command = &root;
                for word in &words {
                    if command.get_subcommands().next().is_none() {
                        break; // the rest are arguments
                    }
                    command = command.find_subcommand(word).unwrap_or_else(|| {
                        panic!(
                            "{file} suggests `relish {}`: no subcommand {word:?}",
                            words.join(" ")
                        )
                    });
                }
                checked += 1;
            }
        }
        assert!(checked > 20, "found only {checked} quoted commands");
    }

    #[test]
    fn parse_join_token_file_and_reject_conflicting_credentials() {
        assert!(
            parse(&[
                "relish",
                "join",
                "--token-file",
                "/private/join.token",
                "--node-id",
                "node-02",
                "--ca-fingerprint",
                "sha256:ab",
                "https://10.0.1.5:9117"
            ])
            .is_ok()
        );
        assert!(
            parse(&[
                "relish",
                "join",
                "--token",
                "secret",
                "--token-file",
                "/private/join.token",
                "--node-id",
                "node-02",
                "https://10.0.1.5:9117"
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "relish",
                "join",
                "--node-id",
                "node-02",
                "https://10.0.1.5:9117"
            ])
            .is_err()
        );
    }

    /// Without a pinned root CA fingerprint, `relish join` would trust
    /// whatever CA the first member offered and send it the join token
    /// (#2410). The pin is required, unless the operator opts out by name.
    #[test]
    fn join_requires_a_ca_fingerprint_or_an_explicit_opt_out() {
        let base = [
            "relish",
            "join",
            "--token",
            "t",
            "--node-id",
            "node-02",
            "https://10.0.1.5:9117",
        ];
        assert!(parse(&base).is_err(), "an unpinned join must not parse");
        let pinned: Vec<&str> = base
            .iter()
            .copied()
            .chain(["--ca-fingerprint", "sha256:ab"])
            .collect();
        assert!(parse(&pinned).is_ok());
        let opted_out: Vec<&str> = base
            .iter()
            .copied()
            .chain(["--insecure-trust-first-ca"])
            .collect();
        assert!(parse(&opted_out).is_ok());
        let both: Vec<&str> = pinned
            .iter()
            .copied()
            .chain(["--insecure-trust-first-ca"])
            .collect();
        assert!(parse(&both).is_err(), "a pin and the opt-out conflict");
    }

    #[test]
    fn secret_encrypt_accepts_a_value_file_or_stdin_instead_of_an_argument() {
        // An argument shows in `ps` and shell history (#2407).
        let base = ["relish", "secret", "encrypt", "--pubkey", "age1x"];
        let with = |extra: &[&'static str]| {
            let mut args = base.to_vec();
            args.extend_from_slice(extra);
            parse(&args)
        };
        assert!(with(&["--value-file", "/private/secret"]).is_ok());
        assert!(with(&[]).is_ok(), "no value means standard input");
        assert!(with(&["plain"]).is_ok(), "the argument still works");
        assert!(with(&["plain", "--value-file", "/private/secret"]).is_err());
    }

    #[test]
    fn parse_join_command() {
        let cli = parse(&[
            "relish",
            "join",
            "--token",
            "abc123",
            "--node-id",
            "node-02",
            "--ca-fingerprint",
            "sha256:ab",
            "https://10.0.1.5:9117",
        ])
        .unwrap();
        match cli.command {
            Command::Join(options) => {
                let JoinOptions {
                    token,
                    token_file,
                    addr,
                    node_id,
                    identity_dir,
                    ca_fingerprint,
                    insecure_trust_first_ca,
                } = *options;
                assert_eq!(token.as_deref(), Some("abc123"));
                assert!(token_file.is_none());
                assert_eq!(addr, "https://10.0.1.5:9117");
                assert_eq!(node_id, "node-02");
                assert!(identity_dir.is_none());
                assert_eq!(ca_fingerprint.as_deref(), Some("sha256:ab"));
                assert!(!insecure_trust_first_ca);
            }
            _ => panic!("expected Join command"),
        }
    }

    #[test]
    fn parse_join_missing_token_rejected() {
        let result = parse(&["relish", "join", "10.0.1.5:9443"]);
        assert!(result.is_err());
    }

    #[test]
    fn invalid_output_format_rejected() {
        let result = parse(&["relish", "--output", "csv", "status"]);
        assert!(result.is_err());
    }

    #[test]
    fn parse_resolve_command() {
        let cli = parse(&["relish", "resolve", "redis"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Resolve { ref name, namespace: None } if name == "redis"
        ));
    }

    #[test]
    fn resolve_takes_a_namespace() {
        let cli = parse(&["relish", "resolve", "redis", "--namespace", "prod"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Resolve { ref name, namespace: Some(ref namespace) }
                if name == "redis" && namespace == "prod"
        ));
    }

    #[test]
    fn short_o_selects_the_output_format() {
        let cli = parse(&["relish", "-o", "json", "token", "list"]).unwrap();
        assert_eq!(cli.output, OutputFormat::Json);
        let cli = parse(&["relish", "status", "-o", "yaml"]).unwrap();
        assert_eq!(cli.output, OutputFormat::Yaml);
    }

    #[test]
    fn events_parses_its_filters() {
        let cli = parse(&[
            "relish",
            "events",
            "--app",
            "web",
            "--severity",
            "warning",
            "--limit",
            "20",
        ])
        .unwrap();
        match cli.command {
            Command::Events(options) => {
                let EventsOptions {
                    app,
                    severity,
                    limit,
                } = *options;
                assert_eq!(app.as_deref(), Some("web"));
                assert_eq!(
                    severity,
                    Some(reliaburger::bun::events::EventSeverity::Warning)
                );
                assert_eq!(limit, 20);
            }
            _ => panic!("expected Events command"),
        }
        assert!(parse(&["relish", "events"]).is_ok());
    }

    #[test]
    fn machine_output_is_refused_only_by_interactive_commands() {
        for args in [
            &["relish", "-o", "json", "tui"][..],
            &["relish", "-o", "yaml", "dashboard"],
            &["relish", "-o", "json", "manual", "chaos"],
            &["relish", "-o", "json", "source"],
            &["relish", "-o", "json", "dev", "shell", "reliaburger-1"],
            &["relish", "-o", "json", "setup"],
            &["relish", "-o", "json", "setup", "--yes"],
        ] {
            let cli = parse(args).unwrap();
            let refusal = output_refusal(&cli.command, cli.output)
                .unwrap_or_else(|| panic!("{args:?} accepted an output format it ignores"));
            assert!(refusal.contains("interactive"), "{refusal}");
        }
        for args in [
            &["relish", "-o", "json", "snapshot", "list", "db"][..],
            &["relish", "-o", "yaml", "upgrade", "status"],
            &[
                "relish", "-o", "json", "token", "create", "--name", "ci", "--role", "deployer",
            ],
            &["relish", "-o", "json", "manual", "examples"],
            &["relish", "-o", "json", "exec", "web", "ls"],
            &["relish", "-o", "json", "status"][..],
            &["relish", "-o", "json", "token", "list"],
            &["relish", "-o", "json", "events"],
            &["relish", "-o", "json", "resolve", "redis"],
            &["relish", "-o", "json", "wtf"],
            &["relish", "-o", "json", "inspect", "web"],
            &["relish", "-o", "json", "routes"],
            &["relish", "-o", "yaml", "logs", "web"],
            &["relish", "-o", "json", "lint", "app.toml"],
            &["relish", "-o", "json", "rollback", "web"],
            &["relish", "-o", "json", "fault", "list"],
            &["relish", "-o", "json", "fault", "kill", "web"],
            &["relish", "-o", "json", "upgrade", "check"],
            &["relish", "-o", "json", "upgrade", "plan", "v0.2.7"],
            &["relish", "-o", "json", "local", "status"],
            &["relish", "-o", "json", "setup", "--quickstart"],
            &[
                "relish",
                "-o",
                "yaml",
                "setup",
                "--quickstart",
                "--nodes",
                "1",
            ],
            &["relish", "-o", "json", "setup", "--ssh", "ubuntu@10.0.0.1"],
            &[
                "relish",
                "-o",
                "json",
                "setup",
                "--ssh",
                "ubuntu@10.0.0.1",
                "--remove",
            ],
            &["relish", "inspect", "web"],
        ] {
            let cli = parse(args).unwrap();
            assert_eq!(output_refusal(&cli.command, cli.output), None, "{args:?}");
        }
    }

    #[test]
    fn an_interactive_command_says_so_when_refusing_json() {
        let cli = parse(&["relish", "-o", "json", "tui"]).unwrap();
        assert_eq!(
            output_refusal(&cli.command, cli.output).as_deref(),
            Some("this command is interactive, so it has no json output; drop --output (or -o)")
        );
    }

    /// Every command line relish accepts, one per runnable command (a leaf,
    /// or a parent whose subcommand is optional), with made-up values for
    /// the arguments it requires.
    fn every_command_line() -> Vec<Vec<String>> {
        use clap::CommandFactory;
        let mut lines = Vec::new();
        let mut root = Cli::command();
        // Building fills in the argument groups that `#[arg(group)]` joins.
        root.build();
        for command in root.get_subcommands() {
            collect_command_lines(command, Vec::new(), &mut lines);
        }
        lines
    }

    fn collect_command_lines(
        command: &clap::Command,
        mut line: Vec<String>,
        lines: &mut Vec<Vec<String>>,
    ) {
        if command.get_name() == "help" {
            return;
        }
        line.push(command.get_name().to_string());
        let subcommands: Vec<_> = command
            .get_subcommands()
            .filter(|sub| sub.get_name() != "help")
            .collect();
        if subcommands.is_empty() || !command.is_subcommand_required_set() {
            let mut runnable = line.clone();
            runnable.extend(required_values(command));
            lines.push(runnable);
        }
        for sub in subcommands {
            collect_command_lines(sub, line.clone(), lines);
        }
    }

    /// Made-up values for `command`'s required arguments and argument groups.
    fn required_values(command: &clap::Command) -> Vec<String> {
        let value = |arg: &clap::Arg| {
            arg.get_possible_values()
                .first()
                .map(|possible| possible.get_name().to_string())
                .unwrap_or_else(|| match arg.get_id().as_str() {
                    // The appliance commands parse each machine as MAC@IP.
                    "machines" => "02:00:00:00:00:01@192.0.2.1".to_string(),
                    _ => "1".to_string(),
                })
        };
        let mut wanted: Vec<&clap::Arg> = command
            .get_arguments()
            .filter(|arg| arg.is_required_set())
            .collect();
        for group in command.get_groups().filter(|group| group.is_required_set()) {
            let members: Vec<_> = group.get_args().collect();
            if wanted.iter().any(|arg| members.contains(&arg.get_id())) {
                continue;
            }
            if let Some(arg) = command
                .get_arguments()
                .find(|arg| members.first() == Some(&arg.get_id()))
            {
                wanted.push(arg);
            }
        }
        let mut values = Vec::new();
        for arg in wanted {
            match arg.get_long() {
                Some(long) if !arg.is_positional() => {
                    values.push(format!("--{long}"));
                    if arg.get_action().takes_values() {
                        values.push(value(arg));
                    }
                }
                _ => values.push(value(arg)),
            }
        }
        values
    }

    /// The only commands that refuse `-o json`: each takes over the
    /// terminal or a browser, or asks its questions as it goes, so it has no
    /// result to print as data. Adding one here is a decision, never a
    /// default.
    const NO_JSON: &[&str] = &[
        // The full-screen TUI.
        "tui",
        // A browser tab serving the dashboard until you stop it.
        "dashboard",
        // The manual's reader, or its browser view with `--web`.
        "manual",
        // The source browser.
        "source",
        // The guided setup, with its questions and live progress.
        "setup",
        // A login shell on a VM.
        "dev shell",
        // Compares each machine's claim key with its console, one
        // question at a time.
        "machines claim",
        // Prints boot log lines as they arrive, until it's stopped.
        "machines logs",
        // Serves installs until it's stopped.
        "netboot",
    ];

    /// The rule behind `output_support`: every command prints JSON unless
    /// [`NO_JSON`] lists it, so a new command can't quietly skip it.
    #[test]
    fn every_command_prints_json_unless_listed_as_an_exception() {
        use clap::CommandFactory;
        let root = Cli::command();
        let lines = every_command_line();
        assert!(lines.len() > 50, "found only {} commands", lines.len());
        let mut unlisted = Vec::new();
        let mut refusing = Vec::new();
        for line in &lines {
            let mut args = vec!["relish".to_string(), "-o".into(), "json".into()];
            args.extend(line.iter().cloned());
            let cli = parse_filling_in(args);
            let support = output_support(&cli.command.expect("a subcommand"));
            if support == OutputSupport::Structured {
                continue;
            }
            let name = command_name(&root, line);
            if !NO_JSON.contains(&name.as_str()) {
                unlisted.push(name.clone());
            }
            refusing.push(name);
        }
        assert!(
            unlisted.is_empty(),
            "these commands refuse -o json without being listed in NO_JSON: {unlisted:?}"
        );
        for listed in NO_JSON {
            assert!(
                refusing.iter().any(|name| name == listed),
                "{listed} is in NO_JSON but prints JSON, or no longer exists"
            );
        }
    }

    /// Parse `args`, adding a made-up value for each argument clap says is
    /// missing: one required only unless another is present, say.
    fn parse_filling_in(mut args: Vec<String>) -> Cli {
        for _ in 0..4 {
            let error = match Cli::try_parse_from(&args) {
                Ok(cli) => return cli,
                Err(error) => error,
            };
            let missing = match (
                error.kind(),
                error.get(clap::error::ContextKind::InvalidArg),
            ) {
                (
                    clap::error::ErrorKind::MissingRequiredArgument,
                    Some(clap::error::ContextValue::Strings(missing)),
                ) => missing.clone(),
                // A bare parent such as `relish batch PATH` shows its help
                // without its positional argument.
                (clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand, _) => {
                    vec!["<VALUE>".to_string()]
                }
                _ => panic!("{args:?} doesn't parse: {error}"),
            };
            // One at a time: two arguments that each stand in for the other
            // are both reported missing.
            if let Some(usage) = missing.first() {
                let mut words = usage.split_whitespace();
                match words.next() {
                    Some(flag) if flag.starts_with("--") => {
                        args.push(flag.to_string());
                        if words.next().is_some() {
                            args.push("1".to_string());
                        }
                    }
                    // A `KEY=VALUE` positional (`relish set env`) needs
                    // the `=`.
                    Some(name) if name.contains('=') => args.push("A=1".to_string()),
                    _ => args.push("1".to_string()),
                }
            }
        }
        panic!("{args:?} still doesn't parse")
    }

    /// A command line's command words, without its made-up values.
    fn command_name(root: &clap::Command, line: &[String]) -> String {
        let mut command = root;
        let mut words = Vec::new();
        for word in line {
            if let Some(sub) = command.find_subcommand(word) {
                words.push(word.as_str());
                command = sub;
            }
        }
        words.join(" ")
    }

    #[test]
    fn parse_stop_command() {
        let cli = parse(&["relish", "stop", "web"]).unwrap();
        assert!(matches!(cli.command, Command::Stop { ref app, .. } if app == "web"));
    }

    #[test]
    fn parse_logs_with_tail() {
        let cli = parse(&["relish", "logs", "web", "--tail", "10"]).unwrap();
        match cli.command {
            Command::Logs(options) => {
                let LogsOptions {
                    name, tail, follow, ..
                } = *options;
                assert_eq!(name, "web");
                assert_eq!(tail, Some(10));
                assert!(!follow);
            }
            _ => panic!("expected Logs command"),
        }
    }

    #[test]
    fn parse_logs_with_follow_short() {
        let cli = parse(&["relish", "logs", "web", "-f"]).unwrap();
        match cli.command {
            Command::Logs(options) => {
                let LogsOptions {
                    name, tail, follow, ..
                } = *options;
                assert_eq!(name, "web");
                assert_eq!(tail, None);
                assert!(follow);
            }
            _ => panic!("expected Logs command"),
        }
    }

    #[test]
    fn parse_logs_with_follow_and_tail() {
        let cli = parse(&["relish", "logs", "web", "--follow", "--tail", "5"]).unwrap();
        match cli.command {
            Command::Logs(options) => {
                let LogsOptions {
                    name, tail, follow, ..
                } = *options;
                assert_eq!(name, "web");
                assert_eq!(tail, Some(5));
                assert!(follow);
            }
            _ => panic!("expected Logs command"),
        }
    }

    #[test]
    fn parse_dev_create_defaults() {
        let cli = parse(&["relish", "dev", "create"]).unwrap();
        match cli.command {
            Command::Dev {
                action:
                    DevAction::Create {
                        nodes,
                        cpus,
                        memory,
                        name,
                        ..
                    },
            } => {
                assert_eq!(nodes, 3);
                assert_eq!(cpus, 2);
                assert_eq!(memory, "2GiB");
                assert_eq!(name, "default");
            }
            _ => panic!("expected Dev Create command"),
        }
    }

    #[test]
    fn parse_dev_create_custom() {
        let cli = parse(&[
            "relish", "dev", "create", "big", "--nodes", "5", "--cpus", "4", "--memory", "4GiB",
        ])
        .unwrap();
        match cli.command {
            Command::Dev {
                action:
                    DevAction::Create {
                        nodes,
                        cpus,
                        memory,
                        name,
                        ..
                    },
            } => {
                assert_eq!(nodes, 5);
                assert_eq!(cpus, 4);
                assert_eq!(memory, "4GiB");
                assert_eq!(name, "big");
            }
            _ => panic!("expected Dev Create command"),
        }
    }

    #[test]
    fn parse_dev_destroy() {
        let cli = parse(&["relish", "dev", "destroy"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Dev {
                action: DevAction::Destroy { .. }
            }
        ));
    }

    #[test]
    fn parse_dev_shell() {
        let cli = parse(&["relish", "dev", "shell", "reliaburger-1"]).unwrap();
        match cli.command {
            Command::Dev {
                action: DevAction::Shell { node },
            } => assert_eq!(node, "reliaburger-1"),
            _ => panic!("expected Dev Shell command"),
        }
    }

    #[test]
    fn netboot_defaults_to_an_hour_on_port_8080_for_every_machine() {
        let cli = parse(&["relish", "netboot", "os"]).unwrap();
        let Command::Netboot {
            dir,
            interface,
            address,
            http_port,
            macs,
            duration,
            key,
            reinstall,
            reinstall_again,
            wipe,
            ipxe,
            mode_dhcp_proxy,
            stream_logs,
            trust_key,
        } = cli.command
        else {
            panic!("expected netboot");
        };
        assert_eq!(
            stream_logs, None,
            "boot logs cross the LAN in cleartext: opt-in"
        );
        assert_eq!(dir, PathBuf::from("os"));
        assert_eq!((interface, address), (None, None));
        assert_eq!(http_port, 8080);
        assert!(macs.is_empty());
        assert_eq!(duration, std::time::Duration::from_secs(3600));
        assert_eq!((key, reinstall, trust_key), (None, false, None));
        assert!(!reinstall_again);
        assert!(wipe.is_empty());
        assert_eq!(ipxe, reliaburger::relish::netboot::IpxeBuild::Snp);
        assert!(
            !mode_dhcp_proxy,
            "serves beside the LAN's router by default"
        );
    }

    #[test]
    fn netboot_streams_boot_logs_when_asked() {
        use reliaburger::relish::netboot::netlog::StreamLogs;
        let stream_logs = |args: &[&str]| {
            let cli = parse(args).unwrap();
            let Command::Netboot {
                dir, stream_logs, ..
            } = cli.command
            else {
                panic!("expected netboot");
            };
            (dir, stream_logs)
        };
        let os = PathBuf::from("os");
        // No value: every line, as before.
        assert_eq!(
            stream_logs(&["relish", "netboot", "os", "--stream-logs"]),
            (os.clone(), Some(StreamLogs::All))
        );
        assert_eq!(
            stream_logs(&["relish", "netboot", "os", "--stream-logs=all"]),
            (os.clone(), Some(StreamLogs::All))
        );
        assert_eq!(
            stream_logs(&["relish", "netboot", "os", "--stream-logs=units"]),
            (os.clone(), Some(StreamLogs::Units))
        );
        // The value needs `=`, so a directory after the flag stays the
        // directory.
        assert_eq!(
            stream_logs(&["relish", "netboot", "--stream-logs", "lab"]),
            (PathBuf::from("lab"), Some(StreamLogs::All))
        );
        assert!(parse(&["relish", "netboot", "os", "--stream-logs=kernel"]).is_err());
    }

    #[test]
    fn machines_logs_listens_on_the_default_route_or_a_named_interface() {
        let logs = |args: &[&str]| match Cli::try_parse_from(args).map(|cli| cli.command) {
            Ok(Some(Command::Machines {
                action: Some(MachinesAction::Logs { interface, dir }),
                ..
            })) => Ok((interface, dir)),
            Ok(_) => panic!("not machines logs"),
            Err(error) => Err(error),
        };
        assert_eq!(logs(&["relish", "machines", "logs"]).unwrap(), (None, None));
        assert_eq!(
            logs(&[
                "relish",
                "machines",
                "logs",
                "--interface",
                "en7",
                "--dir",
                "os"
            ])
            .unwrap(),
            (Some("en7".to_string()), Some(PathBuf::from("os")))
        );
        assert!(logs(&["relish", "machines", "logs", "--interface"]).is_err());
    }

    #[test]
    fn netboot_leaves_port_67_to_a_dhcp_server_on_this_machine_when_asked() {
        let cli = parse(&["relish", "netboot", "os", "--mode-dhcp-proxy"]).unwrap();
        let Command::Netboot {
            mode_dhcp_proxy, ..
        } = cli.command
        else {
            panic!("expected netboot");
        };
        assert!(mode_dhcp_proxy);
    }

    #[test]
    fn netboot_serves_the_full_ipxe_build_when_asked_and_refuses_others() {
        let cli = parse(&["relish", "netboot", "os", "--ipxe", "full"]).unwrap();
        let Command::Netboot { ipxe, .. } = cli.command else {
            panic!("expected netboot");
        };
        assert_eq!(ipxe, reliaburger::relish::netboot::IpxeBuild::Full);
        assert!(parse(&["relish", "netboot", "os", "--ipxe", "undi"]).is_err());
    }

    #[test]
    fn netboot_takes_an_interface_macs_a_time_limit_and_a_lab_key() {
        let cli = parse(&[
            "relish",
            "netboot",
            "art",
            "--interface",
            "eth0",
            "--mac",
            "52:54:00:12:34:56",
            "--mac",
            "52-54-00-12-34-57",
            "--for",
            "30m",
            "--http-port",
            "8081",
            "--key",
            "art/spike-signing-key.pub.pem",
            "--reinstall",
            "--wipe",
            "52:54:00:12:34:56",
            "--wipe",
            "6C-4B-90-00-00-01",
        ])
        .unwrap();
        let Command::Netboot {
            interface,
            macs,
            duration,
            http_port,
            key,
            reinstall,
            wipe,
            ..
        } = cli.command
        else {
            panic!("expected netboot");
        };
        assert_eq!(interface.as_deref(), Some("eth0"));
        assert_eq!(macs.len(), 2);
        assert_eq!(macs[1].to_string(), "52:54:00:12:34:57");
        assert_eq!(duration, std::time::Duration::from_secs(1800));
        assert_eq!(http_port, 8081);
        assert_eq!(key, Some(PathBuf::from("art/spike-signing-key.pub.pem")));
        assert!(reinstall);
        let wipe: Vec<String> = wipe.iter().map(|m| m.to_string()).collect();
        assert_eq!(wipe, ["52:54:00:12:34:56", "6c:4b:90:00:00:01"]);
    }

    /// #2885: --reinstall-again overrides --reinstall's hold on machines a
    /// recent --reinstall run installed, so it means nothing alone.
    #[test]
    fn netboot_reinstall_again_needs_reinstall() {
        assert!(parse(&["relish", "netboot", "os", "--reinstall-again"]).is_err());
        let cli = parse(&[
            "relish",
            "netboot",
            "os",
            "--reinstall",
            "--reinstall-again",
        ])
        .unwrap();
        let Command::Netboot {
            reinstall,
            reinstall_again,
            ..
        } = cli.command
        else {
            panic!("expected netboot");
        };
        assert!(reinstall && reinstall_again);
    }

    #[test]
    fn netboot_refuses_a_bad_mac_a_bad_duration_and_both_interface_flags() {
        assert!(parse(&["relish", "netboot", "os", "--mac", "nope"]).is_err());
        assert!(parse(&["relish", "netboot", "os", "--wipe", "nope"]).is_err());
        // --wipe always names a machine: there's no wipe-everything switch.
        assert!(parse(&["relish", "netboot", "os", "--wipe"]).is_err());
        assert!(parse(&["relish", "netboot", "os", "--for", "1w"]).is_err());
        assert!(
            parse(&[
                "relish",
                "netboot",
                "os",
                "--interface",
                "eth0",
                "--address",
                "192.168.1.20"
            ])
            .is_err()
        );
        assert!(parse(&["relish", "netboot"]).is_err());
    }

    #[test]
    fn parse_images_command() {
        let cli = parse(&["relish", "images"]).unwrap();
        assert!(matches!(cli.command, Command::Images { action: None }));
    }

    /// #697: `relish images delete`, and `relish image delete` beside the
    /// appliance OS image commands.
    #[test]
    fn parse_image_delete_under_either_spelling() {
        let cli = parse(&["relish", "images", "delete", "team/web:v1"]).unwrap();
        match cli.command {
            Command::Images {
                action: Some(ImagesAction::Delete { reference }),
            } => assert_eq!(reference, "team/web:v1"),
            _ => panic!("expected images delete"),
        }
        let cli = parse(&["relish", "image", "delete", "team/web:v1"]).unwrap();
        match cli.command {
            Command::Image {
                action: ImageAction::Delete { reference },
            } => assert_eq!(reference, "team/web:v1"),
            _ => panic!("expected image delete"),
        }
    }

    #[test]
    fn parse_top_command() {
        let cli = parse(&["relish", "top"]).unwrap();
        assert!(matches!(cli.command, Command::Top));
    }

    #[test]
    fn parse_metrics_command_defaults_and_flags() {
        let cli = parse(&["relish", "metrics", "web"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Metrics(ref options)
                if options.app == "web"
                    && options.namespace == "default"
                    && options.name.is_none()
                    && options.since == "15m"
                    && !options.by_load
        ));
        let cli = parse(&["relish", "metrics", "web", "--by-load"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Metrics(ref options) if options.by_load
        ));
        let cli = parse(&[
            "relish",
            "metrics",
            "web",
            "--namespace",
            "shop",
            "--name",
            "http_requests_total",
            "--since",
            "1h",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Metrics(ref options)
                if options.namespace == "shop"
                    && options.name.as_deref() == Some("http_requests_total")
                    && options.since == "1h"
        ));
    }

    #[test]
    fn parse_logs_with_grep() {
        let cli = parse(&["relish", "logs", "web", "--grep", "ERROR"]).unwrap();
        match cli.command {
            Command::Logs(options) => assert_eq!(options.grep.as_deref(), Some("ERROR")),
            _ => panic!("expected Logs command"),
        }
    }

    #[test]
    fn parse_logs_with_since() {
        let cli = parse(&["relish", "logs", "web", "--since", "1h"]).unwrap();
        match cli.command {
            Command::Logs(options) => assert_eq!(options.since.as_deref(), Some("1h")),
            _ => panic!("expected Logs command"),
        }
    }

    #[test]
    fn parse_cancel_deploy_requires_an_operation_id() {
        let cli = parse(&["relish", "cancel-deploy", "deploy-123"]).unwrap();
        assert!(
            matches!(cli.command, Command::CancelDeploy { operation_id } if operation_id == "deploy-123")
        );
        assert!(parse(&["relish", "cancel-deploy"]).is_err());
    }

    #[test]
    fn parse_deploy_command() {
        let cli = parse(&["relish", "deploy", "app.toml"]).unwrap();
        assert!(matches!(cli.command, Command::Deploy { .. }));
    }

    #[test]
    fn parse_history_command() {
        let cli = parse(&["relish", "history", "web"]).unwrap();
        match cli.command {
            Command::History { app, namespace } => {
                assert_eq!(app, "web");
                assert_eq!(namespace, "default");
            }
            _ => panic!("expected History"),
        }
    }

    #[test]
    fn parse_history_command_with_namespace() {
        let cli = parse(&["relish", "history", "web", "--namespace", "team-a"]).unwrap();
        match cli.command {
            Command::History { app, namespace } => {
                assert_eq!(app, "web");
                assert_eq!(namespace, "team-a");
            }
            _ => panic!("expected History"),
        }
    }

    #[test]
    fn parse_rollback_command() {
        let cli = parse(&["relish", "rollback", "web"]).unwrap();
        match cli.command {
            Command::Rollback { app, .. } => assert_eq!(app, "web"),
            _ => panic!("expected Rollback"),
        }
    }

    #[test]
    fn parse_lint_command() {
        let cli = parse(&["relish", "lint", "app.toml"]).unwrap();
        assert!(matches!(cli.command, Command::Lint { .. }));
    }

    #[test]
    fn parse_compile_command() {
        let cli = parse(&["relish", "compile", "configs/"]).unwrap();
        assert!(matches!(cli.command, Command::Compile { .. }));
    }

    #[test]
    fn parse_diff_command_two_paths() {
        let cli = parse(&["relish", "diff", "old.toml", "new.toml"]).unwrap();
        match cli.command {
            Command::Diff { path_a, path_b } => {
                assert_eq!(path_a.to_str().unwrap(), "old.toml");
                assert_eq!(path_b.unwrap().to_str().unwrap(), "new.toml");
            }
            _ => panic!("expected Diff command"),
        }
    }

    #[test]
    fn parse_diff_command_one_path() {
        let cli = parse(&["relish", "diff", "old.toml"]).unwrap();
        match cli.command {
            Command::Diff { path_b, .. } => assert!(path_b.is_none()),
            _ => panic!("expected Diff command"),
        }
    }

    #[test]
    fn parse_fmt_command() {
        let cli = parse(&["relish", "fmt", "app.toml"]).unwrap();
        match cli.command {
            Command::Fmt { check, .. } => assert!(!check),
            _ => panic!("expected Fmt command"),
        }
    }

    #[test]
    fn parse_fmt_check_flag() {
        let cli = parse(&["relish", "fmt", "app.toml", "--check"]).unwrap();
        match cli.command {
            Command::Fmt { check, .. } => assert!(check),
            _ => panic!("expected Fmt command"),
        }
    }

    // -----------------------------------------------------------------------
    // Fault subcommand tests
    // -----------------------------------------------------------------------

    #[test]
    fn parse_fault_delay() {
        let cli = parse(&["relish", "fault", "delay", "redis", "200ms"]).unwrap();
        match cli.command {
            Command::Fault {
                action: FaultAction::Delay(options),
            } => {
                let FaultDelayArgs { target, delay, .. } = *options;
                assert_eq!(target, "redis");
                assert_eq!(delay, "200ms");
            }
            _ => panic!("expected Fault Delay"),
        }
    }

    #[test]
    fn parse_fault_delay_from_one_source() {
        let cli = parse(&[
            "relish", "fault", "delay", "redis", "300ms", "--from", "frontend",
        ])
        .unwrap();
        match cli.command {
            Command::Fault {
                action: FaultAction::Delay(options),
            } => assert_eq!(options.from.as_deref(), Some("frontend")),
            _ => panic!("expected Fault Delay"),
        }
    }

    #[test]
    fn parse_fault_delay_with_jitter_and_duration() {
        let cli = parse(&[
            "relish",
            "fault",
            "delay",
            "redis",
            "200ms",
            "--jitter",
            "50ms",
            "--duration",
            "5m",
        ])
        .unwrap();
        match cli.command {
            Command::Fault {
                action: FaultAction::Delay(options),
            } => {
                let FaultDelayArgs {
                    target,
                    delay,
                    jitter,
                    duration,
                    ..
                } = *options;
                assert_eq!(target, "redis");
                assert_eq!(delay, "200ms");
                assert_eq!(jitter.as_deref(), Some("50ms"));
                assert_eq!(duration.as_deref(), Some("5m"));
            }
            _ => panic!("expected Fault Delay"),
        }
    }

    #[test]
    fn parse_fault_drop() {
        let cli = parse(&["relish", "fault", "drop", "api", "10%"]).unwrap();
        match cli.command {
            Command::Fault {
                action:
                    FaultAction::Drop {
                        target, percentage, ..
                    },
            } => {
                assert_eq!(target, "api");
                assert_eq!(percentage, "10%");
            }
            _ => panic!("expected Fault Drop"),
        }
    }

    #[test]
    fn parse_fault_dns_nxdomain() {
        let cli = parse(&["relish", "fault", "dns", "redis", "nxdomain"]).unwrap();
        match cli.command {
            Command::Fault {
                action:
                    FaultAction::Dns {
                        target, fault_type, ..
                    },
            } => {
                assert_eq!(target, "redis");
                assert_eq!(fault_type, "nxdomain");
            }
            _ => panic!("expected Fault Dns"),
        }
    }

    #[test]
    fn parse_fault_partition_with_from() {
        let cli = parse(&["relish", "fault", "partition", "web", "--from", "payment"]).unwrap();
        match cli.command {
            Command::Fault {
                action: FaultAction::Partition { target, from, .. },
            } => {
                assert_eq!(target, "web");
                assert_eq!(from.as_deref(), Some("payment"));
            }
            _ => panic!("expected Fault Partition"),
        }
    }

    #[test]
    fn parse_fault_kill() {
        let cli = parse(&["relish", "fault", "kill", "web", "--count", "2"]).unwrap();
        match cli.command {
            Command::Fault {
                action: FaultAction::Kill { target, count, .. },
            } => {
                assert_eq!(target, "web");
                assert_eq!(count, 2);
            }
            _ => panic!("expected Fault Kill"),
        }
    }

    #[test]
    fn parse_fault_kill_default_count() {
        let cli = parse(&["relish", "fault", "kill", "web"]).unwrap();
        match cli.command {
            Command::Fault {
                action: FaultAction::Kill { count, .. },
            } => assert_eq!(count, 1),
            _ => panic!("expected Fault Kill"),
        }
    }

    #[test]
    fn parse_fault_pause() {
        let cli = parse(&["relish", "fault", "pause", "web"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Fault {
                action: FaultAction::Pause { .. }
            }
        ));
    }

    #[test]
    fn parse_fault_node_kill_with_flags() {
        let cli = parse(&[
            "relish",
            "fault",
            "node-kill",
            "node-05",
            "--containers",
            "--include-leader",
            "--duration",
            "30s",
            "--acknowledge",
        ])
        .unwrap();
        match cli.command {
            Command::Fault {
                action: FaultAction::NodeKill(options),
            } => {
                let FaultNodeKillArgs {
                    target,
                    containers,
                    include_leader,
                    acknowledge,
                    duration,
                    ..
                } = *options;
                assert_eq!(target, "node-05");
                assert!(containers);
                assert!(include_leader);
                assert!(acknowledge);
                assert_eq!(duration.as_deref(), Some("30s"));
            }
            _ => panic!("expected Fault NodeKill"),
        }
    }

    #[test]
    fn parse_fault_node_pressure_with_server_gated_targets() {
        let cli = parse(&[
            "relish",
            "fault",
            "node-pressure",
            "worker-2",
            "--cpu",
            "80%",
            "--memory",
            "90%",
            "--duration",
            "30s",
            "--acknowledge",
        ])
        .unwrap();
        match cli.command {
            Command::Fault {
                action: FaultAction::NodePressure(options),
            } => {
                let FaultNodePressureArgs {
                    target,
                    cpu,
                    memory,
                    duration,
                    acknowledge,
                    ..
                } = *options;
                assert_eq!(target, "worker-2");
                assert_eq!(cpu, "80%");
                assert_eq!(memory, "90%");
                assert_eq!(duration.as_deref(), Some("30s"));
                assert!(acknowledge);
            }
            _ => panic!("expected Fault NodePressure"),
        }
    }

    #[test]
    fn parse_fault_list() {
        let cli = parse(&["relish", "fault", "list"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Fault {
                action: FaultAction::List
            }
        ));
    }

    #[test]
    fn parse_fault_clear_all() {
        let cli = parse(&["relish", "fault", "clear"]).unwrap();
        match cli.command {
            Command::Fault {
                action: FaultAction::Clear { target, .. },
            } => assert!(target.is_none()),
            _ => panic!("expected Fault Clear"),
        }
    }

    #[test]
    fn parse_fault_clear_a_whole_namespace() {
        let cli = parse(&["relish", "fault", "clear", "--namespace", "team-a"]).unwrap();
        match cli.command {
            Command::Fault {
                action:
                    FaultAction::Clear {
                        target, namespace, ..
                    },
            } => {
                assert!(target.is_none());
                assert_eq!(namespace.as_deref(), Some("team-a"));
            }
            _ => panic!("expected Fault Clear"),
        }
    }

    #[test]
    fn parse_fault_clear_by_id() {
        let cli = parse(&["relish", "fault", "clear", "42"]).unwrap();
        match cli.command {
            Command::Fault {
                action: FaultAction::Clear { target, .. },
            } => assert_eq!(target.as_deref(), Some("42")),
            _ => panic!("expected Fault Clear"),
        }
    }

    /// #2877: a clear with no target needs nothing else. `--node` narrows it
    /// on its own, and the one confirmation is `--yes` (`--acknowledge`
    /// is the same flag), never required.
    #[test]
    fn parse_fault_clear_needs_no_target_node_or_confirmation() {
        for args in [
            &["relish", "fault", "clear"][..],
            &["relish", "fault", "clear", "--yes"],
            &["relish", "fault", "clear", "-y"],
            &["relish", "fault", "clear", "--acknowledge"],
            &["relish", "fault", "clear", "--node", "node-2"],
            &[
                "relish", "-o", "json", "fault", "clear", "-n", "shop", "--yes",
            ],
            &["relish", "fault", "clear", "web", "--node", "node-2"],
        ] {
            let cli = parse(args).unwrap_or_else(|error| panic!("{args:?}: {error}"));
            assert!(
                matches!(
                    cli.command,
                    Command::Fault {
                        action: FaultAction::Clear { .. }
                    }
                ),
                "{args:?}"
            );
        }
        let cli = parse(&["relish", "fault", "clear", "--node", "node-2", "--yes"]).unwrap();
        match cli.command {
            Command::Fault {
                action:
                    FaultAction::Clear {
                        target, node, yes, ..
                    },
            } => {
                assert!(target.is_none());
                assert_eq!(node.as_deref(), Some("node-2"));
                assert!(yes);
            }
            _ => panic!("expected Fault Clear"),
        }
    }

    #[test]
    fn parse_fault_clear_on_node_requires_explicit_targeting() {
        let cli = parse(&[
            "relish",
            "fault",
            "clear",
            "42",
            "--node",
            "node-05",
            "--acknowledge",
        ])
        .unwrap();
        match cli.command {
            Command::Fault {
                action: FaultAction::Clear { target, .. },
            } => assert_eq!(target.as_deref(), Some("42")),
            _ => panic!("expected Fault Clear"),
        }
    }

    #[test]
    fn parse_build_command() {
        let cli = parse(&["relish", "build", "build.toml"]).unwrap();
        match cli.command {
            Command::Build {
                timeout,
                registry_port,
                ..
            } => {
                assert_eq!(timeout, 960);
                assert_eq!(registry_port, None);
            }
            _ => panic!("expected Build"),
        }
    }

    #[test]
    fn parse_batch_status_wait_flags() {
        let cli = parse(&["relish", "batch-status", "7", "--wait", "--timeout", "30"]).unwrap();
        match cli.command {
            Command::BatchStatus { id, wait, timeout } => {
                assert_eq!(id, 7);
                assert!(wait);
                assert_eq!(timeout, 30);
            }
            _ => panic!("expected BatchStatus"),
        }
    }

    #[test]
    fn parse_batch_command() {
        let cli = parse(&["relish", "batch", "jobs.toml"]).unwrap();
        match cli.command {
            Command::Batch {
                action,
                path,
                idempotency_key,
            } => {
                assert!(action.is_none());
                assert_eq!(path, Some(PathBuf::from("jobs.toml")));
                assert!(idempotency_key.is_none());
            }
            _ => panic!("expected Batch"),
        }
    }

    #[test]
    fn parse_batch_subcommands() {
        let cli = parse(&["relish", "batch", "cancel", "7"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Batch {
                action: Some(BatchAction::Cancel { id: 7 }),
                path: None,
                ..
            }
        ));
        let cli = parse(&["relish", "batch", "results", "7", "--failed"]).unwrap();
        match cli.command {
            Command::Batch {
                action:
                    Some(BatchAction::Results {
                        id, failed, limit, ..
                    }),
                ..
            } => {
                assert_eq!((id, failed), (7, true));
                assert_eq!(limit, reliaburger::bun::task_array_api::DEFAULT_RESULT_ROWS);
            }
            _ => panic!("expected batch results"),
        }
        let cli = parse(&["relish", "batch", "logs", "7", "--index", "42"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Batch {
                action: Some(BatchAction::Logs { id: 7, index: 42 }),
                ..
            }
        ));
        assert!(
            parse(&["relish", "batch", "logs", "7"]).is_err(),
            "--index is required"
        );
    }

    #[test]
    fn parse_run_batch_with_arguments_after_the_separator() {
        let cli = parse(&[
            "relish",
            "run",
            "--batch",
            "render",
            "--count",
            "1000000",
            "--exec",
            "/usr/local/bin/rb-task",
            "--max-failed",
            "10",
            "--env",
            "MODE=fast",
            "--",
            "--frame",
            "{index}",
        ])
        .unwrap();
        match cli.command {
            Command::Run(options) => {
                let RunOptions {
                    batch,
                    count,
                    exec,
                    chunk,
                    max_attempts,
                    max_failed,
                    timeout,
                    concurrency,
                    namespace,
                    env,
                    args,
                    ..
                } = *options;
                assert_eq!(batch, "render");
                assert_eq!(count, 1_000_000);
                assert_eq!(exec, Some(PathBuf::from("/usr/local/bin/rb-task")));
                assert_eq!(chunk, 1024);
                assert_eq!(max_attempts, 3);
                assert_eq!(max_failed, Some(10));
                assert_eq!(timeout, 600);
                assert_eq!(concurrency, None);
                assert_eq!(namespace, "default");
                assert_eq!(env, vec!["MODE=fast"]);
                assert_eq!(args, vec!["--frame", "{index}"]);
            }
            _ => panic!("expected Run"),
        }
        assert!(
            parse(&["relish", "run", "--count", "3", "--exec", "/bin/true"]).is_err(),
            "--batch is required"
        );
    }

    #[test]
    fn parse_run_container_isolation() {
        let cli = parse(&[
            "relish",
            "run",
            "--batch",
            "many",
            "--image",
            "fixture",
            "--runtime",
            "shared-runc",
            "--",
            "/bin/true",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Run(ref options)
                if options.runtime == reliaburger::config::job::JobRuntime::SharedRunc
        ));
        assert!(
            parse(&[
                "relish",
                "run",
                "--batch",
                "many",
                "--image",
                "fixture",
                "--runtime",
                "unknown"
            ])
            .is_err()
        );
    }

    #[test]
    fn parse_volumes_commands() {
        let cli = parse(&["relish", "volumes", "--orphaned", "-n", "prod"]).unwrap();
        match cli.command {
            Command::Volumes {
                action: None,
                namespace,
                orphaned,
            } => {
                assert_eq!(namespace.as_deref(), Some("prod"));
                assert!(orphaned);
            }
            _ => panic!("expected a volumes listing"),
        }

        let cli = parse(&[
            "relish", "volumes", "delete", "web", "/data", "-n", "prod", "--node", "node-2",
            "--yes",
        ])
        .unwrap();
        match cli.command {
            Command::Volumes {
                action:
                    Some(VolumesAction::Delete {
                        app,
                        volume,
                        namespace,
                        node,
                        yes,
                    }),
                ..
            } => {
                assert_eq!(app, "web");
                assert_eq!(volume, "/data");
                assert_eq!(namespace, "prod");
                assert_eq!(node.as_deref(), Some("node-2"));
                assert!(yes);
            }
            _ => panic!("expected a volume delete"),
        }
        // Without --yes, the command asks (or refuses with nowhere to ask).
        match parse(&["relish", "volumes", "delete", "web", "/data"])
            .unwrap()
            .command
        {
            Command::Volumes {
                action: Some(VolumesAction::Delete { yes, .. }),
                ..
            } => assert!(!yes),
            _ => panic!("expected a volume delete"),
        }

        // A failover names its app, and may name its standby.
        match parse(&[
            "relish", "volumes", "failover", "db", "--to", "node-2", "--yes",
        ])
        .unwrap()
        .command
        {
            Command::Volumes {
                action:
                    Some(VolumesAction::Failover {
                        app,
                        namespace,
                        to,
                        yes,
                    }),
                ..
            } => {
                assert_eq!(app, "db");
                assert_eq!(namespace, "default");
                assert_eq!(to.as_deref(), Some("node-2"));
                assert!(yes);
            }
            _ => panic!("expected a failover"),
        }
        assert!(parse(&["relish", "volumes", "failover"]).is_err());

        // A removal names its volume: there is no "delete them all".
        assert!(parse(&["relish", "volumes", "delete", "web"]).is_err());
        assert!(parse(&["relish", "volumes", "delete"]).is_err());
    }

    #[test]
    fn parse_snapshot_commands() {
        let cli = parse(&[
            "relish", "snapshot", "create", "db", "-n", "prod", "--volume", "/data",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Snapshot {
                action: SnapshotAction::Create { .. }
            }
        ));

        let cli = parse(&["relish", "snapshot", "restore", "db", "1752000000"]).unwrap();
        match cli.command {
            Command::Snapshot {
                action:
                    SnapshotAction::Restore {
                        app,
                        name,
                        namespace,
                        volume,
                        from,
                        ..
                    },
            } => {
                assert_eq!(app, "db");
                assert_eq!(name.as_deref(), Some("1752000000"));
                assert_eq!(namespace, "default");
                assert_eq!(volume, None);
                assert_eq!(from, None);
            }
            _ => panic!("expected a snapshot restore command"),
        }

        // #2115: from an object store, onto a node, with no snapshot name.
        let cli = parse(&[
            "relish",
            "snapshot",
            "restore",
            "db",
            "--from",
            "s3://backups/rb",
            "--archive",
            "default/db/a/data/manifests/1-x.json",
            "--to",
            "node-2",
            "--node-is-off",
            "node-1",
        ])
        .unwrap();
        match cli.command {
            Command::Snapshot {
                action:
                    SnapshotAction::Restore {
                        name,
                        from,
                        archive,
                        to,
                        node_is_off,
                        ..
                    },
            } => {
                assert_eq!(name, None);
                assert_eq!(from.as_deref(), Some("s3://backups/rb"));
                assert_eq!(archive, vec!["default/db/a/data/manifests/1-x.json"]);
                assert_eq!(to.as_deref(), Some("node-2"));
                assert_eq!(node_is_off.as_deref(), Some("node-1"));
            }
            _ => panic!("expected a restore from an object store"),
        }
        assert!(parse(&["relish", "snapshot", "restore", "db"]).is_err());
        assert!(parse(&["relish", "snapshot", "restore", "db", "--to", "n2"]).is_err());
        assert!(
            parse(&[
                "relish",
                "snapshot",
                "restore",
                "db",
                "1752",
                "--from",
                "file:///b"
            ])
            .is_err()
        );

        let cli = parse(&[
            "relish",
            "snapshot",
            "delete",
            "db",
            "1752000000",
            "--volume",
            "/wal",
        ])
        .unwrap();
        match cli.command {
            Command::Snapshot {
                action: SnapshotAction::Delete { volume, .. },
            } => assert_eq!(volume.as_deref(), Some("/wal")),
            _ => panic!("expected a snapshot delete command"),
        }
    }

    #[test]
    fn token_flag_parses_globally() {
        // --token is accepted after the subcommand (global).
        let cli = parse(&["relish", "status", "--token", "rbrg_abc"]).unwrap();
        assert_eq!(cli.token.as_deref(), Some("rbrg_abc"));
        // Absent by default.
        let cli = parse(&["relish", "status"]).unwrap();
        assert!(cli.token.is_none());
    }

    #[test]
    fn endpoint_flag_parses_globally() {
        let cli = Cli::try_parse_from([
            "relish",
            "status",
            "--endpoint",
            "https://node-01.example:9117",
        ])
        .unwrap();
        assert_eq!(
            cli.endpoint.as_deref(),
            Some("https://node-01.example:9117")
        );
    }

    #[test]
    fn endpoint_flag_rejects_remote_plaintext() {
        let result = Cli::try_parse_from([
            "relish",
            "status",
            "--endpoint",
            "http://node-01.example:9117",
        ]);
        let error = match result {
            Ok(_) => panic!("remote plaintext endpoint should be rejected"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("HTTPS"));
    }

    #[test]
    fn parse_manual_defaults_to_the_reader() {
        let cli = parse(&["relish", "manual"]).unwrap();
        match cli.command {
            Command::Manual {
                web,
                port,
                ref chapter,
                ref action,
            } => {
                assert!(!web);
                assert_eq!(port, 8642);
                assert!(chapter.is_none());
                assert!(action.is_none());
            }
            _ => panic!("expected Manual command"),
        }
    }

    #[test]
    fn parse_manual_web_with_port() {
        let cli = parse(&["relish", "manual", "--web", "--port", "0"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Manual {
                web: true,
                port: 0,
                chapter: None,
                action: None,
            }
        ));
    }

    #[test]
    fn parse_manual_chapter_and_keep_examples_a_subcommand() {
        let cli = parse(&["relish", "manual", "tour"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Manual { chapter: Some(ref chapter), action: None, .. } if chapter == "tour"
        ));
        let cli = parse(&["relish", "manual", "examples"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Manual {
                chapter: None,
                action: Some(ManualAction::Examples { .. }),
                ..
            }
        ));
    }

    #[test]
    fn parse_manual_examples_with_dir() {
        let cli = parse(&["relish", "manual", "examples", "--dir", "/tmp/burger"]).unwrap();
        match cli.command {
            Command::Manual {
                action: Some(ManualAction::Examples { ref dir }),
                ..
            } => assert_eq!(dir.to_str(), Some("/tmp/burger")),
            _ => panic!("expected Manual Examples command"),
        }
    }

    #[test]
    fn parse_source_without_query() {
        let cli = parse(&["relish", "source"]).unwrap();
        assert!(matches!(cli.command, Command::Source { query: None }));
    }

    #[test]
    fn source_has_no_hidden_extract_flag() {
        // Extraction moved to `relish agent source extract` (#1571).
        assert!(parse(&["relish", "source", "--extract", "/tmp/source"]).is_err());
    }

    #[test]
    fn parse_source_with_seed_query() {
        let cli = parse(&["relish", "source", "ebpf"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Source { query: Some(ref q), .. } if q == "ebpf"
        ));
    }

    #[test]
    fn parse_setup_defaults() {
        let cli = parse(&["relish", "setup"]).unwrap();
        match cli.command {
            Command::Setup(options) => {
                let SetupOptions {
                    yes,
                    ref dir,
                    ref release_url,
                    ref binary_dir,
                    ..
                } = *options;
                assert!(!yes);
                assert_eq!(dir.to_str(), Some("."));
                assert_eq!(
                    release_url,
                    reliaburger::relish::upgrade::DEFAULT_RELEASE_URL
                );
                assert!(binary_dir.is_none());
            }
            _ => panic!("expected Setup command"),
        }
    }

    #[test]
    fn parse_setup_with_flags() {
        let cli = parse(&[
            "relish",
            "setup",
            "--yes",
            "--dir",
            "/tmp/burger",
            "--binary-dir",
            "/opt/reliaburger/bin",
        ])
        .unwrap();
        match cli.command {
            Command::Setup(options) => {
                let SetupOptions {
                    yes,
                    ref dir,
                    ref binary_dir,
                    ..
                } = *options;
                assert!(yes);
                assert_eq!(dir.to_str(), Some("/tmp/burger"));
                assert_eq!(
                    binary_dir.as_ref().and_then(|p| p.to_str()),
                    Some("/opt/reliaburger/bin")
                );
            }
            _ => panic!("expected Setup command"),
        }
    }

    #[test]
    fn parse_join_token_create_with_a_bounded_ttl() {
        let cli = Cli::try_parse_from([
            "relish",
            "join-token",
            "create",
            "--node-id",
            "node-02",
            "--ttl",
            "30m",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::JoinToken {
                action: JoinTokenAction::Create { ttl: 1_800, .. }
            })
        ));
        // TTL defaults to 15m when omitted; node id is required.
        let cli = Cli::try_parse_from(["relish", "join-token", "create", "--node-id", "node-02"])
            .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::JoinToken {
                action: JoinTokenAction::Create { ttl: 900, .. }
            })
        ));
        // --node-id is mandatory: a token must be bound to exactly one node.
        assert!(Cli::try_parse_from(["relish", "join-token", "create"]).is_err());
        assert!(
            Cli::try_parse_from([
                "relish",
                "join-token",
                "create",
                "--node-id",
                "node-02",
                "--ttl",
                "0s"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "relish",
                "join-token",
                "create",
                "--node-id",
                "node-02",
                "--ttl",
                "61m"
            ])
            .is_err()
        );
    }

    #[test]
    fn job_submissions_accept_an_idempotency_key_for_a_retry() {
        let cli = parse(&[
            "relish",
            "run",
            "--batch",
            "render",
            "--image",
            "fixture:v1",
            "--idempotency-key",
            "retry-7",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Run(ref options) if options.idempotency_key.as_deref() == Some("retry-7")
        ));
        let cli = parse(&[
            "relish",
            "batch",
            "jobs.toml",
            "--idempotency-key",
            "retry-7",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Batch { idempotency_key: Some(ref key), .. } if key == "retry-7"
        ));
        let cli = parse(&[
            "relish",
            "batch",
            "submit",
            "jobs.toml",
            "--idempotency-key",
            "retry-7",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Batch {
                action: Some(BatchAction::Submit { idempotency_key: Some(ref key), .. }),
                ..
            } if key == "retry-7"
        ));
        // A dry run sends nothing, so a key would be meaningless.
        assert!(
            parse(&[
                "relish",
                "batch",
                "submit",
                "jobs.toml",
                "--dry-run",
                "--idempotency-key",
                "k",
            ])
            .is_err()
        );
    }

    #[test]
    fn no_help_text_cites_an_issue() {
        use clap::CommandFactory;
        let found = reliaburger::relish::command_reference::issue_citations(&mut Cli::command());
        assert!(found.is_empty(), "{}", found.join("\n"));
    }

    #[test]
    fn job_help_text_matches_what_the_commands_do() {
        use clap::CommandFactory;
        let mut cli = Cli::command();
        let mut help = String::new();
        for path in [
            &["run"][..],
            &["batch-status"],
            &["batch", "logs"],
            &["batch", "submit"],
        ] {
            let mut command = &mut cli;
            for name in path {
                command = command.find_subcommand_mut(name).unwrap();
            }
            help.push_str(&format!("=== relish {} ===\n", path.join(" ")));
            help.push_str(&command.render_long_help().to_string());
            help.push('\n');
        }
        insta::assert_snapshot!(help);
    }
}
