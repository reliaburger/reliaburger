/// `relish fault` — CLI fault injection commands (Smoker).
///
/// Each subcommand maps to a `FaultRequest` that is sent to the agent
/// via the HTTP API. The agent evaluates safety rails and activates
/// the fault if approved.
use std::time::Duration;

use super::RelishError;
use super::client::BunClient;
use super::output::{Message, OutputFormat, print_output};
use crate::smoker::types::{FaultRequest, FaultSummary, FaultType};

/// Default fault duration when --duration is omitted.
const DEFAULT_DURATION: Duration = Duration::from_secs(600); // 10 minutes

/// Parse a duration string like "5s", "30s", "5m", "1h".
pub fn parse_duration(s: &str) -> Result<Duration, RelishError> {
    let s = s.trim();
    if let Some(rest) = s.strip_suffix("ms") {
        let ms: u64 = rest.parse().map_err(|_| RelishError::ApiError {
            status: 0,
            body: format!("invalid duration: {s}"),
        })?;
        return Ok(Duration::from_millis(ms));
    }
    if let Some(rest) = s.strip_suffix('s') {
        let secs: u64 = rest.parse().map_err(|_| RelishError::ApiError {
            status: 0,
            body: format!("invalid duration: {s}"),
        })?;
        return Ok(Duration::from_secs(secs));
    }
    if let Some(rest) = s.strip_suffix('m') {
        let mins: u64 = rest.parse().map_err(|_| RelishError::ApiError {
            status: 0,
            body: format!("invalid duration: {s}"),
        })?;
        let seconds = mins.checked_mul(60).ok_or_else(|| RelishError::ApiError {
            status: 0,
            body: format!("duration {s} exceeds the supported seconds range"),
        })?;
        return Ok(Duration::from_secs(seconds));
    }
    if let Some(rest) = s.strip_suffix('h') {
        let hours: u64 = rest.parse().map_err(|_| RelishError::ApiError {
            status: 0,
            body: format!("invalid duration: {s}"),
        })?;
        let seconds = hours
            .checked_mul(3600)
            .ok_or_else(|| RelishError::ApiError {
                status: 0,
                body: format!("duration {s} exceeds the supported seconds range"),
            })?;
        return Ok(Duration::from_secs(seconds));
    }
    // Try parsing as plain seconds
    let secs: u64 = s.parse().map_err(|_| RelishError::ApiError {
        status: 0,
        body: format!("invalid duration: {s} (try e.g. '30s', '5m', '1h')"),
    })?;
    Ok(Duration::from_secs(secs))
}

/// Parse a delay string like "200ms", "1s" into nanoseconds.
pub fn parse_delay_ns(s: &str) -> Result<u64, RelishError> {
    let d = parse_duration(s)?;
    u64::try_from(d.as_nanos()).map_err(|_| RelishError::ApiError {
        status: 0,
        body: format!("delay {s} exceeds the supported nanoseconds range"),
    })
}

/// Parse a percentage string like "10%" into a u8.
pub fn parse_percentage(s: &str) -> Result<u8, RelishError> {
    let s = s.trim().trim_end_matches('%');
    let p: u8 = s.parse().map_err(|_| RelishError::ApiError {
        status: 0,
        body: format!("invalid percentage: {s}"),
    })?;
    if p > 100 {
        return Err(RelishError::ApiError {
            status: 0,
            body: format!("percentage must be 0-100, got {p}"),
        });
    }
    Ok(p)
}

/// Parse a bandwidth string like "1mbps", "10mbps" into bytes/sec.
///
/// The `bps` suffix means bits per second (O17): `1mbps` is one megabit/s =
/// 1_000_000 / 8 = 125_000 bytes/s, not one mebibyte/s. The old code multiplied
/// by 1024×1024, over-provisioning the throttle ~8.4×.
pub fn parse_bandwidth(s: &str) -> Result<u64, RelishError> {
    let s = s.trim();
    if let Some(rest) = s.strip_suffix("mbps") {
        let mbps: u64 = rest.parse().map_err(|_| RelishError::ApiError {
            status: 0,
            body: format!("invalid bandwidth: {s}"),
        })?;
        // megabits/s → bytes/s
        return Ok(mbps * 1_000_000 / 8);
    }
    if let Some(rest) = s.strip_suffix("kbps") {
        let kbps: u64 = rest.parse().map_err(|_| RelishError::ApiError {
            status: 0,
            body: format!("invalid bandwidth: {s}"),
        })?;
        // kilobits/s → bytes/s
        return Ok(kbps * 1000 / 8);
    }
    Err(RelishError::ApiError {
        status: 0,
        body: format!("invalid bandwidth: {s} (try e.g. '1mbps', '100kbps')"),
    })
}

/// Get the duration from an optional --duration flag, defaulting to 10 minutes.
fn get_duration(d: &Option<String>) -> Result<Duration, RelishError> {
    match d {
        Some(s) => parse_duration(s),
        None => {
            eprintln!("Warning: No --duration specified. Fault will auto-expire in 10 minutes.");
            Ok(DEFAULT_DURATION)
        }
    }
}

/// Parse `--reason`, refusing one longer than a fault keeps
/// ([`crate::smoker::types::MAX_FAULT_REASON_CHARS`]).
pub fn parse_reason(reason: &str) -> Result<String, String> {
    crate::smoker::types::check_fault_reason(Some(reason))?;
    Ok(reason.to_string())
}

/// Flags shared by every fault subcommand for narrowing and annotating a
/// fault. These were on `FaultRequest` all along but hardcoded `None`/`false`
/// in the CLI; now they reach the wire.
#[derive(clap::Args, Clone, Debug, Default)]
pub struct FaultTargeting {
    /// Namespace of the target service. Defaults to `default` on the server;
    /// a namespace-scoped token must name a namespace it is allowed to touch.
    #[arg(long)]
    pub namespace: Option<String>,
    /// Scope the fault to a single instance id instead of every instance.
    /// For a job or task array, a task index.
    #[arg(long)]
    pub instance: Option<String>,
    /// Route the fault to a specific node (leader-mediated distribution).
    #[arg(long)]
    pub node: Option<String>,
    /// Why you're injecting the fault, shown by `relish fault list` and kept
    /// in the audit record (at most 256 characters).
    #[arg(long, value_parser = parse_reason)]
    pub reason: Option<String>,
    /// Override the node-percentage safety rail (the one rail designed to be
    /// overridable).
    #[arg(long)]
    pub override_safety: bool,
    /// Confirm that injecting this workload fault is intentional.
    #[arg(long)]
    pub acknowledge: bool,
}

/// Build a `FaultRequest`, filling the common fields from `targeting`.
fn make_request(
    fault_type: FaultType,
    target_service: String,
    duration: Duration,
    targeting: &FaultTargeting,
) -> FaultRequest {
    FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type,
        target_service,
        namespace: targeting.namespace.clone(),
        target_instance: targeting.instance.clone(),
        target_node: targeting.node.clone(),
        duration,
        // Bun replaces this with the authenticated token name before
        // recording the fault.
        injected_by: String::new(),
        reason: targeting.reason.clone(),
        include_leader: false,
        override_safety: targeting.override_safety,
        acknowledged: targeting.acknowledge,
    }
}

/// The request `relish fault kill APP --namespace NAMESPACE --instance
/// INSTANCE --node NODE --acknowledge --reason REASON` sends: kill one
/// instance on one node. The terminal UI's Instances tab sends it too, so a
/// kill from there is recorded, audited and held to Smoker's safety rails
/// exactly as the command's is.
pub fn instance_kill_request(
    app: &str,
    namespace: &str,
    instance: &str,
    node: &str,
    reason: &str,
) -> FaultRequest {
    make_request(
        FaultType::Kill { count: 1 },
        app.to_string(),
        Duration::from_secs(0),
        &FaultTargeting {
            namespace: Some(namespace.to_string()),
            instance: Some(instance.to_string()),
            node: Some(node.to_string()),
            reason: Some(reason.to_string()),
            override_safety: false,
            acknowledge: true,
        },
    )
}

/// Inject a delay fault.
pub async fn delay(
    target: &str,
    delay_str: &str,
    jitter: Option<&str>,
    from: Option<&str>,
    duration: &Option<String>,
    targeting: &FaultTargeting,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let delay_ns = parse_delay_ns(delay_str)?;
    let jitter_ns = match jitter {
        Some(j) => parse_delay_ns(j)?,
        None => 0,
    };
    let request = make_request(
        FaultType::Delay {
            delay_ns,
            jitter_ns,
            source_app: from.map(str::to_string),
        },
        target.into(),
        get_duration(duration)?,
        targeting,
    );
    inject_and_print(&request, output).await
}

/// Inject a drop fault.
pub async fn drop_fault(
    target: &str,
    percentage_str: &str,
    duration: &Option<String>,
    targeting: &FaultTargeting,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let probability = parse_percentage(percentage_str)?;
    let request = make_request(
        FaultType::Drop { probability },
        target.into(),
        get_duration(duration)?,
        targeting,
    );
    inject_and_print(&request, output).await
}

/// Inject a DNS fault. Only `nxdomain` is supported; an unknown type is
/// rejected rather than silently injecting NXDOMAIN.
pub async fn dns(
    target: &str,
    fault_type: &str,
    duration: &Option<String>,
    targeting: &FaultTargeting,
    output: OutputFormat,
) -> Result<(), RelishError> {
    if !fault_type.eq_ignore_ascii_case("nxdomain") {
        return Err(RelishError::ApiError {
            status: 0,
            body: format!("unknown dns fault type {fault_type:?}; supported: nxdomain"),
        });
    }
    let request = make_request(
        FaultType::DnsNxdomain,
        target.into(),
        get_duration(duration)?,
        targeting,
    );
    inject_and_print(&request, output).await
}

/// Inject a partition fault.
pub async fn partition(
    target: &str,
    from: Option<&str>,
    duration: &Option<String>,
    targeting: &FaultTargeting,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let request = make_request(
        FaultType::Partition {
            source_app: from.map(|s| s.to_string()),
        },
        target.into(),
        get_duration(duration)?,
        targeting,
    );
    inject_and_print(&request, output).await
}

/// Inject a bandwidth fault.
pub async fn bandwidth(
    target: &str,
    limit_str: &str,
    duration: &Option<String>,
    targeting: &FaultTargeting,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let bytes_per_sec = parse_bandwidth(limit_str)?;
    let request = make_request(
        FaultType::Bandwidth { bytes_per_sec },
        target.into(),
        get_duration(duration)?,
        targeting,
    );
    inject_and_print(&request, output).await
}

/// Inject a CPU stress fault.
pub async fn cpu(
    target: &str,
    percentage_str: &str,
    cores: Option<u32>,
    duration: &Option<String>,
    targeting: &FaultTargeting,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let percentage = parse_percentage(percentage_str)?;
    let request = make_request(
        FaultType::CpuStress { percentage, cores },
        target.into(),
        get_duration(duration)?,
        targeting,
    );
    inject_and_print(&request, output).await
}

/// Inject a memory pressure fault.
pub async fn memory(
    target: &str,
    value: &str,
    duration: &Option<String>,
    targeting: &FaultTargeting,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let request = make_request(
        FaultType::MemoryPressure {
            percentage: parse_percentage(value)?,
        },
        target.into(),
        get_duration(duration)?,
        targeting,
    );
    inject_and_print(&request, output).await
}

/// Inject a disk I/O throttle fault.
pub async fn disk_io(
    target: &str,
    limit_str: &str,
    write_only: bool,
    duration: &Option<String>,
    targeting: &FaultTargeting,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let bytes_per_sec = parse_bandwidth(limit_str)?;
    let request = make_request(
        FaultType::DiskIoThrottle {
            bytes_per_sec,
            write_only,
        },
        target.into(),
        get_duration(duration)?,
        targeting,
    );
    inject_and_print(&request, output).await
}

/// Kill instances of a service.
pub async fn kill(
    target: &str,
    count: u32,
    targeting: &FaultTargeting,
    output: OutputFormat,
) -> Result<(), RelishError> {
    // Kill is instantaneous.
    let request = make_request(
        FaultType::Kill { count },
        target.into(),
        Duration::from_secs(0),
        targeting,
    );
    inject_and_print(&request, output).await
}

/// Pause (freeze) instances of a service.
pub async fn pause(
    target: &str,
    duration: &Option<String>,
    targeting: &FaultTargeting,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let request = make_request(
        FaultType::Pause,
        target.into(),
        get_duration(duration)?,
        targeting,
    );
    inject_and_print(&request, output).await
}

/// Resume (unfreeze) previously paused instances of a service.
pub async fn resume(
    target: &str,
    targeting: &FaultTargeting,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let request = make_request(
        FaultType::Resume,
        target.into(),
        Duration::from_secs(0),
        targeting,
    );
    inject_and_print(&request, output).await
}

/// Simulate graceful node departure.
pub async fn node_drain(
    target: &str,
    duration: &Option<String>,
    include_leader: bool,
    reason: Option<&str>,
    override_safety: bool,
    acknowledged: bool,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let targeting = FaultTargeting {
        node: Some(target.into()),
        reason: reason.map(str::to_string),
        override_safety,
        ..FaultTargeting::default()
    };
    let mut request = make_request(
        FaultType::NodeDrain,
        String::new(),
        get_duration(duration)?,
        &targeting,
    );
    request.include_leader = include_leader;
    request.acknowledged = acknowledged;
    inject_and_print(&request, output).await
}

/// Simulate abrupt node failure.
#[allow(clippy::too_many_arguments)]
pub async fn node_kill(
    target: &str,
    duration: &Option<String>,
    kill_containers: bool,
    include_leader: bool,
    reason: Option<&str>,
    override_safety: bool,
    acknowledged: bool,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let targeting = FaultTargeting {
        node: Some(target.into()),
        reason: reason.map(str::to_string),
        override_safety,
        ..FaultTargeting::default()
    };
    let mut request = make_request(
        FaultType::NodeKill { kill_containers },
        String::new(),
        get_duration(duration)?,
        &targeting,
    );
    request.include_leader = include_leader;
    request.acknowledged = acknowledged;
    inject_and_print(&request, output).await
}

/// Consume bounded CPU and memory capacity on one node.
#[allow(clippy::too_many_arguments)]
pub async fn node_pressure(
    target: &str,
    cpu: &str,
    memory: &str,
    duration: &Option<String>,
    include_leader: bool,
    reason: Option<&str>,
    override_safety: bool,
    acknowledged: bool,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let cpu_percentage = parse_percentage(cpu)?;
    let memory_percentage = parse_percentage(memory)?;
    let targeting = FaultTargeting {
        node: Some(target.into()),
        reason: reason.map(str::to_string),
        override_safety,
        ..FaultTargeting::default()
    };
    let mut request = make_request(
        FaultType::NodePressure {
            cpu_percentage,
            memory_percentage,
        },
        String::new(),
        get_duration(duration)?,
        &targeting,
    );
    request.include_leader = include_leader;
    request.acknowledged = acknowledged;
    inject_and_print(&request, output).await
}

/// List every node's active faults. Warnings name the nodes whose faults
/// couldn't be read: on stderr, and in the JSON and YAML too.
pub async fn list(output: OutputFormat) -> Result<(), RelishError> {
    let client = BunClient::default_local();
    let listing = client.list_cluster_faults().await?;
    for warning in &listing.warnings {
        eprintln!("warning: {warning}");
    }
    print_output(&FaultList(listing), output)
}

/// `relish fault list`: the table for people, `{faults, warnings}` as data.
#[derive(Debug, serde::Serialize)]
#[serde(transparent)]
struct FaultList(crate::bun::api::ClusterFaultList);

impl std::fmt::Display for FaultList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&render_fault_list(&self.0.faults))
    }
}

/// The `relish fault list` table. A fault's reason goes on its own line
/// under the row, so a long one doesn't stretch every column.
fn render_fault_list(faults: &[FaultSummary]) -> String {
    use std::fmt::Write as _;

    if faults.is_empty() {
        return "No active faults\n".to_string();
    }
    let mut output = format!(
        "{:<6} {:<22} {:<20} {:<12} {:<22} {:<15} {:<20} {:<9} {:<10} INJECTED BY\n",
        "ID",
        "TYPE",
        "NODES",
        "NAMESPACE",
        "TARGET",
        "INSTANCE",
        "STARTED (UTC)",
        "DURATION",
        "REMAINING"
    );
    for fault in faults {
        // Node faults have no service; their target is the node itself.
        let target = if fault.target_service.is_empty() {
            fault.target_node.as_deref().unwrap_or("-")
        } else {
            &fault.target_service
        };
        // One row per injection, with every node it's on (#2876).
        let nodes = if fault.nodes.is_empty() {
            fault.node.clone().unwrap_or_else(|| "-".to_string())
        } else {
            fault.nodes.join(",")
        };
        let _ = writeln!(
            output,
            "{:<6} {:<22} {:<20} {:<12} {:<22} {:<15} {:<20} {:<9} {:<10} {}",
            fault.id,
            fault.fault_type,
            nodes,
            fault.namespace.as_deref().unwrap_or("-"),
            target,
            match (&fault.target_instance, fault.task_index) {
                (_, Some(index)) => format!("task {index}"),
                (Some(instance), None) => instance.clone(),
                (None, None) => "-".to_string(),
            },
            fault
                .started_at_unix_secs
                .map_or_else(|| "-".to_string(), crate::relish::audit_cmd::format_time),
            match fault.duration_secs {
                // A kill is instantaneous: it asks for no duration.
                None | Some(0) => "-".to_string(),
                Some(secs) => crate::smoker::scenario::format_duration(Duration::from_secs(secs)),
            },
            format!("{}s", fault.remaining_secs),
            fault.injected_by,
        );
        if let Some(reason) = fault.reason.as_deref().filter(|reason| !reason.is_empty()) {
            // One line per fault: a newline in the reason would start a
            // row of its own.
            let reason: String = reason
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            let _ = writeln!(output, "       reason: {reason}");
        }
    }
    let _ = writeln!(output, "\n{} active fault(s)", faults.len());
    output
}

/// Which node holds fault `id`, in the cluster listing's one row per
/// injection. Fault ids are per node, so two different faults on two nodes
/// can share a number; then the operator has to say which with `--node`.
fn owner_of_fault(id: u64, faults: &[FaultSummary]) -> Result<Option<String>, RelishError> {
    let owners: Vec<&str> = faults
        .iter()
        .filter(|fault| fault.id == id)
        .filter_map(|fault| fault.node.as_deref())
        .collect();
    match owners.as_slice() {
        [] => Ok(None),
        [owner] => Ok(Some((*owner).to_string())),
        _ => Err(RelishError::ApiError {
            status: 0,
            body: format!(
                "fault id {id} names a different fault on each of {}; add {}",
                owners.join(", "),
                owners
                    .iter()
                    .map(|owner| format!("--node {owner}"))
                    .collect::<Vec<_>>()
                    .join(" or ")
            ),
        }),
    }
}

/// Clear faults: every one the token may clear, one by id, or a service's.
///
/// A bare number is a fault id; anything else is a service name. No
/// argument clears every fault the token may clear (#2877). Without
/// `--node`, a fault id is looked up in the cluster-wide listing so it's
/// cleared from the node that holds it, and from there on every node the
/// injection reached (#2876). With `--node`, a no-target or service clear
/// is narrowed to that node. Nothing here prompts: `yes` is accepted and
/// passed on as the clear's acknowledgement.
pub async fn clear(
    target: Option<String>,
    namespace: Option<&str>,
    node: Option<&str>,
    yes: bool,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let client = BunClient::default_local();
    let message = clear_with(&client, target, namespace, node, yes).await?;
    print_output(&Message { message }, output)
}

/// [`clear`] through `client`, answering what the cluster cleared.
pub async fn clear_with(
    client: &BunClient,
    target: Option<String>,
    namespace: Option<&str>,
    node: Option<&str>,
    yes: bool,
) -> Result<String, RelishError> {
    Ok(match target {
        None => client.clear_all_faults(namespace, node).await?,
        Some(arg) => match arg.parse::<u64>() {
            Ok(id) if node.is_some() => client.clear_fault(id, node, yes).await?,
            Ok(id) => {
                let owner = match client.list_cluster_faults().await {
                    Ok(listing) => owner_of_fault(id, &listing.faults)?,
                    // A standalone agent has no cluster listing; its ids are local.
                    Err(_) => None,
                };
                client.clear_fault(id, owner.as_deref(), yes).await?
            }
            Err(_) => {
                client
                    .clear_faults_where(Some(&arg), namespace, node)
                    .await?
            }
        },
    })
}

/// Run a scripted chaos scenario from a TOML file.
///
/// For people it narrates each step as it goes. As JSON or YAML it stays
/// quiet until the end, then prints one report of every step (or, with
/// `--dry-run`, the timeline it would run).
pub async fn scenario(
    path: &std::path::Path,
    dry_run: bool,
    speed: f64,
    acknowledged: bool,
    output: OutputFormat,
) -> Result<(), RelishError> {
    use crate::smoker::scenario;

    let s = scenario::load_scenario(path)?;
    let timeline = scenario::build_timeline(&s, speed)?;

    if dry_run {
        if output == OutputFormat::Human {
            scenario::print_dry_run(&s, &timeline);
            return Ok(());
        }
        return print_output(&ScenarioPlan::new(&s.name, &timeline), output);
    }

    let narrate = output == OutputFormat::Human;
    if narrate {
        println!("Executing scenario: {}", s.name);
    }
    let client = BunClient::default_local();
    let run = run_scenario(timeline, acknowledged, narrate, |request| {
        let client = &client;
        async move { client.inject_fault(&request).await }
    })
    .await;
    if !narrate {
        print_output(
            &ScenarioReport {
                name: &s.name,
                run: &run,
                complete: run.verdict().is_ok(),
            },
            output,
        )?;
    }
    run.verdict()
}

/// A scenario's timeline as `relish fault scenario --dry-run -o json`
/// prints it.
#[derive(Debug, serde::Serialize)]
struct ScenarioPlan<'a> {
    name: &'a str,
    steps: Vec<PlannedStep<'a>>,
}

/// One step of a [`ScenarioPlan`].
#[derive(Debug, serde::Serialize)]
struct PlannedStep<'a> {
    /// Seconds after the start, at the chosen speed.
    at_secs: f64,
    description: &'a str,
    fault: &'a str,
    target: &'a str,
    value: &'a str,
    /// How long the fault lasts; `null` means until the scenario ends.
    duration: Option<&'a str>,
}

impl<'a> ScenarioPlan<'a> {
    fn new(name: &'a str, timeline: &'a [crate::smoker::scenario::TimelineEntry]) -> Self {
        Self {
            name,
            steps: timeline
                .iter()
                .map(|entry| PlannedStep {
                    at_secs: entry.activation.as_secs_f64(),
                    description: &entry.step.description,
                    fault: &entry.step.fault,
                    target: &entry.step.target,
                    value: &entry.step.value,
                    duration: entry.step.duration.as_deref(),
                })
                .collect(),
        }
    }
}

impl std::fmt::Display for ScenarioPlan<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // People get `print_dry_run`; this keeps the type printable.
        writeln!(f, "Scenario: {} ({} steps)", self.name, self.steps.len())
    }
}

/// What happened to each step of a scenario run.
#[derive(Debug, serde::Serialize)]
struct ScenarioRun {
    steps: Vec<StepResult>,
    /// Seconds from the first step to the last answer.
    elapsed_secs: f64,
}

/// One step of a [`ScenarioRun`].
#[derive(Debug, serde::Serialize)]
struct StepResult {
    /// From 1, in timeline order.
    step: usize,
    /// Seconds after the start when it was sent.
    at_secs: f64,
    description: String,
    fault: String,
    target: String,
    value: String,
    #[serde(flatten)]
    outcome: StepOutcome,
}

/// Whether a step's fault went in.
#[derive(Debug, serde::Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum StepOutcome {
    /// The node activated it, as `relish fault list` would show it.
    // Boxed: a summary is far larger than the other variants.
    Injected { summary: Box<FaultSummary> },
    /// The node refused it, or couldn't be asked.
    Failed { error: String },
}

impl ScenarioRun {
    /// An error naming every failed step, so a script or CI job sees a
    /// non-zero exit instead of "complete".
    fn verdict(&self) -> Result<(), RelishError> {
        let failed: Vec<String> = self
            .steps
            .iter()
            .filter(|step| matches!(step.outcome, StepOutcome::Failed { .. }))
            .map(|step| format!("step {} ({:?})", step.step, step.description))
            .collect();
        if failed.is_empty() {
            return Ok(());
        }
        Err(RelishError::Scenario(format!(
            "{} of {} steps failed: {}",
            failed.len(),
            self.steps.len(),
            failed.join(", ")
        )))
    }
}

/// `relish fault scenario -o json`: the scenario's name and its run.
#[derive(Debug, serde::Serialize)]
struct ScenarioReport<'a> {
    name: &'a str,
    #[serde(flatten)]
    run: &'a ScenarioRun,
    /// Every step's fault went in.
    complete: bool,
}

impl std::fmt::Display for ScenarioReport<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // People get the narration as the run goes; this keeps the type
        // printable.
        writeln!(f, "Scenario {}: {} steps", self.name, self.run.steps.len())
    }
}

/// Inject each step of a validated timeline at its activation time,
/// narrating on stdout when `narrate` is set.
///
/// A refused or failed step doesn't stop the steps after it, since the
/// scenario's timeline still matters; [`ScenarioRun::verdict`] then fails.
async fn run_scenario<F, Fut>(
    timeline: Vec<crate::smoker::scenario::TimelineEntry>,
    acknowledged: bool,
    narrate: bool,
    mut inject: F,
) -> ScenarioRun
where
    F: FnMut(FaultRequest) -> Fut,
    Fut: std::future::Future<Output = Result<FaultSummary, RelishError>>,
{
    let start = std::time::Instant::now();
    let total = timeline.len();
    let mut steps = Vec::with_capacity(total);

    for (index, entry) in timeline.into_iter().enumerate() {
        let elapsed = start.elapsed();
        if entry.activation > elapsed {
            let wait = entry.activation - elapsed;
            if narrate {
                println!("  Waiting {:?} for next step...", wait);
            }
            tokio::time::sleep(wait).await;
        }

        let at_secs = start.elapsed().as_secs_f64();
        if narrate {
            println!(
                "  T+{at_secs:.0}s: {} -- {} {} {}",
                entry.step.description, entry.step.fault, entry.step.target, entry.step.value,
            );
        }

        let mut request = entry.request;
        request.acknowledged = acknowledged;
        let outcome = match inject(request).await {
            Ok(summary) => {
                if narrate {
                    println!(
                        "    -> injected (id: {}, expires in {}s)",
                        summary.id, summary.remaining_secs
                    );
                }
                StepOutcome::Injected {
                    summary: Box::new(summary),
                }
            }
            Err(e) => {
                if narrate {
                    println!("    -> FAILED: {e}");
                }
                StepOutcome::Failed {
                    error: e.to_string(),
                }
            }
        };
        steps.push(StepResult {
            step: index + 1,
            at_secs,
            description: entry.step.description,
            fault: entry.step.fault,
            target: entry.step.target,
            value: entry.step.value,
            outcome,
        });
    }

    let run = ScenarioRun {
        steps,
        elapsed_secs: start.elapsed().as_secs_f64(),
    };
    if narrate {
        println!();
        if run.verdict().is_ok() {
            println!(
                "Scenario complete: {total} steps in {:.1}s",
                run.elapsed_secs
            );
        }
    }
    run
}

/// Submit a fault request and print the faults it created.
async fn inject_and_print(request: &FaultRequest, output: OutputFormat) -> Result<(), RelishError> {
    let client = BunClient::default_local();
    let summary = client.inject_fault(request).await?;
    print_output(&Injection(summary), output)
}

/// `relish fault <type>`: a line per fault for people; as data, the fault
/// with any it created on other nodes under `routed`.
#[derive(Debug, serde::Serialize)]
#[serde(transparent)]
struct Injection(FaultSummary);

impl std::fmt::Display for Injection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&render_injection(&self.0))
    }
}

/// One line per injection, naming every node it reached: a routed fault
/// is one fault with one id, however many nodes hold a copy (#2876).
fn render_injection(summary: &FaultSummary) -> String {
    let target = if summary.target_service.is_empty() {
        summary.target_node.as_deref().unwrap_or("-")
    } else {
        &summary.target_service
    };
    let mut nodes: Vec<&str> = if summary.nodes.is_empty() {
        std::iter::once(summary)
            .chain(&summary.routed)
            .filter_map(|fault| fault.node.as_deref())
            .collect()
    } else {
        summary.nodes.iter().map(String::as_str).collect()
    };
    nodes.sort_unstable();
    nodes.dedup();
    let place = match nodes.as_slice() {
        [] => String::new(),
        [node] => format!(" on node {node}"),
        nodes => format!(" on nodes {}", nodes.join(", ")),
    };
    format!(
        "Fault injected: {} on {target}{place} (id: {}, expires in {}s)\n",
        summary.fault_type, summary.id, summary.remaining_secs,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(id: u64, node: &str, service: &str) -> FaultSummary {
        FaultSummary {
            author: None,
            task_index: None,
            id,
            fault_type: "kill".to_string(),
            kind: crate::smoker::types::FaultType::Kill { count: 1 },
            target_service: service.to_string(),
            namespace: Some("default".to_string()),
            target_instance: None,
            target_node: Some(node.to_string()),
            remaining_secs: 0,
            started_at_unix_secs: None,
            duration_secs: None,
            reason: None,
            injected_by: "ops".to_string(),
            node: Some(node.to_string()),
            routed: Vec::new(),
            injection: None,
            nodes: Vec::new(),
        }
    }

    /// `fault` with a start (2026-12-08 09:30:00 UTC), a duration and a
    /// reason on two lines.
    fn explained(mut fault: FaultSummary) -> FaultSummary {
        fault.kind = crate::smoker::types::FaultType::Delay {
            delay_ns: 200_000_000,
            jitter_ns: 0,
            source_app: None,
        };
        fault.fault_type = fault.kind.to_string();
        fault.namespace = Some("shop".to_string());
        fault.started_at_unix_secs = Some(1_796_722_200);
        fault.duration_secs = Some(5400);
        fault.remaining_secs = 3000;
        fault.reason = Some("game day:\ndoes checkout ride out a slow cache?".to_string());
        fault
    }

    fn two_step_timeline() -> Vec<crate::smoker::scenario::TimelineEntry> {
        let scenario: crate::smoker::types::ScriptedScenario = toml::from_str(
            r#"
                name = "refusal"

                [[step]]
                description = "kill a replica"
                fault = "kill"
                target = "web"

                [[step]]
                description = "slow the rest"
                fault = "delay"
                target = "web"
                value = "200ms"
            "#,
        )
        .unwrap();
        crate::smoker::scenario::build_timeline(&scenario, 1.0).unwrap()
    }

    /// A refused step printed `FAILED`, and the command still said
    /// "Scenario complete" and exited 0, so CI couldn't use it.
    #[tokio::test]
    async fn scenario_exits_non_zero_when_a_step_is_refused() {
        let mut sent = Vec::new();
        let run = run_scenario(two_step_timeline(), true, true, |request: FaultRequest| {
            sent.push(request.acknowledged);
            let refused = matches!(request.fault_type, FaultType::Kill { .. });
            async move {
                if refused {
                    Err(RelishError::ApiError {
                        status: 400,
                        body: "replica minimum".to_string(),
                    })
                } else {
                    Ok(summary(7, "node-1", "web"))
                }
            }
        })
        .await;

        let error = run.verdict().unwrap_err().to_string();
        assert!(error.contains("1 of 2 steps failed"), "{error}");
        assert!(error.contains("kill a replica"), "{error}");
        assert_eq!(sent, [true, true], "a refusal still runs the later steps");
    }

    #[tokio::test]
    async fn scenario_succeeds_when_every_step_is_injected() {
        let run = run_scenario(two_step_timeline(), false, true, |_request| async {
            Ok(summary(7, "node-1", "web"))
        })
        .await;
        assert!(run.verdict().is_ok());
    }

    /// `-o json` reports every step, the refused one with its error, once
    /// the run ends. Times vary, so the snapshot zeroes them.
    #[tokio::test]
    async fn a_scenario_run_as_json_reports_each_step_and_its_outcome() {
        let mut run = run_scenario(two_step_timeline(), true, false, |request: FaultRequest| {
            let refused = matches!(request.fault_type, FaultType::Kill { .. });
            async move {
                if refused {
                    Err(RelishError::ApiError {
                        status: 400,
                        body: "replica minimum".to_string(),
                    })
                } else {
                    Ok(summary(7, "node-1", "web"))
                }
            }
        })
        .await;
        run.elapsed_secs = 0.0;
        for step in &mut run.steps {
            step.at_secs = 0.0;
        }
        let report = ScenarioReport {
            name: "refusal",
            run: &run,
            complete: run.verdict().is_ok(),
        };
        insta::assert_snapshot!(
            crate::relish::output::format_output(&report, OutputFormat::Json).unwrap()
        );
    }

    #[test]
    fn a_scenario_dry_run_as_json_lists_the_timeline() {
        let timeline = two_step_timeline();
        insta::assert_snapshot!(
            crate::relish::output::format_output(
                &ScenarioPlan::new("refusal", &timeline),
                OutputFormat::Json
            )
            .unwrap()
        );
    }

    #[test]
    fn a_routed_injection_as_json_nests_the_other_nodes_faults() {
        let mut first = summary(1, "node-1", "web");
        first.routed = vec![summary(3, "node-2", "web")];
        insta::assert_snapshot!(
            crate::relish::output::format_output(&Injection(first), OutputFormat::Json).unwrap()
        );
    }

    #[test]
    fn fault_list_as_json_carries_the_faults_and_the_warnings() {
        let listing = crate::bun::api::ClusterFaultList {
            faults: vec![summary(1, "node-1", "web")],
            warnings: vec!["node-3 did not answer".to_string()],
        };
        insta::assert_snapshot!(
            crate::relish::output::format_output(&FaultList(listing), OutputFormat::Json).unwrap()
        );
    }

    #[test]
    fn a_cleared_fault_as_json_carries_the_nodes_message() {
        insta::assert_snapshot!(
            crate::relish::output::format_output(
                &Message {
                    message: "cleared 2 fault(s)".to_string()
                },
                OutputFormat::Json
            )
            .unwrap(),
            @r#"
        {
          "message": "cleared 2 fault(s)"
        }
        "#
        );
    }

    #[test]
    fn a_fault_id_is_cleared_on_the_node_that_holds_it() {
        let faults = [summary(1, "node-1", "web"), summary(2, "node-3", "web")];
        assert_eq!(
            owner_of_fault(2, &faults).unwrap().as_deref(),
            Some("node-3")
        );
        assert_eq!(owner_of_fault(9, &faults).unwrap(), None);
    }

    #[test]
    fn an_id_held_by_two_nodes_needs_an_explicit_node() {
        let faults = [summary(1, "node-1", "web"), summary(1, "node-2", "web")];
        let error = owner_of_fault(1, &faults).unwrap_err().to_string();
        assert!(error.contains("node-1, node-2"), "{error}");
        // The error names exactly what to add (#2877).
        assert!(
            error.contains("add --node node-1 or --node node-2"),
            "{error}"
        );
    }

    /// One injection on three nodes is one row with one id (#2876).
    #[test]
    fn fault_list_shows_one_row_per_injection_with_its_nodes() {
        let mut row = summary(1, "node-1", "db");
        row.kind = crate::smoker::types::FaultType::Delay {
            delay_ns: 200_000_000,
            jitter_ns: 0,
            source_app: None,
        };
        row.fault_type = row.kind.to_string();
        row.nodes = vec![
            "node-1".to_string(),
            "node-2".to_string(),
            "node-3".to_string(),
        ];
        let table = render_fault_list(&[row]);
        assert!(table.contains("node-1,node-2,node-3"), "{table}");
        assert!(table.contains("1 active fault(s)"), "{table}");
    }

    #[test]
    fn fault_list_shows_the_holding_node_and_the_target() {
        let mut node_fault = summary(4, "node-2", "");
        node_fault.kind = crate::smoker::types::FaultType::NodeKill {
            kill_containers: false,
        };
        node_fault.fault_type = node_fault.kind.to_string();
        node_fault.namespace = None;
        insta::assert_snapshot!(render_fault_list(&[
            summary(1, "node-1", "web"),
            node_fault
        ]));
    }

    /// A fault picked up later shows when it started, how long it was asked
    /// to run, why, and in which namespace (#2843).
    #[test]
    fn fault_list_shows_when_and_why_a_fault_was_injected() {
        insta::assert_snapshot!(render_fault_list(&[
            explained(summary(2, "node-1", "checkout")),
            summary(3, "node-2", "web"),
        ]));
    }

    #[test]
    fn fault_list_as_json_carries_the_start_duration_and_reason() {
        let listing = crate::bun::api::ClusterFaultList {
            faults: vec![explained(summary(2, "node-1", "checkout"))],
            warnings: Vec::new(),
        };
        insta::assert_snapshot!(
            crate::relish::output::format_output(&FaultList(listing), OutputFormat::Json).unwrap()
        );
    }

    #[test]
    fn a_reason_longer_than_a_fault_keeps_is_refused() {
        let longest = "x".repeat(crate::smoker::types::MAX_FAULT_REASON_CHARS);
        assert_eq!(parse_reason(&longest).unwrap(), longest);
        let error = parse_reason(&format!("{longest}x")).unwrap_err();
        assert!(error.contains("at most 256 characters"), "{error}");
    }

    #[test]
    fn a_routed_injection_prints_one_fault_with_every_node_it_reached() {
        let mut first = summary(1, "node-1", "web");
        first.routed = vec![summary(3, "node-2", "web")];
        assert_eq!(
            render_injection(&first),
            "Fault injected: kill on web on nodes node-1, node-2 (id: 1, expires in 0s)\n"
        );
        first.routed.clear();
        assert_eq!(
            render_injection(&first),
            "Fault injected: kill on web on node node-1 (id: 1, expires in 0s)\n"
        );
    }

    #[test]
    fn duration_grammar_keeps_unitless_seconds_without_expanding_units() {
        for (input, millis) in [
            ("60", 60_000),
            ("1ms", 1),
            ("1s", 1_000),
            ("1m", 60_000),
            ("1h", 3_600_000),
            (" 1m ", 60_000),
        ] {
            assert_eq!(
                parse_duration(input).unwrap(),
                Duration::from_millis(millis)
            );
        }
        for input in ["1d", "1w", "1h30m", "1.5s", "1us", "1µs", "秒", ""] {
            assert!(
                parse_duration(input).is_err(),
                "unexpected duration syntax: {input}"
            );
        }
    }

    proptest::proptest! {
        #[test]
        fn arbitrary_duration_text_never_panics(input in ".{0,128}") {
            let _ = parse_duration(&input);
            let _ = parse_delay_ns(&input);
        }
    }

    #[test]
    fn duration_units_reject_overflow_at_the_seconds_boundary() {
        for (suffix, multiplier) in [("m", 60_u64), ("h", 3600)] {
            let maximum = u64::MAX / multiplier;
            assert_eq!(
                parse_duration(&format!("{maximum}{suffix}")).unwrap(),
                Duration::from_secs(maximum * multiplier)
            );
            assert!(parse_duration(&format!("{}{suffix}", maximum + 1)).is_err());
        }
    }

    #[test]
    fn delay_rejects_overflow_at_the_nanoseconds_boundary() {
        let maximum = u64::MAX / 1_000_000;
        assert_eq!(
            parse_delay_ns(&format!("{maximum}ms")).unwrap(),
            maximum * 1_000_000
        );
        assert!(parse_delay_ns(&format!("{}ms", maximum + 1)).is_err());
        assert!(parse_delay_ns(&format!("{}s", u64::MAX)).is_err());
    }

    #[test]
    fn parse_duration_seconds() {
        assert_eq!(parse_duration("30s").unwrap(), Duration::from_secs(30));
    }

    #[test]
    fn parse_duration_minutes() {
        assert_eq!(parse_duration("5m").unwrap(), Duration::from_secs(300));
    }

    #[test]
    fn parse_duration_hours() {
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3600));
    }

    #[test]
    fn parse_duration_milliseconds() {
        assert_eq!(parse_duration("200ms").unwrap(), Duration::from_millis(200));
    }

    #[test]
    fn parse_duration_plain_number_is_seconds() {
        assert_eq!(parse_duration("60").unwrap(), Duration::from_secs(60));
    }

    #[test]
    fn parse_duration_invalid() {
        assert!(parse_duration("abc").is_err());
    }

    #[test]
    fn parse_delay_ns_200ms() {
        assert_eq!(parse_delay_ns("200ms").unwrap(), 200_000_000);
    }

    #[test]
    fn parse_delay_ns_1s() {
        assert_eq!(parse_delay_ns("1s").unwrap(), 1_000_000_000);
    }

    #[test]
    fn parse_percentage_10() {
        assert_eq!(parse_percentage("10%").unwrap(), 10);
    }

    #[test]
    fn parse_percentage_100() {
        assert_eq!(parse_percentage("100%").unwrap(), 100);
    }

    #[test]
    fn parse_percentage_no_sign() {
        assert_eq!(parse_percentage("50").unwrap(), 50);
    }

    #[test]
    fn parse_percentage_over_100_rejected() {
        assert!(parse_percentage("101%").is_err());
    }

    #[test]
    fn parse_bandwidth_mbps() {
        // 1 megabit/s = 1_000_000 bits / 8 = 125_000 bytes/s (O17).
        assert_eq!(parse_bandwidth("1mbps").unwrap(), 125_000);
    }

    #[test]
    fn parse_bandwidth_kbps() {
        // 100 kilobits/s = 100_000 bits / 8 = 12_500 bytes/s.
        assert_eq!(parse_bandwidth("100kbps").unwrap(), 12_500);
    }

    #[test]
    fn parse_bandwidth_invalid() {
        assert!(parse_bandwidth("fast").is_err());
    }

    // The TUI's Instances tab kills through the request `relish fault kill`
    // builds from these flags (#2175).
    #[test]
    fn instance_kill_request_is_the_clis_kill_with_instance_and_node() {
        let cli = make_request(
            FaultType::Kill { count: 1 },
            "web".into(),
            Duration::from_secs(0),
            &FaultTargeting {
                namespace: Some("team-a".into()),
                instance: Some("web-1".into()),
                node: Some("node-2".into()),
                reason: Some("relish tui".into()),
                override_safety: false,
                acknowledge: true,
            },
        );
        let tui = instance_kill_request("web", "team-a", "web-1", "node-2", "relish tui");
        assert_eq!(
            serde_json::to_value(&tui).unwrap(),
            serde_json::to_value(&cli).unwrap()
        );
    }

    #[test]
    fn make_request_carries_instance_node_and_reason() {
        let targeting = FaultTargeting {
            namespace: Some("team-a".into()),
            instance: Some("redis-1".into()),
            node: Some("node-2".into()),
            reason: Some("game day".into()),
            override_safety: true,
            acknowledge: true,
        };
        let request = make_request(
            FaultType::Pause,
            "redis".into(),
            Duration::from_secs(60),
            &targeting,
        );
        assert_eq!(request.target_service, "redis");
        assert_eq!(request.target_instance.as_deref(), Some("redis-1"));
        assert_eq!(request.target_node.as_deref(), Some("node-2"));
        assert_eq!(request.reason.as_deref(), Some("game day"));
        assert!(request.override_safety);
        assert!(request.acknowledged);
    }

    /// `dns redis banana` used to silently inject NXDOMAIN; now the positional
    /// is validated before any request is built.
    #[tokio::test]
    async fn dns_rejects_an_unknown_fault_type() {
        let error = dns(
            "redis",
            "banana",
            &None,
            &FaultTargeting::default(),
            OutputFormat::Human,
        )
        .await
        .unwrap_err();
        match error {
            RelishError::ApiError { body, .. } => {
                assert!(body.contains("banana"), "{body}");
                assert!(body.contains("nxdomain"), "{body}");
            }
            other => panic!("expected an ApiError, got {other:?}"),
        }
    }
}
