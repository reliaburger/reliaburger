/// Phase 2: Score.
///
/// Ranks candidate nodes. Spread comes first: a node running fewer replicas
/// of the app always outranks one running more. Among nodes that run the
/// same number, a weighted score on a 0–100 scale decides (higher is better):
/// - Fit (50): by default prefer the node emptiest in CPU and memory after
///   placement (spread); an app with `strategy = "pack"` prefers the fullest
///   (#2859). Both prefer an even node over a lopsided one.
/// - Preferred labels (20): prefer nodes matching soft constraints
/// - Image locality (15): prefer nodes with cached images
/// - Stability (5): prefer longer-running nodes
/// - Updated (10): during an OS rollout, prefer nodes already on its target
///   (#661), so most workloads it moves move once. Every node scores 0
///   outside a rollout, so it changes nothing then.
use std::collections::BTreeMap;

use super::cluster_state::{ClusterStateCache, scoring_request};
use super::types::{AppId, NodeId, PlacementStrategy, Resources};

/// Score weights.
///
/// Spread isn't a weight. It used to be one: first 10 against bin-pack's
/// 50, which put every replica of an app on the same node (H8), then 60,
/// scored 0 or 100 on whether the node ran the app at all. That still let
/// bin-packing choose between two nodes that both ran it, so losing a node
/// could stack its replicas on the busier survivor (#346). Replicas exist to
/// survive a node failure, so the replica count is the first sort key and no
/// weighting can outvote it.
const WEIGHT_FIT: u32 = 50;
const WEIGHT_PREFERRED: u32 = 20;
const WEIGHT_IMAGE: u32 = 15;
const WEIGHT_STABILITY: u32 = 5;
const WEIGHT_UPDATED: u32 = 10;

/// Score all candidate nodes and return them best first: fewest replicas of
/// `app_id`, then highest score, then lowest `NodeId` for a deterministic
/// tiebreak. Each comes with its 0-100 total; the order compares the score
/// at full resolution ([`ScoreParts::rank`]), so a difference smaller than
/// one whole point still counts.
pub fn score_nodes(
    candidates: &[NodeId],
    app_id: &AppId,
    resources: &Resources,
    preferred_labels: &BTreeMap<String, String>,
    cluster: &ClusterStateCache,
    image: Option<&str>,
    strategy: PlacementStrategy,
) -> Vec<(NodeId, u32)> {
    let mut scored: Vec<(NodeId, u32, ScoreParts)> = candidates
        .iter()
        .filter_map(|node_id| {
            let replicas = cluster.get_node(node_id)?.replicas_of(app_id);
            let parts = score_parts(
                node_id,
                resources,
                preferred_labels,
                cluster,
                image,
                strategy,
            );
            Some((node_id.clone(), replicas, parts))
        })
        .collect();

    scored.sort_by(|a, b| {
        a.1.cmp(&b.1)
            .then(b.2.rank().cmp(&a.2.rank()))
            .then(a.0.cmp(&b.0))
    });
    scored
        .into_iter()
        .map(|(node_id, _, parts)| (node_id, parts.total()))
        .collect()
}

/// A node's score and the four parts it's made of, each 0-100 before its
/// weight. `relish agent explain --placement` shows them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScoreParts {
    /// The strategy `fit` was scored for.
    pub strategy: PlacementStrategy,
    /// How well the node suits the strategy after placement: emptier
    /// scores higher under spread, fuller under pack (weight 50). In basis
    /// points, hundredths of a percent, 0-10,000; [`ScoreParts::fit`] gives
    /// it as 0-100.
    pub fit_basis_points: u32,
    /// The share of preferred labels it carries; 100 with none asked for
    /// (weight 20).
    pub preferred: u32,
    /// 100 when it has the image cached (weight 15).
    pub image: u32,
    /// Its uptime, 100 at 24 hours or more (weight 5).
    pub stability: u32,
    /// 100 when a running OS rollout has already put it on its target
    /// (weight 10, #661).
    pub updated: u32,
}

impl ScoreParts {
    /// The fit as a whole number, 0-100, for display.
    pub fn fit(&self) -> u32 {
        self.fit_basis_points / 100
    }

    /// The weighted sum `score_nodes` sorts by, 0-1,000,000: every part at
    /// its weight, with the fit in basis points and the rest scaled to
    /// match. Nothing is divided away, so on a 64-core node one request-less
    /// app (0.16% of its CPU) still makes it rank lower (#2859).
    pub fn rank(&self) -> u32 {
        self.fit_basis_points * WEIGHT_FIT
            + (self.preferred * WEIGHT_PREFERRED
                + self.image * WEIGHT_IMAGE
                + self.stability * WEIGHT_STABILITY
                + self.updated * WEIGHT_UPDATED)
                * 100
    }

    /// The weighted total, 0-100, as `relish agent explain --placement`
    /// shows it: [`ScoreParts::rank`] in whole points.
    pub fn total(&self) -> u32 {
        self.rank() / 10_000
    }
}

/// The parts of a node's score; all zero for a node the cache doesn't have.
pub fn score_parts(
    node_id: &NodeId,
    resources: &Resources,
    preferred_labels: &BTreeMap<String, String>,
    cluster: &ClusterStateCache,
    image: Option<&str>,
    strategy: PlacementStrategy,
) -> ScoreParts {
    let node = match cluster.get_node(node_id) {
        Some(n) => n,
        None => return ScoreParts::default(),
    };

    let fit = fit_score(node, cluster.nominal_topup(node_id), resources, strategy);

    // Preferred labels: proportion of preferred labels that match.
    let preferred = if preferred_labels.is_empty() {
        100
    } else {
        let matches = node.preferred_label_matches(preferred_labels);
        (matches * 100 / preferred_labels.len()) as u32
    };

    // Stability: prefer nodes with longer uptime. Linear ramp from
    // 0 (just joined) to 100 (24+ hours). Freshly joined nodes may
    // still be catching up on state reconstruction or image pulls.
    let stability = ((node.uptime_secs.min(86400) * 100) / 86400) as u32;

    // Image locality: 100 if the node already has the image cached,
    // 0 otherwise. Avoids pulling layers over the network.
    let image_locality = if let Some(image) = image {
        if node.cached_images.contains(image) {
            100
        } else {
            0
        }
    } else {
        0
    };

    ScoreParts {
        strategy,
        fit_basis_points: fit,
        preferred,
        image: image_locality,
        stability,
        updated: if cluster.is_preferred_target(node_id) {
            100
        } else {
            0
        },
    }
}

/// How well a node suits `strategy` once the app lands there, in basis
/// points (0-10,000).
///
/// It starts from how full the node is in both CPU and memory after
/// placement (D30): the average of the two utilisations, which spread
/// subtracts from 10,000 (Kubernetes' `LeastAllocated`) and pack keeps (its
/// `MostAllocated`). Either way it then loses a tenth of the gap between
/// the two. Filling one dimension and leaving the other empty strands the
/// empty one, since nothing can use memory without CPU to run on, so a
/// lopsided node scores lower than a balanced one. A node that reports none
/// of a resource is scored on the other alone, and one that reports neither
/// gets a neutral 5,000.
///
/// Requests are counted as [`scoring_request`] counts them, on the node
/// (`topup` is what its own request-less instances add) and for the app, so
/// apps that state no requests still spread (#2859).
///
/// Integer basis points keep the score deterministic on every platform: a
/// float could round differently and break ties another way. Whole
/// percentages, as the score used until the #2859 review, were too coarse:
/// a request-less app is 0.16% of a 64-core node, so twelve of them didn't
/// move its score and all went to the lowest node id.
fn fit_score(
    node: &super::cluster_state::SchedulerNodeState,
    topup: Resources,
    resources: &Resources,
    strategy: PlacementStrategy,
) -> u32 {
    let allocated = node.allocated.saturating_add(&topup);
    let request = scoring_request(resources);
    let cpu = utilisation_after(
        allocated.cpu_millicores,
        request.cpu_millicores,
        node.allocatable.cpu_millicores,
    );
    let memory = utilisation_after(
        allocated.memory_bytes,
        request.memory_bytes,
        node.allocatable.memory_bytes,
    );
    let fullness = |used: u64| match strategy {
        PlacementStrategy::Spread => BASIS_POINTS - used,
        PlacementStrategy::Pack => used,
    };
    let score = match (cpu, memory) {
        (Some(cpu), Some(memory)) => {
            fullness((cpu + memory) / 2).saturating_sub(cpu.abs_diff(memory) / 10)
        }
        (Some(only), None) | (None, Some(only)) => fullness(only),
        (None, None) => BASIS_POINTS / 2,
    };
    // At most 10,000, so the conversion can't fail.
    u32::try_from(score).unwrap_or(10_000)
}

/// A whole resource, in basis points.
const BASIS_POINTS: u64 = 10_000;

/// How full a resource is once `request` joins `allocated`, in basis points
/// of `allocatable` capped at 10,000. `None` when the node has none of it.
fn utilisation_after(allocated: u64, request: u64, allocatable: u64) -> Option<u64> {
    allocated
        .saturating_add(request)
        .saturating_mul(BASIS_POINTS)
        .checked_div(allocatable)
        .map(|used| used.min(BASIS_POINTS))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::meat::cluster_state::{ClusterStateCache, SchedulerNodeState};

    fn node_state(
        name: &str,
        cpu_alloc: u64,
        cpu_used: u64,
        labels: BTreeMap<String, String>,
    ) -> SchedulerNodeState {
        SchedulerNodeState {
            node_id: NodeId::new(name),
            allocatable: Resources::new(cpu_alloc, 4096, 0),
            allocated: Resources::new(cpu_used, 0, 0),
            labels: labels.into(),
            ready: true,
            cordoned: false,
            capabilities: crate::meat::cluster_state::NodeCapabilities::container_runtime(),
            app_replicas: Default::default(),
            uptime_secs: 86400, // 24h — full stability score
            cached_images: HashSet::new(),
        }
    }

    fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// With the pack opt-in, the fuller node wins.
    /// #661: during an OS rollout the scheduler leans towards nodes already
    /// on the new image, so a drained node's workloads mostly move once,
    /// old to new. It's a weight (10), not an override (the review of
    /// #3106): it wins between nodes of about the same fit, and a much
    /// emptier node still wins over it. Spread comes first either way.
    #[test]
    fn nodes_already_updated_win_a_close_fit_but_not_a_wide_one() {
        let app = AppId::new("web", "prod");
        let res = Resources::new(100, 100, 0);
        let order = |updated_used: u64, preferred: bool| -> Vec<NodeId> {
            let mut cluster = ClusterStateCache::new();
            cluster.set_node(node_state("updated", 1000, updated_used, BTreeMap::new()));
            cluster.set_node(node_state("old", 1000, 0, BTreeMap::new()));
            if preferred {
                cluster.set_preferred_targets([NodeId::new("updated")].into_iter().collect());
            }
            score_nodes(
                &[NodeId::new("old"), NodeId::new("updated")],
                &app,
                &res,
                &BTreeMap::new(),
                &cluster,
                None,
                PlacementStrategy::Spread,
            )
            .into_iter()
            .map(|(node, _)| node)
            .collect()
        };
        let updated_first = [NodeId::new("updated"), NodeId::new("old")];
        let old_first = [NodeId::new("old"), NodeId::new("updated")];
        // 10% fuller: the preference decides.
        assert_eq!(order(100, false), old_first);
        assert_eq!(order(100, true), updated_first);
        // 70% fuller: fit still decides.
        assert_eq!(order(700, true), old_first);
    }

    #[test]
    fn pack_prefers_fuller_nodes() {
        let mut cluster = ClusterStateCache::new();
        // "full" has 800/1000 CPU used — will be 90% after placing 100m
        cluster.set_node(node_state("full", 1000, 800, BTreeMap::new()));
        // "empty" has 0/1000 CPU used — will be 10% after placing 100m
        cluster.set_node(node_state("empty", 1000, 0, BTreeMap::new()));

        let candidates = vec![NodeId::new("full"), NodeId::new("empty")];
        let app = AppId::new("web", "prod");
        let res = Resources::new(100, 100, 0);

        let scored = score_nodes(
            &candidates,
            &app,
            &res,
            &BTreeMap::new(),
            &cluster,
            None,
            PlacementStrategy::Pack,
        );

        // "full" scores higher: pack prefers the fuller node
        assert_eq!(scored[0].0, NodeId::new("full"));
        assert!(scored[0].1 > scored[1].1);
    }

    proptest::proptest! {
        /// The parts `explain --placement` shows add up to the score the
        /// scheduler sorted by, on any node.
        #[test]
        fn score_parts_add_up_to_the_score_nodes_sort_by(
            cpu_alloc in 1u64..10_000,
            cpu_used in 0u64..10_000,
            uptime in 0u64..200_000,
            cached in proptest::bool::ANY,
            labelled in proptest::bool::ANY,
            request in 0u64..2_000,
            pack in proptest::bool::ANY,
        ) {
            let strategy = if pack { PlacementStrategy::Pack } else { PlacementStrategy::Spread };
            let node_labels = if labelled { labels(&[("zone", "a")]) } else { BTreeMap::new() };
            let mut node = node_state("n", cpu_alloc, cpu_used, node_labels);
            node.uptime_secs = uptime;
            if cached {
                node.cached_images.insert("web:v1".to_string());
            }
            let mut cluster = ClusterStateCache::new();
            cluster.set_node(node);
            let id = NodeId::new("n");
            let resources = Resources::new(request, 64, 0);
            let preferred = labels(&[("zone", "a"), ("disk", "ssd")]);
            let scored = score_nodes(
                std::slice::from_ref(&id),
                &AppId::new("web", "default"),
                &resources,
                &preferred,
                &cluster,
                Some("web:v1"),
                strategy,
            );
            let parts = score_parts(
                &id,
                &resources,
                &preferred,
                &cluster,
                Some("web:v1"),
                strategy,
            );
            proptest::prop_assert_eq!(scored[0].1, parts.total());
            proptest::prop_assert!(parts.total() <= 100);
        }
    }

    const GIB: u64 = 1024 * 1024 * 1024;

    /// A node with `cpu_used` of 1000m and `memory_used` of 8 GiB taken.
    fn loaded(name: &str, cpu_used: u64, memory_used: u64) -> SchedulerNodeState {
        let mut node = node_state(name, 1000, cpu_used, BTreeMap::new());
        node.allocatable.memory_bytes = 8 * GIB;
        node.allocated.memory_bytes = memory_used;
        node
    }

    /// D30: a cache asks for little CPU and a lot of memory. CPU alone
    /// can't tell the two nodes apart, so with the pack opt-in the
    /// memory-full one must win on memory, not lose the tiebreak to the
    /// emptier one.
    #[test]
    fn memory_heavy_app_packs_onto_the_memory_full_node() {
        let mut cluster = ClusterStateCache::new();
        cluster.set_node(loaded("a-empty", 300, GIB));
        cluster.set_node(loaded("b-full", 300, 6 * GIB));

        let candidates = vec![NodeId::new("a-empty"), NodeId::new("b-full")];
        let app = AppId::new("cache", "prod");
        let res = Resources::new(100, GIB, 0);

        let scored = score_nodes(
            &candidates,
            &app,
            &res,
            &BTreeMap::new(),
            &cluster,
            None,
            PlacementStrategy::Pack,
        );

        assert_eq!(scored[0].0, NodeId::new("b-full"), "{scored:?}");
    }

    /// D30: both nodes end up 60% used on average, but one would be 90% CPU
    /// and 30% memory, stranding memory nobody can use without CPU. The
    /// imbalance penalty prefers the balanced node.
    #[test]
    fn imbalance_penalty_prefers_balanced_nodes() {
        let mut cluster = ClusterStateCache::new();
        cluster.set_node(loaded("a-skewed", 800, GIB * 16 / 10));
        cluster.set_node(loaded("b-balanced", 500, 4 * GIB));

        let candidates = vec![NodeId::new("a-skewed"), NodeId::new("b-balanced")];
        let app = AppId::new("api", "prod");
        let res = Resources::new(100, GIB * 8 / 10, 0);

        let scored = score_nodes(
            &candidates,
            &app,
            &res,
            &BTreeMap::new(),
            &cluster,
            None,
            PlacementStrategy::Spread,
        );

        assert_eq!(scored[0].0, NodeId::new("b-balanced"), "{scored:?}");
    }

    #[test]
    fn preferred_labels_boost_score() {
        let mut cluster = ClusterStateCache::new();
        cluster.set_node(node_state(
            "match",
            1000,
            500,
            labels(&[("zone", "us-east")]),
        ));
        cluster.set_node(node_state("no-match", 1000, 500, BTreeMap::new()));

        let candidates = vec![NodeId::new("match"), NodeId::new("no-match")];
        let app = AppId::new("web", "prod");
        let res = Resources::new(100, 100, 0);
        let preferred = labels(&[("zone", "us-east")]);

        let scored = score_nodes(
            &candidates,
            &app,
            &res,
            &preferred,
            &cluster,
            None,
            PlacementStrategy::Spread,
        );

        // "match" should score higher
        assert_eq!(scored[0].0, NodeId::new("match"));
        assert!(scored[0].1 > scored[1].1);
    }

    #[test]
    fn spread_penalises_same_app_on_node() {
        let mut cluster = ClusterStateCache::new();
        let app = AppId::new("web", "prod");

        let mut has_app = node_state("has-app", 1000, 500, BTreeMap::new());
        has_app.app_replicas.insert(app.clone(), 1);
        cluster.set_node(has_app);

        cluster.set_node(node_state("no-app", 1000, 500, BTreeMap::new()));

        let candidates = vec![NodeId::new("has-app"), NodeId::new("no-app")];
        let res = Resources::new(100, 100, 0);

        let scored = score_nodes(
            &candidates,
            &app,
            &res,
            &BTreeMap::new(),
            &cluster,
            None,
            PlacementStrategy::Spread,
        );

        assert_eq!(scored[0].0, NodeId::new("no-app"));
    }

    /// #346: two survivors both run the app. The one with fewer replicas
    /// wins, however much fuller the other is.
    #[test]
    fn fewer_replicas_outrank_a_fuller_node() {
        let mut cluster = ClusterStateCache::new();
        let app = AppId::new("web", "prod");

        let mut busy = node_state("busy", 1000, 890, labels(&[("zone", "a")]));
        busy.app_replicas.insert(app.clone(), 2);
        busy.cached_images.insert("web:v1".to_string());
        cluster.set_node(busy);
        let mut idle = node_state("idle", 1000, 0, BTreeMap::new());
        idle.app_replicas.insert(app.clone(), 1);
        idle.uptime_secs = 0;
        cluster.set_node(idle);

        let candidates = vec![NodeId::new("busy"), NodeId::new("idle")];
        let res = Resources::new(100, 100, 0);
        let scored = score_nodes(
            &candidates,
            &app,
            &res,
            &labels(&[("zone", "a")]),
            &cluster,
            Some("web:v1"),
            PlacementStrategy::Spread,
        );

        assert_eq!(scored[0].0, NodeId::new("idle"));
        assert!(
            scored[0].1 < scored[1].1,
            "the busy node scores higher on every weight: {scored:?}"
        );
    }

    #[test]
    fn deterministic_tiebreak_by_node_id() {
        let mut cluster = ClusterStateCache::new();
        // Identical nodes — same CPU, same labels, no apps
        cluster.set_node(node_state("b-node", 1000, 500, BTreeMap::new()));
        cluster.set_node(node_state("a-node", 1000, 500, BTreeMap::new()));
        cluster.set_node(node_state("c-node", 1000, 500, BTreeMap::new()));

        let candidates = vec![
            NodeId::new("c-node"),
            NodeId::new("a-node"),
            NodeId::new("b-node"),
        ];
        let app = AppId::new("web", "prod");
        let res = Resources::new(100, 100, 0);

        let scored = score_nodes(
            &candidates,
            &app,
            &res,
            &BTreeMap::new(),
            &cluster,
            None,
            PlacementStrategy::Spread,
        );

        // All same score — should be sorted by node ID ascending
        assert_eq!(scored[0].0, NodeId::new("a-node"));
        assert_eq!(scored[1].0, NodeId::new("b-node"));
        assert_eq!(scored[2].0, NodeId::new("c-node"));
    }

    #[test]
    fn stability_prefers_longer_uptime() {
        let mut cluster = ClusterStateCache::new();
        let mut fresh = node_state("fresh", 1000, 500, BTreeMap::new());
        fresh.uptime_secs = 60; // 1 minute
        cluster.set_node(fresh);

        let mut veteran = node_state("veteran", 1000, 500, BTreeMap::new());
        veteran.uptime_secs = 86400; // 24 hours
        cluster.set_node(veteran);

        let candidates = vec![NodeId::new("fresh"), NodeId::new("veteran")];
        let app = AppId::new("web", "prod");
        let res = Resources::new(100, 100, 0);

        let scored = score_nodes(
            &candidates,
            &app,
            &res,
            &BTreeMap::new(),
            &cluster,
            None,
            PlacementStrategy::Spread,
        );

        assert_eq!(scored[0].0, NodeId::new("veteran"));
        assert!(scored[0].1 > scored[1].1);
    }

    #[test]
    fn image_locality_prefers_cached_node() {
        let mut cluster = ClusterStateCache::new();
        let mut has_image = node_state("has-image", 1000, 500, BTreeMap::new());
        has_image.cached_images.insert("myapp:v1".to_string());
        cluster.set_node(has_image);

        cluster.set_node(node_state("no-image", 1000, 500, BTreeMap::new()));

        let candidates = vec![NodeId::new("has-image"), NodeId::new("no-image")];
        let app = AppId::new("web", "prod");
        let res = Resources::new(100, 100, 0);

        let scored = score_nodes(
            &candidates,
            &app,
            &res,
            &BTreeMap::new(),
            &cluster,
            Some("myapp:v1"),
            PlacementStrategy::Spread,
        );

        assert_eq!(scored[0].0, NodeId::new("has-image"));
        assert!(scored[0].1 > scored[1].1);
    }

    #[test]
    fn image_locality_no_effect_without_image() {
        let mut cluster = ClusterStateCache::new();
        let mut has_image = node_state("has-image", 1000, 500, BTreeMap::new());
        has_image.cached_images.insert("myapp:v1".to_string());
        cluster.set_node(has_image);

        cluster.set_node(node_state("no-image", 1000, 500, BTreeMap::new()));

        let candidates = vec![NodeId::new("has-image"), NodeId::new("no-image")];
        let app = AppId::new("web", "prod");
        let res = Resources::new(100, 100, 0);

        // No image specified — image locality should not affect score
        let scored = score_nodes(
            &candidates,
            &app,
            &res,
            &BTreeMap::new(),
            &cluster,
            None,
            PlacementStrategy::Spread,
        );

        // Scores should be equal (tiebreak by node ID)
        assert_eq!(scored[0].1, scored[1].1);
    }

    /// #2859: by default the emptier node wins, as Kubernetes'
    /// `LeastAllocated` scores it.
    #[test]
    fn spread_prefers_emptier_nodes_by_default() {
        let mut cluster = ClusterStateCache::new();
        cluster.set_node(node_state("full", 1000, 800, BTreeMap::new()));
        cluster.set_node(node_state("empty", 1000, 0, BTreeMap::new()));

        let candidates = vec![NodeId::new("full"), NodeId::new("empty")];
        let app = AppId::new("web", "prod");
        let res = Resources::new(100, 100, 0);

        let scored = score_nodes(
            &candidates,
            &app,
            &res,
            &BTreeMap::new(),
            &cluster,
            None,
            PlacementStrategy::default(),
        );

        assert_eq!(scored[0].0, NodeId::new("empty"), "{scored:?}");
        assert!(scored[0].1 > scored[1].1, "{scored:?}");
    }

    /// #2859: the memory-heavy app of the D30 test goes to the node with
    /// memory to spare when it spreads.
    #[test]
    fn memory_heavy_app_spreads_onto_the_memory_empty_node() {
        let mut cluster = ClusterStateCache::new();
        cluster.set_node(loaded("a-full", 300, 6 * GIB));
        cluster.set_node(loaded("b-empty", 300, GIB));

        let candidates = vec![NodeId::new("a-full"), NodeId::new("b-empty")];
        let app = AppId::new("cache", "prod");
        let res = Resources::new(100, GIB, 0);

        let scored = score_nodes(
            &candidates,
            &app,
            &res,
            &BTreeMap::new(),
            &cluster,
            None,
            PlacementStrategy::Spread,
        );

        assert_eq!(scored[0].0, NodeId::new("b-empty"), "{scored:?}");
    }

    /// #2859: an app with no CPU or memory request scores as if it asked
    /// for Kubernetes' nominal 100m and 200 MiB, so it still tells an empty
    /// node from a loaded one.
    #[test]
    fn a_request_less_app_scores_as_a_nominal_request() {
        let mut cluster = ClusterStateCache::new();
        cluster.set_node(loaded("a-loaded", 500, 4 * GIB));
        cluster.set_node(loaded("b-empty", 0, 0));
        let a = NodeId::new("a-loaded");
        let b = NodeId::new("b-empty");
        let none = Resources::default();

        let parts = |node: &NodeId, strategy| {
            score_parts(node, &none, &BTreeMap::new(), &cluster, None, strategy)
        };

        // 100m of 1000m is 1,000 basis points, 200 MiB of 8 GiB is 244: 622
        // on average, less a tenth of the 756 gap.
        assert_eq!(parts(&b, PlacementStrategy::Pack).fit_basis_points, 547);
        assert_eq!(parts(&b, PlacementStrategy::Spread).fit_basis_points, 9303);
        assert!(
            parts(&b, PlacementStrategy::Spread).rank()
                > parts(&a, PlacementStrategy::Spread).rank()
        );
    }
}
