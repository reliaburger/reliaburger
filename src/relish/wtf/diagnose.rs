use std::collections::{BTreeMap, BTreeSet};

use super::WTF_SCHEMA_VERSION;
use super::model::{
    ApplicationEvidence, BuildObservation, ClusterEvidence, CordonObservation, CorrelatedEvent,
    CouncilObservation, CpuThrottleObservation, DeployObservation, Evidence, FaultObservation,
    HealthObservation, LastSnapshotFailureObservation, LatencyObservation, LogObservation,
    MislabelledHomeObservation, MoveTombstoneObservation, OrphanRefusalObservation,
    ReplicaObservation, RestartObservation, WtfFinding, WtfInputs, WtfOk, WtfReport, WtfSummary,
    WtfUnknown,
};

// The thresholds live beside the finding ids they decide, so `relish agent
// explain` reports the numbers these checks use.
use super::findings::{
    ACME_CRITICAL_SECONDS, BACKUP_STALE_INTERVALS, CERTIFICATE_WARNING_SECONDS,
    CPU_THROTTLING_HOLD_SECONDS, CPU_THROTTLING_MIN_PERIODS, CPU_THROTTLING_RATE_SECONDS,
    CPU_THROTTLING_WARNING_PERCENT, CRASHLOOP_RESTARTS, CRASHLOOP_WINDOW_SECONDS,
    DISK_CRITICAL_PERCENT, DISK_WARNING_PERCENT, LATENCY_KNEE_FLOOR_MILLISECONDS,
    LATENCY_KNEE_LOAD_MULTIPLE, LATENCY_KNEE_MIN_LOAD_PERCENT, LATENCY_KNEE_MIN_MINUTES,
    LATENCY_KNEE_MIN_REQUESTS, LATENCY_KNEE_RATIO, LATENCY_KNEE_WINDOW_SECONDS,
    RECENT_DEPLOY_SECONDS, STUCK_DEPLOY_SECONDS, VOLUME_HOME_RESTART_SECONDS,
    VOLUME_HOME_WAIT_SECONDS,
};
use crate::cluster::cordon::{CordonReason, NodeCordon};
use crate::cluster::drain::{Blocker, DrainPhase, DrainStatus};
use crate::cluster::home_problem::{HomeProblem, HomeProblemCode, VolumeHomeProblem};
use crate::mayo::load::{self, LoadMinute};
use crate::os::rollout::RolloutHold;
use crate::smoker::types::FaultType;
use crate::standby::advice::{self, WayOut};
use crate::standby::evidence::StandbyEvidence;

/// Diagnose a cluster from an immutable evidence snapshot.
///
/// The function performs no I/O and uses `collected_at` rather than wall-clock
/// time, so a captured input always produces the same report.
pub fn diagnose(inputs: &WtfInputs) -> WtfReport {
    let node_count = inputs.cluster.nodes.value().map_or(0, Vec::len);
    let mut report = WtfReport {
        schema_version: WTF_SCHEMA_VERSION,
        cluster_name: inputs.cluster_name.clone(),
        collected_at: inputs.collected_at,
        node_count,
        critical: Vec::new(),
        warnings: Vec::new(),
        unknown: Vec::new(),
        ok: Vec::new(),
        summary: WtfSummary::default(),
    };

    if inputs.app.is_none() {
        record_cluster_unknowns(&inputs.cluster, &mut report);
        check_nodes(inputs, &mut report);
        check_builds(inputs, &mut report);
        check_os(inputs, &mut report);
        check_runc(inputs, &mut report);
        check_council(inputs, &mut report);
        check_disks(inputs, &mut report);
        check_export_holds(inputs, &mut report);
        check_image_collection(inputs, &mut report);
        check_orphan_volumes(inputs, &mut report);
        check_move_tombstones(inputs, &mut report);
        check_move_fence(inputs, &mut report);
        check_certificates(inputs, &mut report);
        check_registry(inputs, &mut report);
        check_api_listen(inputs, &mut report);
        check_tokens(inputs, &mut report);
        check_isolation(inputs, &mut report);
        check_gitops(inputs, &mut report);
        check_acme(inputs, &mut report);
        check_addresses(inputs, &mut report);
        check_backups(inputs, &mut report);
        check_policies(inputs, &mut report);
        check_job_waits(inputs, &mut report);
        check_cordons(inputs, &mut report);
    }
    record_application_unknowns(&inputs.applications, inputs.app.as_deref(), &mut report);
    if let Some(app) = inputs.app.as_deref() {
        // A scoped diagnosis still checks the faults on its app (#2841).
        record_unknown(
            "faults",
            &inputs.cluster.faults,
            &format!("app.{app}"),
            &mut report,
        );
    }
    check_crashloops(inputs, &mut report);
    check_orphaned_workloads(inputs, &mut report);
    check_last_snapshots(inputs, &mut report);
    check_services(inputs, &mut report);
    check_replicas(inputs, &mut report);
    check_mislabelled_homes(inputs, &mut report);
    check_standbys(inputs, &mut report);
    check_volume_protection(inputs, &mut report);
    check_health(inputs, &mut report);
    check_rollouts(inputs, &mut report);
    check_rehearsals(inputs, &mut report);
    check_deploys(inputs, &mut report);
    check_alerts(inputs, &mut report);
    check_cpu_throttling(inputs, &mut report);
    check_faults(inputs, &mut report);
    check_resilience(inputs, &mut report);
    super::causes::relate_to_dead_nodes(inputs, &mut report);
    super::causes::relate_to_faults(inputs, &mut report);
    super::causes::relate_to_forced_drains(inputs, &mut report);
    finish(&mut report);
    report
}

/// The `environment` check (#2595): whether `RELIABURGER_*` variables
/// override relish's saved context, so every command talks to what they
/// name. It reads this machine, not the cluster, so `relish wtf` adds it to
/// the report [`diagnose`] made, rather than collecting it as evidence.
pub fn check_environment(
    report: &mut WtfReport,
    overrides: &crate::relish::overrides::ContextOverrides,
) {
    use crate::relish::overrides::{names, unset_command};
    let variables = &overrides.variables;
    if variables.is_empty() {
        let description = if overrides.has_context {
            "no RELIABURGER_* variable overrides the saved context"
        } else {
            "there is no saved context, so the flags and RELIABURGER_* variables choose the cluster"
        };
        report.ok.push(WtfOk {
            id: "environment".to_string(),
            description: description.to_string(),
        });
    } else {
        report.warnings.push(WtfFinding {
            id: "environment-overrides-context".to_string(),
            title: format!(
                "{} {} relish's saved context",
                names(variables),
                if variables.len() == 1 {
                    "overrides"
                } else {
                    "override"
                }
            ),
            details: variables
                .iter()
                .map(|variable| {
                    format!(
                        "{} is set and differs from the context, so relish uses it instead",
                        variable.name()
                    )
                })
                .collect(),
            suggestion: format!(
                "if they're left from another cluster, run `{}`",
                unset_command(variables)
            ),
            correlated_events: Vec::new(),
            affected_resource: "relish".to_string(),
            cause: None,
            strands: Vec::new(),
        });
    }
    finish(report);
}

/// Sort the report's rows and count them.
fn finish(report: &mut WtfReport) {
    report.critical.sort_by(finding_order);
    report.warnings.sort_by(finding_order);
    report
        .unknown
        .sort_by(|left, right| left.source.cmp(&right.source));
    report.ok.sort_by(|left, right| left.id.cmp(&right.id));
    report.summary = WtfSummary {
        critical_count: report.critical.len(),
        warning_count: report.warnings.len(),
        unknown_count: report.unknown.len(),
        ok_count: report.ok.len(),
    };
}

/// Causes before the findings they cause, then by id, resource and title.
/// `false` sorts before `true`, so a finding with no cause comes first: a
/// dead node ranks above the app pinned to it (#2809).
fn finding_order(left: &WtfFinding, right: &WtfFinding) -> std::cmp::Ordering {
    (
        left.cause.is_some(),
        &left.id,
        &left.affected_resource,
        &left.title,
    )
        .cmp(&(
            right.cause.is_some(),
            &right.id,
            &right.affected_resource,
            &right.title,
        ))
}

fn record_cluster_unknowns(evidence: &ClusterEvidence, report: &mut WtfReport) {
    record_unknown("nodes", &evidence.nodes, "cluster", report);
    // `check_builds` reports its own unknowns, so a partly read cluster
    // gets one builds row rather than an UNKNOWN and an OK.
    record_unknown("council", &evidence.council, "cluster", report);
    record_unknown("faults", &evidence.faults, "cluster", report);
    record_unknown("disks", &evidence.disks, "cluster", report);
    record_unknown("export_holds", &evidence.export_holds, "cluster", report);
    record_unknown(
        "image_collection",
        &evidence.image_collection,
        "cluster",
        report,
    );
    record_unknown(
        "orphan_volumes",
        &evidence.orphan_volumes,
        "cluster",
        report,
    );
    record_unknown(
        "move_tombstones",
        &evidence.move_tombstones,
        "cluster",
        report,
    );
    record_unknown("move_fence", &evidence.move_fence, "cluster", report);
    record_unknown(
        "archiving_nodes",
        &evidence.archiving_nodes,
        "cluster",
        report,
    );
    record_unknown("certificates", &evidence.certificates, "cluster", report);
    record_unknown("registry", &evidence.registry, "cluster", report);
    record_unknown("tokens", &evidence.tokens, "cluster", report);
    record_unknown("isolation", &evidence.isolation, "cluster", report);
    record_unknown("gitops", &evidence.gitops, "cluster", report);
    record_unknown("acme", &evidence.acme, "cluster", report);
    record_unknown("addresses", &evidence.addresses, "cluster", report);
    record_unknown("policies", &evidence.policies, "cluster", report);
    record_unknown("backups", &evidence.backups, "cluster", report);
    record_unknown("job_waits", &evidence.job_waits, "cluster", report);
    record_unknown("cordons", &evidence.cordons, "cluster", report);
}

fn record_application_unknowns(
    evidence: &ApplicationEvidence,
    app: Option<&str>,
    report: &mut WtfReport,
) {
    let resource = app.map_or_else(|| "cluster".to_string(), |name| format!("app.{name}"));
    record_unknown("restarts", &evidence.restarts, &resource, report);
    record_unknown("deploys", &evidence.deploys, &resource, report);
    record_unknown("services", &evidence.services, &resource, report);
    record_unknown("replicas", &evidence.replicas, &resource, report);
    record_unknown("alerts", &evidence.alerts, &resource, report);
    record_unknown(
        "cpu_throttling",
        &evidence.cpu_throttling,
        &resource,
        report,
    );
    record_unknown("recent_logs", &evidence.recent_logs, &resource, report);
    record_unknown(
        "orphan_refusals",
        &evidence.orphan_refusals,
        &resource,
        report,
    );
    record_unknown(
        "last_snapshot_failures",
        &evidence.last_snapshot_failures,
        &resource,
        report,
    );
    record_unknown(
        "mislabelled_homes",
        &evidence.mislabelled_homes,
        &resource,
        report,
    );
}

fn record_unknown<T>(source: &str, evidence: &Evidence<T>, resource: &str, report: &mut WtfReport) {
    if let Some(reason) = evidence.unknown_reason() {
        report.unknown.push(WtfUnknown {
            source: source.to_string(),
            reason: reason.to_string(),
            affected_resource: resource.to_string(),
        });
    }
}

fn check_nodes(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(nodes) = inputs.cluster.nodes.value() else {
        return;
    };
    let mut problems = 0;
    for node in nodes {
        if !node.agent_reachable {
            problems += 1;
            report.critical.push(WtfFinding {
                id: "unreachable-nodes".to_string(),
                title: format!("node {} did not answer its Bun API", node.node_id),
                details: vec!["authenticated per-node evidence collection failed".to_string()],
                suggestion: "check the node's bun agent and network: on the node, `systemctl status reliaburger` and `journalctl -u reliaburger`".to_string(),
                correlated_events: Vec::new(),
                affected_resource: format!("node.{}", node.node_id),
                cause: None,
                strands: Vec::new(),
            });
        }
        if super::causes::is_dead(&node.membership_state) {
            problems += 1;
            report.critical.push(WtfFinding {
                id: "node-dead".to_string(),
                title: format!("node {} is {}", node.node_id, node.membership_state),
                details: vec!["Mustard membership does not consider this node alive".to_string()],
                suggestion: dead_node_suggestion(inputs, node),
                correlated_events: Vec::new(),
                affected_resource: format!("node.{}", node.node_id),
                cause: None,
                strands: Vec::new(),
            });
        }
    }
    if problems == 0 {
        report.ok.push(WtfOk {
            id: "nodes".to_string(),
            description: format!("all {} nodes alive and answering", nodes.len()),
        });
    }
}

/// How many apps' failovers a dead node's suggestion spells out.
const WAYS_OUT_LISTED: usize = 3;

/// What to do about a dead node: first fail over the apps whose standbys
/// hold a copy of the volume it has, and only then write it off.
fn dead_node_suggestion(inputs: &WtfInputs, node: &super::model::NodeObservation) -> String {
    let id = node.node_id.as_str();
    let retire = advice::retire_command(id);
    let protected: Vec<(WayOut, Option<&str>)> = inputs
        .applications
        .replicas
        .value()
        .into_iter()
        .flatten()
        .filter(|app| app_matches(inputs.app.as_deref(), &app.app))
        .filter(|app| {
            app.desired_replicas > 0
                && (app.placed.contains_key(id)
                    || app.volume_home_away() == Some(id)
                    || app.force_stopped_on.iter().any(|held| held == id))
        })
        .filter_map(|app| {
            let standby = app.standby.as_ref()?;
            let holder = standby.whole_copy.as_ref().map(|copy| copy.node.as_str());
            Some((way_out(standby, app, id), holder))
        })
        .collect();
    // A forced drain holds what it stopped, whoever brings the node back, and
    // a failover gives up writes the node still has.
    let held: Vec<&ReplicaObservation> = inputs
        .applications
        .replicas
        .value()
        .into_iter()
        .flatten()
        .filter(|app| app_matches(inputs.app.as_deref(), &app.app))
        .filter(|app| app.desired_replicas > 0)
        .filter(|app| app.force_stopped_on.iter().any(|held| held == id))
        .collect();
    let uncordon = match held.as_slice() {
        [] => String::new(),
        [app] => uncordon_words(id, &format!("app {}/{}", app.app, app.namespace)) + "; ",
        more => uncordon_words(id, &format!("{} apps", more.len())) + "; ",
    };
    let gone = format!("node {id} is {}", node.membership_state);
    if protected.is_empty() {
        return format!(
            "{gone}; {uncordon}if it is gone for good, retire it with {retire}; if not, check \
             the host"
        );
    }
    let mut first: Vec<String> = protected
        .iter()
        .take(WAYS_OUT_LISTED)
        .map(|(way, _)| way.words().to_string())
        .collect();
    let more = protected.len().saturating_sub(WAYS_OUT_LISTED);
    if more > 0 {
        let apps = if more == 1 { "app" } else { "apps" };
        first.push(format!(
            "{more} more {apps} with a standby, each with its own finding"
        ));
    }
    let holders: Vec<&str> = protected.iter().filter_map(|(_, holder)| *holder).collect();
    let cost = advice::after_retiring(&holders)
        .map(|cost| format!(" (if you do that first, {cost})"))
        .unwrap_or_default();
    // Nothing to wait for when no app can be failed over.
    let after = if protected
        .iter()
        .any(|(way, _)| !matches!(way, WayOut::None(_)))
    {
        "after that, "
    } else {
        ""
    };
    format!(
        "{gone}; {uncordon}{}; {after}if {id} is gone for good, retire it with {retire}{cost}; if not, \
         check the host",
        first.join("; ")
    )
}

/// [`advice::way_out`] for `app`, whose node `home` is gone.
fn way_out(standby: &StandbyEvidence, app: &ReplicaObservation, home: &str) -> WayOut {
    advice::way_out(standby, &app.app, &app.namespace, home)
}

/// The step that comes before any other when a forced drain of `node` stopped
/// `app` there, or `None` when none did: the drain holds the app stopped,
/// also once the node is back.
fn uncordon_first(app: &ReplicaObservation, node: &str) -> Option<String> {
    app.force_stopped_on
        .iter()
        .any(|held| held == node)
        .then(|| uncordon_words(node, &format!("app {}/{}", app.app, app.namespace)))
}

/// [`uncordon_first`] for `who`, the app or apps the drain stopped.
fn uncordon_words(node: &str, who: &str) -> String {
    format!("`relish uncordon {node}` ends the forced drain that stopped {who} there")
}

/// [`advice::after_retiring`] for one app's standby.
fn cost_of_retiring(standby: &StandbyEvidence) -> Option<String> {
    let copy = standby.whole_copy.as_ref()?;
    advice::after_retiring(&[&copy.node])
}

/// How many hex digits of a binary's SHA-256 a report line shows.
const SHORT_SHA256_LEN: usize = 12;

/// What makes two nodes' builds the same.
///
/// The commit names the code. The binary's SHA-256 only decides when a build
/// doesn't know its commit, because one commit built for arm64 and for x86_64
/// hashes differently, and a mixed-architecture cluster isn't skewed.
fn build_identity(build: &BuildObservation) -> (&str, Option<&str>) {
    (
        build.version.as_str(),
        build.commit.as_deref().or(build.binary_sha256.as_deref()),
    )
}

fn describe_build(build: &BuildObservation) -> String {
    let mut line = format!(
        "bun {}",
        crate::upgrade::version::describe(&build.version, build.commit.as_deref())
    );
    if let Some(sha256) = &build.binary_sha256 {
        let short = sha256.get(..SHORT_SHA256_LEN).unwrap_or(sha256);
        line.push_str(&format!(", sha256 {short}"));
    }
    line
}

/// Compare the bun builds the nodes run, and report them as one row.
///
/// When some nodes didn't answer (the evidence is degraded), the row names
/// them inside it: a uniform build becomes one UNKNOWN that says what the
/// others run, and skew stays one warning with the silent nodes in its
/// details. A missing node's build can't vouch for an OK.
fn check_builds(inputs: &WtfInputs, report: &mut WtfReport) {
    let evidence = &inputs.cluster.builds;
    let Some(builds) = evidence.value() else {
        record_unknown("builds", evidence, "cluster", report);
        return;
    };
    let unread = evidence.unknown_reason();
    let mut groups: BTreeMap<(&str, Option<&str>), Vec<&BuildObservation>> = BTreeMap::new();
    for build in builds {
        groups.entry(build_identity(build)).or_default().push(build);
    }
    let mut details: Vec<String> = builds
        .iter()
        .map(|build| format!("{}: {}", build.node_id, describe_build(build)))
        .collect();
    let Some(largest) = groups.values().map(Vec::len).max() else {
        record_unknown("builds", evidence, "cluster", report);
        return;
    };
    if groups.len() == 1 {
        let description = match builds.as_slice() {
            [only] => format!("{} runs {}", only.node_id, describe_build(only)),
            [first, ..] if unread.is_none() => {
                format!("all {} nodes run {}", builds.len(), describe_build(first))
            }
            [first, ..] => format!(
                "the {} nodes that answered run {}",
                builds.len(),
                describe_build(first)
            ),
            [] => return,
        };
        match unread {
            None => report.ok.push(WtfOk {
                id: "builds".to_string(),
                description,
            }),
            Some(reason) => report.unknown.push(WtfUnknown {
                source: "builds".to_string(),
                reason: format!("{description}; {reason}"),
                affected_resource: "cluster".to_string(),
            }),
        }
        return;
    }
    if let Some(reason) = unread {
        details.push(format!("not read: {reason}"));
    }

    let mut majorities = groups
        .iter()
        .filter(|(_, group)| group.len() == largest)
        .map(|(identity, _)| *identity);
    let title = match (majorities.next(), majorities.next()) {
        // One build clearly wins, so the rest are the odd ones out.
        (Some(majority), None) => {
            let odd: Vec<&str> = builds
                .iter()
                .filter(|build| build_identity(build) != majority)
                .map(|build| build.node_id.as_str())
                .collect();
            let verb = if odd.len() == 1 { "runs" } else { "run" };
            format!(
                "{} {verb} a different bun build from the other {largest} nodes",
                odd.join(", ")
            )
        }
        // A tie: no build is "the" build, so name them all.
        _ => format!("nodes run {} different bun builds", groups.len()),
    };
    report.warnings.push(WtfFinding {
        id: "version-skew".to_string(),
        title,
        details,
        suggestion: "bring every node to one build with `relish upgrade`, then re-run `relish wtf`"
            .to_string(),
        correlated_events: Vec::new(),
        affected_resource: "cluster".to_string(),
        cause: None,
        strands: Vec::new(),
    });
}

/// Appliance OS findings (W6): a node whose OS update failed, and nodes on
/// different OS versions. Whether a newer release exists is `relish os
/// list`'s business: it needs the internet, and `wtf --watch` polls.
fn check_os(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(builds) = inputs.cluster.builds.value() else {
        return;
    };
    for build in builds {
        if let crate::os::rollout::OsUpdateState::Failed { target, reason } = &build.os_update {
            report.warnings.push(WtfFinding {
                id: "os-update-failed".to_string(),
                title: format!("{} couldn't update its OS to {target}", build.node_id),
                details: vec![reason.clone()],
                suggestion: "see the rollout with `relish os status`; `relish os resume` \
                             retries the node once the cause is fixed"
                    .to_string(),
                correlated_events: Vec::new(),
                affected_resource: format!("node/{}", build.node_id),
                cause: None,
                strands: Vec::new(),
            });
        }
    }
    let appliances: Vec<(&str, &str)> = builds
        .iter()
        .filter_map(|b| Some((b.node_id.as_str(), b.os_version.as_deref()?)))
        .collect();
    let versions: std::collections::BTreeSet<&str> = appliances.iter().map(|(_, v)| *v).collect();
    match versions.len() {
        0 => {}
        1 => report.ok.push(WtfOk {
            id: "os".to_string(),
            description: match appliances.as_slice() {
                [(node, version)] => format!("{node} runs OS {version}"),
                [(_, version), ..] => {
                    format!("all {} appliances run OS {version}", appliances.len())
                }
                [] => return,
            },
        }),
        _ => report.warnings.push(WtfFinding {
            id: "os-skew".to_string(),
            title: "appliances run different OS versions".to_string(),
            details: appliances
                .iter()
                .map(|(node, version)| format!("{node}: {version}"))
                .collect(),
            suggestion:
                "`relish os upgrade <version>` brings them in line; nodes already on it are skipped"
                    .to_string(),
            correlated_events: Vec::new(),
            affected_resource: "cluster".to_string(),
            cause: None,
            strands: Vec::new(),
        }),
    }
}

/// Nodes whose runc can miss a fast exec's exit (runc#5208, #2897). The
/// exec helper answers for a missed exit (#2881), so nothing is broken: the
/// report says it as a note on an OK row, not as a warning, and a node on
/// any other runc, or none, adds nothing. One row per affected version.
fn check_runc(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(builds) = inputs.cluster.builds.value() else {
        return;
    };
    let mut affected: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for build in builds {
        if let Some(note) = build
            .runc_version
            .as_deref()
            .and_then(crate::grill::runc_version::fast_exec_exit_note)
        {
            affected
                .entry(note)
                .or_default()
                .push(build.node_id.as_str());
        }
    }
    for (note, nodes) in affected {
        report.ok.push(WtfOk {
            id: "runc".to_string(),
            description: format!("{}: {note}", nodes.join(", ")),
        });
    }
}

fn check_council(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(council) = inputs.cluster.council.value() else {
        return;
    };
    if !council.enabled {
        report.ok.push(WtfOk {
            id: "council".to_string(),
            description: "standalone mode does not require a council".to_string(),
        });
        return;
    }
    if council.member_count == 0 || inputs.cluster.council.unknown_reason().is_some() {
        if !report.unknown.iter().any(|item| item.source == "council") {
            report.unknown.push(WtfUnknown {
                source: "council".into(),
                reason: "configured council membership is not known".into(),
                affected_resource: "council".into(),
            });
        }
        return;
    }
    let mut healthy = check_council_split(council, report);
    if council.leader.is_none() {
        healthy = false;
        report.critical.push(WtfFinding {
            id: "no-leader".to_string(),
            title: "council has no elected leader".to_string(),
            details: vec![format!(
                "{} of {} members answered",
                council.reachable_members, council.member_count
            )],
            suggestion:
                "council has no leader; check quorum and recent elections: `relish council`"
                    .to_string(),
            correlated_events: Vec::new(),
            affected_resource: "council".to_string(),
            cause: None,
            strands: Vec::new(),
        });
    }
    let quorum = council.member_count / 2 + 1;
    if council.reachable_members < quorum {
        healthy = false;
        report.critical.push(WtfFinding {
            id: "quorum-loss".to_string(),
            title: "council has lost quorum".to_string(),
            details: vec![format!(
                "{} reachable members; {} required from a council of {}",
                council.reachable_members, quorum, council.member_count
            )],
            suggestion: "restore failed council nodes or remove them from the council".to_string(),
            correlated_events: Vec::new(),
            affected_resource: "council".to_string(),
            cause: None,
            strands: Vec::new(),
        });
    } else if council.reachable_members < council.member_count {
        // Quorum holds, but a lost member leaves the membership list, so the
        // node check alone would call the smaller cluster healthy.
        healthy = false;
        let missing = council.member_count - council.reachable_members;
        report.warnings.push(WtfFinding {
            id: "council-member-down".to_string(),
            title: format!(
                "{missing} of {} council members did not answer",
                council.member_count
            ),
            details: vec![
                format!(
                    "quorum holds with {} of {}; {} more failure(s) would lose it",
                    council.reachable_members,
                    council.member_count,
                    council.reachable_members + 1 - quorum
                ),
                format!("not answering: {}", council.missing_members.join(", ")),
            ],
            suggestion: "bring the missing node back, or replace it: `relish nodes`, `relish local start <node>` on a laptop cluster".to_string(),
            correlated_events: Vec::new(),
            affected_resource: "council".to_string(),
            cause: None,
            strands: Vec::new(),
        });
    }
    if healthy {
        report.ok.push(WtfOk {
            id: "council".to_string(),
            description: format!(
                "council quorum healthy ({}/{})",
                council.reachable_members, council.member_count
            ),
        });
    }
}

/// Compare every node's own view of the council (#424): a fenced node, two
/// serving recovery epochs, or two leaders. Returns `false` if it found any.
fn check_council_split(council: &CouncilObservation, report: &mut WtfReport) -> bool {
    if council.nodes.is_empty() {
        return true;
    }
    let summary = crate::relish::council_view::summarise(&council.nodes);
    let mut healthy = true;
    let (split, replaced): (Vec<_>, Vec<_>) = summary
        .fenced
        .iter()
        .partition(|node| node.split_with.is_some());
    if !split.is_empty() {
        healthy = false;
        report.critical.push(WtfFinding {
            id: "council-recovery-split".to_string(),
            title: "two recoveries landed on the same epoch: both councils fenced themselves"
                .to_string(),
            details: split
                .iter()
                .map(|node| {
                    format!(
                        "{}: recovery epoch {}, but another recovery ({}) claims it too; it \
                         serves no Raft and refuses writes",
                        node.node_id,
                        node.epoch,
                        node.split_with.as_deref().unwrap_or("unknown")
                    )
                })
                .collect(),
            suggestion: "pick the council to keep, stop one of its nodes and run `relish council \
                         recover --force --data-dir <its data directory>` (it lands on a newer \
                         epoch); then stop the other side's nodes and `relish council re-enrol` \
                         each one"
                .to_string(),
            correlated_events: Vec::new(),
            affected_resource: "council".to_string(),
            cause: None,
            strands: Vec::new(),
        });
    }
    if !summary.fence_unpersisted.is_empty() {
        report.warnings.push(WtfFinding {
            id: "council-fence-unpersisted".to_string(),
            title: "a recovery fence could not be written to disk".to_string(),
            details: summary
                .fence_unpersisted
                .iter()
                .map(|(node, error)| format!("{node}: {error}; retrying"))
                .collect(),
            suggestion: "free space or fix the data directory on each node named; until the \
                         write lands, restarting that node would bring it back unfenced"
                .to_string(),
            correlated_events: Vec::new(),
            affected_resource: "council".to_string(),
            cause: None,
            strands: Vec::new(),
        });
    }
    if !replaced.is_empty() {
        healthy = false;
        report.critical.push(WtfFinding {
            id: "council-fenced".to_string(),
            title: format!(
                "{} node(s) fenced out of a council that `relish council recover` replaced",
                replaced.len()
            ),
            details: replaced
                .iter()
                .map(|node| {
                    format!(
                        "{}: belonged to recovery epoch {}, replaced by epoch {}; it serves no \
                         Raft and refuses writes",
                        node.node_id, node.epoch, node.fenced_by
                    )
                })
                .collect(),
            suggestion: "re-enrol each fenced node: stop it, run `relish council re-enrol \
                         --data-dir <its data directory>`, then start it so the current council \
                         admits it afresh"
                .to_string(),
            correlated_events: Vec::new(),
            affected_resource: "council".to_string(),
            cause: None,
            strands: Vec::new(),
        });
    }
    if summary.epochs.len() > 1 {
        healthy = false;
        report.critical.push(WtfFinding {
            id: "council-epoch-split".to_string(),
            title: "nodes serve different recovery epochs: two councils".to_string(),
            details: summary
                .epochs
                .iter()
                .map(|(epoch, nodes)| format!("epoch {epoch}: {}", nodes.join(", ")))
                .collect(),
            suggestion: format!(
                "the newest epoch ({}) is the recovered council; stop the nodes on older \
                 epochs, then `relish council re-enrol --data-dir <data directory>` each one",
                summary.epoch.unwrap_or_default()
            ),
            correlated_events: Vec::new(),
            affected_resource: "council".to_string(),
            cause: None,
            strands: Vec::new(),
        });
    }
    if !summary.lagging.is_empty() {
        healthy = false;
        report.warnings.push(WtfFinding {
            id: "council-voter-lagging".to_string(),
            title: format!(
                "{} council voter(s) answer but are not applying the log",
                summary.lagging.len()
            ),
            details: vec![crate::relish::council_view::describe_lagging(
                &summary.lagging,
            )],
            suggestion: "the voter counts towards quorum but can't commit writes; read its \
                         journal for a storage error (a full disk stops Raft), free space, \
                         then restart bun on it"
                .to_string(),
            correlated_events: Vec::new(),
            affected_resource: "council".to_string(),
            cause: None,
            strands: Vec::new(),
        });
    }
    if let Some(retired) = summary.retired_identities.filter(|r| r.nearly_full()) {
        healthy = false;
        report.warnings.push(WtfFinding {
            id: "council-retired-identities-nearly-full".to_string(),
            title: "the retired node identity list is nearly full".to_string(),
            details: vec![crate::relish::council_view::describe_retired_identities(
                &retired,
            )],
            suggestion: "retired identities are permanent, so a retired name is never reused; \
                         reuse names of nodes that are coming back instead of retiring them, \
                         and raise the limit with the maintainers if a cluster really needs more"
                .to_string(),
            correlated_events: Vec::new(),
            affected_resource: "council".to_string(),
            cause: None,
            strands: Vec::new(),
        });
    }
    if summary.leaders.len() > 1 {
        healthy = false;
        report.critical.push(WtfFinding {
            id: "council-multiple-leaders".to_string(),
            title: format!("{} nodes are reported as leader", summary.leaders.len()),
            details: vec![format!("leaders: {}", summary.leaders.join(", "))],
            suggestion: "compare every node's view with `relish council status`; a lasting \
                         second leader is a split brain, so stop the side on the older epoch"
                .to_string(),
            correlated_events: Vec::new(),
            affected_resource: "council".to_string(),
            cause: None,
            strands: Vec::new(),
        });
    }
    healthy
}

/// Restarts by instance; `None` holds those whose event named no instance.
type RestartsByInstance<'a> = BTreeMap<Option<&'a str>, Vec<&'a RestartObservation>>;

/// The instances that restarted [`CRASHLOOP_RESTARTS`] times or more inside
/// the window, with their restarts, by app and namespace. A crash loop is one
/// instance restarting over and over: three replicas that restarted once each
/// are three separate events (#2197). Restarts whose event named no instance
/// can't be told apart, so they're counted together under `None`.
fn crashlooping_instances(inputs: &WtfInputs) -> BTreeMap<(&str, &str), RestartsByInstance<'_>> {
    let Some(restarts) = inputs.applications.restarts.value() else {
        return BTreeMap::new();
    };
    let cutoff = inputs.collected_at.saturating_sub(CRASHLOOP_WINDOW_SECONDS);
    let mut grouped: BTreeMap<(&str, &str), RestartsByInstance> = BTreeMap::new();
    for restart in restarts.iter().filter(|restart| {
        restart.timestamp >= cutoff && app_matches(inputs.app.as_deref(), &restart.app)
    }) {
        grouped
            .entry((&restart.app, &restart.namespace))
            .or_default()
            .entry(restart.instance.as_deref())
            .or_default()
            .push(restart);
    }
    for instances in grouped.values_mut() {
        instances.retain(|_, restarts| restarts.len() >= CRASHLOOP_RESTARTS);
    }
    grouped.retain(|_, instances| !instances.is_empty());
    grouped
}

fn check_crashloops(inputs: &WtfInputs, report: &mut WtfReport) {
    if inputs.applications.restarts.value().is_none() {
        return;
    }

    let mut found = false;
    for ((app, namespace), instances) in crashlooping_instances(inputs) {
        found = true;
        let mut app_restarts = instances.values().flatten().collect::<Vec<_>>();
        app_restarts.sort_by_key(|restart| restart.timestamp);
        let mut correlated_events = app_restarts
            .iter()
            .map(|restart| CorrelatedEvent {
                timestamp: restart.timestamp,
                kind: "restart".to_string(),
                message: restart.reason.clone(),
            })
            .collect::<Vec<_>>();
        let deploy = recent_deploy(inputs, app, namespace);
        if let Some(deploy) = deploy {
            correlated_events.push(CorrelatedEvent {
                timestamp: deploy.started_at,
                kind: "deploy".to_string(),
                message: format!("deploy {} entered {}", deploy.operation_id, deploy.phase),
            });
        }
        // The app's own log line lands in `correlated_events[].message` and
        // inside the finding's `details` sentence, where an agent can't tell
        // it from our words. `relish agent diagnose` moves it into an
        // `untrusted` object (origin `workload_log`), the same wrapping
        // `relish agent logs` gives every line it returns. `wtf` answers a
        // human, so its own schema keeps the line as written.
        let log = first_error_log(inputs, app, namespace);
        if let Some(log) = log {
            correlated_events.push(CorrelatedEvent {
                timestamp: log.timestamp,
                kind: "log".to_string(),
                message: log.line.clone(),
            });
        }
        correlated_events.sort_by_key(|event| event.timestamp);

        let suggestion = if let Some(deploy) = deploy {
            let version = deploy.version.as_deref().unwrap_or("the recent version");
            format!(
                "the restart window follows deploy {} ({version}); inspect it and run `relish rollback {app}` if it caused the failure",
                deploy.operation_id
            )
        } else {
            format!(
                "app {app} is crashlooping; inspect its recent logs and run `relish rollback {app}` if this started after a deploy"
            )
        };
        let mut details = instances
            .iter()
            .map(|(instance, restarts)| match instance {
                Some(instance) => format!(
                    "instance {instance} restarted {} times in the last 15 minutes",
                    restarts.len()
                ),
                None => format!(
                    "{} restarts that name no instance in the last 15 minutes",
                    restarts.len()
                ),
            })
            .collect::<Vec<_>>();
        if let (Some(first), Some(entry)) = (details.first_mut(), log) {
            first.push_str(&format!("; first error: {}", entry.line));
        }
        report.critical.push(WtfFinding {
            id: "crashloop".to_string(),
            title: format!("app {app}/{namespace} restarted repeatedly"),
            details,
            suggestion,
            correlated_events,
            affected_resource: app_resource(app, namespace),
            cause: None,
            strands: Vec::new(),
        });
    }
    if !found {
        report.ok.push(WtfOk {
            id: "crashloops".to_string(),
            description: with_caveat(
                "no instance restarted three times in 15 minutes",
                inputs.applications.restarts.caveat(),
            ),
        });
    }
}

/// A host workload whose process owner died, and that Bun couldn't stop
/// (#3102), still runs with nothing to supervise, stop or restart it.
/// Only a person on the node can, so the finding says what to kill there.
fn check_orphaned_workloads(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(refusals) = inputs.applications.orphan_refusals.value() else {
        return;
    };
    let mut found = false;
    for refusal in refusals
        .iter()
        .filter(|refusal| app_matches(inputs.app.as_deref(), &refusal.app))
    {
        found = true;
        let OrphanRefusalObservation {
            node,
            app,
            namespace,
            instance,
            process_group,
            refusal: reason,
            timestamp,
        } = refusal;
        let suggestion = match process_group {
            Some(group) => format!(
                "on node {node}, check process group {group} is {instance}'s workload \
                 (`ps -o pid,args -g {group}`), then stop it by hand: `sudo kill -TERM -- \
                 -{group}`, and `sudo kill -KILL -- -{group}` if anything is left; Bun \
                 then retires the launch and starts the instance again"
            ),
            None => format!(
                "on node {node}, find {instance}'s workload processes (`relish events \
                 --app {app}` has the event) and stop them by hand; Bun then retires the \
                 launch and starts the instance again"
            ),
        };
        let group = process_group.map_or_else(|| "?".to_string(), |group| group.to_string());
        report.critical.push(WtfFinding {
            id: "orphaned-workload-refused".to_string(),
            title: format!(
                "instance {instance} on node {node} runs with no process owner, and Bun can't stop it"
            ),
            details: vec![
                format!("Bun refused to stop it: {reason}"),
                format!(
                    "its process group {group} still runs, unsupervised: nothing restarts, \
                     stops or limits it, and the instance can't start again until it's gone"
                ),
            ],
            suggestion,
            correlated_events: vec![CorrelatedEvent {
                timestamp: *timestamp,
                kind: "orphaned-workload".to_string(),
                message: format!("{instance}: refused: {reason}"),
            }],
            affected_resource: app_resource(app, namespace),
            cause: None,
            strands: Vec::new(),
        });
    }
    if !found {
        report.ok.push(WtfOk {
            id: "orphaned-workloads".to_string(),
            description: with_caveat(
                "no node holds a host workload it couldn't stop after its owner died",
                inputs.applications.orphan_refusals.caveat(),
            ),
        });
    }
}

/// An app stopped where it lives, and its node couldn't take the last
/// snapshot of its volumes (#3367): what it wrote since the sweep before is
/// on that disk alone. No row when there's none, as most clusters have no
/// snapshot schedule.
fn check_last_snapshots(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(failures) = inputs.applications.last_snapshot_failures.value() else {
        return;
    };
    for failure in failures
        .iter()
        .filter(|failure| app_matches(inputs.app.as_deref(), &failure.app))
    {
        let LastSnapshotFailureObservation {
            node,
            app,
            namespace,
            error,
            timestamp,
        } = failure;
        report.warnings.push(WtfFinding {
            id: "last-snapshot-failed".to_string(),
            title: format!(
                "app {app}/{namespace} stopped on {node}, which couldn't take its last snapshot"
            ),
            details: vec![
                format!("the last try failed: {error}"),
                format!(
                    "what it wrote since the scheduled snapshot before is only in its volumes on \
                     {node}"
                ),
            ],
            suggestion: format!(
                "keep the volume; fix what the error names (a full disk, say), then run `relish \
                 snapshot create {app} -n {namespace}`, with `--endpoint` naming {node} if the \
                 app still runs elsewhere. {node}'s next sweep uploads it"
            ),
            correlated_events: vec![CorrelatedEvent {
                timestamp: *timestamp,
                kind: "stop".to_string(),
                message: format!("{app}: last snapshot failed: {error}"),
            }],
            affected_resource: app_resource(app, namespace),
            cause: None,
            strands: Vec::new(),
        });
    }
}

fn recent_deploy<'a>(
    inputs: &'a WtfInputs,
    app: &str,
    namespace: &str,
) -> Option<&'a DeployObservation> {
    let cutoff = inputs.collected_at.saturating_sub(RECENT_DEPLOY_SECONDS);
    inputs
        .applications
        .deploys
        .value()?
        .iter()
        .filter(|deploy| {
            deploy.app == app && deploy.namespace == namespace && deploy.started_at >= cutoff
        })
        .max_by_key(|deploy| deploy.started_at)
}

fn first_error_log<'a>(
    inputs: &'a WtfInputs,
    app: &str,
    namespace: &str,
) -> Option<&'a LogObservation> {
    inputs
        .applications
        .recent_logs
        .value()?
        .iter()
        .filter(|log| log.app == app && log.namespace == namespace && log.is_error)
        .min_by_key(|log| log.timestamp)
}

fn check_services(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(services) = inputs.applications.services.value() else {
        return;
    };
    let mut found = false;
    for service in services
        .iter()
        .filter(|service| app_matches(inputs.app.as_deref(), &service.app))
        .filter(|service| service.desired_replicas > 0 && service.healthy_backends == 0)
    {
        found = true;
        let related = has_crashloop(inputs, &service.app, &service.namespace)
            .then_some("the crashloop finding for this app")
            .or_else(|| {
                has_stuck_deploy(inputs, &service.app, &service.namespace)
                    .then_some("the deploy-stuck finding for this app")
            });
        let (details, suggestion) = if let Some(related) = related {
            (
                vec![format!(
                    "0 of {} backends are healthy; see {related}",
                    service.total_backends
                )],
                format!("resolve {related} first, then verify service discovery"),
            )
        } else {
            (
                vec![format!(
                    "0 of {} backends are healthy for {} desired replicas",
                    service.total_backends, service.desired_replicas
                )],
                format!(
                    "service {} has no healthy backends; check health-check configuration and instance logs",
                    service.app
                ),
            )
        };
        report.critical.push(WtfFinding {
            id: "no-backends".to_string(),
            title: format!(
                "service {}/{} has no healthy backends",
                service.app, service.namespace
            ),
            details,
            suggestion,
            correlated_events: Vec::new(),
            affected_resource: app_resource(&service.app, &service.namespace),
            cause: None,
            strands: Vec::new(),
        });
    }
    if !found {
        report.ok.push(WtfOk {
            id: "services".to_string(),
            description: "all deployed services have a healthy backend".to_string(),
        });
    }
}

/// The members gossip calls suspect or dead, each with since when, as the
/// cluster summary reads them (#2826).
fn unreachable_nodes(inputs: &WtfInputs) -> BTreeMap<String, Option<u64>> {
    inputs
        .cluster
        .nodes
        .value()
        .into_iter()
        .flatten()
        .filter(|node| {
            matches!(
                node.membership_state.to_ascii_lowercase().as_str(),
                "suspect" | "dead"
            )
        })
        .map(|node| (node.node_id.clone(), node.unreachable_since_unix_ms))
        .collect()
}

/// The members gossip calls dead: the cluster has given up on them.
fn dead_nodes(inputs: &WtfInputs) -> BTreeSet<String> {
    inputs
        .cluster
        .nodes
        .value()
        .into_iter()
        .flatten()
        .filter(|node| node.membership_state.eq_ignore_ascii_case("dead"))
        .map(|node| node.node_id.clone())
        .collect()
}

/// What to do about an app the scheduler couldn't place in full, for its
/// reason. Only a missing writer-lease fence (#3284) needs something other
/// than nodes, room, labels or an allowlist.
fn unschedulable_suggestion(
    reason: &crate::reported::Reported<crate::meat::types::UnplacedReason>,
) -> &'static str {
    use crate::reported::Reported;
    match reason {
        Reported::Unknown(_) => {
            "this `relish` can't read the reason the leader gave; if the cluster runs a later \
             release, upgrade `relish` and run `relish wtf` again"
        }
        Reported::Known(crate::meat::types::UnplacedReason::NoWriterLease) => {
            "run Bun on rootful runc on at least one node (rootless runc can't stop an app \
             whose workload owner died), or remove the app's standby; the scheduler places \
             the rest as soon as a node can take them"
        }
        _ => {
            "add nodes or free room on the ones there, relax the app's required labels, or \
             allow its binary in [process_workloads]; the scheduler places the rest as soon \
             as a node can take them"
        }
    }
}

/// `replicas-unknown`: where an app's unseen replicas were last placed and
/// since when their node can't be reached.
fn replicas_unknown_finding(
    inputs: &WtfInputs,
    app: &ReplicaObservation,
    unseen: &[crate::bun::summary::UnseenReplicas],
) -> WtfFinding {
    let state_of = |node: &str| {
        inputs
            .cluster
            .nodes
            .value()
            .and_then(|nodes| nodes.iter().find(|known| known.node_id == node))
            .map_or_else(
                || "unreachable".to_string(),
                |known| known.membership_state.to_ascii_lowercase(),
            )
    };
    let mut details: Vec<String> = unseen
        .iter()
        .map(|unseen| {
            let replica = if unseen.replicas == 1 {
                "its replica still runs"
            } else {
                "its replicas still run"
            };
            format!(
                "{} is {}: whether {replica} there is unknown",
                unseen.node,
                state_of(&unseen.node)
            )
        })
        .collect();
    if let Some(reason) = &app.unschedulable {
        details.push(format!("the scheduler can't move it elsewhere: {reason}"));
    }
    let nodes: Vec<&str> = unseen.iter().map(|u| u.node.as_str()).collect();
    let look = format!(
        "look at {} and the network to it, not at the app: the replica may still be running \
         there; `relish nodes --unhealthy` shows the node",
        nodes.join(" and ")
    );
    let retire = advice::retire_command("<node>");
    let suggestion = match (&app.standby, nodes.as_slice()) {
        // An app with a standby runs one replica, so there's one node.
        (Some(standby), [home]) => {
            let cost = cost_of_retiring(standby)
                .map(|cost| format!("; {cost}"))
                .unwrap_or_default();
            let first = uncordon_first(app, home)
                .map(|uncordon| format!("{uncordon}; "))
                .unwrap_or_default();
            format!(
                "{first}{look}; if it stays away, {}; only then, if it's gone for good, {retire} \
                 retires it{cost}",
                way_out(standby, app, home).words()
            )
        }
        _ => format!("{look}, and if it's gone for good, {retire} retires it"),
    };
    WtfFinding {
        id: "replicas-unknown".to_string(),
        title: format!(
            "app {}",
            crate::bun::summary::describe_unseen(&app.app, &app.namespace, unseen)
        ),
        details,
        suggestion,
        correlated_events: Vec::new(),
        affected_resource: app_resource(&app.app, &app.namespace),
        // `causes::relate_to_dead_nodes` names the node as the cause.
        cause: None,
        strands: Vec::new(),
    }
}

/// An app running fewer replicas than it wants is degraded even when every
/// replica that does run is healthy, so `check_services` can't see it.
fn check_replicas(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(apps) = inputs.applications.replicas.value() else {
        return;
    };
    let unreachable = unreachable_nodes(inputs);
    let dead = dead_nodes(inputs);
    let mut found = false;
    for app in apps
        .iter()
        .filter(|app| app_matches(inputs.app.as_deref(), &app.app))
    {
        // #2335: the app runs, but a sidecar it was deployed with doesn't,
        // and won't until the app restarts, which the same check refuses.
        if let Some(first) = app.refused_sidecars.first() {
            found = true;
            report.warnings.push(WtfFinding {
                id: "sidecar-refused".to_string(),
                title: format!(
                    "app {}/{} runs without a sidecar the node refused to start again: {}",
                    app.app, app.namespace, first.reason
                ),
                details: app
                    .refused_sidecars
                    .iter()
                    .map(|refused| {
                        format!(
                            "{} on {}: {}",
                            refused.instance, refused.node, refused.reason
                        )
                    })
                    .collect(),
                suggestion: "list the host path in the node's [storage] allowed_host_paths and \
                             restart Bun, or change the app's volume or config-file `source` and \
                             apply it again; the app's own next restart is refused until then"
                    .to_string(),
                correlated_events: Vec::new(),
                affected_resource: app_resource(&app.app, &app.namespace),
                cause: None,
                strands: Vec::new(),
            });
        }
        // #1315: the app runs, but a sidecar beside it keeps dying, so
        // whatever it does for the app (a proxy, a log shipper) keeps
        // stopping.
        if let Some(worst) = app
            .crashing_sidecars
            .iter()
            .max_by_key(|sidecar| sidecar.restart_count)
        {
            found = true;
            report.warnings.push(WtfFinding {
                id: "sidecar-crash-loop".to_string(),
                title: format!(
                    "app {}/{} runs with a sidecar that keeps crashing: {} restarted {} times",
                    app.app, app.namespace, worst.sidecar, worst.restart_count
                ),
                details: app
                    .crashing_sidecars
                    .iter()
                    .map(|sidecar| {
                        format!(
                            "{} on {}: {} after {} restarts",
                            sidecar.sidecar, sidecar.node, sidecar.state, sidecar.restart_count
                        )
                    })
                    .collect(),
                suggestion: format!(
                    "check the sidecar's image, command and env with `relish apps {} --spec`, \
                     fix what makes it exit, and apply the app again",
                    app.app
                ),
                correlated_events: Vec::new(),
                affected_resource: app_resource(&app.app, &app.namespace),
                cause: None,
                strands: Vec::new(),
            });
        }
        // #1315: a sidecar that's down short of a crash loop, failing its
        // own health check or restarting, which `relish status` warns
        // about (maintainer, 19 Dec 2026).
        if let Some(first) = app.down_sidecars.first() {
            found = true;
            report.warnings.push(WtfFinding {
                id: "sidecar-down".to_string(),
                title: format!(
                    "app {}/{} runs with a sidecar that's down: {} is {}",
                    app.app, app.namespace, first.sidecar, first.state
                ),
                details: app
                    .down_sidecars
                    .iter()
                    .map(|sidecar| {
                        format!(
                            "{} on {}: {} after {} restarts",
                            sidecar.sidecar, sidecar.node, sidecar.state, sidecar.restart_count
                        )
                    })
                    .collect(),
                suggestion: format!(
                    "`relish apps {} --instances` lists each sidecar under its instance; a \
                     not-ready one fails its own health check, and `relish logs {}` and \
                     `relish apps {} --spec` show why",
                    app.app, app.app, app.app
                ),
                correlated_events: Vec::new(),
                affected_resource: app_resource(&app.app, &app.namespace),
                cause: None,
                strands: Vec::new(),
            });
        }
        // #2862: a dead node cut off from the cluster may still answer
        // `wtf` directly and report the replica its own Bun restarted. The
        // cluster has given up on that node, so the replica isn't one the
        // app can count on.
        let running_on = |node: &str| {
            if dead.contains(node) {
                0
            } else {
                app.running.get(node).copied().unwrap_or(0)
            }
        };
        let running: u32 = app.running.keys().map(|node| running_on(node)).sum();
        if running >= app.desired_replicas {
            continue;
        }
        found = true;
        // #881: waiting won't start these. The runtime refused the launch,
        // and only installing the binary or fixing the spec changes that.
        if let Some(first) = app.launch_failures.first() {
            report.critical.push(WtfFinding {
                id: "launch-failed".to_string(),
                title: format!(
                    "app {}/{} cannot start: {}",
                    app.app, app.namespace, first.reason
                ),
                details: app
                    .launch_failures
                    .iter()
                    .map(|failure| {
                        format!(
                            "{} on {}: {}",
                            failure.instance, failure.node, failure.reason
                        )
                    })
                    .collect(),
                suggestion: "install the binary on the node, or fix the app's `exec` or \
                             `command` and apply it again"
                    .to_string(),
                correlated_events: Vec::new(),
                affected_resource: app_resource(&app.app, &app.namespace),
                cause: None,
                strands: Vec::new(),
            });
            continue;
        }
        // The scheduler isn't failing to find room: the namespace quota
        // forbids it, and only the operator can change that.
        if let Some(reason) = &app.blocked {
            report.warnings.push(WtfFinding {
                id: "quota-blocked".to_string(),
                title: format!(
                    "app {}/{} is not placed: its namespace quota has no room",
                    app.app, app.namespace
                ),
                details: vec![reason.clone()],
                suggestion: format!(
                    "raise the quota in the [namespace.{}] block and apply it, or shrink or \
                     delete other apps in {}; the app is placed on the next scheduling pass",
                    app.namespace, app.namespace
                ),
                correlated_events: Vec::new(),
                affected_resource: app_resource(&app.app, &app.namespace),
                cause: None,
                strands: Vec::new(),
            });
            continue;
        }
        // #3309: a recovered council's hold, which only the operator lifts.
        if !app.volume_held_on.is_empty() {
            report.critical.push(volume_held_finding(app));
            continue;
        }
        // Not a lost replica the scheduler will replace: it holds the app
        // back on purpose, because anywhere else the volume would be empty.
        if let Some(home) = app.volume_home_problem.problem() {
            let (critical, finding) = home_problem_finding(inputs, app, home, running);
            if critical {
                report.critical.push(finding);
            } else {
                report.warnings.push(finding);
            }
            continue;
        }
        // #3485: the leader can't say whether the app waits for a home.
        // That's no reason to call it lost replicas, nor to call it fine.
        let in_doubt = app.volume_home_problem == VolumeHomeProblem::Unknown;
        if in_doubt {
            report.unknown.push(WtfUnknown {
                source: "volume_homes".to_string(),
                reason: format!(
                    "{running} of {} replicas run, and the leader can't say yet whether the app \
                     waits for the node that holds its volume; run this again in a few seconds",
                    app.desired_replicas
                ),
                affected_resource: app_resource(&app.app, &app.namespace),
            });
        }
        // #2826: replicas on a node gossip calls suspect or dead may still
        // run; nobody can see them. When they make up the shortfall, that's
        // the finding, ahead of the scheduler's: a pinned app it can't move
        // reads as short there, but the problem is the node, not the labels
        // or the room.
        let unseen = crate::bun::summary::unseen_replicas(&app.placed, &unreachable);
        let unseen_count: u32 = unseen.iter().map(|u| u.replicas).sum();
        if !unseen.is_empty() && running.saturating_add(unseen_count) >= app.desired_replicas {
            report
                .warnings
                .push(replicas_unknown_finding(inputs, app, &unseen));
            continue;
        }
        // #702: the scheduler placed what fits and recorded why the rest
        // has no node. That's the finding, with the reason it gave.
        if let Some(short) = &app.unschedulable {
            report.warnings.push(WtfFinding {
                id: "unschedulable".to_string(),
                title: format!(
                    "app {}/{} is unschedulable: {running} of {} replicas running",
                    app.app, app.namespace, app.desired_replicas
                ),
                details: vec![short.to_string()],
                suggestion: unschedulable_suggestion(&short.reason).to_string(),
                correlated_events: Vec::new(),
                affected_resource: app_resource(&app.app, &app.namespace),
                cause: None,
                strands: Vec::new(),
            });
            continue;
        }
        if in_doubt {
            continue;
        }
        let replicas = |count: u32| {
            if count == 1 {
                "1 replica".to_string()
            } else {
                format!("{count} replicas")
            }
        };
        let mut details = Vec::new();
        for (node, placed) in &app.placed {
            let here = running_on(node);
            if here >= *placed {
                continue;
            }
            let missing = placed - here;
            let verb = if missing == 1 { "is" } else { "are" };
            let mut line = format!("{} placed on {node} {verb} not running", replicas(missing));
            let member = inputs
                .cluster
                .nodes
                .value()
                .map(|nodes| nodes.iter().any(|known| known.node_id == *node));
            if app.unanswered.contains(node) {
                line.push_str(&format!(" ({node} did not answer)"));
            } else if member == Some(false) {
                line.push_str(&format!(" ({node} is not a live member)"));
            }
            details.push(line);
        }
        details.extend(
            app.exited
                .iter()
                .map(|exit| format!("{} on {} {}", exit.instance, exit.node, exit.reason)),
        );
        let placed: u32 = app.placed.values().sum();
        if placed < app.desired_replicas {
            let unplaced = app.desired_replicas - placed;
            let verb = if unplaced == 1 { "has" } else { "have" };
            details.push(format!("{} {verb} no placement yet", replicas(unplaced)));
        }
        let mut title = format!(
            "app {}/{} runs {running} of {} replicas",
            app.app, app.namespace, app.desired_replicas
        );
        let mut suggestion = format!(
            "the scheduler replaces replicas on a lost node within a minute or two; \
             if this persists, check `relish apps {}` and `relish logs {}`, and bring a \
             stopped node back with `relish local start <node>` on a laptop cluster",
            app.app, app.app
        );
        // #3214: a cold move stops the replica it carries, so the app is
        // short until the target starts it. Name the move, or it reads as
        // an outage.
        let missing = app.desired_replicas.saturating_sub(running);
        if let Some(record) = moving_replica(inputs, app, missing) {
            title.push_str(&format!(
                ": {} (`relish move status {}`)",
                move_doing(record),
                record.id
            ));
            suggestion = format!(
                "a cold move stops the replica while it carries it from {} to {}, and starts \
                 it there once its state is in; `relish move status {}` follows it",
                record.source, record.target, record.id
            );
        }
        report.warnings.push(WtfFinding {
            id: "under-replicated".to_string(),
            title,
            details,
            suggestion,
            correlated_events: Vec::new(),
            affected_resource: app_resource(&app.app, &app.namespace),
            cause: None,
            strands: Vec::new(),
        });
    }
    if !found {
        report.ok.push(WtfOk {
            id: "replicas".to_string(),
            description: "every app runs its desired replicas".to_string(),
        });
    }
}

/// A move in flight that keeps one of `app`'s replicas from running: its
/// source has been told to stop it, and the target hasn't finished taking
/// it over (#3214). Only when such moves cover the whole of `missing`: a
/// move doesn't explain a second replica that's down for its own reasons,
/// as a forced drain doesn't (`causes.rs`).
fn moving_replica<'a>(
    inputs: &'a WtfInputs,
    app: &ReplicaObservation,
    missing: u32,
) -> Option<&'a crate::moves::MoveRecord> {
    let moving: Vec<&crate::moves::MoveRecord> = inputs
        .cluster
        .moves
        .value()?
        .iter()
        .filter(|record| {
            record.replica.app.name == app.app
                && record.replica.app.namespace == app.namespace
                && record.phase.source_told_to_stop()
                && !record.phase.is_finished()
        })
        .collect();
    let covered = u32::try_from(moving.len()).unwrap_or(u32::MAX) >= missing;
    covered.then(|| moving.first().copied()).flatten()
}

/// What a move is doing to the replica it carries, for a finding's title:
/// `move m2 is copying its volume to wyse-2`.
fn move_doing(record: &crate::moves::MoveRecord) -> String {
    use crate::moves::MovePhase::*;
    let (id, source, target) = (record.id, &record.source, &record.target);
    match record.phase {
        Prepared => format!("move {id} is stopping it on {source} for {target}"),
        SourceFenced if record.carries_volumes => {
            format!("move {id} is copying its volume to {target}")
        }
        SourceFenced => format!("move {id} is handing it to {target}"),
        StateReady | ActivationAuthorised => format!("move {id} is starting it on {target}"),
        Active | SourceIndependent => {
            format!("move {id} is waiting for it to turn healthy on {target}")
        }
        Requested | Completed | Cancelled | RecoveryRequired | Released => {
            format!("move {id} is {}", record.phase)
        }
    }
}

/// #692: an app whose current spec failed to roll out on a node. The
/// leader holds the other nodes on the previous spec and won't try the
/// failed one again, so nothing changes until the operator applies a
/// different spec: a warning that says so, and how.
/// The `health` check (#634): instances a node gave up on as never ready,
/// instances flapping between ready and not ready without a restart (the
/// case withdraw-early-restart-late keeps quiet), and, as a note, instances
/// past half their startup window. With none of those there's no row.
fn check_health(inputs: &WtfInputs, report: &mut WtfReport) {
    use crate::bun::health::{FLAPPING_WITHDRAWALS_PER_HOUR, HealthPhase};
    let Some(apps) = inputs.applications.replicas.value() else {
        return;
    };
    for app in apps
        .iter()
        .filter(|app| app_matches(inputs.app.as_deref(), &app.app))
    {
        let resource = app_resource(&app.app, &app.namespace);
        if !app.never_ready.is_empty() {
            report.warnings.push(WtfFinding {
                id: "never-ready".to_string(),
                title: format!(
                    "app {}/{} has {} instance(s) given up as never ready",
                    app.app,
                    app.namespace,
                    app.never_ready.len()
                ),
                details: app
                    .never_ready
                    .iter()
                    .map(|given_up| {
                        format!(
                            "{} on {}: {}",
                            given_up.instance, given_up.node, given_up.reason
                        )
                    })
                    .collect(),
                suggestion: format!(
                    "the same check fails the same way after every restart, so the node \
                     stopped trying: run `relish agent explain --restart {}` for the probe and its \
                     error, fix the check's path, port or command (or give a slow starter \
                     a longer startup_timeout) and apply again",
                    app.never_ready[0].instance
                ),
                correlated_events: Vec::new(),
                affected_resource: resource.clone(),
                cause: None,
                strands: Vec::new(),
            });
        }
        let flapping: Vec<&HealthObservation> = app
            .health
            .iter()
            .filter(|seen| seen.health.withdrawals_last_hour >= FLAPPING_WITHDRAWALS_PER_HOUR)
            .collect();
        if let Some(first) = flapping.first() {
            report.warnings.push(WtfFinding {
                id: "health-flapping".to_string(),
                title: format!(
                    "app {}/{} has {} instance(s) flipping between ready and not ready",
                    app.app,
                    app.namespace,
                    flapping.len()
                ),
                details: flapping
                    .iter()
                    .map(|seen| {
                        format!(
                            "{} on {}: withdrawn {} times in the last hour without a restart; \
                             now {} ({})",
                            seen.instance,
                            seen.node,
                            seen.health.withdrawals_last_hour,
                            seen.health.describe(),
                            seen.health.probe
                        )
                    })
                    .collect(),
                suggestion: format!(
                    "each flip withdraws and restores {}'s traffic, so its clients see refused \
                     connections; check what its probe depends on (a slow dependency, CPU \
                     throttling), give the check a longer timeout, or raise threshold_healthy \
                     so one lucky pass doesn't put it back",
                    first.instance
                ),
                correlated_events: Vec::new(),
                affected_resource: resource.clone(),
                cause: None,
                strands: Vec::new(),
            });
        }
        for seen in app.health.iter().filter(|seen| {
            seen.health.phase == HealthPhase::Starting
                && match (seen.health.for_seconds, seen.health.limit_seconds) {
                    (Some(elapsed), Some(limit)) => elapsed.saturating_mul(2) > limit,
                    _ => false,
                }
        }) {
            report.ok.push(WtfOk {
                id: "health".to_string(),
                description: format!(
                    "{} on {} is still starting, past half its window: {} ({})",
                    seen.instance,
                    seen.node,
                    seen.health.describe(),
                    seen.health.probe
                ),
            });
        }
    }
}

/// #632: an app's last recovery rehearsal failed, or its scratch copy
/// wasn't confirmed gone. A failed rehearsal says the archives may not
/// bring the app back; a pass says nothing here.
fn check_rehearsals(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(apps) = inputs.applications.replicas.value() else {
        return;
    };
    for app in apps
        .iter()
        .filter(|app| app_matches(inputs.app.as_deref(), &app.app))
    {
        let Some(last) = &app.last_rehearsal else {
            continue;
        };
        if last.outcome == crate::rehearsal::LastOutcome::Unknown {
            report.unknown.push(cant_read(
                "last_rehearsal",
                app,
                "how its last recovery rehearsal ended",
            ));
        }
        if let Some(finding) = rehearsal_finding(app, last) {
            report.warnings.push(finding);
        }
    }
}

/// An UNKNOWN row for `what` about an app, which the leader answered with a
/// word this `relish` can't read (#3485).
fn cant_read(source: &str, app: &ReplicaObservation, what: &str) -> WtfUnknown {
    WtfUnknown {
        source: source.to_string(),
        reason: format!(
            "this `relish` can't read what the leader says about {what}; if the cluster runs a \
             later release, upgrade `relish` and run `relish wtf` again"
        ),
        affected_resource: app_resource(&app.app, &app.namespace),
    }
}

fn rehearsal_finding(
    app: &ReplicaObservation,
    last: &crate::rehearsal::LastRehearsal,
) -> Option<WtfFinding> {
    let when = |ms: u64| {
        crate::relish::commands::rfc3339(ms / 1000).unwrap_or_else(|| "earlier".to_string())
    };
    let cleanup = match &last.cleanup {
        crate::rehearsal::LastCleanup::Confirmed => None,
        crate::rehearsal::LastCleanup::Pending => {
            Some("its scratch copy is still being removed".to_string())
        }
        crate::rehearsal::LastCleanup::Unconfirmed { reason } => {
            Some(format!("its scratch copy wasn't confirmed gone: {reason}"))
        }
        crate::rehearsal::LastCleanup::Unknown => {
            Some("this `relish` can't read whether its scratch copy is gone".to_string())
        }
    };
    let (title, mut details) = match &last.outcome {
        crate::rehearsal::LastOutcome::Failed { code, reason } => (
            format!(
                "app {}/{}'s last recovery rehearsal failed ({code})",
                app.app, app.namespace
            ),
            vec![
                format!(
                    "rehearsal {} started {}: {reason}",
                    last.id,
                    when(last.started_at_unix_ms)
                ),
                "its archives may not bring the app back; until a rehearsal passes, treat \
                 them as untested"
                    .to_string(),
            ],
        ),
        // A pass always has its cleanup confirmed; a running one is
        // nobody's problem yet.
        // `check_rehearsals` reports an unknown one as a check it couldn't
        // make.
        crate::rehearsal::LastOutcome::Running
        | crate::rehearsal::LastOutcome::Passed
        | crate::rehearsal::LastOutcome::Unknown => return None,
    };
    details.extend(cleanup);
    Some(WtfFinding {
        id: "rehearsal-failed".to_string(),
        title,
        details,
        suggestion: format!(
            "`relish snapshot rehearsals {app}` shows the report; fix what it names and \
             `relish snapshot rehearse {app} --from <url>` again (a code such as wrong_key or \
             corrupted is the archive's, and `relish snapshot list {app} --from <url>` lists \
             the others); a scratch copy left behind is removed when its test lease expires",
            app = app.app
        ),
        correlated_events: Vec::new(),
        affected_resource: app_resource(&app.app, &app.namespace),
        cause: None,
        strands: Vec::new(),
    })
}

fn check_rollouts(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(apps) = inputs.applications.replicas.value() else {
        return;
    };
    for app in apps
        .iter()
        .filter(|app| app_matches(inputs.app.as_deref(), &app.app))
    {
        for wait in &app.rollout_waiting_on {
            if wait.reason == crate::cluster::rollout::RolloutWaitReason::Unknown {
                report.unknown.push(cant_read(
                    "rollout_waiting_on",
                    app,
                    &format!("why rollout {} waits on {}", wait.rollout, wait.node),
                ));
                continue;
            }
            report.warnings.push(rollout_waiting_finding(app, wait));
        }
        let Some(failure) = &app.rollout_failed else {
            continue;
        };
        report.warnings.push(WtfFinding {
            id: "rollout-failed".to_string(),
            title: format!(
                "app {}/{}'s rollout failed on {}; its other nodes stay on the previous spec",
                app.app, app.namespace, failure.node
            ),
            details: vec![failure.reason.clone()],
            suggestion: format!(
                "fix the spec and apply it, or `relish rollback {}`; applying the same spec \
                 again does not retry it",
                app.app
            ),
            correlated_events: Vec::new(),
            affected_resource: app_resource(&app.app, &app.namespace),
            cause: None,
            strands: Vec::new(),
        });
    }
}

/// #3082: a node out of the cluster holds a step of an app's rollout, and
/// with it part of the rollout's budget, so the rest of the rollout waits
/// on it until it comes back or leaves the placement.
fn rollout_waiting_finding(
    app: &ReplicaObservation,
    wait: &crate::cluster::rollout::RolloutWait,
) -> WtfFinding {
    let node = &wait.node;
    if wait.reason == crate::cluster::rollout::RolloutWaitReason::Drain {
        // #3098: a node a drain is emptying of the app gets no rollout
        // step, so the rollout completes once its replicas have moved.
        return WtfFinding {
            id: "rollout-waiting-for-drain".to_string(),
            title: format!(
                "app {}/{}'s rollout {} waits for the drain of {node}",
                app.app, app.namespace, wait.rollout
            ),
            details: vec![format!(
                "{node} is being drained (since {}), so the rollout doesn't roll its \
                 replicas in place: each reaches the new version when its replacement \
                 starts on another node, and the rollout completes once they've moved",
                crate::relish::commands::rfc3339(wait.granted_at_unix_ms / 1000)
                    .unwrap_or_else(|| "earlier".to_string())
            )],
            // #661: whose drain it waits for says what ends it.
            suggestion: match &wait.os_rollout {
                None => format!(
                    "`relish drain status {node}` says what the drain still waits for; \
                     `relish uncordon {node}` ends it, and the rollout then rolls the \
                     replicas where they are"
                ),
                Some(rollout_id) => format!(
                    "`relish drain status {node}` says what the drain still waits for and \
                     what OS rollout {rollout_id}, whose drain it is, does next; the drain \
                     ends when that rollout lets go of {node} (after its reboot, if its \
                     update fails, or with `relish os abort`), and the app's rollout then \
                     rolls the replicas still there where they are"
                ),
            },
            correlated_events: Vec::new(),
            affected_resource: app_resource(&app.app, &app.namespace),
            cause: None,
            strands: Vec::new(),
        };
    }
    let back = format!(
        "{}bring {node} back (start bun, or the machine) and the rollout carries on",
        uncordon_first(app, node)
            .map(|uncordon| format!("{uncordon}; then "))
            .unwrap_or_default()
    );
    let retire = advice::retire_command(node);
    let suggestion = match &app.standby {
        Some(standby) => {
            let cost = cost_of_retiring(standby)
                .map(|cost| format!("; {cost}"))
                .unwrap_or_default();
            format!(
                "{back}; if it stays away, {}; only then, if {node} is gone for good, {retire} \
                 retires it and the step ends{cost}",
                way_out(standby, app, node).words()
            )
        }
        None => format!(
            "{back}; if {node} is gone for good, {retire} retires it, its replicas move and the \
             step ends"
        ),
    };
    WtfFinding {
        id: "rollout-waiting".to_string(),
        title: format!(
            "app {}/{}'s rollout {} waits on {node}, which is out of the cluster",
            app.app, app.namespace, wait.rollout
        ),
        details: vec![format!(
            "{node} holds a step of the rollout, granted {}, and with it part of the \
             rollout's budget; the rest of the rollout waits until {node} reports again or \
             its replicas move",
            crate::relish::commands::rfc3339(wait.granted_at_unix_ms / 1000)
                .unwrap_or_else(|| "earlier".to_string())
        )],
        suggestion,
        correlated_events: Vec::new(),
        affected_resource: app_resource(&app.app, &app.namespace),
        cause: None,
        strands: Vec::new(),
    }
}

/// #3309: after a council recovery, the app's held homes start it only on
/// the volume they had. A home that came back on an empty disk leaves it
/// unstarted until the operator restores it, or stops and applies it to
/// start it on an empty volume.
fn volume_held_finding(app: &ReplicaObservation) -> WtfFinding {
    let nodes = app.volume_held_on.join(", ");
    let target = app.volume_held_on.first().map_or("NODE", String::as_str);
    let namespace = |flag: &str| {
        if app.namespace == "default" {
            String::new()
        } else {
            format!(" {flag} {}", app.namespace)
        }
    };
    WtfFinding {
        id: "volume-held-after-recovery".to_string(),
        title: format!(
            "app {}/{} isn't started: after the council recovery, {nodes} starts it only on \
             the volume it had there",
            app.app, app.namespace
        ),
        details: vec![format!(
            "a node that came back under an old name on an empty disk would otherwise start \
             it on a new, empty volume, and what it wrote there would be lost when you \
             restored; {nodes} logs which volume it lacks"
        )],
        suggestion: format!(
            "stop it (`relish stop {app}{stop_ns}`), then bring its data back with `relish \
             snapshot restore {app}{restore_ns} --from URL --to {target}` and `relish apply` \
             its file; or, if an empty volume is what you want, `relish apply` its file \
             straight after the stop",
            app = app.app,
            stop_ns = namespace("--namespace"),
            restore_ns = namespace("-n"),
        ),
        correlated_events: Vec::new(),
        affected_resource: app_resource(&app.app, &app.namespace),
        cause: None,
        strands: Vec::new(),
    }
}

/// #423: a managed-volume app whose home node is out of the cluster waits
/// for it. That's an outage until someone brings the node back or writes
/// its data off, so it's critical, and it says which of the two to do. An
/// app whose standby holds a usable copy has a better way out than either.
///
/// When a forced drain stopped the app there, the node coming back isn't
/// enough: the drain holds the app until the uncordon, so that comes first,
/// and a failover is the second choice.
fn volume_home_away_finding(
    app: &ReplicaObservation,
    problem: &HomeProblem,
    running: u32,
) -> WtfFinding {
    let home = problem.node.as_str();
    let retire = advice::retire_command(home);
    let back = format!(
        "bring {home} back (start bun, or the machine) and the app starts there with its data"
    );
    let first = uncordon_first(app, home);
    let drained = first.is_some();
    let uncordon = format!("{}; then {back}", first.unwrap_or_default());
    let empty = format!(
        "if {home} is gone for good, {retire} writes its volume off and lets the app start on \
         another node with an empty volume"
    );
    let way = app
        .standby
        .as_ref()
        .map(|standby| (way_out(standby, app, home), cost_of_retiring(standby)));
    let suggestion = match way {
        None if drained => format!("{uncordon}; {empty}"),
        None => format!("{back}; {empty}"),
        Some((WayOut::None(why), cost)) => {
            let out = match cost {
                None => empty,
                Some(cost) => {
                    format!("if {home} is gone for good, {retire} writes its volume off: {cost}")
                }
            };
            if drained {
                format!("{uncordon}; {why}; {out}")
            } else {
                format!("{why}; {back}; {out}")
            }
        }
        // The leader is about to act: nothing to choose between.
        Some((WayOut::ByItself(wait), _)) if !drained => {
            format!("{wait}; don't write {home} off before it has, or the app starts empty")
        }
        Some((WayOut::ByItself(other) | WayOut::ByHand(other), cost)) => {
            let (first, second) = if drained {
                (uncordon.as_str(), other.as_str())
            } else {
                (other.as_str(), back.as_str())
            };
            format!(
                "{first}; or {second}; only if you want neither, {retire} writes {home}'s volume \
                 off{}",
                cost.map(|cost| format!(": {cost}")).unwrap_or_default()
            )
        }
    };
    WtfFinding {
        id: "volume-home-away".to_string(),
        title: waiting_title(app, problem, running),
        details: vec![STAYS_WITH_ITS_VOLUME.to_string()],
        suggestion,
        correlated_events: Vec::new(),
        affected_resource: app_resource(&app.app, &app.namespace),
        cause: None,
        strands: Vec::new(),
    }
}

/// `app db/prod waits for node-2, which holds its volume: it is cordoned (0
/// of 1 replicas running)`, the title every `volume-home-*` finding has.
fn waiting_title(app: &ReplicaObservation, problem: &HomeProblem, running: u32) -> String {
    format!(
        "app {}/{} {} ({running} of {} replicas running)",
        app.app,
        app.namespace,
        problem.describe(),
        app.desired_replicas
    )
}

/// Why the scheduler waits at all.
const STAYS_WITH_ITS_VOLUME: &str = "the scheduler won't start the app on another node, where \
                                     its volume would be empty";

/// The finding for an app that waits for a node holding its volume, and
/// whether it's critical: it is, unless the wait normally ends by itself.
/// A node that's starting, or a new leader, ends one within seconds, so past
/// [`VOLUME_HOME_WAIT_SECONDS`] it's critical after all. A bun upgrade, an OS
/// rollout and a fault end their own cordons. Nothing in the cluster brings
/// back a node that's out of it, unless a rollout is restarting it
/// ([`restarting`]).
fn home_problem_finding(
    inputs: &WtfInputs,
    app: &ReplicaObservation,
    problem: &HomeProblem,
    running: u32,
) -> (bool, WtfFinding) {
    let node = problem.node.as_str();
    let finding = |id: &str, suggestion: String| WtfFinding {
        id: id.to_string(),
        title: waiting_title(app, problem, running),
        details: vec![STAYS_WITH_ITS_VOLUME.to_string()],
        suggestion,
        correlated_events: Vec::new(),
        affected_resource: app_resource(&app.app, &app.namespace),
        cause: None,
        strands: Vec::new(),
    };
    let keep = format!("don't decommission {node}, which would write the app's volume off");
    // One that starts again with every new leader, so it's at least this.
    let too_long = problem.for_secs >= VOLUME_HOME_WAIT_SECONDS;
    match &problem.code {
        HomeProblemCode::Away => {
            let mut away = volume_home_away_finding(app, problem, running);
            let by = restarting(inputs, problem);
            if let Some(by) = by {
                let (who, command) = by.describe();
                away.suggestion = format!(
                    "wait: {who} is restarting {node} (`{command}`), and the app starts there \
                     with its data once {node} is back; if it takes longer than the rollout \
                     allows, this turns critical and says what else you can do; {keep}"
                );
            }
            (by.is_none(), away)
        }
        HomeProblemCode::LabelsUnheard => {
            (too_long, volume_home_unheard_finding(app, problem, running))
        }
        HomeProblemCode::LabelsDiffer => (
            true,
            home_mislabelled_finding(
                app,
                problem,
                mislabelled_homes(inputs, app)
                    .into_iter()
                    .find(|home| home.node == node),
                running,
            ),
        ),
        HomeProblemCode::Unreported => (
            too_long,
            finding(
                "volume-home-unreported",
                format!(
                    "wait: every node reports again within seconds of a restart or a new \
                     leader; if this stays, check that {node} reaches the leader on the \
                     reporting port (9445 unless `[cluster] reporting_port` says otherwise), and look for lines starting `report worker:` in the Bun log on \
                     {node}; {keep}"
                ),
            ),
        ),
        HomeProblemCode::NotReady => (
            too_long,
            finding(
                "volume-home-not-ready",
                format!(
                    "if {node} has just started, wait: it's normally ready within seconds; if \
                     not, `relish nodes` says why it isn't ready; if it is ready, it lacks \
                     something the app's spec asks of a node (`relish apps {} --spec`); once \
                     that's mended, the app starts there with its data; {keep}",
                    app.app
                ),
            ),
        ),
        HomeProblemCode::Cordoned => {
            let end = end_of_cordon(inputs, node);
            (
                !end.by_itself,
                finding(
                    "volume-home-cordoned",
                    format!(
                        "{}; the app starts there with its data once {node} isn't cordoned; {keep}",
                        end.words
                    ),
                ),
            )
        }
        HomeProblemCode::NoRoom => (
            true,
            finding(
                "volume-home-full",
                format!(
                    "make room on {node}: move another app off it (`relish move <namespace>/<app> \
                     --to <node>`), or ask for less `cpu` and `memory` in this app's spec and \
                     apply it; the app starts there with its data on the next pass; {keep}"
                ),
            ),
        ),
        // The leader's sentence is in the title, and guessing at a step could
        // cost the data.
        HomeProblemCode::Other(_) => (
            true,
            finding(
                "volume-home-problem",
                format!(
                    "this `relish` doesn't know what ends this wait; if the cluster runs a later \
                     release, upgrade `relish` and run `relish wtf` again; {keep}"
                ),
            ),
        ),
    }
}

/// What's restarting the node `problem` waits for, if that's why it's away:
/// a rollout under way that holds its cordon, with no operator beside it,
/// and only for as long as the rollout gives a node to come back. The
/// leader's count (`for_secs`) bounds it too, so a clock that runs behind
/// the leader's can't keep a lost node a warning.
fn restarting(inputs: &WtfInputs, problem: &HomeProblem) -> Option<CordonReason> {
    let cordons = inputs.cluster.cordons.value()?;
    let cordon = cordons.iter().find(|held| held.node_id == problem.node)?;
    let restart = cordon.restart?;
    let (away_secs, allowed_secs) = match restart.began_at {
        Some(began_at) => (
            inputs.collected_at.saturating_sub(began_at),
            restart.allowed_secs,
        ),
        None => (problem.for_secs, VOLUME_HOME_RESTART_SECONDS),
    };
    (end_of_cordon(inputs, &problem.node).by_itself
        && away_secs.max(problem.for_secs) < allowed_secs)
        .then_some(restart.by)
}

/// How a cordon ends.
struct EndOfCordon {
    /// Whether everything that holds it lets go by itself.
    by_itself: bool,
    /// What to do about it.
    words: String,
}

/// How the cordon on `node` ends. An operator's cordon or drain ends with
/// `relish uncordon`; a bun upgrade, an OS rollout and a fault each end their
/// own, and `relish uncordon` doesn't touch those. When `wtf` couldn't read
/// who holds it, it counts as an operator's.
fn end_of_cordon(inputs: &WtfInputs, node: &str) -> EndOfCordon {
    let uncordon = format!("`relish uncordon {node}`");
    let Some(cordon) = inputs
        .cluster
        .cordons
        .value()
        .and_then(|cordons| cordons.iter().find(|cordon| cordon.node_id == node))
    else {
        return EndOfCordon {
            by_itself: false,
            words: uncordon,
        };
    };
    // A rollout's own drain ends with the rollout.
    let rollouts_drain = cordon
        .drain
        .as_ref()
        .is_some_and(|drain| drain.os_rollout_id().is_some());
    let mut operators = false;
    let mut others: Vec<String> = Vec::new();
    for mark in &cordon.cordoned_by {
        match mark.reason {
            CordonReason::Operator => operators = true,
            CordonReason::Drain if !rollouts_drain => operators = true,
            CordonReason::Drain => {}
            CordonReason::Upgrade | CordonReason::OsRollout | CordonReason::Fault => {
                let (who, command) = mark.reason.describe();
                others.push(format!("it ends with {who} (`{command}`)"));
            }
        }
    }
    let by_itself = !operators && !others.is_empty();
    let others = others.join(", and ");
    let words = if by_itself {
        format!("`relish uncordon` doesn't end this cordon: {others}")
    } else if others.is_empty() {
        uncordon
    } else {
        format!("{uncordon} ends one cordon; for the rest, {others}")
    };
    EndOfCordon { by_itself, words }
}

/// #3454: the node holding an app's volume is in the cluster, but the leader
/// hasn't heard its labels. That normally takes seconds; longer means the
/// node's own gossip doesn't get through, which only the operator can mend.
fn volume_home_unheard_finding(
    app: &ReplicaObservation,
    home: &HomeProblem,
    running: u32,
) -> WtfFinding {
    let node = &home.node;
    let for_secs = home.for_secs;
    WtfFinding {
        id: "volume-home-unheard".to_string(),
        title: waiting_title(app, home, running),
        details: vec![
            format!(
                "{node} is in the cluster, but the leader hasn't heard from it directly, and the \
                 app requires a label"
            ),
            STAYS_WITH_ITS_VOLUME.to_string(),
        ],
        suggestion: if for_secs < VOLUME_HOME_WAIT_SECONDS {
            "wait: it normally takes a few seconds after a node comes back".to_string()
        } else {
            format!(
                "check that {node} and the leader reach each other over UDP on the gossip port \
                 (9443 unless `[cluster] gossip_port` says otherwise), then look for lines \
                 starting `mustard:` in the Bun log on {node}; don't decommission {node}, which \
                 would write the app's volume off"
            )
        },
        correlated_events: Vec::new(),
        affected_resource: app_resource(&app.app, &app.namespace),
        cause: None,
        strands: Vec::new(),
    }
}

/// The nodes that hold `app`'s volumes and lack a label it requires.
fn mislabelled_homes<'a>(
    inputs: &'a WtfInputs,
    app: &ReplicaObservation,
) -> Vec<&'a MislabelledHomeObservation> {
    inputs
        .applications
        .mislabelled_homes
        .value()
        .into_iter()
        .flatten()
        .filter(|home| home.app == app.app && home.namespace == app.namespace)
        .collect()
}

/// #3457: a volume app that runs on a node without a label the app requires.
/// The scheduler leaves it there, because anywhere else its volume would be
/// empty, so somebody has to say which is right: where the data is, or what
/// the app requires. A replica that waits for such a node is down, which
/// `check_replicas` reports from what the leader says (#3485), so only the
/// homes the app is placed on count here.
fn check_mislabelled_homes(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(apps) = inputs.applications.replicas.value() else {
        return;
    };
    for app in apps
        .iter()
        .filter(|app| app_matches(inputs.app.as_deref(), &app.app))
    {
        let mut homes = mislabelled_homes(inputs, app);
        homes.retain(|home| app.placed.contains_key(&home.node));
        if !homes.is_empty() {
            report
                .warnings
                .push(placement_mismatch_finding(app, &homes));
        }
    }
}

/// `node-2, which holds its volume but doesn't have disk=ssd`, for each of
/// `homes`.
fn describe_mislabelled(homes: &[&MislabelledHomeObservation]) -> String {
    homes
        .iter()
        .map(|home| {
            format!(
                "{}, which holds its volume but doesn't have {}",
                home.node,
                home.missing.join(" or ")
            )
        })
        .collect::<Vec<_>>()
        .join(", and ")
}

/// The details both findings share: why the app isn't started elsewhere, and
/// which nodes would match.
fn mislabelled_details(homes: &[&MislabelledHomeObservation]) -> Vec<String> {
    let matching = homes
        .first()
        .map(|home| home.matching.join(", "))
        .unwrap_or_default();
    vec![
        "labels never move an app off its volume: on another node it would start with an empty \
         one"
        .to_string(),
        if matching.is_empty() {
            "no live node has every label the app requires".to_string()
        } else {
            format!("nodes with every label the app requires: {matching}")
        },
    ]
}

/// The nodes in `homes`: `node-2 and node-3`.
fn mislabelled_nodes(homes: &[&MislabelledHomeObservation]) -> String {
    homes
        .iter()
        .map(|home| home.node.as_str())
        .collect::<Vec<_>>()
        .join(" and ")
}

/// The app runs on a node that no longer matches it.
fn placement_mismatch_finding(
    app: &ReplicaObservation,
    homes: &[&MislabelledHomeObservation],
) -> WtfFinding {
    let nodes = mislabelled_nodes(homes);
    let target = homes
        .first()
        .and_then(|home| home.matching.first())
        .map_or("NODE", String::as_str);
    let replica = if app.desired_replicas > 1 {
        " --replica N"
    } else {
        ""
    };
    WtfFinding {
        id: "placement-label-mismatch".to_string(),
        title: format!(
            "app {}/{} stays on {}",
            app.app,
            app.namespace,
            describe_mislabelled(homes)
        ),
        details: mislabelled_details(homes),
        suggestion: format!(
            "to have it on a node that matches, move it with its data: `relish move {}/{} --to \
             {target}{replica}`; to leave it where it is, change the app's `placement.required` \
             to match {nodes} and apply it, or put the label back in `[node] labels` on {nodes} \
             and restart Bun there",
            app.namespace, app.app
        ),
        correlated_events: Vec::new(),
        affected_resource: app_resource(&app.app, &app.namespace),
        cause: None,
        strands: Vec::new(),
    }
}

/// A replica has no placement and waits for a node without a label the app
/// requires. `relish move` needs a placed replica, so it has to start at home
/// first. `seen` is that node's row, with the labels it lacks, when `wtf`
/// could read them.
fn home_mislabelled_finding(
    app: &ReplicaObservation,
    problem: &HomeProblem,
    seen: Option<&MislabelledHomeObservation>,
    running: u32,
) -> WtfFinding {
    let node = &problem.node;
    let mut details = vec![STAYS_WITH_ITS_VOLUME.to_string()];
    if let Some(home) = seen {
        details.push(format!("{node} doesn't have {}", home.missing.join(" or ")));
        details.extend(mislabelled_details(&[home]));
    }
    WtfFinding {
        id: "volume-home-mislabelled".to_string(),
        title: waiting_title(app, problem, running),
        details,
        suggestion: format!(
            "change the app's `placement.required` to match {node} and apply it, or put the \
             label back in `[node] labels` on {node} and restart Bun there: the app starts \
             there with its data; to have it on another node, move it once it runs (`relish \
             move {}/{} --to NODE`), and only then require that node's labels; don't \
             decommission {node}, which would write the app's volume off",
            app.namespace, app.app
        ),
        correlated_events: Vec::new(),
        affected_resource: app_resource(&app.app, &app.namespace),
        cause: None,
        strands: Vec::new(),
    }
}

fn has_crashloop(inputs: &WtfInputs, app: &str, namespace: &str) -> bool {
    crashlooping_instances(inputs).contains_key(&(app, namespace))
}

fn has_stuck_deploy(inputs: &WtfInputs, app: &str, namespace: &str) -> bool {
    inputs
        .applications
        .deploys
        .value()
        .map(|deploys| {
            deploys.iter().any(|deploy| {
                deploy.app == app
                    && deploy.namespace == namespace
                    && deploy.active
                    && inputs.collected_at.saturating_sub(deploy.started_at) > STUCK_DEPLOY_SECONDS
            })
        })
        .unwrap_or(false)
}

fn check_deploys(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(deploys) = inputs.applications.deploys.value() else {
        return;
    };
    let mut found = false;
    for deploy in deploys
        .iter()
        .filter(|deploy| app_matches(inputs.app.as_deref(), &deploy.app))
        .filter(|deploy| {
            deploy.active
                && inputs.collected_at.saturating_sub(deploy.started_at) > STUCK_DEPLOY_SECONDS
        })
    {
        found = true;
        let elapsed = inputs.collected_at.saturating_sub(deploy.started_at);
        report.warnings.push(WtfFinding {
            id: "deploy-stuck".to_string(),
            title: format!(
                "deploy of {}/{} appears stuck",
                deploy.app, deploy.namespace
            ),
            details: vec![format!(
                "operation {} has remained in {} for {} minutes",
                deploy.operation_id,
                deploy.phase,
                elapsed / 60
            )],
            suggestion: format!(
                "deploy of {} has been running for {} minutes; consider `relish rollback {}`",
                deploy.app,
                elapsed / 60,
                deploy.app
            ),
            correlated_events: vec![CorrelatedEvent {
                timestamp: deploy.started_at,
                kind: "deploy".to_string(),
                message: format!("operation {} started", deploy.operation_id),
            }],
            affected_resource: app_resource(&deploy.app, &deploy.namespace),
            cause: None,
            strands: Vec::new(),
        });
    }
    if !found {
        report.ok.push(WtfOk {
            id: "deploys".to_string(),
            description: with_caveat(
                "no deploy has been active for more than 15 minutes",
                inputs.applications.deploys.caveat(),
            ),
        });
    }
}

/// The active Smoker faults: one cluster-wide `active-faults` warning
/// that lists them, and a `fault-on-app` warning on each app a fault acts
/// on, as its target or as the caller a delay or partition is limited to
/// (#2842). `wtf --app` keeps only the faults on that app (#2841).
fn check_faults(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(faults) = inputs.cluster.faults.value() else {
        return;
    };
    let scope = inputs.app.as_deref();
    let namespaces = scope_namespaces(inputs);
    let faults: Vec<&FaultObservation> = faults
        .iter()
        .filter(|fault| fault_in_scope(fault, scope, &namespaces))
        .collect();
    if faults.is_empty() {
        let description = match scope {
            Some(app) => format!("no active Smoker fault acts on {app} or its calls"),
            None => "no active Smoker faults".to_string(),
        };
        report.ok.push(WtfOk {
            id: "faults".to_string(),
            description,
        });
        return;
    }
    // The apps each fault acts on, and the faults on each app.
    let mut on_app: BTreeMap<String, Vec<&FaultObservation>> = BTreeMap::new();
    for fault in &faults {
        for resource in fault_apps(fault) {
            on_app.entry(resource).or_default().push(fault);
        }
    }
    report.warnings.push(WtfFinding {
        id: "active-faults".to_string(),
        title: format!("{} Smoker fault(s) are active", faults.len()),
        details: faults
            .iter()
            .map(|fault| {
                format!(
                    "fault {}: {} on {}{}{}",
                    fault.id,
                    fault.fault_type,
                    fault.target,
                    fault
                        .namespace
                        .as_ref()
                        .map(|namespace| format!(", namespace {namespace}"))
                        .unwrap_or_default(),
                    fault_provenance(fault)
                )
            })
            .collect(),
        suggestion: format!(
            "{} active fault(s) injected by Smoker; clear them with `relish fault clear`",
            faults.len()
        ),
        correlated_events: Vec::new(),
        affected_resource: "cluster".to_string(),
        cause: None,
        strands: on_app.keys().cloned().collect(),
    });
    for (resource, faults) in on_app {
        let Some((app, _)) = resource
            .strip_prefix("app.")
            .and_then(|app| app.split_once('/'))
        else {
            continue;
        };
        if !app_matches(scope, app) {
            continue;
        }
        let sentences: Vec<String> = faults
            .iter()
            .map(|fault| format!("{}{}", fault_effect(fault), fault_provenance(fault)))
            .collect();
        let title = match sentences.len() {
            1 => sentences[0].clone(),
            more => format!("{}, and {} more fault(s)", sentences[0], more - 1),
        };
        let clear = faults
            .iter()
            .map(|fault| format!("`relish fault clear {}`", fault.id))
            .collect::<Vec<_>>()
            .join(", ");
        report.warnings.push(WtfFinding {
            id: "fault-on-app".to_string(),
            title,
            details: sentences,
            suggestion: format!(
                "if it isn't your drill, ask whoever injected it; {clear} ends it early"
            ),
            correlated_events: Vec::new(),
            affected_resource: resource,
            cause: None,
            strands: Vec::new(),
        });
    }
}

/// The namespaces the scoped app runs in, as far as the replicas say;
/// empty when unscoped or unknown, which keeps every namespace.
fn scope_namespaces(inputs: &WtfInputs) -> Vec<&str> {
    let (Some(scope), Some(apps)) = (inputs.app.as_deref(), inputs.applications.replicas.value())
    else {
        return Vec::new();
    };
    apps.iter()
        .filter(|app| app.app == scope)
        .map(|app| app.namespace.as_str())
        .collect()
}

/// Whether `fault` acts on the scoped app: as its target, or as the caller
/// a delay or partition is limited to, in the app's namespace (#2841).
fn fault_in_scope(fault: &FaultObservation, scope: Option<&str>, namespaces: &[&str]) -> bool {
    let Some(scope) = scope else {
        return true;
    };
    let names_it =
        fault.target_app.as_deref() == Some(scope) || fault.source_app.as_deref() == Some(scope);
    names_it && (namespaces.is_empty() || namespaces.contains(&fault_namespace(fault)))
}

/// The namespace a workload fault's apps are in.
fn fault_namespace(fault: &FaultObservation) -> &str {
    fault.namespace.as_deref().unwrap_or("default")
}

/// The apps `fault` acts on, as resources: its target and, for a delay or
/// partition limited to one caller, that caller. None for a node fault.
pub(super) fn fault_apps(fault: &FaultObservation) -> Vec<String> {
    let namespace = fault_namespace(fault);
    fault
        .target_app
        .iter()
        .chain(fault.source_app.iter())
        .map(|app| app_resource(app, namespace))
        .collect()
}

/// What `fault` does, in a sentence that names it: "calls from web to api
/// are delayed 300 ms by fault 4".
pub(super) fn fault_effect(fault: &FaultObservation) -> String {
    let id = fault.id;
    let target = fault.target_app.as_deref().unwrap_or(&fault.target);
    let calls = match &fault.source_app {
        Some(source) => format!("calls from {source} to {target}"),
        None => format!("calls to {target}"),
    };
    // Read from the fault's type as data, never from its display text,
    // which is free to change (#2353).
    match &fault.kind {
        FaultType::Delay { delay_ns, .. } => format!(
            "{calls} are delayed {} ms by fault {id}",
            delay_ns / 1_000_000
        ),
        FaultType::Partition { .. } => format!("{calls} are blocked by fault {id}"),
        FaultType::Drop { probability } => {
            format!("{probability}% of connections to {target} are dropped by fault {id}")
        }
        FaultType::DnsNxdomain => {
            format!("{target}'s name doesn't resolve (NXDOMAIN) because of fault {id}")
        }
        FaultType::Bandwidth { bytes_per_sec } => format!(
            "traffic to {target} is limited to {}mbps by fault {id}",
            bytes_per_sec * 8 / 1_000_000
        ),
        FaultType::Kill { .. } => format!("{target}'s instances were killed by fault {id}"),
        FaultType::Pause => format!("{target} is paused by fault {id}"),
        FaultType::CpuStress { .. } => {
            format!("{target}'s CPU is stressed ({}) by fault {id}", fault.kind)
        }
        FaultType::MemoryPressure { .. } => format!(
            "{target} is under memory pressure ({}) by fault {id}",
            fault.kind
        ),
        FaultType::CouncilPartition { .. }
        | FaultType::DiskIoThrottle { .. }
        | FaultType::Resume
        | FaultType::NodeDrain
        | FaultType::NodeKill { .. }
        | FaultType::NodePressure { .. } => {
            format!("fault {id} ({}) acts on {target}", fault.kind)
        }
    }
}

/// Who injected `fault`, when and for how long (#2843), as a clause to
/// follow a sentence about it. The reason stays out: whoever injected the
/// fault wrote it, so it travels only in the fault evidence, and in
/// `relish agent context` as untrusted text.
pub(super) fn fault_provenance(fault: &FaultObservation) -> String {
    use crate::bun::summary::verdict::span;
    let mut text = format!(", injected by {}", fault.injected_by);
    if let Some(at) = fault.started_at.and_then(crate::relish::commands::rfc3339) {
        text.push_str(&format!(" at {at}"));
    }
    if let Some(duration) = fault.duration_seconds.filter(|duration| *duration > 0) {
        text.push_str(&format!(", for {}", span(duration * 1000)));
    }
    if fault.remaining_seconds > 0 {
        text.push_str(&format!(" ({} left)", span(fault.remaining_seconds * 1000)));
    }
    text
}

fn check_alerts(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(alerts) = inputs.applications.alerts.value() else {
        return;
    };
    let relevant = alerts
        .iter()
        .filter(|alert| {
            inputs
                .app
                .as_deref()
                .is_none_or(|app| alert.app.as_deref() == Some(app))
        })
        .collect::<Vec<_>>();
    if relevant.is_empty() {
        report.ok.push(WtfOk {
            id: "alerts".to_string(),
            description: "no relevant alerts are firing".to_string(),
        });
        return;
    }
    for alert in relevant {
        let resource = match (&alert.app, &alert.namespace) {
            (Some(app), Some(namespace)) => app_resource(app, namespace),
            (Some(app), None) => format!("app.{app}"),
            _ => "cluster".to_string(),
        };
        report.warnings.push(WtfFinding {
            id: "alerts-firing".to_string(),
            title: alert.message.clone(),
            details: Vec::new(),
            suggestion: "inspect the alert's current metrics and recent events".to_string(),
            correlated_events: Vec::new(),
            affected_resource: resource,
            cause: None,
            strands: Vec::new(),
        });
    }
}

fn check_disks(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(disks) = inputs.cluster.disks.value() else {
        return;
    };
    let mut found = false;
    for disk in disks
        .iter()
        .filter(|disk| disk.used_percent >= DISK_WARNING_PERCENT as f64)
    {
        found = true;
        let finding = WtfFinding {
            id: "disk-high".to_string(),
            title: format!(
                "node {} filesystem for {} is {:.1}% full",
                disk.node_id,
                disk.storage_domains.join(", "),
                disk.used_percent
            ),
            details: vec![format!(
                "{} of {} bytes used; configured domains: {}",
                disk.used_bytes,
                disk.total_bytes,
                disk.storage_domains.join(", ")
            )],
            suggestion: format!(
                "node {} disk is at {:.1}%; list images with `relish images`, delete tags you no longer need with `relish images delete <repository:tag>` (untagged images expire after [images] gc_retain_days), or lower log and metric retention in node.toml",
                disk.node_id, disk.used_percent
            ),
            correlated_events: Vec::new(),
            affected_resource: format!("node.{}", disk.node_id),
            cause: None,
            strands: Vec::new(),
        };
        if disk.used_percent >= DISK_CRITICAL_PERCENT as f64 {
            report.critical.push(finding);
        } else {
            report.warnings.push(finding);
        }
    }
    if !found {
        report.ok.push(WtfOk {
            id: "disks".to_string(),
            description: "all observed storage domains are below 85% usage".to_string(),
        });
    }
}

/// A store whose export keeps failing prunes nothing (#2062): with an export
/// destination set, Bun deletes only what it has shipped, so its size cap
/// and retention wait until an export works and the disk fills meanwhile.
fn check_export_holds(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(holds) = inputs.cluster.export_holds.value() else {
        return;
    };
    for hold in holds {
        let failing_for = inputs.collected_at.saturating_sub(hold.failing_since);
        report.warnings.push(WtfFinding {
            id: "export-failing".to_string(),
            title: format!(
                "node {} can't export its {}, so their retention is on hold",
                hold.node_id, hold.storage_domain
            ),
            details: vec![
                format!("exports have failed for {failing_for} s"),
                format!(
                    "until one works, the node prunes no {} files: neither max_storage_mb \
                     nor retention_days applies",
                    hold.storage_domain
                ),
            ],
            suggestion: format!(
                "fix the [{}] export_path destination (credentials, bucket, path); node {}'s \
                 Bun log says why each export failed",
                hold.storage_domain, hold.node_id
            ),
            correlated_events: Vec::new(),
            affected_resource: format!("node.{}", hold.node_id),
            cause: None,
            strands: Vec::new(),
        });
    }
}

/// A node whose image collection keeps failing or being refused removes no
/// unpacked image, and every deploy of a new version adds one (#2423,
/// #2524). How full the disk already is, `disk-high` says.
fn check_image_collection(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(nodes) = inputs.cluster.image_collection.value() else {
        return;
    };
    for node in nodes {
        let failing_for = inputs.collected_at.saturating_sub(node.since);
        let (what, why) = match node.problem {
            crate::grill::image::CollectionProblem::Refused => (
                "is refused",
                "it can't read the OCI spec of one of its container bundles, so it can't \
                 tell which unpacked images are in use and removes none",
            ),
            crate::grill::image::CollectionProblem::Failed => {
                ("fails", "a pass hit a filesystem error partway through")
            }
        };
        report.warnings.push(WtfFinding {
            id: "image-collection-failing".to_string(),
            title: format!(
                "node {}'s image collection {what}, so its unpacked images are never removed",
                node.node_id
            ),
            details: vec![
                format!("{why}; it has for {failing_for} s"),
                format!(
                    "unpacked images take {} bytes on the node, and each new image version adds its own",
                    node.unpacked_bytes
                ),
            ],
            suggestion: format!(
                "node {}'s Bun log says why (`image collection skipped` or `image collection \
                 failed`); fix that bundle or the filesystem, and the next pass, at the next \
                 container start from an image, removes what no container uses",
                node.node_id
            ),
            correlated_events: Vec::new(),
            affected_resource: format!("node.{}", node.node_id),
            cause: None,
            strands: Vec::new(),
        });
    }
}

/// A managed volume no app claims holds disk on its node until someone
/// removes it, and nothing else ever will (#2121). It may be data someone
/// meant to keep, so it's a warning with the command, not a removal.
fn check_orphan_volumes(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(volumes) = inputs.cluster.orphan_volumes.value() else {
        return;
    };
    for volume in volumes {
        let size = crate::units::format_bytes(volume.disk_bytes);
        let remove = format!(
            "relish volumes delete {} {} -n {} --node {}",
            volume.app, volume.path, volume.namespace, volume.node_id
        );
        // A volume a move or a failover still owes its node (#3320): the
        // app doesn't start there until the copy is live.
        if let Some(by) = &volume.owed_copy {
            report.critical.push(WtfFinding {
                id: "volume-owed-copy".to_string(),
                title: format!(
                    "volume {} of {}/{} on node {} waits for the copy {by} handed it, so {} \
                     doesn't start there",
                    volume.path, volume.namespace, volume.app, volume.node_id, volume.app
                ),
                details: vec![volume.reason.clone()],
                suggestion: format!(
                    "follow the move with `relish move status {by}`; if the copy is gone for \
                     good, stop the app (`relish stop {} -n {}`) and run `{remove}` to start it \
                     on an empty volume, or restore a snapshot",
                    volume.app, volume.namespace
                ),
                correlated_events: Vec::new(),
                affected_resource: app_resource(&volume.app, &volume.namespace),
                cause: None,
                strands: Vec::new(),
            });
            continue;
        }
        let (title, suggestion) = if volume.removing {
            (
                format!(
                    "volume {} of {}/{} on node {} is part-way through removal ({size})",
                    volume.path, volume.namespace, volume.app, volume.node_id
                ),
                format!("run `{remove}` again to finish removing it"),
            )
        } else {
            (
                format!(
                    "volume {} of {}/{} on node {} belongs to no app ({size})",
                    volume.path, volume.namespace, volume.app, volume.node_id
                ),
                format!(
                    "if nothing needs its data, remove it with `{remove}`; that can't be \
                     undone, so copy or snapshot anything you want first"
                ),
            )
        };
        report.warnings.push(WtfFinding {
            id: "volume-orphaned".to_string(),
            title,
            details: vec![
                volume.reason.clone(),
                format!(
                    "it holds {} bytes on {}, which nothing frees until it's removed",
                    volume.disk_bytes, volume.node_id
                ),
            ],
            suggestion,
            correlated_events: Vec::new(),
            affected_resource: format!("node.{}", volume.node_id),
            cause: None,
            strands: Vec::new(),
        });
    }
}

/// A tombstone whose move didn't complete stays on its node until someone
/// removes it, and it may be the replica's last good copy (#3189).
///
/// A draining node's drain already names a released move's tombstone
/// (`drain-move-released`) and a move that needs recovery
/// (`drain-move-unfinished`), in the words `relish drain status` uses, so
/// the drain's finding stands for those and this one stays quiet.
fn check_move_tombstones(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(tombstones) = inputs.cluster.move_tombstones.value() else {
        return;
    };
    let drains: Vec<(&str, &DrainStatus)> = inputs
        .cluster
        .cordons
        .value()
        .into_iter()
        .flatten()
        .filter_map(|cordon| Some((cordon.node_id.as_str(), cordon.drain.as_ref()?)))
        .collect();
    for tombstone in tombstones {
        let id = tombstone.move_id;
        let drain_names_it = drains.iter().any(|(node, drain)| {
            *node == tombstone.node_id
                && (drain.released.iter().any(|released| released.move_id == id)
                    || cold_moves_unfinished(drain).any(|cold| cold.move_id == Some(id)))
        });
        if drain_names_it {
            continue;
        }
        report.warnings.push(move_tombstone_kept_finding(tombstone));
    }
}

/// `move-tombstone-kept`: the words for one tombstone whose move was
/// released or needs recovery. The removal comes last, and only for once
/// someone has checked the replica has its data. Its health isn't the
/// test: a replica runs healthy on an empty volume (after `relish volumes
/// delete` on its node, or when its target was retired), and the tombstone
/// would then be the only copy. Nothing here can read a volume's data, so
/// the person must look.
fn move_tombstone_kept_finding(tombstone: &MoveTombstoneObservation) -> WtfFinding {
    use crate::moves::MoveMode;
    let MoveTombstoneObservation {
        node_id: node,
        namespace,
        app,
        ordinal,
        path,
        move_id: id,
        target,
        ..
    } = tombstone;
    let size = crate::units::format_bytes(tombstone.disk_bytes);
    let needs_recovery = tombstone.phase == crate::moves::MovePhase::RecoveryRequired;
    let (ended, way_on) = if needs_recovery {
        (
            "needs recovery",
            format!(
                "`relish move status {id}` shows why it stopped; {target} keeps the replica \
                 and keeps trying it, and `relish move resolve {id}` releases it to ordinary \
                 scheduling. A replica can run healthy on an empty volume, so don't go by \
                 its health"
            ),
        )
    } else {
        (
            "was released",
            format!(
                "`relish move status {id}` shows why it was released. A replica can run \
                 healthy on an empty volume, so don't go by `relish status`"
            ),
        )
    };
    let did = match tombstone.mode {
        MoveMode::Cold => format!("moved {namespace}/{app} replica {ordinal} to {target}"),
        MoveMode::Failover => {
            format!("failed {namespace}/{app} replica {ordinal} over to {target}")
        }
        MoveMode::Restore => {
            format!("restored {namespace}/{app} replica {ordinal} onto {target} from an archive")
        }
    };
    let mut details = vec![format!(
        "move {id} set it aside on {node} when it {did}, and {}, so {node} keeps it until you \
         remove it",
        if needs_recovery {
            "needs recovery"
        } else {
            "was released before it completed"
        }
    )];
    if let Some(reason) = &tombstone.reason {
        details.push(format!("why: {reason}"));
    }
    // A cold move carried the data itself. A failover started the replica
    // from its standby's last cut and a restore from an archive, so the
    // old copy may hold writes the new one never had.
    let newer_writes = match tombstone.mode {
        MoveMode::Cold => None,
        MoveMode::Failover => Some("the failover lost"),
        MoveMode::Restore => Some("newer than the archive"),
    };
    let lost_writes = match newer_writes {
        Some(writes) => {
            details.push(format!(
                "it may hold writes {writes}: copy out what you need before you remove it"
            ));
            format!(" and you've copied out any writes {writes}")
        }
        None => String::new(),
    };
    details.push(format!(
        "it holds {} bytes on {node}, which nothing frees until it's removed",
        tombstone.disk_bytes
    ));
    WtfFinding {
        id: "move-tombstone-kept".to_string(),
        title: format!(
            "volume {path} of {namespace}/{app} on node {node} may be the last good copy of \
             replica {ordinal}: move {id} {ended} ({size})"
        ),
        details,
        suggestion: format!(
            "{way_on}: keep {node}'s disk as it is until you've checked the replica has its \
             data{lost_writes}. After that, if nothing needs the old copy, remove it with \
             `relish volumes delete {app} {path} -n {namespace} --node {node}`, which can't \
             be undone"
        ),
        correlated_events: Vec::new(),
        affected_resource: format!("node.{node}"),
        cause: None,
        strands: Vec::new(),
    }
}

/// A node whose move fence keeps its placement reconciler from acting
/// (#3099 review F1). An unreadable fence stops the node acting on any
/// placement until the file reads, so that's critical. Answers naming a
/// council the fence has left are skipped for about a minute before the
/// node follows that council, so that's a warning that clears itself.
fn check_move_fence(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(nodes) = inputs.cluster.move_fence.value() else {
        return;
    };
    for node in nodes {
        let blocked_for = inputs.collected_at.saturating_sub(node.since);
        let (title, why, suggestion, critical) = match node.problem {
            crate::moves::fence::FenceProblem::Unreadable => (
                format!(
                    "node {} can't read its move fence, so it acts on no placement",
                    node.node_id
                ),
                "reading the fence as empty could start a replica the node gave up in a move, \
                 so the node starts, stops and retires nothing until it reads",
                format!(
                    "node {}'s Bun log names the error (`cannot load the move fence`). Fix or \
                     restore `move-fence.json` in its state directory; move it aside only if \
                     the node runs no replica a move took away from it",
                    node.node_id
                ),
                true,
            ),
            crate::moves::fence::FenceProblem::StaleCouncil => (
                format!(
                    "node {} skips the leader's answers: they name a council its move fence \
                     has left",
                    node.node_id
                ),
                "an answer from older council state (a new leader catching up) clears in \
                 seconds; after a minute in a row the node follows that council anyway and \
                 drops its fence",
                format!(
                    "wait a minute. If it persists, check `relish council status` for a split \
                     recovery; to follow the current council at once, stop Bun on node {} and \
                     move `move-fence.json` in its state directory aside",
                    node.node_id
                ),
                false,
            ),
        };
        let finding = WtfFinding {
            id: "move-fence-blocked".to_string(),
            title,
            details: vec![format!("{why}; it has for {blocked_for} s")],
            suggestion,
            correlated_events: Vec::new(),
            affected_resource: format!("node.{}", node.node_id),
            cause: None,
            strands: Vec::new(),
        };
        if critical {
            report.critical.push(finding);
        } else {
            report.warnings.push(finding);
        }
    }
}

/// Periods, throttled periods and throttled seconds over the rate window
/// that ends with the minute `end`, from `minutes` of one or more
/// instances.
fn throttle_window<'a>(
    minutes: impl Iterator<Item = &'a crate::bun::diagnostics::CpuThrottleMinute>,
    end: u64,
) -> (u64, u64, f64) {
    let start = end.saturating_sub(CPU_THROTTLING_RATE_SECONDS - 60);
    minutes
        .filter(|minute| (start..=end).contains(&minute.minute))
        .fold((0, 0, 0.0), |(periods, throttled, seconds), minute| {
            (
                periods + minute.periods,
                throttled + minute.throttled_periods,
                seconds + minute.throttled_seconds,
            )
        })
}

/// The percent of `periods` throttled, at most 100 (two counters sampled a
/// moment apart can disagree by a period).
fn throttled_percent(periods: u64, throttled: u64) -> u64 {
    (throttled * 100 / periods.max(1)).min(100)
}

/// An app's throttled percent over the rate window ending this minute, when
/// it was over the warning share at every minute mark of the hold (#2880),
/// like an alert's `for`. `None` when it wasn't, or when a window had too
/// few periods to judge.
fn sustained_throttling(instances: &[&CpuThrottleObservation], now_minute: u64) -> Option<u64> {
    let percent_at = |end: u64| {
        let (periods, throttled, _) =
            throttle_window(instances.iter().flat_map(|item| &item.minutes), end);
        (periods >= CPU_THROTTLING_MIN_PERIODS).then(|| throttled_percent(periods, throttled))
    };
    let held = (0..CPU_THROTTLING_HOLD_SECONDS / 60).all(|ago| {
        now_minute
            .checked_sub(ago * 60)
            .and_then(percent_at)
            .is_some_and(|percent| percent >= CPU_THROTTLING_WARNING_PERCENT)
    });
    if held { percent_at(now_minute) } else { None }
}

/// CPU throttling from each instance's stored counters, added up per app
/// minute by minute (#2847): the share of its CFS periods that ran out of
/// quota. Like kubernetes-mixin's `CPUThrottlingHigh`, it judges the last
/// five minutes and needs the share to have held for fifteen (#2880), so a
/// burst raises nothing and an episode clears within five minutes of
/// ending. It's a warning at most. While a CPU autoscaler on the app is
/// below its max, scaling is the answer, and it's an OK row that says so.
/// #2114: each app's standby copy against the window it stated. A late copy
/// (#3385) is one the leader won't fail over onto by itself, or soon won't;
/// no standby at all means its node's death loses the volume.
fn check_standbys(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(apps) = inputs.applications.replicas.value() else {
        return;
    };
    let (mut current, mut seeding) = (0, 0);
    for app in apps
        .iter()
        .filter(|app| app_matches(inputs.app.as_deref(), &app.app))
    {
        let Some(standby) = &app.standby else {
            continue;
        };
        let warn = |id: &str, title: String, details: Vec<String>, suggestion: String| WtfFinding {
            id: id.to_string(),
            title,
            details,
            suggestion,
            correlated_events: Vec::new(),
            affected_resource: app_resource(&app.app, &app.namespace),
            cause: None,
            strands: Vec::new(),
        };
        let window = crate::standby::evidence::short_duration(standby.max_loss_secs);
        // Review of #3292: a failover that couldn't make the copy live,
        // and an app that's down and won't fail over by itself.
        if let Some(stuck) = &standby.failover_stuck {
            report.warnings.push(warn(
                "failover-needs-recovery",
                format!(
                    "app {}/{}'s failover {} to {} needs recovery",
                    app.app, app.namespace, stuck.move_id, stuck.target
                ),
                stuck.reason.iter().cloned().collect(),
                format!(
                    "`relish move status {}` says why the copy didn't start on {}; once the \
                     cause is fixed it keeps trying, and `relish move resolve {}` gives the \
                     replica back to ordinary scheduling. Until then no other failover of the \
                     app starts",
                    stuck.move_id, stuck.target, stuck.move_id
                ),
            ));
        }
        if let Some(why) = &standby.withheld
            && app.desired_replicas > 0
            && app.running.values().sum::<u32>() == 0
        {
            report.warnings.push(warn(
                "failover-withheld",
                format!(
                    "app {}/{} isn't running, and the leader won't fail it over by itself",
                    app.app, app.namespace
                ),
                std::iter::once(why)
                    .chain(standby.no_failover.iter().filter(|refused| *refused != why))
                    .cloned()
                    .collect(),
                app.force_stopped_on
                    .first()
                    .and_then(|node| uncordon_first(app, node))
                    .map(|uncordon| format!("{uncordon}; if its node doesn't come back, "))
                    .unwrap_or_default()
                    + &match &standby.no_failover {
                        Some(_) => "a failover by hand is refused too until that's put right; if \
                                    the app's node comes back, the app starts there with its data"
                            .to_string(),
                        None => format!(
                            "once you know its node is powered off (not paused or cut off), \
                             `relish volumes failover {} -n {} --yes` starts it on its standby's \
                             copy",
                            app.app, app.namespace
                        ),
                    },
            ));
        }
        if let Some(moved) = &standby.new_volume {
            let mut details = vec![standby.describe()];
            // The copy is all that's left of the old volume: say so when
            // the node holding it is down too.
            let holder = standby.node.as_deref().unwrap_or("the standby node");
            if let Some(down) = inputs.cluster.nodes.value().and_then(|nodes| {
                nodes.iter().find(|node| {
                    node.node_id == holder && !node.membership_state.eq_ignore_ascii_case("alive")
                })
            }) {
                details.push(format!(
                    "{holder}, which holds that copy, is {}: until it's back, nothing holds \
                     the old volume's data",
                    down.membership_state
                ));
            }
            let (title, suggestion) = match &moved.in_place_volume {
                Some(volume) => (
                    format!(
                        "app {}/{} has a new volume in place at {}: {volume} was made again, \
                         and its standby keeps the last copy of the old one",
                        app.app, app.namespace, moved.now_on
                    ),
                    format!(
                        "{} lost its volume (a replaced disk, a wiped volumes directory, a \
                         reinstall); the copy on {holder} is kept, and nothing copies the new \
                         volume; {}",
                        moved.now_on,
                        advice::start_over(holder)
                    ),
                ),
                None if moved.back_home() => (
                    format!(
                        "app {}/{} runs on {} again, where its standby's copy was taken, and \
                         nothing has copied its volume since",
                        app.app, app.namespace, moved.now_on
                    ),
                    format!(
                        "the app was started afresh on another node before it came back, so its \
                         standby keeps the copy on {holder} until you decide. {}. To give it \
                         one, {}",
                        advice::NO_STANDBY_MEANWHILE,
                        advice::start_over(holder)
                    ),
                ),
                None => (
                    format!(
                        "app {}/{} runs on {} with a new volume; its standby keeps the last \
                         copy of the one it had on {}",
                        app.app, app.namespace, moved.now_on, moved.old_home
                    ),
                    format!(
                        "the app was started afresh after {} was written off. {}. To give it \
                         one, {}",
                        moved.old_home,
                        advice::NO_STANDBY_MEANWHILE,
                        advice::start_over(holder)
                    ),
                ),
            };
            report
                .warnings
                .push(warn("standby-new-volume", title, details, suggestion));
            continue;
        }
        match standby.state {
            crate::standby::StandbyState::Stale => {
                let old = standby
                    .copy_age_secs
                    .map_or_else(|| "?".to_string(), crate::standby::evidence::short_duration);
                // A node that's already gone wrote nothing since its last
                // word: the age and the sum stop there, as the leader's do.
                let (age, when, silence) = match standby.home_silent_secs {
                    None => (format!("is {old} old"), "if its node died now", ""),
                    Some(_) => (
                        format!("was {old} old when its node was last heard from"),
                        "on a failover",
                        " before the app's node did",
                    ),
                };
                let shown = |ms: u64| crate::standby::evidence::short_duration(ms / 1000);
                let usable = shown(crate::standby::spec::oldest_usable_copy_ms(
                    standby.max_loss_secs.saturating_mul(1000),
                ));
                let lost = standby
                    .whole_copy
                    .as_ref()
                    .map_or_else(|| "?".to_string(), |copy| shown(copy.may_lose_secs * 1000));
                let verdict = if standby.too_old() {
                    format!("too old to fail over by itself (over {usable})")
                } else {
                    format!("and late: past {usable} it won't fail over by itself")
                };
                report.warnings.push(warn(
                    "standby-stale",
                    format!(
                        "app {}/{}'s standby copy {age}, {verdict}, with a max_loss of {window}",
                        app.app, app.namespace
                    ),
                    vec![format!(
                        "{when}, the app would lose up to {lost} of writes (the copy's age, and \
                         the minute a cut-off node may write on under its lease); {}",
                        standby.describe()
                    )],
                    format!(
                        "check that {} is up and reachable from the app's node; `relish \
                         timeline {}` and its node's log (`relish logs` on it, lines starting \
                         `standby:`) say why the copies stopped{silence}",
                        standby.node.as_deref().unwrap_or("the standby node"),
                        app.app
                    ),
                ));
            }
            crate::standby::StandbyState::Lost => {
                report.warnings.push(warn(
                    "standby-lost",
                    format!(
                        "app {}/{} has [standby], but no node holds a copy",
                        app.app, app.namespace
                    ),
                    vec![
                        standby
                            .reason
                            .clone()
                            .unwrap_or_else(|| "no node can hold it".to_string()),
                    ],
                    "give the cluster another ready node with the app's required labels and \
                     its `[storage] volumes` on Btrfs, or uncordon one"
                        .to_string(),
                ));
            }
            crate::standby::StandbyState::Seeding if standby.seeding_slow() => {
                let took = standby
                    .seeding_for_secs
                    .map_or_else(|| "?".to_string(), crate::standby::evidence::short_duration);
                report.warnings.push(warn(
                    "standby-seeding-slow",
                    format!(
                        "app {}/{}'s standby has been seeding its first copy for {took}",
                        app.app, app.namespace
                    ),
                    vec![format!(
                        "a first copy may take its max_loss of {window} and an hour more; until \
                         it lands, the app's node's death loses the volume; {}",
                        standby.describe()
                    )],
                    format!(
                        "check that {} is up and reachable from the app's node, and its node's \
                         log (`relish logs` on it, lines starting `standby:`); a large volume on \
                         a slow link may just need longer",
                        standby.node.as_deref().unwrap_or("the standby node")
                    ),
                ));
            }
            crate::standby::StandbyState::Unknown => {
                report
                    .unknown
                    .push(cant_read("standby", app, "where its standby copy stands"))
            }
            crate::standby::StandbyState::Seeding => seeding += 1,
            crate::standby::StandbyState::Current => current += 1,
        }
    }
    let mut held = Vec::new();
    if current > 0 {
        held.push(format!(
            "{current} standby {} within {} window",
            if current == 1 {
                "copy is"
            } else {
                "copies are"
            },
            if current == 1 { "its" } else { "their" }
        ));
    }
    if seeding > 0 {
        held.push(format!(
            "{seeding} {} seeding {} first copy",
            if seeding == 1 {
                "standby is"
            } else {
                "standbys are"
            },
            if seeding == 1 { "its" } else { "their" }
        ));
    }
    if !held.is_empty() {
        report.ok.push(WtfOk {
            id: "standby".to_string(),
            description: held.join("; "),
        });
    }
}

/// #2114, the whitepaper's promise since 0.1.0: an app with one replica and
/// a managed volume, no standby, on a node whose snapshot schedule uploads
/// no archives, loses its data with its node. Only judged where the node's
/// own answer says so: a node that didn't answer is no evidence.
fn check_volume_protection(inputs: &WtfInputs, report: &mut WtfReport) {
    let (Some(apps), Some(archiving)) = (
        inputs.applications.replicas.value(),
        inputs.cluster.archiving_nodes.value(),
    ) else {
        return;
    };
    // The nodes whose diagnostics answered: each reports its disks.
    let answered: std::collections::BTreeSet<&str> = inputs
        .cluster
        .disks
        .value()
        .map(|disks| disks.iter().map(|disk| disk.node_id.as_str()).collect())
        .unwrap_or_default();
    for app in apps
        .iter()
        .filter(|app| app.unprotected_volume && app_matches(inputs.app.as_deref(), &app.app))
    {
        let Some(home) = app.placed.keys().next() else {
            continue;
        };
        if !answered.contains(home.as_str()) || archiving.iter().any(|node| node == home) {
            continue;
        }
        report.warnings.push(WtfFinding {
            id: "volume-unprotected".to_string(),
            title: format!(
                "app {}/{} keeps its only copy of its volume on {home}",
                app.app, app.namespace
            ),
            details: vec![format!(
                "it runs one replica, has no [standby], and {home}'s snapshot schedule uploads no \
                 archives: if {home} dies, the volume goes with it"
            )],
            suggestion: format!(
                "give it a standby (`[app.{}.standby] max_loss = \"5m\"`, on nodes with Btrfs \
                 volumes), or upload archives from {home} (`[storage.snapshots] interval_secs` \
                 and `upload_url`)",
                app.app
            ),
            correlated_events: Vec::new(),
            affected_resource: app_resource(&app.app, &app.namespace),
            cause: None,
            strands: Vec::new(),
        });
    }
}

fn check_cpu_throttling(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(observations) = inputs.applications.cpu_throttling.value() else {
        return;
    };
    let mut apps: BTreeMap<(&str, &str), Vec<&CpuThrottleObservation>> = BTreeMap::new();
    for observation in observations
        .iter()
        .filter(|item| app_matches(inputs.app.as_deref(), &item.app))
    {
        apps.entry((observation.app.as_str(), observation.namespace.as_str()))
            .or_default()
            .push(observation);
    }
    let now_minute = inputs.collected_at - inputs.collected_at % 60;
    let rate = crate::bun::summary::verdict::span(CPU_THROTTLING_RATE_SECONDS * 1000);
    let hold = crate::bun::summary::verdict::span(CPU_THROTTLING_HOLD_SECONDS * 1000);
    let mut found = false;
    let mut scaling = Vec::new();
    for ((app, namespace), instances) in apps {
        let Some(percent) = sustained_throttling(&instances, now_minute) else {
            continue;
        };
        let autoscale = inputs.applications.replicas.value().and_then(|replicas| {
            replicas
                .iter()
                .find(|item| item.app == app && item.namespace == namespace)
                .and_then(|item| item.cpu_autoscale)
        });
        if let Some(autoscale) = autoscale.filter(|autoscale| autoscale.replicas < autoscale.max) {
            scaling.push(format!(
                "{app} throttled {percent}% of periods while its CPU autoscaler has room ({} of \
                 {} replicas)",
                autoscale.replicas, autoscale.max
            ));
            continue;
        }
        found = true;
        let limit = instances
            .iter()
            .filter_map(|item| item.cpu_limit_millicores)
            .max()
            .map(|limit| format!("; CPU limit {limit}m"))
            .unwrap_or_default();
        let mut worst: Vec<_> = instances
            .iter()
            .map(|item| (item, throttle_window(item.minutes.iter(), now_minute)))
            .collect();
        worst.sort_by_key(|(_, (periods, throttled, _))| {
            std::cmp::Reverse(throttled * 1000 / periods.max(&1))
        });
        let mut details: Vec<String> = worst
            .iter()
            .map(|(item, (periods, throttled, seconds))| {
                format!(
                    "instance {} on {}: {}% of {periods} periods, {seconds:.1} s throttled",
                    item.instance,
                    item.node,
                    throttled_percent(*periods, *throttled),
                )
            })
            .collect();
        if let Some(autoscale) = autoscale {
            details.push(format!(
                "its CPU autoscaler is at its max of {} replicas",
                autoscale.max
            ));
        }
        report.warnings.push(WtfFinding {
            id: "cpu-throttling".to_string(),
            title: format!(
                "{app} throttled {percent}% of periods in the last {rate}, \
                 {CPU_THROTTLING_WARNING_PERCENT}% or more for {hold}{limit}"
            ),
            details,
            suggestion: format!(
                "{app} wants more CPU than its limit: raise its CPU limit if every instance \
                 throttles, or add replicas to spread the load; `relish metrics {app} --name \
                 process_cpu_throttled_percent` shows when"
            ),
            correlated_events: Vec::new(),
            affected_resource: app_resource(app, namespace),
            cause: None,
            strands: Vec::new(),
        });
    }
    if !found {
        let mut description = format!(
            "no application was throttled in {CPU_THROTTLING_WARNING_PERCENT}% or more of its \
             CPU periods for {hold}"
        );
        if !scaling.is_empty() {
            description.push_str(" without a CPU autoscaler that can add replicas");
        }
        for note in scaling {
            description.push_str("; ");
            description.push_str(&note);
        }
        report.ok.push(WtfOk {
            id: "cpu-throttling".to_string(),
            description,
        });
    }
}

/// Where an app's latency took off (#2849): its busiest rate band against
/// the quieter half of its minutes.
#[derive(Debug, Clone, PartialEq)]
struct LatencyKnee {
    /// The busiest band's rates, requests per second.
    top_low: f64,
    top_high: f64,
    /// Whole minutes in the busiest band.
    top_minutes: usize,
    /// p99 of every request in the busiest band.
    top_p99: f64,
    /// Mean rate of the quieter half of the minutes.
    base_rate: f64,
    /// p99 of every request in the quieter half.
    base_p99: f64,
}

/// p99 below which the busiest band isn't judged, in the histogram's own
/// unit by its name; `None` for a histogram in neither seconds nor
/// milliseconds, which isn't judged at all.
fn latency_floor(metric: &str) -> Option<f64> {
    let floor = LATENCY_KNEE_FLOOR_MILLISECONDS as f64;
    if metric.ends_with("_seconds") {
        Some(floor / 1000.0)
    } else if metric.ends_with("_milliseconds") || metric.ends_with("_ms") {
        Some(floor)
    } else {
        None
    }
}

/// A knee in `minutes` of one app's latency histogram, or `None`.
///
/// The minutes that saw requests are grouped into [`load::LOAD_BANDS`]
/// rate bands of equal width, and the busiest band, which must hold
/// [`LATENCY_KNEE_MIN_MINUTES`], is compared with the quieter half of the
/// minutes (those below the median rate, outside the busiest band). It's
/// a knee when the busiest band's rate is at least
/// [`LATENCY_KNEE_MIN_LOAD_PERCENT`] of the quieter half's, its p99 is at
/// least `floor` and [`LATENCY_KNEE_RATIO`] times the quieter half's, and
/// p99 rose at least [`LATENCY_KNEE_LOAD_MULTIPLE`] times as much as the
/// rate did: a steady load has one band and no knee, and latency that
/// grows in step with load is a capacity trend, not a knee.
fn latency_knee(minutes: &[LoadMinute], floor: f64) -> Option<LatencyKnee> {
    let bands = load::band_members(minutes, load::LOAD_BANDS);
    if bands.len() < 2 {
        return None;
    }
    let top = bands.last()?;
    if top.len() < LATENCY_KNEE_MIN_MINUTES {
        return None;
    }
    let top_low = top
        .iter()
        .map(|minute| minute.requests_per_second())
        .reduce(f64::min)?;
    let top_high = top
        .iter()
        .map(|minute| minute.requests_per_second())
        .reduce(f64::max)?;
    let mut busy: Vec<&LoadMinute> = bands.iter().flatten().copied().collect();
    busy.sort_by(|left, right| {
        left.requests_per_second()
            .total_cmp(&right.requests_per_second())
    });
    let base: Vec<&LoadMinute> = busy[..busy.len() / 2]
        .iter()
        .copied()
        .filter(|minute| minute.requests_per_second() < top_low)
        .collect();
    let top_buckets = load::merged(top);
    let base_buckets = load::merged(&base);
    let enough = |buckets: &[crate::mayo::series::Bucket]| {
        load::observations(buckets) >= LATENCY_KNEE_MIN_REQUESTS as f64
    };
    if base.len() < LATENCY_KNEE_MIN_MINUTES || !enough(&top_buckets) || !enough(&base_buckets) {
        return None;
    }
    let top_rate = load::mean_rate(top);
    let base_rate = load::mean_rate(&base);
    if top_rate * 100.0 < base_rate * LATENCY_KNEE_MIN_LOAD_PERCENT as f64 {
        return None;
    }
    let top_p99 = crate::mayo::series::histogram_quantile(0.99, &top_buckets)?;
    let base_p99 = crate::mayo::series::histogram_quantile(0.99, &base_buckets)?;
    if top_p99 < floor {
        return None;
    }
    // A base p99 of zero (every request in a bucket bounded at zero) makes
    // any slower top a knee.
    let latency_rise = if base_p99 > 0.0 {
        top_p99 / base_p99
    } else {
        f64::INFINITY
    };
    let load_rise = top_rate / base_rate;
    if latency_rise < LATENCY_KNEE_RATIO as f64
        || latency_rise < LATENCY_KNEE_LOAD_MULTIPLE as f64 * load_rise
    {
        return None;
    }
    Some(LatencyKnee {
        top_low,
        top_high,
        top_minutes: top.len(),
        top_p99,
        base_rate,
        base_p99,
    })
}

/// The `latency` check (#2849): latency that rises with load. Each app's
/// stored latency histogram over the last twenty minutes, its instances
/// added up minute by minute, is judged by [`latency_knee`]. A warning at
/// most: a slow peak hurts, but an app that answers slowly still answers,
/// and when it stops, its health checks and alerts are findings of their
/// own.
///
/// `relish wtf` collects the histograms with the rest of each node's
/// diagnostics ([`super::collect_with_latency`]) and adds this check to
/// the report [`diagnose`] made, as it adds [`check_environment`]. They
/// travel beside [`WtfInputs`] rather than in it so the evidence shape
/// that agent tools build stays as it is.
pub fn check_latency(
    report: &mut WtfReport,
    inputs: &WtfInputs,
    latency: &Evidence<Vec<LatencyObservation>>,
) {
    let resource = inputs
        .app
        .as_deref()
        .map_or_else(|| "cluster".to_string(), |name| format!("app.{name}"));
    record_unknown("latency", latency, &resource, report);
    check_latency_knee(inputs, latency, report);
    finish(report);
}

/// One app's latency over the last [`LATENCY_KNEE_WINDOW_SECONDS`]: its
/// instances' latency histograms added up minute by minute, whole minutes
/// only (#2849).
#[derive(Debug)]
pub struct AppLatency<'a> {
    /// Application name.
    pub app: &'a str,
    /// Application namespace.
    pub namespace: &'a str,
    /// The histogram read, by its base name.
    pub metric: &'a str,
    /// The window's whole minutes, oldest first.
    pub minutes: Vec<LoadMinute>,
}

/// Each app's latency from `observations`, the apps `inputs` asks about
/// only, sorted by namespace and app. `relish wtf` judges these for a
/// knee and `relish agent context` shows their newest minute.
pub fn app_latencies<'a>(
    inputs: &WtfInputs,
    observations: &'a [LatencyObservation],
) -> Vec<AppLatency<'a>> {
    let mut apps: BTreeMap<(&str, &str), Vec<&LatencyObservation>> = BTreeMap::new();
    for observation in observations
        .iter()
        .filter(|item| app_matches(inputs.app.as_deref(), &item.app))
    {
        apps.entry((observation.namespace.as_str(), observation.app.as_str()))
            .or_default()
            .push(observation);
    }
    let start = inputs
        .collected_at
        .saturating_sub(LATENCY_KNEE_WINDOW_SECONDS);
    apps.into_iter()
        .map(|((namespace, app), instances)| {
            // Every instance of an app exports the same histogram; one
            // that doesn't (mid-deploy) is left out rather than mixed in.
            let metric = instances[0].metric.as_str();
            let minutes = load::whole_minutes(
                load::merge_minutes(
                    instances
                        .iter()
                        .filter(|item| item.metric == metric)
                        .flat_map(|item| {
                            crate::bun::diagnostics::load_minutes(&item.bounds, &item.minutes)
                        }),
                ),
                start,
                inputs.collected_at,
            );
            AppLatency {
                app,
                namespace,
                metric,
                minutes,
            }
        })
        .collect()
}

fn check_latency_knee(
    inputs: &WtfInputs,
    latency: &Evidence<Vec<LatencyObservation>>,
    report: &mut WtfReport,
) {
    let Some(observations) = latency.value() else {
        return;
    };
    let window = crate::bun::summary::verdict::span(LATENCY_KNEE_WINDOW_SECONDS * 1000);
    let mut judged = 0;
    let mut found = false;
    for AppLatency {
        app,
        namespace,
        metric,
        minutes,
    } in app_latencies(inputs, observations)
    {
        let Some(floor) = latency_floor(metric) else {
            continue;
        };
        judged += 1;
        let Some(knee) = latency_knee(&minutes, floor) else {
            continue;
        };
        found = true;
        let format_latency =
            |value: f64| crate::relish::metrics_cmd::format_observation(metric, value);
        let format_rate = crate::relish::metrics_cmd::format_rate;
        let rise = knee.top_p99 / knee.base_p99;
        let rise = if rise.is_finite() {
            format!("{rise:.0}x")
        } else {
            "far above".to_string()
        };
        let mut details = vec![format!(
            "{metric} over the last {window}: {} whole minutes at {}-{} req/s had p99 {}; the \
             quieter half of the minutes, {} req/s on average, had p99 {}",
            knee.top_minutes,
            format_rate(knee.top_low),
            format_rate(knee.top_high),
            format_latency(knee.top_p99),
            format_rate(knee.base_rate),
            format_latency(knee.base_p99),
        )];
        details.extend(
            load::load_bands(&minutes, load::LOAD_BANDS, &[0.99])
                .iter()
                .filter(|band| band.minutes > 0)
                .map(|band| {
                    format!(
                        "{}-{} req/s: {} minutes, p99 {}",
                        format_rate(band.low),
                        format_rate(band.high),
                        band.minutes,
                        band.quantiles[0]
                            .value
                            .map_or_else(|| "-".to_string(), format_latency)
                    )
                }),
        );
        report.warnings.push(WtfFinding {
            id: "latency-knee".to_string(),
            title: format!(
                "{app} p99 rose to {} at {} req/s and up, {rise} its {} at {} req/s",
                format_latency(knee.top_p99),
                format_rate(knee.top_low),
                format_latency(knee.base_p99),
                format_rate(knee.base_rate),
            ),
            details,
            suggestion: format!(
                "{app} slows down past about {} req/s: look for what saturates there (CPU \
                 throttling, a connection or thread pool, a downstream it calls), or add \
                 replicas so each instance stays below it; `relish metrics {app} --by-load` \
                 shows the bands",
                format_rate(knee.top_low)
            ),
            correlated_events: Vec::new(),
            affected_resource: app_resource(app, namespace),
            cause: None,
            strands: Vec::new(),
        });
    }
    // With no latency histogram there's nothing to vouch for, so no row.
    if !found && judged > 0 {
        report.ok.push(WtfOk {
            id: "latency".to_string(),
            description: format!(
                "no application's p99 took off at its busiest request rates in the last \
                 {window} ({judged} with a latency histogram)"
            ),
        });
    }
}

fn check_certificates(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(certificates) = inputs.cluster.certificates.value() else {
        return;
    };
    let warning_at = inputs
        .collected_at
        .saturating_add(CERTIFICATE_WARNING_SECONDS);
    let mut found = false;
    let mut rotation_complete = true;
    for certificate in certificates {
        if !certificate.automatic_rotation {
            rotation_complete = false;
        }
        // Encoded expiry takes precedence over a potentially stale rotation label.
        if certificate.not_after <= inputs.collected_at {
            found = true;
            report.critical.push(WtfFinding {
                id: "cert-expired".to_string(),
                title: format!("certificate for {} has expired", certificate.identity),
                details: vec![format!(
                    "{} certificate from {} (serial {}) expired at {}; rotation state: {}",
                    certificate.certificate_kind,
                    certificate.issuer,
                    certificate.serial,
                    certificate.not_after,
                    certificate.rotation_state
                )],
                suggestion: format!(
                    "renew the certificate for {} and verify its consumer serves the replacement",
                    certificate.identity
                ),
                correlated_events: Vec::new(),
                affected_resource: format!("identity.{}", certificate.identity),
                cause: None,
                strands: Vec::new(),
            });
            continue;
        }
        // Short-lived leaves are normal only with positive rotation evidence.
        if certificate.not_after > warning_at
            || (certificate.automatic_rotation && certificate.rotation_state == "valid")
        {
            continue;
        }
        found = true;
        let remaining = certificate.not_after.saturating_sub(inputs.collected_at);
        report.warnings.push(WtfFinding {
            id: "cert-expiring".to_string(),
            title: format!("certificate for {} expires soon", certificate.identity),
            details: vec![format!(
                "{} certificate from {} (serial {}) expires in {} days; rotation state: {}",
                certificate.certificate_kind,
                certificate.issuer,
                certificate.serial,
                remaining / (24 * 60 * 60),
                certificate.rotation_state
            )],
            suggestion: format!(
                "renew the certificate for {} and check its CA and consumer rotation state",
                certificate.identity
            ),
            correlated_events: Vec::new(),
            affected_resource: format!("identity.{}", certificate.identity),
            cause: None,
            strands: Vec::new(),
        });
    }
    if !rotation_complete
        && !report
            .unknown
            .iter()
            .any(|unknown| unknown.source == "certificates")
    {
        report.unknown.push(WtfUnknown {
            source: "certificate_rotation".to_string(),
            reason: "at least one certificate consumer cannot hot-rotate its leaf".to_string(),
            affected_resource: "cluster".to_string(),
        });
    }
    if !found && rotation_complete {
        report.ok.push(WtfOk {
            id: "certificates".to_string(),
            description:
                "all observed certificates are currently valid with healthy automatic rotation"
                    .to_string(),
        });
    }
}

/// Tokens about to stop working, and Admin tokens old enough to rotate.
///
/// Admin tokens are exempt from the default lifetime (F05 decision 6), so
/// age is the only nudge they get. The tokens `relish mcp` makes are left
/// out: they live a day and it renews them itself. So is an agent token's
/// near expiry: it lives an hour or a day by design.
fn check_tokens(inputs: &WtfInputs, report: &mut WtfReport) {
    use crate::sesame::types::TokenKind;
    let Some(tokens) = inputs.cluster.tokens.value() else {
        return;
    };
    let now = inputs.collected_at;
    let horizon = now.saturating_add(crate::sesame::token::TOKEN_EXPIRY_WARNING.as_secs());
    let admin_age = crate::sesame::token::ADMIN_TOKEN_AGE_WARNING.as_secs();
    let mut found = false;
    let tokens = tokens
        .iter()
        .filter(|token| !crate::relish::mcp::credentials::made_by_relish_mcp(&token.name));
    for token in tokens {
        let resource = format!("token.{}", token.name);
        let finding = match token.expires_at {
            Some(at) if at <= now => Some(WtfFinding {
                id: "token-expired".to_string(),
                title: format!("API token {} has expired", token.name),
                details: vec![format!(
                    "{} token expired at {at}; the expiry sweep removes it a day later",
                    token.role
                )],
                suggestion: format!(
                    "create a replacement, or `relish token rotate {}` to give it a new secret",
                    token.name
                ),
                correlated_events: Vec::new(),
                affected_resource: resource,
                cause: None,
                strands: Vec::new(),
            }),
            // Agent tokens are short-lived on purpose (#2557).
            Some(at) if at <= horizon && token.kind != TokenKind::Agent => Some(WtfFinding {
                id: "token-expiring".to_string(),
                title: format!("API token {} expires soon", token.name),
                details: vec![format!(
                    "{} token expires in {} days",
                    token.role,
                    (at - now) / (24 * 60 * 60)
                )],
                suggestion: format!(
                    "`relish token rotate {}` and move its clients to the new secret",
                    token.name
                ),
                correlated_events: Vec::new(),
                affected_resource: resource,
                cause: None,
                strands: Vec::new(),
            }),
            None if token.role == "admin" && now.saturating_sub(token.created_at) > admin_age => {
                Some(WtfFinding {
                    id: "admin-token-old".to_string(),
                    title: format!("admin token {} is old and never expires", token.name),
                    details: vec![format!(
                        "its secret was issued {} days ago",
                        now.saturating_sub(token.created_at) / (24 * 60 * 60)
                    )],
                    suggestion: format!(
                        "`relish token rotate {}` and move its clients to the new secret",
                        token.name
                    ),
                    correlated_events: Vec::new(),
                    affected_resource: resource,
                    cause: None,
                    strands: Vec::new(),
                })
            }
            _ => None,
        };
        if let Some(finding) = finding {
            found = true;
            report.warnings.push(finding);
        }
    }
    if !found {
        report.ok.push(WtfOk {
            id: "tokens".to_string(),
            description: "no API token expires within 14 days, and no admin token is past 90 days"
                .to_string(),
        });
    }
}

fn check_registry(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(registries) = inputs.cluster.registry.value() else {
        return;
    };
    // Every node computes Lost from the same catalogue, so report the union
    // once rather than once per node.
    let lost: std::collections::BTreeSet<&str> = registries
        .iter()
        .flat_map(|registry| registry.lost_images.iter().map(String::as_str))
        .collect();
    let lost_count = registries
        .iter()
        .map(|registry| registry.lost_image_count)
        .max()
        .unwrap_or(0)
        .max(lost.len());
    let mut found = lost_count > 0;
    if found {
        let mut details: Vec<String> = lost.iter().map(|image| image.to_string()).collect();
        if lost_count > lost.len() {
            details.push(format!("… and {} more", lost_count - lost.len()));
        }
        report.critical.push(WtfFinding {
            id: "registry-lost-images".to_string(),
            title: format!("{lost_count} image(s) are lost: no live node holds all their layers"),
            details,
            suggestion: "re-push each lost image (it cannot be pulled or deployed until then), \
                         and bring back the node that held it if you still can"
                .to_string(),
            correlated_events: Vec::new(),
            affected_resource: "registry".to_string(),
            cause: None,
            strands: Vec::new(),
        });
    }
    // A plaintext cluster is plaintext on every node, so name the fix once
    // and list the nodes it holds back (#792).
    let plaintext: Vec<String> = registries
        .iter()
        .filter(|registry| registry.needs_mtls)
        .map(|registry| registry.node_id.clone())
        .collect();
    if !plaintext.is_empty() {
        found = true;
        report.warnings.push(WtfFinding {
            id: "registry-needs-mtls".to_string(),
            title: "the registry needs mTLS: on this plaintext cluster it can't replicate \
                    or reach its leader, so pushes and image reads fail"
                .to_string(),
            details: plaintext,
            suggestion: "start the cluster with TLS (`relish init`, then `relish join` on each \
                         node); a plaintext cluster from `relish init --development-plaintext` has no \
                         cluster registry"
                .to_string(),
            correlated_events: Vec::new(),
            affected_resource: "registry".to_string(),
            cause: None,
            strands: Vec::new(),
        });
    }
    // One node can't hold a second copy of anything, so on a one-node
    // cluster missing redundancy is how it's built, not a fault (#2147).
    // Every node the cluster knows counts, dead ones included: a three-node
    // cluster down to one is degraded.
    let node_count = inputs
        .cluster
        .nodes
        .value()
        .map_or(registries.len(), Vec::len);
    let lone = node_count == 1;
    for registry in registries.iter().filter(|registry| {
        !registry.ready
            || (registry.clustered && !registry.peer_reachable)
            || (!lone
                && ((registry.clustered && !registry.redundancy_possible)
                    || registry.under_replicated_layers > 0))
    }) {
        found = true;
        report.warnings.push(WtfFinding {
            id: "registry-redundancy".to_string(),
            title: format!("Pickle is degraded on node {}", registry.node_id),
            details: vec![format!(
                "ready={}, peer_reachable={}, redundancy_possible={}, under_replicated_layers={}",
                registry.ready,
                registry.peer_reachable,
                registry.redundancy_possible,
                registry.under_replicated_layers
            )],
            suggestion: "restore registry peer reachability and allow Pickle to heal under-replicated layers".to_string(),
            correlated_events: Vec::new(),
            affected_resource: format!("node.{}", registry.node_id),
            cause: None,
            strands: Vec::new(),
        });
    }
    if found {
        return;
    }
    let one_copy = lone
        && registries.iter().any(|registry| {
            (registry.clustered && !registry.redundancy_possible)
                || registry.under_replicated_layers > 0
        });
    let description = if one_copy {
        "one node: Pickle keeps one copy of each layer; add a node for redundancy"
    } else {
        "Pickle is reachable and its known layers meet the redundancy target"
    };
    report.ok.push(WtfOk {
        id: "registry".to_string(),
        description: description.to_string(),
    });
}

/// A node whose API listener doesn't cover its advertise address (#3032).
/// Peers and the node's own image pulls call its API at the advertise
/// address, so all of them fail until it listens there.
fn check_api_listen(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(registries) = inputs.cluster.registry.value() else {
        return;
    };
    for registry in registries {
        let Some(mismatch) = registry.api_listen_mismatch else {
            continue;
        };
        report.warnings.push(WtfFinding {
            id: "api-listen-misses-advertise".to_string(),
            title: format!(
                "node {}'s API listens on {}, not at its advertise address {}",
                registry.node_id, mismatch.listen, mismatch.advertised
            ),
            details: vec![
                "other nodes, and this node's own image pulls, call the API at the \
                 advertise address, so they fail"
                    .to_string(),
            ],
            suggestion: format!(
                "restart Bun with --listen {} (or --listen {}); a first node stays on \
                 loopback only until its first API token exists",
                mismatch.suggested_listen(),
                mismatch.advertised
            ),
            correlated_events: Vec::new(),
            affected_resource: format!("node.{}", registry.node_id),
            cause: None,
            strands: Vec::new(),
        });
    }
}

/// With more than one namespace, every node must keep them apart. A node
/// without the eBPF data path lets any namespace reach any other, and
/// refuses `allow_from`, so the tenant boundary doesn't exist there.
fn check_isolation(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(isolation) = inputs.cluster.isolation.value() else {
        return;
    };
    if isolation.namespaces.len() < 2 {
        report.ok.push(WtfOk {
            id: "namespace-isolation".to_string(),
            description: "one namespace in use; nothing to keep apart".to_string(),
        });
        return;
    }
    let mut found = false;
    for node in isolation.nodes.iter().filter(|node| !node.enforced) {
        found = true;
        report.warnings.push(WtfFinding {
            id: "namespace-isolation".to_string(),
            title: format!(
                "node {} can't keep its {} namespaces apart",
                node.node_id,
                isolation.namespaces.len()
            ),
            details: vec![
                format!("namespaces: {}", isolation.namespaces.join(", ")),
                "without the eBPF hooks, a workload there reaches every namespace's services and allow_from is refused".to_string(),
            ],
            suggestion: "run the node as rootful Linux runc with [ebpf] enabled = true (relish init writes it), or keep tenants on nodes that enforce isolation".to_string(),
            correlated_events: Vec::new(),
            affected_resource: format!("node.{}", node.node_id),
            cause: None,
            strands: Vec::new(),
        });
    }
    if !found {
        report.ok.push(WtfOk {
            id: "namespace-isolation".to_string(),
            description: "every reporting node enforces namespace isolation".to_string(),
        });
    }
}

/// GitOps findings (#693): plaintext secrets in git (D8), and nodes whose
/// own `[gitops]` the cluster ignores or that can't read the cluster's.
fn check_gitops(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(gitops) = inputs.cluster.gitops.value() else {
        return;
    };
    if !gitops.configured {
        return;
    }
    for warning in &gitops.warnings {
        report.warnings.push(WtfFinding {
            id: "gitops-plaintext-secret".to_string(),
            title: "a secret-looking value is plaintext in the GitOps repository".to_string(),
            details: vec![warning.clone()],
            suggestion: "encrypt it with `relish secret encrypt` and commit the ENC[AGE:...] \
                         value; GitOps applies it as it is meanwhile"
                .to_string(),
            correlated_events: Vec::new(),
            affected_resource: "gitops".to_string(),
            cause: None,
            strands: Vec::new(),
        });
    }
    for node in &gitops.differing_nodes {
        report.warnings.push(WtfFinding {
            id: "gitops-local-config".to_string(),
            title: format!(
                "node {}'s [gitops] differs from the cluster's and is ignored",
                node.node_id
            ),
            details: vec![format!("differing settings: {}", node.fields.join(", "))],
            suggestion: "the cluster's configuration in Raft is the one that runs: change it \
                         with `relish gitops set`, or make the node's [gitops] match (or remove it)"
                .to_string(),
            correlated_events: Vec::new(),
            affected_resource: format!("node.{}", node.node_id),
            cause: None,
            strands: Vec::new(),
        });
    }
    for node in &gitops.unreadable_nodes {
        report.warnings.push(WtfFinding {
            id: "gitops-config-unreadable".to_string(),
            title: format!(
                "node {} can't read the cluster's GitOps configuration",
                node.node_id
            ),
            details: vec![node.reason.clone()],
            suggestion: "give the node the cluster master key ([security] master_key_path); \
                         as leader it couldn't sync"
                .to_string(),
            correlated_events: Vec::new(),
            affected_resource: format!("node.{}", node.node_id),
            cause: None,
            strands: Vec::new(),
        });
    }
    if gitops.warnings.is_empty()
        && gitops.differing_nodes.is_empty()
        && gitops.unreadable_nodes.is_empty()
    {
        report.ok.push(WtfOk {
            id: "gitops".to_string(),
            description: "no plaintext secrets in git, and every node follows the cluster's \
                          GitOps configuration"
                .to_string(),
        });
    }
}

/// Certificates for `tls = "acme"` routes (#1667). A host with no
/// certificate whose last order failed is critical: its clients get the
/// cluster CA's certificate. So is a certificate with
/// [`ACME_CRITICAL_SECONDS`] or less left. One that passed its renewal
/// point a third of its remaining life ago warns: the leader renews at
/// that point, so by then something is stopping it.
fn check_acme(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(acme) = inputs.cluster.acme.value() else {
        return;
    };
    let now = i64::try_from(inputs.collected_at).unwrap_or(i64::MAX);
    let last_error = |host: &crate::wrapper::acme::status::AcmeHostReport| {
        host.failing.as_ref().map(|failing| {
            format!(
                "the last order failed ({} in a row): {}",
                failing.failures, failing.last_error
            )
        })
    };
    let mut found = false;
    let mut routed = 0;
    if let Some(failing) = &acme.account_failing
        && acme.hosts.iter().any(|host| host.routed)
    {
        found = true;
        report.critical.push(WtfFinding {
            id: "acme-no-account".to_string(),
            title: "the cluster has no account with its ACME CA".to_string(),
            details: vec![format!(
                "creating or opening it failed {} time(s) in a row: {}",
                failing.failures, failing.last_error
            )],
            suggestion: "check acme_directory and acme_contact with `relish acme`: the CA \
                         refuses some contacts (example.com addresses, say), and the leader \
                         needs the cluster master key to seal the account; fix them with \
                         `relish acme --set node.toml`"
                .to_string(),
            correlated_events: Vec::new(),
            affected_resource: "acme.account".to_string(),
            cause: None,
            strands: Vec::new(),
        });
    }
    for host in acme.hosts.iter().filter(|host| host.routed) {
        routed += 1;
        let Some(certificate) = &host.certificate else {
            let Some(error) = last_error(host) else {
                continue; // The first order is still running.
            };
            found = true;
            report.critical.push(WtfFinding {
                id: "acme-no-certificate".to_string(),
                title: format!("{} has no certificate from the ACME CA", host.host),
                details: vec![
                    error,
                    "clients are served the cluster CA's certificate meanwhile".to_string(),
                ],
                suggestion: format!(
                    "check that {}'s DNS names one of the cluster's nodes and that port 80 \
                     reaches it from the internet; `relish acme` shows the next attempt",
                    host.host
                ),
                correlated_events: Vec::new(),
                affected_resource: format!("acme.{}", host.host),
                cause: None,
                strands: Vec::new(),
            });
            continue;
        };
        let remaining = certificate.not_after_unix.saturating_sub(now);
        let critical = i64::try_from(ACME_CRITICAL_SECONDS).unwrap_or(i64::MAX);
        let overdue_at = certificate.renewal_due_unix
            + (certificate.not_after_unix - certificate.renewal_due_unix).max(0) / 3;
        let mut details = vec![format!(
            "{} day(s) left; renewal was due {} day(s) ago",
            remaining.max(0) / 86_400,
            (now - certificate.renewal_due_unix).max(0) / 86_400
        )];
        details.extend(last_error(host));
        if remaining <= critical {
            found = true;
            report.critical.push(WtfFinding {
                id: "acme-expiring".to_string(),
                title: if remaining <= 0 {
                    format!("{}'s ACME certificate has expired", host.host)
                } else {
                    format!("{}'s ACME certificate expires soon", host.host)
                },
                details,
                suggestion: "see why renewal fails in the leader's `acme:` log lines and \
                             `relish acme`; fix DNS or port 80, or set \
                             tls = \"explicit\" with a certificate you supply meanwhile"
                    .to_string(),
                correlated_events: Vec::new(),
                affected_resource: format!("acme.{}", host.host),
                cause: None,
                strands: Vec::new(),
            });
        } else if now >= overdue_at {
            found = true;
            report.warnings.push(WtfFinding {
                id: "acme-renewal-overdue".to_string(),
                title: format!("{}'s ACME certificate is overdue for renewal", host.host),
                details,
                suggestion: "see why renewal fails in the leader's `acme:` log lines and \
                             `relish acme`"
                    .to_string(),
                correlated_events: Vec::new(),
                affected_resource: format!("acme.{}", host.host),
                cause: None,
                strands: Vec::new(),
            });
        }
    }
    // Without the account (a scoped token's answer) the hosts' own
    // failures are still found above, and the UNKNOWN row stands in for
    // the OK: a first order that's "still running" may have no account.
    if routed > 0 && !found && inputs.cluster.acme.unknown_reason().is_none() {
        report.ok.push(WtfOk {
            id: "acme".to_string(),
            description: "every tls = \"acme\" host has a current certificate, or its first \
                          order is running"
                .to_string(),
        });
    }
}

/// Failover addresses (#2109). One nobody holds is critical: nothing
/// answers the router's port forward. The leader says why: no eligible node
/// (each node's reason, a rootless Bun or no interface on the segment among
/// them), or another device answering for the address, whose MAC is named.
fn check_addresses(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(listing) = inputs.cluster.addresses.value() else {
        return;
    };
    if listing.addresses.is_empty() {
        return;
    }
    let mut found = false;
    for address in &listing.addresses {
        if let (None, Some(conflict)) = (&address.holder, &address.conflict) {
            found = true;
            report.critical.push(WtfFinding {
                id: "address-conflict".to_string(),
                title: format!(
                    "another device answers for {} ({})",
                    address.network.address, address.name
                ),
                details: vec![format!(
                    "{} answered {}'s probe; the cluster doesn't fight it and tries again \
                     every {} s",
                    conflict.mac,
                    conflict.seen_by,
                    crate::address::CONFLICT_BACKOFF.as_secs()
                )],
                suggestion: format!(
                    "find the device with MAC {} (often the router's DHCP pool hands the \
                     address out): pick an address outside the pool, or reserve this one",
                    conflict.mac
                ),
                correlated_events: Vec::new(),
                affected_resource: format!("address.{}", address.name),
                cause: None,
                strands: Vec::new(),
            });
            continue;
        }
        if let Some(holder) = &address.holder {
            found |= check_held_address(address, holder, report);
            continue;
        }
        if address.holder.is_none() {
            found = true;
            report.critical.push(WtfFinding {
                id: "address-unheld".to_string(),
                title: format!(
                    "no node holds {} ({})",
                    address.network.address, address.name
                ),
                details: vec![
                    address
                        .unheld
                        .clone()
                        .unwrap_or_else(|| "the leader didn't say why".to_string()),
                ],
                suggestion: "an ingress node with an address of its own on the segment, \
                             running Bun as root on Linux, can hold it; `relish addresses` \
                             shows each node's reason"
                    .to_string(),
                correlated_events: Vec::new(),
                affected_resource: format!("address.{}", address.name),
                cause: None,
                strands: Vec::new(),
            });
        }
    }
    if !found {
        report.ok.push(WtfOk {
            id: "addresses".to_string(),
            description: "every failover address has a holder".to_string(),
        });
    }
}

/// What the other nodes saw of a held address (#2109): a device other than
/// the holder answering their probes, and plain HTTP requests that got no
/// answer. Returns whether it found anything.
fn check_held_address(
    address: &crate::address::status::AddressStatus,
    holder: &crate::meat::NodeId,
    report: &mut WtfReport,
) -> bool {
    let mut found = false;
    let mut macs: Vec<&str> = address
        .intruders
        .iter()
        .map(|intruder| intruder.mac.as_str())
        .collect();
    macs.sort();
    macs.dedup();
    if !macs.is_empty() {
        found = true;
        let seen_by: Vec<String> = address
            .intruders
            .iter()
            .map(|intruder| format!("{} heard {}", intruder.seen_by, intruder.mac))
            .collect();
        report.critical.push(WtfFinding {
            id: "address-intruder".to_string(),
            title: format!(
                "another device answers for {} ({}), which {holder} holds",
                address.network.address, address.name
            ),
            details: vec![format!(
                "probes by the other nodes: {}; clients may reach that device instead of \
                 {holder}, and the cluster doesn't fight it",
                seen_by.join(", ")
            )],
            suggestion: format!(
                "find the device with MAC {} (often the router's DHCP pool hands the address \
                 out): give it another address, or reserve this one outside the pool",
                macs.join(", ")
            ),
            correlated_events: Vec::new(),
            affected_resource: format!("address.{}", address.name),
            cause: None,
            strands: Vec::new(),
        });
    }
    let failed: Vec<String> = address
        .reachability
        .iter()
        .filter_map(|each| {
            each.unreachable
                .as_ref()
                .map(|why| format!("{}: {why}", each.node))
        })
        .collect();
    if !failed.is_empty() {
        found = true;
        // Every observer failing is critical only when there are at least
        // two: one node's failure may be that node's own network.
        let observers = address.reachability.len();
        let everyone = failed.len() == observers && observers >= 2;
        let mut failed = failed;
        if observers == 1 {
            failed.push(
                "only one other node checks this address, so its failure alone doesn't \
                 prove nobody reaches it"
                    .to_string(),
            );
        }
        let finding = WtfFinding {
            id: "address-unreachable".to_string(),
            title: format!(
                "{} of {} nodes got no HTTP answer from {} ({}) on {holder}",
                failed.len(),
                address.reachability.len(),
                address.network.address,
                address.name
            ),
            details: failed,
            suggestion: format!(
                "check that {holder}'s Wrapper is listening and that the address arrives at \
                 it: `relish addresses` shows the holder, and a network that ignores \
                 gratuitous ARP (most VPS networks) never delivers a moved address"
            ),
            correlated_events: Vec::new(),
            affected_resource: format!("address.{}", address.name),
            cause: None,
            strands: Vec::new(),
        };
        if everyone {
            report.critical.push(finding);
        } else {
            report.warnings.push(finding);
        }
    }
    found
}

/// Council backups (#2016): configured but unable to run is critical, since
/// nothing will be there to restore from. A voter without `[cluster.backup]`
/// while others have it, a failing export, or none for
/// [`BACKUP_STALE_INTERVALS`] intervals warn. No voter configured at all is
/// an OK row that says so: a fresh cluster's choice, not a fault.
///
/// Every node reports its own loop, because `[cluster.backup]` is per-node
/// config and whichever voter leads is the one that exports. Freshness counts
/// the newest export by any node, so a leadership change doesn't look stale.
fn check_backups(inputs: &WtfInputs, report: &mut WtfReport) {
    use crate::council::backup::BackupStatus;
    let Some(backups) = inputs.cluster.backups.value() else {
        return;
    };
    // A standalone node has no council to back up.
    if backups.is_empty() {
        return;
    }
    let problems = report.critical.len() + report.warnings.len();
    for node in backups {
        if let BackupStatus::Disabled { reason } = &node.status {
            report.critical.push(WtfFinding {
                id: "backup-disabled".to_string(),
                title: format!(
                    "node {} has [cluster.backup] set but exports no council backups",
                    node.node_id
                ),
                details: vec![reason.clone()],
                suggestion: "give the node the cluster master key ([security] \
                             master_key_path) and a destination it can open, then restart bun"
                    .to_string(),
                correlated_events: Vec::new(),
                affected_resource: format!("node.{}", node.node_id),
                cause: None,
                strands: Vec::new(),
            });
        }
    }

    // Workers never lead, so only voters' configuration matters; with no
    // council membership known, judge every node.
    let voters: Vec<_> = if backups.iter().any(|node| node.is_council) {
        backups.iter().filter(|node| node.is_council).collect()
    } else {
        backups.iter().collect()
    };
    let unconfigured: Vec<_> = voters
        .iter()
        .filter(|node| node.status == BackupStatus::NotConfigured)
        .collect();
    // A fresh cluster, the appliance included, starts without backups. That's
    // a choice, not a fault, so the row says so instead of warning.
    if unconfigured.len() == voters.len() {
        if report.critical.len() + report.warnings.len() == problems {
            report.ok.push(WtfOk {
                id: "backups".to_string(),
                description: "council backups aren't configured; see manual 12 \
                              (operations, \"Backing up the council\")"
                    .to_string(),
            });
        }
        return;
    }
    for node in unconfigured {
        report.warnings.push(WtfFinding {
            id: "backup-not-configured".to_string(),
            title: format!(
                "council member {} has no [cluster.backup]; as leader it would export nothing",
                node.node_id
            ),
            details: Vec::new(),
            suggestion: "give every council member the same [cluster.backup]".to_string(),
            correlated_events: Vec::new(),
            affected_resource: format!("node.{}", node.node_id),
            cause: None,
            strands: Vec::new(),
        });
    }

    if let Some(detail) = backup_failing(backups, inputs.collected_at) {
        report.warnings.push(WtfFinding {
            id: "backup-failing".to_string(),
            title: "the council's backups are not being written".to_string(),
            details: vec![detail],
            suggestion: "check the destination and its credentials from the leader; \
                         bun's stderr logs each failed export"
                .to_string(),
            correlated_events: Vec::new(),
            affected_resource: "cluster".to_string(),
            cause: None,
            strands: Vec::new(),
        });
    }

    // With no leader observed, whether anyone exports can't be read: say
    // nothing rather than claim it.
    let leader_observed = backups.iter().any(|node| node.is_leader);
    if leader_observed && report.critical.len() + report.warnings.len() == problems {
        report.ok.push(WtfOk {
            id: "backups".to_string(),
            description: "council backups are configured and the leader is exporting them"
                .to_string(),
        });
    }
}

/// Why the leader's backups aren't landing, if they aren't: its last export
/// failed, or no node has exported for [`BACKUP_STALE_INTERVALS`] intervals
/// although the leader's loop has run that long.
fn backup_failing(backups: &[super::BackupObservation], now: u64) -> Option<String> {
    use crate::council::backup::BackupStatus;
    let leader = backups.iter().find_map(|node| match &node.status {
        BackupStatus::Running(progress) if node.is_leader => Some(progress),
        _ => None,
    })?;
    if let Some(failure) = &leader.last_failure
        && leader
            .last_success_at
            .is_none_or(|success| failure.at > success)
    {
        return Some(format!(
            "the last export failed {}s ago: {}",
            now.saturating_sub(failure.at),
            failure.error
        ));
    }
    let newest = backups
        .iter()
        .filter_map(|node| match &node.status {
            BackupStatus::Running(progress) => progress.last_success_at,
            _ => None,
        })
        .max();
    let window = BACKUP_STALE_INTERVALS.saturating_mul(leader.interval_secs.max(1));
    // A leader whose loop only just started hasn't had its chance yet.
    let since = newest.unwrap_or(0).max(leader.started_at);
    if now.saturating_sub(since) <= window {
        return None;
    }
    Some(match newest {
        Some(at) => format!(
            "the newest backup was exported {}s ago; the interval is {}s",
            now.saturating_sub(at),
            leader.interval_secs
        ),
        None => format!(
            "no backup has been exported since the leader's loop started {}s ago",
            now.saturating_sub(leader.started_at)
        ),
    })
}

/// Policy findings (#1119): committed apps and jobs the policies in force
/// would now refuse or record, the same list `relish policy audit` prints.
/// A new policy never touches running work, so these keep running; the
/// row says what the next apply of each would meet. A cluster with no
/// policies says nothing.
/// Job runs waiting because every node that could run them is withheld
/// (#2763): one warning per run, naming the nodes and why. Like rollouts,
/// there's no OK row when none waits: most clusters run no jobs.
fn check_job_waits(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(waits) = inputs.cluster.job_waits.value() else {
        return;
    };
    let cordons = inputs
        .cluster
        .cordons
        .value()
        .map_or(&[][..], Vec::as_slice);
    for wait in waits {
        let mut details = if wait.nodes.is_empty() {
            vec![wait.reason.clone()]
        } else {
            wait.nodes.clone()
        };
        // #656: the leader names a cordoned node by its first reason. The
        // cordon record has every reason and who set it, so say that too.
        for cordon in cordons {
            let named = wait
                .nodes
                .iter()
                .any(|node| node.split(" (").next() == Some(cordon.node_id.as_str()));
            if named {
                details.push(cordon_line(cordon));
            }
        }
        report.warnings.push(WtfFinding {
            id: "jobs-waiting-on-nodes".to_string(),
            title: format!(
                "job run {} ({}/{}) waits: every node that could run it is withheld",
                wait.batch_id, wait.namespace, wait.name
            ),
            details,
            suggestion: "`relish nodes` says why a node isn't ready, and names every reason \
                         a node is cordoned and who set it; a drain's or an operator's cordon \
                         ends with `relish uncordon <node>`, and an upgrade's, an OS rollout's \
                         or a node-drain fault's ends with it (`relish upgrade status`, \
                         `relish os status`, `relish fault list`); the run starts by itself \
                         once one node takes work again"
                .to_string(),
            correlated_events: Vec::new(),
            affected_resource: format!("job.{}/{}", wait.name, wait.namespace),
            cause: None,
            strands: Vec::new(),
        });
    }
}

/// The `resilience` check (#631): what losing a node would do to every
/// app, from the leader's assessment. A goal an app declares and doesn't
/// meet is a warning, one detail per loss it doesn't come through; one the
/// evidence can't judge is unknown, and so is an app with a replica on a
/// node gossip has reaped, as one row. Apps without a goal only count
/// towards the OK row, which says which of them would stop serving: a team that
/// runs one replica may mean to. With no app there's no row, and `--app`
/// narrows it to that app.
fn check_resilience(inputs: &WtfInputs, report: &mut WtfReport) {
    use crate::cluster::resilience::Verdict;
    let scope = inputs.app.as_deref();
    let evidence = &inputs.cluster.resilience;
    if let Some(reason) = evidence.unknown_reason() {
        report.unknown.push(WtfUnknown {
            source: "resilience".to_string(),
            reason: reason.to_string(),
            affected_resource: scope
                .map_or_else(|| "cluster".to_string(), |app| format!("app.{app}")),
        });
        return;
    }
    let Some(assessment) = evidence.value() else {
        return;
    };
    let apps: Vec<_> = assessment
        .apps
        .iter()
        .filter(|app| app_matches(scope, &app.app.name))
        .collect();
    if apps.is_empty() {
        return;
    }
    // An app the leader couldn't assess is one unknown row, whatever its
    // goals, and it isn't counted either way in the OK row (#3258).
    let (doubtful, apps): (Vec<_>, Vec<_>) =
        apps.into_iter().partition(|app| app.unknown.is_some());
    for app in &doubtful {
        report.unknown.push(WtfUnknown {
            source: "resilience".to_string(),
            reason: format!(
                "app {}: {}",
                app.app,
                app.unknown.as_deref().unwrap_or_default()
            ),
            affected_resource: app_resource(&app.app.name, &app.app.namespace),
        });
    }
    if apps.is_empty() {
        return;
    }
    let mut unmet = 0;
    for app in &apps {
        let resource = app_resource(&app.app.name, &app.app.namespace);
        for goal in &app.goals {
            match &goal.verdict {
                Verdict::Met => {}
                Verdict::NotMet { reasons } => {
                    unmet += 1;
                    report.warnings.push(WtfFinding {
                        id: "resilience-goal-unmet".to_string(),
                        title: format!("app {} doesn't meet its goal {}", app.app, goal.goal),
                        details: reasons.clone(),
                        suggestion: resilience_suggestion(app),
                        correlated_events: Vec::new(),
                        affected_resource: resource.clone(),
                        cause: None,
                        strands: Vec::new(),
                    });
                }
                Verdict::Unknown { reason } => report.unknown.push(WtfUnknown {
                    source: "resilience".to_string(),
                    reason: format!("app {}: goal {}: {reason}", app.app, goal.goal),
                    affected_resource: resource.clone(),
                }),
            }
        }
    }
    if unmet > 0 {
        return;
    }
    // An app its standby brings back stops only for the failover's
    // minutes, so it's named apart (#3305).
    let (back, stopping): (Vec<String>, Vec<String>) = apps
        .iter()
        .filter(|app| !app.keeps_serving_after_any_node())
        .map(|app| {
            (
                app.app.to_string(),
                app.back_on_its_standby_after_any_node(),
            )
        })
        .fold(
            Default::default(),
            |(mut back, mut stopping), (name, comes_back)| {
                if comes_back {
                    back.push(name);
                } else {
                    stopping.push(name);
                }
                (back, stopping)
            },
        );
    let serving = apps.len() - stopping.len() - back.len();
    let mut description = format!(
        "apps that keep serving whichever node dies: {serving} of {}",
        apps.len()
    );
    if !doubtful.is_empty() {
        description.push_str(&format!(
            " ({} more unknown, each in its own UNKNOWN row)",
            doubtful.len()
        ));
    }
    if !stopping.is_empty() {
        let mut named: Vec<String> = stopping
            .iter()
            .take(RESILIENCE_APPS_NAMED)
            .cloned()
            .collect();
        if stopping.len() > RESILIENCE_APPS_NAMED {
            named.push(format!("{} more", stopping.len() - RESILIENCE_APPS_NAMED));
        }
        description.push_str(&format!(
            "; losing one node would stop {} (`relish inspect APP` says which node and \
             whether it comes back)",
            named.join(", ")
        ));
    }
    if !back.is_empty() {
        let mut named: Vec<String> = back.iter().take(RESILIENCE_APPS_NAMED).cloned().collect();
        if back.len() > RESILIENCE_APPS_NAMED {
            named.push(format!("{} more", back.len() - RESILIENCE_APPS_NAMED));
        }
        description.push_str(&format!(
            "; {} would stop until {} take{} over",
            named.join(", "),
            if back.len() == 1 {
                "its standby"
            } else {
                "their standbys"
            },
            if back.len() == 1 { "s" } else { "" },
        ));
    }
    let critical = assessment.council.critical_voters();
    if scope.is_none() && !critical.is_empty() && assessment.council.voters.len() > 1 {
        description.push_str(&format!(
            "; the council loses its majority if {} dies",
            critical.join(" or ")
        ));
    }
    report.ok.push(WtfOk {
        id: "resilience".to_string(),
        description,
    });
}

/// How many apps the `resilience` OK row names before it counts the rest.
const RESILIENCE_APPS_NAMED: usize = 10;

/// The next step for an unmet goal: what closes the gap for the losses it
/// fails, and the council only when its majority is one of them.
fn resilience_suggestion(app: &crate::cluster::resilience::AppAssessment) -> String {
    use crate::cluster::resilience::{Goal, Replacement};
    let mut remedies = vec!["more replicas", "nodes with room"];
    if app
        .goals
        .iter()
        .any(|goal| matches!(goal.goal, Goal::SpreadAcross { .. }))
    {
        remedies.push("nodes with the label");
    }
    if app
        .losses
        .iter()
        .any(|outcome| outcome.replacement == Replacement::NoQuorum)
    {
        remedies.push("three council voters");
    }
    if app.losses.iter().any(|outcome| {
        matches!(&outcome.replacement, Replacement::WaitsForVolume { no_failover, .. }
            if !no_failover.is_empty())
    }) {
        remedies.push("fixing what keeps its standby from taking over");
    }
    format!(
        "`relish inspect {}` shows what losing each node does; {} close the gap",
        app.app.name,
        remedies.join(", ")
    )
}

/// The `cordons` check (#656): every cordoned node, with each reason the
/// cordon record holds it for and who set it, and where a drain stands.
///
/// A cordon is something someone did on purpose, so by itself it's a note,
/// as a drain that's moving along or finished is. It becomes a warning when
/// it needs a person's decision: a drain that waits on workloads that can't
/// move, a drain whose timeout passed with work left, a forced drain that
/// holds replicas stopped, a move that waits for recovery, and a released
/// move that left what may be a replica's last good copy on the node. With
/// no node cordoned there's no row.
///
/// An OS rollout's drain isn't the operator's (#661), and the question is
/// the same: does it need a person? Blocked work doesn't, as the rollout
/// never waits for it and it rides the reboot, so a rollout's drain gives no
/// `drain-blocked`. A rollout that paused on the drain does, and stays
/// paused until someone resumes or aborts it, whatever the drain has left
/// since. That's read from the rollout's hold on the node
/// ([`RolloutHold::Stalled`], which the status carries from the rollout's
/// record), never guessed from the drain; nothing else in `wtf` reads the
/// rollout, so `drain-timed-out` is where the pause shows, with the
/// rollout's ways on. Everything else, a timeout while the node updates
/// included, is a note that points at `relish os status`, and none of it
/// says `relish uncordon` or `--force`.
///
/// Every string a reader sees is built in the functions below this one, one
/// function per row, so a change of wording is a change in one place.
fn check_cordons(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(cordons) = inputs.cluster.cordons.value() else {
        return;
    };
    for cordon in cordons {
        let mut findings = Vec::new();
        if let Some(drain) = &cordon.drain {
            let rollouts = drain.os_rollout_id().is_some();
            let paused = drain.rollout_hold == Some(RolloutHold::Stalled);
            if paused || (!rollouts && drain.phase == DrainPhase::TimedOut) {
                findings.push(drain_timed_out_finding(cordon, drain));
            } else if !rollouts && !drain.force && !drain.blocked.is_empty() {
                findings.push(drain_blocked_finding(cordon, drain));
            } else if !rollouts && !drain.waiting.is_empty() {
                findings.push(drain_waiting_finding(cordon, drain));
            }
            if !drain.stopped.is_empty() {
                findings.push(drain_forced_stops_finding(cordon, drain));
            }
            if cold_moves_unfinished(drain).next().is_some() {
                findings.push(drain_move_unfinished_finding(cordon, drain));
            }
            if !drain.released.is_empty() {
                findings.push(drain_move_released_finding(cordon, drain));
            }
            let stuck = cold_moves_stuck(drain, inputs.collected_at);
            if !stuck.is_empty() {
                findings.push(drain_move_stuck_finding(cordon, drain, &stuck));
            }
        }
        if findings.is_empty() {
            report.ok.push(WtfOk {
                id: "cordons".to_string(),
                description: cordon_note(cordon),
            });
        }
        report.warnings.extend(findings);
    }
}

/// The note for a cordoned node nothing needs deciding about: a plain
/// cordon, a drain still moving work, or a drained node.
fn cordon_note(cordon: &CordonObservation) -> String {
    let node = &cordon.node_id;
    let Some(drain) = &cordon.drain else {
        return cordon_line(cordon);
    };
    let also = also_cordoned(cordon)
        .map(|also| format!("; {also}"))
        .unwrap_or_default();
    if let Some(rollout_id) = drain.os_rollout_id() {
        let way_on = crate::relish::drain_cmd::rollout_way_on(drain, rollout_id);
        let started = drain_started(drain);
        // A node that's updating isn't "draining" any more, whatever its
        // drain's phase reads: the drain is the detail, not the news.
        if drain.rollout_hold == Some(RolloutHold::Updating) {
            let left = if drain.has_work_left() {
                format!("; {}", crate::relish::drain_cmd::work_left(drain))
            } else {
                String::new()
            };
            return format!(
                "node {node} is being updated by OS rollout {rollout_id} (its drain: \
                 {started}{left}): the rollout uncordons it once it's back (`relish os \
                 status`){also}"
            );
        }
        return match drain.phase {
            DrainPhase::Drained => format!("node {node} is drained ({started}): {way_on}{also}"),
            DrainPhase::Draining | DrainPhase::TimedOut => format!(
                "node {node} is draining ({started}): {}; {way_on}{also}",
                crate::relish::drain_cmd::work_left(drain)
            ),
        };
    }
    match drain.phase {
        DrainPhase::Drained => format!(
            "node {node} is drained and stays cordoned ({}): do the maintenance, then \
             `relish uncordon {node}`{also}",
            drain_started(drain)
        ),
        DrainPhase::Draining | DrainPhase::TimedOut => format!(
            "node {node} is draining ({}): {}; `relish drain status {node}` follows it{also}",
            drain_started(drain),
            crate::relish::drain_cmd::work_left(drain)
        ),
    }
}

/// `drain-blocked`: a drain within its timeout that has workloads which
/// can't move. They never stop by themselves, so it can't finish.
fn drain_blocked_finding(cordon: &CordonObservation, drain: &DrainStatus) -> WtfFinding {
    let node = &cordon.node_id;
    WtfFinding {
        id: "drain-blocked".to_string(),
        title: format!(
            "node {node} is draining, and {} workload(s) on it can't move",
            drain.blocked.len()
        ),
        details: drain_details(cordon, drain),
        suggestion: format!(
            "a workload that can't move never stops by itself, so this drain can't finish: \
             `relish drain status {node}` shows it; `relish drain {node} --force` stops what \
             can't move and leaves its data on the node, or `relish uncordon {node}` gives up \
             the drain"
        ),
        correlated_events: Vec::new(),
        affected_resource: format!("node.{node}"),
        cause: None,
        strands: Vec::new(),
    }
}

/// `drain-waiting`: a drain within its timeout that would move a replica
/// no other node can take (#3218). The replica keeps running where it is
/// and moves by itself once a node can take it; until then the drain
/// can't finish. `--force` stops such a replica (#3227), in
/// `drain_cmd::force_stops_waiting`'s words.
fn drain_waiting_finding(cordon: &CordonObservation, drain: &DrainStatus) -> WtfFinding {
    let node = &cordon.node_id;
    let one = drain.waiting.len() == 1;
    WtfFinding {
        id: "drain-waiting".to_string(),
        title: format!(
            "node {node} is draining, and no node can take a replacement for {} {} on it",
            drain.waiting.len(),
            if one { "replica" } else { "replicas" },
        ),
        details: drain_details(cordon, drain),
        suggestion: format!(
            "the {} running on {node} and {} once another node can take {}, so \
             this drain can't finish until one can: `relish drain status {node}` shows it. \
             Give another node what the reason names; or {}; or cancel the drain with \
             `relish uncordon {node}`",
            if one {
                "replica keeps"
            } else {
                "replicas keep"
            },
            if one {
                "moves by itself"
            } else {
                "move by themselves"
            },
            if one { "it" } else { "them" },
            crate::relish::drain_cmd::force_stops_waiting(drain),
        ),
        correlated_events: Vec::new(),
        affected_resource: format!("node.{node}"),
        cause: None,
        strands: Vec::new(),
    }
}

/// `drain-timed-out`: the drain's timeout passed with work left. Nothing
/// was stopped; the node stays cordoned until someone decides. For an OS
/// rollout's drain it's raised while the rollout is paused on the node
/// (even once the work has gone), and the ways on are the rollout's.
fn drain_timed_out_finding(cordon: &CordonObservation, drain: &DrainStatus) -> WtfFinding {
    let node = &cordon.node_id;
    let way_on = if drain.blocked.is_empty() && !drain.waiting.is_empty() {
        crate::relish::drain_cmd::force_stops_waiting(drain)
    } else if drain.blocked.is_empty() {
        format!("`relish drain {node}` again gives it a new timeout")
    } else {
        format!(
            "`relish drain {node} --force` stops what can't move and leaves its data on the node"
        )
    };
    let (title, suggestion) = match drain.os_rollout_id() {
        None => (
            format!("node {node}'s drain timed out with work left; it stays cordoned"),
            format!(
                "the timeout stopped nothing, and what can move carries on: `relish drain \
                 status {node}` lists what's left; {way_on}, or `relish uncordon {node}` \
                 gives up the drain"
            ),
        ),
        Some(rollout_id) => (
            format!(
                "node {node}'s drain for OS rollout {rollout_id} timed out and the rollout \
                 is paused on it; it stays cordoned"
            ),
            format!(
                "{}; `relish drain status {node}` shows the drain",
                crate::relish::drain_cmd::rollout_way_on(drain, rollout_id)
            ),
        ),
    };
    WtfFinding {
        id: "drain-timed-out".to_string(),
        title,
        details: drain_details(cordon, drain),
        suggestion,
        correlated_events: Vec::new(),
        affected_resource: format!("node.{node}"),
        cause: None,
        strands: Vec::new(),
    }
}

/// `drain-forced-stops`: a forced drain stopped replicas it couldn't move
/// and holds them stopped until the node is uncordoned. `strands` names
/// their apps, whose own findings name this one as their `cause`
/// ([`super::causes::relate_to_forced_drains`]).
fn drain_forced_stops_finding(cordon: &CordonObservation, drain: &DrainStatus) -> WtfFinding {
    let node = &cordon.node_id;
    let mut strands: Vec<String> = drain
        .stopped
        .iter()
        .map(|stop| app_resource(&stop.app.name, &stop.app.namespace))
        .collect();
    strands.sort();
    strands.dedup();
    let stopped = drain.stopped.len();
    // Those no other node could take keep no data on the node (#3227).
    let short = drain
        .stopped
        .iter()
        .filter(|stop| stop.runs_short())
        .count();
    let suggestion = if short == 0 {
        format!(
            "their data is still on {node}, and they start nowhere else: do the maintenance, \
             then `relish uncordon {node}` starts them there again"
        )
    } else if short == stopped {
        format!(
            "no other node could take {}, so {} short until the drain ends: do the \
             maintenance, then `relish uncordon {node}` starts {} again",
            if short == 1 { "it" } else { "them" },
            if strands.len() == 1 {
                "its app runs"
            } else {
                "their apps run"
            },
            if short == 1 { "it" } else { "them" },
        )
    } else {
        format!(
            "some keep their data on {node} and start nowhere else, and no other node could \
             take the rest, so their apps run short: do the maintenance, then `relish \
             uncordon {node}` starts them again"
        )
    };
    WtfFinding {
        id: "drain-forced-stops".to_string(),
        title: format!(
            "a forced drain of node {node} holds {stopped} {} stopped until it's uncordoned",
            if stopped == 1 { "replica" } else { "replicas" },
        ),
        details: drain_details(cordon, drain),
        suggestion,
        correlated_events: Vec::new(),
        affected_resource: format!("node.{node}"),
        cause: None,
        strands,
    }
}

/// The moves a drain waits on that need recovery: each holds the drain
/// until someone resolves it. A released move doesn't hold it
/// ([`drain_move_released_finding`]).
fn cold_moves_unfinished(
    drain: &DrainStatus,
) -> impl Iterator<Item = &crate::cluster::drain::ColdMoveWorkload> {
    drain
        .moving_cold
        .iter()
        .filter(|cold| cold.phase == Some(crate::moves::MovePhase::RecoveryRequired))
}

/// `drain-move-unfinished`: a move the drain waits on needs recovery, so
/// the drain doesn't report drained until it's resolved.
fn drain_move_unfinished_finding(cordon: &CordonObservation, drain: &DrainStatus) -> WtfFinding {
    let node = &cordon.node_id;
    let unfinished: Vec<_> = cold_moves_unfinished(drain).collect();
    let all: Vec<String> = unfinished
        .iter()
        .filter_map(|cold| cold.move_id)
        .map(|id| format!("`relish move status {id}`"))
        .collect();
    let resolve: Vec<String> = unfinished
        .iter()
        .filter_map(|cold| Some(format!("`relish move resolve {}`", cold.move_id?)))
        .collect();
    let held_on: Vec<&str> = unfinished
        .iter()
        .filter_map(|cold| cold.target.as_deref())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    WtfFinding {
        id: "drain-move-unfinished".to_string(),
        title: format!(
            "node {node}'s drain can't finish: {} cold move(s) need recovery",
            unfinished.len()
        ),
        details: drain_details(cordon, drain),
        suggestion: format!(
            "{} shows why it stopped; {} keeps the replica and keeps trying it, and {} \
             releases it to ordinary scheduling. A move that needs recovery keeps this drain \
             from reporting drained. Once it's resolved the drain can finish, and `relish \
             drain status {node}` then names where {node} set the replica's copy aside, which \
             may be its last good one{}",
            all.join(", "),
            held_on.join(", "),
            resolve.join(", "),
            // An OS rollout's drain lists such a move too (an operator's,
            // say), but the rollout's `left_on` doesn't wait for it. What
            // the rollout does meanwhile is its hold's to say.
            drain
                .os_rollout_id()
                .map(|rollout_id| match drain.rollout_hold {
                    Some(RolloutHold::Stalled) => format!(
                        ". OS rollout {rollout_id} is paused on {node} and reboots nothing \
                         until `relish os resume`; it doesn't wait for the move (`relish os \
                         status`)"
                    ),
                    Some(RolloutHold::Updating) => format!(
                        ". OS rollout {rollout_id} is updating {node}, and didn't wait for \
                         the move (`relish os status`)"
                    ),
                    Some(RolloutHold::Draining { .. }) => format!(
                        ". OS rollout {rollout_id} doesn't wait for the move: it reboots \
                         {node} whatever the move's state (`relish os status`)"
                    ),
                    None => format!(
                        ". OS rollout {rollout_id} doesn't wait for the move (`relish os \
                         status`)"
                    ),
                })
                .unwrap_or_default()
        ),
        correlated_events: Vec::new(),
        affected_resource: format!("node.{node}"),
        cause: None,
        strands: Vec::new(),
    }
}

/// `drain-move-released`: a move off the node was released after it
/// activated and is still its replica's latest move. It doesn't hold the
/// drain, which may well read as drained, but the node may hold the
/// replica's last good copy: the one thing not to lose in the maintenance.
fn drain_move_released_finding(cordon: &CordonObservation, drain: &DrainStatus) -> WtfFinding {
    let node = &cordon.node_id;
    let moves: Vec<String> = drain
        .released
        .iter()
        .map(|released| format!("`relish move status {}`", released.move_id))
        .collect();
    // The status names where each copy was set aside from the move's
    // record; nothing has looked for it on the node, so neither sentence
    // says it's there. Nor has anything read the replica's data, and a
    // replica runs healthy on an empty volume, so the test is the data,
    // which the person must check (#3189 review).
    let (shows, was, replica, copy) = match drain.released.len() {
        1 => (
            "shows",
            "it was",
            "the replica",
            "the copy the move set aside is",
        ),
        _ => (
            "show",
            "each was",
            "each replica",
            "the copies the moves set aside are",
        ),
    };
    WtfFinding {
        id: "drain-move-released".to_string(),
        title: format!(
            "don't wipe node {node} yet: it may hold the last good copy of {} replica(s) a \
             released move left behind",
            drain.released.len()
        ),
        details: drain_details(cordon, drain),
        suggestion: format!(
            "a released move doesn't hold the drain, and its replica is scheduled like any \
             other again: {} {shows} why {was} released, and `relish volumes` whether {copy} \
             still on {node}. A replica can run healthy on an empty volume, so don't go by \
             `relish status`: keep {node}'s disk as it is until you've checked {replica} has \
             its data elsewhere",
            moves.join(", ")
        ),
        correlated_events: Vec::new(),
        affected_resource: format!("node.{node}"),
        cause: None,
        strands: Vec::new(),
    }
}

/// How far past a phase's deadline a move's record must be before it reads
/// as stuck, in milliseconds: its clock is the leader's and `wtf`'s is this
/// machine's.
const MOVE_CLOCK_SLACK_MS: u64 = 60_000;

/// The cold moves a drain waits on whose record hasn't moved on for longer
/// than the leader allows ([`crate::moves::plan::phase_deadline_ms`]), each
/// with how long, in seconds, and that deadline in milliseconds. The
/// record's clock restarts on a change of phase and whenever the leader
/// commits progress it measured (`MoveChange::Progress`, `MoveChange::Alive`),
/// so this is time with no progress recorded, not time in the phase.
fn cold_moves_stuck(
    drain: &DrainStatus,
    collected_at: u64,
) -> Vec<(&crate::cluster::drain::ColdMoveWorkload, u64, u64)> {
    let now_ms = collected_at.saturating_mul(1000);
    drain
        .moving_cold
        .iter()
        .filter_map(|cold| {
            let deadline = crate::moves::plan::phase_deadline_ms(cold.phase?)?;
            let sat = now_ms.saturating_sub(cold.since_unix_ms?);
            (sat > deadline.saturating_add(MOVE_CLOCK_SLACK_MS)).then_some((
                cold,
                sat / 1000,
                deadline,
            ))
        })
        .collect()
}

/// `drain-move-stuck`: a cold move has had no progress recorded for longer
/// than the leader allows its phase. The leader should have cancelled or
/// held it by now.
fn drain_move_stuck_finding(
    cordon: &CordonObservation,
    drain: &DrainStatus,
    stuck: &[(&crate::cluster::drain::ColdMoveWorkload, u64, u64)],
) -> WtfFinding {
    let node = &cordon.node_id;
    let mut details = vec![drain_started(drain)];
    for (cold, sat_secs, deadline_ms) in stuck {
        let (Some(id), Some(phase), Some(target)) = (cold.move_id, cold.phase, &cold.target) else {
            continue;
        };
        let then = if phase.activated() {
            "holds a move for recovery when it hasn't got further in"
        } else {
            "cancels a move that makes no progress for"
        };
        let when = if phase.activated() {
            "after it activates"
        } else {
            "before it activates"
        };
        details.push(format!(
            "move {id} of app {}/{} replica {} to {target} is {phase}, with no progress \
             recorded for {}: the leader {then} {} {when}",
            cold.app.name,
            cold.app.namespace,
            cold.ordinal,
            crate::cluster::drain_events::duration_words(sat_secs / 60 * 60),
            crate::cluster::drain_events::duration_words(deadline_ms / 1000),
        ));
    }
    details.extend(also_cordoned(cordon));
    WtfFinding {
        id: "drain-move-stuck".to_string(),
        title: format!(
            "node {node}'s drain waits on {} cold move(s) with no progress recorded for longer \
             than the leader allows",
            stuck.len()
        ),
        details,
        suggestion: "a move's clock restarts when its phase changes and when the leader \
                     records progress (a volume's copy, or the hashing before it), and a new \
                     leader starts its own count again, so it may still act: `relish move \
                     status` shows each move and what it waits for; `relish move cancel ID` \
                     ends one that hasn't activated"
            .to_string(),
        correlated_events: Vec::new(),
        affected_resource: format!("node.{node}"),
        cause: None,
        strands: Vec::new(),
    }
}

/// One replica a drain moves cold, as `relish drain status` says it
/// ([`ColdMoveWorkload::progress`](crate::cluster::drain::ColdMoveWorkload::progress)):
/// its move, where to, the phase and who asked for it when that wasn't the
/// drain, or why it has no move yet.
fn cold_move_line(cold: &crate::cluster::drain::ColdMoveWorkload) -> String {
    format!(
        "cold: app {}/{} replica {}: {}",
        cold.app.name,
        cold.app.namespace,
        cold.ordinal,
        cold.progress()
    )
}

/// A drain finding's details: who started it and when, each released move
/// that left a copy on the node, what's left in the words `relish drain`
/// uses, one line per workload it names, and any other
/// reason the node is cordoned.
fn drain_details(cordon: &CordonObservation, drain: &DrainStatus) -> Vec<String> {
    let node = &cordon.node_id;
    let mut details = vec![drain_started(drain)];
    // First, as in `relish drain status`, and in its words: what not to
    // lose by wiping the node.
    details.extend(drain.released.iter().map(|released| released.warning(node)));
    if drain.has_work_left() {
        details.push(format!(
            "left: {}",
            crate::relish::drain_cmd::work_left(drain)
        ));
    }
    for blocked in &drain.blocked {
        details.push(format!(
            "blocked: app {}/{} replica {} ({}): {}",
            blocked.app.name,
            blocked.app.namespace,
            blocked.ordinal,
            blocker_name(blocked.blocker),
            blocked.blocker
        ));
    }
    // A forced stop the node hasn't finished is in `stopped` and in
    // `stopping` (#3098). It's named once, as stopping, as `relish drain
    // status` names it.
    for stop in &drain.stopped {
        if !forced_stop_under_way(drain, stop) {
            details.push(forced_stop_line(drain, stop));
        }
    }
    for moving in &drain.moving {
        details.push(format!(
            "moving: app {}/{} replica {}: its replacement starts elsewhere first",
            moving.app.name, moving.app.namespace, moving.ordinal
        ));
    }
    for waiting in &drain.waiting {
        details.push(format!(
            "waiting: app {}/{} replica {}: {waiting}",
            waiting.app.name, waiting.app.namespace, waiting.ordinal
        ));
    }
    details.extend(drain.moving_cold.iter().map(cold_move_line));
    for stopping in &drain.stopping {
        let forced = drain
            .stopped
            .iter()
            .find(|stop| stop.app == stopping.app && stop.ordinal == stopping.ordinal);
        details.push(match forced {
            Some(stop) => forced_stop_line(drain, stop),
            None => format!(
                "stopping: app {}/{} replica {}: moved off, and {node} is still stopping it",
                stopping.app.name, stopping.app.namespace, stopping.ordinal
            ),
        });
    }
    for job in &drain.jobs {
        details.push(format!(
            "job run {} ({}): {} chunk(s) held, {}",
            job.batch_id,
            job.job.as_deref().unwrap_or("task array"),
            job.chunks,
            if job.requeued {
                "going back to the queue"
            } else {
                "a single-attempt run, waited for until it finishes"
            }
        ));
    }
    // A run whose chunks went back to the queue holds nothing on the node
    // any more, but the node still runs their tasks until it has stopped
    // them (#3098).
    for running in crate::relish::drain_cmd::chunks_stopping(drain) {
        details.push(format!(
            "stopping: {}: {} chunk(s) back in the queue for another node, and {node} is \
             still stopping their tasks",
            crate::relish::drain_cmd::run_label(running.batch_id, running.job.as_deref()),
            running.chunks
        ));
    }
    if drain.awaiting_report {
        details.push(format!(
            "waiting for a fresh report from {node}, to see it stopped what moved"
        ));
    }
    details.extend(also_cordoned(cordon));
    details
}

/// Whether the node is still stopping `stop`: a forced stop is recorded
/// at once and listed as `stopping` too until the node has stopped it
/// (#3098).
fn forced_stop_under_way(drain: &DrainStatus, stop: &crate::cluster::drain::ForcedStop) -> bool {
    drain
        .stopping
        .iter()
        .any(|workload| workload.app == stop.app && workload.ordinal == stop.ordinal)
}

/// One replica a forced drain stopped, as a line that's true in both of
/// its states: still being stopped by the node, or stopped and staying so.
/// The drain's own finding and the app's findings both use it.
pub(super) fn forced_stop_line(
    drain: &DrainStatus,
    stop: &crate::cluster::drain::ForcedStop,
) -> String {
    if forced_stop_under_way(drain, stop) {
        return format!(
            "stopping: app {}/{} replica {}: forced, {}, and {} is still stopping it",
            stop.app.name,
            stop.app.namespace,
            stop.ordinal,
            if stop.runs_short() {
                "no other node could take it"
            } else {
                "its data left in place"
            },
            drain.node
        );
    }
    format!(
        "stopped: app {}/{} replica {} ({}): forced; it {}, and stays stopped until uncordon",
        stop.app.name,
        stop.app.namespace,
        stop.ordinal,
        blocker_name(stop.blocker),
        stop.why()
    )
}

/// Who started a drain and when, and when it times out or did:
/// `started by alice at 2026-12-19T21:28:45Z, times out 2026-12-19T21:58:45Z`.
pub(super) fn drain_started(drain: &DrainStatus) -> String {
    let started = unix_time(drain.started_at_unix_secs);
    let deadline = unix_time(drain.deadline_unix_secs);
    let clock = match drain.phase {
        DrainPhase::Draining => format!(", times out {deadline}"),
        DrainPhase::TimedOut => format!(", timed out {deadline}"),
        DrainPhase::Drained => String::new(),
    };
    format!("started by {} at {started}{clock}", drain.set_by)
}

/// The reasons a draining node is cordoned for besides its drain, or `None`
/// when the drain is the only one.
fn also_cordoned(cordon: &CordonObservation) -> Option<String> {
    // A rollout that drains a node holds it by two marks, the drain's and
    // its own. Its own isn't another reason: the drain already names it.
    let rollouts = cordon
        .drain
        .as_ref()
        .is_some_and(|drain| drain.os_rollout_id().is_some());
    let others: Vec<NodeCordon> = cordon
        .cordoned_by
        .iter()
        .filter(|mark| mark.reason != CordonReason::Drain)
        .filter(|mark| !(rollouts && mark.reason == CordonReason::OsRollout))
        .cloned()
        .collect();
    if others.is_empty() {
        return None;
    }
    Some(format!(
        "also cordoned by {}",
        crate::relish::nodes_cmd::cordon_reasons(&others)
    ))
}

/// A cordoned node in one line, as `relish nodes` prints it under its
/// table: every reason, who set each and when, and the commands that say
/// more.
fn cordon_line(cordon: &CordonObservation) -> String {
    format!(
        "node {}",
        crate::relish::nodes_cmd::cordon_line(&cordon.node_id, &cordon.cordoned_by)
    )
}

/// A blocker's name as the API spells it (`managed_volume`, `host_path`),
/// which is what `relish drain status -o json` shows. Read from its serde
/// name, so a new blocker needs no change here.
fn blocker_name(blocker: Blocker) -> String {
    serde_json::to_value(blocker)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{blocker:?}"))
}

/// A Unix time in seconds as RFC 3339, or the number when it's out of range.
fn unix_time(seconds: u64) -> String {
    crate::relish::commands::rfc3339(seconds).unwrap_or_else(|| format!("unix {seconds}"))
}

fn check_policies(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(audit) = inputs.cluster.policies.value() else {
        return;
    };
    if audit.policies == 0 {
        return;
    }
    if let Some(broken) = &audit.broken {
        report.warnings.push(WtfFinding {
            id: "policy-broken".to_string(),
            title: "a policy in force can't be evaluated".to_string(),
            details: vec![broken.clone()],
            suggestion: "replace the policy with one that compiles, or remove it with \
                         `relish policy delete`; every app apply is refused until then"
                .to_string(),
            correlated_events: Vec::new(),
            affected_resource: "policies".to_string(),
            cause: None,
            strands: Vec::new(),
        });
        return;
    }
    let refused = audit.verdict.denials.iter().map(|finding| {
        (
            "policy-would-deny",
            format!(
                "{} {}/{} would now be refused by policy {}",
                finding.kind.as_str(),
                finding.workload.namespace,
                finding.workload.name,
                finding.policy
            ),
            "it keeps running as it is; fix it before its next apply, or change the policy",
            finding,
        )
    });
    let audited = audit.verdict.audits.iter().map(|finding| {
        (
            "policy-audit",
            format!(
                "{} {}/{} breaks audit policy {}",
                finding.kind.as_str(),
                finding.workload.namespace,
                finding.workload.name,
                finding.policy
            ),
            "an audit policy only records; make it `action = \"deny\"` once nothing breaks it",
            finding,
        )
    });
    let mut found = false;
    for (id, title, suggestion, finding) in refused.chain(audited) {
        found = true;
        report.warnings.push(WtfFinding {
            id: id.to_string(),
            title,
            details: vec![finding.message.clone()],
            suggestion: suggestion.to_string(),
            correlated_events: Vec::new(),
            affected_resource: format!(
                "{}.{}/{}",
                finding.kind.as_str(),
                finding.workload.namespace,
                finding.workload.name
            ),
            cause: None,
            strands: Vec::new(),
        });
    }
    if !found {
        report.ok.push(WtfOk {
            id: "policies".to_string(),
            description: format!(
                "every committed app and job passes the cluster's {} policy(ies)",
                audit.policies
            ),
        });
    }
}

pub(super) fn app_matches(scope: Option<&str>, app: &str) -> bool {
    scope.is_none_or(|scope| scope == app)
}

pub(super) fn app_resource(app: &str, namespace: &str) -> String {
    format!("app.{app}/{namespace}")
}

/// Append an inherent evidence caveat to an OK description.
///
/// A caveat is not a failure, so it never becomes an unknown; it rides along
/// with the successful check it qualifies.
fn with_caveat(description: &str, caveat: Option<&str>) -> String {
    match caveat {
        Some(caveat) => format!("{description} (caveat: {caveat})"),
        None => description.to_string(),
    }
}

#[cfg(test)]
pub(super) mod tests {

    fn overrides(
        has_context: bool,
        variables: Vec<crate::relish::overrides::Variable>,
    ) -> crate::relish::overrides::ContextOverrides {
        crate::relish::overrides::ContextOverrides {
            has_context,
            variables,
        }
    }

    #[test]
    fn variables_overriding_the_context_are_a_warning_naming_each() {
        use crate::relish::overrides::Variable;
        let mut report = diagnose(&healthy_inputs());
        let warnings = report.summary.warning_count;
        check_environment(
            &mut report,
            &overrides(true, vec![Variable::Endpoint, Variable::Token]),
        );
        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "environment-overrides-context")
            .unwrap();
        assert_eq!(
            finding.title,
            "RELIABURGER_ENDPOINT and RELIABURGER_TOKEN override relish's saved context"
        );
        assert_eq!(finding.details.len(), 2);
        assert!(
            finding
                .suggestion
                .contains("unset RELIABURGER_ENDPOINT RELIABURGER_TOKEN"),
            "{}",
            finding.suggestion
        );
        assert_eq!(report.summary.warning_count, warnings + 1);
    }

    #[test]
    fn no_overriding_variable_is_an_ok_environment_row() {
        let mut report = diagnose(&healthy_inputs());
        let oks = report.summary.ok_count;
        check_environment(&mut report, &overrides(true, Vec::new()));
        assert!(report.ok.iter().any(|ok| ok.id == "environment"));
        assert_eq!(report.summary.ok_count, oks + 1);
        let mut none = diagnose(&healthy_inputs());
        check_environment(&mut none, &overrides(false, Vec::new()));
        let row = none.ok.iter().find(|ok| ok.id == "environment").unwrap();
        assert!(
            row.description.contains("no saved context"),
            "{}",
            row.description
        );
    }
    use super::*;
    use crate::council::backup::{BackupProgress, BackupStatus};
    use crate::relish::wtf::model::NodeRestart;
    use crate::relish::wtf::{
        AlertObservation, BackupObservation, CauseRelation, CertificateObservation,
        CouncilObservation, CpuThrottleObservation, DeployObservation, DiskObservation,
        ExportHoldObservation, FaultObservation, GitOpsObservation, HealthObservation,
        ImageCollectionObservation, IsolationObservation, LaunchFailureObservation, LogObservation,
        MoveFenceObservation, MoveTombstoneObservation, NodeGitOpsDifference, NodeIsolation,
        NodeObservation, OrphanRefusalObservation, OrphanVolumeObservation, RegistryObservation,
        ReplicaObservation, RestartObservation, ServiceObservation, TokenObservation, WtfCause,
    };

    pub(in crate::relish::wtf) const NOW: u64 = 2_000_000;

    /// A one-node cluster with one healthy app, `api`, and nothing wrong.
    pub(in crate::relish::wtf) fn healthy_inputs() -> WtfInputs {
        WtfInputs {
            cluster_name: "test".to_string(),
            collected_at: NOW,
            app: None,
            cluster: ClusterEvidence {
                nodes: available(vec![NodeObservation {
                    unreachable_since_unix_ms: None,
                    node_id: "node-1".to_string(),
                    membership_state: "alive".to_string(),
                    agent_reachable: true,
                }]),
                builds: available(vec![build(
                    "node-1",
                    "v0.1.1",
                    Some(COMMIT_A),
                    Some("aaaa"),
                )]),
                council: available(CouncilObservation {
                    enabled: true,
                    member_count: 1,
                    reachable_members: 1,
                    leader: Some("node-1".to_string()),
                    missing_members: Vec::new(),
                    nodes: Vec::new(),
                }),
                faults: available(Vec::new()),
                disks: available(vec![DiskObservation {
                    filesystem_id: None,
                    node_id: "node-1".to_string(),
                    storage_domains: vec!["images".to_string()],
                    used_bytes: 20,
                    total_bytes: 100,
                    used_percent: 20.0,
                }]),
                export_holds: available(Vec::new()),
                image_collection: available(Vec::new()),
                orphan_volumes: available(Vec::new()),
                move_tombstones: available(Vec::new()),
                move_fence: available(Vec::new()),
                archiving_nodes: available(vec!["node-1".to_string()]),
                certificates: available(vec![CertificateObservation {
                    certificate_kind: "node".to_string(),
                    identity: "node-1".to_string(),
                    issuer: "CN=node-ca".to_string(),
                    serial: "01".to_string(),
                    not_after: NOW + 30 * 24 * 60 * 60,
                    rotation_state: "valid".to_string(),
                    automatic_rotation: true,
                }]),
                registry: available(vec![RegistryObservation {
                    node_id: "node-1".to_string(),
                    clustered: true,
                    ready: true,
                    peer_reachable: true,
                    redundancy_possible: true,
                    under_replicated_layers: 0,
                    lost_images: Vec::new(),
                    lost_image_count: 0,
                    needs_mtls: false,
                    api_listen_mismatch: None,
                }]),
                tokens: available(vec![
                    token("admin", "admin", NOW - 10 * DAY, None),
                    token("ci", "deployer", NOW - 10 * DAY, Some(NOW + 80 * DAY)),
                ]),
                isolation: available(IsolationObservation {
                    namespaces: vec!["default".to_string()],
                    nodes: vec![NodeIsolation {
                        node_id: "node-1".to_string(),
                        enforced: false,
                    }],
                }),
                gitops: available(GitOpsObservation::default()),
                acme: available(Default::default()),
                addresses: available(Default::default()),
                policies: available(crate::policy::audit::PolicyAudit::default()),
                backups: available(vec![BackupObservation {
                    node_id: "node-1".to_string(),
                    is_council: true,
                    is_leader: true,
                    status: BackupStatus::Running(BackupProgress {
                        interval_secs: 300,
                        started_at: NOW - 10 * DAY,
                        last_success_at: Some(NOW - 60),
                        last_failure: None,
                    }),
                }]),
                job_waits: available(Vec::new()),
                cordons: available(Vec::new()),
                resilience: available(Default::default()),
                moves: available(Vec::new()),
            },
            applications: ApplicationEvidence {
                restarts: available(Vec::new()),
                deploys: available(Vec::new()),
                services: available(vec![ServiceObservation {
                    app: "api".to_string(),
                    namespace: "default".to_string(),
                    desired_replicas: 1,
                    healthy_backends: 1,
                    total_backends: 1,
                }]),
                replicas: available(vec![ReplicaObservation {
                    app: "api".to_string(),
                    namespace: "default".to_string(),
                    desired_replicas: 1,
                    placed: BTreeMap::from([("node-1".to_string(), 1)]),
                    running: BTreeMap::from([("node-1".to_string(), 1)]),
                    unanswered: Vec::new(),
                    blocked: None,
                    volume_home_problem: VolumeHomeProblem::None,
                    force_stopped_on: Vec::new(),
                    volume_held_on: Vec::new(),
                    unschedulable: None,
                    rollout_failed: None,
                    rollout_waiting_on: Vec::new(),
                    refused_sidecars: Vec::new(),
                    down_sidecars: Vec::new(),
                    crashing_sidecars: Vec::new(),
                    health: Vec::new(),
                    never_ready: Vec::new(),
                    exited: Vec::new(),
                    launch_failures: Vec::new(),
                    cpu_autoscale: None,
                    standby: None,
                    unprotected_volume: false,
                    last_rehearsal: None,
                }]),
                alerts: available(Vec::new()),
                cpu_throttling: available(Vec::new()),
                recent_logs: available(Vec::new()),
                orphan_refusals: available(Vec::new()),
                last_snapshot_failures: available(Vec::new()),
                mislabelled_homes: available(Vec::new()),
            },
        }
    }

    /// Every source unreadable, so every UNKNOWN row `wtf` can give shows.
    pub(in crate::relish::wtf) fn unknown_inputs() -> WtfInputs {
        fn gone<T>() -> Evidence<T> {
            Evidence::Unavailable {
                reason: "unreadable".to_string(),
            }
        }
        WtfInputs {
            cluster_name: "test".to_string(),
            collected_at: NOW,
            app: None,
            cluster: ClusterEvidence {
                nodes: gone(),
                builds: gone(),
                council: gone(),
                faults: gone(),
                disks: gone(),
                export_holds: gone(),
                image_collection: gone(),
                orphan_volumes: gone(),
                move_tombstones: gone(),
                move_fence: gone(),
                archiving_nodes: gone(),
                certificates: gone(),
                registry: gone(),
                tokens: gone(),
                isolation: gone(),
                gitops: gone(),
                acme: gone(),
                addresses: gone(),
                policies: gone(),
                backups: gone(),
                job_waits: gone(),
                cordons: gone(),
                resilience: gone(),
                moves: gone(),
            },
            applications: ApplicationEvidence {
                restarts: gone(),
                deploys: gone(),
                services: gone(),
                replicas: gone(),
                alerts: gone(),
                cpu_throttling: gone(),
                recent_logs: gone(),
                orphan_refusals: gone(),
                last_snapshot_failures: gone(),
                mislabelled_homes: gone(),
            },
        }
    }

    fn refused_orphan(app: &str) -> OrphanRefusalObservation {
        OrphanRefusalObservation {
            node: "node-2".to_string(),
            app: app.to_string(),
            namespace: "payments".to_string(),
            instance: format!("payments__{app}-0"),
            process_group: Some(4242),
            refusal: "it has no workload cgroup of its own to stop it by".to_string(),
            timestamp: NOW - 120,
        }
    }

    #[test]
    fn a_refused_orphan_is_critical_naming_the_node_the_reason_and_what_to_kill() {
        let mut inputs = healthy_inputs();
        inputs.applications.orphan_refusals = available(vec![refused_orphan("api")]);

        let report = diagnose(&inputs);

        let finding = report
            .critical
            .iter()
            .find(|finding| finding.id == "orphaned-workload-refused")
            .unwrap_or_else(|| panic!("no finding: {report:?}"));
        assert_eq!(finding.affected_resource, "app.api/payments");
        assert!(
            finding.title.contains("payments__api-0") && finding.title.contains("node-2"),
            "{}",
            finding.title
        );
        assert!(
            finding
                .details
                .iter()
                .any(|line| line.contains("no workload cgroup")),
            "{:?}",
            finding.details
        );
        assert!(
            finding.suggestion.contains("node-2")
                && finding.suggestion.contains("kill -TERM -- -4242")
                && finding.suggestion.contains("kill -KILL -- -4242"),
            "{}",
            finding.suggestion
        );
        assert_eq!(finding.correlated_events.len(), 1);
        assert_eq!(finding.correlated_events[0].kind, "orphaned-workload");
        assert!(
            !report.ok.iter().any(|ok| ok.id == "orphaned-workloads"),
            "{report:?}"
        );
    }

    #[test]
    fn no_refused_orphan_is_an_ok_row() {
        let report = diagnose(&healthy_inputs());

        assert!(
            report.ok.iter().any(|ok| ok.id == "orphaned-workloads"),
            "{report:?}"
        );
    }

    #[test]
    fn a_refused_orphan_without_a_process_group_still_says_what_to_find() {
        let mut inputs = healthy_inputs();
        let mut refusal = refused_orphan("api");
        refusal.process_group = None;
        inputs.applications.orphan_refusals = available(vec![refusal]);

        let report = diagnose(&inputs);

        let finding = report
            .critical
            .iter()
            .find(|finding| finding.id == "orphaned-workload-refused")
            .unwrap();
        assert!(
            finding.suggestion.contains("payments__api-0"),
            "{}",
            finding.suggestion
        );
    }

    #[test]
    fn an_app_scoped_diagnosis_shows_only_its_own_refused_orphans() {
        let mut inputs = healthy_inputs();
        inputs.app = Some("api".to_string());
        inputs.applications.orphan_refusals =
            available(vec![refused_orphan("api"), refused_orphan("worker")]);

        let report = diagnose(&inputs);

        let resources: Vec<&str> = report
            .critical
            .iter()
            .filter(|finding| finding.id == "orphaned-workload-refused")
            .map(|finding| finding.affected_resource.as_str())
            .collect();
        assert_eq!(resources, ["app.api/payments"]);
    }

    /// #3367 review: nothing else says that the only copy of what a stopped
    /// app wrote last is the volume itself.
    #[test]
    fn a_failed_last_snapshot_is_a_warning_naming_the_node_and_the_next_step() {
        let mut inputs = healthy_inputs();
        inputs.applications.last_snapshot_failures =
            available(vec![crate::relish::wtf::LastSnapshotFailureObservation {
                node: "node-2".to_string(),
                app: "db".to_string(),
                namespace: "payments".to_string(),
                error: "/data: No space left on device".to_string(),
                timestamp: NOW - 120,
            }]);

        let report = diagnose(&inputs);

        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "last-snapshot-failed")
            .unwrap_or_else(|| panic!("no finding: {report:?}"));
        assert_eq!(finding.affected_resource, "app.db/payments");
        assert!(finding.title.contains("node-2"), "{}", finding.title);
        assert!(
            finding.details.iter().any(|line| line.contains("No space")),
            "{:?}",
            finding.details
        );
        assert!(
            finding
                .suggestion
                .contains("relish snapshot create db -n payments"),
            "{}",
            finding.suggestion
        );
        inputs.app = Some("web".to_string());
        assert!(
            !diagnose(&inputs)
                .warnings
                .iter()
                .any(|finding| finding.id == "last-snapshot-failed")
        );
    }

    fn available<T>(value: T) -> Evidence<T> {
        Evidence::available(NOW, value)
    }

    /// A fault Smoker reports on `target`, injected by dana 10 minutes ago
    /// for 30.
    fn fault(id: u64, kind: FaultType, target: &str, source: Option<&str>) -> FaultObservation {
        FaultObservation {
            id,
            fault_type: kind.to_string(),
            kind,
            target: format!("{target} (reported by node-1)"),
            target_app: Some(target.to_string()),
            namespace: Some("default".to_string()),
            source_app: source.map(str::to_string),
            injected_by: "dana".to_string(),
            remaining_seconds: 20 * 60,
            started_at: Some(NOW - 10 * 60),
            duration_seconds: Some(30 * 60),
            reason: Some("game day".to_string()),
            node: None,
            nodes: Vec::new(),
        }
    }

    /// A 300 ms delay, on every caller or on `source`'s calls.
    fn delay_300ms(source: Option<&str>) -> FaultType {
        FaultType::Delay {
            delay_ns: 300_000_000,
            jitter_ns: 0,
            source_app: source.map(str::to_string),
        }
    }

    /// One instance's stored throttling over the twenty-minute lookback
    /// (#2880): `throttled` of `periods` in each minute `burning` covers,
    /// counted in minutes ago (0 is the minute `wtf` runs in), and idle
    /// otherwise, 60 periods a minute with none throttled.
    fn throttling(
        app: &str,
        instance: &str,
        periods: u64,
        throttled: u64,
        burning: std::ops::Range<u64>,
    ) -> CpuThrottleObservation {
        let now_minute = NOW - NOW % 60;
        let minutes: Vec<_> = (0..20)
            .rev()
            .map(|ago| {
                let (periods, throttled) = if burning.contains(&ago) {
                    (periods, throttled)
                } else {
                    (60, 0)
                };
                crate::bun::diagnostics::CpuThrottleMinute {
                    minute: now_minute - ago * 60,
                    periods,
                    throttled_periods: throttled,
                    throttled_seconds: throttled as f64 * 0.05,
                }
            })
            .collect();
        CpuThrottleObservation {
            app: app.to_string(),
            namespace: "default".to_string(),
            instance: instance.to_string(),
            node: "node-1".to_string(),
            periods: minutes.iter().map(|minute| minute.periods).sum(),
            throttled_periods: minutes.iter().map(|minute| minute.throttled_periods).sum(),
            throttled_seconds: minutes.iter().map(|minute| minute.throttled_seconds).sum(),
            window_seconds: 1200,
            cpu_limit_millicores: Some(250),
            minutes,
        }
    }

    /// `app`'s replicas, with a CPU autoscaler that wants `replicas` of
    /// at most `max`.
    fn autoscaled(app: &str, replicas: u32, max: u32) -> ReplicaObservation {
        ReplicaObservation {
            app: app.to_string(),
            namespace: "default".to_string(),
            desired_replicas: replicas,
            placed: BTreeMap::from([("node-1".to_string(), replicas)]),
            running: BTreeMap::from([("node-1".to_string(), replicas)]),
            unanswered: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            cpu_autoscale: Some(crate::bun::diagnostics::CpuAutoscaleEvidence { replicas, max }),
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }
    }

    fn finding_on<'a>(report: &'a WtfReport, id: &str, resource: &str) -> Option<&'a WtfFinding> {
        report
            .critical
            .iter()
            .chain(report.warnings.iter())
            .find(|finding| finding.id == id && finding.affected_resource == resource)
    }

    /// #2841: `wtf --app web` keeps the delay on web's calls to api and
    /// leaves out a kill on an unrelated app.
    #[test]
    fn a_scoped_diagnosis_keeps_the_faults_on_its_app_and_its_calls() {
        let mut inputs = healthy_inputs();
        inputs.cluster.faults = available(vec![
            fault(4, delay_300ms(Some("web")), "api", Some("web")),
            fault(5, FaultType::Kill { count: 1 }, "billing", None),
        ]);
        inputs.app = Some("web".to_string());

        let report = diagnose(&inputs);

        let active = finding_on(&report, "active-faults", "cluster").expect("active-faults");
        assert_eq!(active.details.len(), 1, "{:?}", active.details);
        assert!(active.details[0].starts_with("fault 4: delay 300ms from web"));
        assert!(finding_on(&report, "fault-on-app", "app.web/default").is_some());
        // Scope only filters: api's own finding is for `wtf --app api`.
        assert!(finding_on(&report, "fault-on-app", "app.api/default").is_none());
        assert!(
            report
                .warnings
                .iter()
                .all(|finding| !finding.title.contains("billing"))
        );
    }

    #[test]
    fn a_scoped_diagnosis_with_no_fault_on_its_app_says_so() {
        let mut inputs = healthy_inputs();
        inputs.cluster.faults = available(vec![fault(
            5,
            FaultType::Kill { count: 1 },
            "billing",
            None,
        )]);
        inputs.app = Some("web".to_string());

        let report = diagnose(&inputs);

        assert!(finding_on(&report, "active-faults", "cluster").is_none());
        assert!(
            report
                .ok
                .iter()
                .any(|ok| ok.id == "faults" && ok.description.contains("web"))
        );
    }

    /// #2841: a scoped diagnosis that can't read the faults says so,
    /// rather than reporting none.
    #[test]
    fn a_scoped_diagnosis_reports_unreadable_faults_as_unknown() {
        let mut inputs = healthy_inputs();
        inputs.cluster.faults = Evidence::Unavailable {
            reason: "node node-1: faults: timed out".to_string(),
        };
        inputs.app = Some("web".to_string());

        let report = diagnose(&inputs);

        assert!(
            report
                .unknown
                .iter()
                .any(|unknown| unknown.source == "faults" && unknown.affected_resource == "app.web")
        );
    }

    /// #2842, #2843: a delay from web to api is on both apps' findings, in
    /// one sentence with who injected it, when and for how long; the
    /// cluster warning names both apps.
    #[test]
    fn a_delay_from_web_to_api_is_on_both_apps_findings() {
        let mut inputs = healthy_inputs();
        inputs.cluster.faults =
            available(vec![fault(4, delay_300ms(Some("web")), "api", Some("web"))]);

        let report = diagnose(&inputs);

        let started = crate::relish::commands::rfc3339(NOW - 10 * 60).unwrap();
        let sentence = format!(
            "calls from web to api are delayed 300 ms by fault 4, injected by dana at {started}, \
             for 30 m (20 m left)"
        );
        for app in ["app.web/default", "app.api/default"] {
            let finding = finding_on(&report, "fault-on-app", app).expect(app);
            assert_eq!(finding.title, sentence);
            assert!(finding.suggestion.contains("relish fault clear 4"));
        }
        let active = finding_on(&report, "active-faults", "cluster").unwrap();
        assert_eq!(active.strands, ["app.api/default", "app.web/default"]);
        assert!(active.details[0].contains("namespace default"));
        assert!(active.details[0].contains(&started));
        // The reason is the injector's text: it stays in the evidence.
        assert!(!active.details[0].contains("game day"));
    }

    /// #2842: a kill on api is the cause of api's crash loop, which says
    /// which fault, and ranks after it.
    #[test]
    fn a_kill_on_api_is_the_cause_of_its_crash_loop() {
        let mut inputs = healthy_inputs();
        inputs.cluster.faults =
            available(vec![fault(6, FaultType::Kill { count: 1 }, "api", None)]);
        inputs.applications.restarts = available(vec![
            restart(NOW - 300),
            restart(NOW - 200),
            restart(NOW - 100),
        ]);

        let report = diagnose(&inputs);

        let crashloop = finding_on(&report, "crashloop", "app.api/default").expect("crashloop");
        let cause = crashloop.cause.as_ref().expect("a cause");
        assert_eq!(cause.id, "fault-on-app");
        assert_eq!(cause.affected_resource, "app.api/default");
        assert_eq!(
            cause.relation,
            crate::relish::wtf::model::CauseRelation::Fault
        );
        assert!(
            crashloop.details.iter().any(|detail| detail
                .starts_with("caused by a fault: api's instances were killed by fault 6")),
            "{:?}",
            crashloop.details
        );
    }

    /// A fault as the cluster lists it, built from its rule so its type
    /// travels as data, with display text a person might have reworded
    /// (#2353).
    fn reworded(id: u64, fault_type: FaultType, target: &str, text: &str) -> FaultObservation {
        let mut rule = crate::smoker::types::FaultRule::new(
            crate::smoker::types::FaultId(id),
            fault_type,
            target.to_string(),
            std::time::Duration::from_secs(30 * 60),
            "dana".to_string(),
        );
        rule.namespace = Some("default".to_string());
        let mut summary = crate::smoker::types::FaultSummary::from(&rule);
        summary.fault_type = text.to_string();
        summary.nodes = vec!["node-1".to_string()];
        super::super::collect::fault_observation(summary)
    }

    /// #2353: `wtf` reads what a fault does, and the caller it's limited
    /// to, from the fault's type as data. Rewording the display text
    /// changes neither the sentence nor the cause it names.
    #[test]
    fn rewording_a_faults_display_text_does_not_change_the_diagnosis() {
        let mut inputs = healthy_inputs();
        inputs.cluster.faults = available(vec![
            reworded(
                4,
                FaultType::Delay {
                    delay_ns: 300_000_000,
                    jitter_ns: 0,
                    source_app: Some("web".to_string()),
                },
                "api",
                "slowdown of three tenths of a second",
            ),
            reworded(6, FaultType::Kill { count: 1 }, "billing", "terminated"),
        ]);
        let billing_restart = |timestamp| RestartObservation {
            app: "billing".to_string(),
            instance: Some("billing-0".to_string()),
            ..restart(timestamp)
        };
        inputs.applications.restarts = available(vec![
            billing_restart(NOW - 300),
            billing_restart(NOW - 200),
            billing_restart(NOW - 100),
        ]);

        let report = diagnose(&inputs);

        for app in ["app.web/default", "app.api/default"] {
            let finding = finding_on(&report, "fault-on-app", app).expect(app);
            assert!(
                finding
                    .title
                    .starts_with("calls from web to api are delayed 300 ms by fault 4"),
                "{}",
                finding.title
            );
        }
        let crashloop = finding_on(&report, "crashloop", "app.billing/default").expect("crashloop");
        assert_eq!(
            crashloop.cause.as_ref().expect("a cause").id,
            "fault-on-app"
        );
        assert!(
            crashloop.details.iter().any(|detail| detail
                .starts_with("caused by a fault: billing's instances were killed by fault 6")),
            "{:?}",
            crashloop.details
        );
    }

    /// A delay doesn't make an app unschedulable: a finding the fault
    /// can't explain keeps no cause.
    #[test]
    fn a_fault_names_no_cause_it_cant_explain() {
        let mut inputs = healthy_inputs();
        inputs.cluster.faults = available(vec![fault(4, delay_300ms(None), "api", None)]);
        let mut report = diagnose(&inputs);
        report.warnings.push(WtfFinding {
            id: "unschedulable".to_string(),
            title: "api can't be placed".to_string(),
            details: Vec::new(),
            suggestion: String::new(),
            correlated_events: Vec::new(),
            affected_resource: "app.api/default".to_string(),
            cause: None,
            strands: Vec::new(),
        });

        super::super::causes::relate_to_faults(&inputs, &mut report);

        let unschedulable = finding_on(&report, "unschedulable", "app.api/default").unwrap();
        assert!(unschedulable.cause.is_none());
    }

    /// The nineteen whole minutes of the twenty-minute lookback ending at
    /// [`NOW`], oldest first, each at `rate_and_latency(index)` requests a
    /// second and seconds per request, as `relish wtf` reads them: one
    /// instance's latency histogram (#2849).
    fn latency_minutes(rate_and_latency: impl Fn(u64) -> (f64, f64)) -> Vec<LoadMinute> {
        let now_minute = NOW - NOW % 60;
        (0..19)
            .map(|index| {
                let (rate, latency) = rate_and_latency(index);
                let mut minute = crate::mayo::load::tests::minute_at(0, rate, latency);
                minute.minute = now_minute - (19 - index) * 60;
                minute
            })
            .collect()
    }

    fn latency_observation(app: &str, metric: &str, minutes: &[LoadMinute]) -> LatencyObservation {
        let bounds = minutes[0]
            .buckets
            .iter()
            .map(|bucket| {
                if bucket.upper_bound.is_infinite() {
                    "+Inf".to_string()
                } else {
                    bucket.upper_bound.to_string()
                }
            })
            .collect();
        LatencyObservation {
            app: app.to_string(),
            namespace: "default".to_string(),
            instance: format!("{app}-0"),
            node: "node-1".to_string(),
            metric: metric.to_string(),
            bounds,
            minutes: minutes
                .iter()
                .map(|minute| crate::bun::diagnostics::LatencyMinute {
                    minute: minute.minute,
                    counts: minute.buckets.iter().map(|bucket| bucket.count).collect(),
                })
                .collect(),
        }
    }

    /// A ramp from 10 to 100 req/s, 5 more each minute.
    fn ramp(index: u64) -> f64 {
        10.0 + 5.0 * index as f64
    }

    /// #2849: 20 ms up to 80 req/s, 800 ms past it: the busiest band's p99
    /// is forty times the quieter half's, far more than the load rose.
    #[test]
    fn a_p99_that_takes_off_at_the_busiest_rates_is_a_knee() {
        let minutes = latency_minutes(|index| {
            let rate = ramp(index);
            (rate, if rate >= 80.0 { 0.8 } else { 0.02 })
        });
        let knee = latency_knee(&minutes, 0.1).expect("a knee");
        assert_eq!(
            (knee.top_low, knee.top_high, knee.top_minutes),
            (85.0, 100.0, 4)
        );
        assert_eq!(knee.base_rate, 30.0);
        assert!(knee.top_p99 > 0.9 && knee.base_p99 < 0.025, "{knee:?}");
    }

    /// Latency that grows in step with load, 3 ms per req/s, is a trend
    /// to plan capacity by, not a knee.
    #[test]
    fn latency_growing_in_step_with_load_is_no_knee() {
        let minutes = latency_minutes(|index| {
            let rate = ramp(index);
            (rate, rate * 0.003)
        });
        assert_eq!(latency_knee(&minutes, 0.1), None);
    }

    /// A steady load has one rate band: whatever p99 does, load didn't
    /// drive it.
    #[test]
    fn a_steady_load_has_no_knee_however_slow() {
        let minutes = latency_minutes(|_| (50.0, 0.8));
        assert_eq!(latency_knee(&minutes, 0.1), None);
    }

    /// Two slow minutes at the peak are a blip; the busiest band must hold
    /// three.
    #[test]
    fn a_short_slow_peak_is_no_knee() {
        let minutes = latency_minutes(|index| {
            if index >= 17 {
                (100.0, 0.8)
            } else {
                (20.0, 0.02)
            }
        });
        assert_eq!(latency_knee(&minutes, 0.1), None);
        let held = latency_minutes(|index| {
            if index >= 16 {
                (100.0, 0.8)
            } else {
                (20.0, 0.02)
            }
        });
        assert!(latency_knee(&held, 0.1).is_some());
    }

    /// A tenfold rise that stays under the floor no user notices; slow at
    /// the quiet end and fast at the busy end is no knee either.
    #[test]
    fn a_knee_must_be_slow_enough_to_notice_and_at_the_busy_end() {
        let fast = latency_minutes(|index| {
            let rate = ramp(index);
            (rate, if rate >= 80.0 { 0.04 } else { 0.004 })
        });
        assert_eq!(latency_knee(&fast, 0.1), None);
        let inverted = latency_minutes(|index| {
            let rate = ramp(index);
            (rate, if rate >= 80.0 { 0.02 } else { 0.8 })
        });
        assert_eq!(latency_knee(&inverted, 0.1), None);
    }

    #[test]
    fn the_floor_follows_the_histograms_unit() {
        assert_eq!(latency_floor("http_request_duration_seconds"), Some(0.1));
        assert_eq!(latency_floor("rpc_latency_milliseconds"), Some(100.0));
        assert_eq!(latency_floor("job_task_duration_ms"), Some(100.0));
        assert_eq!(latency_floor("queue_latency"), None);
    }

    /// #2849: the knee is a warning on the app that names the rate it
    /// happens at, both p99s, every band, and where to look.
    #[test]
    fn a_knee_is_a_warning_naming_the_rate_and_both_p99s() {
        let inputs = healthy_inputs();
        let minutes = latency_minutes(|index| {
            let rate = ramp(index);
            (rate, if rate >= 80.0 { 0.8 } else { 0.02 })
        });
        // Two instances share the load and the histogram.
        let halves: Vec<LoadMinute> = minutes
            .iter()
            .map(|minute| LoadMinute {
                minute: minute.minute,
                buckets: minute
                    .buckets
                    .iter()
                    .map(|bucket| crate::mayo::series::Bucket {
                        upper_bound: bucket.upper_bound,
                        count: bucket.count / 2.0,
                    })
                    .collect(),
            })
            .collect();
        let mut second = latency_observation("web", "http_request_duration_seconds", &halves);
        second.instance = "web-1".to_string();
        let latency = available(vec![
            latency_observation("web", "http_request_duration_seconds", &halves),
            second,
            latency_observation(
                "api",
                "http_request_duration_seconds",
                &latency_minutes(|_| (50.0, 0.02)),
            ),
        ]);
        let mut report = diagnose(&inputs);
        check_latency(&mut report, &inputs, &latency);

        let finding = finding_on(&report, "latency-knee", "app.web/default").expect("finding");
        assert_eq!(
            finding.title,
            "web p99 rose to 995.0ms at 85.00 req/s and up, 40x its 24.9ms at 30.00 req/s"
        );
        assert!(
            finding.details[0].starts_with(
                "http_request_duration_seconds over the last 20 m: 4 whole minutes at \
                 85.00-100 req/s had p99 995.0ms"
            ),
            "{:?}",
            finding.details
        );
        assert!(
            finding.suggestion.contains("relish metrics web --by-load"),
            "{}",
            finding.suggestion
        );
        assert!(finding_on(&report, "latency-knee", "app.api/default").is_none());
        assert!(!report.ok.iter().any(|ok| ok.id == "latency"));
        assert_eq!(report.summary.warning_count, report.warnings.len());
    }

    /// Without a knee it's an OK row; with no latency histogram it's no
    /// row at all; unreadable histograms are UNKNOWN.
    #[test]
    fn latency_without_a_knee_is_ok_and_unread_latency_is_unknown() {
        let inputs = healthy_inputs();
        let mut report = diagnose(&inputs);
        let flat = latency_observation(
            "web",
            "http_request_duration_seconds",
            &latency_minutes(|_| (50.0, 0.02)),
        );
        check_latency(&mut report, &inputs, &available(vec![flat]));
        let ok = report
            .ok
            .iter()
            .find(|ok| ok.id == "latency")
            .expect("OK row");
        assert!(
            ok.description.contains("(1 with a latency histogram)"),
            "{}",
            ok.description
        );

        let mut report = diagnose(&inputs);
        check_latency(&mut report, &inputs, &available(Vec::new()));
        assert!(!report.ok.iter().any(|ok| ok.id == "latency"));

        let mut report = diagnose(&inputs);
        check_latency(
            &mut report,
            &inputs,
            &Evidence::Unavailable {
                reason: "node node-1: timed out".to_string(),
            },
        );
        assert!(report.unknown.iter().any(|item| item.source == "latency"));
    }

    /// #2847, #2880: 38% of the last five minutes' periods throttled,
    /// held for fifteen, is a warning that names the rate, the hold and
    /// the limit.
    #[test]
    fn an_app_throttled_in_38_percent_of_its_periods_is_a_warning() {
        let mut inputs = healthy_inputs();
        inputs.applications.cpu_throttling = available(vec![
            throttling("web", "web-0", 1000, 500, 0..20),
            throttling("web", "web-1", 1000, 260, 0..20),
        ]);

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "cpu-throttling", "app.web/default").expect("finding");
        assert!(
            report
                .warnings
                .iter()
                .any(|item| item.id == "cpu-throttling")
        );
        assert_eq!(
            finding.title,
            "web throttled 38% of periods in the last 5 m, 25% or more for 15 m; CPU limit 250m"
        );
        assert!(
            finding.details[0].starts_with("instance web-0 on node-1: 50% of 5000 periods"),
            "{:?}",
            finding.details
        );
        assert!(finding.suggestion.contains("raise its CPU limit"));
        assert!(finding.suggestion.contains("add replicas"));
        assert!(
            finding
                .suggestion
                .contains("relish metrics web --name process_cpu_throttled_percent")
        );
    }

    /// #2880: throttling is a latency signal, not an outage, so even every
    /// period throttled for the whole lookback is a warning, never
    /// critical.
    #[test]
    fn throttling_is_never_critical() {
        let mut inputs = healthy_inputs();
        inputs.applications.cpu_throttling =
            available(vec![throttling("web", "web-0", 600, 600, 0..20)]);

        let report = diagnose(&inputs);

        assert!(finding_on(&report, "cpu-throttling", "app.web/default").is_some());
        assert!(
            report
                .critical
                .iter()
                .all(|item| item.id != "cpu-throttling")
        );
    }

    /// #2880: a four-minute burn at the limit, like the soak's autoscale
    /// fixture's, raises nothing: it hasn't held for fifteen minutes.
    #[test]
    fn a_four_minute_burn_at_the_limit_raises_nothing() {
        let mut inputs = healthy_inputs();
        inputs.applications.cpu_throttling =
            available(vec![throttling("web", "web-0", 600, 600, 0..4)]);

        let report = diagnose(&inputs);

        assert!(finding_on(&report, "cpu-throttling", "app.web/default").is_none());
        assert!(report.ok.iter().any(|ok| ok.id == "cpu-throttling"));
    }

    /// #2880: fifteen minutes of sustained throttling raises a warning,
    /// and fourteen don't.
    #[test]
    fn fifteen_minutes_of_sustained_throttling_raises_a_warning() {
        let mut inputs = healthy_inputs();
        inputs.applications.cpu_throttling =
            available(vec![throttling("web", "web-0", 600, 600, 0..15)]);
        let report = diagnose(&inputs);
        assert!(
            report
                .warnings
                .iter()
                .any(|item| item.id == "cpu-throttling")
        );

        inputs.applications.cpu_throttling =
            available(vec![throttling("web", "web-0", 600, 600, 0..14)]);
        let report = diagnose(&inputs);
        assert!(finding_on(&report, "cpu-throttling", "app.web/default").is_none());
    }

    /// #2880: the episode clears within one five-minute window of the
    /// throttling stopping, not ten minutes later.
    #[test]
    fn the_finding_clears_within_one_window_after_throttling_stops() {
        let mut inputs = healthy_inputs();
        // Stopped a minute ago: the last five minutes still throttle.
        inputs.applications.cpu_throttling =
            available(vec![throttling("web", "web-0", 600, 600, 1..20)]);
        let report = diagnose(&inputs);
        assert!(finding_on(&report, "cpu-throttling", "app.web/default").is_some());

        // Stopped five minutes ago: the window holds none of it.
        inputs.applications.cpu_throttling =
            available(vec![throttling("web", "web-0", 600, 600, 5..20)]);
        let report = diagnose(&inputs);
        assert!(finding_on(&report, "cpu-throttling", "app.web/default").is_none());
    }

    /// #2880: while a CPU autoscaler on the app is below its max, adding
    /// replicas is the intended answer: the throttling is informational,
    /// an OK row that says so, not a finding. At its max it's a warning
    /// again, and says the autoscaler can't add more.
    #[test]
    fn an_app_with_autoscaling_headroom_is_informational() {
        let mut inputs = healthy_inputs();
        inputs.applications.replicas = available(vec![autoscaled("web", 1, 3)]);
        inputs.applications.cpu_throttling =
            available(vec![throttling("web", "web-0", 600, 600, 0..20)]);

        let report = diagnose(&inputs);

        assert!(finding_on(&report, "cpu-throttling", "app.web/default").is_none());
        let ok = report
            .ok
            .iter()
            .find(|ok| ok.id == "cpu-throttling")
            .expect("ok row");
        assert!(
            ok.description.contains(
                "web throttled 100% of periods while its CPU autoscaler has room (1 of 3 replicas)"
            ),
            "{}",
            ok.description
        );

        inputs.applications.replicas = available(vec![autoscaled("web", 3, 3)]);
        let report = diagnose(&inputs);
        let finding = finding_on(&report, "cpu-throttling", "app.web/default").expect("finding");
        assert!(
            finding
                .details
                .iter()
                .any(|detail| detail == "its CPU autoscaler is at its max of 3 replicas"),
            "{:?}",
            finding.details
        );
    }

    /// #2895: an autoscaled app is judged against the autoscaler's count,
    /// which the leader now reports as its desired replicas. At 3 of a
    /// target of 3, with a spec that says 1, nothing is wrong.
    #[test]
    fn an_autoscaled_app_at_its_target_raises_no_replica_finding() {
        let mut inputs = healthy_inputs();
        inputs.applications.replicas = available(vec![autoscaled("web", 3, 3)]);

        let report = diagnose(&inputs);

        assert!(
            report
                .critical
                .iter()
                .chain(&report.warnings)
                .all(|finding| finding.affected_resource != "app.web/default"),
            "{report:?}"
        );
    }

    /// #2895: with the autoscaler's target at 3 and one replica running,
    /// the app is under-replicated.
    #[test]
    fn an_autoscaled_app_below_its_target_is_under_replicated() {
        let mut inputs = healthy_inputs();
        let mut web = autoscaled("web", 3, 3);
        web.running = BTreeMap::from([("node-1".to_string(), 1)]);
        inputs.applications.replicas = available(vec![web]);

        let report = diagnose(&inputs);

        assert!(
            finding_on(&report, "under-replicated", "app.web/default").is_some(),
            "{report:?}"
        );
    }

    /// Under the warning share, or with too few periods to judge, there's
    /// no finding.
    #[test]
    fn light_or_brief_throttling_is_no_finding() {
        let mut inputs = healthy_inputs();
        inputs.applications.cpu_throttling = available(vec![
            throttling("web", "web-0", 1000, 240, 0..20),
            throttling("batch", "batch-0", 10, 10, 0..20),
        ]);
        // The batch app is idle between, too: no periods at all.
        if let Evidence::Available { value, .. } = &mut inputs.applications.cpu_throttling {
            for minute in &mut value[1].minutes {
                if minute.throttled_periods == 0 {
                    minute.periods = 0;
                }
            }
        }

        let report = diagnose(&inputs);

        assert!(finding_on(&report, "cpu-throttling", "app.web/default").is_none());
        assert!(finding_on(&report, "cpu-throttling", "app.batch/default").is_none());
        assert!(report.ok.iter().any(|ok| ok.id == "cpu-throttling"));
    }

    /// A CPU stress fault explains the throttling it causes.
    #[test]
    fn a_cpu_stress_fault_is_the_cause_of_the_throttling() {
        let mut inputs = healthy_inputs();
        inputs.cluster.faults = available(vec![fault(
            8,
            FaultType::CpuStress {
                percentage: 90,
                cores: None,
            },
            "api",
            None,
        )]);
        inputs.applications.cpu_throttling =
            available(vec![throttling("api", "api-0", 1000, 700, 0..20)]);

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "cpu-throttling", "app.api/default").unwrap();
        assert_eq!(finding.cause.as_ref().unwrap().id, "fault-on-app");
    }

    const DAY: u64 = 24 * 60 * 60;

    fn token(name: &str, role: &str, created_at: u64, expires_at: Option<u64>) -> TokenObservation {
        TokenObservation {
            name: name.to_string(),
            role: role.to_string(),
            kind: crate::sesame::types::TokenKind::Human,
            created_at,
            expires_at,
        }
    }

    fn warning_ids(report: &WtfReport) -> Vec<(&str, &str)> {
        report
            .warnings
            .iter()
            .map(|finding| (finding.id.as_str(), finding.affected_resource.as_str()))
            .collect()
    }

    #[test]
    fn healthy_tokens_are_ok() {
        let report = diagnose(&healthy_inputs());
        assert!(report.ok.iter().any(|ok| ok.id == "tokens"), "{report:?}");
        assert!(warning_ids(&report).is_empty(), "{report:?}");
    }

    #[test]
    fn a_token_expiring_within_fourteen_days_is_a_warning() {
        let mut inputs = healthy_inputs();
        inputs.cluster.tokens = available(vec![
            token("admin", "admin", NOW - DAY, None),
            token("ci", "deployer", 0, Some(NOW + 3 * DAY)),
            token("edge", "read-only", NOW - DAY, Some(NOW + 14 * DAY)),
            token("later", "read-only", NOW - DAY, Some(NOW + 15 * DAY)),
            token("gone", "read-only", 0, Some(NOW - 60)),
        ]);
        let report = diagnose(&inputs);
        assert_eq!(
            warning_ids(&report),
            [
                ("token-expired", "token.gone"),
                ("token-expiring", "token.ci"),
                ("token-expiring", "token.edge"),
            ]
        );
        assert!(!report.ok.iter().any(|ok| ok.id == "tokens"));
    }

    /// `relish mcp` makes day-long tokens and renews them itself: not a
    /// `[token-expiring]` per token (#1763 review).
    #[test]
    fn the_tokens_relish_mcp_makes_are_not_expiry_warnings() {
        let mut inputs = healthy_inputs();
        inputs.cluster.tokens = available(vec![
            token(
                "relish-mcp-1-42",
                "read-only",
                NOW - 3_600,
                Some(NOW + DAY - 3_600),
            ),
            token(
                "relish-mcp-2-43",
                "read-only",
                NOW - 2 * DAY,
                Some(NOW - 60),
            ),
            token("agent", "read-only", NOW - 3_600, Some(NOW + DAY - 3_600)),
        ]);
        let report = diagnose(&inputs);
        assert_eq!(warning_ids(&report), [("token-expiring", "token.agent")]);
    }

    /// An agent token lives an hour or a day by design, so it's "expiring
    /// soon" from the moment it's made: not a warning (#2557, gap 8).
    #[test]
    fn agent_tokens_are_not_expiry_warnings() {
        let mut inputs = healthy_inputs();
        let mut agent = token("burger-agent", "deployer", NOW - 60, Some(NOW + 3_540));
        agent.kind = crate::sesame::types::TokenKind::Agent;
        inputs.cluster.tokens = available(vec![
            agent,
            token("person", "read-only", NOW - 60, Some(NOW + 3_540)),
        ]);
        let report = diagnose(&inputs);
        assert_eq!(warning_ids(&report), [("token-expiring", "token.person")]);
    }

    #[test]
    fn an_admin_token_older_than_ninety_days_without_an_expiry_is_a_warning() {
        let mut inputs = healthy_inputs();
        // Late enough for a 91-day-old token; only token findings matter here.
        let now = 100 * DAY;
        inputs.collected_at = now;
        // The healthy fixture's last backup would look stale this late.
        inputs.cluster.backups = available(Vec::new());
        inputs.cluster.tokens = available(vec![
            token("old-root", "admin", now - 91 * DAY, None),
            token("young-root", "admin", now - 89 * DAY, None),
            // Not exempt from expiry, so its age is not the problem.
            token("old-ci", "deployer", now - 91 * DAY, None),
        ]);
        let report = diagnose(&inputs);
        assert_eq!(
            warning_ids(&report),
            [("admin-token-old", "token.old-root")]
        );
        assert!(
            report.warnings[0]
                .suggestion
                .contains("relish token rotate old-root"),
            "{:?}",
            report.warnings[0]
        );
    }

    fn backup_running(last_success_at: Option<u64>) -> BackupStatus {
        BackupStatus::Running(BackupProgress {
            interval_secs: 300,
            started_at: NOW - 10 * DAY,
            last_success_at,
            last_failure: None,
        })
    }

    fn backup(
        node_id: &str,
        is_council: bool,
        is_leader: bool,
        status: BackupStatus,
    ) -> BackupObservation {
        BackupObservation {
            node_id: node_id.to_string(),
            is_council,
            is_leader,
            status,
        }
    }

    fn critical_ids(report: &WtfReport) -> Vec<(&str, &str)> {
        report
            .critical
            .iter()
            .map(|finding| (finding.id.as_str(), finding.affected_resource.as_str()))
            .collect()
    }

    #[test]
    fn healthy_backups_are_ok() {
        let report = diagnose(&healthy_inputs());
        assert!(report.ok.iter().any(|ok| ok.id == "backups"), "{report:?}");
    }

    /// #2016: configured, but no master key or a bad URL: nothing exports.
    #[test]
    fn a_configured_but_disabled_backup_is_critical() {
        let mut inputs = healthy_inputs();
        inputs.cluster.backups = available(vec![backup(
            "node-1",
            true,
            true,
            BackupStatus::Disabled {
                reason: "no master key on this node".to_string(),
            },
        )]);
        let report = diagnose(&inputs);
        assert_eq!(critical_ids(&report), [("backup-disabled", "node.node-1")]);
        assert!(report.critical[0].details[0].contains("no master key"));
        assert!(!report.ok.iter().any(|ok| ok.id == "backups"));
    }

    /// A fresh cluster, the appliance included, has no backups configured:
    /// an OK row that says so, not a warning (#2016 review).
    #[test]
    fn a_cluster_without_backups_is_ok_with_a_caveat() {
        let mut inputs = healthy_inputs();
        inputs.cluster.backups = available(vec![
            backup("node-1", true, true, BackupStatus::NotConfigured),
            backup("node-2", true, false, BackupStatus::NotConfigured),
        ]);
        let report = diagnose(&inputs);
        assert!(warning_ids(&report).is_empty(), "{report:?}");
        let row = report
            .ok
            .iter()
            .find(|ok| ok.id == "backups")
            .expect("a backups row");
        assert!(row.description.contains("aren't configured"), "{row:?}");
        assert!(row.description.contains("manual 12"), "{row:?}");
    }

    /// With no leader observed, nobody knows whether backups are exported:
    /// no OK row claiming the leader is exporting them.
    #[test]
    fn no_observed_leader_gives_no_backups_ok_row() {
        let mut inputs = healthy_inputs();
        inputs.cluster.backups = available(vec![backup(
            "node-1",
            true,
            false,
            backup_running(Some(NOW - 60)),
        )]);
        let report = diagnose(&inputs);
        assert!(!report.ok.iter().any(|ok| ok.id == "backups"), "{report:?}");
    }

    /// The configured voters lead, but the leader lacks it: as leader it
    /// exports nothing.
    #[test]
    fn a_leader_without_backups_is_warned_when_other_voters_have_them() {
        let mut inputs = healthy_inputs();
        inputs.cluster.backups = available(vec![
            backup("node-1", true, true, BackupStatus::NotConfigured),
            backup("node-2", true, false, backup_running(Some(NOW - 60))),
        ]);
        let report = diagnose(&inputs);
        assert_eq!(
            warning_ids(&report),
            [("backup-not-configured", "node.node-1")]
        );
    }

    /// A voter without `[cluster.backup]` exports nothing once it leads.
    #[test]
    fn a_council_member_without_backups_is_warned_when_others_have_them() {
        let mut inputs = healthy_inputs();
        inputs.cluster.backups = available(vec![
            backup("node-1", true, true, backup_running(Some(NOW - 60))),
            backup("node-2", true, false, BackupStatus::NotConfigured),
            backup("worker", false, false, BackupStatus::NotConfigured),
        ]);
        let report = diagnose(&inputs);
        assert_eq!(
            warning_ids(&report),
            [("backup-not-configured", "node.node-2")]
        );
    }

    /// #2016: a store that refuses the export.
    #[test]
    fn a_failing_export_on_the_leader_is_warned() {
        let mut inputs = healthy_inputs();
        let mut status = backup_running(Some(NOW - 600));
        status.record_export(
            &Err(crate::council::backup::BackupError::ObjectStore(
                "access denied".to_string(),
            )),
            NOW - 60,
        );
        inputs.cluster.backups = available(vec![backup("node-1", true, true, status)]);
        let report = diagnose(&inputs);
        assert_eq!(warning_ids(&report), [("backup-failing", "cluster")]);
        assert!(
            report.warnings[0]
                .details
                .iter()
                .any(|detail| detail.contains("access denied")),
            "{report:?}"
        );
    }

    #[test]
    fn no_export_for_several_intervals_is_warned() {
        let mut inputs = healthy_inputs();
        let stale = NOW - BACKUP_STALE_INTERVALS * 300 - 1;
        inputs.cluster.backups = available(vec![
            backup("node-1", true, true, backup_running(None)),
            backup("node-2", true, false, backup_running(Some(stale))),
        ]);
        let report = diagnose(&inputs);
        assert_eq!(warning_ids(&report), [("backup-failing", "cluster")]);

        // A fresh export by any node, the former leader say, is enough.
        inputs.cluster.backups = available(vec![
            backup("node-1", true, true, backup_running(None)),
            backup("node-2", true, false, backup_running(Some(NOW - 60))),
        ]);
        assert!(warning_ids(&diagnose(&inputs)).is_empty());
    }

    /// A leader that only just started hasn't had time to export.
    #[test]
    fn a_new_loop_is_not_stale() {
        let mut inputs = healthy_inputs();
        inputs.cluster.backups = available(vec![backup(
            "node-1",
            true,
            true,
            BackupStatus::Running(BackupProgress {
                interval_secs: 300,
                started_at: NOW - 300,
                last_success_at: None,
                last_failure: None,
            }),
        )]);
        let report = diagnose(&inputs);
        assert!(warning_ids(&report).is_empty(), "{report:?}");
        assert!(report.ok.iter().any(|ok| ok.id == "backups"));
    }

    #[test]
    fn unreadable_token_evidence_is_unknown_not_ok() {
        let mut inputs = healthy_inputs();
        inputs.cluster.tokens = Evidence::Unavailable {
            reason: "token list: 403".to_string(),
        };
        let report = diagnose(&inputs);
        assert!(
            report
                .unknown
                .iter()
                .any(|unknown| unknown.source == "tokens")
        );
        assert!(!report.ok.iter().any(|ok| ok.id == "tokens"));
    }

    #[test]
    fn expired_certificates_are_critical_even_with_a_stale_valid_rotation_label() {
        for automatic_rotation in [false, true] {
            let mut inputs = healthy_inputs();
            inputs.cluster.certificates = available(vec![CertificateObservation {
                certificate_kind: "workload".into(),
                identity: "api".into(),
                issuer: "workload-ca".into(),
                serial: "01".into(),
                not_after: NOW,
                rotation_state: "valid".into(),
                automatic_rotation,
            }]);
            let report = diagnose(&inputs);
            assert!(
                report
                    .critical
                    .iter()
                    .any(|finding| finding.id == "cert-expired")
            );
            assert!(!report.ok.iter().any(|finding| finding.id == "certificates"));
        }
    }

    #[test]
    fn healthy_short_lived_certificates_do_not_claim_fourteen_days_of_validity() {
        let mut inputs = healthy_inputs();
        inputs.cluster.certificates = available(vec![CertificateObservation {
            certificate_kind: "workload".into(),
            identity: "api".into(),
            issuer: "workload-ca".into(),
            serial: "01".into(),
            not_after: NOW + 90,
            rotation_state: "valid".into(),
            automatic_rotation: true,
        }]);
        let report = diagnose(&inputs);
        assert!(report.critical.is_empty());
        assert!(report.warnings.is_empty());
        let evidence = report
            .ok
            .iter()
            .find(|finding| finding.id == "certificates")
            .unwrap();
        assert!(!evidence.description.contains("14 days"));
    }

    #[test]
    fn healthy_evidence_produces_only_ok_results() {
        let report = diagnose(&healthy_inputs());

        assert!(report.critical.is_empty());
        assert!(report.warnings.is_empty());
        assert!(report.unknown.is_empty());
        assert_eq!(report.node_count, 1);
        assert_eq!(report.summary.ok_count, report.ok.len());
        assert!(report.ok.iter().any(|ok| ok.id == "nodes"));
    }

    /// #2524: a node whose image collection is refused never removes an
    /// unpacked image; only Bun's log said so.
    #[test]
    fn a_refused_image_collection_is_a_warning_naming_the_node() {
        let mut inputs = healthy_inputs();
        inputs.cluster.image_collection = available(vec![ImageCollectionObservation {
            node_id: "node-1".to_string(),
            problem: crate::grill::image::CollectionProblem::Refused,
            since: NOW - 120,
            unpacked_bytes: 3 << 30,
        }]);

        let report = diagnose(&inputs);

        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "image-collection-failing")
            .expect("an image-collection-failing warning");
        assert_eq!(finding.affected_resource, "node.node-1");
        assert!(finding.title.contains("is refused"), "{}", finding.title);
        assert!(
            finding.details[0].contains("120 s"),
            "{:?}",
            finding.details
        );
        assert!(
            finding.details[1].contains(&(3u64 << 30).to_string()),
            "{:?}",
            finding.details
        );
    }

    /// Review of #3322 (LOW): a volume a move or a failover still owes its
    /// node a copy of keeps the app from starting there, so it's critical,
    /// and names the move to follow.
    #[test]
    fn a_volume_owed_a_moved_copy_is_critical_and_names_the_move() {
        let mut inputs = healthy_inputs();
        inputs.cluster.orphan_volumes = available(vec![OrphanVolumeObservation {
            node_id: "node-2".to_string(),
            namespace: "prod".to_string(),
            app: "db".to_string(),
            path: "/data".to_string(),
            disk_bytes: 0,
            reason: "waits for move m4's copy".to_string(),
            removing: false,
            owed_copy: Some("m4".to_string()),
        }]);

        let report = diagnose(&inputs);

        let finding = report
            .critical
            .iter()
            .find(|finding| finding.id == "volume-owed-copy")
            .expect("a volume-owed-copy finding");
        assert_eq!(finding.affected_resource, "app.db/prod");
        assert!(
            finding.title.contains("/data of prod/db") && finding.title.contains("node-2"),
            "{}",
            finding.title
        );
        assert!(
            finding.suggestion.contains("relish move status m4"),
            "{}",
            finding.suggestion
        );
        assert!(
            !report
                .warnings
                .iter()
                .any(|finding| finding.id == "volume-orphaned"),
            "not an orphan"
        );
    }

    /// #2121: a volume no app claims holds its disk until someone removes
    /// it; wtf names it, its size and its node, and the exact command.
    #[test]
    fn a_volume_no_app_claims_is_a_warning_with_its_size_node_and_command() {
        let mut inputs = healthy_inputs();
        inputs.cluster.orphan_volumes = available(vec![OrphanVolumeObservation {
            node_id: "node-2".to_string(),
            namespace: "prod".to_string(),
            app: "db".to_string(),
            path: "/data".to_string(),
            disk_bytes: 3 << 30,
            reason: "prod/db was deleted".to_string(),
            removing: false,
            owed_copy: None,
        }]);

        let report = diagnose(&inputs);

        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "volume-orphaned")
            .expect("a volume-orphaned warning");
        assert_eq!(finding.affected_resource, "node.node-2");
        assert!(
            finding.title.contains("/data of prod/db on node node-2")
                && finding.title.contains("3.0 GiB"),
            "{}",
            finding.title
        );
        assert_eq!(finding.details[0], "prod/db was deleted");
        assert!(
            finding.details[1].contains(&(3u64 << 30).to_string()),
            "{:?}",
            finding.details
        );
        assert!(
            finding
                .suggestion
                .contains("relish volumes delete db /data -n prod --node node-2"),
            "{}",
            finding.suggestion
        );
    }

    /// #3099 review F1: a node whose move fence blocks it is named, critical
    /// when the fence can't be read, a warning while it skips stale answers.
    #[test]
    fn a_node_whose_move_fence_blocks_it_is_named() {
        let mut inputs = healthy_inputs();
        inputs.cluster.move_fence = available(vec![
            MoveFenceObservation {
                node_id: "node-1".to_string(),
                problem: crate::moves::fence::FenceProblem::Unreadable,
                since: NOW - 30,
            },
            MoveFenceObservation {
                node_id: "node-2".to_string(),
                problem: crate::moves::fence::FenceProblem::StaleCouncil,
                since: NOW - 40,
            },
        ]);

        let report = diagnose(&inputs);

        let unreadable = report
            .critical
            .iter()
            .find(|finding| finding.id == "move-fence-blocked")
            .expect("a critical move-fence-blocked finding");
        assert_eq!(unreadable.affected_resource, "node.node-1");
        assert!(
            unreadable.details[0].contains("30 s"),
            "{:?}",
            unreadable.details
        );
        let stale = report
            .warnings
            .iter()
            .find(|finding| finding.id == "move-fence-blocked")
            .expect("a move-fence-blocked warning");
        assert_eq!(stale.affected_resource, "node.node-2");
        assert!(
            stale.suggestion.contains("move-fence.json"),
            "{}",
            stale.suggestion
        );
    }

    /// #2524: an image store close to full is `disk-high` on the images
    /// domain, like any other.
    #[test]
    fn a_full_image_filesystem_is_reported_by_the_disk_check() {
        let mut inputs = healthy_inputs();
        inputs.cluster.disks = available(vec![DiskObservation {
            filesystem_id: None,
            node_id: "node-1".to_string(),
            storage_domains: vec!["images".to_string()],
            used_bytes: 90,
            total_bytes: 100,
            used_percent: 90.0,
        }]);

        let report = diagnose(&inputs);

        assert!(
            report
                .warnings
                .iter()
                .any(|finding| finding.id == "disk-high" && finding.title.contains("images")),
            "{:?}",
            report.warnings
        );
    }

    /// A failing export holds the store's retention, which only Bun's log
    /// said, every five minutes, while the disk filled (#2062).
    #[test]
    fn a_failing_export_is_a_warning_that_retention_is_on_hold() {
        let mut inputs = healthy_inputs();
        inputs.cluster.export_holds = available(vec![ExportHoldObservation {
            node_id: "node-1".to_string(),
            storage_domain: "logs".to_string(),
            failing_since: NOW - 600,
        }]);

        let report = diagnose(&inputs);

        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "export-failing")
            .expect("an export-failing warning");
        assert_eq!(finding.affected_resource, "node.node-1");
        assert!(
            finding.title.contains("retention is on hold"),
            "{}",
            finding.title
        );
        assert!(
            finding.details[0].contains("600 s"),
            "{:?}",
            finding.details
        );
        assert!(finding.suggestion.contains("[logs] export_path"));
    }

    #[test]
    fn unavailable_source_is_unknown_and_never_ok() {
        let mut inputs = healthy_inputs();
        inputs.cluster.nodes = Evidence::Unavailable {
            reason: "node request timed out".to_string(),
        };

        let report = diagnose(&inputs);

        assert!(report.unknown.iter().any(|item| item.source == "nodes"));
        assert!(!report.ok.iter().any(|ok| ok.id == "nodes"));
        assert_eq!(report.node_count, 0);
    }

    #[test]
    fn unreachable_and_suspect_nodes_are_critical() {
        let mut inputs = healthy_inputs();
        inputs.cluster.nodes = available(vec![NodeObservation {
            unreachable_since_unix_ms: None,
            node_id: "node-2".to_string(),
            membership_state: "suspect".to_string(),
            agent_reachable: false,
        }]);

        let report = diagnose(&inputs);

        assert!(
            report
                .critical
                .iter()
                .any(|finding| finding.id == "unreachable-nodes")
        );
        assert!(
            report
                .critical
                .iter()
                .any(|finding| finding.id == "node-dead")
        );
        assert!(!report.ok.iter().any(|ok| ok.id == "nodes"));
    }

    #[test]
    fn missing_leader_and_quorum_are_separate_critical_findings() {
        let mut inputs = healthy_inputs();
        inputs.cluster.council = available(CouncilObservation {
            enabled: true,
            member_count: 3,
            reachable_members: 1,
            leader: None,
            missing_members: vec!["node-2".to_string(), "node-3".to_string()],
            nodes: Vec::new(),
        });

        let report = diagnose(&inputs);

        assert!(report.critical.iter().any(|item| item.id == "no-leader"));
        assert!(report.critical.iter().any(|item| item.id == "quorum-loss"));
        assert!(!report.ok.iter().any(|ok| ok.id == "council"));
    }

    /// Z6.7: after `relish local stop node-3` the stopped node left the
    /// membership list, and wtf reported "all 2 nodes alive" and a healthy
    /// council, all OK.
    #[test]
    fn a_missing_council_member_is_a_warning_while_quorum_holds() {
        let mut inputs = healthy_inputs();
        inputs.cluster.council = available(CouncilObservation {
            enabled: true,
            member_count: 3,
            reachable_members: 2,
            leader: Some("node-1".to_string()),
            missing_members: vec!["node-3".to_string()],
            nodes: Vec::new(),
        });

        let report = diagnose(&inputs);

        let finding = report
            .warnings
            .iter()
            .find(|item| item.id == "council-member-down")
            .unwrap();
        assert_eq!(finding.title, "1 of 3 council members did not answer");
        assert!(finding.details[0].contains("1 more failure(s)"));
        assert_eq!(finding.details[1], "not answering: node-3");
        assert!(report.critical.is_empty());
        assert!(!report.ok.iter().any(|ok| ok.id == "council"));
    }

    fn council_node(
        name: &str,
        role: crate::bun::agent::CouncilRole,
        epoch: u64,
        fenced_by: Option<u64>,
        leader: Option<&str>,
    ) -> crate::relish::council_view::CouncilNodeObservation {
        use crate::relish::council_view::{CouncilMemberObservation, CouncilNodeObservation};
        CouncilNodeObservation {
            node_id: name.to_string(),
            error: None,
            role,
            recovery_epoch: Some(epoch),
            fenced_by,
            split_with: None,
            fence_persist_error: None,
            leader: leader.map(str::to_string),
            term: 3,
            last_applied: Some(10),
            last_log_index: Some(10),
            members: vec![CouncilMemberObservation {
                name: "node-1".to_string(),
                voter: true,
            }],
            council_size: None,
            retired_identities: None,
        }
    }

    fn council_with_nodes(
        nodes: Vec<crate::relish::council_view::CouncilNodeObservation>,
    ) -> Evidence<CouncilObservation> {
        available(CouncilObservation {
            enabled: true,
            member_count: 1,
            reachable_members: 1,
            leader: Some("node-1".to_string()),
            missing_members: Vec::new(),
            nodes,
        })
    }

    /// #424, after the fence: the recovered council is healthy, but the old
    /// voters must not hide. Each is named, with the way back.
    #[test]
    fn a_fenced_node_is_critical_and_names_the_way_back() {
        use crate::bun::agent::CouncilRole;
        let mut inputs = healthy_inputs();
        inputs.cluster.council = council_with_nodes(vec![
            council_node("node-1", CouncilRole::Leader, 1, None, Some("node-1")),
            council_node("node-2", CouncilRole::Fenced, 0, Some(1), None),
            council_node("node-3", CouncilRole::Fenced, 0, Some(1), None),
        ]);

        let report = diagnose(&inputs);

        let finding = report
            .critical
            .iter()
            .find(|item| item.id == "council-fenced")
            .unwrap();
        assert!(finding.title.starts_with("2 node(s) fenced"));
        assert!(finding.details[0].starts_with("node-2: belonged to recovery epoch 0"));
        assert!(
            finding
                .suggestion
                .contains("relish council re-enrol --data-dir")
        );
        // The fence working is not a second council.
        assert!(
            !report
                .critical
                .iter()
                .any(|item| item.id == "council-epoch-split")
        );
        assert!(!report.ok.iter().any(|ok| ok.id == "council"));
    }

    /// #694: two recoveries on one epoch fence both halves. That is its own
    /// critical finding, with a different way out than a replaced council.
    #[test]
    fn a_recovery_split_is_critical_and_names_both_halves() {
        use crate::bun::agent::CouncilRole;
        let mut a = council_node("node-1", CouncilRole::Fenced, 1, Some(1), None);
        a.split_with = Some("bb".repeat(16));
        let mut b = council_node("node-2", CouncilRole::Fenced, 1, Some(1), None);
        b.split_with = Some("aa".repeat(16));
        let mut inputs = healthy_inputs();
        inputs.cluster.council = council_with_nodes(vec![a, b]);

        let report = diagnose(&inputs);

        let finding = report
            .critical
            .iter()
            .find(|item| item.id == "council-recovery-split")
            .unwrap();
        assert_eq!(finding.details.len(), 2);
        assert!(finding.details[0].contains(&"bb".repeat(16)));
        assert!(
            finding
                .suggestion
                .contains("relish council recover --force")
        );
        assert!(
            !report
                .critical
                .iter()
                .any(|item| item.id == "council-fenced"),
            "a split is not a replaced council"
        );
    }

    /// #480: a voter whose Raft core stopped still answers its API, so the
    /// member count alone called the council healthy.
    #[test]
    fn a_voter_that_stopped_applying_is_a_warning() {
        use crate::bun::agent::CouncilRole;
        let mut inputs = healthy_inputs();
        let mut stuck = council_node("node-3", CouncilRole::Follower, 0, None, Some("node-1"));
        stuck.last_applied = Some(2827);
        let mut leader = council_node("node-1", CouncilRole::Leader, 0, None, Some("node-1"));
        leader.last_applied = Some(3976);
        leader
            .members
            .push(crate::relish::council_view::CouncilMemberObservation {
                name: "node-3".to_string(),
                voter: true,
            });
        inputs.cluster.council = council_with_nodes(vec![leader, stuck]);

        let report = diagnose(&inputs);

        let finding = report
            .warnings
            .iter()
            .find(|item| item.id == "council-voter-lagging")
            .unwrap();
        assert_eq!(finding.details, vec!["node-3 (applied 2827, 1149 behind)"]);
        assert!(!report.ok.iter().any(|ok| ok.id == "council"));
    }

    /// #2375: a retired-identity list at 90% of its limit is a warning,
    /// before decommissioning starts to be refused; below it, nothing.
    #[test]
    fn wtf_warns_when_the_retired_identity_list_is_nearly_full() {
        use crate::bun::agent::CouncilRole;
        use crate::cluster::retirement::{MAX_RETIRED_NODES, RetiredIdentities};
        let council_with = |count: usize| {
            let mut leader = council_node("node-1", CouncilRole::Leader, 0, None, Some("node-1"));
            leader.retired_identities = Some(RetiredIdentities::of(count));
            council_with_nodes(vec![leader])
        };
        let mut inputs = healthy_inputs();
        inputs.cluster.council = council_with(3);
        let report = diagnose(&inputs);
        assert!(
            !report
                .warnings
                .iter()
                .any(|item| item.id == "council-retired-identities-nearly-full")
        );

        inputs.cluster.council = council_with(MAX_RETIRED_NODES - 10);
        let report = diagnose(&inputs);
        let finding = report
            .warnings
            .iter()
            .find(|item| item.id == "council-retired-identities-nearly-full")
            .unwrap();
        assert!(finding.details[0].starts_with("65526 of 65536"));
        assert!(!report.ok.iter().any(|ok| ok.id == "council"));
    }

    /// #424, before the fence: both halves serve and both report healthy.
    #[test]
    fn two_serving_epochs_and_two_leaders_are_critical() {
        use crate::bun::agent::CouncilRole;
        let mut inputs = healthy_inputs();
        inputs.cluster.council = council_with_nodes(vec![
            council_node("node-1", CouncilRole::Leader, 1, None, Some("node-1")),
            council_node("node-2", CouncilRole::Leader, 0, None, Some("node-2")),
            council_node("node-3", CouncilRole::Follower, 0, None, Some("node-2")),
        ]);

        let report = diagnose(&inputs);

        let split = report
            .critical
            .iter()
            .find(|item| item.id == "council-epoch-split")
            .unwrap();
        assert_eq!(
            split.details,
            vec!["epoch 0: node-2, node-3", "epoch 1: node-1"]
        );
        let leaders = report
            .critical
            .iter()
            .find(|item| item.id == "council-multiple-leaders")
            .unwrap();
        assert_eq!(leaders.details, vec!["leaders: node-1, node-2"]);
        assert!(!report.ok.iter().any(|ok| ok.id == "council"));
    }

    #[test]
    fn one_council_on_one_epoch_stays_ok() {
        use crate::bun::agent::CouncilRole;
        let mut inputs = healthy_inputs();
        inputs.cluster.council = council_with_nodes(vec![council_node(
            "node-1",
            CouncilRole::Leader,
            1,
            None,
            Some("node-1"),
        )]);

        let report = diagnose(&inputs);

        assert!(report.critical.is_empty());
        assert!(report.ok.iter().any(|ok| ok.id == "council"));
    }

    #[test]
    fn crashloop_requires_three_restarts_inside_fifteen_minutes() {
        let mut inputs = healthy_inputs();
        inputs.applications.restarts = available(vec![
            restart(NOW - 800),
            restart(NOW - 400),
            restart(NOW - 10),
            restart(NOW - 901),
        ]);

        let report = diagnose(&inputs);

        let finding = report
            .critical
            .iter()
            .find(|item| item.id == "crashloop")
            .unwrap();
        assert!(finding.details[0].contains("instance api-0 restarted 3 times"));
    }

    fn restart_of(instance: Option<&str>, timestamp: u64) -> RestartObservation {
        RestartObservation {
            instance: instance.map(str::to_string),
            ..restart(timestamp)
        }
    }

    /// The 0.3.1 soak (#2197): chaos restarted two replicas and its pause
    /// froze the third, which Bun restarted. Three restarts of one app, one
    /// per replica, are three separate events, not a crash loop.
    #[test]
    fn three_replicas_restarting_once_each_are_not_a_crashloop() {
        let mut inputs = healthy_inputs();
        inputs.applications.restarts = available(vec![
            restart_of(Some("api-0"), NOW - 300),
            restart_of(Some("api-1"), NOW - 200),
            restart_of(Some("api-2"), NOW - 100),
        ]);

        let report = diagnose(&inputs);

        assert!(!report.critical.iter().any(|item| item.id == "crashloop"));
        assert!(report.ok.iter().any(|ok| ok.id == "crashloops"));
        assert!(!has_crashloop(&inputs, "api", "default"));
    }

    #[test]
    fn one_replica_restarting_three_times_is_a_crashloop_named_after_it() {
        let mut inputs = healthy_inputs();
        inputs.applications.restarts = available(vec![
            restart_of(Some("api-1"), NOW - 300),
            restart_of(Some("api-0"), NOW - 250),
            restart_of(Some("api-1"), NOW - 200),
            restart_of(Some("api-2"), NOW - 150),
            restart_of(Some("api-1"), NOW - 100),
        ]);

        let report = diagnose(&inputs);

        let finding = report
            .critical
            .iter()
            .find(|item| item.id == "crashloop")
            .unwrap();
        assert_eq!(
            finding.details[0],
            "instance api-1 restarted 3 times in the last 15 minutes"
        );
        let restarts = finding
            .correlated_events
            .iter()
            .filter(|event| event.kind == "restart")
            .count();
        assert_eq!(restarts, 3, "only the looping instance's restarts");
        assert!(has_crashloop(&inputs, "api", "default"));
    }

    /// A restart event without an instance can't be told apart from its
    /// app's others, so those are counted together, as before #2197.
    #[test]
    fn restarts_that_name_no_instance_are_counted_together() {
        let mut inputs = healthy_inputs();
        inputs.applications.restarts = available(vec![
            restart_of(None, NOW - 300),
            restart_of(None, NOW - 200),
            restart_of(None, NOW - 100),
        ]);

        let report = diagnose(&inputs);

        let finding = report
            .critical
            .iter()
            .find(|item| item.id == "crashloop")
            .unwrap();
        assert_eq!(
            finding.details[0],
            "3 restarts that name no instance in the last 15 minutes"
        );
    }

    #[test]
    fn lifetime_restart_count_is_not_an_input_to_crashloop_detection() {
        let mut inputs = healthy_inputs();
        inputs.applications.restarts = available(vec![restart(NOW - 901), restart(NOW - 50)]);

        let report = diagnose(&inputs);

        assert!(!report.critical.iter().any(|item| item.id == "crashloop"));
        assert!(report.ok.iter().any(|ok| ok.id == "crashloops"));
    }

    #[test]
    fn crashloop_correlates_recent_deploy_and_first_error_log() {
        let mut inputs = healthy_inputs();
        inputs.applications.restarts = available(vec![
            restart(NOW - 30),
            restart(NOW - 20),
            restart(NOW - 10),
        ]);
        inputs.applications.deploys = available(vec![DeployObservation {
            operation_id: "deploy-7".to_string(),
            app: "api".to_string(),
            namespace: "default".to_string(),
            version: Some("v2".to_string()),
            started_at: NOW - 600,
            phase: "completed".to_string(),
            active: false,
        }]);
        inputs.applications.recent_logs = available(vec![
            LogObservation {
                app: "api".to_string(),
                namespace: "default".to_string(),
                timestamp: NOW - 25,
                is_error: true,
                line: "database refused connection".to_string(),
            },
            LogObservation {
                app: "api".to_string(),
                namespace: "default".to_string(),
                timestamp: NOW - 5,
                is_error: true,
                line: "later error".to_string(),
            },
        ]);

        let report = diagnose(&inputs);
        let finding = report
            .critical
            .iter()
            .find(|item| item.id == "crashloop")
            .unwrap();

        assert!(finding.suggestion.contains("deploy-7 (v2)"));
        assert!(
            finding
                .correlated_events
                .iter()
                .any(|event| event.kind == "deploy")
        );
        assert!(
            finding
                .correlated_events
                .iter()
                .any(|event| event.message == "database refused connection")
        );
    }

    #[test]
    fn no_backends_references_crashloop_instead_of_repeating_advice() {
        let mut inputs = healthy_inputs();
        inputs.applications.restarts = available(vec![
            restart(NOW - 30),
            restart(NOW - 20),
            restart(NOW - 10),
        ]);
        inputs.applications.services = available(vec![ServiceObservation {
            app: "api".to_string(),
            namespace: "default".to_string(),
            desired_replicas: 2,
            healthy_backends: 0,
            total_backends: 2,
        }]);

        let report = diagnose(&inputs);
        let finding = report
            .critical
            .iter()
            .find(|item| item.id == "no-backends")
            .unwrap();

        assert!(finding.details[0].contains("see the crashloop finding"));
        assert!(!finding.suggestion.contains("health-check configuration"));
    }

    #[test]
    fn stuck_deploy_uses_active_operation_age() {
        let mut inputs = healthy_inputs();
        inputs.applications.deploys = available(vec![DeployObservation {
            operation_id: "deploy-9".to_string(),
            app: "api".to_string(),
            namespace: "default".to_string(),
            version: None,
            started_at: NOW - 16 * 60,
            phase: "waiting-for-health".to_string(),
            active: true,
        }]);

        let report = diagnose(&inputs);

        assert!(report.warnings.iter().any(|item| item.id == "deploy-stuck"));
    }

    /// #1119: the policies row lists what `relish policy audit` lists:
    /// committed workloads a policy would now refuse, and audit findings.
    /// Warnings are left to the audit report. No policies, no row.
    #[test]
    fn warns_about_committed_workloads_the_policies_would_now_refuse() {
        use crate::config::PolicyAction;
        use crate::policy::{Finding, Verdict, WorkloadKind, audit::PolicyAudit};
        let finding = |policy: &str, action, kind, name: &str| Finding {
            policy: policy.to_string(),
            action,
            kind,
            workload: crate::meat::types::AppId::new(name, "default"),
            message: "pin a version".to_string(),
        };
        let mut inputs = healthy_inputs();
        inputs.cluster.policies = available(PolicyAudit {
            generation: 3,
            policies: 2,
            apps: 1,
            jobs: 1,
            verdict: Verdict {
                denials: vec![finding(
                    "no-latest",
                    PolicyAction::Deny,
                    WorkloadKind::App,
                    "web",
                )],
                warnings: vec![finding(
                    "owner",
                    PolicyAction::Warn,
                    WorkloadKind::App,
                    "web",
                )],
                audits: vec![finding(
                    "limits",
                    PolicyAction::Audit,
                    WorkloadKind::Job,
                    "nightly",
                )],
            },
            broken: None,
        });
        let report = diagnose(&inputs);
        let policies: Vec<_> = warning_ids(&report)
            .into_iter()
            .filter(|(id, _)| id.starts_with("policy"))
            .collect();
        assert_eq!(
            policies,
            vec![
                ("policy-audit", "job.default/nightly"),
                ("policy-would-deny", "app.default/web"),
            ]
        );
        assert!(!report.ok.iter().any(|ok| ok.id == "policies"));

        inputs.cluster.policies = available(PolicyAudit {
            policies: 2,
            ..PolicyAudit::default()
        });
        assert!(diagnose(&inputs).ok.iter().any(|ok| ok.id == "policies"));
        inputs.cluster.policies = available(PolicyAudit::default());
        let report = diagnose(&inputs);
        assert!(!report.ok.iter().any(|ok| ok.id == "policies"));
        assert!(
            !warning_ids(&report)
                .iter()
                .any(|(id, _)| id.starts_with("policy"))
        );
    }

    /// #2109: an unheld failover address is critical, and a conflict names
    /// the MAC that answered.
    #[test]
    fn an_unheld_address_is_critical_and_a_conflict_names_the_device() {
        use crate::address::status::{AddressListing, AddressStatus};
        let entry = |name: &str, holder: Option<&str>| AddressStatus {
            name: name.parse().unwrap(),
            network: "192.168.1.50/24".parse().unwrap(),
            purpose: crate::address::AddressPurpose::Ingress,
            holder: holder.map(|node| crate::meat::NodeId(node.into())),
            generation: 3,
            held_since_unix_ms: None,
            last_move: None,
            conflict: None,
            removing: false,
            move_requested: None,
            eligible: Vec::new(),
            unheld: holder
                .is_none()
                .then(|| "no eligible node (wyse-2: Bun runs rootless)".to_string()),
            intruders: Vec::new(),
            reachability: Vec::new(),
        };
        let mut inputs = healthy_inputs();
        inputs.cluster.addresses = available(AddressListing {
            from_leader: true,
            addresses: vec![entry("front", Some("wyse-1"))],
        });
        let report = diagnose(&inputs);
        assert!(report.ok.iter().any(|ok| ok.id == "addresses"));

        let mut conflicted = entry("back", None);
        conflicted.conflict = Some(crate::address::types::AddressConflict {
            seen_by: crate::meat::NodeId("wyse-3".into()),
            mac: "aa:bb:cc:dd:ee:ff".into(),
            at_unix_ms: 0,
        });
        inputs.cluster.addresses = available(AddressListing {
            from_leader: true,
            addresses: vec![entry("front", None), conflicted],
        });
        let report = diagnose(&inputs);
        let found: std::collections::BTreeSet<(&str, &str)> = report
            .critical
            .iter()
            .filter(|finding| finding.id.starts_with("address"))
            .map(|finding| (finding.id.as_str(), finding.affected_resource.as_str()))
            .collect();
        assert_eq!(
            found,
            std::collections::BTreeSet::from([
                ("address-unheld", "address.front"),
                ("address-conflict", "address.back")
            ])
        );
        let conflict = report
            .critical
            .iter()
            .find(|finding| finding.id == "address-conflict")
            .unwrap();
        assert!(conflict.suggestion.contains("aa:bb:cc:dd:ee:ff"));
        assert!(!report.ok.iter().any(|ok| ok.id == "addresses"));
    }

    /// #2109: the other nodes' periodic probes and HTTP checks. Another
    /// device answering for a held address is critical and named; a held
    /// address no other node reaches is critical, and one some reach is a
    /// warning.
    #[test]
    fn a_held_address_that_another_device_answers_or_nobody_reaches_is_reported() {
        use crate::address::status::{AddressListing, AddressReachability, AddressStatus};
        let node = |name: &str| crate::meat::NodeId(name.into());
        let held = AddressStatus {
            name: "front".parse().unwrap(),
            network: "192.168.1.50/24".parse().unwrap(),
            purpose: crate::address::AddressPurpose::Ingress,
            holder: Some(node("wyse-1")),
            generation: 3,
            held_since_unix_ms: None,
            last_move: None,
            conflict: None,
            removing: false,
            move_requested: None,
            eligible: Vec::new(),
            unheld: None,
            intruders: Vec::new(),
            reachability: vec![
                AddressReachability {
                    node: node("wyse-2"),
                    unreachable: None,
                    at_unix_ms: 0,
                },
                AddressReachability {
                    node: node("wyse-3"),
                    unreachable: None,
                    at_unix_ms: 0,
                },
            ],
        };
        let findings = |address: AddressStatus| {
            let mut inputs = healthy_inputs();
            inputs.cluster.addresses = available(AddressListing {
                from_leader: true,
                addresses: vec![address],
            });
            diagnose(&inputs)
        };
        let report = findings(held.clone());
        assert!(report.ok.iter().any(|ok| ok.id == "addresses"));

        let mut intruded = held.clone();
        intruded.intruders = vec![crate::address::types::AddressConflict {
            seen_by: node("wyse-2"),
            mac: "aa:bb:cc:dd:ee:ff".into(),
            at_unix_ms: 0,
        }];
        let report = findings(intruded);
        let conflict = report
            .critical
            .iter()
            .find(|finding| finding.id == "address-intruder")
            .expect("another device answering a held address isn't critical");
        assert!(conflict.suggestion.contains("aa:bb:cc:dd:ee:ff"));
        assert!(conflict.details.join(" ").contains("wyse-1"));

        let mut half = held.clone();
        half.reachability[0].unreachable = Some("connection timed out".into());
        let report = findings(half);
        let warning = report
            .warnings
            .iter()
            .find(|finding| finding.id == "address-unreachable")
            .expect("an address one node can't reach isn't a warning");
        assert!(warning.details.join(" ").contains("wyse-2"));
        assert!(
            !report
                .critical
                .iter()
                .any(|f| f.id == "address-unreachable")
        );

        // With one other node checking, its failure alone isn't proof
        // that nobody reaches the address: a warning, and it says so.
        let mut lone = held.clone();
        lone.reachability.truncate(1);
        lone.reachability[0].unreachable = Some("connection refused".into());
        let report = findings(lone);
        let warning = report
            .warnings
            .iter()
            .find(|finding| finding.id == "address-unreachable")
            .expect("one node failing to reach the address isn't a warning");
        assert!(
            warning.details.join(" ").contains("only one"),
            "{:?}",
            warning.details
        );
        assert!(
            !report
                .critical
                .iter()
                .any(|f| f.id == "address-unreachable")
        );

        let mut none = held;
        for each in &mut none.reachability {
            each.unreachable = Some("connection refused".into());
        }
        let report = findings(none);
        assert!(
            report
                .critical
                .iter()
                .any(|finding| finding.id == "address-unreachable"),
            "an address no other node reaches isn't critical"
        );
        assert!(!report.ok.iter().any(|ok| ok.id == "addresses"));
    }

    /// #1667: what `wtf` says about each `acme` host, at a fixed "now".
    #[test]
    fn acme_hosts_are_critical_without_a_certificate_or_near_expiry_and_warn_when_overdue() {
        use crate::wrapper::acme::state::AcmeHostStatus;
        use crate::wrapper::acme::status::{AcmeCertificateReport, AcmeHostReport, AcmeStatus};
        const DAY: i64 = 86_400;
        let mut inputs = healthy_inputs();
        let now = i64::try_from(inputs.collected_at).unwrap();
        let failing = || AcmeHostStatus {
            failures: 3,
            last_error: "connection refused".to_string(),
            last_failure_unix: now - 60,
            next_attempt_unix: now + 60,
        };
        // A 90-day certificate issued `age` days ago: renewal due at 60.
        let certificate = |age: i64| AcmeCertificateReport {
            not_before_unix: now - age * DAY,
            not_after_unix: now + (90 - age) * DAY,
            renewal_due_unix: now + (60 - age) * DAY,
            renewal_window: None,
            directory: "https://ca/dir".to_string(),
        };
        let host = |name: &str, certificate, failing| AcmeHostReport {
            host: name.to_string(),
            routed: true,
            certificate,
            failing,
        };
        inputs.cluster.acme = available(AcmeStatus {
            settings: None,
            account_url: None,
            account_failing: None,
            ca_paused: None,
            hosts: vec![
                host("ordering.example.com", None, None),
                host("broken.example.com", None, Some(failing())),
                host("fresh.example.com", Some(certificate(10)), None),
                host(
                    "renewing.example.com",
                    Some(certificate(62)),
                    Some(failing()),
                ),
                host(
                    "overdue.example.com",
                    Some(certificate(71)),
                    Some(failing()),
                ),
                host(
                    "expiring.example.com",
                    Some(certificate(84)),
                    Some(failing()),
                ),
                AcmeHostReport {
                    routed: false,
                    ..host("gone.example.com", Some(certificate(89)), None)
                },
            ],
        });
        let report = diagnose(&inputs);
        let ids = |findings: &Vec<WtfFinding>| {
            let mut ids = findings
                .iter()
                .filter(|finding| finding.id.starts_with("acme"))
                .map(|finding| (finding.id.clone(), finding.affected_resource.clone()))
                .collect::<Vec<_>>();
            ids.sort();
            ids
        };
        assert_eq!(
            ids(&report.critical),
            [
                (
                    "acme-expiring".to_string(),
                    "acme.expiring.example.com".to_string()
                ),
                (
                    "acme-no-certificate".to_string(),
                    "acme.broken.example.com".to_string()
                ),
            ]
        );
        assert_eq!(
            ids(&report.warnings),
            [(
                "acme-renewal-overdue".to_string(),
                "acme.overdue.example.com".to_string()
            )]
        );
        assert!(
            report
                .critical
                .iter()
                .find(|finding| finding.id == "acme-no-certificate")
                .unwrap()
                .details
                .iter()
                .any(|line| line.contains("connection refused"))
        );
        assert!(!report.ok.iter().any(|ok| ok.id == "acme"));

        inputs.cluster.acme = available(AcmeStatus {
            settings: None,
            account_url: None,
            account_failing: None,
            ca_paused: None,
            hosts: vec![host("fresh.example.com", Some(certificate(10)), None)],
        });
        assert!(diagnose(&inputs).ok.iter().any(|ok| ok.id == "acme"));

        // Review M4: an account that can't be made is its own critical
        // finding, not a host whose "first order is still running".
        inputs.cluster.acme = available(AcmeStatus {
            settings: None,
            account_url: None,
            account_failing: Some(failing()),
            ca_paused: None,
            hosts: vec![host("ordering.example.com", None, None)],
        });
        let report = diagnose(&inputs);
        assert_eq!(
            ids(&report.critical),
            [("acme-no-account".to_string(), "acme.account".to_string())]
        );
        assert!(!report.ok.iter().any(|ok| ok.id == "acme"));
    }

    /// A token scoped to some apps is answered without the ACME account
    /// or the GitOps configuration. Those two checks then can't vouch for
    /// the cluster: each gets an UNKNOWN row that says why, and the `acme`
    /// check gives no OK while the account may be failing. A host's own
    /// failure is still found.
    #[test]
    fn checks_a_scoped_token_cant_see_whole_are_unknown_not_ok() {
        use crate::wrapper::acme::state::AcmeHostStatus;
        use crate::wrapper::acme::status::{AcmeHostReport, AcmeStatus};
        let host = |name: &str, failing: Option<AcmeHostStatus>| AcmeHostReport {
            host: name.to_string(),
            routed: true,
            certificate: None,
            failing,
        };
        let trimmed = |hosts: Vec<AcmeHostReport>| {
            crate::relish::wtf::collect::acme_evidence(
                AcmeStatus {
                    hosts,
                    ..AcmeStatus::default()
                },
                10,
            )
        };
        let mut inputs = healthy_inputs();
        inputs.cluster.acme = trimmed(vec![host("shop.example.com", None)]);
        inputs.cluster.gitops = Evidence::Unavailable {
            reason: crate::relish::wtf::collect::GITOPS_NEEDS_UNSCOPED.to_string(),
        };
        let report = diagnose(&inputs);
        let unknown: Vec<(&str, &str)> = report
            .unknown
            .iter()
            .filter(|row| row.source == "acme" || row.source == "gitops")
            .map(|row| (row.source.as_str(), row.reason.as_str()))
            .collect();
        assert_eq!(
            unknown,
            [
                ("acme", "the ACME account needs an unscoped token"),
                ("gitops", "GitOps needs an unscoped token"),
            ]
        );
        assert!(
            !report
                .ok
                .iter()
                .any(|ok| ok.id == "acme" || ok.id == "gitops"),
            "{:?}",
            report.ok
        );

        inputs.cluster.acme = trimmed(vec![host(
            "shop.example.com",
            Some(AcmeHostStatus {
                failures: 2,
                last_error: "connection refused".to_string(),
                last_failure_unix: 5,
                next_attempt_unix: 65,
            }),
        )]);
        let report = diagnose(&inputs);
        assert!(
            report
                .critical
                .iter()
                .any(|finding| finding.id == "acme-no-certificate"),
            "{:?}",
            report.critical
        );
    }

    #[test]
    fn warns_about_plaintext_secrets_in_git_and_ignored_local_gitops_config() {
        let mut inputs = healthy_inputs();
        inputs.cluster.gitops = available(GitOpsObservation {
            configured: true,
            warnings: vec!["app default/web: env DB_PASSWORD looks like a secret".to_string()],
            differing_nodes: vec![NodeGitOpsDifference {
                node_id: "node-2".to_string(),
                fields: vec!["repo".to_string()],
            }],
            unreadable_nodes: Vec::new(),
        });
        let report = diagnose(&inputs);
        let gitops: Vec<_> = warning_ids(&report)
            .into_iter()
            .filter(|(id, _)| id.starts_with("gitops"))
            .collect();
        assert_eq!(
            gitops,
            vec![
                ("gitops-local-config", "node.node-2"),
                ("gitops-plaintext-secret", "gitops")
            ]
        );
        assert!(!report.ok.iter().any(|ok| ok.id == "gitops"));

        // A clean GitOps setup is an OK; no GitOps at all says nothing.
        inputs.cluster.gitops = available(GitOpsObservation {
            configured: true,
            ..Default::default()
        });
        assert!(diagnose(&inputs).ok.iter().any(|ok| ok.id == "gitops"));
        inputs.cluster.gitops = available(GitOpsObservation::default());
        assert!(!diagnose(&inputs).ok.iter().any(|ok| ok.id == "gitops"));
    }

    #[test]
    fn warns_when_namespaces_exist_but_a_node_cannot_enforce_isolation() {
        let mut inputs = healthy_inputs();
        let isolation = |enforced: [bool; 2]| IsolationObservation {
            namespaces: vec!["default".to_string(), "tenant-b".to_string()],
            nodes: vec![
                NodeIsolation {
                    node_id: "node-1".to_string(),
                    enforced: enforced[0],
                },
                NodeIsolation {
                    node_id: "node-2".to_string(),
                    enforced: enforced[1],
                },
            ],
        };
        inputs.cluster.isolation = available(isolation([true, false]));
        let report = diagnose(&inputs);
        assert_eq!(
            warning_ids(&report)
                .into_iter()
                .filter(|(id, _)| *id == "namespace-isolation")
                .collect::<Vec<_>>(),
            vec![("namespace-isolation", "node.node-2")]
        );

        // Every node enforcing is fine; so is one namespace on any node.
        inputs.cluster.isolation = available(isolation([true, true]));
        assert!(
            !warning_ids(&diagnose(&inputs))
                .iter()
                .any(|(id, _)| *id == "namespace-isolation")
        );
        let mut single = isolation([false, false]);
        single.namespaces.truncate(1);
        inputs.cluster.isolation = available(single);
        assert!(
            !warning_ids(&diagnose(&inputs))
                .iter()
                .any(|(id, _)| *id == "namespace-isolation")
        );
    }

    #[test]
    fn faults_alerts_disk_throttling_certificates_and_registry_are_reported() {
        let mut inputs = healthy_inputs();
        inputs.cluster.faults = available(vec![FaultObservation {
            id: 3,
            fault_type: "drop 100%".to_string(),
            kind: FaultType::Drop { probability: 100 },
            target: "api".to_string(),
            target_app: None,
            namespace: None,
            source_app: None,
            injected_by: "operator".to_string(),
            remaining_seconds: 10,
            started_at: None,
            duration_seconds: None,
            reason: None,
            node: None,
            nodes: Vec::new(),
        }]);
        inputs.applications.alerts = available(vec![AlertObservation {
            app: Some("api".to_string()),
            namespace: Some("default".to_string()),
            message: "latency budget exhausted".to_string(),
        }]);
        inputs.cluster.disks = available(vec![DiskObservation {
            filesystem_id: None,
            node_id: "node-1".to_string(),
            storage_domains: vec!["logs".to_string()],
            used_bytes: 96,
            total_bytes: 100,
            used_percent: 96.0,
        }]);
        inputs.applications.cpu_throttling =
            available(vec![throttling("api", "api-0", 1000, 300, 0..20)]);
        inputs.cluster.certificates = available(vec![CertificateObservation {
            certificate_kind: "node".to_string(),
            identity: "node-1".to_string(),
            issuer: "CN=node-ca".to_string(),
            serial: "01".to_string(),
            not_after: NOW + 2 * 24 * 60 * 60,
            rotation_state: "retrying".to_string(),
            automatic_rotation: false,
        }]);
        inputs.cluster.registry = available(vec![RegistryObservation {
            node_id: "node-1".to_string(),
            clustered: true,
            ready: true,
            peer_reachable: false,
            redundancy_possible: false,
            under_replicated_layers: 2,
            lost_images: Vec::new(),
            lost_image_count: 0,
            needs_mtls: false,
            api_listen_mismatch: None,
        }]);

        let report = diagnose(&inputs);

        assert!(report.critical.iter().any(|item| item.id == "disk-high"));
        for id in [
            "active-faults",
            "alerts-firing",
            "cpu-throttling",
            "cert-expiring",
            "registry-redundancy",
        ] {
            assert!(report.warnings.iter().any(|item| item.id == id), "{id}");
        }
    }

    /// #792: a plaintext cluster's registry can't forward or replicate.
    /// Every node says so, but the operator reads it once, with the fix.
    #[test]
    fn a_plaintext_cluster_registry_is_one_warning_naming_the_mtls_fix() {
        let mut inputs = healthy_inputs();
        let node = |node_id: &str| RegistryObservation {
            node_id: node_id.to_string(),
            clustered: true,
            ready: true,
            peer_reachable: true,
            redundancy_possible: true,
            under_replicated_layers: 0,
            lost_images: Vec::new(),
            lost_image_count: 0,
            needs_mtls: true,
            api_listen_mismatch: None,
        };
        inputs.cluster.registry = available(vec![node("node-1"), node("node-2")]);

        let report = diagnose(&inputs);

        let findings: Vec<_> = report
            .warnings
            .iter()
            .filter(|item| item.id == "registry-needs-mtls")
            .collect();
        assert_eq!(findings.len(), 1, "{:?}", report.warnings);
        assert!(findings[0].title.contains("mTLS"), "{}", findings[0].title);
        assert!(
            findings[0].suggestion.contains("relish init"),
            "{}",
            findings[0].suggestion
        );
        assert_eq!(
            findings[0].details,
            vec!["node-1".to_string(), "node-2".to_string()]
        );
        assert!(!report.ok.iter().any(|item| item.id == "registry"));
    }

    #[test]
    fn app_scope_omits_cluster_checks_and_filters_other_apps() {
        let mut inputs = healthy_inputs();
        inputs.app = Some("api".to_string());
        inputs.cluster.nodes = Evidence::Unavailable {
            reason: "not collected in app scope".to_string(),
        };
        inputs.applications.alerts = available(vec![
            AlertObservation {
                app: Some("worker".to_string()),
                namespace: Some("default".to_string()),
                message: "worker alert".to_string(),
            },
            AlertObservation {
                app: Some("api".to_string()),
                namespace: Some("default".to_string()),
                message: "api alert".to_string(),
            },
        ]);

        let report = diagnose(&inputs);

        assert!(!report.unknown.iter().any(|item| item.source == "nodes"));
        assert_eq!(
            report
                .warnings
                .iter()
                .filter(|item| item.id == "alerts-firing")
                .count(),
            1
        );
        assert!(report.warnings.iter().any(|item| item.title == "api alert"));
    }

    /// #697 (D17): a Lost image is gone until someone re-pushes it, so it
    /// is an error finding that names each image, reported once however
    /// many nodes saw it.
    #[test]
    fn lost_image_is_an_error_finding() {
        let mut inputs = healthy_inputs();
        let lost = |node: &str| RegistryObservation {
            node_id: node.to_string(),
            clustered: true,
            ready: true,
            peer_reachable: true,
            redundancy_possible: true,
            under_replicated_layers: 0,
            lost_images: vec!["web:v1".to_string(), "api:v2".to_string()],
            lost_image_count: 2,
            needs_mtls: false,
            api_listen_mismatch: None,
        };
        inputs.cluster.registry = available(vec![lost("node-1"), lost("node-2")]);

        let report = diagnose(&inputs);

        let findings: Vec<_> = report
            .critical
            .iter()
            .filter(|finding| finding.id == "registry-lost-images")
            .collect();
        assert_eq!(findings.len(), 1, "{:?}", report.critical);
        let details = findings[0].details.join("\n");
        assert!(
            details.contains("web:v1") && details.contains("api:v2"),
            "{details}"
        );
        assert!(findings[0].suggestion.contains("re-push"));
        assert!(!report.ok.iter().any(|ok| ok.id == "registry"));
    }

    #[test]
    fn standalone_registry_does_not_require_peer_reachability() {
        let mut inputs = healthy_inputs();
        inputs.cluster.registry = available(vec![RegistryObservation {
            node_id: "node-1".to_string(),
            clustered: false,
            ready: true,
            peer_reachable: false,
            redundancy_possible: false,
            under_replicated_layers: 0,
            lost_images: Vec::new(),
            lost_image_count: 0,
            needs_mtls: false,
            api_listen_mismatch: None,
        }]);

        let report = diagnose(&inputs);

        assert!(report.ok.iter().any(|ok| ok.id == "registry"));
        assert!(
            !report
                .warnings
                .iter()
                .any(|finding| finding.id == "registry-redundancy")
        );
    }

    /// A clustered registry on one node, ready and reachable, that can't
    /// hold a second copy of anything.
    fn lone_registry(node_id: &str) -> RegistryObservation {
        RegistryObservation {
            node_id: node_id.to_string(),
            clustered: true,
            ready: true,
            peer_reachable: true,
            redundancy_possible: false,
            under_replicated_layers: 12,
            lost_images: Vec::new(),
            lost_image_count: 0,
            needs_mtls: false,
            api_listen_mismatch: None,
        }
    }

    /// #2147: one node can't hold a second copy of a layer, so on a
    /// one-node cluster that's expected, not something to fix. It's OK,
    /// with the reason and what adding a node would buy.
    #[test]
    fn a_one_node_cluster_without_redundancy_is_ok_and_says_why() {
        let mut inputs = healthy_inputs();
        inputs.cluster.registry = available(vec![lone_registry("node-1")]);

        let report = diagnose(&inputs);

        assert!(
            !report
                .warnings
                .iter()
                .any(|finding| finding.id == "registry-redundancy"),
            "{:?}",
            report.warnings
        );
        let ok = report
            .ok
            .iter()
            .find(|ok| ok.id == "registry")
            .expect("registry ok");
        assert!(ok.description.contains("one node"), "{}", ok.description);
        assert!(ok.description.contains("add a node"), "{}", ok.description);
    }

    /// With two nodes, a registry that can't reach its redundancy target
    /// is still degraded: a second node is there to hold the copies.
    #[test]
    fn a_two_node_cluster_without_redundancy_still_warns() {
        let mut inputs = healthy_inputs();
        inputs.cluster.nodes = available(vec![
            NodeObservation {
                unreachable_since_unix_ms: None,
                node_id: "node-1".to_string(),
                membership_state: "alive".to_string(),
                agent_reachable: true,
            },
            NodeObservation {
                unreachable_since_unix_ms: None,
                node_id: "node-2".to_string(),
                membership_state: "dead".to_string(),
                agent_reachable: false,
            },
        ]);
        inputs.cluster.registry = available(vec![lone_registry("node-1")]);

        let report = diagnose(&inputs);

        assert!(
            report
                .warnings
                .iter()
                .any(|finding| finding.id == "registry-redundancy")
        );
    }

    /// One node whose registry isn't listening is degraded however many
    /// nodes there are.
    #[test]
    fn a_one_node_registry_that_is_not_ready_still_warns() {
        let mut inputs = healthy_inputs();
        inputs.cluster.registry = available(vec![RegistryObservation {
            ready: false,
            ..lone_registry("node-1")
        }]);

        let report = diagnose(&inputs);

        assert!(
            report
                .warnings
                .iter()
                .any(|finding| finding.id == "registry-redundancy")
        );
    }

    #[test]
    fn report_json_rejects_unknown_contract_fields() {
        let report = diagnose(&healthy_inputs());
        let mut value = serde_json::to_value(report).unwrap();
        value["surprise"] = serde_json::json!(true);

        let error = serde_json::from_value::<WtfReport>(value).unwrap_err();

        assert!(error.to_string().contains("unknown field"));
    }

    #[test]
    fn inherent_collector_limitations_are_caveats_not_unknowns() {
        let mut inputs = healthy_inputs();
        // The restart and deploy collectors only ever observe bounded,
        // process-local history. That is an inherent limitation, not a
        // collection failure, so it must not force a non-zero exit.
        inputs.applications.restarts =
            Evidence::available_with_caveat(NOW, Vec::new(), "restart history is bounded");
        inputs.applications.deploys =
            Evidence::available_with_caveat(NOW, Vec::new(), "deploy history is bounded");

        let report = diagnose(&inputs);

        // A healthy cluster whose only "Degraded" came from these collectors now
        // diagnoses clean: nothing critical, no warnings, and crucially no
        // unknowns, so `relish wtf` would exit 0.
        assert!(report.critical.is_empty());
        assert!(report.warnings.is_empty());
        assert!(report.unknown.is_empty());
        // The caveat still surfaces, attached to the passing check.
        let crashloops = report.ok.iter().find(|ok| ok.id == "crashloops").unwrap();
        assert!(
            crashloops
                .description
                .contains("restart history is bounded")
        );
        let deploys = report.ok.iter().find(|ok| ok.id == "deploys").unwrap();
        assert!(deploys.description.contains("deploy history is bounded"));
    }

    #[test]
    fn genuine_collection_errors_remain_unknown() {
        let mut inputs = healthy_inputs();
        // A real collection failure (not an inherent caveat) must still block a
        // clean verdict and become an unknown.
        inputs.applications.restarts = Evidence::Unavailable {
            reason: "every node event ring was unreachable".to_string(),
        };

        let report = diagnose(&inputs);

        assert!(report.unknown.iter().any(|item| item.source == "restarts"));
    }

    /// One `db` app whose replica observation carries `health` and
    /// `never_ready`.
    fn db_with_health(
        health: Vec<HealthObservation>,
        never_ready: Vec<LaunchFailureObservation>,
    ) -> WtfInputs {
        let mut inputs = healthy_inputs();
        inputs.applications.replicas = available(vec![ReplicaObservation {
            app: "db".to_string(),
            namespace: "default".to_string(),
            desired_replicas: 1,
            placed: BTreeMap::from([("node-1".to_string(), 1)]),
            running: BTreeMap::new(),
            unanswered: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            health,
            never_ready,
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }]);
        inputs
    }

    /// `db`, one replica on node-1, changed by `change`.
    fn db_with(change: impl FnOnce(&mut ReplicaObservation)) -> WtfInputs {
        let mut inputs = db_with_health(Vec::new(), Vec::new());
        let mut db = inputs.applications.replicas.value().unwrap()[0].clone();
        db.running = BTreeMap::from([("node-1".to_string(), 1)]);
        change(&mut db);
        inputs.applications.replicas = available(vec![db]);
        inputs
    }

    fn standby(
        state: crate::standby::StandbyState,
        age: Option<u64>,
    ) -> crate::standby::evidence::StandbyEvidence {
        crate::standby::evidence::StandbyEvidence {
            node: Some("node-2".to_string()),
            state,
            max_loss_secs: 300,
            copy_age_secs: age,
            reason: Some("no other node is ready".to_string()),
            fits: true,
            seeding_for_secs: None,
            new_volume: None,
            withheld: None,
            failover_stuck: None,
            home_silent_secs: None,
            whole_copy: age.map(|secs| crate::standby::evidence::WholeCopy {
                node: "node-2".to_string(),
                may_lose_secs: secs + 60,
            }),
            no_failover: None,
        }
    }

    /// An app waiting for `node`, which holds its volume, because of `code`.
    fn home_problem(node: &str, code: HomeProblemCode) -> VolumeHomeProblem {
        VolumeHomeProblem::Problem(HomeProblem::new(0, node, code))
    }

    /// `db` on node-3, which is dead, and two nodes that are up, node-2 its
    /// standby. Everything of the app's that could advise retiring node-3
    /// does: it waits for its volume and holds a rollout up.
    fn a_dead_home(standby: Option<crate::standby::evidence::StandbyEvidence>) -> WtfInputs {
        let mut inputs = db_with(|db| {
            db.placed = BTreeMap::from([("node-3".to_string(), 1)]);
            db.running = BTreeMap::new();
            db.unanswered = vec!["node-3".to_string()];
            db.volume_home_problem = home_problem("node-3", HomeProblemCode::Away);
            db.rollout_waiting_on = vec![crate::cluster::rollout::RolloutWait {
                node: "node-3".to_string(),
                rollout: 3,
                granted_at_unix_ms: 1_000,
                reason: Default::default(),
                os_rollout: None,
            }];
            db.standby = standby;
        });
        inputs.cluster.nodes = inputs_with_an_app_on_a_dead_node(None).cluster.nodes;
        inputs
    }

    /// Every finding's suggestion, by id.
    fn suggestions(report: &WtfReport) -> BTreeMap<&str, &str> {
        report
            .critical
            .iter()
            .chain(&report.warnings)
            .map(|finding| (finding.id.as_str(), finding.suggestion.as_str()))
            .collect()
    }

    const FAILOVER: &str = "`relish volumes failover db -n default --yes`";
    const RETIRE: &str = "`relish decommission-node node-3 --workloads-stopped --reason <why>`";
    /// The findings that advise retiring a dead node.
    const ON_A_DEAD_HOME: [&str; 3] = ["volume-home-away", "node-dead", "rollout-waiting"];

    /// Dropping `[standby]` silences the warning and deletes the last copy.
    fn assert_files_out_before_standby_dropped(suggestion: &str) {
        let copy_out = suggestion.find("first copy the old volume's files out");
        let drop = suggestion.find("drop `[standby]`").expect(suggestion);
        assert!(copy_out.expect(suggestion) < drop, "{suggestion}");
    }

    fn assert_says_what_retiring_costs(suggestion: &str) {
        for part in [
            "starts empty",
            "without a standby",
            "by hand, with root on node-2",
            "until you drop `[standby]`",
        ] {
            assert!(suggestion.contains(part), "no {part:?}: {suggestion}");
        }
        assert!(!suggestion.contains("a move"), "{suggestion}");
    }

    /// An app whose node died while its standby holds a good copy the
    /// leader won't use by itself was told, in four findings, to retire the
    /// node, which starts it empty. Each names the failover first, and then
    /// what retiring the node costs.
    #[test]
    fn a_dead_home_with_a_good_copy_is_failed_over_before_it_is_retired() {
        // What the leader said of a copy 2m 38s old at its node's last
        // word, minutes later (a power cut, `max_loss = "3m"`).
        let mut evidence = standby(crate::standby::StandbyState::Stale, Some(158));
        evidence.max_loss_secs = 180;
        evidence.home_silent_secs = Some(198);
        evidence.withheld = Some(
            "its copy was 2m 38s old when its node was last heard from (or this leader took \
             over), and the node may have gone on writing for 1m more under its writer lease: up \
             to 3m 39s of writes, past its max_loss of 3m"
                .to_string(),
        );
        evidence.whole_copy.as_mut().unwrap().may_lose_secs = 219;
        let mut inputs = a_dead_home(Some(evidence));
        let report = diagnose(&inputs);
        let advice = suggestions(&report);
        for id in ON_A_DEAD_HOME {
            let suggestion = advice[id];
            let failover = suggestion.find(FAILOVER).expect(suggestion);
            let retire = suggestion.find(RETIRE).expect(suggestion);
            assert!(failover < retire, "{id}: {suggestion}");
            assert!(suggestion.contains("lose up to 3m 39s"), "{suggestion}");
            assert_says_what_retiring_costs(suggestion);
        }
        assert!(advice["failover-withheld"].contains(FAILOVER));
        // One age and one sum, in every finding.
        let stale = report
            .warnings
            .iter()
            .find(|finding| finding.id == "standby-stale")
            .unwrap();
        let text = format!("{} {}", stale.title, stale.details[0]);
        assert!(
            text.contains("2m 38s old when its node was last heard from"),
            "{text}"
        );
        assert!(text.contains("up to 3m 39s of writes"), "{text}");
        assert!(!text.contains("if its node died now"), "{text}");

        // A node gossip only suspects: the app's replica may still run.
        let mut db = inputs.applications.replicas.value().unwrap()[0].clone();
        db.volume_home_problem = VolumeHomeProblem::None;
        inputs.applications.replicas = available(vec![db]);
        let report = diagnose(&inputs);
        let suggestion = suggestions(&report)["replicas-unknown"];
        let failover = suggestion.find(FAILOVER).expect(suggestion);
        let retire = suggestion.find("`relish decommission-node");
        assert!(failover < retire.expect(suggestion), "{suggestion}");
        assert_says_what_retiring_costs(suggestion);
    }

    /// With nothing holding the leader back, it fails the app over by
    /// itself: there's nothing to do, and retiring the node meanwhile would
    /// start the app empty.
    #[test]
    fn a_dead_home_the_leader_will_fail_over_needs_nothing_done() {
        let report = diagnose(&a_dead_home(Some(standby(
            crate::standby::StandbyState::Current,
            Some(60),
        ))));
        let advice = suggestions(&report);
        for id in ON_A_DEAD_HOME {
            let suggestion = advice[id];
            let wait = suggestion.find("nothing to do for app db/default");
            assert!(wait.is_some(), "{id}: {suggestion}");
            assert!(
                suggestion
                    .find("relish decommission-node")
                    .is_none_or(|at| Some(at) > wait),
                "{id}: {suggestion}"
            );
            assert!(
                !suggestion.contains("relish volumes failover"),
                "{suggestion}"
            );
        }
    }

    /// A standby with no copy a failover can use says so, and the advice
    /// stays what it is for an app without one.
    #[test]
    fn a_dead_home_without_a_usable_copy_says_so_and_keeps_the_advice() {
        let seeding = standby(crate::standby::StandbyState::Seeding, None);
        let report = diagnose(&a_dead_home(Some(seeding)));
        let advice = suggestions(&report);
        for id in ON_A_DEAD_HOME {
            let suggestion = advice[id];
            assert!(
                suggestion.contains("has a standby, but no copy to start from"),
                "{suggestion}"
            );
            assert!(suggestion.contains(RETIRE), "{suggestion}");
            assert!(
                !suggestion.contains("relish volumes failover"),
                "{suggestion}"
            );
            assert!(!suggestion.contains("with root on"), "{suggestion}");
        }

        // A copy that's there, on a node that can't take the app: no
        // finding offers the failover the leader would refuse.
        let mut unfenced = standby(crate::standby::StandbyState::Current, Some(60));
        let why = "node-2 can't stop the app if its workload owner dies";
        unfenced.withheld = Some(why.to_string());
        unfenced.no_failover = Some(why.to_string());
        let report = diagnose(&a_dead_home(Some(unfenced)));
        let advice = suggestions(&report);
        for id in ON_A_DEAD_HOME {
            assert!(advice[id].contains(why), "{}", advice[id]);
            assert!(advice[id].contains(RETIRE), "{}", advice[id]);
            assert_says_what_retiring_costs(advice[id]);
        }
        for (id, suggestion) in advice {
            assert!(
                !suggestion.contains("relish volumes failover"),
                "{id}: {suggestion}"
            );
        }
    }

    /// Without a standby nothing changes.
    #[test]
    fn a_dead_home_without_a_standby_keeps_todays_advice() {
        let report = diagnose(&a_dead_home(None));
        let advice = suggestions(&report);
        assert_eq!(
            advice["volume-home-away"],
            format!(
                "bring node-3 back (start bun, or the machine) and the app starts there with its \
                 data; if node-3 is gone for good, {RETIRE} writes its volume off and lets the \
                 app start on another node with an empty volume"
            )
        );
        assert_eq!(
            advice["node-dead"],
            format!(
                "node node-3 is dead; if it is gone for good, retire it with {RETIRE}; if not, \
                 check the host"
            )
        );
        assert_eq!(
            advice["rollout-waiting"],
            format!(
                "bring node-3 back (start bun, or the machine) and the rollout carries on; if \
                 node-3 is gone for good, {RETIRE} retires it, its replicas move and the step ends"
            )
        );
        for suggestion in advice.values() {
            assert!(!suggestion.contains("standby"), "{suggestion}");
        }
    }

    /// A node several standby-protected apps lived on names each way out,
    /// then the cost of retiring it once.
    #[test]
    fn a_dead_node_names_the_failover_of_each_app_it_held() {
        let mut evidence = standby(crate::standby::StandbyState::Current, Some(60));
        evidence.withheld = Some("the app says failover = \"manual\"".to_string());
        let mut inputs = a_dead_home(Some(evidence));
        let db = inputs.applications.replicas.value().unwrap()[0].clone();
        let apps = ["db", "orders", "users", "wiki", "zoo"].map(|name| ReplicaObservation {
            app: name.to_string(),
            ..db.clone()
        });
        inputs.applications.replicas = available(apps.to_vec());
        let report = diagnose(&inputs);
        let suggestion = suggestions(&report)["node-dead"];
        for name in ["db", "orders", "users"] {
            let command = format!("relish volumes failover {name} -n default --yes");
            assert!(suggestion.contains(&command), "{suggestion}");
        }
        assert!(suggestion.contains("2 more apps"), "{suggestion}");
        assert!(!suggestion.contains("failover wiki"), "{suggestion}");
        assert_eq!(suggestion.matches("with root on").count(), 1);
    }

    /// Review of #3292: a failover that needs recovery names its move and
    /// how to resolve it; a down app the leader leaves to its operator
    /// says why, and nothing is said while the app runs.
    #[test]
    fn a_stuck_or_withheld_failover_is_a_warning() {
        use crate::standby::StandbyState;
        let report = diagnose(&db_with(|db| {
            let mut evidence = standby(StandbyState::Current, Some(10));
            evidence.failover_stuck = Some(crate::standby::evidence::FailoverStuck {
                move_id: "m7".into(),
                target: "node-2".into(),
                reason: Some("node-2 hasn't said it started db-0 within 10 minutes".into()),
            });
            db.standby = Some(evidence);
        }));
        let stuck = report
            .warnings
            .iter()
            .find(|finding| finding.id == "failover-needs-recovery")
            .expect("a failover-needs-recovery warning");
        assert!(
            stuck.suggestion.contains("relish move resolve m7"),
            "{}",
            stuck.suggestion
        );

        let withheld = |running: bool| {
            diagnose(&db_with(|db| {
                let mut evidence = standby(StandbyState::Current, Some(10));
                evidence.withheld = Some("the app says failover = \"manual\"".into());
                db.standby = Some(evidence);
                if !running {
                    db.running = BTreeMap::new();
                }
            }))
        };
        let report = withheld(false);
        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "failover-withheld")
            .expect("a failover-withheld warning");
        assert!(
            finding.suggestion.contains("relish volumes failover db"),
            "{}",
            finding.suggestion
        );
        assert!(
            withheld(true)
                .warnings
                .iter()
                .all(|finding| finding.id != "failover-withheld")
        );
    }

    /// #2114, #3385: a late copy is a warning that says whether the app
    /// still fails over by itself and how much that would lose; no standby
    /// at all is one too; a current copy is fine.
    #[test]
    fn a_stale_or_lost_standby_is_a_warning_and_a_current_one_is_ok() {
        use crate::standby::StandbyState;
        let report = diagnose(&db_with(|db| {
            db.standby = Some(standby(StandbyState::Stale, Some(420)));
        }));
        let stale = report
            .warnings
            .iter()
            .find(|finding| finding.id == "standby-stale")
            .expect("a standby-stale warning");
        assert!(stale.title.contains("7m old"), "{}", stale.title);
        assert!(stale.title.contains("max_loss of 5m"), "{}", stale.title);
        assert!(
            stale
                .title
                .contains("too old to fail over by itself (over 4m)"),
            "{}",
            stale.title
        );
        assert!(
            stale.details[0].contains("up to 8m of writes"),
            "{:?}",
            stale.details
        );

        let report = diagnose(&db_with(|db| {
            db.standby = Some(standby(StandbyState::Stale, Some(200)));
        }));
        let late = report
            .warnings
            .iter()
            .find(|finding| finding.id == "standby-stale")
            .expect("a standby-stale warning");
        assert!(
            late.title
                .contains("late: past 4m it won't fail over by itself"),
            "{}",
            late.title
        );

        let report = diagnose(&db_with(|db| {
            db.standby = Some(standby(StandbyState::Lost, None));
        }));
        let lost = report
            .warnings
            .iter()
            .find(|finding| finding.id == "standby-lost")
            .expect("a standby-lost warning");
        assert_eq!(lost.details, vec!["no other node is ready".to_string()]);

        let report = diagnose(&db_with(|db| {
            db.standby = Some(standby(StandbyState::Current, Some(10)));
        }));
        assert!(
            report
                .warnings
                .iter()
                .all(|finding| !finding.id.starts_with("standby")),
            "{:?}",
            report.warnings
        );
        assert!(report.ok.iter().any(|ok| ok.id == "standby"));
    }

    /// Review of #3288: a first copy is fine until its window and an hour
    /// more have passed, then a warning; the OK line tells seeding from
    /// within the window.
    #[test]
    fn a_first_copy_is_fine_until_an_hour_past_its_window() {
        use crate::standby::StandbyState;
        let seeding_for = |secs| {
            diagnose(&db_with(|db| {
                let mut seeding = standby(StandbyState::Seeding, None);
                seeding.seeding_for_secs = Some(secs);
                db.standby = Some(seeding);
            }))
        };
        let early = seeding_for(300 + 3600);
        assert!(
            early
                .warnings
                .iter()
                .all(|finding| !finding.id.starts_with("standby"))
        );
        let ok = early.ok.iter().find(|ok| ok.id == "standby").unwrap();
        assert_eq!(ok.description, "1 standby is seeding its first copy");
        let late = seeding_for(300 + 3601);
        let slow = late
            .warnings
            .iter()
            .find(|finding| finding.id == "standby-seeding-slow")
            .expect("a standby-seeding-slow warning");
        assert!(slow.title.contains("for 1h 5m 1s"), "{}", slow.title);

        let current = diagnose(&db_with(|db| {
            db.standby = Some(standby(StandbyState::Current, Some(10)));
        }));
        let ok = current.ok.iter().find(|ok| ok.id == "standby").unwrap();
        assert_eq!(ok.description, "1 standby copy is within its window");
    }

    /// Review of #3288, check 5: an app started afresh on another node is a
    /// warning that names both nodes, not a stale copy.
    #[test]
    fn an_app_started_afresh_elsewhere_names_the_kept_copy() {
        use crate::standby::StandbyState;
        let report = diagnose(&db_with(|db| {
            let mut kept = standby(StandbyState::Stale, Some(900));
            kept.new_volume = Some(crate::standby::evidence::NewVolume {
                old_home: "node-1".into(),
                now_on: "node-3".into(),
                in_place_volume: None,
            });
            db.standby = Some(kept);
        }));
        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "standby-new-volume")
            .expect("a standby-new-volume warning");
        assert!(
            finding.title.contains("runs on node-3"),
            "{}",
            finding.title
        );
        assert!(finding.title.contains("on node-1"), "{}", finding.title);
        assert!(
            report
                .warnings
                .iter()
                .all(|finding| finding.id != "standby-stale")
        );
        assert_eq!(finding.details.len(), 1, "{:?}", finding.details);
        // #3453: no move of the app deletes the copy any more, and nothing
        // takes over meanwhile.
        for part in [
            "with root on node-2",
            "has no standby",
            "neither copy takes over by itself",
        ] {
            assert!(finding.suggestion.contains(part), "{}", finding.suggestion);
        }
        assert!(
            !finding.suggestion.contains("don't move the app"),
            "{}",
            finding.suggestion
        );
        assert_files_out_before_standby_dropped(&finding.suggestion);

        // Review of #3288: the node holding the copy is down as well.
        let mut inputs = db_with(|db| {
            let mut kept = standby(StandbyState::Current, Some(10));
            kept.new_volume = Some(crate::standby::evidence::NewVolume {
                old_home: "node-1".into(),
                now_on: "node-3".into(),
                in_place_volume: None,
            });
            db.standby = Some(kept);
        });
        inputs.cluster.nodes = available(vec![NodeObservation {
            unreachable_since_unix_ms: None,
            node_id: "node-2".to_string(),
            membership_state: "dead".to_string(),
            agent_reachable: false,
        }]);
        let report = diagnose(&inputs);
        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "standby-new-volume")
            .unwrap();
        assert!(
            finding.details[1].starts_with("node-2, which holds that copy, is dead"),
            "{:?}",
            finding.details
        );
    }

    /// The cluster summary sends a member's state as `NodeState` displays
    /// it, in lowercase. The finding compared it with "Alive", so every app
    /// on a new volume was told that the live node holding its old copy was
    /// away. The states here are the ones the server renders.
    #[test]
    fn a_new_volume_says_its_copys_holder_is_away_only_when_it_is() {
        use crate::mustard::NodeState;
        use crate::standby::StandbyState;

        let details_with_holder = |state: NodeState, reachable: bool| {
            let mut inputs = db_with(|db| {
                let mut kept = standby(StandbyState::Current, Some(10));
                kept.new_volume = Some(crate::standby::evidence::NewVolume {
                    old_home: "node-1".into(),
                    now_on: "node-3".into(),
                    in_place_volume: None,
                });
                db.standby = Some(kept);
            });
            inputs.cluster.nodes = available(vec![NodeObservation {
                unreachable_since_unix_ms: None,
                node_id: "node-2".to_string(),
                membership_state: state.to_string(),
                agent_reachable: reachable,
            }]);
            let report = diagnose(&inputs);
            report
                .warnings
                .iter()
                .find(|finding| finding.id == "standby-new-volume")
                .expect("a standby-new-volume warning")
                .details
                .clone()
        };

        assert_eq!(NodeState::Alive.to_string(), "alive");
        let alive = details_with_holder(NodeState::Alive, true);
        assert_eq!(alive.len(), 1, "{alive:?}");
        assert!(
            alive
                .iter()
                .all(|detail| !detail.contains("which holds that copy")),
            "{alive:?}"
        );

        assert_eq!(NodeState::Dead.to_string(), "dead");
        let dead = details_with_holder(NodeState::Dead, false);
        assert_eq!(dead.len(), 2, "{dead:?}");
        assert_eq!(
            dead[1],
            "node-2, which holds that copy, is dead: until it's back, nothing holds the old \
             volume's data"
        );
    }

    /// #3453: back on the node its copy was taken from, the app is said to
    /// run there again, without claiming which volume it has, and still has
    /// no standby; with the app down, the failover isn't offered.
    #[test]
    fn an_app_back_on_its_old_home_says_nothing_copies_it() {
        use crate::standby::StandbyState;
        let back = || {
            let mut kept = standby(StandbyState::Stale, Some(900));
            kept.new_volume = Some(crate::standby::evidence::NewVolume {
                old_home: "node-1".into(),
                now_on: "node-1".into(),
                in_place_volume: None,
            });
            kept.no_failover = Some("started afresh".into());
            kept
        };
        let report = diagnose(&db_with(|db| db.standby = Some(back())));
        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "standby-new-volume")
            .expect("a standby-new-volume warning");
        assert!(
            finding
                .title
                .contains("runs on node-1 again, where its standby's copy was taken"),
            "{}",
            finding.title
        );
        assert!(!finding.title.contains("new volume"), "{}", finding.title);
        for part in ["has no standby", "neither copy takes over by itself"] {
            assert!(finding.suggestion.contains(part), "{}", finding.suggestion);
        }
        assert_files_out_before_standby_dropped(&finding.suggestion);

        let report = diagnose(&a_dead_home(Some(back())));
        for (id, suggestion) in suggestions(&report) {
            assert!(
                !suggestion.contains("relish volumes failover"),
                "{id}: {suggestion}"
            );
        }
    }

    /// Follow-up to #3288: a volume made again in place says so, and where.
    #[test]
    fn a_volume_made_again_in_place_says_where() {
        use crate::standby::StandbyState;
        let report = diagnose(&db_with(|db| {
            let mut kept = standby(StandbyState::Stale, Some(900));
            kept.new_volume = Some(crate::standby::evidence::NewVolume {
                old_home: "node-1".into(),
                now_on: "node-1".into(),
                in_place_volume: Some("/data".into()),
            });
            db.standby = Some(kept);
        }));
        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "standby-new-volume")
            .expect("a standby-new-volume warning");
        assert!(
            finding.title.contains("new volume in place at node-1"),
            "{}",
            finding.title
        );
        assert_files_out_before_standby_dropped(&finding.suggestion);
        assert!(
            finding.details[0].starts_with("new volume in place at node-1: /data was made again"),
            "{:?}",
            finding.details
        );
    }

    /// #2114, the whitepaper's promise: one replica, a managed volume, no
    /// standby and no archives from its node is a warning; archives from
    /// the node, or a node that didn't answer, aren't.
    #[test]
    fn an_unprotected_volume_app_is_a_warning_unless_its_node_archives() {
        let warned = |inputs: &WtfInputs| {
            diagnose(inputs)
                .warnings
                .iter()
                .any(|finding| finding.id == "volume-unprotected")
        };
        let mut inputs = db_with(|db| db.unprotected_volume = true);
        inputs.cluster.archiving_nodes = available(Vec::new());
        assert!(warned(&inputs));
        let finding = diagnose(&inputs)
            .warnings
            .into_iter()
            .find(|finding| finding.id == "volume-unprotected")
            .unwrap();
        assert!(
            finding.suggestion.contains("standby"),
            "{}",
            finding.suggestion
        );
        inputs.cluster.archiving_nodes = available(vec!["node-1".to_string()]);
        assert!(!warned(&inputs));
        inputs.cluster.archiving_nodes = Evidence::Unavailable {
            reason: "node-1 didn't answer".to_string(),
        };
        assert!(!warned(&inputs));
        let protected = db_with(|db| db.unprotected_volume = false);
        assert!(!warned(&protected));
    }

    fn observed(
        phase: crate::bun::health::HealthPhase,
        for_seconds: Option<u64>,
        limit_seconds: Option<u64>,
        withdrawals_last_hour: u32,
    ) -> HealthObservation {
        HealthObservation {
            node: "node-1".to_string(),
            instance: "default__db-0".to_string(),
            health: crate::bun::health::InstanceHealth {
                phase,
                for_seconds,
                limit_seconds,
                probe: "exec pg_isready -q".to_string(),
                last_failure: Some("exited 2".to_string()),
                failing_seconds: None,
                failed_probes: 0,
                max_failed_probes: None,
                withdrawals_last_hour,
            },
        }
    }

    /// #634: an instance flipping between ready and not ready without a
    /// restart is a warning; the new model keeps it running, so it would
    /// otherwise go unnoticed.
    #[test]
    fn an_instance_flapping_between_ready_and_not_ready_is_a_warning() {
        use crate::bun::health::HealthPhase;
        let report = diagnose(&db_with_health(
            vec![observed(HealthPhase::NotReady, Some(5), Some(60), 4)],
            Vec::new(),
        ));
        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "health-flapping")
            .expect("a flapping instance is a warning");
        assert!(
            finding.details[0].contains("withdrawn 4 times"),
            "{finding:?}"
        );

        let calm = diagnose(&db_with_health(
            vec![observed(HealthPhase::Ready, None, None, 3)],
            Vec::new(),
        ));
        assert!(
            calm.warnings
                .iter()
                .all(|finding| finding.id != "health-flapping")
        );
    }

    #[test]
    fn an_instance_given_up_as_never_ready_is_a_warning() {
        let report = diagnose(&db_with_health(
            Vec::new(),
            vec![LaunchFailureObservation {
                node: "node-1".to_string(),
                instance: "default__db-0".to_string(),
                reason: "instance default__db-0 never passed its health check".to_string(),
            }],
        ));
        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "never-ready")
            .expect("a given-up instance is a warning");
        assert!(
            finding
                .suggestion
                .contains("relish agent explain --restart default__db-0")
        );
    }

    /// A slow starter past half its window is a note, not a warning: it may
    /// be a database replaying its log, doing what it said it would.
    #[test]
    fn a_slow_starter_past_half_its_window_is_a_note() {
        use crate::bun::health::HealthPhase;
        let report = diagnose(&db_with_health(
            vec![observed(HealthPhase::Starting, Some(400), Some(600), 0)],
            Vec::new(),
        ));
        let note = report
            .ok
            .iter()
            .find(|ok| ok.id == "health")
            .expect("a note for the slow starter");
        assert!(note.description.contains("starting 6m40s/10m"), "{note:?}");
        let early = diagnose(&db_with_health(
            vec![observed(HealthPhase::Starting, Some(100), Some(600), 0)],
            Vec::new(),
        ));
        assert!(early.ok.iter().all(|ok| ok.id != "health"));
    }

    /// #881: an instance whose binary the node can't run will never start
    /// by waiting. That's critical, and it names the binary and the node.
    #[test]
    fn a_running_app_with_a_refused_sidecar_is_a_warning_naming_the_reason() {
        let mut inputs = healthy_inputs();
        inputs.applications.replicas = available(vec![ReplicaObservation {
            app: "web".to_string(),
            namespace: "default".to_string(),
            desired_replicas: 1,
            placed: BTreeMap::from([("node-1".to_string(), 1)]),
            running: BTreeMap::from([("node-1".to_string(), 1)]),
            unanswered: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: vec![LaunchFailureObservation {
                node: "node-1".to_string(),
                instance: "default__web-0__sidecar-proxy".to_string(),
                reason: "restart of sidecar default__web-0__sidecar-proxy refused".to_string(),
            }],
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }]);

        let report = diagnose(&inputs);

        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "sidecar-refused")
            .expect("a refused sidecar is a warning");
        assert!(
            finding
                .title
                .contains("app web/default runs without a sidecar")
        );
        assert_eq!(
            finding.details,
            [
                "default__web-0__sidecar-proxy on node-1: restart of sidecar \
              default__web-0__sidecar-proxy refused"
            ]
        );
        assert!(
            !report
                .critical
                .iter()
                .any(|finding| finding.id == "launch-failed"),
            "the app itself runs"
        );
    }

    /// #1315: a sidecar that keeps crashing beside a running instance is a
    /// warning naming it, its node and how often it restarted.
    #[test]
    fn a_running_app_with_a_crash_looping_sidecar_is_a_warning() {
        let mut inputs = healthy_inputs();
        inputs.applications.replicas = available(vec![ReplicaObservation {
            app: "web".to_string(),
            namespace: "default".to_string(),
            desired_replicas: 1,
            placed: BTreeMap::from([("node-1".to_string(), 1)]),
            running: BTreeMap::from([("node-1".to_string(), 1)]),
            unanswered: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: vec![crate::relish::wtf::SidecarObservation {
                node: "node-1".to_string(),
                sidecar: "default__web-0__sidecar-logs".to_string(),
                state: crate::bun::agent::SidecarState::Backoff,
                restart_count: 6,
            }],
            exited: Vec::new(),
            launch_failures: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }]);

        let report = diagnose(&inputs);

        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "sidecar-crash-loop")
            .expect("a crash-looping sidecar is a warning");
        assert_eq!(
            finding.title,
            "app web/default runs with a sidecar that keeps crashing: \
             default__web-0__sidecar-logs restarted 6 times"
        );
        assert_eq!(
            finding.details,
            ["default__web-0__sidecar-logs on node-1: backoff after 6 restarts"]
        );
    }

    /// #1315: a sidecar down short of a crash loop, here failing its own
    /// health check, is a warning too: `relish status` reads DEGRADED while
    /// it's down, and `wtf` says which.
    #[test]
    fn a_running_app_with_a_not_ready_sidecar_is_a_warning() {
        let mut inputs = healthy_inputs();
        inputs.applications.replicas = available(vec![ReplicaObservation {
            app: "web".to_string(),
            namespace: "default".to_string(),
            desired_replicas: 1,
            placed: BTreeMap::from([("node-1".to_string(), 1)]),
            running: BTreeMap::from([("node-1".to_string(), 1)]),
            unanswered: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: vec![crate::relish::wtf::SidecarObservation {
                node: "node-1".to_string(),
                sidecar: "default__web-0__sidecar-proxy".to_string(),
                state: crate::bun::agent::SidecarState::NotReady,
                restart_count: 1,
            }],
            crashing_sidecars: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }]);

        let report = diagnose(&inputs);

        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "sidecar-down")
            .expect("a not-ready sidecar is a warning");
        assert_eq!(
            finding.title,
            "app web/default runs with a sidecar that's down: \
             default__web-0__sidecar-proxy is not-ready"
        );
        assert_eq!(
            finding.details,
            ["default__web-0__sidecar-proxy on node-1: not-ready after 1 restarts"]
        );
    }

    #[test]
    fn a_refused_launch_is_critical_and_names_the_binary() {
        let mut inputs = healthy_inputs();
        inputs.applications.replicas = available(vec![ReplicaObservation {
            app: "ghost".to_string(),
            namespace: "default".to_string(),
            desired_replicas: 1,
            placed: BTreeMap::from([("node-1".to_string(), 1)]),
            running: BTreeMap::new(),
            unanswered: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            exited: Vec::new(),
            launch_failures: vec![LaunchFailureObservation {
                node: "node-1".to_string(),
                instance: "default__ghost-0".to_string(),
                reason: "binary not found: /opt/ghost/server".to_string(),
            }],
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }]);

        let report = diagnose(&inputs);

        let finding = report
            .critical
            .iter()
            .find(|finding| finding.id == "launch-failed")
            .expect("a refused launch is critical");
        assert_eq!(
            finding.title,
            "app ghost/default cannot start: binary not found: /opt/ghost/server"
        );
        assert_eq!(
            finding.details,
            ["default__ghost-0 on node-1: binary not found: /opt/ghost/server"]
        );
        assert_eq!(finding.affected_resource, "app.ghost/default");
        assert!(
            !report
                .warnings
                .iter()
                .any(|finding| finding.id == "under-replicated"),
            "the launch failure is the finding, not a generic shortfall"
        );
    }

    /// Z6.7: with one of three frontends gone, `wtf` said every service had a
    /// healthy backend. Under-replication is its own finding, and it names
    /// the nodes whose placements aren't running.
    #[test]
    fn an_app_running_fewer_replicas_than_desired_is_flagged_with_its_placements() {
        let mut inputs = healthy_inputs();
        inputs.applications.replicas = available(vec![ReplicaObservation {
            app: "frontend".to_string(),
            namespace: "default".to_string(),
            desired_replicas: 3,
            placed: BTreeMap::from([
                ("node-1".to_string(), 1),
                ("node-2".to_string(), 1),
                ("node-3".to_string(), 1),
            ]),
            running: BTreeMap::from([("node-1".to_string(), 1), ("node-2".to_string(), 1)]),
            unanswered: vec!["node-3".to_string()],
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }]);

        let report = diagnose(&inputs);

        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "under-replicated")
            .expect("under-replication is a warning");
        assert_eq!(finding.title, "app frontend/default runs 2 of 3 replicas");
        assert_eq!(finding.affected_resource, "app.frontend/default");
        assert_eq!(
            finding.details,
            ["1 replica placed on node-3 is not running (node-3 did not answer)"]
        );
        assert!(!report.ok.iter().any(|ok| ok.id == "replicas"));

        // Placed nowhere yet: the scheduler has no room for them.
        let mut inputs = healthy_inputs();
        inputs.applications.replicas = available(vec![ReplicaObservation {
            app: "frontend".to_string(),
            namespace: "default".to_string(),
            desired_replicas: 3,
            placed: BTreeMap::from([("node-1".to_string(), 2)]),
            running: BTreeMap::from([("node-1".to_string(), 1)]),
            unanswered: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }]);
        let report = diagnose(&inputs);
        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "under-replicated")
            .unwrap();
        assert_eq!(
            finding.details,
            [
                "1 replica placed on node-1 is not running",
                "1 replica has no placement yet"
            ]
        );

        // A node that has left the membership isn't asked at all.
        let mut inputs = healthy_inputs();
        inputs.applications.replicas = available(vec![ReplicaObservation {
            app: "frontend".to_string(),
            namespace: "default".to_string(),
            desired_replicas: 2,
            placed: BTreeMap::from([("node-1".to_string(), 1), ("node-3".to_string(), 1)]),
            running: BTreeMap::from([("node-1".to_string(), 1)]),
            unanswered: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }]);
        let report = diagnose(&inputs);
        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "under-replicated")
            .unwrap();
        assert_eq!(
            finding.details,
            ["1 replica placed on node-3 is not running (node-3 is not a live member)"]
        );
    }

    /// #2826: `ledger` is pinned to node-3, which gossip has declared dead
    /// and node-1 has been unable to reach since `since`. The scheduler
    /// can't move it, so it records the app as short and keeps the
    /// placement. The replica may still run: that's an unknown with its
    /// last known node, not an unschedulable app.
    fn ledger_on_a_dead_node(desired_replicas: u32) -> WtfInputs {
        let mut inputs = healthy_inputs();
        inputs.cluster.nodes = available(vec![
            NodeObservation {
                unreachable_since_unix_ms: None,
                node_id: "node-1".to_string(),
                membership_state: "alive".to_string(),
                agent_reachable: true,
            },
            NodeObservation {
                unreachable_since_unix_ms: Some(1_800_000_000_000),
                node_id: "node-3".to_string(),
                membership_state: "dead".to_string(),
                agent_reachable: false,
            },
        ]);
        inputs.applications.replicas = available(vec![ReplicaObservation {
            app: "ledger".to_string(),
            namespace: "default".to_string(),
            desired_replicas,
            placed: BTreeMap::from([("node-3".to_string(), 1)]),
            running: BTreeMap::new(),
            unanswered: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: Some(crate::bun::diagnostics::ReportedShortfall {
                placed: 0,
                wanted: desired_replicas,
                reason: crate::meat::types::UnplacedReason::NoLabelMatch.into(),
            }),
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }]);
        inputs
    }

    #[test]
    fn an_app_on_a_dead_node_is_unknown_with_its_last_known_node() {
        let report = diagnose(&ledger_on_a_dead_node(1));
        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "replicas-unknown")
            .expect("the unseen replica is a finding");
        assert_eq!(
            finding.title,
            "app ledger: 1 replica on node-3, state unknown since 2027-01-15T08:00:00Z \
             (node unreachable)"
        );
        assert_eq!(
            finding.details,
            [
                "node-3 is dead: whether its replica still runs there is unknown",
                "the scheduler can't move it elsewhere: placed 0 of 1 replicas: no ready \
                 node has its required labels"
            ]
        );
        assert_eq!(finding.affected_resource, "app.ledger/default");
        assert!(
            !report
                .warnings
                .iter()
                .any(|finding| matches!(finding.id.as_str(), "unschedulable" | "under-replicated")),
            "it isn't a scheduling shortfall"
        );
    }

    /// #2862: a dead node whose agent still answers `wtf` directly, as one
    /// cut off from the cluster by a partition or a node-kill fault does,
    /// may report the replica running, because its own Bun restarted it.
    /// The cluster has given up on that node, so the replica doesn't count:
    /// the app is still unknown there, and the node strands it.
    #[test]
    fn a_replica_a_dead_node_reports_running_does_not_count() {
        let mut inputs = ledger_on_a_dead_node(1);
        let mut nodes = inputs.cluster.nodes.value().cloned().unwrap();
        nodes[1].agent_reachable = true;
        inputs.cluster.nodes = available(nodes);
        let mut apps = inputs.applications.replicas.value().cloned().unwrap();
        apps[0].running = BTreeMap::from([("node-3".to_string(), 1)]);
        inputs.applications.replicas = available(apps);

        let report = diagnose(&inputs);

        let ids: Vec<&str> = report.warnings.iter().map(|f| f.id.as_str()).collect();
        assert!(ids.contains(&"replicas-unknown"), "{report:#?}");
        assert!(
            !report.ok.iter().any(|ok| ok.id == "replicas"),
            "an app on a dead node isn't running its desired replicas: {report:#?}"
        );
        let node_dead = report
            .critical
            .iter()
            .find(|finding| finding.id == "node-dead")
            .expect("the dead node is a finding");
        assert_eq!(node_dead.strands, ["app.ledger/default"]);
    }

    /// A second replica with no node at all is a real shortfall, so the app
    /// is unschedulable, as before.
    #[test]
    fn an_app_short_beyond_its_unseen_replicas_stays_unschedulable() {
        let report = diagnose(&ledger_on_a_dead_node(2));
        let ids: Vec<&str> = report.warnings.iter().map(|f| f.id.as_str()).collect();
        assert!(ids.contains(&"unschedulable"), "{ids:?}");
        assert!(!ids.contains(&"replicas-unknown"), "{ids:?}");
    }

    /// #3284: an app with a standby that no node can fence says why, and
    /// the suggestion names what fixes it, not labels or room.
    #[test]
    fn an_app_with_a_standby_no_node_can_fence_says_so() {
        let mut inputs = healthy_inputs();
        inputs.applications.replicas = available(vec![ReplicaObservation {
            app: "db".to_string(),
            namespace: "prod".to_string(),
            desired_replicas: 1,
            placed: BTreeMap::new(),
            running: BTreeMap::new(),
            unanswered: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            unschedulable: Some(crate::bun::diagnostics::ReportedShortfall {
                placed: 0,
                wanted: 1,
                reason: crate::meat::types::UnplacedReason::NoWriterLease.into(),
            }),
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
            volume_held_on: Vec::new(),
        }]);

        let report = diagnose(&inputs);

        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "unschedulable")
            .expect("an app no node can fence is a warning");
        assert!(
            finding.details[0].contains("it has a standby, and no ready node can stop it"),
            "{:?}",
            finding.details
        );
        assert!(
            finding.suggestion.contains("rootful runc"),
            "{}",
            finding.suggestion
        );
    }

    /// #702: an app the scheduler placed only in part is its own finding,
    /// saying how much is placed and why the rest has no node.
    #[test]
    fn an_unschedulable_app_says_why_its_replicas_have_no_node() {
        let mut inputs = healthy_inputs();
        let reason = "placed 1 of 3 replicas: no ready node has its required labels";
        inputs.applications.replicas = available(vec![ReplicaObservation {
            app: "web".to_string(),
            namespace: "prod".to_string(),
            desired_replicas: 3,
            placed: BTreeMap::from([("node-1".to_string(), 1)]),
            running: BTreeMap::from([("node-1".to_string(), 1)]),
            unanswered: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: Some(crate::bun::diagnostics::ReportedShortfall {
                placed: 1,
                wanted: 3,
                reason: crate::meat::types::UnplacedReason::NoLabelMatch.into(),
            }),
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }]);

        let report = diagnose(&inputs);

        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "unschedulable")
            .expect("a short app is a warning");
        assert_eq!(
            finding.title,
            "app web/prod is unschedulable: 1 of 3 replicas running"
        );
        assert_eq!(finding.details, [reason]);
        assert_eq!(finding.affected_resource, "app.web/prod");
        assert!(
            !report
                .warnings
                .iter()
                .any(|finding| finding.id == "under-replicated"),
            "the unschedulable finding replaces the generic one"
        );
    }

    /// Three nodes with `node-3` dead, and `api` placed only on it, its
    /// one replica not running. `unschedulable` is what the scheduler
    /// recorded for it, if anything.
    fn inputs_with_an_app_on_a_dead_node(
        unschedulable: Option<crate::meat::types::Unschedulable>,
    ) -> WtfInputs {
        let mut inputs = healthy_inputs();
        let node = |id: &str, state: &str, reachable| NodeObservation {
            unreachable_since_unix_ms: None,
            node_id: id.to_string(),
            membership_state: state.to_string(),
            agent_reachable: reachable,
        };
        inputs.cluster.nodes = available(vec![
            node("node-1", "alive", true),
            node("node-2", "alive", true),
            node("node-3", "dead", false),
        ]);
        inputs.applications.services = available(vec![ServiceObservation {
            app: "api".to_string(),
            namespace: "default".to_string(),
            desired_replicas: 1,
            healthy_backends: 0,
            total_backends: 1,
        }]);
        inputs.applications.replicas = available(vec![ReplicaObservation {
            app: "api".to_string(),
            namespace: "default".to_string(),
            desired_replicas: 1,
            placed: BTreeMap::from([("node-3".to_string(), 1)]),
            running: BTreeMap::new(),
            unanswered: vec!["node-3".to_string()],
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: unschedulable.map(Into::into),
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }]);
        inputs
    }

    /// #2809: an app pinned to a node that died reported `unschedulable` and
    /// `no-backends` beside the node's `node-dead`, as three problems, and
    /// agents chased the symptom. They're one: the node ranks first and
    /// names the app, and the app's findings keep their ids and name the
    /// node as their cause. Since #2826 the app's replica there reads as
    /// `replicas-unknown`, which already names the node, so it gains only
    /// the `cause`.
    #[test]
    fn a_dead_node_ranks_first_and_names_the_app_pinned_to_it() {
        let report = diagnose(&inputs_with_an_app_on_a_dead_node(Some(
            crate::meat::types::Unschedulable {
                placed: 0,
                wanted: 1,
                reason: crate::meat::types::UnplacedReason::NoLabelMatch,
            },
        )));

        let node = &report.critical[0];
        assert_eq!(
            (node.id.as_str(), node.affected_resource.as_str()),
            ("node-dead", "node.node-3"),
            "{:#?}",
            report.critical
        );
        assert_eq!(node.strands, ["app.api/default"]);
        assert!(
            node.details.contains(
                &"strands app api/default (pinned to it); its findings follow from this one"
                    .to_string()
            ),
            "{:?}",
            node.details
        );
        assert_eq!(node.cause, None);

        let cause = Some(WtfCause {
            id: "node-dead".to_string(),
            affected_resource: "node.node-3".to_string(),
            relation: CauseRelation::Pinned,
        });
        let no_backends = report
            .critical
            .iter()
            .position(|finding| finding.id == "no-backends")
            .expect("the symptom is still reported");
        assert_eq!(
            no_backends,
            report.critical.len() - 1,
            "a finding with a cause ranks below every finding without one: {:#?}",
            report.critical
        );
        let backends = &report.critical[no_backends];
        assert_eq!(backends.affected_resource, "app.api/default");
        assert_eq!(backends.cause, cause);
        assert_eq!(
            backends.details.last().unwrap(),
            "caused by node node-3, which is dead: no live node has the app's required \
             labels, so it's pinned there and has nowhere else to go"
        );
        assert!(
            backends.suggestion.starts_with("start with node node-3"),
            "{}",
            backends.suggestion
        );
        assert!(backends.strands.is_empty());

        let unknown = report
            .warnings
            .iter()
            .find(|finding| finding.id == "replicas-unknown")
            .expect("the unseen replica is reported");
        assert_eq!(unknown.affected_resource, "app.api/default");
        assert_eq!(unknown.cause, cause);
        assert!(
            unknown
                .details
                .iter()
                .all(|line| !line.starts_with("caused by")),
            "the finding names the node already: {:?}",
            unknown.details
        );
        assert!(
            unknown.suggestion.starts_with("look at node-3"),
            "{}",
            unknown.suggestion
        );
        assert!(unknown.strands.is_empty());
        assert!(
            report.warnings.iter().all(|finding| !matches!(
                finding.id.as_str(),
                "under-replicated" | "unschedulable"
            )),
            "{:#?}",
            report.warnings
        );
    }

    /// #2809: an app whose replica was on the dead node, and which the
    /// scheduler can still move, waits for the replacement; the node is its
    /// cause all the same. (#2826: the replica reads as unknown, not lost.)
    #[test]
    fn replicas_lost_with_a_dead_node_name_it_as_their_cause() {
        let report = diagnose(&inputs_with_an_app_on_a_dead_node(None));

        let under = report
            .warnings
            .iter()
            .find(|finding| finding.id == "replicas-unknown")
            .expect("one replica is unseen");
        let cause = under.cause.as_ref().expect("the dead node is the cause");
        assert_eq!(cause.affected_resource, "node.node-3");
        assert_eq!(cause.relation, CauseRelation::AwaitingReplacement);
        let node = report
            .critical
            .iter()
            .find(|finding| finding.id == "node-dead")
            .unwrap();
        assert_eq!(node.strands, ["app.api/default"]);
    }

    /// An app on live nodes has nothing to do with a dead one.
    #[test]
    fn an_app_on_live_nodes_has_no_cause_beside_a_dead_node() {
        let mut inputs = inputs_with_an_app_on_a_dead_node(None);
        inputs.applications.replicas = available(vec![ReplicaObservation {
            app: "api".to_string(),
            namespace: "default".to_string(),
            desired_replicas: 2,
            placed: BTreeMap::from([("node-1".to_string(), 2)]),
            running: BTreeMap::from([("node-1".to_string(), 1)]),
            unanswered: vec!["node-3".to_string()],
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }]);

        let report = diagnose(&inputs);

        assert!(
            report
                .critical
                .iter()
                .chain(&report.warnings)
                .all(|finding| finding.cause.is_none() && finding.strands.is_empty()),
            "{report:#?}"
        );
    }

    /// #2763: a run waiting because every node is withheld is a warning
    /// naming the nodes and why; with none waiting there's no row at all.
    #[test]
    fn a_job_run_waiting_on_withheld_nodes_is_a_warning_naming_them() {
        let mut inputs = healthy_inputs();
        inputs.cluster.job_waits = available(vec![crate::relish::wtf::JobWaitObservation {
            batch_id: 7,
            name: "nightly".to_string(),
            namespace: "ops".to_string(),
            reason: "every node that could run it is withheld from new work: \
                     node-1 (not ready)"
                .to_string(),
            nodes: vec!["node-1 (not ready)".to_string()],
        }]);
        let report = diagnose(&inputs);
        let finding = finding_on(&report, "jobs-waiting-on-nodes", "job.nightly/ops")
            .expect("a waiting run is a warning");
        assert_eq!(
            finding.title,
            "job run 7 (ops/nightly) waits: every node that could run it is withheld"
        );
        assert_eq!(finding.details, vec!["node-1 (not ready)".to_string()]);
        assert!(report.critical.is_empty());

        let healthy = diagnose(&healthy_inputs());
        assert!(finding_on(&healthy, "jobs-waiting-on-nodes", "job.nightly/ops").is_none());
        assert!(!healthy.ok.iter().any(|ok| ok.id == "jobs"));
    }

    /// An assessment where `web` runs one replica on node-1 and declares
    /// `survive_node_loss`, `api` runs two, and `db` declares a zone goal on
    /// nodes without the label.
    fn resilience_assessment() -> crate::cluster::resilience::Assessment {
        use crate::cluster::resilience::{
            AppAssessment, Assessment, CouncilMargin, DataOutcome, Goal, GoalAssessment, Loss,
            LossOutcome, Replacement, Serving, Verdict,
        };
        let outcome = |node: &str, serving| LossOutcome {
            loss: Loss::Node { node: node.into() },
            serving,
            replacement: Replacement::Restored {
                onto: vec!["node-3".into()],
            },
            data: DataOutcome::NotAtRisk,
            council_keeps_quorum: Some(true),
        };
        let app = |name: &str, nodes: &[&str], goals, losses| AppAssessment {
            app: crate::meat::types::AppId::new(name, "default"),
            placed: u32::try_from(nodes.len()).unwrap(),
            nodes: nodes.iter().map(|node| node.to_string()).collect(),
            daemon: false,
            volume: false,
            unknown: None,
            goals,
            losses,
        };
        let web_loss = outcome("node-1", Serving::Stops);
        Assessment {
            unknown: None,
            council: CouncilMargin {
                voters: vec!["node-1".into(), "node-2".into(), "node-3".into()],
                answering: vec!["node-1".into(), "node-2".into(), "node-3".into()],
                majority: 2,
            },
            apps: vec![
                app(
                    "web",
                    &["node-1"],
                    vec![GoalAssessment {
                        goal: Goal::SurviveNodeLoss,
                        verdict: Verdict::NotMet {
                            reasons: vec![web_loss.describe()],
                        },
                        caveat: None,
                    }],
                    vec![web_loss],
                ),
                app(
                    "api",
                    &["node-1", "node-2"],
                    Vec::new(),
                    vec![
                        outcome("node-1", Serving::Keeps { replicas: 1 }),
                        outcome("node-2", Serving::Keeps { replicas: 1 }),
                    ],
                ),
                app(
                    "db",
                    &["node-2"],
                    vec![GoalAssessment {
                        goal: Goal::SpreadAcross {
                            label: "zone".into(),
                        },
                        verdict: Verdict::Unknown {
                            reason: "node-2 has no `zone` label".into(),
                        },
                        caveat: None,
                    }],
                    vec![outcome("node-2", Serving::Stops)],
                ),
            ],
        }
    }

    /// #631: a declared goal the cluster can't meet is a warning naming the
    /// loss it doesn't come through; one the evidence can't judge is
    /// unknown; an app without a goal raises nothing.
    #[test]
    fn an_unmet_resilience_goal_is_a_warning_and_an_unjudged_one_unknown() {
        let mut inputs = healthy_inputs();
        inputs.cluster.resilience = available(resilience_assessment());
        let report = diagnose(&inputs);
        let finding = finding_on(&report, "resilience-goal-unmet", "app.web/default")
            .expect("an unmet goal is a warning");
        assert_eq!(
            finding.title,
            "app default/web doesn't meet its goal survive_node_loss"
        );
        assert_eq!(
            finding.details,
            [
                "if node-1 dies: it stops serving: every replica is there, and node-3 takes the replacement"
            ]
        );
        assert!(finding.suggestion.contains("relish inspect web"));
        // Its council keeps a majority, so the council isn't the remedy.
        assert!(
            !finding.suggestion.contains("council"),
            "{}",
            finding.suggestion
        );
        assert!(finding_on(&report, "resilience-goal-unmet", "app.api/default").is_none());
        let unknown = report
            .unknown
            .iter()
            .find(|unknown| unknown.source == "resilience")
            .expect("an unjudged goal is unknown");
        assert_eq!(unknown.affected_resource, "app.db/default");
        assert!(unknown.reason.contains("no `zone` label"), "{unknown:?}");
        assert!(!report.ok.iter().any(|ok| ok.id == "resilience"));

        // `--app api` leaves the others out, and api has nothing unmet.
        inputs.app = Some("api".into());
        let report = diagnose(&inputs);
        assert!(finding_on(&report, "resilience-goal-unmet", "app.web/default").is_none());
        let ok = report.ok.iter().find(|ok| ok.id == "resilience").unwrap();
        assert_eq!(
            ok.description,
            "apps that keep serving whichever node dies: 1 of 1"
        );
    }

    /// #631: with every goal met, the OK row names the apps that would stop
    /// serving, and with no app there's no row.
    #[test]
    fn the_resilience_row_names_the_apps_one_node_would_stop() {
        let mut assessment = resilience_assessment();
        for app in &mut assessment.apps {
            app.goals.clear();
        }
        let mut inputs = healthy_inputs();
        inputs.cluster.resilience = available(assessment);
        let report = diagnose(&inputs);
        let ok = report.ok.iter().find(|ok| ok.id == "resilience").unwrap();
        assert_eq!(
            ok.description,
            "apps that keep serving whichever node dies: 1 of 3; losing one node would stop \
             default/web, default/db (`relish inspect APP` says which node and whether it \
             comes back)"
        );
        assert!(
            report
                .warnings
                .iter()
                .all(|w| w.id != "resilience-goal-unmet")
        );

        let healthy = diagnose(&healthy_inputs());
        assert!(!healthy.ok.iter().any(|ok| ok.id == "resilience"));
    }

    /// #3258: an app with a replica on a reaped node is one UNKNOWN row
    /// naming the node, whatever its goals, and the others are judged as
    /// usual: the OK row counts only the apps it could assess.
    #[test]
    fn an_app_on_a_reaped_node_is_unknown_and_the_rest_are_judged() {
        let mut assessment = resilience_assessment();
        let reason = "node-4 holds a replica but sent no fresh report, so whether it still runs \
                      is unknown";
        for app in &mut assessment.apps {
            if app.app.name == "web" {
                app.unknown = Some(reason.into());
                app.losses.clear();
                for goal in &mut app.goals {
                    goal.verdict = crate::cluster::resilience::Verdict::Unknown {
                        reason: reason.into(),
                    };
                }
            } else {
                app.goals.clear();
            }
        }
        let mut inputs = healthy_inputs();
        inputs.cluster.resilience = available(assessment);
        let report = diagnose(&inputs);
        let unknown: Vec<_> = report
            .unknown
            .iter()
            .filter(|unknown| unknown.source == "resilience")
            .collect();
        assert_eq!(unknown.len(), 1, "{unknown:?}");
        assert_eq!(unknown[0].affected_resource, "app.web/default");
        assert_eq!(unknown[0].reason, format!("app default/web: {reason}"));
        assert!(finding_on(&report, "resilience-goal-unmet", "app.web/default").is_none());
        let ok = report.ok.iter().find(|ok| ok.id == "resilience").unwrap();
        assert_eq!(
            ok.description,
            "apps that keep serving whichever node dies: 1 of 2 (1 more unknown, each in its \
             own UNKNOWN row); losing one node would stop default/db (`relish inspect APP` \
             says which node and whether it comes back)"
        );

        // `--app web` has only the unknown row.
        inputs.app = Some("web".into());
        let report = diagnose(&inputs);
        assert!(!report.ok.iter().any(|ok| ok.id == "resilience"));
        assert!(
            report
                .unknown
                .iter()
                .any(|unknown| unknown.affected_resource == "app.web/default")
        );
    }

    /// #3305: an app its standby brings back is told apart from one a
    /// node's loss stops for good, and a goal unmet because the standby
    /// won't take over points at why.
    #[test]
    fn the_resilience_row_says_which_apps_their_standby_brings_back() {
        use crate::cluster::resilience::{DataOutcome, Goal, GoalAssessment, Replacement, Verdict};
        let mut assessment = resilience_assessment();
        for app in &mut assessment.apps {
            app.goals.clear();
        }
        let db = &mut assessment.apps[2];
        db.volume = true;
        db.losses[0].replacement = Replacement::FailsOver {
            onto: "node-3".into(),
            after_secs: 120,
            max_loss_secs: 300,
        };
        db.losses[0].data = DataOutcome::StandbyCopy {
            node: "node-2".into(),
            standby: "node-3".into(),
            copy_age_secs: 100,
        };
        let mut inputs = healthy_inputs();
        inputs.cluster.resilience = available(assessment.clone());
        let report = diagnose(&inputs);
        let ok = report.ok.iter().find(|ok| ok.id == "resilience").unwrap();
        assert_eq!(
            ok.description,
            "apps that keep serving whichever node dies: 1 of 3; losing one node would stop \
             default/web (`relish inspect APP` says which node and whether it comes back); \
             default/db would stop until its standby takes over"
        );

        let db = &mut assessment.apps[2];
        db.losses[0].replacement = Replacement::WaitsForVolume {
            node: "node-2".into(),
            no_failover: vec!["the app says failover = \"manual\"".into()],
            by_hand: None,
        };
        db.goals = vec![GoalAssessment {
            goal: Goal::SurviveNodeLoss,
            verdict: Verdict::NotMet {
                reasons: vec![db.losses[0].describe()],
            },
            caveat: None,
        }];
        inputs.cluster.resilience = available(assessment);
        let report = diagnose(&inputs);
        let finding = finding_on(&report, "resilience-goal-unmet", "app.db/default").unwrap();
        assert!(
            finding.details[0].contains("its standby doesn't take over, as the app says"),
            "{:?}",
            finding.details
        );
        assert!(
            finding
                .suggestion
                .contains("what keeps its standby from taking over"),
            "{}",
            finding.suggestion
        );
    }

    /// #631: an assessment the leader couldn't make is an UNKNOWN row with
    /// its reason, never a quiet pass.
    #[test]
    fn an_assessment_the_leader_couldnt_make_is_unknown() {
        let mut inputs = healthy_inputs();
        inputs.cluster.resilience = Evidence::Unavailable {
            reason: "the leader has no fresh evidence from every node (node-3 is dead)".into(),
        };
        let report = diagnose(&inputs);
        let unknown = report
            .unknown
            .iter()
            .find(|unknown| unknown.source == "resilience")
            .unwrap();
        assert!(unknown.reason.contains("node-3 is dead"));
        assert_eq!(unknown.affected_resource, "cluster");
    }

    /// #326: an app its namespace quota keeps unplaced is its own finding,
    /// naming the quota, not a vague under-replication.
    #[test]
    fn an_over_quota_app_is_flagged_with_the_quota_that_blocks_it() {
        let mut inputs = healthy_inputs();
        let reason = "namespace \"prod\" would exceed CPU quota: 0+1600 > 1000m";
        inputs.applications.replicas = available(vec![ReplicaObservation {
            app: "greedy".to_string(),
            namespace: "prod".to_string(),
            desired_replicas: 2,
            placed: BTreeMap::new(),
            running: BTreeMap::new(),
            unanswered: Vec::new(),
            blocked: Some(reason.to_string()),
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }]);

        let report = diagnose(&inputs);

        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "quota-blocked")
            .expect("a quota-blocked app is a warning");
        assert_eq!(
            finding.title,
            "app greedy/prod is not placed: its namespace quota has no room"
        );
        assert_eq!(finding.details, [reason]);
        assert_eq!(finding.affected_resource, "app.greedy/prod");
        assert!(finding.suggestion.contains("[namespace.prod]"));
        assert!(
            !report
                .warnings
                .iter()
                .any(|finding| finding.id == "under-replicated"),
            "the quota finding replaces the generic one"
        );
        assert!(!report.ok.iter().any(|ok| ok.id == "replicas"));
    }

    /// #692: a failed rollout is a warning naming the node, the reason and
    /// the way out, and it doesn't hide the app's other findings.
    #[test]
    fn a_failed_rollout_is_a_warning_that_says_how_to_clear_it() {
        let mut inputs = healthy_inputs();
        inputs.applications.replicas = available(vec![ReplicaObservation {
            app: "api".to_string(),
            namespace: "default".to_string(),
            desired_replicas: 1,
            placed: BTreeMap::from([("node-1".to_string(), 1)]),
            running: BTreeMap::from([("node-1".to_string(), 1)]),
            unanswered: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: None,
            rollout_failed: Some(crate::meat::deploy_types::RolloutFailure {
                fingerprint: "abc".to_string(),
                node: "node-1".to_string(),
                reason: "api-g1-0 failed its health check".to_string(),
                at_unix_ms: 1,
            }),
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }]);

        let report = diagnose(&inputs);

        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "rollout-failed")
            .expect("a failed rollout is a warning");
        assert_eq!(
            finding.title,
            "app api/default's rollout failed on node-1; its other nodes stay on the previous spec"
        );
        assert_eq!(finding.details, ["api-g1-0 failed its health check"]);
        assert!(finding.suggestion.contains("relish rollback api"));
        assert!(report.ok.iter().any(|ok| ok.id == "replicas"));
    }

    /// #632: an app whose last recovery rehearsal failed is a warning with
    /// the code and the cleanup; a passing or running one says nothing.
    #[test]
    fn a_failed_rehearsal_is_a_warning_and_a_pass_is_quiet() {
        let observation = |last: crate::rehearsal::LastRehearsal| ReplicaObservation {
            app: "db".to_string(),
            namespace: "default".to_string(),
            desired_replicas: 1,
            placed: BTreeMap::from([("node-1".to_string(), 1)]),
            running: BTreeMap::from([("node-1".to_string(), 1)]),
            unanswered: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            cpu_autoscale: None,
            last_rehearsal: Some(last),
            standby: None,
            unprotected_volume: false,
            volume_held_on: Vec::new(),
        };
        let last = |outcome, cleanup| crate::rehearsal::LastRehearsal {
            id: "5f0c2a9d".to_string(),
            started_at_unix_ms: 1_766_000_000_000,
            finished_at_unix_ms: Some(1_766_000_060_000),
            recovery_point_unix_ms: Some(1_765_990_000_000),
            outcome,
            cleanup,
        };
        let mut inputs = healthy_inputs();
        inputs.applications.replicas = available(vec![observation(last(
            crate::rehearsal::LastOutcome::Failed {
                code: "wrong_key".to_string(),
                reason: "sealed under another master key".to_string(),
            },
            crate::rehearsal::LastCleanup::Unconfirmed {
                reason: "timed out".to_string(),
            },
        ))]);
        let report = diagnose(&inputs);
        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "rehearsal-failed")
            .expect("a failed rehearsal is a warning");
        assert_eq!(
            finding.title,
            "app db/default's last recovery rehearsal failed (wrong_key)"
        );
        assert!(finding.details[0].contains("sealed under another master key"));
        assert!(
            finding
                .details
                .iter()
                .any(|d| d.contains("wasn't confirmed gone"))
        );
        assert!(finding.suggestion.contains("relish snapshot rehearse db"));

        for outcome in [
            crate::rehearsal::LastOutcome::Passed,
            crate::rehearsal::LastOutcome::Running,
        ] {
            let mut inputs = healthy_inputs();
            inputs.applications.replicas = available(vec![observation(last(
                outcome,
                crate::rehearsal::LastCleanup::Pending,
            ))]);
            let report = diagnose(&inputs);
            assert!(
                !report.warnings.iter().any(|f| f.id == "rehearsal-failed"),
                "{:?}",
                report.warnings
            );
        }
    }

    /// #3082: a rollout step held by a node out of the cluster is a warning
    /// that names the node and both ways out.
    #[test]
    fn a_rollout_waiting_on_a_node_out_of_the_cluster_is_a_warning() {
        let mut inputs = healthy_inputs();
        inputs.applications.replicas = available(vec![ReplicaObservation {
            app: "api".to_string(),
            namespace: "default".to_string(),
            desired_replicas: 1,
            placed: BTreeMap::from([("node-1".to_string(), 1)]),
            running: BTreeMap::from([("node-1".to_string(), 1)]),
            unanswered: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: vec![crate::cluster::rollout::RolloutWait {
                node: "node-2".to_string(),
                rollout: 3,
                granted_at_unix_ms: 1_000,
                reason: Default::default(),
                os_rollout: None,
            }],
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }]);

        let report = diagnose(&inputs);

        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "rollout-waiting")
            .expect("a step held by an absent node is a warning");
        assert_eq!(
            finding.title,
            "app api/default's rollout 3 waits on node-2, which is out of the cluster"
        );
        assert!(
            finding
                .suggestion
                .contains("relish decommission-node node-2")
        );
    }

    /// #3098: a rollout that passes over a node a drain is emptying is a
    /// warning that names the node and where to look.
    #[test]
    fn a_rollout_waiting_for_a_drain_is_a_warning() {
        let mut inputs = healthy_inputs();
        inputs.applications.replicas = available(vec![ReplicaObservation {
            app: "api".to_string(),
            namespace: "default".to_string(),
            desired_replicas: 1,
            placed: BTreeMap::from([("node-1".to_string(), 1)]),
            running: BTreeMap::from([("node-1".to_string(), 1)]),
            unanswered: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: vec![crate::cluster::rollout::RolloutWait {
                node: "node-2".to_string(),
                rollout: 3,
                granted_at_unix_ms: 1_000,
                reason: crate::cluster::rollout::RolloutWaitReason::Drain,
                os_rollout: None,
            }],
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }]);

        let report = diagnose(&inputs);

        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "rollout-waiting-for-drain")
            .expect("a rollout waiting for a drain is a warning");
        assert_eq!(
            finding.title,
            "app api/default's rollout 3 waits for the drain of node-2"
        );
        assert!(finding.suggestion.contains("relish drain status node-2"));
    }

    /// #3309: after a council recovery, a volume app whose home came back
    /// on an empty disk isn't started there. That's an outage only the
    /// operator ends, so it's critical, and it names both ways out.
    #[test]
    fn a_volume_app_held_after_a_recovery_is_critical_and_names_both_ways_out() {
        let mut inputs = healthy_inputs();
        let mut held = ReplicaObservation {
            app: "db".to_string(),
            namespace: "prod".to_string(),
            desired_replicas: 1,
            placed: BTreeMap::from([("node-01".to_string(), 1)]),
            running: BTreeMap::new(),
            unanswered: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: vec!["node-01".to_string()],
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            cpu_autoscale: None,
        };
        inputs.applications.replicas = available(vec![held.clone()]);

        let report = diagnose(&inputs);

        let finding = report
            .critical
            .iter()
            .find(|finding| finding.id == "volume-held-after-recovery")
            .expect("a held volume app is critical");
        assert_eq!(
            finding.title,
            "app db/prod isn't started: after the council recovery, node-01 starts it only \
             on the volume it had there"
        );
        for way_out in [
            "relish snapshot restore db -n prod --from URL --to node-01",
            "relish stop db --namespace prod",
            "relish apply",
        ] {
            assert!(
                finding.suggestion.contains(way_out),
                "{way_out}: {}",
                finding.suggestion
            );
        }
        assert!(
            !report
                .warnings
                .iter()
                .any(|finding| finding.id == "under-replicated"),
            "the hold replaces the generic finding"
        );

        // Running on the volume it kept, it has nothing to report.
        held.running = BTreeMap::from([("node-01".to_string(), 1)]);
        inputs.applications.replicas = available(vec![held]);
        let report = diagnose(&inputs);
        assert!(
            !report
                .critical
                .iter()
                .any(|finding| finding.id == "volume-held-after-recovery")
        );
    }

    /// #3454: a volume app waiting to hear its home's labels says so. For the
    /// first minute that's gossip settling, a warning; after it, something
    /// stops the node's gossip, and the app is down until it's mended.
    #[test]
    fn a_volume_app_waiting_for_its_homes_labels_says_why() {
        let report_after = |for_secs, running: u32| {
            let mut inputs = healthy_inputs();
            let mut app = inputs.applications.replicas.value().unwrap()[0].clone();
            app.app = "db".to_string();
            app.namespace = "prod".to_string();
            app.desired_replicas = 1;
            app.placed = BTreeMap::new();
            app.running = BTreeMap::from([("node-2".to_string(), running)]);
            app.volume_home_problem = VolumeHomeProblem::Problem(HomeProblem {
                for_secs,
                ..HomeProblem::new(0, "node-2", HomeProblemCode::LabelsUnheard)
            });
            inputs.applications.replicas = available(vec![app]);
            diagnose(&inputs)
        };
        let is_it = |finding: &&WtfFinding| finding.id == "volume-home-unheard";

        let report = report_after(5, 0);
        let finding = report.warnings.iter().find(is_it).expect("a warning");
        assert_eq!(
            finding.title,
            "app db/prod waits for node-2, which holds its volume: it hasn't said yet which \
             labels it has (for at least 5s) (0 of 1 replicas running)"
        );
        assert!(
            finding.suggestion.contains("wait"),
            "{}",
            finding.suggestion
        );
        assert!(
            !report
                .warnings
                .iter()
                .any(|finding| finding.id == "under-replicated")
        );

        let report = report_after(60, 0);
        let finding = report.critical.iter().find(is_it).expect("critical");
        assert!(
            finding.title.contains("for at least 1m"),
            "{}",
            finding.title
        );
        assert!(finding.suggestion.contains("UDP"), "{}", finding.suggestion);

        let report = report_after(300, 1);
        assert!(
            !report
                .critical
                .iter()
                .chain(&report.warnings)
                .any(|f| is_it(&f))
        );
    }

    /// Diagnose `db` in `prod`, which requires `disk=ssd` and has its volume
    /// on `node-2`, which lacks it, with `placed` replicas there, all running.
    fn diagnose_mislabelled(placed: u32, matching: &[&str]) -> WtfReport {
        let mut inputs = healthy_inputs();
        let mut app = inputs.applications.replicas.value().unwrap()[0].clone();
        app.app = "db".to_string();
        app.namespace = "prod".to_string();
        app.placed = (placed > 0)
            .then(|| ("node-2".to_string(), placed))
            .into_iter()
            .collect();
        app.running = app.placed.clone();
        if placed == 0 {
            app.volume_home_problem = home_problem("node-2", HomeProblemCode::LabelsDiffer);
        }
        inputs.applications.replicas = available(vec![app]);
        inputs.applications.mislabelled_homes = available(vec![MislabelledHomeObservation {
            node: "node-2".to_string(),
            app: "db".to_string(),
            namespace: "prod".to_string(),
            missing: vec!["disk=ssd".to_string()],
            matching: matching.iter().map(|node| node.to_string()).collect(),
        }]);
        diagnose(&inputs)
    }

    /// #3457: a running volume app on a node without a label it requires
    /// stays there, and a warning says so: the app, the node, the label, and
    /// both ways out.
    #[test]
    fn a_running_volume_app_on_a_node_without_its_label_is_a_warning() {
        let report = diagnose_mislabelled(1, &["node-1", "node-3"]);
        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "placement-label-mismatch")
            .expect("a warning");
        assert_eq!(
            finding.title,
            "app db/prod stays on node-2, which holds its volume but doesn't have disk=ssd"
        );
        assert!(
            finding.details[1].ends_with("requires: node-1, node-3"),
            "{:?}",
            finding.details
        );
        for way in [
            "`relish move prod/db --to node-1`",
            "`placement.required`",
            "`[node] labels`",
        ] {
            assert!(finding.suggestion.contains(way), "{}", finding.suggestion);
        }
        assert!(report.critical.is_empty(), "{:?}", report.critical);
    }

    /// The same app with no placement is down until somebody acts (#3457), so
    /// it's critical, and it's the one finding about its replicas. A move
    /// can't be the first step: there's no placed replica to move.
    #[test]
    fn a_volume_app_waiting_for_a_node_without_its_label_is_critical() {
        let report = diagnose_mislabelled(0, &[]);
        let finding = report
            .critical
            .iter()
            .find(|finding| finding.id == "volume-home-mislabelled")
            .expect("critical");
        assert_eq!(
            finding.title,
            "app db/prod waits for node-2, which holds its volume: it doesn't have the labels the \
             app requires (0 of 1 replicas running)"
        );
        for detail in ["node-2 doesn't have disk=ssd", "no live node"] {
            assert!(
                finding.details.iter().any(|line| line.contains(detail)),
                "no {detail:?}: {:?}",
                finding.details
            );
        }
        let suggestion = &finding.suggestion;
        let change = suggestion.find("`placement.required`").expect("a change");
        let step = suggestion.find("`relish move prod/db").expect("a move");
        assert!(change < step, "{suggestion}");
        assert!(
            !report
                .warnings
                .iter()
                .any(|finding| finding.id == "under-replicated"),
            "{:?}",
            report.warnings
        );
    }

    /// `db` with no placement and nothing running, waiting for node-3 because
    /// of `code`.
    fn waiting_for_node_3(code: HomeProblemCode) -> WtfInputs {
        db_with(|db| {
            db.placed = BTreeMap::new();
            db.running = BTreeMap::new();
            db.volume_home_problem = home_problem("node-3", code);
        })
    }

    /// The one finding about `db`'s replicas, and whether it's critical.
    fn finding_about_db(report: &WtfReport) -> (bool, WtfFinding) {
        let about = |findings: &[WtfFinding]| {
            findings
                .iter()
                .filter(|finding| {
                    finding.id.starts_with("volume-home-") || finding.id == "under-replicated"
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        let (critical, warnings) = (about(&report.critical), about(&report.warnings));
        assert_eq!(
            critical.len() + warnings.len(),
            1,
            "{critical:?} {warnings:?}"
        );
        let is_critical = !critical.is_empty();
        (
            is_critical,
            critical.into_iter().chain(warnings).next().unwrap(),
        )
    }

    /// #3485: an app that waits for its volume's node was "under-replicated"
    /// for five of the seven reasons, with the app's logs as the next step.
    /// Each reason has its own finding, which says it in the leader's words
    /// and names what ends the wait. A reason a later release adds isn't
    /// guessed at.
    #[test]
    fn each_reason_an_app_waits_for_its_volumes_node_has_its_own_finding() {
        for (code, id, critical, step) in [
            (
                HomeProblemCode::Away,
                "volume-home-away",
                true,
                "bring node-3 back",
            ),
            (
                HomeProblemCode::LabelsUnheard,
                "volume-home-unheard",
                false,
                "wait",
            ),
            (
                HomeProblemCode::LabelsDiffer,
                "volume-home-mislabelled",
                true,
                "`placement.required`",
            ),
            (
                HomeProblemCode::Unreported,
                "volume-home-unreported",
                false,
                "wait",
            ),
            (
                HomeProblemCode::NotReady,
                "volume-home-not-ready",
                false,
                "`relish nodes`",
            ),
            (
                HomeProblemCode::Cordoned,
                "volume-home-cordoned",
                true,
                "`relish uncordon node-3`",
            ),
            (
                HomeProblemCode::NoRoom,
                "volume-home-full",
                true,
                "make room on node-3",
            ),
            (
                HomeProblemCode::Other("disk_failing".to_string()),
                "volume-home-problem",
                true,
                "upgrade `relish`",
            ),
        ] {
            let words = HomeProblem::new(0, "node-3", code.clone()).describe();
            let report = diagnose(&waiting_for_node_3(code));
            let (is_critical, finding) = finding_about_db(&report);
            assert_eq!((finding.id.as_str(), is_critical), (id, critical));
            assert_eq!(
                finding.title,
                format!("app db/default {words} (0 of 1 replicas running)")
            );
            assert!(
                finding.suggestion.contains(step),
                "{id}: {}",
                finding.suggestion
            );
            assert!(
                finding
                    .details
                    .iter()
                    .any(|line| line.contains("its volume would be empty")),
                "{id}: {:?}",
                finding.details
            );
            assert!(!report.ok.iter().any(|ok| ok.id == "replicas"), "{id}");
        }
    }

    /// Three waits normally end within seconds, and are warnings until
    /// they've lasted a minute. A wait for somebody is critical at once, and
    /// how long it has lasted changes nothing.
    #[test]
    fn a_wait_that_should_end_by_itself_is_critical_once_it_hasnt() {
        let is_critical = |code: HomeProblemCode, for_secs| {
            let mut inputs = waiting_for_node_3(code.clone());
            let mut db = inputs.applications.replicas.value().unwrap()[0].clone();
            db.volume_home_problem = VolumeHomeProblem::Problem(HomeProblem {
                for_secs,
                ..HomeProblem::new(0, "node-3", code)
            });
            inputs.applications.replicas = available(vec![db]);
            finding_about_db(&diagnose(&inputs)).0
        };
        for code in [
            HomeProblemCode::LabelsUnheard,
            HomeProblemCode::Unreported,
            HomeProblemCode::NotReady,
        ] {
            let seen = [0, 59, 60, 3600].map(|secs| is_critical(code.clone(), secs));
            assert_eq!(seen, [false, false, true, true], "{code:?}");
        }
        for code in [
            HomeProblemCode::Away,
            HomeProblemCode::LabelsDiffer,
            HomeProblemCode::Cordoned,
            HomeProblemCode::NoRoom,
            HomeProblemCode::Other("disk_failing".to_string()),
        ] {
            let seen = [0, 3600].map(|secs| is_critical(code.clone(), secs));
            assert_eq!(seen, [true, true], "{code:?}");
        }
    }

    /// #3485: when the leader can't say whether the app waits for its
    /// volume's node, that's a check `wtf` couldn't make: not a healthy app,
    /// and not replicas the scheduler will replace.
    #[test]
    fn a_wait_the_leader_cant_judge_is_unknown_and_never_fine() {
        let report = diagnose(&db_with(|db| {
            db.running = BTreeMap::new();
            db.volume_home_problem = VolumeHomeProblem::Unknown;
        }));
        let row = report
            .unknown
            .iter()
            .find(|row| row.source == "volume_homes")
            .expect("an UNKNOWN row");
        assert_eq!(row.affected_resource, "app.db/default");
        assert!(row.reason.contains("0 of 1 replicas run"), "{}", row.reason);
        assert!(!report.ok.iter().any(|ok| ok.id == "replicas"));
        assert!(
            report
                .critical
                .iter()
                .chain(&report.warnings)
                .all(|finding| finding.id != "under-replicated"),
            "{:?}",
            report.warnings
        );

        // With every replica running, the doubt is about nothing.
        let report = diagnose(&db_with(|db| {
            db.volume_home_problem = VolumeHomeProblem::Unknown;
        }));
        assert!(
            report
                .unknown
                .iter()
                .all(|row| row.source != "volume_homes"),
            "{:?}",
            report.unknown
        );
        assert!(report.ok.iter().any(|ok| ok.id == "replicas"));
    }

    /// The finding about `db`, which waits for node-3, cordoned for `reasons`,
    /// with `drain` under way.
    fn waiting_for_a_cordon(
        reasons: &[CordonReason],
        drain: Option<DrainStatus>,
    ) -> (bool, String) {
        let mut inputs = waiting_for_node_3(HomeProblemCode::Cordoned);
        inputs.cluster.cordons = available(vec![CordonObservation {
            node_id: "node-3".to_string(),
            cordoned_by: reasons
                .iter()
                .map(|reason| mark(*reason, "alice"))
                .collect(),
            drain,
            restart: None,
        }]);
        let (critical, finding) = finding_about_db(&diagnose(&inputs));
        (critical, finding.suggestion)
    }

    /// `relish uncordon` ends an operator's cordon and an operator's drain,
    /// so somebody has to run it: critical, also beside another holder. The
    /// other three end with what set them: a warning that names it.
    #[test]
    fn a_wait_for_a_cordoned_node_is_critical_only_when_an_operator_holds_it() {
        for reason in [CordonReason::Operator, CordonReason::Drain] {
            let (critical, advice) = waiting_for_a_cordon(&[reason], None);
            assert!(critical, "{reason:?}");
            assert!(advice.starts_with("`relish uncordon node-3`;"), "{advice}");
        }
        for (reason, command) in [
            (CordonReason::Upgrade, "`relish upgrade status`"),
            (CordonReason::OsRollout, "`relish os status`"),
            (CordonReason::Fault, "`relish fault list`"),
        ] {
            let (critical, alone) = waiting_for_a_cordon(&[reason], None);
            assert!(!critical, "{reason:?}");
            assert!(alone.contains("doesn't end this cordon"), "{alone}");
            assert!(alone.contains(command), "{alone}");
            for operators in [CordonReason::Operator, CordonReason::Drain] {
                let (critical, both) = waiting_for_a_cordon(&[reason, operators], None);
                assert!(critical, "{reason:?} and {operators:?}");
                assert!(both.starts_with("`relish uncordon node-3`"), "{both}");
                assert!(both.contains(command), "{both}");
            }
        }

        // An OS rollout's own drain is the rollout's, not an operator's.
        let marks = [CordonReason::Drain, CordonReason::OsRollout];
        let mut rollouts = drain(DrainPhase::Draining);
        rollouts.owner = crate::cluster::drain::DrainOwner::OsRollout {
            rollout_id: "os-3".to_string(),
        };
        let (critical, advice) = waiting_for_a_cordon(&marks, Some(rollouts));
        assert!(!critical, "{advice}");
        let all = [
            CordonReason::Upgrade,
            CordonReason::OsRollout,
            CordonReason::Fault,
        ];
        assert!(!waiting_for_a_cordon(&all, None).0);
    }

    /// The finding about `db`, whose node-3 is away for `for_secs`, cordoned
    /// for `reasons`, while a rollout restarts it.
    fn away_in_a_restart(
        reasons: &[CordonReason],
        restart: Option<NodeRestart>,
        for_secs: u64,
    ) -> (bool, String) {
        let mut copy = standby(crate::standby::StandbyState::Stale, Some(158));
        copy.withheld = Some("the copy is too old".to_string());
        let mut inputs = a_dead_home(Some(copy));
        let mut db = inputs.applications.replicas.value().unwrap()[0].clone();
        db.volume_home_problem = VolumeHomeProblem::Problem(HomeProblem {
            for_secs,
            ..HomeProblem::new(0, "node-3", HomeProblemCode::Away)
        });
        inputs.applications.replicas = available(vec![db]);
        inputs.collected_at = RESTART_BEGAN + for_secs;
        inputs.cluster.cordons = available(vec![CordonObservation {
            node_id: "node-3".to_string(),
            cordoned_by: reasons.iter().map(|why| mark(*why, "someone")).collect(),
            drain: None,
            restart,
        }]);
        let (critical, finding) = finding_about_db(&diagnose(&inputs));
        assert_eq!(finding.id, "volume-home-away");
        (critical, finding.suggestion)
    }

    const RESTART_BEGAN: u64 = 1_800_000_000;

    fn restarted_by(by: CordonReason, allowed_secs: u64) -> NodeRestart {
        NodeRestart {
            by,
            began_at: Some(RESTART_BEGAN),
            allowed_secs,
        }
    }

    /// A node that a rollout under way is restarting comes back by itself:
    /// a warning that says to wait, and offers no failover.
    #[test]
    fn a_node_a_rollout_is_restarting_is_a_warning_that_says_to_wait() {
        for (by, command) in [
            (CordonReason::OsRollout, "`relish os status`"),
            (CordonReason::Upgrade, "`relish upgrade status`"),
        ] {
            let (critical, advice) = away_in_a_restart(&[by], Some(restarted_by(by, 300)), 30);
            assert!(!critical, "{by:?}: {advice}");
            assert!(advice.starts_with("wait: "), "{advice}");
            assert!(advice.contains(command), "{advice}");
            assert!(!advice.contains(FAILOVER), "{advice}");
            assert!(!advice.contains(RETIRE), "{advice}");
        }
    }

    /// An operator's cordon beside the rollout's may be why it's away.
    #[test]
    fn a_node_an_operator_holds_too_is_critical_while_a_rollout_restarts_it() {
        let by = CordonReason::OsRollout;
        for operators in [CordonReason::Operator, CordonReason::Drain] {
            let (critical, advice) =
                away_in_a_restart(&[by, operators], Some(restarted_by(by, 300)), 30);
            assert!(critical, "{operators:?}");
            assert!(advice.contains(FAILOVER), "{advice}");
        }
    }

    /// The cordon alone says too little: the rollout may have stopped, or
    /// nobody could read it.
    #[test]
    fn a_node_whose_rollout_isnt_known_to_be_moving_is_critical() {
        for by in [CordonReason::OsRollout, CordonReason::Upgrade] {
            let (critical, advice) = away_in_a_restart(&[by], None, 30);
            assert!(critical, "{by:?}");
            assert!(advice.contains(FAILOVER), "{advice}");
        }
    }

    /// A node that never comes back turns critical by itself: after the
    /// rollout's own limit, or after ten minutes when it doesn't say when it
    /// began. A clock behind the leader's doesn't put that off.
    #[test]
    fn a_node_that_doesnt_come_back_from_its_restart_turns_critical() {
        let by = CordonReason::OsRollout;
        let critical = |restart, secs| away_in_a_restart(&[by], Some(restart), secs).0;
        let known = restarted_by(by, 2700);
        assert_eq!(
            [2699, 2700].map(|secs| critical(known, secs)),
            [false, true]
        );
        let unknown = NodeRestart {
            began_at: None,
            ..known
        };
        assert_eq!(
            [599, 600].map(|secs| critical(unknown, secs)),
            [false, true]
        );
        let ahead = NodeRestart {
            began_at: Some(RESTART_BEGAN * 2),
            ..known
        };
        assert_eq!(
            [2699, 2700].map(|secs| critical(ahead, secs)),
            [false, true]
        );
        // A new leader counts from 0 again; the rollout's start stands.
        let long_ago = NodeRestart {
            began_at: Some(RESTART_BEGAN - 2700),
            ..known
        };
        assert!(critical(long_ago, 0));
    }

    /// Nobody can say who holds the cordon: it's not assumed to end.
    #[test]
    fn a_wait_for_a_cordon_nobody_can_explain_is_critical() {
        let mut inputs = waiting_for_node_3(HomeProblemCode::Cordoned);
        inputs.cluster.cordons = Evidence::Unavailable {
            reason: "the leader didn't answer".to_string(),
        };
        assert!(finding_about_db(&diagnose(&inputs)).0);
    }

    /// Review of #3485: whichever finding names the node, an app a forced
    /// drain stopped there is uncordoned first. A failover, and retiring the
    /// node, give something up.
    #[test]
    fn every_finding_about_a_dead_node_uncordons_before_it_fails_over() {
        const UNCORDON: &str = "`relish uncordon node-3`";
        let report = |standby, unseen: bool, forced: bool| {
            let mut inputs = a_dead_home(standby);
            let mut db = inputs.applications.replicas.value().unwrap()[0].clone();
            if forced {
                db.force_stopped_on = vec!["node-3".to_string()];
            }
            if unseen {
                db.volume_home_problem = VolumeHomeProblem::None;
            }
            inputs.applications.replicas = available(vec![db]);
            diagnose(&inputs)
        };
        let mut copy = standby(crate::standby::StandbyState::Stale, Some(158));
        copy.withheld = Some("the copy is too old".to_string());
        for (unseen, ids) in [
            (
                false,
                [
                    "node-dead",
                    "volume-home-away",
                    "rollout-waiting",
                    "failover-withheld",
                ],
            ),
            (
                true,
                [
                    "node-dead",
                    "replicas-unknown",
                    "rollout-waiting",
                    "failover-withheld",
                ],
            ),
        ] {
            let forced = report(Some(copy.clone()), unseen, true);
            let advice = suggestions(&forced);
            for id in ids {
                let text = advice[id];
                let uncordon = text
                    .find(UNCORDON)
                    .unwrap_or_else(|| panic!("{id}: {text}"));
                let failover = text
                    .find(FAILOVER)
                    .unwrap_or_else(|| panic!("{id}: {text}"));
                assert!(uncordon < failover, "{id}: {text}");
            }
            // No other finding offers the failover either.
            for (id, text) in &advice {
                assert!(!text.contains(FAILOVER) || ids.contains(id), "{id}: {text}");
            }
            let plain = report(Some(copy.clone()), unseen, false);
            assert!(
                suggestions(&plain)
                    .values()
                    .all(|text| !text.contains("uncordon"))
            );
        }

        // With no standby, it still comes before retiring the node.
        let alone = report(None, false, true);
        for id in ["node-dead", "volume-home-away", "rollout-waiting"] {
            let text = suggestions(&alone)[id];
            let uncordon = text
                .find(UNCORDON)
                .unwrap_or_else(|| panic!("{id}: {text}"));
            assert!(uncordon < text.find(RETIRE).unwrap(), "{id}: {text}");
        }
    }

    /// #3485: an app a forced drain stopped doesn't start when its node
    /// comes back, because the drain still holds it: the uncordon comes
    /// first. With a standby the failover is still offered, second, because
    /// it gives up the newest writes.
    #[test]
    fn an_app_a_forced_drain_stopped_is_uncordoned_first_and_failed_over_second() {
        const UNCORDON: &str = "`relish uncordon node-3`";
        let advice = |standby, forced: bool| {
            let mut inputs = a_dead_home(standby);
            let mut db = inputs.applications.replicas.value().unwrap()[0].clone();
            if forced {
                db.force_stopped_on = vec!["node-3".to_string()];
            }
            inputs.applications.replicas = available(vec![db]);
            let report = diagnose(&inputs);
            suggestions(&report)["volume-home-away"].to_string()
        };
        let alone = advice(None, true);
        assert!(alone.starts_with(UNCORDON), "{alone}");
        assert!(alone.contains("bring node-3 back"), "{alone}");

        let mut copy = standby(crate::standby::StandbyState::Stale, Some(158));
        copy.withheld = Some("the copy is too old".to_string());
        let guarded = advice(Some(copy.clone()), true);
        assert!(guarded.starts_with(UNCORDON), "{guarded}");
        let second = guarded.find(FAILOVER).expect(&guarded);
        assert!(second < guarded.find(RETIRE).expect(&guarded), "{guarded}");

        // Without the drain, nothing to uncordon: the failover leads.
        let plain = advice(Some(copy), false);
        assert!(!plain.contains("uncordon"), "{plain}");
        let back = plain.find("bring node-3 back").expect(&plain);
        assert!(plain.find(FAILOVER).expect(&plain) < back, "{plain}");
    }

    /// #3485: a word from a later release than this `relish` is a check `wtf`
    /// couldn't make, with the way to make it. It's never counted as fine,
    /// and no advice is given that could lose data.
    #[test]
    fn a_word_from_a_later_release_is_an_unknown_row_or_says_to_upgrade() {
        use crate::cluster::rollout::{RolloutWait, RolloutWaitReason};
        let report = diagnose(&db_with(|db| {
            db.standby = Some(standby(crate::standby::StandbyState::Unknown, Some(10)));
            db.rollout_waiting_on = vec![RolloutWait {
                node: "node-3".to_string(),
                rollout: 3,
                granted_at_unix_ms: 1_000,
                reason: RolloutWaitReason::Unknown,
                os_rollout: None,
            }];
            db.last_rehearsal = Some(crate::rehearsal::LastRehearsal {
                id: "r".to_string(),
                started_at_unix_ms: 1,
                finished_at_unix_ms: None,
                recovery_point_unix_ms: None,
                outcome: crate::rehearsal::LastOutcome::Unknown,
                cleanup: crate::rehearsal::LastCleanup::Unknown,
            });
        }));
        for source in ["standby", "rollout_waiting_on", "last_rehearsal"] {
            let row = report
                .unknown
                .iter()
                .find(|row| row.source == source)
                .unwrap_or_else(|| panic!("no {source} row: {:?}", report.unknown));
            assert!(
                row.reason.contains("if the cluster runs a later release"),
                "{}",
                row.reason
            );
        }
        assert!(report.ok.iter().all(|ok| ok.id != "standby"));
        assert!(
            suggestions(&report)
                .values()
                .all(|suggestion| !suggestion.contains("decommission-node"))
        );

        let report = diagnose(&db_with(|db| {
            db.running = BTreeMap::new();
            db.unschedulable = Some(crate::bun::diagnostics::ReportedShortfall {
                placed: 0,
                wanted: 1,
                reason: crate::reported::Reported::Unknown("no_gpu_driver".into()),
            });
        }));
        let suggestion = suggestions(&report)["unschedulable"].to_string();
        assert!(
            suggestion.contains("if the cluster runs a later release"),
            "{suggestion}"
        );
    }

    /// #423: a volume app waiting for its home node is an outage, so it is
    /// critical, and it names the node and both ways out.
    #[test]
    fn a_volume_app_waiting_for_its_home_node_is_critical() {
        let mut inputs = healthy_inputs();
        inputs.applications.replicas = available(vec![ReplicaObservation {
            app: "db".to_string(),
            namespace: "prod".to_string(),
            desired_replicas: 1,
            placed: BTreeMap::from([("node-2".to_string(), 1)]),
            running: BTreeMap::new(),
            unanswered: Vec::new(),
            blocked: None,
            volume_home_problem: home_problem("node-2", HomeProblemCode::Away),
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }]);

        let report = diagnose(&inputs);

        let finding = report
            .critical
            .iter()
            .find(|finding| finding.id == "volume-home-away")
            .expect("a volume app waiting for its home is critical");
        assert_eq!(
            finding.title,
            "app db/prod waits for node-2, which holds its volume: it is out of the cluster (0 of \
             1 replicas running)"
        );
        assert_eq!(finding.affected_resource, "app.db/prod");
        assert!(
            finding
                .suggestion
                .contains("relish decommission-node node-2"),
            "{}",
            finding.suggestion
        );
        assert!(
            !report
                .warnings
                .iter()
                .any(|finding| finding.id == "under-replicated"),
            "the volume finding replaces the generic one"
        );
        assert!(!report.ok.iter().any(|ok| ok.id == "replicas"));

        // Once it runs again, there's nothing to report.
        let mut inputs = healthy_inputs();
        inputs.applications.replicas = available(vec![ReplicaObservation {
            app: "db".to_string(),
            namespace: "prod".to_string(),
            desired_replicas: 1,
            placed: BTreeMap::from([("node-2".to_string(), 1)]),
            running: BTreeMap::from([("node-2".to_string(), 1)]),
            unanswered: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }]);
        let report = diagnose(&inputs);
        assert!(report.critical.is_empty(), "{:?}", report.critical);
    }

    #[test]
    fn apps_at_or_above_their_desired_replicas_are_ok() {
        let mut inputs = healthy_inputs();
        // A rolling deploy briefly runs one more than desired.
        inputs.applications.replicas = available(vec![ReplicaObservation {
            app: "api".to_string(),
            namespace: "default".to_string(),
            desired_replicas: 1,
            placed: BTreeMap::from([("node-1".to_string(), 1)]),
            running: BTreeMap::from([("node-1".to_string(), 2)]),
            unanswered: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }]);
        let report = diagnose(&inputs);
        assert!(report.warnings.is_empty());
        assert!(report.ok.iter().any(|ok| ok.id == "replicas"));
    }

    fn restart(timestamp: u64) -> RestartObservation {
        RestartObservation {
            app: "api".to_string(),
            namespace: "default".to_string(),
            instance: Some("api-0".to_string()),
            timestamp,
            reason: "process exited".to_string(),
        }
    }

    const COMMIT_A: &str = "3fcb1fd0000000000000000000000000000000aa";
    const COMMIT_B: &str = "9e1d2c30000000000000000000000000000000bb";

    fn build(
        node_id: &str,
        version: &str,
        commit: Option<&str>,
        binary_sha256: Option<&str>,
    ) -> BuildObservation {
        BuildObservation {
            node_id: node_id.to_string(),
            version: version.to_string(),
            commit: commit.map(str::to_string),
            binary_sha256: binary_sha256.map(str::to_string),
            os_version: None,
            os_update: Default::default(),
            runc_version: None,
        }
    }

    fn on_os(
        node_id: &str,
        os: &str,
        update: crate::os::rollout::OsUpdateState,
    ) -> BuildObservation {
        BuildObservation {
            os_version: Some(os.to_string()),
            os_update: update,
            ..build(node_id, "v0.1.1", Some(COMMIT_A), Some("aaaa"))
        }
    }

    #[test]
    fn appliances_on_one_os_version_are_ok() {
        use crate::os::rollout::OsUpdateState::Idle;
        let report = with_builds(vec![
            on_os("home-1", "2026.42.0", Idle),
            on_os("home-2", "2026.42.0", Idle),
        ]);
        assert!(
            report
                .ok
                .iter()
                .any(|ok| ok.id == "os" && ok.description == "all 2 appliances run OS 2026.42.0")
        );
        assert!(!report.warnings.iter().any(|w| w.id.starts_with("os")));
    }

    #[test]
    fn a_failed_os_update_and_mixed_versions_are_warnings() {
        use crate::os::rollout::OsUpdateState::{Failed, Idle};
        let report = with_builds(vec![
            on_os("home-1", "2026.42.0", Idle),
            on_os(
                "home-2",
                "2026.41.0",
                Failed {
                    target: "2026.42.0".into(),
                    reason: "booted 2026.41.0 instead".into(),
                },
            ),
        ]);
        let ids: Vec<&str> = report.warnings.iter().map(|w| w.id.as_str()).collect();
        assert!(ids.contains(&"os-update-failed"), "{ids:?}");
        assert!(ids.contains(&"os-skew"), "{ids:?}");
        let failed = report
            .warnings
            .iter()
            .find(|w| w.id == "os-update-failed")
            .unwrap();
        assert_eq!(failed.title, "home-2 couldn't update its OS to 2026.42.0");
    }

    #[test]
    fn nodes_without_an_appliance_os_say_nothing_about_it() {
        let report = with_builds(vec![build("n1", "v0.1.1", Some(COMMIT_A), Some("aaaa"))]);
        assert!(!report.ok.iter().any(|ok| ok.id == "os"));
    }

    fn on_runc(node_id: &str, runc: &str) -> BuildObservation {
        BuildObservation {
            runc_version: Some(runc.to_string()),
            ..build(node_id, "v0.1.1", Some(COMMIT_A), Some("aaaa"))
        }
    }

    fn runc_rows(report: &WtfReport) -> Vec<&str> {
        report
            .ok
            .iter()
            .filter(|ok| ok.id == "runc")
            .map(|ok| ok.description.as_str())
            .collect()
    }

    /// #2897: a runc that can miss a fast exec's exit is a note, not a
    /// warning, because the exec helper answers for it.
    #[test]
    fn a_runc_that_misses_fast_exec_exits_is_noted_on_an_ok_row() {
        let report = with_builds(vec![
            on_runc("node-1", "runc version 1.3.4-0ubuntu1~24.04.1"),
            on_runc("node-2", "runc version 1.3.4"),
            on_runc("node-3", "runc version 1.4.1"),
            on_runc("node-4", "runc version 1.4.2"),
        ]);
        assert_eq!(
            runc_rows(&report),
            [
                "node-1, node-2: runc 1.3.4 can miss a fast exec's exit (runc#5208, \
                 https://github.com/opencontainers/runc/issues/5208); Reliaburger works around \
                 it; upgrade to runc 1.3.6 or 1.4.2 (or later) when your distro ships it",
                "node-3: runc 1.4.1 can miss a fast exec's exit (runc#5208, \
                 https://github.com/opencontainers/runc/issues/5208); Reliaburger works around \
                 it; upgrade to runc 1.3.6 or 1.4.2 (or later) when your distro ships it",
            ]
        );
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert!(report.critical.is_empty(), "{:?}", report.critical);
    }

    #[test]
    fn a_fixed_unknown_or_absent_runc_says_nothing() {
        let report = with_builds(vec![
            on_runc("node-1", "runc version 1.3.6"),
            on_runc("node-2", "runc version 1.1.12-0ubuntu3.1"),
            on_runc("node-3", "not a runc line"),
            build("node-4", "v0.1.1", Some(COMMIT_A), Some("aaaa")),
        ]);
        assert!(runc_rows(&report).is_empty(), "{:?}", report.ok);
    }

    fn with_builds(builds: Vec<BuildObservation>) -> WtfReport {
        let mut inputs = healthy_inputs();
        inputs.cluster.builds = available(builds);
        diagnose(&inputs)
    }

    #[test]
    fn a_uniform_cluster_reports_its_one_build_as_ok() {
        let report = with_builds(vec![
            build("node-1", "v0.1.1", Some(COMMIT_A), Some("aaaa1111bbbb2222")),
            build("node-2", "v0.1.1", Some(COMMIT_A), Some("aaaa1111bbbb2222")),
            build("node-3", "v0.1.1", Some(COMMIT_A), Some("aaaa1111bbbb2222")),
        ]);

        assert!(report.warnings.iter().all(|w| w.id != "version-skew"));
        let ok = report.ok.iter().find(|ok| ok.id == "builds").unwrap();
        assert_eq!(
            ok.description,
            "all 3 nodes run bun v0.1.1 (3fcb1fd), sha256 aaaa1111bbbb"
        );
    }

    #[test]
    fn a_node_on_an_older_build_is_named_in_a_skew_warning() {
        let report = with_builds(vec![
            build("node-1", "v0.1.1", Some(COMMIT_A), Some("aaaa")),
            build("node-2", "v0.1.1", Some(COMMIT_A), Some("aaaa")),
            build("node-3", "v0.1.1", Some(COMMIT_B), Some("bbbb")),
        ]);

        let skew = report
            .warnings
            .iter()
            .find(|w| w.id == "version-skew")
            .expect("skew warning");
        assert_eq!(
            skew.title,
            "node-3 runs a different bun build from the other 2 nodes"
        );
        assert_eq!(
            skew.details,
            [
                "node-1: bun v0.1.1 (3fcb1fd), sha256 aaaa",
                "node-2: bun v0.1.1 (3fcb1fd), sha256 aaaa",
                "node-3: bun v0.1.1 (9e1d2c3), sha256 bbbb",
            ]
        );
        assert!(report.ok.iter().all(|ok| ok.id != "builds"));
    }

    #[test]
    fn a_different_version_is_skew_even_without_commits() {
        let report = with_builds(vec![
            build("node-1", "v0.1.1", None, None),
            build("node-2", "v0.1.0", None, None),
            build("node-3", "v0.1.1", None, None),
        ]);

        let skew = report.warnings.iter().find(|w| w.id == "version-skew");
        assert_eq!(
            skew.unwrap().title,
            "node-2 runs a different bun build from the other 2 nodes"
        );
    }

    #[test]
    fn one_commit_built_for_two_architectures_is_not_skew() {
        let report = with_builds(vec![
            build("node-1", "v0.1.1", Some(COMMIT_A), Some("arm64-hash")),
            build("node-2", "v0.1.1", Some(COMMIT_A), Some("x86_64-hash")),
        ]);

        assert!(report.warnings.iter().all(|w| w.id != "version-skew"));
        assert!(report.ok.iter().any(|ok| ok.id == "builds"));
    }

    #[test]
    fn builds_without_a_commit_are_told_apart_by_their_hash() {
        let report = with_builds(vec![
            build("node-1", "v0.1.1", None, Some("aaaa")),
            build("node-2", "v0.1.1", None, Some("bbbb")),
        ]);

        let skew = report.warnings.iter().find(|w| w.id == "version-skew");
        assert_eq!(skew.unwrap().title, "nodes run 2 different bun builds");
    }

    /// Every row of a report, one line each, headed by its section.
    fn report_rows(report: &WtfReport) -> String {
        let mut rows = Vec::new();
        for finding in &report.critical {
            rows.push(format!("CRITICAL [{}] {}", finding.id, finding.title));
        }
        for finding in &report.warnings {
            rows.push(format!("WARNING [{}] {}", finding.id, finding.title));
            for detail in &finding.details {
                rows.push(format!("    {detail}"));
            }
        }
        for unknown in &report.unknown {
            rows.push(format!("UNKNOWN [{}] {}", unknown.source, unknown.reason));
        }
        for ok in &report.ok {
            rows.push(format!("OK [{}] {}", ok.id, ok.description));
        }
        rows.join("\n")
    }

    /// Three nodes, `node-3` dead, so its build couldn't be read.
    fn inputs_with_a_dead_node(builds: Vec<BuildObservation>) -> WtfInputs {
        let mut inputs = healthy_inputs();
        let node = |id: &str, state: &str, reachable| NodeObservation {
            unreachable_since_unix_ms: None,
            node_id: id.to_string(),
            membership_state: state.to_string(),
            agent_reachable: reachable,
        };
        inputs.cluster.nodes = available(vec![
            node("node-1", "alive", true),
            node("node-2", "alive", true),
            node("node-3", "dead", false),
        ]);
        inputs.cluster.builds = Evidence::Degraded {
            observed_at: NOW,
            value: builds,
            reason: "node node-3: version: timed out after 10s".to_string(),
        };
        inputs
    }

    #[test]
    fn a_dead_node_leaves_one_builds_row_that_names_it() {
        let report = diagnose(&inputs_with_a_dead_node(vec![
            build("node-1", "v0.1.2", Some(COMMIT_A), Some("aaaa1111bbbb2222")),
            build("node-2", "v0.1.2", Some(COMMIT_A), Some("aaaa1111bbbb2222")),
        ]));
        insta::assert_snapshot!(report_rows(&report));
    }

    #[test]
    fn skew_beside_a_dead_node_is_one_warning_that_names_the_dead_node() {
        let report = diagnose(&inputs_with_a_dead_node(vec![
            build("node-1", "v0.1.2", Some(COMMIT_A), Some("aaaa")),
            build("node-2", "v0.1.2", Some(COMMIT_B), Some("bbbb")),
        ]));
        insta::assert_snapshot!(report_rows(&report));
    }

    #[test]
    fn unreadable_builds_are_unknown_not_ok() {
        let mut inputs = healthy_inputs();
        inputs.cluster.builds = Evidence::Unavailable {
            reason: "node node-1: version: timed out".to_string(),
        };
        let report = diagnose(&inputs);

        assert!(report.unknown.iter().any(|u| u.source == "builds"));
        assert!(report.ok.iter().all(|ok| ok.id != "builds"));
    }

    // `relish agent explain` reports the constants in `findings` as each
    // check's thresholds. These pin that the checks use exactly them.

    #[test]
    fn a_crashloop_takes_crashloop_restarts_inside_the_window() {
        let inside = NOW - CRASHLOOP_WINDOW_SECONDS;
        let restarts = |count: usize| -> Vec<RestartObservation> {
            (0..count as u64).map(|at| restart(inside + at)).collect()
        };
        let mut inputs = healthy_inputs();
        inputs.applications.restarts = available(restarts(CRASHLOOP_RESTARTS - 1));
        assert!(
            diagnose(&inputs)
                .critical
                .iter()
                .all(|f| f.id != "crashloop")
        );
        inputs.applications.restarts = available(restarts(CRASHLOOP_RESTARTS));
        assert!(
            diagnose(&inputs)
                .critical
                .iter()
                .any(|f| f.id == "crashloop")
        );
        let mut early = restarts(CRASHLOOP_RESTARTS);
        early[0].timestamp = inside - 1;
        inputs.applications.restarts = available(early);
        assert!(
            diagnose(&inputs)
                .critical
                .iter()
                .all(|f| f.id != "crashloop")
        );
    }

    #[test]
    fn disk_high_warns_and_turns_critical_at_its_two_percentages() {
        let at = |percent: f64| {
            let mut inputs = healthy_inputs();
            inputs.cluster.disks = available(vec![DiskObservation {
                filesystem_id: None,
                node_id: "node-1".to_string(),
                storage_domains: vec!["images".to_string()],
                used_bytes: 1,
                total_bytes: 100,
                used_percent: percent,
            }]);
            let report = diagnose(&inputs);
            (
                report.warnings.iter().any(|f| f.id == "disk-high"),
                report.critical.iter().any(|f| f.id == "disk-high"),
            )
        };
        assert_eq!(at(DISK_WARNING_PERCENT as f64 - 0.1), (false, false));
        assert_eq!(at(DISK_WARNING_PERCENT as f64), (true, false));
        assert_eq!(at(DISK_CRITICAL_PERCENT as f64 - 0.1), (true, false));
        assert_eq!(at(DISK_CRITICAL_PERCENT as f64), (false, true));

        // There is no `relish pickle gc` (#2468).
        let mut inputs = healthy_inputs();
        inputs.cluster.disks = available(vec![DiskObservation {
            filesystem_id: None,
            node_id: "node-1".to_string(),
            storage_domains: vec!["images".to_string()],
            used_bytes: 1,
            total_bytes: 100,
            used_percent: DISK_WARNING_PERCENT as f64,
        }]);
        let report = diagnose(&inputs);
        let finding = report
            .warnings
            .iter()
            .find(|f| f.id == "disk-high")
            .unwrap();
        assert!(
            !finding.suggestion.contains("pickle"),
            "{}",
            finding.suggestion
        );
        assert!(
            finding.suggestion.contains("relish images delete"),
            "{}",
            finding.suggestion
        );
    }

    #[test]
    fn a_down_node_is_advised_only_commands_that_apply_to_it() {
        // `relish dev shell` works only on a developer Lima cluster, the
        // unit is `reliaburger`, not `bun`, and there's no drain (#2468).
        let mut inputs = healthy_inputs();
        let mut nodes = inputs.cluster.nodes.value().unwrap().clone();
        nodes[0].agent_reachable = false;
        nodes[0].membership_state = "dead".to_string();
        inputs.cluster.nodes = available(nodes);
        let report = diagnose(&inputs);
        let unreachable = report
            .critical
            .iter()
            .find(|f| f.id == "unreachable-nodes")
            .unwrap();
        assert!(
            !unreachable.suggestion.contains("relish dev"),
            "{}",
            unreachable.suggestion
        );
        assert!(
            !unreachable.suggestion.contains("-u bun"),
            "{}",
            unreachable.suggestion
        );
        assert!(
            unreachable.suggestion.contains("journalctl -u reliaburger"),
            "{}",
            unreachable.suggestion
        );
        let dead = report
            .critical
            .iter()
            .find(|f| f.id == "node-dead")
            .unwrap();
        assert!(!dead.suggestion.contains("drain"), "{}", dead.suggestion);
        assert!(
            dead.suggestion.contains("relish decommission-node"),
            "{}",
            dead.suggestion
        );
    }

    /// #3032: a node whose API listens on loopback while it advertises a
    /// routable address fails every image pull; wtf names both addresses.
    #[test]
    fn an_api_listener_that_misses_the_advertise_address_is_a_warning_naming_both() {
        let mut inputs = healthy_inputs();
        let mismatch = crate::pickle::capability::ApiListenMismatch::check(
            "127.0.0.1:9117".parse().unwrap(),
            "192.168.5.15".parse().unwrap(),
        );
        inputs.cluster.registry = available(vec![RegistryObservation {
            api_listen_mismatch: mismatch,
            ..lone_registry("node-01")
        }]);

        let report = diagnose(&inputs);

        let findings: Vec<_> = report
            .warnings
            .iter()
            .filter(|item| item.id == "api-listen-misses-advertise")
            .collect();
        assert_eq!(findings.len(), 1, "{:?}", report.warnings);
        let finding = findings[0];
        assert_eq!(finding.affected_resource, "node.node-01");
        let text = format!(
            "{} {:?} {}",
            finding.title, finding.details, finding.suggestion
        );
        assert!(text.contains("127.0.0.1:9117"), "{text}");
        assert!(text.contains("192.168.5.15:9117"), "{text}");
        assert!(text.contains("image pulls"), "{text}");
        assert!(
            finding.suggestion.contains("--listen 0.0.0.0:9117"),
            "{}",
            finding.suggestion
        );
    }

    #[test]
    fn a_covering_api_listener_raises_no_listen_finding() {
        let report = diagnose(&healthy_inputs());
        assert!(
            !report
                .warnings
                .iter()
                .any(|item| item.id == "api-listen-misses-advertise"),
            "{:?}",
            report.warnings
        );
    }

    // The `cordons` check (#656).

    use crate::cluster::drain::{BlockedWorkload, DrainWorkload, ForcedStop, HeldJobWork};
    use crate::meat::types::AppId;

    /// 2026-12-19T21:28:45Z, when the exit test's drain started.
    const DRAIN_STARTED: u64 = 1_797_715_725;

    fn mark(reason: CordonReason, set_by: &str) -> NodeCordon {
        NodeCordon {
            reason,
            set_by: set_by.to_string(),
            set_at_unix_ms: DRAIN_STARTED * 1000,
        }
    }

    /// A drain of node-3 that alice started with a 45 s timeout, nothing on
    /// the node yet.
    fn drain(phase: DrainPhase) -> DrainStatus {
        DrainStatus {
            node: "node-3".to_string(),
            phase,
            set_by: "alice".to_string(),
            owner: crate::cluster::drain::DrainOwner::Operator,
            rollout_hold: None,
            started_at_unix_secs: DRAIN_STARTED,
            deadline_unix_secs: DRAIN_STARTED + 45,
            force: false,
            move_volumes: false,
            moving: Vec::new(),
            waiting: Vec::new(),
            moving_cold: Vec::new(),
            released: Vec::new(),
            blocked: Vec::new(),
            stopped: Vec::new(),
            stays: Vec::new(),
            jobs: Vec::new(),
            stopping: Vec::new(),
            job_chunks_running: Vec::new(),
            awaiting_report: false,
        }
    }

    fn draining_node(drain: DrainStatus) -> CordonObservation {
        CordonObservation {
            node_id: "node-3".to_string(),
            cordoned_by: vec![mark(CordonReason::Drain, "alice")],
            drain: Some(drain),
            restart: None,
        }
    }

    fn blocked(app: &str, blocker: Blocker) -> BlockedWorkload {
        BlockedWorkload {
            app: AppId::new(app, "default"),
            ordinal: 0,
            blocker,
        }
    }

    fn stopped(app: &str, blocker: Blocker) -> ForcedStop {
        ForcedStop {
            app: AppId::new(app, "default"),
            ordinal: 0,
            blocker,
            reason: None,
            replicas_at_stop: 1,
        }
    }

    fn replica(app: &str) -> DrainWorkload {
        DrainWorkload {
            app: AppId::new(app, "default"),
            ordinal: 1,
        }
    }

    /// A cold move of `app`'s replica 0 from wyse-1 to wyse-2, in `phase`.
    fn cold_move_of(app: &str, phase: crate::moves::MovePhase) -> crate::moves::MoveRecord {
        crate::moves::MoveRecord {
            id: crate::moves::MoveId(2),
            replica: crate::moves::Replica {
                app: AppId::new(app, "default"),
                ordinal: 0,
            },
            source: crate::meat::types::NodeId::new("wyse-1"),
            target: crate::meat::types::NodeId::new("wyse-2"),
            mode: crate::moves::MoveMode::Cold,
            epoch: 4,
            spec_fingerprint: "v1".into(),
            phase,
            carries_volumes: true,
            volumes: vec!["/data".into()],
            requested_by: "alice".into(),
            cause: crate::moves::MoveCause::Operator,
            requested_at_unix_ms: 1_000,
            changed_at_unix_ms: 1_000,
            imported_bytes: 0,
            imported_entries: 0,
            transfer: None,
            sized_volumes: false,
            reason: None,
            restore: None,
            stopped_in: None,
            failover: None,
        }
    }

    /// #3214: an app a cold move stopped to copy its volume is short, and
    /// says why: the finding names the move, what it's doing, and the
    /// command that follows it, so it doesn't read as an outage.
    #[test]
    fn an_app_a_cold_move_stopped_names_the_move() {
        let mut inputs = healthy_inputs();
        let mut sized = down("mv-sized");
        sized.placed = BTreeMap::from([("wyse-1".to_string(), 1)]);
        inputs.applications.replicas = available(vec![sized]);
        inputs.cluster.moves = available(vec![cold_move_of(
            "mv-sized",
            crate::moves::MovePhase::SourceFenced,
        )]);

        let report = diagnose(&inputs);

        let finding =
            finding_on(&report, "under-replicated", "app.mv-sized/default").expect("still short");
        assert_eq!(
            finding.title,
            "app mv-sized/default runs 0 of 1 replicas: move m2 is copying its volume to \
             wyse-2 (`relish move status m2`)"
        );
        assert!(
            finding.suggestion.contains("relish move status m2"),
            "{}",
            finding.suggestion
        );

        // Short by two, with one move: the move doesn't explain it all.
        let mut twice = down("mv-sized");
        twice.desired_replicas = 2;
        inputs.applications.replicas = available(vec![twice]);
        let report = diagnose(&inputs);
        let finding = finding_on(&report, "under-replicated", "app.mv-sized/default").unwrap();
        assert_eq!(finding.title, "app mv-sized/default runs 0 of 2 replicas");
    }

    /// #3214: each phase of a move that keeps the replica from running is
    /// worded for what the move is doing; a move that has ended isn't named.
    #[test]
    fn the_move_named_says_what_it_is_doing() {
        use crate::moves::MovePhase::*;
        for (phase, doing) in [
            (
                Prepared,
                Some("move m2 is stopping it on wyse-1 for wyse-2"),
            ),
            (
                SourceFenced,
                Some("move m2 is copying its volume to wyse-2"),
            ),
            (StateReady, Some("move m2 is starting it on wyse-2")),
            (
                ActivationAuthorised,
                Some("move m2 is starting it on wyse-2"),
            ),
            (
                Active,
                Some("move m2 is waiting for it to turn healthy on wyse-2"),
            ),
            (Completed, None),
            (Cancelled, None),
        ] {
            let mut inputs = healthy_inputs();
            inputs.applications.replicas = available(vec![down("mv-sized")]);
            inputs.cluster.moves = available(vec![cold_move_of("mv-sized", phase)]);
            let report = diagnose(&inputs);
            let finding = finding_on(&report, "under-replicated", "app.mv-sized/default").unwrap();
            match doing {
                Some(doing) => assert!(
                    finding
                        .title
                        .ends_with(&format!(": {doing} (`relish move status m2`)")),
                    "{phase}: {}",
                    finding.title
                ),
                None => assert_eq!(
                    finding.title, "app mv-sized/default runs 0 of 1 replicas",
                    "{phase}"
                ),
            }
        }
    }

    /// #3214: a move that copies nothing hands the replica over instead.
    #[test]
    fn a_move_without_volumes_hands_the_replica_over() {
        let mut inputs = healthy_inputs();
        inputs.applications.replicas = available(vec![down("web")]);
        let mut record = cold_move_of("web", crate::moves::MovePhase::SourceFenced);
        record.carries_volumes = false;
        record.volumes.clear();
        inputs.cluster.moves = available(vec![record]);
        let report = diagnose(&inputs);
        let finding = finding_on(&report, "under-replicated", "app.web/default").unwrap();
        assert_eq!(
            finding.title,
            "app web/default runs 0 of 1 replicas: move m2 is handing it to wyse-2 \
             (`relish move status m2`)"
        );
    }

    /// An app with one replica wanted and none placed or running.
    fn down(app: &str) -> ReplicaObservation {
        ReplicaObservation {
            app: app.to_string(),
            namespace: "default".to_string(),
            desired_replicas: 1,
            placed: BTreeMap::new(),
            running: BTreeMap::new(),
            unanswered: Vec::new(),
            blocked: None,
            volume_home_problem: VolumeHomeProblem::None,
            force_stopped_on: Vec::new(),
            volume_held_on: Vec::new(),
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            refused_sidecars: Vec::new(),
            down_sidecars: Vec::new(),
            crashing_sidecars: Vec::new(),
            health: Vec::new(),
            never_ready: Vec::new(),
            exited: Vec::new(),
            launch_failures: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            unprotected_volume: false,
            last_rehearsal: None,
        }
    }

    fn cordon_notes(report: &WtfReport) -> Vec<&str> {
        report
            .ok
            .iter()
            .filter(|ok| ok.id == "cordons")
            .map(|ok| ok.description.as_str())
            .collect()
    }

    /// The exit test's first scenario (`drain-1-wtf.txt`): a 45 s drain of
    /// node-3 timed out with the volume app and the host-path app blocked
    /// and a single-attempt job still running. `wtf` said all was well.
    pub(crate) fn timed_out_drain_inputs() -> WtfInputs {
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::TimedOut);
        status.blocked = vec![
            blocked("db", Blocker::ManagedVolume),
            blocked("files", Blocker::HostPath),
        ];
        status.stays = vec![replica("ship")];
        status.jobs = vec![HeldJobWork {
            batch_id: 11,
            job: Some("once".to_string()),
            chunks: 1,
            requeued: false,
        }];
        inputs.cluster.cordons = available(vec![draining_node(status)]);
        inputs
    }

    /// The exit test's second scenario (`by-hand/forced-wtf.txt`): `relish
    /// drain node-3 --force` stopped `db` and `files`, and the node is
    /// drained. `wtf` called `db` a critical outage and didn't say why.
    pub(crate) fn forced_drain_inputs() -> WtfInputs {
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Drained);
        status.force = true;
        status.deadline_unix_secs = DRAIN_STARTED + 30 * 60;
        status.stopped = vec![
            stopped("db", Blocker::ManagedVolume),
            stopped("files", Blocker::HostPath),
        ];
        status.stays = vec![replica("ship")];
        inputs.cluster.cordons = available(vec![draining_node(status)]);
        inputs.applications.replicas = available(vec![down("db"), down("files")]);
        inputs.applications.services = available(vec![ServiceObservation {
            app: "db".to_string(),
            namespace: "default".to_string(),
            desired_replicas: 1,
            healthy_backends: 0,
            total_backends: 0,
        }]);
        inputs
    }

    #[test]
    fn a_cluster_with_no_cordon_has_no_cordons_row() {
        let report = diagnose(&healthy_inputs());
        assert!(cordon_notes(&report).is_empty());
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    }

    /// #656: a cordon is a note, not a problem, and it names every reason
    /// and who set it, whichever of the five it is.
    #[test]
    fn a_cordoned_node_is_a_note_naming_every_reason_and_who_set_it() {
        let mut inputs = healthy_inputs();
        inputs.cluster.cordons = available(vec![CordonObservation {
            node_id: "node-2".to_string(),
            cordoned_by: vec![
                mark(CordonReason::Operator, "alice"),
                mark(CordonReason::Upgrade, "upgrade up-1"),
                mark(CordonReason::OsRollout, "OS rollout os-3"),
                mark(CordonReason::Fault, "node-drain fault 7"),
            ],
            drain: None,
            restart: None,
        }]);

        let report = diagnose(&inputs);

        assert_eq!(
            cordon_notes(&report),
            [
                "node node-2 is cordoned by an operator (set by alice at 2026-12-19T21:28:45Z) \
                 and by the bun upgrade (set by upgrade up-1 at 2026-12-19T21:28:45Z) and by \
                 the OS rollout (set by OS rollout os-3 at 2026-12-19T21:28:45Z) and by a \
                 node-drain fault (set by node-drain fault 7 at 2026-12-19T21:28:45Z): it \
                 takes no new work (relish nodes, relish upgrade status, relish os status, \
                 relish fault list)"
            ]
        );
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert!(report.critical.is_empty());
    }

    #[test]
    fn a_drain_still_moving_work_is_a_note_that_says_what_is_left() {
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Draining);
        status.moving = vec![replica("web"), replica("solo")];
        status.stopping = vec![replica("api")];
        inputs.cluster.cordons = available(vec![draining_node(status)]);

        let report = diagnose(&inputs);

        assert_eq!(
            cordon_notes(&report),
            [
                "node node-3 is draining (started by alice at 2026-12-19T21:28:45Z, times out \
                 2026-12-19T21:29:30Z): 2 replicas still moving, 1 replica still stopping; \
                 `relish drain status node-3` follows it"
            ]
        );
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    }

    /// #3098 with #656: a bulk run's chunks go back to the queue when the
    /// drain starts, so the run holds nothing on the node, but the node
    /// still runs their tasks until it has stopped them. The node isn't
    /// drained, and the note names the run.
    #[test]
    fn a_drain_whose_node_still_runs_requeued_chunks_names_the_run_and_is_not_drained() {
        use crate::cluster::drain::RunningChunks;
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Draining);
        status.job_chunks_running = vec![
            RunningChunks {
                batch_id: 7,
                job: Some("backup".to_string()),
                chunks: 1,
            },
            RunningChunks {
                batch_id: 9,
                job: None,
                chunks: 3,
            },
        ];
        assert!(status.has_work_left());
        inputs.cluster.cordons = available(vec![draining_node(status.clone())]);

        let report = diagnose(&inputs);

        assert_eq!(
            cordon_notes(&report),
            [
                "node node-3 is draining (started by alice at 2026-12-19T21:28:45Z, times out \
                 2026-12-19T21:29:30Z): 4 requeued job chunks still stopping of run 7 \
                 (backup), run 9 (task array); `relish drain status node-3` follows it"
            ]
        );
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);

        // Past its timeout, the warning's details name each run. A run
        // that still holds work on the node has its own line, and its
        // chunks aren't counted as stopping.
        status.phase = DrainPhase::TimedOut;
        status.jobs = vec![HeldJobWork {
            batch_id: 7,
            job: Some("backup".to_string()),
            chunks: 1,
            requeued: false,
        }];
        inputs.cluster.cordons = available(vec![draining_node(status)]);
        let report = diagnose(&inputs);
        assert!(cordon_notes(&report).is_empty());
        let finding = &report.warnings[0];
        assert_eq!(finding.id, "drain-timed-out");
        assert_eq!(
            finding.details,
            [
                "started by alice at 2026-12-19T21:28:45Z, timed out 2026-12-19T21:29:30Z",
                "left: 1 job run holding work there, 3 requeued job chunks still stopping of \
                 run 9 (task array)",
                "job run 7 (backup): 1 chunk(s) held, a single-attempt run, waited for until \
                 it finishes",
                "stopping: run 9 (task array): 3 chunk(s) back in the queue for another node, \
                 and node-3 is still stopping their tasks",
            ]
        );
    }

    /// #3098 with #656: a forced drain records its stops at once, and
    /// lists each as `stopping` too until the node has stopped it. The
    /// replica is named once, as a forced stop under way and never as
    /// "moved off", and its app's outage still names the drain as its
    /// cause.
    #[test]
    fn a_forced_stop_the_node_has_not_finished_is_named_once_and_still_the_cause() {
        let mut inputs = forced_drain_inputs();
        let mut status = drain(DrainPhase::Draining);
        status.force = true;
        status.deadline_unix_secs = DRAIN_STARTED + 30 * 60;
        status.stopped = vec![
            stopped("db", Blocker::ManagedVolume),
            stopped("files", Blocker::HostPath),
        ];
        // The node has stopped `files`; `db` is still in its grace.
        status.stopping = vec![DrainWorkload {
            app: AppId::new("db", "default"),
            ordinal: 0,
        }];
        inputs.cluster.cordons = available(vec![draining_node(status)]);

        let report = diagnose(&inputs);

        assert!(cordon_notes(&report).is_empty(), "it isn't drained yet");
        let forced = report
            .warnings
            .iter()
            .find(|finding| finding.id == "drain-forced-stops")
            .expect("the forced stops");
        assert_eq!(
            forced.details,
            [
                "started by alice at 2026-12-19T21:28:45Z, times out 2026-12-19T21:58:45Z",
                "left: 1 replica still stopping",
                "stopped: app files/default replica 0 (host_path): forced; it keeps its data \
                 in a host path on this node, and stays stopped until uncordon",
                "stopping: app db/default replica 0: forced, its data left in place, and \
                 node-3 is still stopping it",
            ]
        );
        assert_eq!(forced.strands, ["app.db/default", "app.files/default"]);
        let outage = report
            .critical
            .iter()
            .find(|finding| finding.id == "no-backends")
            .expect("db has no backend");
        let cause = outage.cause.as_ref().expect("the drain is its cause");
        assert_eq!(cause.id, "drain-forced-stops");
        assert_eq!(cause.affected_resource, "node.node-3");
        // Found on the cluster: the app's finding said "stays stopped" of
        // a replica the node was still stopping. It says what's true now.
        assert_eq!(
            outage.details[1..],
            [
                "caused by a forced drain of node node-3 (started by alice at \
                 2026-12-19T21:28:45Z, times out 2026-12-19T21:58:45Z)",
                "stopping: app db/default replica 0: forced, its data left in place, and \
                 node-3 is still stopping it",
            ]
        );
    }

    #[test]
    fn a_drained_node_is_a_note_that_says_to_uncordon_and_names_its_other_cordons() {
        let mut inputs = healthy_inputs();
        let mut node = draining_node(drain(DrainPhase::Drained));
        node.cordoned_by
            .insert(0, mark(CordonReason::Operator, "bob"));
        inputs.cluster.cordons = available(vec![node]);

        let report = diagnose(&inputs);

        assert_eq!(
            cordon_notes(&report),
            [
                "node node-3 is drained and stays cordoned (started by alice at \
                 2026-12-19T21:28:45Z): do the maintenance, then `relish uncordon node-3`; \
                 also cordoned by an operator (set by bob at 2026-12-19T21:28:45Z)"
            ]
        );
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    }

    /// #3218: a replica whose replacement no node can take holds its drain
    /// until something else changes, so it's a warning with the reason,
    /// and it's never called moving. #3227: `--force` stops such a
    /// replica, so the finding offers it and says the app then runs short.
    #[test]
    fn a_drain_with_a_replica_no_node_can_take_is_a_warning_with_the_reason() {
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Draining);
        status.waiting = vec![crate::cluster::drain::WaitingWorkload {
            app: AppId::new("web", "default"),
            ordinal: 1,
            reason: crate::meat::types::UnplacedReason::NoLabelMatch.into(),
            required: vec!["soak-bluegreen=yes".to_string()],
        }];
        inputs.cluster.cordons = available(vec![draining_node(status)]);

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "drain-waiting", "node.node-3").expect("a warning");
        assert_eq!(
            finding.title,
            "node node-3 is draining, and no node can take a replacement for 1 replica on it"
        );
        assert_eq!(
            finding.details,
            [
                "started by alice at 2026-12-19T21:28:45Z, times out 2026-12-19T21:29:30Z",
                "left: 1 replica waiting for a node that can take its replacement",
                "waiting: app web/default replica 1: no node can take a replacement: no \
                 ready node has its required labels (soak-bluegreen=yes)",
            ]
        );
        assert_eq!(
            finding.suggestion,
            "the replica keeps running on node-3 and moves by itself once another node can \
             take it, so this drain can't finish until one can: `relish drain status node-3` \
             shows it. Give another node what the reason names; or `relish drain node-3 \
             --force` stops the 1 waiting replica, and default/web runs 1 replica short \
             until uncordon; or cancel the drain with `relish uncordon node-3`"
        );
    }

    /// The one replica of `web` a forced drain stopped because no other
    /// node could take it.
    fn stopped_for_want_of_a_node() -> ForcedStop {
        ForcedStop {
            reason: Some(crate::meat::types::UnplacedReason::NoLabelMatch),
            ..stopped("web", Blocker::NoNode)
        }
    }

    /// #3227: a forced drain that already holds a waiting replica says to
    /// run `--force` again, which is what stops it.
    #[test]
    fn a_forced_drain_with_a_waiting_replica_says_to_force_again() {
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Draining);
        status.force = true;
        status.waiting = vec![crate::cluster::drain::WaitingWorkload {
            app: AppId::new("web", "default"),
            ordinal: 1,
            reason: crate::meat::types::UnplacedReason::NoRoom.into(),
            required: Vec::new(),
        }];
        inputs.cluster.cordons = available(vec![draining_node(status)]);

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "drain-waiting", "node.node-3").expect("a warning");
        assert_eq!(
            finding.suggestion,
            "the replica keeps running on node-3 and moves by itself once another node can \
             take it, so this drain can't finish until one can: `relish drain status node-3` \
             shows it. Give another node what the reason names; or run `relish drain node-3 \
             --force` again: it stops the 1 waiting replica, and default/web runs 1 replica \
             short until uncordon; or cancel the drain with `relish uncordon node-3`"
        );
    }

    /// #3227: a drain that timed out with only waiting replicas left
    /// offers `--force` for them, in the same words.
    #[test]
    fn a_timed_out_drain_with_a_waiting_replica_offers_force() {
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::TimedOut);
        status.waiting = vec![crate::cluster::drain::WaitingWorkload {
            app: AppId::new("web", "default"),
            ordinal: 1,
            reason: crate::meat::types::UnplacedReason::NoRoom.into(),
            required: Vec::new(),
        }];
        inputs.cluster.cordons = available(vec![draining_node(status)]);

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "drain-timed-out", "node.node-3").expect("a warning");
        assert_eq!(
            finding.suggestion,
            "the timeout stopped nothing, and what can move carries on: `relish drain status \
             node-3` lists what's left; `relish drain node-3 --force` stops the 1 waiting \
             replica, and default/web runs 1 replica short until uncordon, or `relish \
             uncordon node-3` gives up the drain"
        );
    }

    /// #3227: a replica a forced drain stopped because no other node could
    /// take it left no data behind, and its app runs short on purpose. The
    /// drain's finding says so, and the app's own finding names the drain
    /// as its cause without talking about data.
    #[test]
    fn a_replica_force_stopped_for_want_of_a_node_is_why_its_app_runs_short() {
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Drained);
        status.force = true;
        status.stopped = vec![stopped_for_want_of_a_node()];
        inputs.cluster.cordons = available(vec![draining_node(status)]);
        inputs.applications.replicas = available(vec![short("web", 2, 1)]);

        let report = diagnose(&inputs);

        let drain = finding_on(&report, "drain-forced-stops", "node.node-3").expect("a warning");
        assert_eq!(
            drain.title,
            "a forced drain of node node-3 holds 1 replica stopped until it's uncordoned"
        );
        assert_eq!(
            drain.details[1..],
            [
                "stopped: app web/default replica 0 (no_node): forced; it had no other node \
                 that could take it (no ready node has its required labels), and stays \
                 stopped until uncordon"
            ]
        );
        assert_eq!(
            drain.suggestion,
            "no other node could take it, so its app runs short until the drain ends: do \
             the maintenance, then `relish uncordon node-3` starts it again"
        );
        let app = finding_on(&report, "under-replicated", "app.web/default").expect("short");
        assert_eq!(
            app.cause.as_ref().map(|cause| cause.id.as_str()),
            Some("drain-forced-stops")
        );
        assert_eq!(
            app.suggestion,
            "the app isn't broken, a forced drain stopped a replica no other node could \
             take: `relish uncordon node-3` starts it again once the maintenance is done \
             (`relish drain status node-3` shows the drain)"
        );
    }

    /// A drain never stops a workload that can't move, so one that has any
    /// needs a decision before its timeout says so.
    #[test]
    fn a_drain_with_workloads_that_cannot_move_is_a_warning_naming_each_and_why() {
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Draining);
        status.moving = vec![replica("web")];
        status.blocked = vec![
            blocked("db", Blocker::ManagedVolume),
            blocked("files", Blocker::HostPath),
        ];
        inputs.cluster.cordons = available(vec![draining_node(status)]);

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "drain-blocked", "node.node-3").expect("a warning");
        assert_eq!(
            finding.title,
            "node node-3 is draining, and 2 workload(s) on it can't move"
        );
        assert_eq!(
            finding.details,
            [
                "started by alice at 2026-12-19T21:28:45Z, times out 2026-12-19T21:29:30Z",
                "left: 1 replica still moving, 2 workloads that can't move",
                "blocked: app db/default replica 0 (managed_volume): keeps its data in a \
                 managed volume on this node",
                "blocked: app files/default replica 0 (host_path): keeps its data in a host \
                 path on this node",
                "moving: app web/default replica 1: its replacement starts elsewhere first",
            ]
        );
        assert_eq!(
            finding.suggestion,
            "a workload that can't move never stops by itself, so this drain can't finish: \
             `relish drain status node-3` shows it; `relish drain node-3 --force` stops what \
             can't move and leaves its data on the node, or `relish uncordon node-3` gives up \
             the drain"
        );
        assert!(report.critical.is_empty());
        assert!(cordon_notes(&report).is_empty(), "the warning is its row");
    }

    /// The exit test's first scenario: a timed-out drain is a warning that
    /// lists what's left and both ways on, as `relish drain` prints them.
    #[test]
    fn a_timed_out_drain_is_a_warning_listing_what_is_left_and_the_ways_on() {
        let report = diagnose(&timed_out_drain_inputs());

        let finding = finding_on(&report, "drain-timed-out", "node.node-3").expect("a warning");
        assert_eq!(
            finding.title,
            "node node-3's drain timed out with work left; it stays cordoned"
        );
        assert_eq!(
            finding.details,
            [
                "started by alice at 2026-12-19T21:28:45Z, timed out 2026-12-19T21:29:30Z",
                "left: 1 job run holding work there, 2 workloads that can't move",
                "blocked: app db/default replica 0 (managed_volume): keeps its data in a \
                 managed volume on this node",
                "blocked: app files/default replica 0 (host_path): keeps its data in a host \
                 path on this node",
                "job run 11 (once): 1 chunk(s) held, a single-attempt run, waited for until \
                 it finishes",
            ]
        );
        assert_eq!(
            finding.suggestion,
            "the timeout stopped nothing, and what can move carries on: `relish drain status \
             node-3` lists what's left; `relish drain node-3 --force` stops what can't move \
             and leaves its data on the node, or `relish uncordon node-3` gives up the drain"
        );
        assert!(finding_on(&report, "drain-blocked", "node.node-3").is_none());
        assert!(report.critical.is_empty(), "nothing is down");
    }

    #[test]
    fn a_timed_out_drain_with_nothing_blocked_offers_a_new_timeout_not_force() {
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::TimedOut);
        status.moving = vec![replica("web")];
        inputs.cluster.cordons = available(vec![draining_node(status)]);

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "drain-timed-out", "node.node-3").unwrap();
        assert!(
            finding
                .suggestion
                .contains("`relish drain node-3` again gives it a new timeout"),
            "{}",
            finding.suggestion
        );
        assert!(!finding.suggestion.contains("--force"));
    }

    // A drain an OS rollout owns (#661).

    /// node-3 as OS rollout `os-3` holds it: its drain, and both of the
    /// rollout's cordon marks.
    fn rollout_node(mut drain: DrainStatus) -> CordonObservation {
        drain.set_by = "OS rollout os-3".to_string();
        drain.owner = crate::cluster::drain::DrainOwner::OsRollout {
            rollout_id: "os-3".to_string(),
        };
        drain.rollout_hold = Some(RolloutHold::Draining { waits: true });
        CordonObservation {
            node_id: "node-3".to_string(),
            cordoned_by: vec![
                mark(CordonReason::Drain, "OS rollout os-3"),
                mark(CordonReason::OsRollout, "OS rollout os-3"),
            ],
            drain: Some(drain),
            restart: None,
        }
    }

    /// node-4 with a drain of alice's own that holds `status`' work.
    fn operators_node(mut drain: DrainStatus) -> CordonObservation {
        drain.node = "node-4".to_string();
        CordonObservation {
            node_id: "node-4".to_string(),
            cordoned_by: vec![mark(CordonReason::Drain, "alice")],
            drain: Some(drain),
            restart: None,
        }
    }

    /// Everything the report says that names `node`: each finding's
    /// title, details and next step, and each OK row.
    fn said_about<'a>(report: &'a WtfReport, node: &str) -> Vec<&'a str> {
        let mut said: Vec<&str> = report
            .critical
            .iter()
            .chain(&report.warnings)
            .flat_map(|finding| {
                std::iter::once(finding.title.as_str())
                    .chain(std::iter::once(finding.suggestion.as_str()))
                    .chain(finding.details.iter().map(String::as_str))
            })
            .collect();
        said.extend(report.ok.iter().map(|ok| ok.description.as_str()));
        said.retain(|text| text.contains(node));
        said
    }

    /// An operator ends their own drain with `relish uncordon` or forces
    /// it; neither is theirs to do to a rollout's.
    fn assert_no_operator_advice(report: &WtfReport, node: &str) {
        let said = said_about(report, node);
        assert!(!said.is_empty(), "nothing names {node}");
        for text in said {
            for advice in ["relish uncordon", "--force"] {
                assert!(!text.contains(advice), "{text}");
            }
        }
    }

    /// A rollout never moves a volume app and doesn't wait for one: it
    /// Several waiting replicas are worded as several.
    #[test]
    fn a_drain_with_two_waiting_replicas_words_them_in_the_plural() {
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Draining);
        status.waiting = (0..2)
            .map(|ordinal| crate::cluster::drain::WaitingWorkload {
                app: AppId::new("web", "default"),
                ordinal,
                reason: crate::meat::types::UnplacedReason::NoRoom.into(),
                required: Vec::new(),
            })
            .collect();
        inputs.cluster.cordons = available(vec![draining_node(status)]);

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "drain-waiting", "node.node-3").expect("a warning");
        assert_eq!(
            finding.title,
            "node node-3 is draining, and no node can take a replacement for 2 replicas on it"
        );
        assert!(
            finding.suggestion.starts_with(
                "the replicas keep running on node-3 and move by themselves once another \
                 node can take them, so"
            ),
            "{}",
            finding.suggestion
        );
    }

    /// The review of #3236: `drain-waiting` is an operator's warning. Under
    /// an OS rollout's drain the rollout waits and then pauses by itself,
    /// so the replica is a note that names the rollout.
    #[test]
    fn a_rollouts_drain_with_a_waiting_replica_is_a_note_not_a_warning() {
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Draining);
        status.waiting = vec![crate::cluster::drain::WaitingWorkload {
            app: AppId::new("web", "default"),
            ordinal: 1,
            reason: crate::meat::types::UnplacedReason::NoLabelMatch.into(),
            required: vec!["soak-bluegreen=yes".to_string()],
        }];
        inputs.cluster.cordons = available(vec![rollout_node(status)]);

        let report = diagnose(&inputs);

        assert!(finding_on(&report, "drain-waiting", "node.node-3").is_none());
        let notes = cordon_notes(&report);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].contains("1 replica waiting for a node that can take its replacement"),
            "{notes:?}"
        );
        assert_no_operator_advice(&report, "node-3");
    }

    /// rides the reboot. So a rollout's drain with blocked work is a note
    /// that names the rollout, while an operator's on another node is
    /// still theirs to decide about.
    #[test]
    fn a_rollouts_drain_with_work_that_cannot_move_is_a_note_naming_the_rollout() {
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Draining);
        status.moving = vec![replica("web")];
        status.blocked = vec![blocked("db", Blocker::ManagedVolume)];
        inputs.cluster.cordons =
            available(vec![rollout_node(status.clone()), operators_node(status)]);

        let report = diagnose(&inputs);

        assert_eq!(
            cordon_notes(&report),
            [
                "node node-3 is draining (started by OS rollout os-3 at 2026-12-19T21:28:45Z, \
                 times out 2026-12-19T21:29:30Z): 1 replica still moving, 1 workload that \
                 can't move; OS rollout os-3 reboots node-3 once everything it waits for is \
                 off it, with what can't move still on it, and uncordons it after (`relish os \
                 status`)"
            ]
        );
        assert!(finding_on(&report, "drain-blocked", "node.node-3").is_none());
        assert_no_operator_advice(&report, "node-3");
        let operators = finding_on(&report, "drain-blocked", "node.node-4").expect("a warning");
        assert!(
            operators
                .suggestion
                .contains("`relish drain node-4 --force`"),
            "{}",
            operators.suggestion
        );
    }

    #[test]
    fn a_node_drained_for_a_rollout_is_a_note_that_says_the_rollout_reboots_it() {
        let mut inputs = healthy_inputs();
        inputs.cluster.cordons = available(vec![rollout_node(drain(DrainPhase::Drained))]);

        let report = diagnose(&inputs);

        assert_eq!(
            cordon_notes(&report),
            [
                "node node-3 is drained (started by OS rollout os-3 at 2026-12-19T21:28:45Z): \
                 OS rollout os-3 updates and reboots node-3, and uncordons it after (`relish \
                 os status`)"
            ]
        );
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    }

    /// The same drain with the rollout holding the node as `hold`.
    fn held(mut node: CordonObservation, hold: RolloutHold) -> CordonObservation {
        if let Some(drain) = node.drain.as_mut() {
            drain.rollout_hold = Some(hold);
        }
        node
    }

    const PAUSED_WAYS_ON: &str = "OS rollout os-3 paused on node-3 when its drain ran out of \
        time, and stays paused until you resume or abort it: `relish os status` shows the \
        rollout; `relish os resume` carries on and gives the drain a fresh timeout, `relish os \
        resume --skip-drain node-3` reboots the node without waiting on the drain (what still \
        runs there goes down with the node), and `relish os abort` ends the rollout and its \
        hold on the node; `relish drain status node-3` shows the drain";

    /// The rollout pauses on a node whose drain runs out of time with work
    /// it waits for (`os::rollout::step`). That needs a decision, so it's a
    /// warning, and the ways on are the rollout's.
    #[test]
    fn a_rollout_paused_on_a_drain_is_a_warning_with_the_rollouts_ways_on() {
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::TimedOut);
        status.moving = vec![replica("web")];
        status.blocked = vec![blocked("db", Blocker::ManagedVolume)];
        inputs.cluster.cordons = available(vec![held(rollout_node(status), RolloutHold::Stalled)]);

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "drain-timed-out", "node.node-3").expect("a warning");
        assert_eq!(
            finding.title,
            "node node-3's drain for OS rollout os-3 timed out and the rollout is paused on \
             it; it stays cordoned"
        );
        assert_eq!(finding.suggestion, PAUSED_WAYS_ON);
        assert_no_operator_advice(&report, "node-3");
        assert!(cordon_notes(&report).is_empty(), "the warning is its row");
    }

    /// Review of #3196, H1: the pause is latched in the rollout's record.
    /// The move that caused it finishes a minute later, and the rollout is
    /// still paused: with only blocked work left, and with nothing left at
    /// all, it's still the warning, and nothing says the rollout reboots
    /// the node.
    #[test]
    fn a_rollout_stays_a_warning_after_the_work_it_paused_on_has_gone() {
        let mut only_blocked = drain(DrainPhase::TimedOut);
        only_blocked.blocked = vec![blocked("db", Blocker::ManagedVolume)];
        let mut drained = drain(DrainPhase::Drained);
        drained.deadline_unix_secs = DRAIN_STARTED + 45;
        for status in [only_blocked, drained] {
            let mut inputs = healthy_inputs();
            inputs.cluster.cordons =
                available(vec![held(rollout_node(status), RolloutHold::Stalled)]);

            let report = diagnose(&inputs);

            let finding = finding_on(&report, "drain-timed-out", "node.node-3").expect("a warning");
            assert_eq!(finding.suggestion, PAUSED_WAYS_ON);
            assert!(cordon_notes(&report).is_empty(), "the warning is its row");
            for text in said_about(&report, "node-3") {
                assert!(!text.contains("reboots node-3 once"), "{text}");
                assert!(!text.contains("updates and reboots"), "{text}");
            }
            assert_no_operator_advice(&report, "node-3");
        }
    }

    /// A timeout that passes with only blocked work left holds no rollout:
    /// the node is about to be told to update.
    #[test]
    fn a_rollouts_drain_that_timed_out_with_the_rollout_still_running_is_a_note() {
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::TimedOut);
        status.blocked = vec![blocked("db", Blocker::ManagedVolume)];
        inputs.cluster.cordons = available(vec![rollout_node(status)]);

        let report = diagnose(&inputs);

        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert_eq!(
            cordon_notes(&report),
            [
                "node node-3 is draining (started by OS rollout os-3 at 2026-12-19T21:28:45Z, \
                 timed out 2026-12-19T21:29:30Z): 1 workload that can't move; OS rollout os-3 \
                 reboots node-3 once everything it waits for is off it, with what can't move \
                 still on it, and uncordons it after (`relish os status`)"
            ]
        );
    }

    /// Review of #3196, M1: a node that's updating has stopped reporting,
    /// and its reboot can outlast the drain's timeout. The rollout is
    /// running: no warning, and no advice to resume what isn't paused.
    #[test]
    fn a_rollouts_drain_past_its_timeout_while_the_node_updates_is_a_note() {
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::TimedOut);
        status.awaiting_report = true;
        inputs.cluster.cordons = available(vec![held(rollout_node(status), RolloutHold::Updating)]);

        let report = diagnose(&inputs);

        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert_eq!(
            cordon_notes(&report),
            [
                "node node-3 is being updated by OS rollout os-3 (its drain: started by OS \
                 rollout os-3 at 2026-12-19T21:28:45Z, timed out 2026-12-19T21:29:30Z; no \
                 fresh report from node-3 yet): the rollout uncordons it once it's back \
                 (`relish os status`)"
            ]
        );
        // Drained or not makes no difference to a node that's updating.
        inputs.cluster.cordons = available(vec![held(
            rollout_node(drain(DrainPhase::Drained)),
            RolloutHold::Updating,
        )]);
        assert_eq!(
            cordon_notes(&diagnose(&inputs)),
            [
                "node node-3 is being updated by OS rollout os-3 (its drain: started by OS \
                 rollout os-3 at 2026-12-19T21:28:45Z): the rollout uncordons it once it's \
                 back (`relish os status`)"
            ]
        );
        for text in said_about(&report, "node-3") {
            assert!(!text.contains("relish os resume"), "{text}");
        }
    }

    /// `relish os resume --skip-drain`: the rollout doesn't wait, so the
    /// note doesn't say it does. (A cluster's only live node isn't waited
    /// for either, but that's gossip's fact, not the record's: it's told
    /// to update within a tick, and then reads as updating.)
    #[test]
    fn a_skipped_drain_is_a_note_that_says_the_rollout_does_not_wait() {
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Draining);
        status.moving = vec![replica("web")];
        inputs.cluster.cordons = available(vec![held(
            rollout_node(status),
            RolloutHold::Draining { waits: false },
        )]);

        let report = diagnose(&inputs);

        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert_eq!(
            cordon_notes(&report),
            [
                "node node-3 is draining (started by OS rollout os-3 at 2026-12-19T21:28:45Z, \
                 times out 2026-12-19T21:29:30Z): 1 replica still moving; OS rollout os-3 was \
                 told not to wait on this drain (`--skip-drain`): it reboots node-3 with \
                 what's left on it, and uncordons it after (`relish os status`)"
            ]
        );
    }

    /// #3098 with #661: an app's rollout that waits for a node's drain is
    /// told what ends that drain. For an OS rollout's, that isn't `relish
    /// uncordon`. The wait itself names the owner, so `wtf --app` says it
    /// with no cordons in scope.
    #[test]
    fn an_app_rollout_waiting_for_an_os_rollouts_drain_is_not_told_to_uncordon() {
        let mut inputs = healthy_inputs();
        let mut app = down("api");
        app.rollout_waiting_on = vec![crate::cluster::rollout::RolloutWait {
            node: "node-3".to_string(),
            rollout: 3,
            granted_at_unix_ms: 1_000,
            reason: crate::cluster::rollout::RolloutWaitReason::Drain,
            os_rollout: Some("os-3".to_string()),
        }];
        inputs.applications.replicas = available(vec![app]);

        let report = diagnose(&inputs);

        let finding =
            finding_on(&report, "rollout-waiting-for-drain", "app.api/default").expect("a warning");
        assert_eq!(
            finding.suggestion,
            "`relish drain status node-3` says what the drain still waits for and what OS \
             rollout os-3, whose drain it is, does next; the drain ends when that rollout \
             lets go of node-3 (after its reboot, if its update fails, or with `relish os \
             abort`), and the app's rollout then rolls the replicas still there where they \
             are"
        );
        assert_no_operator_advice(&report, "node-3");
    }

    /// Review of #3196, L4: a drain lists every activated move off its
    /// node, so an operator's move that needs recovery shows under a
    /// rollout's drain too. It keeps the drain from reading drained, but
    /// the rollout doesn't wait for it, and the finding says so.
    #[test]
    fn a_move_needing_recovery_under_a_rollouts_drain_says_the_rollout_does_not_wait() {
        use crate::moves::MovePhase;
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Draining);
        status.moving_cold = vec![cold("db", Some((4, MovePhase::RecoveryRequired, NOW - 30)))];
        inputs.cluster.cordons = available(vec![rollout_node(status)]);

        let report = diagnose(&inputs);

        let finding =
            finding_on(&report, "drain-move-unfinished", "node.node-3").expect("a warning");
        assert!(
            finding.suggestion.ends_with(
                "which may be its last good one. OS rollout os-3 doesn't wait for the move: \
                 it reboots node-3 whatever the move's state (`relish os status`)"
            ),
            "{}",
            finding.suggestion
        );
    }

    /// Review round 2, (b): a paused rollout reboots nothing, and one
    /// that's updating the node already has. The sentence follows the
    /// hold.
    #[test]
    fn a_move_needing_recovery_under_a_rollouts_drain_is_worded_by_the_hold() {
        use crate::moves::MovePhase;
        for (hold, tail) in [
            (
                RolloutHold::Stalled,
                "which may be its last good one. OS rollout os-3 is paused on node-3 and \
                 reboots nothing until `relish os resume`; it doesn't wait for the move \
                 (`relish os status`)",
            ),
            (
                RolloutHold::Updating,
                "which may be its last good one. OS rollout os-3 is updating node-3, and \
                 didn't wait for the move (`relish os status`)",
            ),
        ] {
            let mut inputs = healthy_inputs();
            let mut status = drain(DrainPhase::TimedOut);
            status.moving_cold = vec![cold("db", Some((4, MovePhase::RecoveryRequired, NOW - 30)))];
            inputs.cluster.cordons = available(vec![held(rollout_node(status), hold)]);

            let report = diagnose(&inputs);

            let finding =
                finding_on(&report, "drain-move-unfinished", "node.node-3").expect("a warning");
            assert!(finding.suggestion.ends_with(tail), "{}", finding.suggestion);
            assert!(!finding.suggestion.contains("it reboots node-3"));
        }
    }

    // Cold moves under a drain (`--move-volumes`, #657, #659).

    /// A volume replica of `app` that a drain moves cold: on move `id` to
    /// node-b in `phase` since `since_secs`, or still waiting for a move.
    fn cold(
        app: &str,
        at: Option<(u64, crate::moves::MovePhase, u64)>,
    ) -> crate::cluster::drain::ColdMoveWorkload {
        crate::cluster::drain::ColdMoveWorkload {
            app: AppId::new(app, "default"),
            ordinal: 0,
            move_id: at.map(|(id, _, _)| crate::moves::MoveId(id)),
            phase: at.map(|(_, phase, _)| phase),
            target: at.map(|_| "node-b".to_string()),
            since_unix_ms: at.map(|(_, _, since_secs)| since_secs * 1000),
            requested_by: at.map(|_| "drain node-3".to_string()),
            cause: at.map(|_| crate::moves::MoveCause::Drain {
                node: "node-3".into(),
            }),
            waiting: at
                .is_none()
                .then(|| crate::cluster::drain::COLD_MOVE_FINDING_A_NODE.to_string()),
            transfer: None,
        }
    }

    /// A drain with one cold move under way is a note, and says where the
    /// replica is going and how far its move has got, in the phase's name
    /// from `relish move status`.
    #[test]
    fn a_drain_with_a_cold_move_under_way_is_a_note_naming_target_and_phase() {
        use crate::moves::MovePhase;
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Draining);
        status.moving_cold = vec![cold("db", Some((4, MovePhase::SourceFenced, NOW - 30)))];
        inputs.cluster.cordons = available(vec![draining_node(status)]);

        let report = diagnose(&inputs);

        assert_eq!(
            cordon_notes(&report),
            [
                "node node-3 is draining (started by alice at 2026-12-19T21:28:45Z, times out \
                 2026-12-19T21:29:30Z): 1 replica moving cold to node-b (source-fenced); \
                 `relish drain status node-3` follows it"
            ]
        );
        // A replica that moves cold doesn't block the drain.
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    }

    /// A replica with no move yet says so in the words `relish drain
    /// status` uses: here, that the leader is finding it a node.
    #[test]
    fn a_volume_replica_with_no_move_yet_is_waiting_for_a_node() {
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Draining);
        status.moving_cold = vec![cold("db", None)];
        inputs.cluster.cordons = available(vec![draining_node(status)]);

        let report = diagnose(&inputs);

        assert_eq!(
            cordon_notes(&report),
            [
                "node node-3 is draining (started by alice at 2026-12-19T21:28:45Z, times out \
                 2026-12-19T21:29:30Z): 1 replica moving cold (no move yet: the leader is \
                 finding a node to move it to); `relish drain status node-3` follows it"
            ]
        );
    }

    /// A replica the council would refuse to move has a node to go to: the
    /// note, the "left" line and its `cold:` line give the council's
    /// reason, the one `relish drain status` prints, not "waiting for a
    /// node".
    #[test]
    fn a_replica_the_council_would_refuse_to_move_says_why_it_waits() {
        const WHY: &str =
            "app default/db already has 1 replica(s) moving, and may have 1 down at once";
        let held = crate::cluster::drain::ColdMoveWorkload {
            waiting: Some(WHY.to_string()),
            ..cold("db", None)
        };
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Draining);
        status.moving_cold = vec![held.clone()];
        inputs.cluster.cordons = available(vec![draining_node(status.clone())]);

        let report = diagnose(&inputs);

        assert_eq!(
            cordon_notes(&report),
            [format!(
                "node node-3 is draining (started by alice at 2026-12-19T21:28:45Z, times out \
                 2026-12-19T21:29:30Z): 1 replica moving cold (no move yet: {WHY}); `relish \
                 drain status node-3` follows it"
            )]
        );

        // Timed out, it's a finding with detail lines.
        status.phase = DrainPhase::TimedOut;
        inputs.cluster.cordons = available(vec![draining_node(status.clone())]);
        let report = diagnose(&inputs);
        let finding = finding_on(&report, "drain-timed-out", "node.node-3").expect("a warning");
        assert_eq!(
            finding.details[1..],
            [
                format!("left: 1 replica moving cold (no move yet: {WHY})"),
                format!("cold: app db/default replica 0: no move yet: {WHY}"),
            ]
        );
        // One sentence, shared with `relish drain status`.
        let text = crate::relish::drain_cmd::render_status(&status);
        assert!(text.contains(&format!("no move yet: {WHY}")), "{text}");
    }

    /// `drain-blocked` is for what never moves by itself. A replica that
    /// moves cold beside one that's blocked is listed, but not counted as
    /// blocked.
    #[test]
    fn a_cold_moving_replica_is_not_counted_as_blocked() {
        use crate::moves::MovePhase;
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Draining);
        status.moving_cold = vec![cold("db", Some((4, MovePhase::Prepared, NOW - 30)))];
        status.blocked = vec![blocked("files", Blocker::HostPath)];
        inputs.cluster.cordons = available(vec![draining_node(status)]);

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "drain-blocked", "node.node-3").expect("a warning");
        assert_eq!(
            finding.title,
            "node node-3 is draining, and 1 workload(s) on it can't move"
        );
        assert_eq!(
            finding.details,
            [
                "started by alice at 2026-12-19T21:28:45Z, times out 2026-12-19T21:29:30Z",
                "left: 1 replica moving cold to node-b (prepared), 1 workload that can't move",
                "blocked: app files/default replica 0 (host_path): keeps its data in a host \
                 path on this node",
                "cold: app db/default replica 0: move m4 to node-b is prepared",
            ]
        );
    }

    /// A timed-out drain lists its cold moves with what else is left.
    #[test]
    fn a_timed_out_drain_lists_its_cold_moves() {
        use crate::moves::MovePhase;
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::TimedOut);
        status.moving_cold = vec![
            cold("db", Some((4, MovePhase::SourceFenced, NOW - 30))),
            cold("queue", None),
        ];
        inputs.cluster.cordons = available(vec![draining_node(status)]);

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "drain-timed-out", "node.node-3").expect("a warning");
        assert_eq!(
            finding.details,
            [
                "started by alice at 2026-12-19T21:28:45Z, timed out 2026-12-19T21:29:30Z",
                "left: 2 replicas moving cold",
                "cold: app db/default replica 0: move m4 to node-b is source-fenced",
                "cold: app queue/default replica 0: no move yet: the leader is finding a node \
                 to move it to",
            ]
        );
        assert!(finding_on(&report, "drain-blocked", "node.node-3").is_none());
    }

    /// A move that is recovery-required never completes by itself, and the
    /// drain lists it until it does: a warning that names the move and the
    /// two commands the manual gives for it.
    #[test]
    fn a_drain_whose_move_needs_recovery_is_a_warning_with_the_way_on() {
        use crate::moves::MovePhase;
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Draining);
        status.moving_cold = vec![cold("db", Some((4, MovePhase::RecoveryRequired, NOW - 30)))];
        inputs.cluster.cordons = available(vec![draining_node(status)]);

        let report = diagnose(&inputs);

        let finding =
            finding_on(&report, "drain-move-unfinished", "node.node-3").expect("a warning");
        assert_eq!(
            finding.title,
            "node node-3's drain can't finish: 1 cold move(s) need recovery"
        );
        assert_eq!(
            finding.details,
            [
                "started by alice at 2026-12-19T21:28:45Z, times out 2026-12-19T21:29:30Z",
                "left: 1 replica moving cold to node-b (recovery-required)",
                "cold: app db/default replica 0: move m4 to node-b is recovery-required",
            ]
        );
        assert_eq!(
            finding.suggestion,
            "`relish move status m4` shows why it stopped; node-b keeps the replica and keeps \
             trying it, and `relish move resolve m4` releases it to ordinary scheduling. A \
             move that needs recovery keeps this drain from reporting drained. Once it's \
             resolved the drain can finish, and `relish drain status node-3` then names where \
             node-3 set the replica's copy aside, which may be its last good one"
        );
        assert!(cordon_notes(&report).is_empty(), "the warning is its row");
        assert!(finding_on(&report, "drain-blocked", "node.node-3").is_none());
        assert!(report.critical.is_empty());
    }

    /// A move off `node-3` that was released, with the tombstone it left.
    fn released_move(app: &str, id: u64) -> crate::cluster::drain::ReleasedMove {
        crate::cluster::drain::ReleasedMove {
            app: AppId::new(app, "default"),
            ordinal: 0,
            move_id: crate::moves::MoveId(id),
            tombstones: vec![crate::cluster::drain::TombstoneRef {
                node: "node-3".into(),
                path: format!("/data.move-tombstone-m{id}-e1"),
            }],
        }
    }

    /// A released move doesn't hold its drain: the node reads as drained.
    /// It's still a warning, not the "do the maintenance" note, because
    /// the node may hold the replica's last good copy; it names the
    /// tombstone in the words `relish drain status` uses, and never says
    /// the drain can't finish.
    #[test]
    fn a_drained_node_with_a_released_move_is_a_warning_naming_its_tombstone() {
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Drained);
        status.released = vec![released_move("db", 4)];
        inputs.cluster.cordons = available(vec![draining_node(status.clone())]);

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "drain-move-released", "node.node-3").expect("a warning");
        assert_eq!(
            finding.title,
            "don't wipe node node-3 yet: it may hold the last good copy of 1 replica(s) a \
             released move left behind"
        );
        assert_eq!(
            finding.details,
            [
                "started by alice at 2026-12-19T21:28:45Z",
                "released default/db replica 0 (move m4): don't wipe node-3 until you've \
                 checked db#0 has its data elsewhere; its last good copy was set aside as \
                 /data.move-tombstone-m4-e1 on node-3; `relish volumes` lists it if it's \
                 still there",
            ]
        );
        // One sentence, shared with `relish drain status`.
        assert!(
            crate::relish::drain_cmd::render_status(&status).contains(&finding.details[1]),
            "{}",
            crate::relish::drain_cmd::render_status(&status)
        );
        assert_eq!(
            finding.suggestion,
            "a released move doesn't hold the drain, and its replica is scheduled like any \
             other again: `relish move status m4` shows why it was released, and `relish \
             volumes` whether the copy the move set aside is still on node-3. A replica can \
             run healthy on an empty volume, so don't go by `relish status`: keep node-3's \
             disk as it is until you've checked the replica has its data elsewhere"
        );
        assert!(!finding.suggestion.contains("reporting drained"));
        assert!(cordon_notes(&report).is_empty(), "the warning is its row");
        assert!(finding_on(&report, "drain-move-unfinished", "node.node-3").is_none());
        assert!(report.critical.is_empty());
    }

    /// Several released moves read as several: each replica's data is the
    /// test, never its health (#3189 review).
    #[test]
    fn several_released_moves_ask_for_each_replicas_data_not_its_health() {
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Drained);
        status.released = vec![released_move("db", 4), released_move("queue", 5)];
        inputs.cluster.cordons = available(vec![draining_node(status)]);

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "drain-move-released", "node.node-3").expect("a warning");
        assert_eq!(
            finding.suggestion,
            "a released move doesn't hold the drain, and its replica is scheduled like any \
             other again: `relish move status m4`, `relish move status m5` show why each was \
             released, and `relish volumes` whether the copies the moves set aside are still \
             on node-3. A replica can run healthy on an empty volume, so don't go by `relish \
             status`: keep node-3's disk as it is until you've checked each replica has its \
             data elsewhere"
        );
    }

    /// The tombstone `released_move` or a move needing recovery left on
    /// `node-3`, as the collector found it there.
    fn kept_tombstone(id: u64, phase: crate::moves::MovePhase) -> MoveTombstoneObservation {
        MoveTombstoneObservation {
            node_id: "node-3".into(),
            namespace: "default".into(),
            app: "db".into(),
            ordinal: 0,
            path: format!("/data.move-tombstone-m{id}-e1"),
            disk_bytes: 3 << 30,
            move_id: crate::moves::MoveId(id),
            phase,
            target: "node-b".into(),
            mode: crate::moves::MoveMode::Cold,
            reason: Some("target node-b was lost".into()),
        }
    }

    /// #3189: nothing removes the tombstone of a move that was released,
    /// and it may be the replica's last good copy. With no drain on its
    /// node nothing else in `wtf` says so; the warning names the move, the
    /// volume and its size, and gives the removal only for after someone
    /// has checked the replica has its data: a replica runs healthy on an
    /// empty volume too, so health isn't the test.
    #[test]
    fn a_released_moves_tombstone_is_a_warning_naming_the_move_and_the_volume() {
        let mut inputs = healthy_inputs();
        inputs.cluster.move_tombstones =
            available(vec![kept_tombstone(4, crate::moves::MovePhase::Released)]);

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "move-tombstone-kept", "node.node-3").expect("a warning");
        assert_eq!(
            finding.title,
            "volume /data.move-tombstone-m4-e1 of default/db on node node-3 may be the last \
             good copy of replica 0: move m4 was released (3.0 GiB)"
        );
        assert_eq!(
            finding.details,
            [
                "move m4 set it aside on node-3 when it moved default/db replica 0 to node-b, \
                 and was released before it completed, so node-3 keeps it until you remove it",
                "why: target node-b was lost",
                "it holds 3221225472 bytes on node-3, which nothing frees until it's removed",
            ]
        );
        assert_eq!(
            finding.suggestion,
            "`relish move status m4` shows why it was released. A replica can run healthy on \
             an empty volume, so don't go by `relish status`: keep node-3's disk as it is \
             until you've checked the replica has its data. After that, if nothing needs the \
             old copy, remove it with `relish volumes delete db /data.move-tombstone-m4-e1 \
             -n default --node node-3`, which can't be undone"
        );
        assert!(finding_on(&report, "volume-orphaned", "node.node-3").is_none());
        assert!(report.critical.is_empty());
    }

    /// #3189: a move that needs recovery keeps its tombstone too, and the
    /// way on is the move's: its target keeps trying the replica until
    /// `relish move resolve`.
    #[test]
    fn a_tombstone_of_a_move_that_needs_recovery_is_a_warning_with_the_moves_way_on() {
        let mut inputs = healthy_inputs();
        let mut tombstone = kept_tombstone(4, crate::moves::MovePhase::RecoveryRequired);
        tombstone.reason = None;
        inputs.cluster.move_tombstones = available(vec![tombstone]);

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "move-tombstone-kept", "node.node-3").expect("a warning");
        assert_eq!(
            finding.title,
            "volume /data.move-tombstone-m4-e1 of default/db on node node-3 may be the last \
             good copy of replica 0: move m4 needs recovery (3.0 GiB)"
        );
        assert_eq!(
            finding.details,
            [
                "move m4 set it aside on node-3 when it moved default/db replica 0 to node-b, \
                 and needs recovery, so node-3 keeps it until you remove it",
                "it holds 3221225472 bytes on node-3, which nothing frees until it's removed",
            ]
        );
        assert_eq!(
            finding.suggestion,
            "`relish move status m4` shows why it stopped; node-b keeps the replica and keeps \
             trying it, and `relish move resolve m4` releases it to ordinary scheduling. A \
             replica can run healthy on an empty volume, so don't go by its health: keep \
             node-3's disk as it is until you've checked the replica has its data. After \
             that, if nothing needs the old copy, remove it with `relish volumes delete db \
             /data.move-tombstone-m4-e1 -n default --node node-3`, which can't be undone"
        );
    }

    /// #3189 review: a failover's tombstone is the dead source's old copy,
    /// which may hold writes the standby never got. The finding says it
    /// was a failover, and the removal waits for those writes too.
    #[test]
    fn a_failovers_tombstone_says_so_and_asks_for_the_lost_writes_first() {
        use crate::moves::{MoveMode, MovePhase};
        let mut inputs = healthy_inputs();
        let mut released = kept_tombstone(4, MovePhase::Released);
        released.mode = MoveMode::Failover;
        let mut recovering = kept_tombstone(5, MovePhase::RecoveryRequired);
        recovering.mode = MoveMode::Failover;
        recovering.reason = None;
        inputs.cluster.move_tombstones = available(vec![released, recovering]);

        let report = diagnose(&inputs);

        let kept: Vec<&WtfFinding> = report
            .warnings
            .iter()
            .filter(|finding| finding.id == "move-tombstone-kept")
            .collect();
        assert_eq!(kept.len(), 2);
        assert_eq!(
            kept[0].details,
            [
                "move m4 set it aside on node-3 when it failed default/db replica 0 over to \
                 node-b, and was released before it completed, so node-3 keeps it until you \
                 remove it",
                "why: target node-b was lost",
                "it may hold writes the failover lost: copy out what you need before you \
                 remove it",
                "it holds 3221225472 bytes on node-3, which nothing frees until it's removed",
            ]
        );
        assert_eq!(
            kept[0].suggestion,
            "`relish move status m4` shows why it was released. A replica can run healthy on \
             an empty volume, so don't go by `relish status`: keep node-3's disk as it is \
             until you've checked the replica has its data and you've copied out any writes \
             the failover lost. After that, if nothing needs the old copy, remove it with \
             `relish volumes delete db /data.move-tombstone-m4-e1 -n default --node node-3`, \
             which can't be undone"
        );
        assert_eq!(
            kept[1].details,
            [
                "move m5 set it aside on node-3 when it failed default/db replica 0 over to \
                 node-b, and needs recovery, so node-3 keeps it until you remove it",
                "it may hold writes the failover lost: copy out what you need before you \
                 remove it",
                "it holds 3221225472 bytes on node-3, which nothing frees until it's removed",
            ]
        );
        assert_eq!(
            kept[1].suggestion,
            "`relish move status m5` shows why it stopped; node-b keeps the replica and keeps \
             trying it, and `relish move resolve m5` releases it to ordinary scheduling. A \
             replica can run healthy on an empty volume, so don't go by its health: keep \
             node-3's disk as it is until you've checked the replica has its data and \
             you've copied out any writes the failover lost. After that, if nothing needs \
             the old copy, remove it with `relish volumes delete db \
             /data.move-tombstone-m5-e1 -n default --node node-3`, which can't be undone"
        );
    }

    /// #3189 review: a restore's tombstone is the volume's old home, set
    /// aside when an archive was unpacked elsewhere. The replica starts
    /// from the archive, so the old copy may hold everything written since
    /// it was taken: the details say so, and the removal waits for those
    /// writes too, whether the move was released or needs recovery.
    #[test]
    fn a_restores_tombstone_says_the_replica_was_restored_from_an_archive() {
        use crate::moves::{MoveMode, MovePhase};
        let mut inputs = healthy_inputs();
        let mut released = kept_tombstone(4, MovePhase::Released);
        released.mode = MoveMode::Restore;
        let mut recovering = kept_tombstone(5, MovePhase::RecoveryRequired);
        recovering.mode = MoveMode::Restore;
        recovering.reason = None;
        inputs.cluster.move_tombstones = available(vec![released, recovering]);

        let report = diagnose(&inputs);

        let kept: Vec<&WtfFinding> = report
            .warnings
            .iter()
            .filter(|finding| finding.id == "move-tombstone-kept")
            .collect();
        assert_eq!(kept.len(), 2);
        assert_eq!(
            kept[0].details,
            [
                "move m4 set it aside on node-3 when it restored default/db replica 0 onto \
                 node-b from an archive, and was released before it completed, so node-3 \
                 keeps it until you remove it",
                "why: target node-b was lost",
                "it may hold writes newer than the archive: copy out what you need before you \
                 remove it",
                "it holds 3221225472 bytes on node-3, which nothing frees until it's removed",
            ]
        );
        assert_eq!(
            kept[0].suggestion,
            "`relish move status m4` shows why it was released. A replica can run healthy on \
             an empty volume, so don't go by `relish status`: keep node-3's disk as it is \
             until you've checked the replica has its data and you've copied out any writes \
             newer than the archive. After that, if nothing needs the old copy, remove it \
             with `relish volumes delete db /data.move-tombstone-m4-e1 -n default --node \
             node-3`, which can't be undone"
        );
        assert_eq!(
            kept[1].details,
            [
                "move m5 set it aside on node-3 when it restored default/db replica 0 onto \
                 node-b from an archive, and needs recovery, so node-3 keeps it until you \
                 remove it",
                "it may hold writes newer than the archive: copy out what you need before you \
                 remove it",
                "it holds 3221225472 bytes on node-3, which nothing frees until it's removed",
            ]
        );
        assert_eq!(
            kept[1].suggestion,
            "`relish move status m5` shows why it stopped; node-b keeps the replica and keeps \
             trying it, and `relish move resolve m5` releases it to ordinary scheduling. A \
             replica can run healthy on an empty volume, so don't go by its health: keep \
             node-3's disk as it is until you've checked the replica has its data and \
             you've copied out any writes newer than the archive. After that, if nothing \
             needs the old copy, remove it with `relish volumes delete db \
             /data.move-tombstone-m5-e1 -n default --node node-3`, which can't be undone"
        );
    }

    /// #3189 review: a cold move carried the data itself, so its tombstone
    /// holds no writes the replica lacks by design: neither the failover's
    /// nor the restore's extra words appear, released or needing recovery.
    #[test]
    fn a_cold_moves_tombstone_asks_for_no_writes_to_be_copied_out() {
        use crate::moves::MovePhase;
        let mut inputs = healthy_inputs();
        inputs.cluster.move_tombstones = available(vec![
            kept_tombstone(4, MovePhase::Released),
            kept_tombstone(5, MovePhase::RecoveryRequired),
        ]);

        let report = diagnose(&inputs);

        let kept: Vec<&WtfFinding> = report
            .warnings
            .iter()
            .filter(|finding| finding.id == "move-tombstone-kept")
            .collect();
        assert_eq!(kept.len(), 2);
        for finding in kept {
            let text = format!("{} {}", finding.details.join(" "), finding.suggestion);
            assert!(!text.contains("copied out"), "{text}");
            assert!(!text.contains("copy out"), "{text}");
            assert!(!text.contains("it may hold writes"), "{text}");
            assert!(
                finding
                    .suggestion
                    .contains("until you've checked the replica has its data. After that"),
                "{}",
                finding.suggestion
            );
        }
    }

    /// #3189: a draining node's drain already names a released move's
    /// tombstone (`drain-move-released`) and a move that needs recovery
    /// (`drain-move-unfinished`), so the tombstone isn't reported twice.
    /// A tombstone of another move on the same node still is.
    #[test]
    fn a_tombstone_its_nodes_drain_already_names_is_reported_once_by_the_drain() {
        use crate::moves::MovePhase;
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Draining);
        status.released = vec![released_move("db", 4)];
        status.moving_cold = vec![cold("db", Some((5, MovePhase::RecoveryRequired, NOW - 30)))];
        inputs.cluster.cordons = available(vec![draining_node(status)]);
        inputs.cluster.move_tombstones = available(vec![
            kept_tombstone(4, MovePhase::Released),
            kept_tombstone(5, MovePhase::RecoveryRequired),
            kept_tombstone(6, MovePhase::Released),
        ]);

        let report = diagnose(&inputs);

        assert!(finding_on(&report, "drain-move-released", "node.node-3").is_some());
        assert!(finding_on(&report, "drain-move-unfinished", "node.node-3").is_some());
        let kept: Vec<&str> = report
            .warnings
            .iter()
            .filter(|finding| finding.id == "move-tombstone-kept")
            .map(|finding| finding.title.as_str())
            .collect();
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert!(kept[0].contains("/data.move-tombstone-m6-e1"), "{kept:?}");
    }

    /// #3189: a copy a move left on its target is still `volume-orphaned`,
    /// and the finding's first detail is the line `relish volumes` prints,
    /// which names the move.
    #[test]
    fn a_copy_a_move_left_behind_is_an_orphaned_volume_whose_reason_names_the_move() {
        use crate::bun::volume_retirement::NodeVolumes;
        let rows = crate::relish::volumes_cmd::classify(
            vec![NodeVolumes {
                node: "node-2".into(),
                volumes: vec![crate::grill::volume::ManagedVolumeRecord {
                    namespace: "default".into(),
                    app: "db".into(),
                    path: "/data.move-orphan-m4".into(),
                    backend: crate::grill::btrfs::VolumeBackend::Plain,
                    size_limit_bytes: None,
                    disk_bytes: 1 << 30,
                    retiring: false,
                    owed_copy: None,
                    tombstone: None,
                }],
            }],
            &[],
        );
        let mut inputs = healthy_inputs();
        inputs.cluster.orphan_volumes = available(vec![OrphanVolumeObservation {
            node_id: "node-2".into(),
            namespace: "default".into(),
            app: "db".into(),
            path: "/data.move-orphan-m4".into(),
            disk_bytes: 1 << 30,
            reason: rows[0].reason.clone(),
            removing: false,
            owed_copy: None,
        }]);

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "volume-orphaned", "node.node-2").expect("a warning");
        assert!(
            finding.details[0].starts_with("the copy of /data that move m4 was bringing")
                && finding.details[0].contains("It may be incomplete"),
            "{:?}",
            finding.details
        );
        assert!(
            finding
                .suggestion
                .contains("relish volumes delete db /data.move-orphan-m4 -n default --node node-2"),
            "{}",
            finding.suggestion
        );
    }

    /// Every drain finding names a released move first, as `relish drain
    /// status` does.
    #[test]
    fn a_blocked_drain_names_a_released_move_first() {
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Draining);
        status.released = vec![released_move("db", 4)];
        status.blocked = vec![blocked("files", Blocker::HostPath)];
        inputs.cluster.cordons = available(vec![draining_node(status)]);

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "drain-blocked", "node.node-3").expect("a warning");
        assert!(
            finding.details[1].starts_with("released default/db replica 0 (move m4): "),
            "{:?}",
            finding.details
        );
        assert!(finding_on(&report, "drain-move-released", "node.node-3").is_some());
    }

    /// A drain holds every activated move off its node, whoever asked for
    /// it and with or without `--move-volumes`: one an operator asked for
    /// says so on its line.
    #[test]
    fn a_move_the_drain_did_not_ask_for_says_who_did() {
        use crate::moves::MovePhase;
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::TimedOut);
        let mut alices = cold("web", Some((5, MovePhase::Active, NOW - 30)));
        alices.requested_by = Some("alice".into());
        alices.cause = Some(crate::moves::MoveCause::Operator);
        status.moving_cold = vec![
            cold("db", Some((4, MovePhase::SourceFenced, NOW - 30))),
            alices,
        ];
        inputs.cluster.cordons = available(vec![draining_node(status)]);

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "drain-timed-out", "node.node-3").expect("a warning");
        assert_eq!(
            finding.details[2..],
            [
                "cold: app db/default replica 0: move m4 to node-b is source-fenced",
                "cold: app web/default replica 0: move m5 to node-b is active, requested by \
                 alice",
            ]
        );
    }

    /// The leader cancels a move that makes no progress for ten minutes
    /// before activation, and holds one for recovery after it. A move that
    /// has sat in one phase for longer is a hint that the leader isn't
    /// getting to it.
    #[test]
    fn a_cold_move_past_its_phases_deadline_is_a_warning() {
        use crate::moves::MovePhase;
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Draining);
        status.moving_cold = vec![
            cold("db", Some((4, MovePhase::SourceFenced, NOW - 14 * 60))),
            // Within its deadline: fifteen minutes to turn healthy.
            cold(
                "queue",
                Some((5, MovePhase::SourceIndependent, NOW - 14 * 60)),
            ),
        ];
        inputs.cluster.cordons = available(vec![draining_node(status)]);

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "drain-move-stuck", "node.node-3").expect("a warning");
        assert_eq!(
            finding.title,
            "node node-3's drain waits on 1 cold move(s) with no progress recorded for longer \
             than the leader allows"
        );
        assert_eq!(
            finding.details,
            [
                "started by alice at 2026-12-19T21:28:45Z, times out 2026-12-19T21:29:30Z",
                "move m4 of app db/default replica 0 to node-b is source-fenced, with no \
                 progress recorded for 14m: the leader cancels a move that makes no progress \
                 for 10m before it activates",
            ]
        );
        assert_eq!(
            finding.suggestion,
            "a move's clock restarts when its phase changes and when the leader records \
             progress (a volume's copy, or the hashing before it), and a new leader starts \
             its own count again, so it may still act: `relish move status` shows each move \
             and what it waits for; `relish move cancel ID` ends one \
             that hasn't activated"
        );
        assert!(cordon_notes(&report).is_empty(), "the warning is its row");
    }

    #[test]
    fn a_cold_move_within_its_deadline_is_not_stuck() {
        use crate::moves::MovePhase;
        let mut inputs = healthy_inputs();
        let mut status = drain(DrainPhase::Draining);
        status.moving_cold = vec![
            cold("db", Some((4, MovePhase::SourceFenced, NOW - 9 * 60))),
            cold(
                "queue",
                Some((5, MovePhase::ActivationAuthorised, NOW - 9 * 60)),
            ),
        ];
        inputs.cluster.cordons = available(vec![draining_node(status)]);

        let report = diagnose(&inputs);

        assert!(finding_on(&report, "drain-move-stuck", "node.node-3").is_none());
        assert_eq!(cordon_notes(&report).len(), 1);
    }

    /// The exit test's second scenario: the apps a forced drain stopped are
    /// still down, and still critical, but each says the drain did it and
    /// that uncordoning brings it back.
    #[test]
    fn a_forced_drain_is_named_as_the_cause_of_the_apps_it_stopped() {
        let report = diagnose(&forced_drain_inputs());

        let drain = finding_on(&report, "drain-forced-stops", "node.node-3").expect("a warning");
        assert_eq!(
            drain.title,
            "a forced drain of node node-3 holds 2 replicas stopped until it's uncordoned"
        );
        assert_eq!(
            drain.details,
            [
                "started by alice at 2026-12-19T21:28:45Z",
                "stopped: app db/default replica 0 (managed_volume): forced; it keeps its \
                 data in a managed volume on this node, and stays stopped until uncordon",
                "stopped: app files/default replica 0 (host_path): forced; it keeps its data \
                 in a host path on this node, and stays stopped until uncordon",
            ]
        );
        assert_eq!(
            drain.suggestion,
            "their data is still on node-3, and they start nowhere else: do the maintenance, \
             then `relish uncordon node-3` starts them there again"
        );
        assert_eq!(drain.strands, ["app.db/default", "app.files/default"]);

        let cause = Some(WtfCause {
            id: "drain-forced-stops".to_string(),
            affected_resource: "node.node-3".to_string(),
            relation: CauseRelation::ForcedDrain,
        });
        let outage = finding_on(&report, "no-backends", "app.db/default").unwrap();
        assert!(
            report.critical.iter().any(|finding| finding == outage),
            "a service with no backend is down whoever stopped it"
        );
        assert_eq!(outage.cause, cause);
        assert_eq!(
            outage.details[1..],
            [
                "caused by a forced drain of node node-3 (started by alice at \
                 2026-12-19T21:28:45Z)",
                "stopped: app db/default replica 0 (managed_volume): forced; it keeps its \
                 data in a managed volume on this node, and stays stopped until uncordon",
            ]
        );
        assert_eq!(
            outage.suggestion,
            "the app isn't broken, a forced drain stopped it: its data is still on node-3, and \
             `relish uncordon node-3` starts it there again once the maintenance is done \
             (`relish drain status node-3` shows the drain)"
        );
        for app in ["app.db/default", "app.files/default"] {
            let short = finding_on(&report, "under-replicated", app).unwrap();
            assert_eq!(short.cause, cause, "{app}");
            assert!(short.suggestion.contains("relish uncordon node-3"), "{app}");
        }
        // The cause sorts ahead of what it causes.
        assert_eq!(report.warnings[0].id, "drain-forced-stops");
    }

    /// `wtf --app db` leaves the node's finding out, and the app's own
    /// findings still say the forced drain stopped it.
    #[test]
    fn a_scoped_diagnosis_still_says_a_forced_drain_stopped_its_app() {
        let mut inputs = forced_drain_inputs();
        inputs.app = Some("db".to_string());

        let report = diagnose(&inputs);

        assert!(finding_on(&report, "drain-forced-stops", "node.node-3").is_none());
        let outage = finding_on(&report, "no-backends", "app.db/default").unwrap();
        assert_eq!(
            outage.cause.as_ref().map(|cause| cause.id.as_str()),
            Some("drain-forced-stops")
        );
        assert!(outage.suggestion.contains("relish uncordon node-3"));
    }

    /// `app` wanting `desired` replicas with `running` of them up on node-1.
    fn short(app: &str, desired: u32, running: u32) -> ReplicaObservation {
        let mut app = down(app);
        app.desired_replicas = desired;
        app.placed = BTreeMap::from([("node-1".to_string(), desired.saturating_sub(1))]);
        app.running = BTreeMap::from([("node-1".to_string(), running)]);
        app
    }

    /// The review of #3120: a forced drain stopped one of three replicas
    /// and another is crashing. The drain explains half the shortfall, so
    /// the finding mentions it and keeps its own cause-less next step: the
    /// crash loop mustn't be hidden behind the drain.
    #[test]
    fn a_forced_drain_that_explains_only_part_of_a_shortfall_is_not_its_cause() {
        let mut inputs = forced_drain_inputs();
        inputs.applications.replicas = available(vec![short("db", 3, 1)]);
        inputs.applications.services = available(Vec::new());

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "under-replicated", "app.db/default").unwrap();
        assert_eq!(finding.cause, None);
        assert!(
            finding.suggestion.contains("relish logs db"),
            "its own next step stays: {}",
            finding.suggestion
        );
        assert_eq!(
            finding.details.last().map(String::as_str),
            Some(
                "a forced drain of node node-3 (started by alice at 2026-12-19T21:28:45Z) holds \
                 1 of its replicas stopped until `relish uncordon node-3`; that explains part \
                 of this, not all of it"
            )
        );
        let drain = finding_on(&report, "drain-forced-stops", "node.node-3").unwrap();
        assert_eq!(drain.strands, ["app.db/default", "app.files/default"]);
    }

    /// One of three replicas force-stopped and the other two running: the
    /// drain is the whole shortfall, so it's the cause.
    #[test]
    fn a_forced_drain_that_covers_the_whole_shortfall_is_its_cause() {
        let mut inputs = forced_drain_inputs();
        inputs.applications.replicas = available(vec![short("db", 3, 2)]);
        inputs.applications.services = available(Vec::new());

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "under-replicated", "app.db/default").unwrap();
        assert_eq!(
            finding.cause.as_ref().map(|cause| cause.id.as_str()),
            Some("drain-forced-stops")
        );
    }

    /// The review of #3120: two replicas, one force-stopped and one down on
    /// a healthy node. The service has no backend, and the drain isn't why
    /// the second replica is down.
    #[test]
    fn a_service_with_a_replica_down_elsewhere_is_not_blamed_on_the_forced_drain() {
        let mut inputs = forced_drain_inputs();
        inputs.applications.replicas = available(vec![short("db", 2, 0)]);
        inputs.applications.services = available(vec![ServiceObservation {
            app: "db".to_string(),
            namespace: "default".to_string(),
            desired_replicas: 2,
            healthy_backends: 0,
            total_backends: 1,
        }]);

        let report = diagnose(&inputs);

        let outage = finding_on(&report, "no-backends", "app.db/default").unwrap();
        assert_eq!(outage.cause, None);
        assert!(
            outage
                .suggestion
                .contains("check health-check configuration"),
            "{}",
            outage.suggestion
        );
        assert!(
            outage
                .details
                .last()
                .unwrap()
                .contains("that explains part of this, not all of it"),
            "{:?}",
            outage.details
        );
        let short = finding_on(&report, "under-replicated", "app.db/default").unwrap();
        assert_eq!(short.cause, None);
    }

    /// Forced stops on two drained nodes: the finding names both drains and
    /// both uncordons, not only the first.
    #[test]
    fn forced_stops_on_two_drained_nodes_name_both_drains() {
        let mut inputs = forced_drain_inputs();
        let mut second = drain(DrainPhase::Drained);
        second.node = "node-4".to_string();
        second.set_by = "bob".to_string();
        second.force = true;
        second.stopped = vec![ForcedStop {
            app: AppId::new("db", "default"),
            ordinal: 1,
            blocker: Blocker::ManagedVolume,
            reason: None,
            replicas_at_stop: 1,
        }];
        let mut cordons = inputs.cluster.cordons.value().unwrap().clone();
        cordons.push(CordonObservation {
            node_id: "node-4".to_string(),
            cordoned_by: vec![mark(CordonReason::Drain, "bob")],
            drain: Some(second),
            restart: None,
        });
        inputs.cluster.cordons = available(cordons);
        let mut db = down("db");
        db.desired_replicas = 2;
        inputs.applications.replicas = available(vec![db]);
        inputs.applications.services = available(Vec::new());

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "under-replicated", "app.db/default").unwrap();
        assert_eq!(
            finding.details[1..],
            [
                "caused by a forced drain of node node-3 (started by alice at \
                 2026-12-19T21:28:45Z)",
                "stopped: app db/default replica 0 (managed_volume): forced; it keeps its \
                 data in a managed volume on this node, and stays stopped until uncordon",
                "caused by a forced drain of node node-4 (started by bob at \
                 2026-12-19T21:28:45Z)",
                "stopped: app db/default replica 1 (managed_volume): forced; it keeps its \
                 data in a managed volume on this node, and stays stopped until uncordon",
            ]
        );
        assert_eq!(
            finding.suggestion,
            "the app isn't broken, forced drains stopped it: its data is still on node-3 and \
             node-4, and `relish uncordon node-3` and `relish uncordon node-4` start it there \
             again once the maintenance is done (`relish drain status node-3` and `relish \
             drain status node-4` show the drains)"
        );
        assert_eq!(
            finding
                .cause
                .as_ref()
                .map(|cause| cause.affected_resource.as_str()),
            Some("node.node-3")
        );
    }

    /// An app that's short for a reason of its own isn't blamed on a drain
    /// that stopped some other app.
    #[test]
    fn a_forced_drain_explains_only_the_apps_it_stopped() {
        let mut inputs = forced_drain_inputs();
        inputs.applications.replicas = available(vec![down("db"), down("other")]);

        let report = diagnose(&inputs);

        let other = finding_on(&report, "under-replicated", "app.other/default").unwrap();
        assert_eq!(other.cause, None);
        assert!(
            !other.suggestion.contains("uncordon"),
            "{}",
            other.suggestion
        );
    }

    /// #656: a waiting run's cordoned node says every reason it's held for
    /// and who set it, not only the first, and the way on names uncordon.
    #[test]
    fn a_waiting_job_names_every_reason_its_cordoned_node_is_held_for() {
        let mut inputs = healthy_inputs();
        inputs.cluster.job_waits = available(vec![crate::relish::wtf::JobWaitObservation {
            batch_id: 7,
            name: "nightly".to_string(),
            namespace: "ops".to_string(),
            reason: "every node that could run it is withheld".to_string(),
            nodes: vec!["node-2 (cordoned by an operator)".to_string()],
        }]);
        inputs.cluster.cordons = available(vec![CordonObservation {
            node_id: "node-2".to_string(),
            cordoned_by: vec![
                mark(CordonReason::Operator, "alice"),
                mark(CordonReason::Fault, "node-drain fault 7"),
            ],
            drain: None,
            restart: None,
        }]);

        let report = diagnose(&inputs);

        let finding = finding_on(&report, "jobs-waiting-on-nodes", "job.nightly/ops").unwrap();
        assert_eq!(
            finding.details,
            [
                "node-2 (cordoned by an operator)",
                "node node-2 is cordoned by an operator (set by alice at 2026-12-19T21:28:45Z) \
                 and by a node-drain fault (set by node-drain fault 7 at \
                 2026-12-19T21:28:45Z): it takes no new work (relish nodes, relish fault list)",
            ]
        );
        assert!(
            finding.suggestion.contains("`relish uncordon <node>`"),
            "{}",
            finding.suggestion
        );
        assert!(
            !finding.suggestion.contains("its upgrade or OS rollout"),
            "the stale wording: {}",
            finding.suggestion
        );
    }
}
