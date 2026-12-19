//! The verdict on a cluster summary: one line per section, each marked
//! quiet, a note, a problem or down, and the worst mark decides whether
//! the cluster is healthy.
//!
//! `relish status`, the TUI's dashboard and Brioche's all print these same
//! lines, so a section can't read as fine in one and partial in another.
//! It's pure: a [`ClusterSummary`] and the outcome of `wtf`'s checks in,
//! lines out.

use std::fmt::Write as _;

use schemars::JsonSchema;
use serde::Serialize;

use super::{ClusterSummary, Section, Source};
/// Metrics older than this mean the pipeline that collects them stalled.
const STALE_METRICS_MS: u64 = 120_000;

/// A certificate expiring sooner than this many days is a problem.
const CERT_WARNING_DAYS: u64 = 30;

/// The commands a line can name as its next step, as `relish` parses them;
/// `every_status_hint_is_a_real_command` in `src/bin/relish.rs` holds each
/// one to the CLI.
pub const NODES_HINT: &str = "relish nodes --unhealthy";
pub const COUNCIL_HINT: &str = "relish council status";
pub const UPGRADE_HINT: &str = "relish upgrade status";
pub const APPS_HINT: &str = "relish apps --unhealthy";
pub const APP_LIST_HINT: &str = "relish apps";
pub const JOBS_HINT: &str = "relish jobs";
pub const FAULTS_HINT: &str = "relish fault list";
pub const GITOPS_HINT: &str = "relish gitops status";
/// Where `relish status` sends a reader about an unheld failover address.
pub const ADDRESSES_HINT: &str = "relish addresses";
pub const PROPOSALS_HINT: &str = "relish proposal list";
pub const LEASES_HINT: &str = "relish lease list";
pub const WTF_HINT: &str = "relish wtf";
/// Where `relish status` sends a reader about a sidecar that's down
/// (#1315): the instance list shows each one under its instance.
pub const INSTANCES_HINT: &str = "relish apps --instances";

/// Every command `relish status` can suggest, on a line or as a `next`
/// step.
pub const HINTS: &[&str] = &[
    NODES_HINT,
    COUNCIL_HINT,
    UPGRADE_HINT,
    APPS_HINT,
    APP_LIST_HINT,
    JOBS_HINT,
    FAULTS_HINT,
    GITOPS_HINT,
    ADDRESSES_HINT,
    PROPOSALS_HINT,
    LEASES_HINT,
    WTF_HINT,
    INSTANCES_HINT,
];

/// The cluster's verdict: `healthy`, `degraded` (something needs looking
/// at, and the cluster still serves) or `down` (the council lost its quorum
/// or its leader: nothing can change).
// `//` on the variants keeps the schema a plain enum (#2829).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    // Nothing needs looking at.
    Healthy,
    // Something needs looking at, and the cluster still serves.
    Degraded,
    // The council lost its quorum or its leader: nothing can change.
    Down,
}

impl Verdict {
    /// The word the verdict line prints.
    pub fn word(self) -> &'static str {
        match self {
            Verdict::Healthy => "HEALTHY",
            Verdict::Degraded => "DEGRADED",
            Verdict::Down => "DOWN",
        }
    }

    /// `relish status --check`'s exit code: 0, 1 or 2.
    pub fn check_exit_code(self) -> u8 {
        match self {
            Verdict::Healthy => 0,
            Verdict::Degraded => 1,
            Verdict::Down => 2,
        }
    }
}

/// How `wtf`'s checks went, when `relish status` ran them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case", tag = "outcome")]
pub enum WtfCheck {
    /// `--quick` skipped them.
    Skipped,
    /// They didn't finish inside the budget.
    Late {
        /// The budget, in seconds.
        budget_seconds: u64,
    },
    /// They couldn't run.
    Failed {
        /// Why not.
        reason: String,
    },
    /// They ran.
    Checked {
        /// Findings that need action now.
        critical: usize,
        /// Findings that need attention.
        warning: usize,
        /// Checks that couldn't reach a verdict.
        unknown: usize,
        /// The first critical finding's title, if any.
        first_critical: Option<String>,
    },
}

/// How much one line of the screen needs attention: `quiet`, `note` (worth
/// knowing, not a problem), `problem` (the cluster is degraded) or `down`.
// `//` on the variants keeps the schema a plain enum (#2829).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Mark {
    // All is well.
    Quiet,
    // Worth knowing, not a problem: an upgrade running, a fault injected
    // on purpose.
    Note,
    // A problem: the cluster is degraded.
    Problem,
    // The cluster is down.
    Down,
}

/// One line of the screen: a section of the summary, or `wtf`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Line {
    /// The section's name, as the first column prints it.
    pub section: &'static str,
    /// What the line says.
    pub text: String,
    /// How much it needs attention.
    pub mark: Mark,
    /// The command that shows the detail, on a line that needs attention;
    /// absent on the others.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// One line per section of `summary`, then `wtf`'s.
pub fn assess(summary: &ClusterSummary, wtf: &WtfCheck) -> Vec<Line> {
    let mut lines = section_lines(summary);
    lines.push(wtf_line(wtf));
    lines
}

/// One line per section of `summary`, for a reader that doesn't run
/// `wtf`'s checks (the TUI, Brioche): no `wtf` line at all, rather than one
/// that says it was skipped.
pub fn section_lines(summary: &ClusterSummary) -> Vec<Line> {
    let now = summary.generated_at_unix_ms;
    let standalone = summary
        .council
        .value
        .as_ref()
        .is_some_and(|council| council.voters == 0);
    // A standalone node runs no gossip: it has no members, and that's no
    // problem.
    let mut lines = if standalone {
        vec![
            quiet("nodes", "1: a standalone node"),
            quiet("council", "none: a standalone node"),
            quiet("gossip", "none: a standalone node"),
        ]
    } else {
        vec![
            section_line("nodes", &summary.nodes, summary.scoped, nodes_line),
            section_line("council", &summary.council, summary.scoped, council_line),
            section_line("gossip", &summary.gossip, summary.scoped, |gossip| {
                gossip_line(gossip, now)
            }),
        ]
    };
    lines.push(section_line(
        "versions",
        &summary.versions,
        summary.scoped,
        versions_line,
    ));
    if let Some(line) = profile_line(&summary.profiles) {
        lines.push(line);
    }
    if standalone && summary.capacity.source == Source::Missing {
        lines.push(quiet("capacity", "not tracked on a standalone node"));
    } else {
        lines.push(section_line(
            "capacity",
            &summary.capacity,
            summary.scoped,
            capacity_line,
        ));
    }
    lines.extend([
        section_line("usage", &summary.usage, summary.scoped, |usage| {
            usage_line(usage, now)
        }),
        section_line("apps", &summary.apps, summary.scoped, apps_line),
        section_line(
            "instances",
            &summary.instances,
            summary.scoped,
            instances_line,
        ),
        section_line("jobs", &summary.jobs, summary.scoped, jobs_line),
        section_line("logs", &summary.logs, summary.scoped, |logs| {
            logs_line(logs, now)
        }),
        section_line("faults", &summary.faults, summary.scoped, |faults| {
            faults_line(faults, now / 1000)
        }),
        section_line("alerts", &summary.alerts, summary.scoped, alerts_line),
        section_line("certs", &summary.certs, summary.scoped, |certs| {
            certs_line(certs, now / 1000)
        }),
    ]);
    // GitOps gets a line only where it's configured.
    let gitops_configured = summary
        .gitops
        .value
        .as_ref()
        .is_none_or(|gitops| gitops.configured);
    if gitops_configured {
        lines.push(section_line(
            "gitops",
            &summary.gitops,
            summary.scoped,
            |gitops| gitops_line(gitops, now / 1000),
        ));
    }
    lines.push(section_line(
        "agents",
        &summary.agents,
        summary.scoped,
        agents_line,
    ));
    // The front door gets a line only where an address is declared (#2109).
    let front_door_declared = summary
        .front_door
        .value
        .as_ref()
        .is_none_or(|front_door| !front_door.addresses.is_empty());
    if front_door_declared {
        lines.push(section_line(
            "front door",
            &summary.front_door,
            summary.scoped,
            front_door_line,
        ));
    }
    lines
}

/// `192.168.1.50 on wyse-1`; a problem when an address has no holder,
/// because then nothing answers the router's port forward.
fn front_door_line(front_door: &crate::bun::summary::FrontDoorSection) -> Line {
    let mut unheld = 0;
    let parts: Vec<String> = front_door
        .addresses
        .iter()
        .map(|address| match &address.holder {
            Some(holder) => format!("{} on {holder}", address.address),
            None => {
                unheld += 1;
                format!("{} on no node", address.address)
            }
        })
        .collect();
    let text = parts.join(", ");
    if unheld > 0 {
        flagged("front door", text, Mark::Problem, Some(ADDRESSES_HINT))
    } else {
        quiet("front door", text)
    }
}

fn quiet(section: &'static str, text: impl Into<String>) -> Line {
    Line {
        section,
        text: text.into(),
        mark: Mark::Quiet,
        next: None,
    }
}

fn flagged(section: &'static str, text: String, mark: Mark, next: Option<&str>) -> Line {
    Line {
        section,
        text,
        mark,
        next: next.map(str::to_string),
    }
}

/// A section's line: `describe` for what it saw, with a partial section
/// saying how much it saw and a missing one saying why. A scoped token
/// sees less by design, so what it can't see is no problem.
fn section_line<T>(
    section: &'static str,
    value: &Section<T>,
    scoped: bool,
    describe: impl Fn(&T) -> Line,
) -> Line {
    let Some(seen) = &value.value else {
        if scoped {
            return quiet(section, "not visible to a scoped token");
        }
        let reason = value.reason.as_deref().unwrap_or("no answer");
        return flagged(
            section,
            format!("unknown: {reason}"),
            Mark::Problem,
            Some(WTF_HINT),
        );
    };
    let mut line = describe(seen);
    line.section = section;
    if value.source == Source::Partial {
        let coverage = value
            .coverage
            .map(|c| format!("{} of {} nodes", c.answered, c.asked))
            .or_else(|| value.reason.clone())
            .unwrap_or_else(|| "some sources didn't answer".to_string());
        line.text = format!("{}; partial ({coverage})", line.text);
        if line.mark < Mark::Problem {
            line.mark = Mark::Problem;
            line.next = Some(NODES_HINT.to_string());
        }
    }
    line
}

fn nodes_line(nodes: &crate::bun::summary::NodesSection) -> Line {
    let mut text = format!(
        "{} alive, {} suspect, {} dead",
        nodes.alive, nodes.suspect, nodes.dead
    );
    // A summary that doesn't say whose cordon it is (one from a leader that
    // predates #2119) still shows the count rather than dropping it.
    let unattributed = nodes
        .cordoned
        .saturating_sub(nodes.cordoned_by_upgrade)
        .saturating_sub(nodes.cordoned_by_os_rollout);
    for (count, what) in [
        (nodes.left, "left"),
        (nodes.cordoned_by_upgrade, "cordoned by the bun upgrade"),
        (nodes.cordoned_by_os_rollout, "cordoned by the OS rollout"),
        (unattributed, "cordoned"),
        (nodes.disk_pressure, "under disk pressure"),
    ] {
        if count > 0 {
            let _ = write!(text, ", {count} {what}");
        }
    }
    let mark = if nodes.alive == 0 {
        Mark::Down
    } else if nodes.suspect > 0 || nodes.dead > 0 || nodes.disk_pressure > 0 {
        Mark::Problem
    } else {
        Mark::Quiet
    };
    let next = (mark > Mark::Quiet).then_some(NODES_HINT);
    flagged("nodes", text, mark, next)
}

fn council_line(council: &crate::bun::summary::CouncilSection) -> Line {
    let leader = match &council.leader {
        Some(leader) if !council.other_leaders.is_empty() => format!(
            "SPLIT: leader {leader} AND {} (term {})",
            council.other_leaders.join(" AND "),
            council.term
        ),
        Some(leader) => format!("leader {leader} (term {})", council.term),
        None => "NO LEADER".to_string(),
    };
    let quorum = if council.quorum_ok {
        "quorum ok"
    } else {
        "QUORUM LOST"
    };
    let text = format!(
        "{leader}, {}/{} voters, {quorum}, {} lagging",
        council.voters_answering, council.voters, council.lagging
    );
    let mark = if council.leader.is_none() || !council.quorum_ok {
        Mark::Down
    } else if council.voters_answering < council.voters
        || council.lagging > 0
        || !council.other_leaders.is_empty()
    {
        Mark::Problem
    } else {
        Mark::Quiet
    };
    let next = (mark > Mark::Quiet).then_some(COUNCIL_HINT);
    flagged("council", text, mark, next)
}

fn gossip_line(gossip: &crate::bun::summary::GossipSection, now_ms: u64) -> Line {
    let change = match gossip.last_change_unix_ms {
        Some(at) => format!("last change {} ago", span(now_ms.saturating_sub(at))),
        None => "no change since this node started".to_string(),
    };
    quiet(
        "gossip",
        format!(
            "{} members, {change}, {} updates received",
            gossip.members,
            grouped(gossip.updates_received)
        ),
    )
}

fn versions_line(versions: &crate::bun::summary::VersionsSection) -> Line {
    let mut parts = versions.versions.iter();
    let mut text = match parts.next() {
        Some(first) => format!("bun {} on {}", first.version, nodes_word(first.nodes)),
        None => "no node reported its version".to_string(),
    };
    for other in parts {
        let _ = write!(text, ", {} on {}", other.version, other.nodes);
    }
    let mixed = versions.versions.len() > 1;
    if versions.upgrade_in_progress {
        text.push_str(": upgrade in progress");
        flagged("versions", text, Mark::Note, Some(UPGRADE_HINT))
    } else if mixed {
        text.push_str(": mixed, and no upgrade runs");
        flagged("versions", text, Mark::Problem, Some(UPGRADE_HINT))
    } else {
        quiet("versions", text)
    }
}

/// `lite on 1 node: <what it changes>`, or nothing when every node is
/// standard (#2561).
fn profile_line(profiles: &[crate::bun::summary::ProfileCount]) -> Option<Line> {
    use crate::config::node::NodeProfile;
    if profiles
        .iter()
        .all(|count| count.profile == NodeProfile::Standard)
    {
        return None;
    }
    let mut text = profiles
        .iter()
        .map(|count| format!("{} on {}", count.profile, nodes_word(count.nodes)))
        .collect::<Vec<_>>()
        .join(", ");
    let changes: Vec<&str> = profiles
        .iter()
        .flat_map(|count| count.changes.iter().map(String::as_str))
        .collect();
    if !changes.is_empty() {
        let _ = write!(text, ": {}", changes.join("; "));
    }
    Some(quiet("profile", text))
}

fn nodes_word(count: u32) -> String {
    if count == 1 {
        "1 node".to_string()
    } else {
        format!("{count} nodes")
    }
}

fn capacity_line(capacity: &crate::bun::summary::CapacitySection) -> Line {
    let mut text = format!(
        "cpu {} allocated ({} of {} cores), memory {}",
        share(
            capacity.cpu_allocated_millicores,
            capacity.cpu_total_millicores
        ),
        cores(capacity.cpu_allocated_millicores),
        cores(capacity.cpu_total_millicores),
        share(capacity.memory_allocated_mb, capacity.memory_total_mb),
    );
    if capacity.gpu_total > 0 {
        let _ = write!(
            text,
            ", gpu {} of {}",
            capacity.gpu_allocated, capacity.gpu_total
        );
    }
    quiet("capacity", text)
}

fn usage_line(usage: &crate::bun::summary::UsageSection, now_ms: u64) -> Line {
    let mut text = format!("cpu {}", percent_cell(usage.cpu_percent));
    if let Some(busiest) = usage.busiest.first() {
        let _ = write!(text, " (busiest {} {:.0}%)", busiest.node, busiest.percent);
    }
    let _ = write!(
        text,
        ", memory {}, disk {}",
        percent_cell(usage.memory_percent),
        percent_cell(usage.disk_percent)
    );
    match usage.newest_sample_unix_ms {
        Some(at) => {
            let age = now_ms.saturating_sub(at);
            let _ = write!(text, "; newest sample {} old", span(age));
            if age > STALE_METRICS_MS {
                return flagged("usage", text, Mark::Problem, Some(WTF_HINT));
            }
            quiet("usage", text)
        }
        None => {
            text.push_str("; no samples yet");
            quiet("usage", text)
        }
    }
}

/// The instances line: running against wanted, then the sidecars beside
/// them (#1315). A sidecar that's down is a problem (maintainer, 19 Dec
/// 2026): its app still runs, but whatever the sidecar does for it (a
/// proxy, a log shipper) doesn't happen meanwhile, so the cluster isn't
/// healthy.
fn instances_line(instances: &crate::bun::summary::InstancesSection) -> Line {
    let mut text = format!(
        "{} of {} running",
        grouped(instances.running.into()),
        grouped(instances.desired.into())
    );
    if instances.sidecars_running == 0 && instances.sidecars_down == 0 {
        return quiet("instances", text);
    }
    let _ = write!(
        text,
        "; {} sidecars running",
        grouped(instances.sidecars_running.into())
    );
    if instances.sidecars_down == 0 {
        return quiet("instances", text);
    }
    let _ = write!(text, ", {} down", grouped(instances.sidecars_down.into()));
    flagged("instances", text, Mark::Problem, Some(INSTANCES_HINT))
}

pub(crate) fn apps_line(apps: &crate::bun::summary::AppsSection) -> Line {
    // `relish status -n NS` counts one namespace's apps, and says so (#2878).
    let within = apps
        .namespace
        .as_deref()
        .map(|namespace| format!(" in {namespace}"))
        .unwrap_or_default();
    if apps.total == 0 {
        return quiet("apps", format!("none deployed{within}"));
    }
    // Each app is in exactly one of these, so they add up to the total.
    let mut text = format!(
        "{}{within}: {} running",
        grouped(apps.total.into()),
        grouped(apps.running.into())
    );
    for (count, what) in [
        (apps.degraded, "degraded"),
        (apps.down, "down"),
        (apps.unknown, "unknown"),
        (apps.stopped, "stopped"),
    ] {
        if count > 0 {
            let _ = write!(text, ", {} {what}", grouped(count.into()));
        }
    }
    // An unschedulable app is already degraded or down (or unknown), so
    // it's an aside in parentheses, not another bucket.
    if apps.unschedulable > 0 {
        let _ = write!(text, " ({} unschedulable)", apps.unschedulable);
    }
    // Where an app's replicas were last seen, when nobody can see them
    // now: a node problem, not a scheduling one (#2826).
    for app in apps.worst.iter().filter(|app| !app.unseen.is_empty()) {
        let _ = write!(
            text,
            "; {}",
            crate::bun::summary::describe_unseen(&app.app, &app.namespace, &app.unseen)
        );
    }
    let troubled = apps.degraded + apps.down + apps.unknown + apps.unschedulable;
    if troubled > 0 {
        flagged("apps", text, Mark::Problem, Some(APPS_HINT))
    } else {
        quiet("apps", text)
    }
}

pub(crate) fn jobs_line(jobs: &crate::bun::summary::JobsSection) -> Line {
    let mut parts = Vec::new();
    if jobs.running > 0 {
        parts.push(format!(
            "{} running ({} tasks)",
            grouped(jobs.running.into()),
            grouped(jobs.tasks_running)
        ));
    }
    if jobs.tasks_queued > 0 {
        parts.push(format!("{} tasks queued", grouped(jobs.tasks_queued)));
    }
    // The cluster keeps only each namespace's newest finished runs, so a
    // busy namespace's counts may be short (#2643).
    let at_least = if jobs.last_hour_at_least {
        " or more"
    } else {
        ""
    };
    let mut hour = Vec::new();
    if jobs.failed_last_hour > 0 {
        hour.push(format!(
            "{}{at_least} failed",
            grouped(jobs.failed_last_hour.into())
        ));
    }
    if jobs.succeeded_last_hour > 0 {
        hour.push(format!(
            "{}{at_least} succeeded",
            grouped(jobs.succeeded_last_hour.into())
        ));
    }
    if !hour.is_empty() {
        parts.push(format!("{} in the last hour", hour.join(" and ")));
    }
    if jobs.scheduled > 0 {
        parts.push(format!("{} scheduled", jobs.scheduled));
    }
    if parts.is_empty() {
        return quiet("jobs", "none running or finished in the last hour");
    }
    let text = parts.join(", ");
    if jobs.failed_last_hour > 0 {
        flagged("jobs", text, Mark::Problem, Some(JOBS_HINT))
    } else {
        quiet("jobs", text)
    }
}

fn logs_line(logs: &crate::bun::summary::LogsSection, now_ms: u64) -> Line {
    let Some(newest) = logs.newest_unix_ms else {
        return quiet("logs", "no lines stored yet");
    };
    let mut text = format!("newest line {} old", span(now_ms.saturating_sub(newest)));
    if let Some(slowest) = logs.slowest.as_ref().filter(|s| s.unix_ms != newest) {
        let _ = write!(
            text,
            ", slowest node {} ({})",
            span(now_ms.saturating_sub(slowest.unix_ms)),
            slowest.node
        );
    }
    quiet("logs", text)
}

/// The faults, the soonest to expire first: what, on what, when it
/// started, for how long, and why (#2843).
fn faults_line(faults: &crate::bun::summary::FaultsSection, now_seconds: u64) -> Line {
    let Some(first) = faults.soonest.first() else {
        return quiet("faults", "none active");
    };
    let target = match &first.namespace {
        Some(namespace) => format!("{} ({namespace})", first.target),
        None => first.target.clone(),
    };
    let mut text = format!("{} active: {} on {target}", faults.active, first.kind);
    if let Some(started) = first.started_at_unix_secs {
        let _ = write!(
            text,
            ", started {} ago",
            span(now_seconds.saturating_sub(started) * 1000)
        );
    }
    if let Some(duration) = first.duration_secs.filter(|duration| *duration > 0) {
        let _ = write!(text, " for {}", span(duration * 1000));
    }
    let _ = write!(text, ", {} left", span(first.remaining_seconds * 1000));
    if let Some(reason) = first.reason.as_deref().filter(|reason| !reason.is_empty()) {
        let _ = write!(text, " (\"{reason}\")");
    }
    if faults.active > 1 {
        let _ = write!(text, ", and {} more", faults.active - 1);
    }
    flagged("faults", text, Mark::Note, Some(FAULTS_HINT))
}

fn alerts_line(alerts: &crate::bun::summary::AlertsSection) -> Line {
    let Some(first) = alerts.first.first() else {
        return quiet("alerts", "none firing");
    };
    let mut text = format!("{} firing: {first}", alerts.firing);
    if alerts.firing > 1 {
        let _ = write!(text, ", and {} more", alerts.firing - 1);
    }
    flagged("alerts", text, Mark::Problem, Some(WTF_HINT))
}

fn certs_line(certs: &crate::bun::summary::CertsSection, now_seconds: u64) -> Line {
    let Some(soonest) = &certs.soonest else {
        return quiet("certs", "none tracked");
    };
    if soonest.not_after_unix_seconds <= now_seconds {
        return flagged(
            "certs",
            format!("EXPIRED: {}", soonest.subject),
            Mark::Problem,
            Some(WTF_HINT),
        );
    }
    let days = (soonest.not_after_unix_seconds - now_seconds) / 86_400;
    let text = format!("soonest expiry {days} days ({})", soonest.subject);
    if days < CERT_WARNING_DAYS {
        flagged("certs", text, Mark::Problem, Some(WTF_HINT))
    } else {
        quiet("certs", text)
    }
}

fn gitops_line(gitops: &crate::bun::summary::GitOpsSection, now_seconds: u64) -> Line {
    if let Some(error) = &gitops.error {
        return flagged(
            "gitops",
            format!("failing: {error}"),
            Mark::Problem,
            Some(GITOPS_HINT),
        );
    }
    let text = match (&gitops.commit, gitops.synced_at_unix_seconds) {
        (Some(commit), Some(at)) => format!(
            "synced at {}, {} ago",
            short_commit(commit),
            span(now_seconds.saturating_sub(at) * 1000)
        ),
        (Some(commit), None) => format!("synced at {}", short_commit(commit)),
        (None, _) => "configured, not synced yet".to_string(),
    };
    quiet("gitops", text)
}

/// Leases and waiting proposals are worth knowing, not a problem: a
/// person is meant to read and decide them. A stale proposal is a problem,
/// because approving it fails and its leases keep everyone else off its
/// apps until someone withdraws or rejects it.
pub(crate) fn agents_line(agents: &crate::bun::summary::AgentsSection) -> Line {
    let mut parts = Vec::new();
    if let Some(first) = agents.first_leases.first() {
        let mut text = format!(
            "{} held: {} by {}",
            counted(agents.leases, "lease", "leases"),
            first.target,
            first.holder
        );
        if agents.leases > 1 {
            let _ = write!(text, ", and {} more", agents.leases - 1);
        }
        parts.push(text);
    }
    if agents.waiting > 0 {
        let mut text = format!(
            "{} waiting for approval",
            counted(agents.waiting, "proposal", "proposals")
        );
        match agents.first_proposals.first() {
            Some(first) if agents.stale > 0 => {
                let why = first.stale.as_deref().unwrap_or("it can't apply");
                let _ = write!(text, ", {} stale (#{}: {why})", agents.stale, first.id);
            }
            Some(first) => {
                let _ = write!(text, " (#{} by {})", first.id, first.author);
            }
            None => {}
        }
        parts.push(text);
    }
    if parts.is_empty() {
        return quiet("agents", "no leases held, no proposals waiting");
    }
    let text = parts.join("; ");
    if agents.stale > 0 {
        flagged("agents", text, Mark::Problem, Some(PROPOSALS_HINT))
    } else if agents.waiting > 0 {
        flagged("agents", text, Mark::Note, Some(PROPOSALS_HINT))
    } else {
        flagged("agents", text, Mark::Note, Some(LEASES_HINT))
    }
}

/// `count` with the noun that agrees with it.
fn counted(count: u32, one: &str, many: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{} {many}", grouped(count.into()))
    }
}

fn short_commit(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

fn wtf_line(wtf: &WtfCheck) -> Line {
    match wtf {
        WtfCheck::Skipped => quiet("wtf", "skipped (--quick)"),
        WtfCheck::Late { budget_seconds } => flagged(
            "wtf",
            format!("not checked in time ({budget_seconds} s budget)"),
            Mark::Note,
            Some(WTF_HINT),
        ),
        WtfCheck::Failed { reason } => flagged(
            "wtf",
            format!("couldn't run: {reason}"),
            Mark::Note,
            Some(WTF_HINT),
        ),
        WtfCheck::Checked {
            critical,
            warning,
            unknown,
            first_critical,
        } => {
            let mut text = format!(
                "{critical} critical, {warning} {}",
                if *warning == 1 { "warning" } else { "warnings" }
            );
            if *unknown > 0 {
                let _ = write!(text, ", {unknown} unknown");
            }
            if let Some(title) = first_critical {
                let _ = write!(text, ": {title}");
            }
            let mark = if *critical > 0 {
                Mark::Problem
            } else if *warning > 0 {
                Mark::Note
            } else {
                Mark::Quiet
            };
            let next = (mark > Mark::Quiet).then_some(WTF_HINT);
            flagged("wtf", text, mark, next)
        }
    }
}

/// `used` as a whole percentage of `total`, or `-` with no total.
fn share(used: u64, total: u64) -> String {
    if total == 0 {
        return "-".to_string();
    }
    format!("{}%", (used as f64 / total as f64 * 100.0).round())
}

fn percent_cell(percent: Option<f64>) -> String {
    match percent {
        Some(percent) => format!("{percent:.0}%"),
        None => "-".to_string(),
    }
}

/// Millicores as whole cores, rounded down.
fn cores(millicores: u64) -> u64 {
    millicores / 1000
}

/// A span of milliseconds in its largest whole unit: `6 s`, `4 m`, `3 h`,
/// `2 d`.
pub fn span(ms: u64) -> String {
    let seconds = ms / 1000;
    match seconds {
        s if s >= 86_400 => format!("{} d", s / 86_400),
        s if s >= 3_600 => format!("{} h", s / 3_600),
        s if s >= 60 => format!("{} m", s / 60),
        s => format!("{s} s"),
    }
}

/// `value` with a comma between each group of three digits.
pub fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// The worst mark on `lines` as a verdict: `DOWN` when the council can't
/// change anything, `DEGRADED` for any other problem, else `HEALTHY`.
pub fn verdict(lines: &[Line]) -> Verdict {
    match lines
        .iter()
        .map(|line| line.mark)
        .max()
        .unwrap_or(Mark::Quiet)
    {
        Mark::Down => Verdict::Down,
        Mark::Problem => Verdict::Degraded,
        Mark::Quiet | Mark::Note => Verdict::Healthy,
    }
}

/// How many of `lines` are problems.
pub fn problems(lines: &[Line]) -> usize {
    lines
        .iter()
        .filter(|line| line.mark >= Mark::Problem)
        .count()
}
