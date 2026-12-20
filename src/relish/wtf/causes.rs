//! How `wtf`'s findings relate: the dead node under an app is the cause of
//! the app's own findings (#2809), and so is a fault on the app (#2842) or a
//! forced drain that stopped its replicas (#656).
//!
//! The checks in [`super::diagnose`] each report what they see. This pass
//! runs after them and ties together the findings that share a cause. It
//! lives in its own file because it names other checks' finding ids, and
//! `relish agent explain` finds where an id is decided by searching
//! `diagnose.rs` for it, which needs each id in exactly one function there.

use std::collections::BTreeMap;

use crate::smoker::types::FaultType;

use super::diagnose::{
    app_matches, app_resource, drain_started, fault_apps, fault_effect, fault_provenance,
    forced_stop_line,
};
use super::model::{
    CauseRelation, FaultObservation, ReplicaObservation, WtfCause, WtfInputs, WtfReport,
};

/// Whether Mustard has given up on a node, or suspects it: the
/// `node-dead` finding's test.
pub(super) fn is_dead(membership_state: &str) -> bool {
    matches!(
        membership_state.to_ascii_lowercase().as_str(),
        "dead" | "suspect"
    )
}

/// The findings an app gets when the node under it dies (#2809).
const CAUSED_BY_A_DEAD_NODE: &[&str] = &[
    "no-backends",
    "replicas-unknown",
    "unschedulable",
    "under-replicated",
    "volume-home-away",
];

/// The findings that already name the node, and say what to do about it,
/// in their own details and suggestion (#2826): they gain the `cause`, but
/// not a second sentence about the node.
const ALREADY_NAME_THE_NODE: &[&str] = &["replicas-unknown"];

/// #2809: a dead node and the apps it strands are one problem, not
/// several. An app pinned to a dead node also reports `unschedulable` and
/// `no-backends`; all three are true, but an agent reading them side by side
/// chased the symptom. So each app finding that follows from a dead node
/// names it as its `cause`, says so in its details, and points at the node
/// first; the node's finding names the apps in `strands`; and
/// `finish`'s sort ranks the node above them. The ids don't change.
pub(super) fn relate_to_dead_nodes(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(nodes) = inputs.cluster.nodes.value() else {
        return;
    };
    let dead: BTreeMap<&str, &str> = nodes
        .iter()
        .filter(|node| is_dead(&node.membership_state))
        .map(|node| (node.node_id.as_str(), node.membership_state.as_str()))
        .collect();
    let Some(apps) = inputs.applications.replicas.value() else {
        return;
    };
    let stranded: BTreeMap<String, (&str, CauseRelation)> = apps
        .iter()
        .filter(|app| app_matches(inputs.app.as_deref(), &app.app))
        .filter_map(|app| {
            let (node, relation) = stranded_by(app, &dead)?;
            Some((app_resource(&app.app, &app.namespace), (node, relation)))
        })
        .collect();
    if stranded.is_empty() {
        return;
    }
    // The apps each dead node strands, and how.
    let mut strands: BTreeMap<&str, BTreeMap<String, CauseRelation>> = BTreeMap::new();
    for finding in report.critical.iter_mut().chain(report.warnings.iter_mut()) {
        if !CAUSED_BY_A_DEAD_NODE.contains(&finding.id.as_str()) {
            continue;
        }
        let Some(&(node, relation)) = stranded.get(&finding.affected_resource) else {
            continue;
        };
        if !ALREADY_NAME_THE_NODE.contains(&finding.id.as_str()) {
            let state = dead
                .get(node)
                .map_or_else(|| "dead".to_string(), |state| state.to_ascii_lowercase());
            finding.details.push(format!(
                "caused by node {node}, which is {state}: {}",
                cause_explanation(relation)
            ));
            if let Some(remedy) = cause_remedy(relation, node) {
                finding.suggestion =
                    format!("start with node {node}, in its node-dead finding: {remedy}");
            }
        }
        finding.cause = Some(WtfCause {
            id: "node-dead".to_string(),
            affected_resource: format!("node.{node}"),
            relation,
        });
        strands
            .entry(node)
            .or_default()
            .insert(finding.affected_resource.clone(), relation);
    }
    for finding in report
        .critical
        .iter_mut()
        .filter(|finding| finding.id == "node-dead")
    {
        let Some(node) = finding.affected_resource.strip_prefix("node.") else {
            continue;
        };
        let Some(apps) = strands.get(node) else {
            continue;
        };
        for (resource, relation) in apps {
            let app = resource.strip_prefix("app.").unwrap_or(resource);
            finding.details.push(format!(
                "strands app {app} ({}); its findings follow from this one",
                strand_word(*relation)
            ));
            finding.strands.push(resource.clone());
        }
    }
}

/// The dead node an app's trouble comes from, and how, or `None` when no
/// dead node holds it.
///
/// A replica the scheduler can't move stays placed on its dead node, so the
/// placements still name it.
fn stranded_by<'a>(
    app: &ReplicaObservation,
    dead: &BTreeMap<&'a str, &str>,
) -> Option<(&'a str, CauseRelation)> {
    let dead_node = |name: &str| dead.get_key_value(name).map(|(node, _)| *node);
    if let Some(home) = app.volume_home_away.as_deref()
        && let Some(node) = dead_node(home)
    {
        return Some((node, CauseRelation::VolumeHome));
    }
    let on_dead: Vec<(&'a str, u32)> = app
        .placed
        .iter()
        .filter_map(|(node, placed)| Some((dead_node(node.as_str())?, *placed)))
        .collect();
    // A dead node short of its replicas comes first; failing that, an app
    // placed only on dead nodes, which may still answer for them.
    let node = on_dead
        .iter()
        .find(|(node, placed)| app.running.get(*node).copied().unwrap_or(0) < *placed)
        .or_else(|| {
            if on_dead.len() == app.placed.len() {
                on_dead.first()
            } else {
                None
            }
        })
        .map(|(node, _)| *node)?;
    let relation = match &app.unschedulable {
        Some(short) if short.reason == crate::meat::types::UnplacedReason::NoLabelMatch => {
            CauseRelation::Pinned
        }
        Some(_) => CauseRelation::NoOtherPlacement,
        None => CauseRelation::AwaitingReplacement,
    };
    Some((node, relation))
}

/// Why a dead node causes an app's finding, for the finding's details.
fn cause_explanation(relation: CauseRelation) -> &'static str {
    match relation {
        CauseRelation::Pinned => {
            "no live node has the app's required labels, so it's pinned there and has \
             nowhere else to go"
        }
        CauseRelation::NoOtherPlacement => {
            "the app's replicas were there, and no other node can take them"
        }
        CauseRelation::VolumeHome => "it holds the app's managed volume, so the app waits for it",
        CauseRelation::AwaitingReplacement => {
            "the app's replicas there are lost until the scheduler places them on another node"
        }
        CauseRelation::Fault => "a fault acts on the app",
        CauseRelation::ForcedDrain => "a forced drain stopped the app's replicas there",
    }
}

/// What fixes an app a dead node strands, or `None` when the finding's own
/// suggestion already says.
fn cause_remedy(relation: CauseRelation, node: &str) -> Option<String> {
    match relation {
        CauseRelation::Pinned => Some(format!(
            "the app runs again once {node} is back; to run it elsewhere meanwhile, relax its \
             required labels"
        )),
        CauseRelation::NoOtherPlacement => Some(format!(
            "the app runs again once {node} is back, or once another node has room for it"
        )),
        CauseRelation::AwaitingReplacement => Some(
            "the scheduler places the lost replicas on another node within a minute or two"
                .to_string(),
        ),
        // `volume-home-away` already says to bring the node back or write
        // its volume off; a fault's finding says how to end it, and a
        // forced drain's says to uncordon.
        CauseRelation::VolumeHome | CauseRelation::Fault | CauseRelation::ForcedDrain => None,
    }
}

/// How a dead node strands an app, in a few words, for the node's finding.
fn strand_word(relation: CauseRelation) -> &'static str {
    match relation {
        CauseRelation::Pinned => "pinned to it",
        CauseRelation::NoOtherPlacement => "no other node can take it",
        CauseRelation::VolumeHome => "its volume lives there",
        CauseRelation::AwaitingReplacement => "replicas there not yet replaced",
        CauseRelation::Fault => "a fault acts on it",
        CauseRelation::ForcedDrain => "a forced drain stopped it",
    }
}

/// The app findings each kind of fault can explain (#2842), read from the
/// fault's type as data, not its display text (#2353). A fault doesn't explain an app
/// that can't be placed or launched, so those never gain it as a cause.
fn caused_by_a_fault(kind: &FaultType) -> &'static [&'static str] {
    match kind {
        FaultType::Kill { .. } | FaultType::Pause => &[
            "crashloop",
            "under-replicated",
            "no-backends",
            "alerts-firing",
        ],
        FaultType::MemoryPressure { .. } => &["crashloop", "under-replicated", "alerts-firing"],
        FaultType::CpuStress { .. } => &["cpu-throttling", "alerts-firing"],
        FaultType::Delay { .. }
        | FaultType::Drop { .. }
        | FaultType::Partition { .. }
        | FaultType::DnsNxdomain
        | FaultType::Bandwidth { .. } => &["crashloop", "alerts-firing"],
        FaultType::CouncilPartition { .. }
        | FaultType::DiskIoThrottle { .. }
        | FaultType::Resume
        | FaultType::NodeDrain
        | FaultType::NodeKill { .. }
        | FaultType::NodePressure { .. } => &["alerts-firing"],
    }
}

/// #2842: an app's finding that an active fault on the app explains names
/// the app's `fault-on-app` finding as its `cause` and says which fault,
/// so an agent reading a crash loop sees the drill behind it. A finding
/// that a dead node already causes keeps the node.
pub(super) fn relate_to_faults(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(faults) = inputs.cluster.faults.value() else {
        return;
    };
    let mut on_app: BTreeMap<String, Vec<&FaultObservation>> = BTreeMap::new();
    for fault in faults {
        for resource in fault_apps(fault) {
            on_app.entry(resource).or_default().push(fault);
        }
    }
    // Only an app with a `fault-on-app` finding, which the scope kept, has
    // a cause to name.
    on_app.retain(|resource, _| {
        report
            .warnings
            .iter()
            .any(|finding| finding.id == "fault-on-app" && &finding.affected_resource == resource)
    });
    for finding in report.critical.iter_mut().chain(report.warnings.iter_mut()) {
        if finding.cause.is_some() || finding.id == "fault-on-app" {
            continue;
        }
        let Some(faults) = on_app.get(&finding.affected_resource) else {
            continue;
        };
        let explaining = faults
            .iter()
            .find(|fault| caused_by_a_fault(&fault.kind).contains(&finding.id.as_str()));
        let Some(fault) = explaining else {
            continue;
        };
        finding.details.push(format!(
            "caused by a fault: {}{}",
            fault_effect(fault),
            fault_provenance(fault)
        ));
        finding.cause = Some(WtfCause {
            id: "fault-on-app".to_string(),
            affected_resource: finding.affected_resource.clone(),
            relation: CauseRelation::Fault,
        });
    }
}

/// The app findings a forced drain explains (#656): the replicas it
/// stopped are missing, and a service whose every replica it stopped has
/// no backend.
const CAUSED_BY_A_FORCED_DRAIN: &[&str] = &["no-backends", "under-replicated"];

/// #656: a forced drain stops the replicas that can't move and holds them
/// stopped until the node is uncordoned, so their app reports
/// `under-replicated`, and `no-backends` when it has no other replica. Both
/// are true, and neither is the app's fault. So each names the node's
/// `drain-forced-stops` finding as its `cause`, says which replica the
/// drain stopped and who started it, and its suggestion becomes the one
/// thing that brings the replica back: `relish uncordon`.
///
/// The severity doesn't change. A service with no backend is down for its
/// callers whoever stopped it, as it is under a kill fault (#2842). A
/// finding a dead node or a fault already causes keeps that cause. With
/// `wtf --app` the node's own finding is out of scope, and the app's
/// findings still name it, as they name a dead node.
pub(super) fn relate_to_forced_drains(inputs: &WtfInputs, report: &mut WtfReport) {
    let Some(cordons) = inputs.cluster.cordons.value() else {
        return;
    };
    for finding in report.critical.iter_mut().chain(report.warnings.iter_mut()) {
        if finding.cause.is_some() || !CAUSED_BY_A_FORCED_DRAIN.contains(&finding.id.as_str()) {
            continue;
        }
        let stopped_here = cordons.iter().find_map(|cordon| {
            let drain = cordon.drain.as_ref()?;
            let stops: Vec<_> = drain
                .stopped
                .iter()
                .filter(|stop| {
                    app_resource(&stop.app.name, &stop.app.namespace) == finding.affected_resource
                })
                .collect();
            (!stops.is_empty()).then_some((cordon, drain, stops))
        });
        let Some((cordon, drain, stops)) = stopped_here else {
            continue;
        };
        let node = &cordon.node_id;
        finding.details.push(format!(
            "caused by a forced drain of node {node} ({})",
            drain_started(drain)
        ));
        finding
            .details
            .extend(stops.into_iter().map(forced_stop_line));
        finding.suggestion = format!(
            "the app isn't broken, a forced drain stopped it: its data is still on {node}, and \
             `relish uncordon {node}` starts it there again once the maintenance is done \
             (`relish drain status {node}` shows the drain)"
        );
        finding.cause = Some(WtfCause {
            id: "drain-forced-stops".to_string(),
            affected_resource: format!("node.{node}"),
            relation: CauseRelation::ForcedDrain,
        });
    }
}
