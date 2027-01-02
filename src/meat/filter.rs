/// Phase 1: Filter.
///
/// Eliminates nodes that cannot run the workload. Checks readiness,
/// required labels, the capabilities the workload needs, and room.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::app::AppSpec;

use super::cluster_state::{ClusterStateCache, SchedulerNodeState};
use super::types::{NodeId, Resources, UnplacedReason};

/// The hard constraints a workload puts on the node it runs on.
///
/// Fixed-replica placement, daemon placement and the leader's check that a
/// committed placement still holds all judge a node against this, so the
/// three can't drift apart.
#[derive(Debug, Clone, Default)]
pub struct WorkloadRequirements {
    /// What one replica requests.
    pub resources: Resources,
    /// `required` placement labels: the node must carry every one.
    pub labels: BTreeMap<String, String>,
    /// The app declares egress or `allow_from` rules, which only a node that
    /// enforces them before the process starts may run.
    pub requires_egress: bool,
    /// The cluster runs internal DNS, so every placement needs a node whose
    /// resolver is ready and reachable from workloads.
    pub requires_dns: bool,
    /// The host binaries an `exec` or `script` app runs: its own (see
    /// [`host_binary`]), those of its image-less init containers (see
    /// [`host_init_binaries`]), its pre-stop command's (see
    /// [`host_pre_stop_binary`]) and its exec health check's (see
    /// [`host_health_binary`]). Empty for a container.
    pub host_binaries: Vec<PathBuf>,
    /// The app runs an image: its own (or, with only a `command`, a root
    /// filesystem), or an init container's. Only a node whose runtime runs
    /// containers may take it (#914).
    pub requires_containers: bool,
    /// The secret providers the app's env names (`PROVIDER[name:...]`): the
    /// node must run every one (#1123).
    pub secret_providers: std::collections::BTreeSet<crate::sesame::secret_provider::ProviderName>,
    /// The runtime knobs the app asks for in `[app.x.runtime]`: the node's
    /// advertised allowlist must admit every one (#1122).
    pub runtime_knobs: crate::grill::knobs::RuntimeKnobs,
    /// The app has sidecars, which join its network namespace: only a
    /// runtime that can share one may run it (#1120).
    pub requires_shared_network: bool,
    /// The app has a standby, so it runs under a writer lease: only a node
    /// that stops it when its workload owner dies may run it (#3284).
    pub requires_writer_lease: bool,
    /// The port a host app listens on, on the node itself (see
    /// [`host_port`]): a node where any host app already holds it can't
    /// take this replica (#2611). `None` for an image app.
    pub host_port: Option<u16>,
    /// The app has a standby (#2114): its home must take consistent cuts
    /// of its volumes, which only a node with Btrfs volumes does.
    pub requires_volume_snapshots: bool,
}

impl WorkloadRequirements {
    /// The requirements of `spec`'s replicas, in a cluster that does or
    /// doesn't require internal DNS.
    pub fn for_app(spec: &AppSpec, requires_dns: bool) -> Self {
        Self {
            resources: crate::meat::admission::app_requests(spec),
            labels: spec
                .placement
                .as_ref()
                .map(|p| super::scheduler::parse_label_list(&p.required))
                .unwrap_or_default(),
            requires_egress: spec.requires_network_policy(),
            requires_dns,
            host_binaries: host_binary(spec)
                .into_iter()
                .chain(host_init_binaries(spec))
                .chain(host_pre_stop_binary(spec))
                .chain(host_health_binary(spec))
                .map(Path::to_path_buf)
                .collect(),
            requires_containers: (spec.exec.is_none() && spec.script.is_none())
                || spec.init.iter().any(|init| init.image.is_some()),
            // A sidecar's or an init container's own env can name a
            // provider too.
            secret_providers: spec
                .env
                .values()
                .chain(spec.init.iter().flat_map(|init| init.env.values()))
                .chain(spec.sidecar.iter().flat_map(|sidecar| sidecar.env.values()))
                .filter_map(|value| value.provider_reference())
                .map(|reference| reference.provider().clone())
                .collect(),
            runtime_knobs: spec.runtime.clone().unwrap_or_default(),
            requires_shared_network: !spec.sidecar.is_empty(),
            requires_writer_lease: crate::moves::writer_lease::standby_protected(spec),
            host_port: host_port(spec),
            requires_volume_snapshots: spec.standby.is_some(),
        }
    }
}

/// The host binary a process workload runs: an `exec` app's path, or the
/// script interpreter for a `script` app. `None` for a container.
///
/// A node refuses an `exec` app whose path isn't in its
/// `[process_workloads] allowed_binaries`, and a `script` app unless
/// `/bin/sh` is (`Supervisor::admit_process_workload`). Placement asks the
/// same question here, so app validation (#701) and any other caller that
/// needs it should too.
pub fn host_binary(spec: &AppSpec) -> Option<&Path> {
    spec.exec.as_deref().or_else(|| {
        spec.script
            .as_ref()
            .map(|_| Path::new(crate::grill::process_workload::SCRIPT_INTERPRETER))
    })
}

/// The port a host app (`exec` or `script`) listens on, on the node itself:
/// its `port`. Nothing maps another port onto a host app, so only one
/// instance of one host app can hold that port on a node (#2611).
///
/// `None` for an image app. Its `port` is inside its container, and the
/// node publishes it on a port its allocator picks, so any number of image
/// apps, and replicas of one, can declare the same port on one node.
pub fn host_port(spec: &AppSpec) -> Option<u16> {
    spec.port.filter(|_| spec.runs_on_host())
}

/// Whether `node` still has the host port the workload listens on free (see
/// [`ClusterStateCache::host_port_taken`]): nothing the node reports holds
/// it, and no host app on that port runs there, is committed there or was
/// reserved there this pass. `replacing` is an app whose own instances
/// don't count, because the new one replaces them (a daemon set's copy).
/// True for a workload with no host port.
pub fn host_port_free(
    requirements: &WorkloadRequirements,
    cluster: &ClusterStateCache,
    node: &SchedulerNodeState,
    replacing: Option<&super::types::AppId>,
) -> bool {
    requirements
        .host_port
        .is_none_or(|port| !cluster.host_port_taken(node, port, replacing))
}

/// The host binaries a process workload's init containers run: the first
/// word of each image-less init's command. An `exec` or `script` app's init
/// that names no image runs on the host like its app (#935), so the node
/// must allow its binary too. Empty for a container, whose inits run in an
/// image. An init with no command names no binary; the runtime refuses it.
pub fn host_init_binaries(spec: &AppSpec) -> impl Iterator<Item = &Path> {
    let host = host_binary(spec).is_some();
    spec.init
        .iter()
        .filter(move |init| host && init.image.is_none())
        .filter_map(|init| init.command.first())
        .map(Path::new)
}

/// The host binary a process workload's `pre_stop` runs (#1121). Like an
/// image-less init, it runs on the host beside its app, so the node must
/// allow it too. `None` for a container, whose pre-stop runs in its image.
pub fn host_pre_stop_binary(spec: &AppSpec) -> Option<&Path> {
    host_binary(spec)?;
    spec.pre_stop.first().map(Path::new)
}

/// The host binary a process workload's exec health check runs (#634). An
/// exec probe runs where its app does, so for a host app it runs on the
/// host, and the node must allow its binary like the app's own. `None` for
/// a container, whose probe runs in its image, and for any other kind of
/// check.
pub fn host_health_binary(spec: &AppSpec) -> Option<&Path> {
    host_binary(spec)?;
    let health = spec.health.as_ref()?;
    if health.protocol != crate::config::app::HealthProtocol::Exec {
        return None;
    }
    health.command.as_ref()?.first().map(Path::new)
}

/// Whether `node` can run a workload with these requirements, room,
/// labels and cordon aside (a cordoned node keeps what it runs): it's
/// ready, runs containers when the workload is one, and can enforce egress,
/// resolve internal DNS, run the host binary, call the secret providers,
/// share a network namespace, apply the runtime knobs and snapshot its
/// volumes when the workload needs them.
pub fn node_can_run(node: &SchedulerNodeState, requirements: &WorkloadRequirements) -> bool {
    node.ready
        && runs_its_kind(node, requirements)
        && (!requirements.requires_shared_network || node.capabilities.shared_network)
        && (!requirements.requires_volume_snapshots || node.capabilities.volume_snapshots)
        && enforces_its_lease(node, requirements)
        && (!requirements.requires_egress || node.capabilities.egress.can_enforce_allowlist())
        && (!requirements.requires_dns || node.capabilities.dns.can_resolve_internal())
        && requirements
            .host_binaries
            .iter()
            .all(|binary| node.capabilities.process.runs(binary))
        && requirements
            .secret_providers
            .is_subset(&node.capabilities.secret_providers)
        && node
            .capabilities
            .runtime_knobs
            .admits(&requirements.runtime_knobs)
}

/// Whether `node` can enforce the workload's writer lease, if it has one
/// (#3284).
fn enforces_its_lease(node: &SchedulerNodeState, requirements: &WorkloadRequirements) -> bool {
    !requirements.requires_writer_lease || node.capabilities.writer_lease
}

/// Whether `node` runs this kind of workload at all: a container needs a
/// container runtime (#914).
fn runs_its_kind(node: &SchedulerNodeState, requirements: &WorkloadRequirements) -> bool {
    !requirements.requires_containers || node.capabilities.containers
}

/// Filter the cluster to nodes eligible for placing this workload.
///
/// A node passes the filter if:
/// 1. It is ready: it has a fresh readiness report, its egress enforcement
///    isn't degraded, and it hasn't been retired. And it isn't cordoned,
///    for any reason (#2106).
/// 2. It matches all required placement labels.
/// 3. It runs containers if the workload is one, can enforce any security
///    capability the workload requires, and runs its host binary if it has
///    one.
/// 4. No host app there holds the port it listens on, if it's a host app
///    (#2611): not another replica of it, not a different app.
/// 5. It has sufficient allocatable resources after current allocations.
pub fn filter_nodes(
    requirements: &WorkloadRequirements,
    cluster: &ClusterStateCache,
) -> Vec<NodeId> {
    cluster
        .nodes()
        .filter(|node| {
            passes_filter(requirements, node, None)
                && host_port_free(requirements, cluster, node, None)
        })
        .map(|node| node.node_id.clone())
        .collect()
}

/// Whether `node` passes [`filter_nodes`], with `credit` taken off its
/// allocation first: the room a copy it runs would hand back by being
/// replaced. Only the two `Resources` values are adjusted, on the stack;
/// the node itself is untouched (#2458).
pub fn passes_filter(
    requirements: &WorkloadRequirements,
    node: &SchedulerNodeState,
    credit: Option<&Resources>,
) -> bool {
    let fits = match credit {
        Some(credit) => node
            .allocatable
            .saturating_sub(&node.allocated.saturating_sub(credit))
            .fits(&requirements.resources),
        None => node.can_fit(&requirements.resources),
    };
    !node.cordoned
        && node_can_run(node, requirements)
        && node.matches_labels(&requirements.labels)
        && fits
}

/// Why [`filter_nodes`] found no node: the first constraint, in filter
/// order, that no node meets.
pub fn unplaced_reason(
    requirements: &WorkloadRequirements,
    cluster: &ClusterStateCache,
) -> UnplacedReason {
    let ready: Vec<&SchedulerNodeState> = cluster
        .nodes()
        .filter(|node| node.ready && !node.cordoned)
        .collect();
    if ready.is_empty() {
        let mut nodes = cluster.nodes().peekable();
        if nodes.peek().is_some() && nodes.all(|node| node.cordoned) {
            return UnplacedReason::EveryNodeCordoned;
        }
        return UnplacedReason::NoReadyNode;
    }
    let labelled: Vec<&SchedulerNodeState> = ready
        .into_iter()
        .filter(|node| node.matches_labels(&requirements.labels))
        .collect();
    if labelled.is_empty() {
        return UnplacedReason::NoLabelMatch;
    }
    if !labelled
        .iter()
        .any(|node| runs_its_kind(node, requirements))
    {
        return UnplacedReason::NoContainerRuntime;
    }
    if !labelled
        .iter()
        .any(|node| runs_its_kind(node, requirements) && enforces_its_lease(node, requirements))
    {
        return UnplacedReason::NoWriterLease;
    }
    let capable: Vec<&SchedulerNodeState> = labelled
        .into_iter()
        .filter(|node| node_can_run(node, requirements))
        .collect();
    if capable.is_empty() {
        return if snapshots_alone_refuse(&labelled_kind(requirements, cluster)) {
            UnplacedReason::NoVolumeSnapshots
        } else {
            UnplacedReason::NoCapableNode
        };
    }
    if !capable
        .iter()
        .any(|node| host_port_free(requirements, cluster, node, None))
    {
        return UnplacedReason::HostPortTaken;
    }
    UnplacedReason::NoRoom
}

/// The ready, labelled nodes that run the workload's kind, each with the
/// requirements, for [`snapshots_alone_refuse`].
fn labelled_kind<'a>(
    requirements: &'a WorkloadRequirements,
    cluster: &'a ClusterStateCache,
) -> Vec<(&'a SchedulerNodeState, &'a WorkloadRequirements)> {
    cluster
        .nodes()
        .filter(|node| node.ready && !node.cordoned)
        .filter(|node| node.matches_labels(&requirements.labels))
        .filter(|node| runs_its_kind(node, requirements))
        .map(|node| (node, requirements))
        .collect()
}

/// Whether the only capability these nodes lack is Btrfs volumes for a
/// standby: one of them could run the workload without that requirement.
fn snapshots_alone_refuse(nodes: &[(&SchedulerNodeState, &WorkloadRequirements)]) -> bool {
    nodes.iter().any(|(node, requirements)| {
        requirements.requires_volume_snapshots
            && node_can_run(
                node,
                &WorkloadRequirements {
                    requires_volume_snapshots: false,
                    ..(*requirements).clone()
                },
            )
    })
}

/// Why one named node can't take one more replica of a workload: the
/// first constraint, in [`filter_nodes`]' order, that it fails. A move
/// checks its target with it (#3099), so the operator hears why at once
/// rather than after the target fails to start the replica.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NodeRefusal {
    /// The leader has no fresh capacity report from it, or gossip doesn't
    /// see it alive.
    #[error("the leader has no fresh capacity report from it, or gossip doesn't see it alive")]
    Unreported,
    /// It isn't ready to take work.
    #[error("it isn't ready to take work (`relish nodes` says why)")]
    NotReady,
    /// It's cordoned.
    #[error("it's cordoned, so it takes no new work")]
    Cordoned,
    /// The app requires a label, and the node hasn't said yet which it has:
    /// it has just come back, or this leader has just started (#3454).
    #[error("it hasn't said yet which labels it has; try again in a few seconds")]
    LabelsUnheard,
    /// It lacks a `required` placement label.
    #[error("it lacks the required label {0}")]
    MissingLabel(String),
    /// The workload runs an image, and it has no container runtime.
    #[error("it has no container runtime to run the app's image")]
    NoContainerRuntime,
    /// The app has a standby, and this node can't stop it if its workload
    /// owner dies (#3284).
    #[error(
        "the app has a standby, and its runtime can't stop the app if its workload owner dies \
         (rootless runc has no cgroup to kill); move it to a node on rootful runc"
    )]
    NoWriterLease,
    /// It can't enforce or run something the workload needs.
    #[error(
        "it can't enforce the app's egress or DNS needs, run its host binary, call its secret \
         providers or allow its runtime knobs"
    )]
    NotCapable,
    /// The app has a standby (#2114), and its volumes directory isn't on
    /// Btrfs.
    #[error("the app has [standby], and its volumes directory isn't on Btrfs")]
    NoVolumeSnapshots,
    /// A host app there already holds the workload's host port.
    #[error("port {0} is already held there by a host app")]
    HostPortTaken(u16),
    /// It's short of CPU, memory or GPUs.
    #[error("it has {available} free, and one replica requests {requested}")]
    NoRoom {
        /// What it has free.
        available: Resources,
        /// What one replica requests.
        requested: Resources,
    },
}

/// Whether `node` can take one more replica of a workload, judged as
/// [`filter_nodes`] judges it; the reason when it can't.
pub fn node_refusal(
    requirements: &WorkloadRequirements,
    cluster: &ClusterStateCache,
    node: &SchedulerNodeState,
) -> Option<NodeRefusal> {
    if !node.ready {
        return Some(NodeRefusal::NotReady);
    }
    if node.cordoned {
        return Some(NodeRefusal::Cordoned);
    }
    if !requirements.labels.is_empty() {
        let Some(labels) = node.labels.heard() else {
            return Some(NodeRefusal::LabelsUnheard);
        };
        if let Some((key, value)) = requirements
            .labels
            .iter()
            .find(|(key, value)| labels.get(*key) != Some(*value))
        {
            return Some(NodeRefusal::MissingLabel(format!("{key}={value}")));
        }
    }
    if !runs_its_kind(node, requirements) {
        return Some(NodeRefusal::NoContainerRuntime);
    }
    if !enforces_its_lease(node, requirements) {
        return Some(NodeRefusal::NoWriterLease);
    }
    if !node_can_run(node, requirements) {
        return Some(if snapshots_alone_refuse(&[(node, requirements)]) {
            NodeRefusal::NoVolumeSnapshots
        } else {
            NodeRefusal::NotCapable
        });
    }
    if let Some(port) = requirements
        .host_port
        .filter(|_| !host_port_free(requirements, cluster, node, None))
    {
        return Some(NodeRefusal::HostPortTaken(port));
    }
    if !node.can_fit(&requirements.resources) {
        return Some(NodeRefusal::NoRoom {
            available: node.available(),
            requested: requirements.resources,
        });
    }
    None
}

/// Mark every node the cordon record holds as cordoned (#2106), so
/// [`filter_nodes`] puts nothing new on it. Call after populating the cache,
/// with `cordons` from the Raft `DesiredState`.
///
/// A cordon keeps new work off a node; the work it already runs stays. A
/// reason that also moves work (the OS rollout's, before a reboot, and the
/// node-drain fault's) marks the node not ready as well, so the scheduler
/// moves its replicas elsewhere.
pub fn apply_cordons(cluster: &mut ClusterStateCache, cordons: &crate::cluster::cordon::Cordons) {
    let cordoned: Vec<_> = cluster
        .nodes()
        .filter(|node| cordons.is_cordoned(&node.node_id.0))
        .cloned()
        .collect();
    for mut node in cordoned {
        node.cordoned = true;
        if cordons.moves_work(&node.node_id.0) {
            node.ready = false;
        }
        cluster.set_node(node);
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::meat::cluster_state::SchedulerNodeState;

    fn node_state(
        name: &str,
        cpu: u64,
        mem: u64,
        labels: BTreeMap<String, String>,
        ready: bool,
    ) -> SchedulerNodeState {
        SchedulerNodeState {
            node_id: NodeId::new(name),
            allocatable: Resources::new(cpu, mem, 0),
            allocated: Resources::default(),
            labels: labels.into(),
            ready,
            cordoned: false,
            capabilities: crate::meat::cluster_state::NodeCapabilities::container_runtime(),
            app_replicas: Default::default(),
            uptime_secs: 86400,
            cached_images: HashSet::new(),
        }
    }

    fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn filters_out_nodes_without_capacity() {
        let mut cluster = ClusterStateCache::new();
        cluster.set_node(node_state("big", 2000, 4096, BTreeMap::new(), true));
        cluster.set_node(node_state("small", 100, 256, BTreeMap::new(), true));

        let result = filter_nodes(
            &WorkloadRequirements {
                resources: Resources::new(500, 1024, 0),
                labels: BTreeMap::new(),
                requires_egress: false,
                requires_dns: false,
                host_binaries: Vec::new(),
                requires_containers: false,
                secret_providers: Default::default(),
                runtime_knobs: Default::default(),
                requires_shared_network: false,
                requires_writer_lease: false,
                host_port: None,
                requires_volume_snapshots: false,
            },
            &cluster,
        );

        assert_eq!(result.len(), 1);
        assert_eq!(result[0], NodeId::new("big"));
    }

    #[test]
    fn filters_out_nodes_missing_required_labels() {
        let mut cluster = ClusterStateCache::new();
        cluster.set_node(node_state(
            "east",
            2000,
            4096,
            labels(&[("zone", "us-east")]),
            true,
        ));
        cluster.set_node(node_state(
            "west",
            2000,
            4096,
            labels(&[("zone", "us-west")]),
            true,
        ));

        let required = labels(&[("zone", "us-east")]);
        let result = filter_nodes(
            &WorkloadRequirements {
                resources: Resources::new(100, 100, 0),
                labels: required.clone(),
                requires_egress: false,
                requires_dns: false,
                host_binaries: Vec::new(),
                requires_containers: false,
                secret_providers: Default::default(),
                runtime_knobs: Default::default(),
                requires_shared_network: false,
                requires_writer_lease: false,
                host_port: None,
                requires_volume_snapshots: false,
            },
            &cluster,
        );

        assert_eq!(result.len(), 1);
        assert_eq!(result[0], NodeId::new("east"));
    }

    #[test]
    fn filters_out_non_ready_nodes() {
        let mut cluster = ClusterStateCache::new();
        cluster.set_node(node_state("ready", 2000, 4096, BTreeMap::new(), true));
        cluster.set_node(node_state("not-ready", 2000, 4096, BTreeMap::new(), false));

        let result = filter_nodes(
            &WorkloadRequirements {
                resources: Resources::new(100, 100, 0),
                labels: BTreeMap::new(),
                requires_egress: false,
                requires_dns: false,
                host_binaries: Vec::new(),
                requires_containers: false,
                secret_providers: Default::default(),
                runtime_knobs: Default::default(),
                requires_shared_network: false,
                requires_writer_lease: false,
                host_port: None,
                requires_volume_snapshots: false,
            },
            &cluster,
        );

        assert_eq!(result.len(), 1);
        assert_eq!(result[0], NodeId::new("ready"));
    }

    #[test]
    fn returns_all_eligible_nodes() {
        let mut cluster = ClusterStateCache::new();
        for i in 0..5 {
            cluster.set_node(node_state(
                &format!("n{i}"),
                2000,
                4096,
                BTreeMap::new(),
                true,
            ));
        }

        let result = filter_nodes(
            &WorkloadRequirements {
                resources: Resources::new(100, 100, 0),
                labels: BTreeMap::new(),
                requires_egress: false,
                requires_dns: false,
                host_binaries: Vec::new(),
                requires_containers: false,
                secret_providers: Default::default(),
                runtime_knobs: Default::default(),
                requires_shared_network: false,
                requires_writer_lease: false,
                host_port: None,
                requires_volume_snapshots: false,
            },
            &cluster,
        );
        assert_eq!(result.len(), 5);
    }

    #[test]
    fn dns_enabled_placement_requires_ready_workload_reachable_resolver() {
        let mut cluster = ClusterStateCache::new();
        let mut capable = node_state("dns-ready", 2000, 4096, BTreeMap::new(), true);
        capable.capabilities.dns = crate::onion::dns::DnsCapability {
            enabled: true,
            ready: true,
            ipv4: true,
            ipv6: false,
            workload_reachable: true,
        };
        cluster.set_node(capable);

        let mut unready = node_state("dns-unready", 2000, 4096, BTreeMap::new(), true);
        unready.capabilities.dns = crate::onion::dns::DnsCapability {
            enabled: true,
            ready: false,
            ipv4: true,
            ipv6: false,
            workload_reachable: true,
        };
        cluster.set_node(unready);

        let result = filter_nodes(
            &WorkloadRequirements {
                resources: Resources::new(100, 100, 0),
                labels: BTreeMap::new(),
                requires_egress: false,
                requires_dns: true,
                host_binaries: Vec::new(),
                requires_containers: false,
                secret_providers: Default::default(),
                runtime_knobs: Default::default(),
                requires_shared_network: false,
                requires_writer_lease: false,
                host_port: None,
                requires_volume_snapshots: false,
            },
            &cluster,
        );
        assert_eq!(result, vec![NodeId::new("dns-ready")]);
    }

    fn two_ready_nodes() -> ClusterStateCache {
        let mut cluster = ClusterStateCache::new();
        cluster.set_node(node_state("n1", 2000, 4096, BTreeMap::new(), true));
        cluster.set_node(node_state("n2", 2000, 4096, BTreeMap::new(), true));
        cluster
    }

    fn small_workload() -> WorkloadRequirements {
        WorkloadRequirements {
            resources: Resources::new(100, 100, 0),
            ..Default::default()
        }
    }

    /// #2106: whatever the reason, the scheduler puts nothing new on a
    /// cordoned node, and when it's the only node, says every node is
    /// cordoned.
    #[test]
    fn scheduler_places_nothing_on_a_node_cordoned_for_any_reason() {
        use crate::cluster::cordon::{CordonReason, Cordons};

        for reason in CordonReason::ALL {
            let mut cluster = two_ready_nodes();
            let mut cordons = Cordons::default();
            cordons.set("n1", reason, "someone", 1);
            apply_cordons(&mut cluster, &cordons);

            assert_eq!(
                filter_nodes(&small_workload(), &cluster),
                vec![NodeId::new("n2")],
                "{reason}"
            );

            let mut alone = ClusterStateCache::new();
            alone.set_node(node_state("n1", 2000, 4096, BTreeMap::new(), true));
            apply_cordons(&mut alone, &cordons);
            assert!(filter_nodes(&small_workload(), &alone).is_empty());
            assert_eq!(
                unplaced_reason(&small_workload(), &alone),
                UnplacedReason::EveryNodeCordoned,
                "{reason}"
            );
        }
    }

    /// With every node cordoned, the reason says so rather than "no node is
    /// ready"; with one uncordoned node that isn't ready, it's still "no
    /// node is ready".
    #[test]
    fn the_unplaced_reason_says_when_every_node_is_cordoned() {
        use crate::cluster::cordon::{CordonReason, Cordons};

        let mut cluster = two_ready_nodes();
        let mut cordons = Cordons::default();
        cordons.set("n1", CordonReason::Operator, "alice", 1);
        cordons.set("n2", CordonReason::OsRollout, "OS rollout os-1", 1);
        apply_cordons(&mut cluster, &cordons);
        let reason = unplaced_reason(&small_workload(), &cluster);
        assert_eq!(reason, UnplacedReason::EveryNodeCordoned);
        assert_eq!(
            reason.to_string(),
            "every node is cordoned; relish nodes says why"
        );

        cluster.set_node(node_state("n3", 2000, 4096, BTreeMap::new(), false));
        assert_eq!(
            unplaced_reason(&small_workload(), &cluster),
            UnplacedReason::NoReadyNode
        );
    }

    /// A cordon keeps new work off; only a reason that moves work (the OS
    /// rollout's and the node-drain fault's) also marks the node not ready,
    /// which moves what it runs.
    #[test]
    fn only_a_cordon_that_moves_work_marks_the_node_not_ready() {
        use crate::cluster::cordon::{CordonReason, Cordons};

        for reason in CordonReason::ALL {
            let mut cluster = two_ready_nodes();
            let mut cordons = Cordons::default();
            cordons.set("n1", reason, "someone", 1);
            apply_cordons(&mut cluster, &cordons);

            let n1 = cluster.get_node(&NodeId::new("n1")).unwrap();
            assert!(n1.cordoned, "{reason}");
            assert_eq!(n1.ready, !reason.moves_work(), "{reason}");
            let n2 = cluster.get_node(&NodeId::new("n2")).unwrap();
            assert!(n2.ready && !n2.cordoned);
        }
    }

    /// A cordoned node still runs what it can: `node_can_run`, which says
    /// whether existing work stays, ignores the cordon.
    #[test]
    fn a_cordoned_node_can_still_run_what_it_holds() {
        use crate::cluster::cordon::{CordonReason, Cordons};

        let mut cluster = two_ready_nodes();
        let mut cordons = Cordons::default();
        cordons.set("n1", CordonReason::Operator, "alice", 1);
        apply_cordons(&mut cluster, &cordons);

        let n1 = cluster.get_node(&NodeId::new("n1")).unwrap();
        assert!(node_can_run(n1, &small_workload()));
        assert!(!passes_filter(&small_workload(), n1, None));
    }

    fn running(name: &str, enabled: bool, allowed: &[&str]) -> SchedulerNodeState {
        let mut node = node_state(name, 2000, 4096, BTreeMap::new(), true);
        node.capabilities.process = crate::meat::cluster_state::ProcessWorkloadCapability {
            enabled,
            allowed_binaries: allowed.iter().map(PathBuf::from).collect(),
        };
        node
    }

    /// #1123: an app whose env names a secret provider lands only on nodes
    /// that run that provider; an app without one lands anywhere.
    #[test]
    fn an_app_naming_a_secret_provider_skips_nodes_without_it() {
        let provider = |name: &str| {
            crate::sesame::secret_provider::ProviderName::try_from(name.to_string()).unwrap()
        };
        let mut cluster = ClusterStateCache::new();
        let mut vault = node_state("vault", 2000, 4096, BTreeMap::new(), true);
        vault.capabilities.secret_providers = [provider("vault")].into();
        cluster.set_node(vault);
        let mut aws = node_state("aws", 2000, 4096, BTreeMap::new(), true);
        aws.capabilities.secret_providers = [provider("aws")].into();
        cluster.set_node(aws);
        cluster.set_node(node_state("plain", 2000, 4096, BTreeMap::new(), true));

        let spec: AppSpec = toml::from_str(
            "image = \"api:1\"\n[env]\nDB_PASSWORD = \"PROVIDER[vault:secret/db]\"\nMODE = \"x\"\n",
        )
        .unwrap();
        let requirements = WorkloadRequirements::for_app(&spec, false);
        assert_eq!(
            filter_nodes(&requirements, &cluster),
            vec![NodeId::new("vault")]
        );

        let mut cluster_without = ClusterStateCache::new();
        cluster_without.set_node(node_state("plain", 2000, 4096, BTreeMap::new(), true));
        assert_eq!(
            unplaced_reason(&requirements, &cluster_without),
            UnplacedReason::NoCapableNode
        );

        let plain: AppSpec = toml::from_str("image = \"api:1\"\n").unwrap();
        let anywhere = filter_nodes(&WorkloadRequirements::for_app(&plain, false), &cluster);
        assert_eq!(anywhere.len(), 3);

        // #1498: an init container's own env names a provider the same way.
        let init: AppSpec = toml::from_str(
            "image = \"api:1\"\n[[init]]\ncommand = [\"migrate\"]\n\
             env = { DB_PASSWORD = \"PROVIDER[aws:secret/db]\" }\n",
        )
        .unwrap();
        assert_eq!(
            filter_nodes(&WorkloadRequirements::for_app(&init, false), &cluster),
            vec![NodeId::new("aws")]
        );
    }

    /// #1122: an app that asks for runtime knobs lands only on a node whose
    /// advertised `[runtime]` allowlist admits every one of them. A node
    /// whose runtime can't apply knobs advertises an empty allowlist.
    #[test]
    fn an_app_with_runtime_knobs_lands_only_where_the_node_allows_them() {
        let allowing = |toml_source: &str| {
            crate::config::NodeConfig::parse(toml_source)
                .unwrap()
                .runtime
                .knob_allowlist()
        };
        let mut cluster = ClusterStateCache::new();
        let mut fuse = node_state("fuse", 2000, 4096, BTreeMap::new(), true);
        fuse.capabilities.runtime_knobs = allowing(
            "[runtime]\nallowed_capabilities = [\"SYS_ADMIN\"]\nallowed_devices = [\"/dev/fuse\"]\n",
        );
        cluster.set_node(fuse);
        let mut network = node_state("network", 2000, 4096, BTreeMap::new(), true);
        network.capabilities.runtime_knobs = allowing(
            "[runtime]\nallowed_capabilities = [\"IPC_OWNER\"]\nallowed_sysctls = [\"net.*\"]\n",
        );
        cluster.set_node(network);
        cluster.set_node(node_state("plain", 2000, 4096, BTreeMap::new(), true));

        let tuned: AppSpec = toml::from_str(
            "image = \"lb:1\"\n[runtime]\ncapabilities = [\"IPC_OWNER\"]\n\
             sysctls = { \"net.core.somaxconn\" = \"4096\" }\n",
        )
        .unwrap();
        assert_eq!(
            filter_nodes(&WorkloadRequirements::for_app(&tuned, false), &cluster),
            vec![NodeId::new("network")]
        );

        // Each knob must be allowed: SYS_ADMIN alone isn't enough for fuse
        // plus a sysctl the fuse node doesn't list.
        let mixed: AppSpec = toml::from_str(
            "image = \"fs:1\"\n[runtime]\ncapabilities = [\"SYS_ADMIN\"]\n\
             devices = [{ path = \"/dev/fuse\" }]\nsysctls = { \"net.core.somaxconn\" = \"1\" }\n",
        )
        .unwrap();
        let requirements = WorkloadRequirements::for_app(&mixed, false);
        assert!(filter_nodes(&requirements, &cluster).is_empty());
        assert_eq!(
            unplaced_reason(&requirements, &cluster),
            UnplacedReason::NoCapableNode
        );

        let plain: AppSpec = toml::from_str("image = \"api:1\"\n[runtime]\n").unwrap();
        assert_eq!(
            filter_nodes(&WorkloadRequirements::for_app(&plain, false), &cluster).len(),
            3
        );
    }

    /// #702: nodes with different `[process_workloads]` policies. An exec
    /// app lands only where the node will start it; anywhere else the node
    /// refuses it and the placement used to hold there for good.
    #[test]
    fn exec_app_skips_a_node_whose_allowlist_lacks_its_binary() {
        let mut cluster = ClusterStateCache::new();
        cluster.set_node(running("python", true, &["/usr/bin/python3"]));
        cluster.set_node(running("ruby", true, &["/usr/bin/ruby"]));
        cluster.set_node(running("isolated", false, &["/usr/bin/python3"]));
        cluster.set_node(running("shell", true, &["/bin/sh"]));
        let spec: AppSpec = toml::from_str(r#"exec = "/usr/bin/python3""#).unwrap();

        let result = filter_nodes(&WorkloadRequirements::for_app(&spec, false), &cluster);

        assert_eq!(result, vec![NodeId::new("python")]);

        // A script runs the interpreter, so only `/bin/sh` admits it.
        let script: AppSpec = toml::from_str(r#"script = "echo hi""#).unwrap();
        let result = filter_nodes(&WorkloadRequirements::for_app(&script, false), &cluster);
        assert_eq!(result, vec![NodeId::new("shell")]);

        // A container runs anywhere, whatever the allowlist says.
        let container: AppSpec = toml::from_str(r#"image = "web:1""#).unwrap();
        let result = filter_nodes(&WorkloadRequirements::for_app(&container, false), &cluster);
        assert_eq!(result.len(), 4);
    }

    /// #935: a host app's image-less init container runs its command on the
    /// host, so the app lands only where the node allows that binary too,
    /// or the node would refuse it after placement.
    #[test]
    fn a_host_apps_init_binary_must_be_allowlisted_for_placement() {
        let mut cluster = ClusterStateCache::new();
        cluster.set_node(running("app-only", true, &["/usr/bin/python3"]));
        cluster.set_node(running(
            "both",
            true,
            &["/usr/bin/python3", "/usr/bin/migrate"],
        ));
        let spec: AppSpec = toml::from_str(
            "exec = \"/usr/bin/python3\"\n[[init]]\ncommand = [\"/usr/bin/migrate\"]",
        )
        .unwrap();

        let result = filter_nodes(&WorkloadRequirements::for_app(&spec, false), &cluster);

        assert_eq!(result, vec![NodeId::new("both")]);
    }

    #[test]
    fn an_empty_cluster_says_no_node_is_ready() {
        let mut cluster = ClusterStateCache::new();
        cluster.set_node(node_state("down", 2000, 4096, BTreeMap::new(), false));
        let needs = WorkloadRequirements::default();

        assert_eq!(
            unplaced_reason(&needs, &cluster),
            UnplacedReason::NoReadyNode
        );
    }

    /// #2114: an app with a standby is placed only where its volumes can be
    /// snapshotted, sent and received: a node with Btrfs volumes.
    #[test]
    fn a_standby_app_goes_only_where_volumes_take_consistent_cuts() {
        let mut cluster = two_ready_nodes();
        let mut btrfs = node_state("n2", 2000, 4096, BTreeMap::new(), true);
        btrfs.capabilities.volume_snapshots = true;
        // It can fence the app's writer (#3284): only Btrfs is in question.
        btrfs.capabilities.writer_lease = true;
        cluster.set_node(btrfs);
        let spec: AppSpec = toml::from_str(
            "image = 'postgres:17'\n[[volumes]]\npath = '/data'\n[standby]\nmax_loss = '5m'\n",
        )
        .unwrap();
        let needs = WorkloadRequirements::for_app(&spec, false);
        assert!(needs.requires_volume_snapshots);
        assert_eq!(filter_nodes(&needs, &cluster), vec![NodeId::new("n2")]);
        let mut fenced = node_state("n2", 2000, 4096, BTreeMap::new(), true);
        fenced.capabilities.writer_lease = true;
        cluster.set_node(fenced);
        assert_eq!(
            unplaced_reason(&needs, &cluster),
            UnplacedReason::NoVolumeSnapshots
        );
        assert!(
            UnplacedReason::NoVolumeSnapshots
                .to_string()
                .contains("Btrfs")
        );
        assert!(!UnplacedReason::NoCapableNode.to_string().contains("Btrfs"));
        let node = cluster.get_node(&NodeId::new("n2")).unwrap();
        assert_eq!(
            node_refusal(&needs, &cluster, node),
            Some(NodeRefusal::NoVolumeSnapshots)
        );
    }

    #[test]
    fn the_reason_names_the_first_constraint_no_node_meets() {
        let mut cluster = ClusterStateCache::new();
        cluster.set_node(running("ruby", true, &["/usr/bin/ruby"]));
        let mut needs = WorkloadRequirements {
            labels: labels(&[("zone", "east")]),
            host_binaries: vec![PathBuf::from("/usr/bin/python3")],
            resources: Resources::new(9000, 0, 0),
            ..Default::default()
        };
        assert_eq!(
            unplaced_reason(&needs, &cluster),
            UnplacedReason::NoLabelMatch
        );

        needs.labels.clear();
        assert_eq!(
            unplaced_reason(&needs, &cluster),
            UnplacedReason::NoCapableNode
        );

        needs.host_binaries.clear();
        assert_eq!(unplaced_reason(&needs, &cluster), UnplacedReason::NoRoom);
        assert!(filter_nodes(&needs, &cluster).is_empty());
    }

    /// #1120: an app with a sidecar lands only on a node whose runtime can
    /// share a network namespace (rootful runc), and its sidecars' requests
    /// count towards the room it needs.
    #[test]
    fn an_app_with_a_sidecar_needs_a_shared_network_and_room_for_both() {
        let mut cluster = ClusterStateCache::new();
        let mut runc = node_state("runc", 1000, 4096, BTreeMap::new(), true);
        runc.capabilities.shared_network = true;
        cluster.set_node(runc);
        cluster.set_node(node_state("apple", 4000, 8192, BTreeMap::new(), true));

        let spec: AppSpec = toml::from_str(
            "image = \"api:1\"\ncpu = \"600m\"\n[[sidecar]]\nname = \"proxy\"\ncpu = \"300m\"\n",
        )
        .unwrap();
        let requirements = WorkloadRequirements::for_app(&spec, false);
        assert!(requirements.requires_shared_network);
        assert_eq!(requirements.resources.cpu_millicores, 900);
        assert_eq!(
            filter_nodes(&requirements, &cluster),
            vec![NodeId::new("runc")]
        );

        // Room for the app alone isn't room for the app and its sidecar.
        let bigger: AppSpec = toml::from_str(
            "image = \"api:1\"\ncpu = \"600m\"\n[[sidecar]]\nname = \"proxy\"\ncpu = \"500m\"\n",
        )
        .unwrap();
        assert_eq!(
            unplaced_reason(&WorkloadRequirements::for_app(&bigger, false), &cluster),
            UnplacedReason::NoRoom
        );

        let mut without = ClusterStateCache::new();
        without.set_node(node_state("apple", 4000, 8192, BTreeMap::new(), true));
        assert_eq!(
            unplaced_reason(&requirements, &without),
            UnplacedReason::NoCapableNode
        );
    }

    /// #3284: an app with a standby lands only on a node that enforces its
    /// writer lease when the workload owner dies; with none, the scheduler
    /// and a move's target check both say why, by name.
    #[test]
    fn an_app_with_a_standby_goes_only_where_its_writer_lease_is_enforced() {
        let mut cluster = ClusterStateCache::new();
        let mut rootful = node_state("rootful", 1000, 4096, BTreeMap::new(), true);
        rootful.capabilities.writer_lease = true;
        cluster.set_node(rootful);
        let rootless = node_state("rootless", 4000, 8192, BTreeMap::new(), true);
        cluster.set_node(rootless.clone());

        let requirements = WorkloadRequirements {
            requires_writer_lease: true,
            ..WorkloadRequirements::default()
        };
        assert_eq!(
            filter_nodes(&requirements, &cluster),
            vec![NodeId::new("rootful")]
        );
        assert_eq!(
            node_refusal(&requirements, &cluster, &rootless),
            Some(NodeRefusal::NoWriterLease)
        );
        assert!(
            NodeRefusal::NoWriterLease
                .to_string()
                .contains("rootless runc"),
        );

        let mut without = ClusterStateCache::new();
        without.set_node(rootless);
        assert_eq!(
            unplaced_reason(&requirements, &without),
            UnplacedReason::NoWriterLease
        );
        assert!(
            UnplacedReason::NoWriterLease
                .to_string()
                .contains("standby")
        );

        // An app with no standby asks nothing of the node.
        assert_eq!(
            filter_nodes(&WorkloadRequirements::default(), &without),
            vec![NodeId::new("rootless")]
        );
    }

    /// #3284 review: a rootful node that's merely not ready doesn't turn
    /// "no node can fence it" into a vaguer reason: with only rootless
    /// nodes ready, the reason is still the writer lease.
    #[test]
    fn a_not_ready_rootful_node_leaves_the_reason_with_the_writer_lease() {
        let mut cluster = ClusterStateCache::new();
        let mut rootful = node_state("rootful", 4000, 8192, BTreeMap::new(), false);
        rootful.capabilities.writer_lease = true;
        cluster.set_node(rootful);
        cluster.set_node(node_state("rootless", 4000, 8192, BTreeMap::new(), true));
        let requirements = WorkloadRequirements {
            requires_writer_lease: true,
            ..WorkloadRequirements::default()
        };
        assert_eq!(
            unplaced_reason(&requirements, &cluster),
            UnplacedReason::NoWriterLease
        );
    }

    /// #1120: a provider named only in a sidecar's env is still one the
    /// node must run.
    #[test]
    fn a_secret_provider_named_by_a_sidecar_is_required_too() {
        let spec: AppSpec = toml::from_str(
            "image = \"api:1\"\n[[sidecar]]\nname = \"p\"\nenv = { T = \"PROVIDER[vault:x]\" }\n",
        )
        .unwrap();
        let requirements = WorkloadRequirements::for_app(&spec, false);
        assert_eq!(requirements.secret_providers.len(), 1);
    }

    /// `node` on `--runtime process`: no container runtime.
    fn process_only(mut node: SchedulerNodeState) -> SchedulerNodeState {
        node.capabilities.containers = false;
        node
    }

    /// #914: an app that names an image needs a container runtime, and a
    /// node on `--runtime process` refuses it. Placement keeps it off such a
    /// node, so it lands where it can run instead of failing after placement.
    #[test]
    fn image_app_skips_a_node_without_a_container_runtime() {
        let mut cluster = ClusterStateCache::new();
        cluster.set_node(running("runc", true, &["/bin/sh"]));
        cluster.set_node(process_only(running("process", true, &["/bin/sh"])));

        let image: AppSpec = toml::from_str(r#"image = "web:1""#).unwrap();
        let result = filter_nodes(&WorkloadRequirements::for_app(&image, false), &cluster);
        assert_eq!(result, vec![NodeId::new("runc")]);

        // So is an init container's own image, even before an exec app.
        let init: AppSpec = toml::from_str(
            "exec = \"/bin/sh\"\n[[init]]\nimage = \"migrate:2\"\ncommand = [\"migrate\"]",
        )
        .unwrap();
        let result = filter_nodes(&WorkloadRequirements::for_app(&init, false), &cluster);
        assert_eq!(result, vec![NodeId::new("runc")]);

        // A host workload runs on either.
        let script: AppSpec = toml::from_str(r#"script = "echo hi""#).unwrap();
        let mut result = filter_nodes(&WorkloadRequirements::for_app(&script, false), &cluster);
        result.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(result, vec![NodeId::new("process"), NodeId::new("runc")]);
    }

    #[test]
    fn an_image_app_with_only_process_nodes_is_unplaced_for_want_of_a_container_runtime() {
        let mut cluster = ClusterStateCache::new();
        cluster.set_node(process_only(running("process", true, &["/bin/sh"])));
        let image: AppSpec = toml::from_str(r#"image = "web:1""#).unwrap();

        let reason = unplaced_reason(&WorkloadRequirements::for_app(&image, false), &cluster);

        assert_eq!(reason, UnplacedReason::NoContainerRuntime);
        assert_eq!(
            reason.to_string(),
            "no ready node has a container runtime to run its image"
        );
    }

    /// #1121: a host app's pre-stop command runs on the host, so placement
    /// needs a node that allows its program too. A container's runs in its
    /// image and asks nothing of the node.
    #[test]
    fn a_host_apps_pre_stop_program_is_a_host_binary_it_needs() {
        let host: AppSpec =
            toml::from_str("exec = \"/bin/sleep\"\npre_stop = [\"/bin/echo\", \"bye\"]").unwrap();
        assert_eq!(
            WorkloadRequirements::for_app(&host, false).host_binaries,
            vec![PathBuf::from("/bin/sleep"), PathBuf::from("/bin/echo")]
        );
        let container: AppSpec =
            toml::from_str("image = \"web:1\"\npre_stop = [\"/bin/echo\"]").unwrap();
        assert!(
            WorkloadRequirements::for_app(&container, false)
                .host_binaries
                .is_empty()
        );
    }

    /// #634: a host app's exec health check runs on the host too, so
    /// placement needs a node that allows its program. A container's runs in
    /// its image, and an http check runs nothing.
    #[test]
    fn a_host_apps_exec_health_check_is_a_host_binary_it_needs() {
        let host: AppSpec = toml::from_str(
            "exec = \"/bin/sleep\"\n[health]\nprotocol = \"exec\"\ncommand = [\"/bin/test\", \"-e\", \"/tmp/up\"]",
        )
        .unwrap();
        assert_eq!(
            WorkloadRequirements::for_app(&host, false).host_binaries,
            vec![PathBuf::from("/bin/sleep"), PathBuf::from("/bin/test")]
        );
        let container: AppSpec = toml::from_str(
            "image = \"postgres:17\"\n[health]\nprotocol = \"exec\"\ncommand = [\"pg_isready\"]",
        )
        .unwrap();
        assert!(
            WorkloadRequirements::for_app(&container, false)
                .host_binaries
                .is_empty()
        );
    }

    /// #2611: a host app listens on the node's own port, so a node already
    /// running one host app on a port takes no other instance that needs it:
    /// not another replica of the same app, not a different app. A host app
    /// on another port, and an image app on any, still fit there.
    #[test]
    fn a_node_running_a_host_app_on_a_port_takes_no_other_instance_on_it() {
        let mut cluster = ClusterStateCache::new();
        cluster.set_node(running("a", true, &["/bin/sh"]));
        cluster.set_node(running("b", true, &["/bin/sh"]));
        let queue: AppSpec = toml::from_str("script = \"redis\"\nport = 6379").unwrap();
        let queue_id = crate::meat::AppId::new("queue", "default");
        cluster.record_host_port(&queue_id, host_port(&queue));
        cluster.reserve(&NodeId::new("a"), &queue_id, &Resources::default());

        let same = WorkloadRequirements::for_app(&queue, false);
        assert_eq!(same.host_port, Some(6379));
        assert_eq!(filter_nodes(&same, &cluster), vec![NodeId::new("b")]);

        let rival: AppSpec = toml::from_str("exec = \"/bin/sh\"\nport = 6379").unwrap();
        assert_eq!(
            filter_nodes(&WorkloadRequirements::for_app(&rival, false), &cluster),
            vec![NodeId::new("b")]
        );

        let elsewhere: AppSpec = toml::from_str("script = \"redis\"\nport = 6380").unwrap();
        let mut both = filter_nodes(&WorkloadRequirements::for_app(&elsewhere, false), &cluster);
        both.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(both, vec![NodeId::new("a"), NodeId::new("b")]);

        // An image app's port is inside its container: the node publishes it
        // on a port of its own choosing, so it never holds 6379 on the host.
        let image: AppSpec = toml::from_str("image = \"redis:7\"\nport = 6379").unwrap();
        let image_needs = WorkloadRequirements::for_app(&image, false);
        assert_eq!(image_needs.host_port, None);
        let mut both = filter_nodes(&image_needs, &cluster);
        both.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(both, vec![NodeId::new("a"), NodeId::new("b")]);
    }

    /// #2611: with every node that could run it already holding its port,
    /// a host app is unplaced for that reason. A node with the port free
    /// but no room makes it `NoRoom`, the next constraint in order.
    #[test]
    fn a_host_app_whose_port_every_capable_node_holds_is_unplaced_for_it() {
        let mut cluster = ClusterStateCache::new();
        cluster.set_node(running("a", true, &["/bin/sh"]));
        let web: AppSpec = toml::from_str("script = \"serve\"\nport = 8080").unwrap();
        let web_id = crate::meat::AppId::new("web", "default");
        cluster.record_host_port(&web_id, host_port(&web));
        cluster.reserve(&NodeId::new("a"), &web_id, &Resources::default());
        let needs = WorkloadRequirements::for_app(&web, false);

        let reason = unplaced_reason(&needs, &cluster);
        assert_eq!(reason, UnplacedReason::HostPortTaken);
        assert_eq!(
            reason.to_string(),
            "every node that could run it already has its port taken"
        );

        let mut full = running("full", true, &["/bin/sh"]);
        full.allocated = full.allocatable;
        cluster.set_node(full);
        let mut needs_room = needs.clone();
        needs_room.resources = Resources::new(100, 0, 0);
        assert_eq!(
            unplaced_reason(&needs_room, &cluster),
            UnplacedReason::NoRoom
        );
    }

    /// #3099: a move's target is judged as the scheduler judges any node,
    /// and the refusal names the first constraint it fails.
    #[test]
    fn a_node_refusal_names_the_first_constraint_the_node_fails() {
        let mut cluster = ClusterStateCache::new();
        let mut node = node_state("b", 1000, 1024, labels(&[("zone", "west")]), true);
        cluster.set_node(node.clone());
        let mut needs = WorkloadRequirements {
            labels: labels(&[("zone", "east")]),
            resources: Resources::new(2000, 0, 0),
            ..Default::default()
        };
        assert_eq!(
            node_refusal(&needs, &cluster, &node),
            Some(NodeRefusal::MissingLabel("zone=east".into()))
        );
        needs.labels.clear();
        let refusal = node_refusal(&needs, &cluster, &node).unwrap();
        assert!(matches!(refusal, NodeRefusal::NoRoom { .. }), "{refusal:?}");
        assert!(refusal.to_string().contains("cpu=2000m"), "{refusal}");
        needs.resources = Resources::new(500, 0, 0);
        assert_eq!(node_refusal(&needs, &cluster, &node), None);

        node.cordoned = true;
        assert_eq!(
            node_refusal(&needs, &cluster, &node),
            Some(NodeRefusal::Cordoned)
        );
        node.ready = false;
        assert_eq!(
            node_refusal(&needs, &cluster, &node),
            Some(NodeRefusal::NotReady)
        );
    }

    #[test]
    fn a_node_refusal_names_a_host_port_another_host_app_holds() {
        let mut cluster = ClusterStateCache::new();
        let node = running("a", true, &["/bin/sh"]);
        cluster.set_node(node.clone());
        let web: AppSpec = toml::from_str("script = \"serve\"\nport = 8080").unwrap();
        let rival_id = crate::meat::AppId::new("rival", "default");
        cluster.record_host_port(&rival_id, Some(8080));
        cluster.reserve(&NodeId::new("a"), &rival_id, &Resources::default());
        let needs = WorkloadRequirements::for_app(&web, false);
        let node = cluster.get_node(&NodeId::new("a")).unwrap();
        assert_eq!(
            node_refusal(&needs, &cluster, node),
            Some(NodeRefusal::HostPortTaken(8080))
        );
    }
}
