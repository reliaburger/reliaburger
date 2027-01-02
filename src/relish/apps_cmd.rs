//! `relish apps`: one row per app, problems first.
//!
//! The list `relish status` used to print, moved here so it can grow
//! filters for large clusters. `relish apps` rolls each app's instances up
//! with the same [`app_state`] the cluster summary and `relish agent
//! context` use; `relish apps NAME` lists that app's instances, and
//! `relish apps --instances` every instance, as the old `status` table did.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::future::Future;
use std::time::Duration;

use futures_util::StreamExt as _;
use serde::Serialize;

use super::client::BunClient;
use super::{OutputFormat, RelishError};
use crate::bun::agent::{ClusterInstanceStatus, NodeStatus};
use crate::bun::diagnostics::DesiredAppEvidence;
use crate::bun::spec_read::AppSpecView;
use crate::bun::summary::{
    AppState, app_state, describe_unknown, unseen_cover_shortfall, unseen_replicas,
};

/// How long each node gets to answer before it's reported as not answering.
pub const NODE_TIMEOUT: Duration = Duration::from_secs(3);

/// How many nodes are asked at once.
const FAN_OUT: usize = 32;

/// The flags `relish apps` takes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppsArgs {
    /// List this app's instances instead of the apps.
    pub name: Option<String>,
    /// Only this namespace.
    pub namespace: Option<String>,
    /// Only apps that aren't running and ready.
    pub unhealthy: bool,
    /// Only apps with an instance on this node.
    pub node: Option<String>,
    /// List every instance of every app.
    pub instances: bool,
    /// Show `name`'s spec instead of its instances (#2792).
    pub spec: bool,
}

/// One app, rolled up from its instances.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppRow {
    /// The app's namespace.
    pub namespace: String,
    /// The app's name.
    pub app: String,
    /// How it's doing, from the shared rollup.
    pub state: AppState,
    /// Replicas it wants.
    pub desired: u32,
    /// Replicas running (and so passing their health checks).
    pub running: u32,
    /// Restarts across its instances.
    pub restarts: u32,
    /// The nodes its instances are on.
    pub nodes: Vec<String>,
    /// Its oldest instance's age, in seconds; `None` with no instance.
    pub age_seconds: Option<u64>,
    /// Why it isn't fully placed or running, when the cluster knows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Every node's instances, and each node that didn't answer with why.
#[derive(Debug, Clone, Default)]
pub struct Instances {
    /// The instances of the nodes that answered.
    pub rows: Vec<ClusterInstanceStatus>,
    /// `(node, why)` for each node that didn't.
    pub unanswered: Vec<(String, String)>,
    /// The members gossip calls suspect or dead, each with since when; what
    /// is placed there is unknown, not down (#2826).
    pub unreachable: std::collections::BTreeMap<String, Option<u64>>,
}

/// Run `relish apps` against the configured endpoint.
pub async fn run(args: AppsArgs, output: OutputFormat) -> Result<(), RelishError> {
    run_with_client(&args, output, &BunClient::default_local()).await
}

/// Run `relish apps` with an explicit client.
pub async fn run_with_client(
    args: &AppsArgs,
    output: OutputFormat,
    client: &BunClient,
) -> Result<(), RelishError> {
    if args.spec {
        let name = args.name.as_deref().unwrap_or_default();
        let namespace = args.namespace.as_deref().unwrap_or("default");
        let view = client.app_spec(name, namespace).await?;
        print!("{}", spec_output(&view, output)?);
        return Ok(());
    }
    let instances = collect_instances(client).await?;
    for (node, why) in &instances.unanswered {
        eprintln!("warning: node {node} didn't answer ({why}); its instances aren't listed");
    }
    if args.instances || args.name.is_some() {
        // The council's reasons are extra detail: a list without them still
        // answers, and says that it's without them.
        let (desired, warning) = reasons_or_warning(client.desired_apps().await);
        if let Some(warning) = warning {
            eprintln!("warning: {warning}");
        }
        let rows = filter_instances(&instances.rows, args);
        let desired: Vec<DesiredAppEvidence> = desired
            .into_iter()
            .filter(|app| app_matches(&app.app, &app.namespace, args))
            .collect();
        return print(&rows, output, || {
            render_instances(&rows, &desired, &instances)
        });
    }
    let desired = client.desired_apps().await?;
    let rows = filter_apps(rollup(&desired, &instances), args);
    print(&rows, output, || render_apps(&rows, &desired))
}

/// What the leader says about the apps, or nothing and the warning to print:
/// a list without the leader's reasons must not look like one where nothing
/// waits (#3485).
fn reasons_or_warning(
    answer: Result<Vec<DesiredAppEvidence>, RelishError>,
) -> (Vec<DesiredAppEvidence>, Option<String>) {
    match answer {
        Ok(desired) => (desired, None),
        Err(error) => (
            Vec::new(),
            Some(format!(
                "the leader didn't say what the apps wait for ({error}); this lists only what runs"
            )),
        ),
    }
}

/// `relish apps NAME --spec`: the app's spec as the API answers it, with
/// its secret values left out. A person gets the TOML `relish
/// apply` reads, under a comment saying what was left out; `-o json` and
/// `-o yaml` get the answer whole, `redacted` paths included.
pub fn spec_output(view: &AppSpecView, output: OutputFormat) -> Result<String, RelishError> {
    match output {
        OutputFormat::Json => serde_json::to_string_pretty(view)
            .map(|json| json + "\n")
            .map_err(RelishError::SerialiseJson),
        OutputFormat::Yaml => yaml_serde::to_string(view).map_err(RelishError::SerialiseYaml),
        OutputFormat::Human => Ok(render_spec(view)),
    }
}

fn render_spec(view: &AppSpecView) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# {}/{}: the spec the cluster runs",
        view.namespace, view.app
    );
    if let Some(owner) = &view.owner {
        let _ = writeln!(out, "# owned by the controller token {owner}");
    }
    if view.gitops_owned {
        let _ = writeln!(out, "# owned by GitOps");
    }
    if !view.redacted.is_empty() {
        let _ = writeln!(
            out,
            "# {} values read {REDACTED:?}: secret values are left out, and apply \
             refuses them back (-o json lists each)",
            view.redacted.len(),
            REDACTED = crate::redact::REDACTED
        );
    }
    out.push_str(&spec_toml(&view.app, &view.spec));
    if let Some(declared) = &view.declared {
        out.push_str("\n# as declared, before policy defaults and image digests\n");
        out.push_str(&spec_toml(&view.app, declared));
    }
    out
}

/// `spec` under `[app.NAME]`, as a manifest holds it.
fn spec_toml(app: &str, spec: &crate::config::AppSpec) -> String {
    let apps = std::collections::BTreeMap::from([(app, spec)]);
    let root = std::collections::BTreeMap::from([("app", apps)]);
    toml::to_string_pretty(&root)
        .unwrap_or_else(|error| format!("# the spec can't be shown as TOML: {error}\n"))
}

fn print<T: Serialize>(
    value: &T,
    output: OutputFormat,
    human: impl FnOnce() -> String,
) -> Result<(), RelishError> {
    match output {
        OutputFormat::Human => print!("{}", human()),
        OutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(value).map_err(RelishError::SerialiseJson)?
        ),
        OutputFormat::Yaml => print!(
            "{}",
            yaml_serde::to_string(value).map_err(RelishError::SerialiseYaml)?
        ),
    }
    Ok(())
}

/// Ask every node gossip doesn't count as gone, through the entry node's
/// relay, `NODE_TIMEOUT` each. Returns each answer with its node, and each
/// node that didn't answer with why.
pub(crate) async fn ask_each_node<T, F, Fut>(
    client: &BunClient,
    nodes: &[NodeStatus],
    ask: F,
) -> (Vec<(String, T)>, Vec<(String, String)>)
where
    F: Fn(BunClient) -> Fut,
    Fut: Future<Output = Result<T, RelishError>>,
{
    ask_each_node_within(client, nodes, NODE_TIMEOUT, ask).await
}

/// [`ask_each_node`], giving each node `timeout` to answer.
pub(crate) async fn ask_each_node_within<T, F, Fut>(
    client: &BunClient,
    nodes: &[NodeStatus],
    timeout: Duration,
    ask: F,
) -> (Vec<(String, T)>, Vec<(String, String)>)
where
    F: Fn(BunClient) -> Fut,
    Fut: Future<Output = Result<T, RelishError>>,
{
    // Built up front: a lazy `filter`/`map` over borrowed nodes leaves the
    // compiler unable to prove the stream `Send` for every lifetime, which
    // the terminal UI's provider needs (#2168).
    let requests: Vec<_> = nodes
        .iter()
        .filter(|node| !node.is_down())
        .map(|node| {
            let name = node.node_id.clone();
            let answer = client.via_node(&name).map(&ask);
            async move {
                let answer = match answer {
                    Ok(request) => match tokio::time::timeout(timeout, request).await {
                        Ok(Ok(value)) => Ok(value),
                        Ok(Err(error)) => Err(error.to_string()),
                        Err(_) => Err(format!("no answer in {} s", timeout.as_secs())),
                    },
                    Err(error) => Err(error.to_string()),
                };
                (name, answer)
            }
        })
        .collect();
    let mut answers = futures_util::stream::iter(requests).buffer_unordered(FAN_OUT);
    let mut answered = Vec::new();
    let mut unanswered = Vec::new();
    while let Some((name, answer)) = answers.next().await {
        match answer {
            Ok(value) => answered.push((name, value)),
            Err(why) => unanswered.push((name, why)),
        }
    }
    answered.sort_by(|a, b| a.0.cmp(&b.0));
    unanswered.sort();
    (answered, unanswered)
}

/// Every instance on every node that answered. A standalone node answers
/// for itself.
pub async fn collect_instances(client: &BunClient) -> Result<Instances, RelishError> {
    let nodes = client.nodes().await?;
    if nodes.is_empty() {
        return Ok(Instances {
            rows: client.cluster_status().await?,
            unanswered: Vec::new(),
            unreachable: Default::default(),
        });
    }
    let (answered, unanswered) =
        ask_each_node(client, &nodes, |node| async move { node.status().await }).await;
    let mut rows: Vec<ClusterInstanceStatus> = answered
        .into_iter()
        .flat_map(|(node, instances)| {
            instances
                .into_iter()
                .map(move |instance| ClusterInstanceStatus {
                    node: node.clone(),
                    instance,
                })
        })
        .collect();
    rows.sort_by(|a, b| {
        (&a.node, &a.instance.namespace, &a.instance.id).cmp(&(
            &b.node,
            &b.instance.namespace,
            &b.instance.id,
        ))
    });
    Ok(Instances {
        rows,
        unanswered,
        unreachable: crate::bun::summary::unreachable_nodes(&nodes),
    })
}

/// One row per app the council wants, worst first, then by namespace and
/// name.
pub fn rollup(desired: &[DesiredAppEvidence], instances: &Instances) -> Vec<AppRow> {
    let nodes_unanswered = !instances.unanswered.is_empty();
    let mut rows: Vec<AppRow> = desired
        .iter()
        .map(|app| {
            let own: Vec<&ClusterInstanceStatus> = instances
                .rows
                .iter()
                .filter(|row| {
                    row.instance.app_name == app.app && row.instance.namespace == app.namespace
                })
                .collect();
            let running = own.iter().filter(|row| row.instance.is_ready()).count();
            let running = u32::try_from(running).unwrap_or(u32::MAX);
            let nodes: BTreeSet<&str> = own.iter().map(|row| row.node.as_str()).collect();
            let unseen = unseen_replicas(&app.placements, &instances.unreachable);
            let unseen_count = unseen.iter().map(|u| u.replicas).sum();
            let state = app_state(
                app.desired_replicas,
                running,
                unseen_count,
                nodes_unanswered,
                false,
            );
            // Replicas on an unreachable node that make up the shortfall
            // are the reason, ahead of the scheduler's: it can't move them,
            // but they may still run (#2826). Why it can't is detail (#2867).
            let reason = if unseen_cover_shortfall(app.desired_replicas, running, &unseen) {
                Some(describe_unknown(&unseen, app.unschedulable.as_ref()))
            } else {
                reason(app, &own)
            };
            AppRow {
                namespace: app.namespace.clone(),
                app: app.app.clone(),
                state,
                desired: app.desired_replicas,
                running,
                restarts: own.iter().map(|row| row.instance.restart_count).sum(),
                nodes: nodes.into_iter().map(str::to_string).collect(),
                age_seconds: own.iter().filter_map(|row| row.instance.age_seconds).max(),
                reason,
            }
        })
        .collect();
    rows.sort_by(|a, b| (a.state, &a.namespace, &a.app).cmp(&(b.state, &b.namespace, &b.app)));
    rows
}

/// Why an app isn't fully placed or running, as the council or a node's
/// runtime says.
pub(crate) fn reason(
    app: &DesiredAppEvidence,
    instances: &[&ClusterInstanceStatus],
) -> Option<String> {
    if let Some(blocked) = &app.blocked {
        return Some(format!("not placed, blocked: {blocked}"));
    }
    if let Some(failure) = &app.rollout_failed {
        return Some(format!(
            "RolloutFailed on {}: {}",
            failure.node, failure.reason
        ));
    }
    if let Some(home) = app.volume_home_problem.problem() {
        return Some(home.describe());
    }
    let running = instances
        .iter()
        .filter(|row| row.instance.is_ready())
        .count();
    let running = u32::try_from(running).unwrap_or(u32::MAX);
    if let Some(short) = &app.unschedulable {
        return Some(
            replacements_waiting(app, running).unwrap_or_else(|| format!("unschedulable: {short}")),
        );
    }
    // One that can't launch needs somebody; one that exited is being
    // restarted.
    instances
        .iter()
        .filter(|row| row.instance.reason.is_some())
        .min_by_key(|row| row.instance.state != FAILED)
        .and_then(|row| Some(format!("{} {}", row.instance.id, trouble(row)?)))
        // Nothing else explains it, so say that the leader may still know why
        // (#3485).
        .or_else(|| {
            app.volume_home_problem
                .explain(running < app.desired_replicas)
        })
}

/// The state of an instance the runtime couldn't launch.
const FAILED: &str = "failed";

/// What's wrong with an instance that gives a reason: it `failed on node-1:
/// binary not found: ...` (#881), or it `exited with code 1 on node-1 and is
/// starting again` (#3444).
fn trouble(row: &ClusterInstanceStatus) -> Option<String> {
    let why = row.instance.reason.as_ref()?;
    Some(if row.instance.state == FAILED {
        format!("failed on {}: {why}", row.node)
    } else {
        format!("{why} on {} and is starting again", row.node)
    })
}

/// `waits on a drain: its replacements can't be placed (0 of 2): no ready
/// node has its required labels (pin=yes)`, when the app's whole shortfall
/// is replicas on draining nodes that no other node can take, and at least
/// that many of its replicas run (#3238). They keep running where they are,
/// so the app isn't down, and "unschedulable" would say it is. `None`
/// otherwise: the shortfall is the app's own.
fn replacements_waiting(app: &DesiredAppEvidence, running: u32) -> Option<String> {
    let short = app.unschedulable.as_ref()?;
    let first = app.drain_waiting.first()?;
    let waiting = u32::try_from(app.drain_waiting.len()).unwrap_or(u32::MAX);
    let missing = short.wanted.saturating_sub(short.placed);
    (waiting >= missing && running >= waiting).then(|| {
        format!(
            "waits on a drain: its replacements can't be placed ({} of {}): {}",
            short.placed,
            short.wanted,
            first.why()
        )
    })
}

fn app_matches(app: &str, namespace: &str, args: &AppsArgs) -> bool {
    args.name.as_deref().is_none_or(|name| name == app)
        && args.namespace.as_deref().is_none_or(|ns| ns == namespace)
}

/// `rows` narrowed by `--namespace`, `--unhealthy` and `--node`.
pub fn filter_apps(rows: Vec<AppRow>, args: &AppsArgs) -> Vec<AppRow> {
    rows.into_iter()
        .filter(|row| {
            args.namespace
                .as_deref()
                .is_none_or(|ns| ns == row.namespace)
        })
        .filter(|row| !args.unhealthy || is_unhealthy(row))
        .filter(|row| {
            args.node
                .as_deref()
                .is_none_or(|node| row.nodes.iter().any(|n| n == node))
        })
        .collect()
}

/// Anything not running and ready: down, degraded, troubled or unknown.
pub fn is_unhealthy(row: &AppRow) -> bool {
    row.state < AppState::Running
}

/// Instances narrowed by NAME, `--namespace`, `--node` and `--unhealthy`
/// (an instance that isn't running).
pub fn filter_instances(
    rows: &[ClusterInstanceStatus],
    args: &AppsArgs,
) -> Vec<ClusterInstanceStatus> {
    rows.iter()
        .filter(|row| app_matches(&row.instance.app_name, &row.instance.namespace, args))
        .filter(|row| args.node.as_deref().is_none_or(|node| node == row.node))
        .filter(|row| !args.unhealthy || !row.instance.is_ready())
        .cloned()
        .collect()
}

/// A compact age: `40s`, `12m`, `5h`, `29d`; `-` when unknown.
fn age_cell(seconds: Option<u64>) -> String {
    match seconds {
        None => "-".to_string(),
        Some(s) if s >= 86_400 => format!("{}d", s / 86_400),
        Some(s) if s >= 3_600 => format!("{}h", s / 3_600),
        Some(s) if s >= 60 => format!("{}m", s / 60),
        Some(s) => format!("{s}s"),
    }
}

/// The nodes column: up to three names, then how many more.
fn nodes_cell(nodes: &[String]) -> String {
    match nodes.len() {
        0 => "-".to_string(),
        n if n <= 3 => nodes.join(","),
        n => format!("{},+{}", nodes[..3].join(","), n - 3),
    }
}

/// The `relish apps` table, then one line for each listed app that says
/// why it isn't fully running.
pub fn render_apps(rows: &[AppRow], desired: &[DesiredAppEvidence]) -> String {
    if desired.is_empty() {
        return "no apps deployed\n".to_string();
    }
    if rows.is_empty() {
        return "no apps match\n".to_string();
    }
    let mut out = format!(
        "{:<14} {:<20} {:<10} {:<7} {:<8} {:<24} {}\n",
        "NAMESPACE", "APP", "STATE", "READY", "RESTARTS", "NODES", "AGE"
    );
    for row in rows {
        let _ = writeln!(
            out,
            "{:<14} {:<20} {:<10} {:<7} {:<8} {:<24} {}",
            row.namespace,
            row.app,
            row.state.word(),
            format!("{}/{}", row.running, row.desired),
            row.restarts,
            nodes_cell(&row.nodes),
            age_cell(row.age_seconds)
        );
    }
    let mut notes: Vec<String> = rows
        .iter()
        .filter_map(|row| {
            row.reason
                .as_ref()
                .map(|why| format!("{} (namespace {}) {why}", row.app, row.namespace))
        })
        .collect();
    // #2114: a late standby copy, or no standby at all.
    notes.extend(rows.iter().filter_map(|row| {
        let standby = desired
            .iter()
            .find(|app| app.app == row.app && app.namespace == row.namespace)?
            .standby
            .as_ref()?;
        standby.needs_attention().then(|| {
            format!(
                "{} (namespace {}) {}",
                row.app,
                row.namespace,
                standby.describe()
            )
        })
    }));
    if !notes.is_empty() {
        out.push('\n');
        for note in notes {
            let _ = writeln!(out, "{note}");
        }
    }
    out
}

/// One row per instance, as `relish apps NAME` and `relish apps
/// --instances` list them, then why any app isn't fully placed. `cluster`
/// is every instance the nodes listed and which nodes are unreachable: an
/// app short only by the replicas on an unreachable node is unknown there,
/// not unschedulable (#2867).
pub fn render_instances(
    statuses: &[ClusterInstanceStatus],
    desired: &[DesiredAppEvidence],
    cluster: &Instances,
) -> String {
    let mut output = String::new();
    if statuses.is_empty() {
        output.push_str("no instances\n");
    } else {
        let _ = writeln!(
            output,
            "{:<24} {:<20} {:<15} {:<12} {:<10} {:<10} {:<8} AGE",
            "NODE", "INSTANCE", "APP", "NAMESPACE", "STATE", "PID", "RESTARTS"
        );
        for row in statuses {
            let s = &row.instance;
            let _ = writeln!(
                output,
                "{:<24} {:<20} {:<15} {:<12} {:<10} {:<10} {:<8} {}",
                row.node,
                s.id,
                s.app_name,
                s.namespace,
                s.state,
                super::commands::pid_cell(s),
                s.restart_count,
                age_cell(s.age_seconds)
            );
            // How long it's been starting or not ready, and why (#634).
            if let Some(health) = s.health.as_ref().filter(|health| {
                health.phase != crate::bun::health::HealthPhase::Ready
                    || health.withdrawals_last_hour > 0
            }) {
                let mut note = format!("{:<24} {:<20} {}", "", "", health.describe());
                if health.withdrawals_last_hour > 0 {
                    let _ = write!(
                        note,
                        " [withdrawn {}x in the last hour]",
                        health.withdrawals_last_hour
                    );
                }
                let _ = writeln!(output, "{} ({})", note.trim_end(), health.probe);
            }
            // Each sidecar under its instance, with its own state and
            // restarts (#1315). One the node refused to start again says
            // so, with why, in the last column (#2335).
            for sidecar in &s.sidecars {
                let (state, last) = match &sidecar.refused {
                    Some(reason) => ("refused".to_string(), reason.as_str()),
                    None => (sidecar.state.to_string(), "-"),
                };
                let _ = writeln!(
                    output,
                    "{:<24} {:<20} {:<15} {:<12} {:<10} {:<10} {:<8} {last}",
                    "",
                    format!("+ {}", sidecar.name),
                    "sidecar",
                    "",
                    state,
                    "-",
                    sidecar.restart_count,
                );
            }
        }
    }
    let blocked: Vec<_> = desired
        .iter()
        .filter_map(|app| app.blocked.as_ref().map(|reason| (app, reason)))
        .collect();
    let waiting: Vec<_> = desired
        .iter()
        .filter_map(|app| {
            let short = ready_replicas(app, cluster) < app.desired_replicas;
            Some((app, app.volume_home_problem.explain(short)?))
        })
        .collect();
    let failed: Vec<_> = desired
        .iter()
        .filter_map(|app| app.rollout_failed.as_ref().map(|failure| (app, failure)))
        .collect();
    let mut short = Vec::new();
    let mut unknown = Vec::new();
    for app in desired {
        let Some(shortfall) = &app.unschedulable else {
            continue;
        };
        match unknown_on_unreachable(app, cluster) {
            Some(why) => unknown.push((app, why)),
            None => short.push((app, shortfall)),
        }
    }
    let troubled: Vec<_> = statuses
        .iter()
        .filter_map(|row| trouble(row).map(|trouble| (row, trouble)))
        .collect();
    // #2114: a late standby copy, or none at all.
    let standbys: Vec<_> = desired
        .iter()
        .filter_map(|app| app.standby.as_ref().map(|standby| (app, standby)))
        .filter(|(_, standby)| standby.needs_attention())
        .collect();
    if !standbys.is_empty()
        || !blocked.is_empty()
        || !waiting.is_empty()
        || !failed.is_empty()
        || !short.is_empty()
        || !unknown.is_empty()
        || !troubled.is_empty()
    {
        output.push('\n');
    }
    // #881: a refused launch won't start by waiting; an exited one may.
    for (row, trouble) in troubled {
        let _ = writeln!(
            output,
            "{} ({}, namespace {}) {trouble}",
            row.instance.id, row.instance.app_name, row.instance.namespace
        );
    }
    for (app, reason) in blocked {
        let _ = writeln!(
            output,
            "{} (namespace {}) is not placed, blocked: {reason}",
            app.app, app.namespace
        );
    }
    // #423: the app isn't lost, it waits for the node holding its data.
    for (app, waits) in waiting {
        let _ = writeln!(output, "{} (namespace {}) {waits}", app.app, app.namespace);
    }
    // #692: the leader won't try this spec again until a different one is applied.
    for (app, failure) in failed {
        let _ = writeln!(
            output,
            "{} (namespace {}) RolloutFailed on {}: {}; apply a different spec or roll back",
            app.app, app.namespace, failure.node, failure.reason
        );
    }
    // #702: the scheduler placed what fits and says why the rest has no node.
    // #3238: unless what it's short of is replacements for replicas a drain
    // would move, which still run.
    for (app, short) in short {
        match replacements_waiting(app, ready_replicas(app, cluster)) {
            Some(why) => {
                let _ = writeln!(output, "{} (namespace {}) {why}", app.app, app.namespace);
            }
            None => {
                let _ = writeln!(
                    output,
                    "{} (namespace {}) is unschedulable: {short}",
                    app.app, app.namespace
                );
            }
        }
    }
    // #2867: what it's short of sits on an unreachable node and may still
    // run there; that the scheduler can't move it is detail.
    for (app, why) in unknown {
        let _ = writeln!(
            output,
            "{} (namespace {}) is unknown: {why}",
            app.app, app.namespace
        );
    }
    for (app, standby) in standbys {
        let _ = writeln!(
            output,
            "{} (namespace {}) {}",
            app.app,
            app.namespace,
            standby.describe()
        );
    }
    output
}

/// `app`'s unseen replicas and why the scheduler can't move them, when
/// they're all it's short of, as [`describe_unknown`] words it.
fn unknown_on_unreachable(app: &DesiredAppEvidence, cluster: &Instances) -> Option<String> {
    let unseen = unseen_replicas(&app.placements, &cluster.unreachable);
    let running = ready_replicas(app, cluster);
    unseen_cover_shortfall(app.desired_replicas, running, &unseen)
        .then(|| describe_unknown(&unseen, app.unschedulable.as_ref()))
}

/// How many of `app`'s instances the nodes that answered list as ready.
fn ready_replicas(app: &DesiredAppEvidence, cluster: &Instances) -> u32 {
    let running = cluster
        .rows
        .iter()
        .filter(|row| {
            row.instance.app_name == app.app
                && row.instance.namespace == app.namespace
                && row.instance.is_ready()
        })
        .count();
    u32::try_from(running).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::home_problem::{HomeProblem, HomeProblemCode, VolumeHomeProblem};

    fn leaky_view() -> AppSpecView {
        let config = crate::config::Config::parse(
            "[app.payments]\nimage = 'payments:v3'\n\
             [app.payments.env]\nSTRIPE_SECRET = 'sk_live_planted'\nLOG_LEVEL = 'info'\n",
        )
        .unwrap();
        let (name, spec) = config.app.into_iter().next().unwrap();
        let id = crate::meat::types::AppId::new(&name, "default");
        let mut desired = crate::council::types::DesiredState::default();
        desired.apps.insert(id.clone(), spec);
        crate::bun::spec_read::app_spec_view(
            &desired,
            &id,
            crate::config::node::SpecRedaction::Secrets,
        )
        .unwrap()
    }

    #[test]
    fn a_spec_for_a_person_is_toml_with_its_secrets_left_out() {
        let text = spec_output(&leaky_view(), OutputFormat::Human).unwrap();
        assert!(!text.contains("sk_live_planted"), "{text}");
        assert!(text.starts_with("# default/payments: the spec the cluster runs\n"));
        assert!(text.contains("# 1 values read \"[redacted]\""), "{text}");
        // #2860: plain config is shown.
        assert!(text.contains("LOG_LEVEL = \"info\""), "{text}");
        assert!(text.contains("[app.payments]"), "{text}");
        assert!(text.contains("STRIPE_SECRET = \"[redacted]\""), "{text}");
        // What it prints is a manifest again.
        let body: String = text
            .lines()
            .filter(|line| !line.starts_with('#'))
            .map(|line| format!("{line}\n"))
            .collect();
        let parsed = crate::config::Config::parse(&body).unwrap();
        assert_eq!(parsed.app["payments"].image.as_deref(), Some("payments:v3"));
    }

    #[test]
    fn a_spec_as_json_is_the_apis_answer_with_the_redacted_paths() {
        let text = spec_output(&leaky_view(), OutputFormat::Json).unwrap();
        assert!(!text.contains("sk_live_planted"), "{text}");
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["spec"]["env"]["STRIPE_SECRET"], "[redacted]");
        assert_eq!(
            value["redacted"],
            serde_json::json!(["spec.env.STRIPE_SECRET"])
        );
    }

    fn evidence(app: &str, replicas: u32) -> DesiredAppEvidence {
        DesiredAppEvidence {
            force_stopped_on: Vec::new(),
            moving_copies: Vec::new(),
            owner: None,
            app: app.to_string(),
            namespace: "prod".to_string(),
            desired_replicas: replicas,
            scheduled_replicas: 0,
            placements: Default::default(),
            service_port: None,
            volume_held_on: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            drain_waiting: Vec::new(),
            volume_homes: Vec::new(),
            managed_volumes: Vec::new(),
            stopped: false,
            cpu_autoscale: None,
            standby: None,
            last_rehearsal: None,
        }
    }

    fn instance(node: &str, app: &str, index: u32, state: &str) -> ClusterInstanceStatus {
        ClusterInstanceStatus {
            node: node.to_string(),
            instance: crate::bun::agent::InstanceStatus {
                id: format!("prod__{app}-{index}"),
                app_name: app.to_string(),
                namespace: "prod".to_string(),
                state: state.to_string(),
                restart_count: index,
                host_port: None,
                exit_code: None,
                pid: Some(100 + index),
                runtime_unknown: false,
                status_age_ms: None,
                age_seconds: Some(3_600 * u64::from(index + 1)),
                image: None,
                data_on_node: false,
                sidecars: Vec::new(),
                reason: None,
                health: None,
                runtime_state: None,
            },
        }
    }

    fn cluster() -> (Vec<DesiredAppEvidence>, Instances) {
        let desired = vec![
            evidence("web", 3),
            evidence("api", 2),
            evidence("db", 1),
            evidence("batch", 0),
        ];
        let instances = Instances {
            rows: vec![
                instance("node-1", "web", 0, "ready"),
                instance("node-2", "web", 1, "ready"),
                instance("node-3", "web", 2, "ready"),
                instance("node-1", "api", 0, "ready"),
                instance("node-2", "api", 1, "failed"),
            ],
            unanswered: Vec::new(),
            unreachable: Default::default(),
        };
        (desired, instances)
    }

    #[test]
    fn apps_roll_up_their_instances_with_problems_first() {
        let (desired, instances) = cluster();
        let rows = rollup(&desired, &instances);
        let order: Vec<(&str, AppState)> = rows.iter().map(|r| (r.app.as_str(), r.state)).collect();
        assert_eq!(
            order,
            [
                ("db", AppState::Down),
                ("api", AppState::Degraded),
                ("web", AppState::Running),
                ("batch", AppState::Stopped),
            ]
        );
        let web = &rows[2];
        assert_eq!((web.running, web.desired, web.restarts), (3, 3, 3));
        assert_eq!(web.nodes, ["node-1", "node-2", "node-3"]);
        assert_eq!(web.age_seconds, Some(3 * 3_600), "the oldest instance");
        insta::assert_snapshot!(render_apps(&rows, &desired));
    }

    #[test]
    fn a_node_that_did_not_answer_makes_short_apps_unknown() {
        let (desired, mut instances) = cluster();
        instances.unanswered = vec![("node-3".to_string(), "timed out".to_string())];
        let rows = rollup(&desired, &instances);
        let api = rows.iter().find(|r| r.app == "api").unwrap();
        assert_eq!(api.state, AppState::Unknown);
    }

    /// #2826: `db` is placed on node-3, which gossip has declared dead, and
    /// the scheduler can't move it. Its replica may still run there.
    #[test]
    fn an_app_on_a_dead_node_is_unknown_and_says_where_it_was() {
        let (mut desired, mut instances) = cluster();
        let db = desired.iter_mut().find(|app| app.app == "db").unwrap();
        db.placements = std::collections::BTreeMap::from([("node-3".to_string(), 1)]);
        db.unschedulable = Some(crate::bun::diagnostics::ReportedShortfall {
            placed: 0,
            wanted: 1,
            reason: crate::meat::types::UnplacedReason::NoLabelMatch.into(),
        });
        instances.unreachable =
            std::collections::BTreeMap::from([("node-3".to_string(), Some(1_800_000_000_000))]);
        let rows = rollup(&desired, &instances);
        let db = rows.iter().find(|r| r.app == "db").unwrap();
        assert_eq!(db.state, AppState::Unknown);
        assert_eq!(
            db.reason.as_deref(),
            Some(
                "1 replica on node-3, state unknown since 2027-01-15T08:00:00Z (node unreachable); \
                 can't move it elsewhere: no ready node has its required labels"
            )
        );
    }

    /// #2867: `relish apps db` agrees with the table: `db` is unknown on
    /// node-3, not unschedulable, and why the scheduler can't move it is
    /// the detail. An app short beyond what node-3 holds still says
    /// unschedulable.
    #[test]
    fn apps_name_calls_an_app_on_an_unreachable_node_unknown() {
        let (mut desired, mut instances) = cluster();
        let pinned = |app: &mut DesiredAppEvidence, wanted: u32| {
            app.desired_replicas = wanted;
            app.placements = std::collections::BTreeMap::from([("node-3".to_string(), 1)]);
            app.unschedulable = Some(crate::bun::diagnostics::ReportedShortfall {
                placed: 0,
                wanted,
                reason: crate::meat::types::UnplacedReason::NoLabelMatch.into(),
            });
        };
        pinned(&mut desired[2], 1);
        let mut short = evidence("ledger", 2);
        pinned(&mut short, 2);
        desired.push(short);
        instances.unreachable =
            std::collections::BTreeMap::from([("node-3".to_string(), Some(1_800_000_000_000))]);
        let output = render_instances(&[], &desired, &instances);
        assert!(
            output.contains(
                "db (namespace prod) is unknown: 1 replica on node-3, state unknown since \
                 2027-01-15T08:00:00Z (node unreachable); can't move it elsewhere: no ready \
                 node has its required labels\n"
            ),
            "{output}"
        );
        assert!(
            !output.contains("db (namespace prod) is unschedulable"),
            "{output}"
        );
        assert!(
            output.contains(
                "ledger (namespace prod) is unschedulable: placed 0 of 2 replicas: no ready \
                 node has its required labels"
            ),
            "{output}"
        );
    }

    #[test]
    fn unhealthy_keeps_only_apps_that_are_not_running_and_ready() {
        let (desired, instances) = cluster();
        let args = AppsArgs {
            unhealthy: true,
            ..AppsArgs::default()
        };
        let rows = filter_apps(rollup(&desired, &instances), &args);
        let names: Vec<&str> = rows.iter().map(|r| r.app.as_str()).collect();
        assert_eq!(names, ["db", "api"]);
    }

    #[test]
    fn node_and_namespace_filters_narrow_the_list() {
        let (desired, instances) = cluster();
        let on_node_3 = AppsArgs {
            node: Some("node-3".to_string()),
            ..AppsArgs::default()
        };
        let rows = filter_apps(rollup(&desired, &instances), &on_node_3);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].app, "web");
        let elsewhere = AppsArgs {
            namespace: Some("other".to_string()),
            ..AppsArgs::default()
        };
        assert!(filter_apps(rollup(&desired, &instances), &elsewhere).is_empty());
        assert_eq!(render_apps(&[], &desired), "no apps match\n");
        assert_eq!(render_apps(&[], &[]), "no apps deployed\n");
    }

    /// #1315: an instance's sidecars are listed under it, each with its
    /// state and restarts, and `-o json` carries them on the instance.
    #[test]
    fn an_apps_sidecars_are_listed_under_each_instance() {
        use crate::bun::agent::{SidecarState, SidecarStatus};
        let sidecar = |name: &str, state, restart_count| SidecarStatus {
            name: name.to_string(),
            id: format!("prod__web-0__sidecar-{name}"),
            state,
            restart_count,
            refused: None,
        };
        let mut web = instance("node-1", "web", 0, "ready");
        web.instance.sidecars = vec![
            sidecar("proxy", SidecarState::Running, 0),
            sidecar("logs", SidecarState::Backoff, 3),
        ];
        let rows = vec![web, instance("node-2", "api", 1, "ready")];
        insta::assert_snapshot!(render_instances(&rows, &[], &Instances::default()));

        // #2336: sidecars beside an app still starting say so, while one
        // the node refused (#2335) still says `refused` and why.
        let mut starting = instance("node-1", "web", 0, "starting");
        let mut refused = sidecar("logs", SidecarState::Stopped, 4);
        refused.refused = Some("host path /srv/logs is no longer allowed".into());
        starting.instance.sidecars = vec![sidecar("proxy", SidecarState::Starting, 2), refused];
        let text = render_instances(std::slice::from_ref(&starting), &[], &Instances::default());
        let row = |name: &str| {
            text.lines()
                .find(|line| line.contains(&format!("+ {name}")))
                .unwrap()
                .to_string()
        };
        assert!(row("proxy").contains(" starting "), "{text}");
        assert!(row("proxy").ends_with(" -"), "{text}");
        assert!(row("logs").contains(" refused "), "{text}");
        assert!(row("logs").contains(" 4 "), "{text}");
        assert!(
            row("logs").ends_with("host path /srv/logs is no longer allowed"),
            "{text}"
        );
        let json = serde_json::to_value(&starting).unwrap();
        assert_eq!(json["sidecars"][0]["state"], "starting");
        assert!(json["sidecars"][0].get("refused").is_none());
        assert_eq!(json["sidecars"][1]["state"], "stopped");
        assert_eq!(json["sidecars"][1]["restart_count"], 4);
        assert_eq!(
            json["sidecars"][1]["refused"],
            "host path /srv/logs is no longer allowed"
        );

        let json = serde_json::to_value(&rows).unwrap();
        assert_eq!(
            json[0]["sidecars"][1],
            serde_json::json!({
                "name": "logs",
                "id": "prod__web-0__sidecar-logs",
                "state": "backoff",
                "restart_count": 3
            })
        );
        assert!(
            json[1].get("sidecars").is_none(),
            "an instance without sidecars says nothing about them"
        );
    }

    /// #2335: a sidecar the node refused to start again is listed as
    /// `refused`, with the node's reason, under its app, which keeps
    /// running; `-o json` carries the reason.
    #[test]
    fn a_refused_sidecar_is_listed_with_its_reason() {
        use crate::bun::agent::{SidecarState, SidecarStatus};
        let mut web = instance("node-1", "web", 0, "ready");
        web.instance.sidecars = vec![SidecarStatus {
            name: "proxy".into(),
            id: "prod__web-0__sidecar-proxy".into(),
            state: SidecarState::Stopped,
            restart_count: 1,
            refused: Some("restart of sidecar prod__web-0__sidecar-proxy refused".into()),
        }];
        let rows = vec![web];
        let table = render_instances(&rows, &[], &Instances::default());
        let line = table
            .lines()
            .find(|line| line.contains("+ proxy"))
            .unwrap_or_else(|| panic!("no sidecar row: {table}"));
        assert!(line.contains("refused"), "{line}");
        assert!(
            line.ends_with("restart of sidecar prod__web-0__sidecar-proxy refused"),
            "{line}"
        );
        let json = serde_json::to_value(&rows).unwrap();
        assert_eq!(json[0]["sidecars"][0]["state"], "stopped");
        assert_eq!(
            json[0]["sidecars"][0]["refused"],
            "restart of sidecar prod__web-0__sidecar-proxy refused"
        );
    }

    #[test]
    fn apps_name_lists_that_apps_instances() {
        let (_, instances) = cluster();
        let args = AppsArgs {
            name: Some("api".to_string()),
            ..AppsArgs::default()
        };
        let rows = filter_instances(&instances.rows, &args);
        assert_eq!(rows.len(), 2);
        insta::assert_snapshot!(render_instances(&rows, &[], &Instances::default()));
        let unhealthy = AppsArgs {
            unhealthy: true,
            ..args
        };
        assert_eq!(filter_instances(&instances.rows, &unhealthy).len(), 1);
    }

    /// #634: the instance view names the three health phases, and says
    /// how long a starting or not-ready instance has been there, and why.
    #[test]
    fn instances_show_starting_ready_and_not_ready() {
        use crate::bun::health::{HealthPhase, InstanceHealth};
        let health = |phase, for_seconds, limit_seconds, last_failure: Option<&str>, flips| {
            Some(InstanceHealth {
                phase,
                for_seconds,
                limit_seconds,
                probe: "exec pg_isready -q".to_string(),
                last_failure: last_failure.map(str::to_string),
                failing_seconds: None,
                failed_probes: 0,
                max_failed_probes: None,
                withdrawals_last_hour: flips,
            })
        };
        let mut starting = instance("node-1", "db", 0, "starting");
        starting.instance.health = health(HealthPhase::Starting, Some(130), Some(600), None, 0);
        let mut ready = instance("node-1", "db", 1, "ready");
        ready.instance.health = health(HealthPhase::Ready, None, None, None, 0);
        let mut not_ready = instance("node-2", "db", 2, "unhealthy");
        not_ready.instance.health = health(
            HealthPhase::NotReady,
            Some(40),
            Some(60),
            Some("exited 2"),
            5,
        );
        let plain = instance("node-2", "web", 0, "ready");
        insta::assert_snapshot!(render_instances(
            &[starting, ready, not_ready, plain],
            &[],
            &Instances::default()
        ));
    }

    #[test]
    fn json_rows_carry_state_ready_and_nodes() {
        let (desired, instances) = cluster();
        let rows = rollup(&desired, &instances);
        let value = serde_json::to_value(&rows).unwrap();
        assert_eq!(value[0]["app"], "db");
        assert_eq!(value[0]["state"], "down");
        assert_eq!(value[2]["nodes"][2], "node-3");
        assert_eq!(value[2]["running"], 3);
    }

    #[test]
    fn a_long_node_list_shows_three_and_a_count() {
        let nodes: Vec<String> = (1..=5).map(|n| format!("n{n}")).collect();
        assert_eq!(nodes_cell(&nodes), "n1,n2,n3,+2");
        assert_eq!(nodes_cell(&[]), "-");
        assert_eq!(age_cell(Some(59)), "59s");
        assert_eq!(age_cell(Some(2 * 86_400)), "2d");
    }

    /// #326: an app the namespace quota keeps off every node has no
    /// instance row, so the list names it and says why.
    #[test]
    fn instances_name_an_over_quota_app_and_why() {
        let blocked = DesiredAppEvidence {
            blocked: Some(
                crate::meat::quota::QuotaError::CpuExceeded {
                    namespace: "prod".to_string(),
                    current: 0,
                    requested: 1600,
                    limit: 1000,
                }
                .into(),
            ),
            ..evidence("greedy", 2)
        };
        let output = render_instances(&[], &[evidence("fine", 1), blocked], &Instances::default());
        assert_eq!(
            output,
            "no instances\n\n\
             greedy (namespace prod) is not placed, blocked: \
             namespace \"prod\" would exceed CPU quota: 0+1600 > 1000m\n"
        );
        let rows = rollup(
            &[evidence("fine", 0), {
                let mut greedy = evidence("greedy", 2);
                greedy.blocked = Some(
                    crate::meat::quota::QuotaError::CpuExceeded {
                        namespace: "prod".to_string(),
                        current: 0,
                        requested: 1600,
                        limit: 1000,
                    }
                    .into(),
                );
                greedy
            }],
            &Instances::default(),
        );
        assert_eq!(
            rows[0].reason.as_deref(),
            Some("not placed, blocked: namespace \"prod\" would exceed CPU quota: 0+1600 > 1000m")
        );
    }

    /// #692: an app whose rollout failed shows `RolloutFailed`, where and
    /// why, and how to clear it.
    #[test]
    fn instances_name_an_app_whose_rollout_failed() {
        let failed = DesiredAppEvidence {
            rollout_failed: Some(crate::meat::deploy_types::RolloutFailure {
                fingerprint: "abc".to_string(),
                node: "node-3".to_string(),
                reason: "web-g2-0 failed its health check".to_string(),
                at_unix_ms: 1,
            }),
            rollout_waiting_on: Vec::new(),
            ..evidence("web", 3)
        };
        let output = render_instances(
            &[],
            &[evidence("fine", 1), failed.clone()],
            &Instances::default(),
        );
        assert_eq!(
            output,
            "no instances\n\n\
             web (namespace prod) RolloutFailed on node-3: web-g2-0 failed its health check; \
             apply a different spec or roll back\n"
        );
        let rows = rollup(std::slice::from_ref(&failed), &Instances::default());
        assert!(render_apps(&rows, &[failed]).contains(
            "web (namespace prod) RolloutFailed on node-3: web-g2-0 failed its health check"
        ));
    }

    /// #423: an app waiting for the node that holds its volume says which
    /// node it waits for.
    #[test]
    fn instances_name_a_volume_app_waiting_for_its_home_node() {
        let waiting = DesiredAppEvidence {
            volume_home_problem: VolumeHomeProblem::Problem(HomeProblem::new(
                0,
                "node-2",
                HomeProblemCode::Away,
            )),
            ..evidence("db", 1)
        };
        let output = render_instances(&[], &[evidence("fine", 1), waiting], &Instances::default());
        assert_eq!(
            output,
            "no instances\n\n\
             db (namespace prod) waits for node-2, which holds its volume: it is out of the \
             cluster\n"
        );
    }

    /// #3485: whichever of the reasons it is, and one this release doesn't
    /// know, both tables give it in the same words.
    #[test]
    fn both_tables_give_every_reason_an_app_waits_for_its_volumes_node() {
        for code in [
            HomeProblemCode::Away,
            HomeProblemCode::LabelsUnheard,
            HomeProblemCode::LabelsDiffer,
            HomeProblemCode::Unreported,
            HomeProblemCode::NotReady,
            HomeProblemCode::Cordoned,
            HomeProblemCode::NoRoom,
            HomeProblemCode::Other("disk_failing".to_string()),
        ] {
            let problem = HomeProblem::new(0, "node-2", code);
            let why = problem.describe();
            let waiting = [DesiredAppEvidence {
                volume_home_problem: VolumeHomeProblem::Problem(problem),
                ..evidence("db", 1)
            }];
            let list = render_instances(&[], &waiting, &Instances::default());
            assert_eq!(list, format!("no instances\n\ndb (namespace prod) {why}\n"));
            let rows = rollup(&waiting, &Instances::default());
            let table = render_apps(&rows, &waiting);
            assert!(table.contains(&why), "{table}");
        }
    }

    /// A leader that can't say yet isn't one that found nothing wrong.
    #[test]
    fn an_app_that_is_down_says_when_the_leader_cant_tell_why() {
        let doubtful = [DesiredAppEvidence {
            volume_home_problem: VolumeHomeProblem::Unknown,
            ..evidence("db", 1)
        }];
        let list = render_instances(&[], &doubtful, &Instances::default());
        assert!(
            list.contains("may wait for the node that holds its volume"),
            "{list}"
        );
        let rows = rollup(&doubtful, &Instances::default());
        let table = render_apps(&rows, &doubtful);
        assert!(table.contains("the leader can't say yet"), "{table}");
    }

    #[test]
    fn a_list_without_the_leaders_reasons_says_so() {
        let refused = RelishError::ApiError {
            status: 503,
            body: "no leader is known yet".to_string(),
        };
        let (desired, warning) = reasons_or_warning(Err(refused));
        assert!(desired.is_empty());
        let warning = warning.unwrap();
        assert!(warning.contains("no leader is known yet"), "{warning}");
        assert!(reasons_or_warning(Ok(vec![evidence("db", 1)])).1.is_none());
    }

    /// #3454: one waiting to hear its home's labels says that.
    #[test]
    fn instances_name_a_volume_app_waiting_for_its_homes_labels() {
        let waiting = DesiredAppEvidence {
            volume_home_problem: VolumeHomeProblem::Problem(HomeProblem {
                for_secs: 4,
                ..HomeProblem::new(0, "node-2", HomeProblemCode::LabelsUnheard)
            }),
            ..evidence("db", 1)
        };
        let waiting = std::slice::from_ref(&waiting);
        let output = render_instances(&[], waiting, &Instances::default());
        let why = "waits for node-2, which holds its volume: it hasn't said yet which labels it has (for at least 4s)";
        assert_eq!(
            output,
            format!("no instances\n\ndb (namespace prod) {why}\n")
        );
        let rows = rollup(waiting, &Instances::default());
        let table = render_apps(&rows, waiting);
        assert!(table.contains(why), "{table}");
    }

    /// #2114: a late standby copy, or no standby at all, is a
    /// note under both tables; a current one isn't.
    #[test]
    fn a_stale_or_lost_standby_is_a_note_and_a_current_one_is_not() {
        let with = |state, age| DesiredAppEvidence {
            standby: Some(crate::standby::evidence::StandbyEvidence {
                node: Some("node-2".to_string()),
                state,
                max_loss_secs: 300,
                copy_age_secs: age,
                reason: None,
                fits: true,
                seeding_for_secs: None,
                new_volume: None,
                withheld: None,
                failover_stuck: None,
                home_silent_secs: None,
                whole_copy: None,
                no_failover: None,
            }),
            ..evidence("db", 1)
        };
        let stale = with(crate::standby::StandbyState::Stale, Some(400));
        let output = render_instances(&[], std::slice::from_ref(&stale), &Instances::default());
        assert!(
            output.contains(
                "db (namespace prod) standby on node-2, copy 6m 40s old, too old to fail over by itself \
                 (max_loss 5m)"
            ),
            "{output}"
        );
        let rows = rollup(std::slice::from_ref(&stale), &Instances::default());
        assert!(render_apps(&rows, &[stale]).contains("too old to fail over by itself"));
        let current = with(crate::standby::StandbyState::Current, Some(10));
        let output = render_instances(&[], &[current], &Instances::default());
        assert_eq!(output, "no instances\n"); // Review of #3288: a slow first copy is a note too.
        let mut slow = with(crate::standby::StandbyState::Seeding, None);
        slow.standby.as_mut().unwrap().seeding_for_secs = Some(300 + 3601);
        let output = render_instances(&[], &[slow], &Instances::default());
        assert!(
            output.contains("seeding its first copy for 1h 5m 1s"),
            "{output}"
        );
    }

    /// #702: an app placed only in part says how many replicas found a
    /// node and why the rest didn't.
    #[test]
    fn instances_say_how_much_of_a_short_app_is_placed_and_why() {
        let short = DesiredAppEvidence {
            unschedulable: Some(crate::bun::diagnostics::ReportedShortfall {
                placed: 2,
                wanted: 3,
                reason: crate::meat::types::UnplacedReason::NoRoom.into(),
            }),
            ..evidence("web", 3)
        };
        let output = render_instances(&[], &[evidence("fine", 1), short], &Instances::default());
        assert_eq!(
            output,
            "no instances\n\n\
             web (namespace prod) is unschedulable: placed 2 of 3 replicas: \
             no node that can run it has room\n"
        );
    }

    /// `app` with all its replicas on draining node-3, none of whose
    /// replacements any other node can take (#3238).
    fn pinned_on_a_draining_node(app: &str, replicas: u32) -> DesiredAppEvidence {
        DesiredAppEvidence {
            placements: std::collections::BTreeMap::from([("node-3".to_string(), replicas)]),
            unschedulable: Some(crate::bun::diagnostics::ReportedShortfall {
                placed: 0,
                wanted: replicas,
                reason: crate::meat::types::UnplacedReason::NoLabelMatch.into(),
            }),
            drain_waiting: (0..replicas)
                .map(|ordinal| crate::cluster::drain::WaitingWorkload {
                    app: crate::meat::types::AppId::new(app, "prod"),
                    ordinal,
                    reason: crate::meat::types::UnplacedReason::NoLabelMatch.into(),
                    required: vec!["pin=yes".to_string()],
                })
                .collect(),
            ..evidence(app, replicas)
        }
    }

    /// #3238: an app whose replicas all run on a draining node, and whose
    /// replacements no other node can take, says it's the replacements that
    /// can't be placed. It isn't down, so it doesn't read as unschedulable.
    #[test]
    fn an_app_running_on_a_draining_node_says_its_replacements_cannot_be_placed() {
        let desired = vec![pinned_on_a_draining_node("pin-web", 2)];
        let instances = Instances {
            rows: vec![
                instance("node-3", "pin-web", 0, "ready"),
                instance("node-3", "pin-web", 1, "ready"),
            ],
            ..Instances::default()
        };
        let wanted = "waits on a drain: its replacements can't be placed (0 of 2): no ready \
                      node has its required labels (pin=yes)";
        let rows = rollup(&desired, &instances);
        assert_eq!(rows[0].state, AppState::Running);
        assert_eq!(rows[0].reason.as_deref(), Some(wanted));
        let listed = render_apps(&rows, &desired);
        assert!(
            listed.ends_with(&format!("\npin-web (namespace prod) {wanted}\n")),
            "{listed}"
        );
        let output = render_instances(&instances.rows, &desired, &instances);
        assert!(
            output.ends_with(&format!("\npin-web (namespace prod) {wanted}\n")),
            "{output}"
        );
        assert!(!output.contains("unschedulable"), "{output}");
    }

    /// #3238: with no replica running, the same app is unschedulable, as
    /// before: nothing serves it while it waits.
    #[test]
    fn an_app_with_no_running_replica_on_a_draining_node_is_still_unschedulable() {
        let desired = vec![pinned_on_a_draining_node("pin-web", 2)];
        let instances = Instances::default();
        let rows = rollup(&desired, &instances);
        assert_eq!(
            rows[0].reason.as_deref(),
            Some("unschedulable: placed 0 of 2 replicas: no ready node has its required labels")
        );
        let output = render_instances(&[], &desired, &instances);
        assert!(
            output.contains("pin-web (namespace prod) is unschedulable: placed 0 of 2 replicas"),
            "{output}"
        );
    }

    /// #3238: an app short of more than the drain's waiting replicas is
    /// short on its own account too, so it stays unschedulable.
    #[test]
    fn an_app_short_of_more_than_its_draining_replicas_is_still_unschedulable() {
        let mut short = pinned_on_a_draining_node("pin-web", 2);
        short.desired_replicas = 3;
        short.unschedulable = Some(crate::bun::diagnostics::ReportedShortfall {
            placed: 0,
            wanted: 3,
            reason: crate::meat::types::UnplacedReason::NoLabelMatch.into(),
        });
        let instances = Instances {
            rows: vec![
                instance("node-3", "pin-web", 0, "ready"),
                instance("node-3", "pin-web", 1, "ready"),
            ],
            ..Instances::default()
        };
        let rows = rollup(std::slice::from_ref(&short), &instances);
        assert!(
            rows[0]
                .reason
                .as_deref()
                .is_some_and(|why| why.starts_with("unschedulable: placed 0 of 3")),
            "{:?}",
            rows[0].reason
        );
    }

    /// #881: an instance the runtime refused to launch says why under the
    /// table, so a missing binary isn't just a `failed` cell.
    #[test]
    fn instances_name_one_that_could_not_launch_and_why() {
        let mut row = instance("node-1", "ghost", 0, "failed");
        row.instance.id = "default__ghost-0".to_string();
        row.instance.namespace = "default".to_string();
        row.instance.reason = Some("binary not found: /opt/ghost/server".to_string());
        let output = render_instances(std::slice::from_ref(&row), &[], &Instances::default());
        assert!(
            output.ends_with(
                "\ndefault__ghost-0 (ghost, namespace default) failed on node-1: \
                 binary not found: /opt/ghost/server\n"
            ),
            "{output}"
        );
        let mut ghost = evidence("ghost", 1);
        ghost.namespace = "default".to_string();
        let rows = rollup(
            &[ghost],
            &Instances {
                rows: vec![row],
                unanswered: Vec::new(),
                unreachable: Default::default(),
            },
        );
        assert_eq!(
            rows[0].reason.as_deref(),
            Some("default__ghost-0 failed on node-1: binary not found: /opt/ghost/server")
        );
    }

    /// #3444: an instance whose process exited is starting again. It launched,
    /// so the instance table doesn't say that it failed.
    #[test]
    fn instances_say_that_one_that_exited_is_starting_again() {
        let mut row = instance("node-1", "web", 0, "starting");
        row.instance.id = "default__web-0".to_string();
        row.instance.namespace = "default".to_string();
        row.instance.reason = Some("exited with code 1".to_string());
        let output = render_instances(&[row], &[], &Instances::default());
        assert!(
            output.ends_with(
                "\ndefault__web-0 (web, namespace default) exited with code 1 on node-1 \
                 and is starting again\n"
            ),
            "{output}"
        );
    }

    /// #3444: so does the app's row. One that can't launch needs somebody,
    /// so it's named before one that's starting again.
    #[test]
    fn an_apps_row_says_that_an_exited_instance_is_starting_again() {
        let mut exited = instance("node-1", "web", 0, "stopped");
        exited.instance.reason = Some("exited with code 1".to_string());
        let mut failed = instance("node-2", "web", 1, "failed");
        failed.instance.reason = Some("binary not found: /opt/web".to_string());
        let why = |rows: Vec<ClusterInstanceStatus>| {
            let instances = Instances {
                rows,
                ..Instances::default()
            };
            rollup(&[evidence("web", 2)], &instances)[0].reason.clone()
        };
        assert_eq!(
            why(vec![exited.clone()]),
            Some(format!(
                "{} exited with code 1 on node-1 and is starting again",
                exited.instance.id
            ))
        );
        assert_eq!(
            why(vec![exited, failed.clone()]),
            Some(format!(
                "{} failed on node-2: binary not found: /opt/web",
                failed.instance.id
            ))
        );
    }

    #[tokio::test]
    async fn apps_returns_agent_unreachable() {
        let err = run_with_client(
            &AppsArgs::default(),
            OutputFormat::Human,
            &BunClient::new("http://127.0.0.1:1"),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, RelishError::AgentUnreachable { .. }),
            "got: {err:?}"
        );
    }
}
