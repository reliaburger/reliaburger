//! How `wtf`'s findings relate: the dead node under an app is the cause of
//! the app's own findings (#2809).
//!
//! The checks in [`super::diagnose`] each report what they see. This pass
//! runs after them and ties together the findings that share a cause. It
//! lives in its own file because it names other checks' finding ids, and
//! `relish agent explain` finds where an id is decided by searching
//! `diagnose.rs` for it, which needs each id in exactly one function there.

use std::collections::BTreeMap;

use super::diagnose::{app_matches, app_resource};
use super::model::{CauseRelation, ReplicaObservation, WtfCause, WtfInputs, WtfReport};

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
        // its volume off.
        CauseRelation::VolumeHome => None,
    }
}

/// How a dead node strands an app, in a few words, for the node's finding.
fn strand_word(relation: CauseRelation) -> &'static str {
    match relation {
        CauseRelation::Pinned => "pinned to it",
        CauseRelation::NoOtherPlacement => "no other node can take it",
        CauseRelation::VolumeHome => "its volume lives there",
        CauseRelation::AwaitingReplacement => "replicas there not yet replaced",
    }
}
