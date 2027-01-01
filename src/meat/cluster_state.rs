/// Cluster state cache for the scheduler.
///
/// Tracks per-node capacity, labels, and running apps. Updated from
/// the membership table and aggregated StateReports. The scheduler
/// reads this cache during the Filter and Score phases and updates
/// it after each placement to reflect reserved resources.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::node_labels::{LabelMatch, NodeLabels};
use super::types::{AppId, NodeId, Resources};

/// Live node capabilities that affect placement correctness.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeCapabilities {
    /// Kernel hooks and runtime support for pre-start egress allowlists.
    pub egress: crate::sesame::egress::EgressEnforcementCapability,
    /// Ready resolver transports and workload reachability.
    pub dns: crate::onion::dns::DnsCapability,
    /// The host process workloads (`exec` and `script` apps) the node runs.
    #[serde(default)]
    pub process: ProcessWorkloadCapability,
    /// The node's runtime runs containers: runc, Apple Container or the
    /// mixed runtime. A node on `--runtime process` runs only `exec` and
    /// `script` apps, so the scheduler keeps image apps off it (#914).
    #[serde(default)]
    pub containers: bool,
    /// The `[secret_providers.*]` this node runs. An app whose env names a
    /// provider is placed only where it's listed (#1123).
    #[serde(default)]
    pub secret_providers: BTreeSet<crate::sesame::secret_provider::ProviderName>,
    /// The runtime knobs this node allows and can apply: its `[runtime]`
    /// allowlist on rootful runc, empty on any other runtime. An app that
    /// asks for a knob is placed only where it's listed (#1122).
    #[serde(default)]
    pub runtime_knobs: crate::grill::knobs::RuntimeAllowlist,
    /// The node's runtime can put one container into another's network
    /// namespace, which an app's sidecars need: rootful runc can, Apple
    /// Container, rootless runc and the process runtime can't (#1120).
    #[serde(default)]
    pub shared_network: bool,
    /// The node's volumes directory is on Btrfs and Bun runs as root on
    /// Linux, so its managed volumes are subvolumes it can snapshot, send
    /// and receive: what a standby copy needs at both ends (#2114).
    pub volume_snapshots: bool,
    /// The node can run a standby-protected app (#3284): its workload owner
    /// enforces the app's writer lease, and the app dies with the owner, so
    /// neither a dead Bun nor a dead owner leaves it writing past its lease.
    /// Rootful runc can (a guardian kills the container's cgroup, #3269),
    /// and so can owned host processes on rootful cgroup v2 Linux, whose
    /// cgroup the guardian empties the same way; rootless runc, which has no
    /// cgroup to kill, Apple Container and host processes with no cgroup of
    /// their own can't. The scheduler keeps an app with a standby off a node
    /// that can't.
    #[serde(default)]
    pub writer_lease: bool,
}

#[cfg(test)]
impl NodeCapabilities {
    /// A node whose runtime runs containers, and nothing more: what most
    /// scheduling tests assume of a node.
    pub fn container_runtime() -> Self {
        Self {
            containers: true,
            ..Self::default()
        }
    }
}

/// Which host process workloads a node runs: the `[process_workloads]`
/// policy it enforces, reported so the scheduler places an `exec` or
/// `script` app only where the node will start it (#702).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessWorkloadCapability {
    /// The node runs host processes at all: its runtime can, and
    /// `[process_workloads] mount_isolation` is off, since a node refuses
    /// every host workload under mount isolation until #714 implements it.
    pub enabled: bool,
    /// `[process_workloads] allowed_binaries`: the only absolute paths it
    /// runs. A `script` app runs the interpreter, `/bin/sh`.
    pub allowed_binaries: Vec<PathBuf>,
}

impl ProcessWorkloadCapability {
    /// Whether the node runs `binary` as a host process workload.
    pub fn runs(&self, binary: &Path) -> bool {
        self.enabled
            && self
                .allowed_binaries
                .iter()
                .any(|allowed| allowed == binary)
    }
}

/// Per-node state as seen by the scheduler.
#[derive(Debug, Clone, PartialEq)]
pub struct SchedulerNodeState {
    /// Node identifier.
    pub node_id: NodeId,
    /// Total resources available for scheduling (total - reserved).
    pub allocatable: Resources,
    /// Resources currently allocated to running workloads.
    pub allocated: Resources,
    /// Node labels (zone, gpu_model, etc.), or that they're unheard.
    pub labels: NodeLabels,
    /// Whether the node is ready to accept new workloads.
    pub ready: bool,
    /// Whether the cordon record holds the node (#2106): it takes no new
    /// work, but keeps what it runs.
    pub cordoned: bool,
    /// Live enforcement capabilities reported by the node.
    pub capabilities: NodeCapabilities,
    /// How many replicas of each app this node runs (for spread).
    pub app_replicas: HashMap<AppId, u32>,
    /// How long this node has been alive, in seconds. Used for stability
    /// scoring — prefer nodes with longer uptime over freshly joined ones.
    pub uptime_secs: u64,
    /// Set of image references cached locally (e.g. "myapp:v1").
    /// Used for image locality scoring — prefer nodes that already have
    /// the required image layers.
    pub cached_images: HashSet<String>,
}

impl SchedulerNodeState {
    /// Resources remaining after current allocations.
    pub fn available(&self) -> Resources {
        self.allocatable.saturating_sub(&self.allocated)
    }

    /// Whether this node can fit the requested resources.
    pub fn can_fit(&self, required: &Resources) -> bool {
        self.available().fits(required)
    }

    /// Whether this node is known to match all required labels, which is
    /// what placing something new on it needs. A `false` also covers a node
    /// whose labels are unheard, so nothing may be stopped or moved for it:
    /// compare [`labels`](Self::labels) for that (#3454).
    pub fn matches_labels(&self, required: &BTreeMap<String, String>) -> bool {
        self.labels.compare(required) == LabelMatch::Matches
    }

    /// How many replicas of `app_id` this node runs.
    pub fn replicas_of(&self, app_id: &AppId) -> u32 {
        self.app_replicas.get(app_id).copied().unwrap_or(0)
    }

    /// Count how many of the preferred labels this node matches.
    pub fn preferred_label_matches(&self, preferred: &BTreeMap<String, String>) -> usize {
        let Some(labels) = self.labels.heard() else {
            return 0;
        };
        preferred
            .iter()
            .filter(|(k, v)| labels.get(*k).is_some_and(|lv| lv == *v))
            .count()
    }
}

/// The scheduler's view of the cluster.
#[derive(Debug, Clone, PartialEq)]
pub struct ClusterStateCache {
    nodes: HashMap<NodeId, SchedulerNodeState>,
    accounted_instances: HashMap<(NodeId, AppId, u32), Resources>,
    /// The replica ordinals each node reported it couldn't start, per app.
    capacity_refusals: HashMap<(NodeId, AppId), BTreeSet<u32>>,
    /// What task attempts and executors hold on each node, already counted
    /// in its `allocated` total.
    job_reservations: HashMap<NodeId, Resources>,
    /// The port each host app listens on, on its nodes (#2611). A node
    /// running any instance of one of these apps holds that port.
    host_ports: HashMap<AppId, u16>,
    /// The host ports each node reports its instances holding, and whose
    /// instance holds each. These stay held until the node stops the
    /// instance, whatever desired state says about its app now.
    reported_ports: HashMap<NodeId, HashMap<u16, AppId>>,
    /// What each node's request-less instances would add if each asked for
    /// the nominal request scoring counts them as (Kubernetes' "non-zero
    /// requested"). Never part of `allocated`: it ranks nodes, and never
    /// decides whether one has room (#2859).
    nominal_topup: HashMap<NodeId, Resources>,
    /// The committed instances already counted in `nominal_topup`, so
    /// reserving one again doesn't count it twice.
    nominal_counted: HashSet<(NodeId, AppId, u32)>,
    /// The instances each node reports running and healthy, by app and
    /// ordinal. A drain reads it to know when a replacement serves (#656).
    serving: HashSet<(NodeId, AppId, u32)>,
    /// Nodes a running OS rollout has already put on its target. The
    /// scheduler places on them first, after spread (#661).
    preferred_targets: HashSet<NodeId>,
}

impl ClusterStateCache {
    /// Create an empty cache.
    pub fn new() -> Self {
        Self {
            nodes: HashMap::new(),
            accounted_instances: HashMap::new(),
            capacity_refusals: HashMap::new(),
            job_reservations: HashMap::new(),
            host_ports: HashMap::new(),
            reported_ports: HashMap::new(),
            nominal_topup: HashMap::new(),
            nominal_counted: HashSet::new(),
            serving: HashSet::new(),
            preferred_targets: HashSet::new(),
        }
    }

    /// Record that `node_id` reports `app_id`'s replica `ordinal` running
    /// and healthy.
    pub fn record_serving_instance(&mut self, node_id: &NodeId, app_id: &AppId, ordinal: u32) {
        self.serving
            .insert((node_id.clone(), app_id.clone(), ordinal));
    }

    /// Set the nodes placements go to first, after spread: those a running
    /// OS rollout has already updated, so most workloads it moves move
    /// once, from an old image to a new one (#661).
    pub fn set_preferred_targets(&mut self, nodes: HashSet<NodeId>) {
        self.preferred_targets = nodes;
    }

    /// Whether placements prefer `node_id` (see `set_preferred_targets`).
    pub fn is_preferred_target(&self, node_id: &NodeId) -> bool {
        self.preferred_targets.contains(node_id)
    }

    /// Whether `node_id` reports `app_id`'s replica `ordinal` serving.
    pub fn is_serving(&self, node_id: &NodeId, app_id: &AppId, ordinal: u32) -> bool {
        self.serving
            .contains(&(node_id.clone(), app_id.clone(), ordinal))
    }

    /// What `node_id`'s request-less instances add for scoring: the
    /// nominal request each counts as, less what it asked for.
    pub fn nominal_topup(&self, node_id: &NodeId) -> Resources {
        self.nominal_topup.get(node_id).copied().unwrap_or_default()
    }

    fn add_nominal_topup(&mut self, node_id: &NodeId, request: &Resources) {
        let topup = nominal_shortfall(request);
        if topup != Resources::default() {
            let entry = self.nominal_topup.entry(node_id.clone()).or_default();
            *entry = entry.saturating_add(&topup);
        }
    }

    /// Record that `node_id` reported an instance of `app_id` holding host
    /// port `port`: a host app's own port, or the one the node published a
    /// container on.
    pub fn record_reported_port(&mut self, node_id: &NodeId, app_id: &AppId, port: u16) {
        self.reported_ports
            .entry(node_id.clone())
            .or_default()
            .insert(port, app_id.clone());
    }

    /// The app whose instance `node_id` reported holding host port `port`.
    pub fn reported_port_holder(&self, node_id: &NodeId, port: u16) -> Option<&AppId> {
        self.reported_ports.get(node_id)?.get(&port)
    }

    /// Record the port host app `app_id` listens on, or that it listens on
    /// none (an image app, or a host app with no `port`).
    pub fn record_host_port(&mut self, app_id: &AppId, port: Option<u16>) {
        match port {
            Some(port) => self.host_ports.insert(app_id.clone(), port),
            None => self.host_ports.remove(app_id),
        };
    }

    /// Whether an instance on `node` holds host port `port`: one the node
    /// reports holding it, whatever its app's spec says now (it may have
    /// been deleted or moved to another port), or one of a host app on that
    /// port that runs there, is committed there or was reserved there this
    /// pass. Instances of `replacing` don't count.
    pub fn host_port_taken(
        &self,
        node: &SchedulerNodeState,
        port: u16,
        replacing: Option<&AppId>,
    ) -> bool {
        let reported = self
            .reported_port_holder(&node.node_id, port)
            .is_some_and(|holder| Some(holder) != replacing);
        reported
            || node.app_replicas.iter().any(|(app, count)| {
                *count > 0 && Some(app) != replacing && self.host_ports.get(app) == Some(&port)
            })
    }

    /// Record what job work holds on `node_id`. The caller has already
    /// added it to the node's `allocated` total.
    pub fn record_job_reservations(&mut self, node_id: &NodeId, held: Resources) {
        if held.is_zero() {
            self.job_reservations.remove(node_id);
        } else {
            self.job_reservations.insert(node_id.clone(), held);
        }
    }

    /// Count what job work holds as free, since a node makes job work
    /// yield to an app it refused (#1967). Returns what was taken off each
    /// node, for [`Self::restore_job_reservations`]; empty when no job work
    /// holds anything.
    pub fn credit_job_reservations(&mut self) -> HashMap<NodeId, Resources> {
        let mut credited = HashMap::new();
        for (node_id, held) in &self.job_reservations {
            let Some(node) = self.nodes.get_mut(node_id) else {
                continue;
            };
            let before = node.allocated;
            node.allocated = before.saturating_sub(held);
            credited.insert(node_id.clone(), before.saturating_sub(&node.allocated));
        }
        credited
    }

    /// Mark not ready, for one pass, every ready node that reported it
    /// couldn't start `app_id` at all, and return them for
    /// [`Self::restore_readiness`].
    pub fn sit_out_refusing_nodes(&mut self, app_id: &AppId) -> Vec<NodeId> {
        let refusing: Vec<NodeId> = self
            .capacity_refusals
            .keys()
            .filter(|(_, app)| app == app_id)
            .map(|(node, _)| node.clone())
            .filter(|node| self.nodes.get(node).is_some_and(|state| state.ready))
            .collect();
        for node in &refusing {
            if let Some(state) = self.nodes.get_mut(node) {
                state.ready = false;
            }
        }
        refusing
    }

    /// Make the nodes [`Self::sit_out_refusing_nodes`] set aside ready again.
    pub fn restore_readiness(&mut self, nodes: Vec<NodeId>) {
        for node in nodes {
            if let Some(state) = self.nodes.get_mut(&node) {
                state.ready = true;
            }
        }
    }

    /// Count job work's reservations as allocated again, after
    /// [`Self::credit_job_reservations`].
    pub fn restore_job_reservations(&mut self, credited: HashMap<NodeId, Resources>) {
        for (node_id, held) in credited {
            if let Some(node) = self.nodes.get_mut(&node_id) {
                node.allocated = node.allocated.saturating_add(&held);
            }
        }
    }

    /// Record that `node_id` reported it couldn't start `app_id`'s replicas
    /// `ordinals` for lack of room.
    pub fn record_capacity_refusal(&mut self, node_id: &NodeId, app_id: &AppId, ordinals: &[u32]) {
        self.capacity_refusals
            .entry((node_id.clone(), app_id.clone()))
            .or_default()
            .extend(ordinals.iter().copied());
    }

    /// Whether `node_id` reported it couldn't start `app_id`'s replica
    /// `ordinal`. Its other replicas there are untouched by the refusal.
    pub fn capacity_refused(&self, node_id: &NodeId, app_id: &AppId, ordinal: u32) -> bool {
        self.capacity_refusals
            .get(&(node_id.clone(), app_id.clone()))
            .is_some_and(|refused| refused.contains(&ordinal))
    }

    /// Add or replace a node's state.
    pub fn set_node(&mut self, state: SchedulerNodeState) {
        self.nodes.insert(state.node_id.clone(), state);
    }

    /// Record exact report requests already included in the node's allocated total.
    pub fn record_reported_instance(
        &mut self,
        node: &NodeId,
        app: &AppId,
        ordinal: u32,
        requests: Resources,
    ) {
        let accounted = self
            .accounted_instances
            .entry((node.clone(), app.clone(), ordinal))
            .or_default();
        *accounted = accounted.saturating_add(&requests);
    }

    /// Add only the unreported part of a committed instance's request.
    /// Metadata survives cloning and readiness changes during a planning pass.
    pub fn reserve_committed_instance(
        &mut self,
        node_id: &NodeId,
        app_id: &AppId,
        ordinal: u32,
        request: Resources,
    ) {
        let Some(node) = self.nodes.get_mut(node_id) else {
            return;
        };
        let key = (node_id.clone(), app_id.clone(), ordinal);
        let previous = self.accounted_instances.get(&key).copied();
        // A reported instance's GPUs are already in the node's reported
        // total (`gpu_used` sums every active instance's request), but the
        // per-instance report carries no GPU count, so it was recorded with
        // none. Count its request as accounted, or the node holds its GPUs
        // twice (#2476). An instance not reported yet isn't in the total and
        // is reserved in full.
        let accounted = match previous {
            Some(reported) => Resources {
                gpus: reported.gpus.max(request.gpus),
                ..reported
            },
            None => Resources::default(),
        };
        let missing = request.saturating_sub(&accounted);
        node.allocated = node.allocated.saturating_add(&missing);
        if previous.is_none() {
            *node.app_replicas.entry(app_id.clone()).or_default() += 1;
        }
        self.accounted_instances
            .insert(key.clone(), accounted.saturating_add(&missing));
        // Reported or not, a committed instance runs (or will) on the node,
        // so spread counts it once.
        if self.nominal_counted.insert(key) {
            self.add_nominal_topup(node_id, &request);
        }
    }

    /// Forget a node and everything it reported, as if it had never sent a
    /// fresh report: a what-if pass imagines it gone this way (#631).
    pub fn remove_node(&mut self, node_id: &NodeId) {
        self.nodes.remove(node_id);
        self.accounted_instances
            .retain(|(node, _, _), _| node != node_id);
        self.capacity_refusals
            .retain(|(node, _), _| node != node_id);
        self.job_reservations.remove(node_id);
        self.reported_ports.remove(node_id);
        self.nominal_topup.remove(node_id);
        self.nominal_counted.retain(|(node, _, _)| node != node_id);
        self.serving.retain(|(node, _, _)| node != node_id);
        self.preferred_targets.remove(node_id);
    }

    /// Get a node's state.
    pub fn get_node(&self, node_id: &NodeId) -> Option<&SchedulerNodeState> {
        self.nodes.get(node_id)
    }

    /// All node IDs in the cache.
    pub fn node_ids(&self) -> Vec<NodeId> {
        self.nodes.keys().cloned().collect()
    }

    /// Number of nodes.
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Reserve resources on a node after a placement decision.
    ///
    /// Adds `resources` to the node's `allocated` total and counts one
    /// more replica of the app on that node.
    pub fn reserve(&mut self, node_id: &NodeId, app_id: &AppId, resources: &Resources) {
        if let Some(node) = self.nodes.get_mut(node_id) {
            node.allocated = node.allocated.saturating_add(resources);
            *node.app_replicas.entry(app_id.clone()).or_default() += 1;
            self.add_nominal_topup(node_id, resources);
        }
    }

    /// Release resources on a node, and one replica of the app.
    pub fn release(&mut self, node_id: &NodeId, app_id: &AppId, resources: &Resources) {
        if let Some(topup) = self.nominal_topup.get_mut(node_id) {
            *topup = topup.saturating_sub(&nominal_shortfall(resources));
        }
        if let Some(node) = self.nodes.get_mut(node_id) {
            node.allocated = node.allocated.saturating_sub(resources);
            if let Some(count) = node.app_replicas.get_mut(app_id) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    node.app_replicas.remove(app_id);
                }
            }
        }
    }

    /// Say how many replicas of `app_id` a node runs, whatever its report
    /// said. Resources are untouched: a report already counts what runs.
    pub fn set_replicas(&mut self, node_id: &NodeId, app_id: &AppId, count: u32) {
        if let Some(node) = self.nodes.get_mut(node_id) {
            if count == 0 {
                node.app_replicas.remove(app_id);
            } else {
                node.app_replicas.insert(app_id.clone(), count);
            }
        }
    }

    /// Iterate over all nodes.
    pub fn nodes(&self) -> impl Iterator<Item = &SchedulerNodeState> {
        self.nodes.values()
    }
}

/// The CPU a request-less instance counts as when nodes are scored, in
/// millicores: Kubernetes' `DefaultMilliCPURequest` (#2859).
pub const NOMINAL_CPU_MILLICORES: u64 = 100;

/// The memory a request-less instance counts as when nodes are scored:
/// Kubernetes' `DefaultMemoryRequest`, 200 MiB (#2859).
pub const NOMINAL_MEMORY_BYTES: u64 = 200 * 1024 * 1024;

/// What a request counts as when nodes are scored: a CPU or memory request
/// of zero becomes the nominal one, so an app that states no requests still
/// makes a node look busier. Admission and capacity never use this; they
/// count what the app asked for.
pub fn scoring_request(request: &Resources) -> Resources {
    request.saturating_add(&nominal_shortfall(request))
}

/// The part of [`scoring_request`] the app didn't ask for.
fn nominal_shortfall(request: &Resources) -> Resources {
    let nominal = |asked: u64, nominal: u64| if asked == 0 { nominal } else { 0 };
    Resources::new(
        nominal(request.cpu_millicores, NOMINAL_CPU_MILLICORES),
        nominal(request.memory_bytes, NOMINAL_MEMORY_BYTES),
        0,
    )
}

impl Default for ClusterStateCache {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn node_state(name: &str, cpu: u64, mem: u64) -> SchedulerNodeState {
        SchedulerNodeState {
            node_id: NodeId::new(name),
            allocatable: Resources::new(cpu, mem, 0),
            allocated: Resources::default(),
            labels: BTreeMap::new().into(),
            ready: true,
            cordoned: false,
            capabilities: NodeCapabilities::container_runtime(),
            app_replicas: HashMap::new(),
            uptime_secs: 3600,
            cached_images: HashSet::new(),
        }
    }

    #[test]
    fn reserve_reduces_available() {
        let mut cache = ClusterStateCache::new();
        cache.set_node(node_state("n1", 1000, 1024));

        let app = AppId::new("web", "prod");
        let res = Resources::new(500, 512, 0);
        cache.reserve(&NodeId::new("n1"), &app, &res);

        let n1 = cache.get_node(&NodeId::new("n1")).unwrap();
        assert_eq!(n1.available().cpu_millicores, 500);
        assert_eq!(n1.available().memory_bytes, 512);
        assert_eq!(n1.replicas_of(&app), 1);
    }

    #[test]
    fn release_restores_available() {
        let mut cache = ClusterStateCache::new();
        cache.set_node(node_state("n1", 1000, 1024));

        let app = AppId::new("web", "prod");
        let res = Resources::new(500, 512, 0);
        cache.reserve(&NodeId::new("n1"), &app, &res);
        cache.release(&NodeId::new("n1"), &app, &res);

        let n1 = cache.get_node(&NodeId::new("n1")).unwrap();
        assert_eq!(n1.available().cpu_millicores, 1000);
        assert_eq!(n1.replicas_of(&app), 0);
    }

    #[test]
    fn reserve_and_release_count_replicas_of_an_app() {
        let mut cache = ClusterStateCache::new();
        cache.set_node(node_state("n1", 1000, 1024));
        let node = NodeId::new("n1");
        let app = AppId::new("web", "prod");
        let res = Resources::new(100, 0, 0);

        cache.reserve(&node, &app, &res);
        cache.reserve(&node, &app, &res);
        assert_eq!(cache.get_node(&node).unwrap().replicas_of(&app), 2);

        cache.release(&node, &app, &res);
        assert_eq!(cache.get_node(&node).unwrap().replicas_of(&app), 1);

        cache.set_replicas(&node, &app, 3);
        assert_eq!(cache.get_node(&node).unwrap().replicas_of(&app), 3);
        assert_eq!(cache.get_node(&node).unwrap().allocated.cpu_millicores, 100);
        cache.set_replicas(&node, &app, 0);
        assert!(cache.get_node(&node).unwrap().app_replicas.is_empty());
    }

    #[test]
    fn matches_labels_all_required() {
        let mut state = node_state("n1", 1000, 1024);
        state.labels = BTreeMap::from([
            ("zone".to_string(), "us-east".to_string()),
            ("ssd".to_string(), "true".to_string()),
        ])
        .into();

        let mut required = BTreeMap::new();
        required.insert("zone".to_string(), "us-east".to_string());
        assert!(state.matches_labels(&required));

        required.insert("ssd".to_string(), "false".to_string());
        assert!(!state.matches_labels(&required));
    }
}
