//! Which architectures a build targets when its config doesn't say (#3376).
//!
//! The answer is decided here, on the node that takes the build, so the API
//! and `relish build` agree on it. Every node says what it is through
//! `/v1/capabilities`; a node that doesn't answer, or that gossip has
//! declared dead, could be either architecture. The build then covers both,
//! because an image no current node was asked about is one it might not run.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::{ApiState, KnownMembers};
use crate::bun::capabilities::CollectedNodeCapability;
use crate::config::build::BuildSpec;
use crate::council::CouncilNode;

/// How many node names a reason lists before it counts the rest.
const MAX_NAMED_NODES: usize = 3;

/// What decided the platforms a build targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlatformSource {
    /// The `[build.*]` section names them.
    Config,
    /// The architectures of the cluster's nodes.
    Cluster,
    /// Every architecture Reliaburger runs on, because some node's isn't
    /// known.
    Fallback,
}

/// The platforms a build targets, and why. Part of `POST /v1/build`'s
/// answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PlatformChoice {
    /// The platforms, such as `linux/arm64`.
    pub platforms: Vec<String>,
    /// What decided them.
    #[serde(rename = "platforms_from")]
    pub source: PlatformSource,
    /// The reason, for a person: `all 3 nodes`.
    #[serde(rename = "platforms_reason")]
    pub reason: String,
}

impl std::fmt::Display for PlatformChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.platforms.join(", "), self.reason)
    }
}

/// What the cluster knows of one node's architecture.
#[derive(Debug, Clone, PartialEq, Eq)]
enum NodeArchitecture {
    /// What the node says it is, as `std::env::consts::ARCH` spells it.
    Reported(String),
    /// It is a member, and didn't say.
    Silent,
    /// Gossip has declared it dead, or it left.
    Down,
}

/// The platforms for `spec`: the ones it names, or the cluster's own.
pub(crate) async fn platforms_for(
    state: &ApiState,
    known: Option<&KnownMembers>,
    spec: &BuildSpec,
) -> PlatformChoice {
    if let Some(choice) = named_in(spec) {
        return choice;
    }
    choose(&ask_nodes(state, known).await.architectures)
}

/// The platforms `spec` names, if it names any.
fn named_in(spec: &BuildSpec) -> Option<PlatformChoice> {
    (!spec.platform.is_empty()).then(|| PlatformChoice {
        platforms: spec.platform.clone(),
        source: PlatformSource::Config,
        reason: "named in the config".to_string(),
    })
}

/// What the cluster's nodes said when a build asked them.
pub(crate) struct NodeAnswers {
    architectures: BTreeMap<String, NodeArchitecture>,
    /// Whether each node that said so has Buildah.
    buildah: HashMap<String, bool>,
}

impl NodeAnswers {
    /// Whether `node` said it has Buildah.
    pub(crate) fn can_build(&self, node: &str) -> bool {
        self.buildah.get(node) == Some(&true)
    }

    /// The nodes that didn't say whether they have Buildah.
    pub(crate) fn unheard(&self) -> Vec<&str> {
        self.architectures
            .keys()
            .filter(|name| !self.buildah.contains_key(*name))
            .map(String::as_str)
            .collect()
    }

    /// The platforms for `spec`: the ones it names, or the cluster's own.
    pub(crate) fn platforms_for(&self, spec: &BuildSpec) -> PlatformChoice {
        named_in(spec).unwrap_or_else(|| choose(&self.architectures))
    }
}

/// Ask every node an image built now could be placed on, cordoned ones
/// included. A node missing from the live members still counts while the
/// roster remembers it or it holds a council seat, unless it was retired.
pub(crate) async fn ask_nodes(state: &ApiState, known: Option<&KnownMembers>) -> NodeAnswers {
    let mut nodes = BTreeMap::new();
    let mut buildah = HashMap::new();
    let mut retired = HashSet::new();
    if let Some(council) = &state.council {
        // Copied out in one statement: never hold a watch borrow.
        let seats: Vec<String> = council
            .metrics()
            .borrow()
            .membership_config
            .membership()
            .nodes()
            .map(|(_, node)| node.name.clone())
            .collect();
        nodes.extend(
            seats
                .into_iter()
                .map(|name| (name, NodeArchitecture::Silent)),
        );
        retired = retired_nodes(council).await;
    }
    if let Some(known) = known {
        for (member, gossip) in known.members().await {
            let architecture = if gossip.is_down() {
                NodeArchitecture::Down
            } else {
                NodeArchitecture::Silent
            };
            nodes.insert(member.node_id.0, architecture);
        }
    }
    for node in super::node_info::collect_cluster_capabilities(state)
        .await
        .nodes
    {
        match node {
            CollectedNodeCapability::Evidence {
                node_id, report, ..
            } => {
                if let Some(has_buildah) = report.buildah {
                    buildah.insert(node_id.clone(), has_buildah);
                }
                let architecture = report.runtime.architecture;
                nodes.insert(node_id, NodeArchitecture::Reported(architecture));
            }
            CollectedNodeCapability::Unknown { node_id, .. } => {
                nodes.entry(node_id).or_insert(NodeArchitecture::Silent);
            }
        }
    }
    nodes.retain(|name, _| !retired.contains(name));
    buildah.retain(|name, _| !retired.contains(name));
    NodeAnswers {
        architectures: nodes,
        buildah,
    }
}

/// The nodes the operator has retired. A node with no council seat knows
/// them from the leader's view of the security state.
async fn retired_nodes(council: &CouncilNode) -> HashSet<String> {
    let security = council.security_state().await;
    security.crl.retired_nodes.keys().cloned().collect()
}

/// The platforms that cover `nodes`. When some node's architecture isn't
/// known and the others are all alike, that is every platform there is.
fn choose(nodes: &BTreeMap<String, NodeArchitecture>) -> PlatformChoice {
    let (mut amd64, mut arm64) = (0, 0);
    let (mut silent, mut down, mut other) = (Vec::new(), Vec::new(), Vec::new());
    for (name, architecture) in nodes {
        match architecture {
            NodeArchitecture::Down => down.push(name.as_str()),
            NodeArchitecture::Silent => silent.push(name.as_str()),
            NodeArchitecture::Reported(architecture) => {
                match crate::grill::oci_pull::linux_architecture(architecture) {
                    Ok("amd64") => amd64 += 1,
                    Ok(_) => arm64 += 1,
                    Err(_) if architecture.is_empty() => silent.push(name.as_str()),
                    Err(_) => other.push(name.as_str()),
                }
            }
        }
    }
    let all_known = silent.is_empty() && down.is_empty() && other.is_empty();
    let from_cluster = |platforms: &[&str], reason: String| PlatformChoice {
        platforms: platforms.iter().map(|p| p.to_string()).collect(),
        source: PlatformSource::Cluster,
        reason,
    };
    match (amd64, arm64) {
        (1.., 1..) => from_cluster(
            &["linux/amd64", "linux/arm64"],
            format!(
                "{} and {}",
                counted(amd64, "amd64"),
                counted(arm64, "arm64")
            ),
        ),
        (1.., 0) if all_known => from_cluster(&["linux/amd64"], every_node(amd64)),
        (0, 1..) if all_known => from_cluster(&["linux/arm64"], every_node(arm64)),
        _ => {
            let mut doubts = Vec::new();
            for (names, one, many) in [
                (
                    silent,
                    "didn't say its architecture",
                    "didn't say their architecture",
                ),
                (
                    down,
                    "is down, and could be either architecture",
                    "are down, and could be either architecture",
                ),
                (
                    other,
                    "has an architecture no build targets",
                    "have an architecture no build targets",
                ),
            ] {
                if !names.is_empty() {
                    let verb = if names.len() == 1 { one } else { many };
                    doubts.push(format!("{} {verb}", listed(&names)));
                }
            }
            PlatformChoice {
                platforms: vec!["linux/amd64".to_string(), "linux/arm64".to_string()],
                source: PlatformSource::Fallback,
                reason: format!("both, to be safe: {}", doubts.join("; ")),
            }
        }
    }
}

/// `the only node`, or `all 3 nodes`.
fn every_node(count: usize) -> String {
    match count {
        1 => "the only node".to_string(),
        count => format!("all {count} nodes"),
    }
}

/// `1 amd64 node`, or `2 amd64 nodes`.
fn counted(count: usize, architecture: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {architecture} node{plural}")
}

/// Names for a sentence: `a`, `a and b`, `a, b, c and 4 more`.
pub(crate) fn listed(names: &[&str]) -> String {
    let shown = names.len().min(MAX_NAMED_NODES);
    let rest = names.len() - shown;
    if rest > 0 {
        return format!("{} and {rest} more", names[..shown].join(", "));
    }
    match names {
        [] => String::new(),
        [name] => name.to_string(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reported(architecture: &str) -> NodeArchitecture {
        NodeArchitecture::Reported(architecture.to_string())
    }

    /// The choice for nodes `n1`, `n2`, … with these architectures.
    fn chosen(architectures: &[NodeArchitecture]) -> PlatformChoice {
        choose(
            &architectures
                .iter()
                .enumerate()
                .map(|(index, node)| (format!("n{}", index + 1), node.clone()))
                .collect(),
        )
    }

    #[test]
    fn a_standalone_node_builds_for_itself() {
        let choice = chosen(&[reported("aarch64")]);
        assert_eq!(choice.to_string(), "linux/arm64 (the only node)");
        assert_eq!(choice.source, PlatformSource::Cluster);
    }

    #[test]
    fn both_spellings_of_an_architecture_are_one() {
        let choice = chosen(&[reported("amd64"), reported("x86_64")]);
        assert_eq!(choice.to_string(), "linux/amd64 (all 2 nodes)");
    }

    #[test]
    fn an_unknown_node_adds_nothing_to_a_mixed_cluster() {
        let choice = chosen(&[
            reported("aarch64"),
            reported("x86_64"),
            NodeArchitecture::Down,
        ]);
        assert_eq!(choice.source, PlatformSource::Cluster);
        assert_eq!(
            choice.to_string(),
            "linux/amd64, linux/arm64 (1 amd64 node and 1 arm64 node)"
        );
    }

    /// A node with no council seat has no replica of its own to read, only
    /// the leader's view of the security state. A node retired there must
    /// not count as one that is down.
    #[tokio::test]
    async fn a_node_outside_the_council_knows_which_nodes_are_retired() {
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
        use crate::council::{log_store::MemLogStore, state_machine::CouncilStateMachine};
        let worker = CouncilNode::new(
            9,
            crate::council::types::CouncilConfig::default(),
            InMemoryRaftNetworkFactory::new(9, InMemoryRaftRouter::new()),
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap();
        let mut security = crate::sesame::types::SecurityState::default();
        security.crl.retired_nodes.insert(
            "node-3".to_string(),
            crate::cluster::retirement::NodeRetirement {
                node_id: "node-3".to_string(),
                retired_by: "ops".to_string(),
                reason: "gone".to_string(),
                retired_at_unix_ms: 1,
                released_placements: Default::default(),
                released_registry_writers: Default::default(),
                released_node_fault: None,
                released_endpoint_consumer: false,
                held_copies_lost: Vec::new(),
            },
        );
        worker
            .adopt_leader_security_view(crate::sesame::security_view::SecurityView {
                compatibility: crate::compatibility::CURRENT,
                security,
                permissions: Default::default(),
                acme: None,
            })
            .await;
        assert_eq!(
            retired_nodes(&worker).await,
            HashSet::from(["node-3".to_string()])
        );
    }

    #[test]
    fn any_doubt_covers_both_and_names_the_nodes() {
        for (doubtful, reason) in [
            (
                vec![NodeArchitecture::Silent],
                "n2 didn't say its architecture",
            ),
            (vec![reported("")], "n2 didn't say its architecture"),
            (
                vec![NodeArchitecture::Down, NodeArchitecture::Down],
                "n2 and n3 are down, and could be either architecture",
            ),
            (
                vec![reported("riscv64")],
                "n2 has an architecture no build targets",
            ),
            (
                vec![NodeArchitecture::Silent; 5],
                "n2, n3, n4 and 2 more didn't say their architecture",
            ),
        ] {
            let mut nodes = vec![reported("aarch64")];
            nodes.extend(doubtful);
            let choice = chosen(&nodes);
            assert_eq!(choice.source, PlatformSource::Fallback);
            assert_eq!(choice.platforms, ["linux/amd64", "linux/arm64"]);
            assert_eq!(choice.reason, format!("both, to be safe: {reason}"));
        }
    }
}
