use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::bun::agent::{CouncilStatus, InstanceStatus, NodeStatus};
use crate::bun::capabilities::{ClusterCapabilityReport, CollectedNodeCapability};
use crate::bun::deploy_operations::{
    DeployOperationPhase, DeployOperationSnapshot, DeployTargetKind,
};
use crate::bun::diagnostics::{DiagnosticSource, LocalDiagnosticSnapshot};
use crate::bun::events::EventKind;
use crate::bun::summary::ClusterCapacity;
use crate::cluster::cordon::{CordonReason, NodeCordon};
use crate::cluster::drain::DrainStatus;
use crate::ketchup::types::{LogQueryResult, LogStream};
use crate::onion::types::ResolveResponse;
use crate::os::rollout::RolloutHold;
use crate::relish::RelishError;
use crate::relish::client::BunClient;
use crate::relish::council_view::CouncilNodeObservation;

use super::findings::CRASHLOOP_WINDOW_SECONDS;
use super::{
    AlertObservation, ApplicationEvidence, BackupObservation, BuildObservation,
    CertificateObservation, ClusterEvidence, CordonObservation, CouncilObservation,
    CpuThrottleObservation, DeployObservation, DiskObservation, Evidence, ExportHoldObservation,
    FaultObservation, GitOpsObservation, HealthObservation, ImageCollectionObservation,
    IsolationObservation, JobWaitObservation, LastSnapshotFailureObservation, LatencyObservation,
    LaunchFailureObservation, LogObservation, MislabelledHomeObservation, MoveFenceObservation,
    MoveTombstoneObservation, NodeGitOpsDifference, NodeGitOpsUnreadable, NodeIsolation,
    NodeObservation, NodeRestart, OrphanRefusalObservation, OrphanVolumeObservation,
    RegistryObservation, ReplicaObservation, RestartObservation, ServiceObservation,
    SidecarObservation, TokenObservation, WtfInputs,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const EVENT_LIMIT: usize = 1024;
const MAX_LOG_APPS: usize = 128;

struct NodeEndpoint {
    status: NodeStatus,
    client: Result<BunClient, String>,
}

struct NodeCollection {
    node_id: String,
    reachable: bool,
    diagnostics: Result<LocalDiagnosticSnapshot, String>,
    events: Result<Vec<crate::bun::events::ClusterEvent>, String>,
    deploys: Result<DeployOperationSnapshot, String>,
    alerts: Result<Vec<crate::mayo::alert::AlertStatus>, String>,
    faults: Result<Vec<crate::smoker::types::FaultSummary>, String>,
    instances: Result<Vec<InstanceStatus>, String>,
    version: Result<crate::relish::client::AgentVersion, String>,
    /// The node's own view of the council (#424).
    council: Result<CouncilStatus, String>,
    /// The node's managed volumes (#2121).
    volumes: Result<crate::bun::volume_retirement::NodeVolumes, String>,
}

struct LocalEvidenceSet {
    disks: Evidence<Vec<DiskObservation>>,
    export_holds: Evidence<Vec<ExportHoldObservation>>,
    image_collection: Evidence<Vec<ImageCollectionObservation>>,
    move_fence: Evidence<Vec<MoveFenceObservation>>,
    archiving_nodes: Evidence<Vec<String>>,
    cpu_throttling: Evidence<Vec<CpuThrottleObservation>>,
    latency: Evidence<Vec<LatencyObservation>>,
    certificates: Evidence<Vec<CertificateObservation>>,
}

struct EvidenceBuilder<T> {
    values: Vec<T>,
    errors: Vec<String>,
    unsupported: usize,
}

impl<T> Default for EvidenceBuilder<T> {
    fn default() -> Self {
        Self {
            values: Vec::new(),
            errors: Vec::new(),
            unsupported: 0,
        }
    }
}

impl<T> EvidenceBuilder<T> {
    fn unavailable(&mut self, reason: impl Into<String>) {
        self.errors.push(reason.into());
    }

    fn unsupported(&mut self, reason: impl Into<String>) {
        self.unsupported += 1;
        self.errors.push(reason.into());
    }

    fn finish(self, observed_at: u64) -> Evidence<Vec<T>> {
        if self.errors.is_empty() {
            Evidence::available(observed_at, self.values)
        } else if self.values.is_empty() && self.unsupported == self.errors.len() {
            Evidence::Unsupported {
                reason: self.errors.join("; "),
            }
        } else if self.values.is_empty() {
            Evidence::Unavailable {
                reason: self.errors.join("; "),
            }
        } else {
            Evidence::Degraded {
                observed_at,
                value: self.values,
                reason: self.errors.join("; "),
            }
        }
    }

    /// Finish an evidence set that carries an inherent, non-error limitation.
    ///
    /// A clean collection becomes `AvailableWithCaveat`, so the caveat surfaces
    /// without forcing a `Degraded` verdict. A genuine collection error still
    /// wins: the caveat is dropped and the real failure is reported.
    fn finish_with_caveat(self, observed_at: u64, caveat: &str) -> Evidence<Vec<T>> {
        if self.errors.is_empty() {
            return Evidence::available_with_caveat(observed_at, self.values, caveat);
        }
        self.finish(observed_at)
    }
}

/// Check the entry agent answers, keeping the endpoint and the cause when it
/// doesn't.
async fn entry_health(client: &BunClient) -> Result<(), RelishError> {
    let unreachable = |cause| RelishError::AgentUnreachable {
        endpoint: client.base_url().to_string(),
        cause,
    };
    match tokio::time::timeout(REQUEST_TIMEOUT, client.health()).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error @ RelishError::AgentUnreachable { .. })) => Err(error),
        Ok(Err(error)) => Err(unreachable(crate::relish::UnreachableCause::Other(
            error.to_string(),
        ))),
        Err(_) => Err(unreachable(crate::relish::UnreachableCause::TimedOut)),
    }
}

/// Collect an authenticated, bounded cluster evidence snapshot.
///
/// Failure of one node or subsystem becomes typed evidence. The function only
/// returns an error when the entry Bun agent itself cannot be reached.
pub async fn collect(client: &BunClient, app: Option<&str>) -> Result<WtfInputs, RelishError> {
    collect_with_latency(client, app)
        .await
        .map(|(inputs, _)| inputs)
}

/// [`collect`], plus each instance's stored latency histogram from the
/// same per-node diagnostics, for [`super::check_latency`] (#2849).
pub async fn collect_with_latency(
    client: &BunClient,
    app: Option<&str>,
) -> Result<(WtfInputs, Evidence<Vec<LatencyObservation>>), RelishError> {
    entry_health(client).await?;

    let (nodes_result, capabilities_result) = tokio::join!(
        bounded("cluster nodes", client.nodes()),
        bounded("cluster capabilities", client.cluster_capabilities()),
    );
    let capabilities = capabilities_result.as_ref().ok();
    let (cluster_name, capability_cluster_enabled, local_node_id) =
        capability_identity(capabilities);

    let (membership, endpoints) = match nodes_result {
        Ok(nodes) if !nodes.is_empty() => {
            let endpoints = nodes
                .iter()
                .cloned()
                .map(|status| NodeEndpoint {
                    client: node_client(client, &status),
                    status,
                })
                .collect::<Vec<_>>();
            (Some(nodes), endpoints)
        }
        Ok(_) => {
            let status = NodeStatus {
                unreachable_since_unix_ms: None,
                labels_unheard: false,
                node_id: local_node_id,
                address: client.base_url().to_string(),
                api_address: None,
                state: "alive".to_string(),
                incarnation: 0,
                is_council: false,
                is_leader: false,
                labels: BTreeMap::new(),
            };
            (
                Some(Vec::new()),
                vec![NodeEndpoint {
                    status,
                    client: Ok(client.clone()),
                }],
            )
        }
        Err(_error) => {
            let status = NodeStatus {
                unreachable_since_unix_ms: None,
                labels_unheard: false,
                node_id: local_node_id,
                address: client.base_url().to_string(),
                api_address: None,
                state: "alive".to_string(),
                incarnation: 0,
                is_council: false,
                is_leader: false,
                labels: BTreeMap::new(),
            };
            (
                None,
                vec![NodeEndpoint {
                    status,
                    client: Ok(client.clone()),
                }],
            )
        }
    };
    // A failed capability request must not silently turn an observed cluster
    // into standalone mode and suppress its council checks.
    let cluster_enabled = capability_cluster_enabled
        || membership
            .as_deref()
            .is_some_and(|membership| !membership.is_empty());

    let collected = futures_util::future::join_all(endpoints.iter().map(collect_node)).await;
    let collected_at = unix_seconds();
    let nodes = collect_node_evidence(membership.as_deref(), &endpoints, &collected, collected_at);
    let builds = collect_builds(&collected, collected_at);

    let leader_client = leader_client(client, &endpoints, cluster_enabled);
    let control_client = leader_client.as_ref().unwrap_or(client);
    let (council_result, desired_result, services_result) = tokio::join!(
        bounded("council status", control_client.council()),
        async {
            match leader_client.as_ref() {
                Some(leader) => bounded("desired apps", leader.desired_apps()).await,
                None if !cluster_enabled => bounded("desired apps", client.desired_apps()).await,
                None => Err("cluster has no reachable observed leader".to_string()),
            }
        },
        bounded("service resolution", client.resolve_all()),
    );

    let council =
        collect_council_evidence(cluster_enabled, &collected, council_result, collected_at);
    let restarts = collect_restarts(&collected, collected_at);
    let orphan_refusals = collect_orphan_refusals(&collected, collected_at);
    let last_snapshot_failures = collect_last_snapshot_failures(&collected, collected_at);
    let deploys = collect_deploys(&collected, collected_at);
    let isolation = collect_isolation(&desired_result, capabilities_result.as_ref(), collected_at);
    let orphan_volumes = collect_orphan_volumes(&desired_result, &collected, collected_at);
    let mislabelled_homes = read_mislabelled_homes(
        client,
        &desired_result,
        membership.as_deref(),
        app,
        collected_at,
    )
    .await;
    let replicas = collect_replicas(&desired_result, &collected, app, collected_at);
    let services = collect_services(desired_result, services_result, app, collected_at);
    let faults = collect_faults(&collected, collected_at);
    let alerts = collect_alerts(&collected, app, collected_at);
    let local = collect_local_diagnostics(&collected, collected_at);
    let registry = collect_registry(capabilities_result, collected_at);
    let tokens = if cluster_enabled {
        collect_tokens(
            bounded("token list", client.token_list()).await,
            collected_at,
        )
    } else {
        // Tokens live in the council; a standalone node has none.
        Evidence::available(collected_at, Vec::new())
    };
    let gitops = collect_gitops(&endpoints, collected_at).await;
    let acme = if cluster_enabled {
        match bounded("acme status", client.acme_status()).await {
            Ok(status) => acme_evidence(status, collected_at),
            Err(reason) => Evidence::Unavailable { reason },
        }
    } else {
        // ACME lives in the council; a standalone node has none.
        Evidence::available(collected_at, Default::default())
    };
    let addresses = if cluster_enabled {
        match bounded("failover addresses", client.addresses()).await {
            Ok(listing) => Evidence::available(collected_at, listing),
            Err(reason) => Evidence::Unavailable { reason },
        }
    } else {
        // Failover addresses live in the council; a standalone node has none.
        Evidence::available(collected_at, Default::default())
    };
    let policies = if cluster_enabled {
        match bounded("policy audit", client.policy_audit()).await {
            Ok(audit) => Evidence::available(collected_at, audit),
            Err(reason) => Evidence::Unavailable { reason },
        }
    } else {
        // Policies live in the council; a standalone node has none.
        Evidence::available(collected_at, Default::default())
    };
    // The leader works out which runs wait on withheld nodes when asked;
    // a follower forwards the read to it (#2763), so ask the entry node:
    // the node relay doesn't carry this cluster-wide read.
    let job_waits = collect_job_waits(
        bounded("job runs", client.job_summaries(false)).await,
        collected_at,
    );
    let cordons = if cluster_enabled {
        read_cordons(client, collected_at).await
    } else {
        // The cordon record lives in the council; a standalone node has none.
        Evidence::available(collected_at, Vec::new())
    };
    let resilience = if cluster_enabled {
        // The entry node forwards this to the leader, whose scheduler
        // works it out.
        collect_resilience(
            bounded("resilience assessment", client.resilience()).await,
            collected_at,
        )
    } else {
        // A standalone node has no other node to lose.
        Evidence::available(collected_at, Default::default())
    };
    // One read of the council's moves serves both the tombstones (#3189) and
    // the copies a move still owes a node.
    let moves_read = if cluster_enabled {
        bounded("moves", client.moves())
            .await
            .map(|listing| listing.moves)
    } else {
        // Moves live in the council; a standalone node has none.
        Ok(Vec::new())
    };
    let move_tombstones = collect_move_tombstones(&moves_read, &collected, collected_at);
    let moves = match moves_read {
        Ok(moves) => Evidence::available(collected_at, moves),
        Err(reason) => Evidence::Unavailable { reason },
    };
    let recent_logs = collect_logs(client, app, &restarts, collected_at).await;
    let backups = if cluster_enabled {
        collect_backups(&endpoints, &collected, collected_at)
    } else {
        // A standalone node has no council to back up.
        Evidence::available(collected_at, Vec::new())
    };

    let inputs = WtfInputs {
        cluster_name,
        collected_at,
        app: app.map(str::to_string),
        cluster: ClusterEvidence {
            nodes,
            builds,
            council,
            faults,
            disks: local.disks,
            export_holds: local.export_holds,
            image_collection: local.image_collection,
            orphan_volumes,
            move_tombstones,
            move_fence: local.move_fence,
            archiving_nodes: local.archiving_nodes,
            certificates: local.certificates,
            registry,
            tokens,
            isolation,
            gitops,
            acme,
            addresses,
            policies,
            backups,
            job_waits,
            cordons,
            resilience,
            moves,
        },
        applications: ApplicationEvidence {
            restarts,
            deploys,
            services,
            replicas,
            alerts,
            cpu_throttling: local.cpu_throttling,
            recent_logs,
            orphan_refusals,
            last_snapshot_failures,
            mislabelled_homes,
        },
    };
    Ok((inputs, local.latency))
}

async fn collect_node(endpoint: &NodeEndpoint) -> NodeCollection {
    let node_id = endpoint.status.node_id.clone();
    let client = match &endpoint.client {
        Ok(client) => client,
        Err(reason) => {
            return NodeCollection {
                node_id,
                reachable: false,
                diagnostics: Err(reason.clone()),
                events: Err(reason.clone()),
                deploys: Err(reason.clone()),
                alerts: Err(reason.clone()),
                faults: Err(reason.clone()),
                instances: Err(reason.clone()),
                version: Err(reason.clone()),
                council: Err(reason.clone()),
                volumes: Err(reason.clone()),
            };
        }
    };
    let (
        health,
        diagnostics,
        events,
        deploys,
        alerts,
        faults,
        instances,
        version,
        council,
        volumes,
    ) = tokio::join!(
        bounded("health", client.health()),
        bounded(
            "diagnostics",
            client.diagnostics(crate::bun::diagnostics::CPU_THROTTLE_WINDOW_SECONDS)
        ),
        bounded("events", client.node_events(EVENT_LIMIT)),
        bounded("deploy operations", client.deploy_operations()),
        bounded("alerts", client.alerts()),
        bounded("faults", client.list_faults()),
        bounded("instances", client.status()),
        bounded("version", client.version()),
        bounded("council", client.council()),
        bounded("volumes", client.volumes()),
    );
    NodeCollection {
        node_id,
        reachable: health.is_ok(),
        diagnostics,
        events,
        deploys,
        alerts,
        faults,
        instances,
        version,
        council,
        volumes,
    }
}

async fn bounded<T, F>(name: &str, future: F) -> Result<T, String>
where
    F: Future<Output = Result<T, RelishError>>,
{
    match tokio::time::timeout(REQUEST_TIMEOUT, future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(format!("{name}: {error}")),
        Err(_) => Err(format!(
            "{name}: timed out after {}s",
            REQUEST_TIMEOUT.as_secs()
        )),
    }
}

fn capability_identity(report: Option<&ClusterCapabilityReport>) -> (String, bool, String) {
    let evidence = report.and_then(|report| {
        report.nodes.iter().find_map(|node| match node {
            CollectedNodeCapability::Evidence { report, .. } => Some(report.as_ref()),
            CollectedNodeCapability::Unknown { .. } => None,
        })
    });
    evidence.map_or_else(
        || ("unknown".to_string(), false, "local".to_string()),
        |report| {
            (
                report.cluster_name.clone(),
                report.cluster,
                report.node_id.clone(),
            )
        },
    )
}

/// A client for one node's per-node reads, routed through the entry node.
///
/// The CLI often can't dial a node's advertised address: on a laptop the
/// guests sit behind Lima's user-mode network and only node 1's API is
/// forwarded to the host. The entry node can reach every peer, so every
/// per-node read goes through its relay, which carries the caller's own
/// credential. One path for every topology beats guessing which addresses
/// happen to be reachable.
pub(crate) fn node_client(entry: &BunClient, node: &NodeStatus) -> Result<BunClient, String> {
    entry
        .via_node(&node.node_id)
        .map_err(|error| error.to_string())
}

fn leader_client<'a>(
    entry: &'a BunClient,
    endpoints: &'a [NodeEndpoint],
    cluster_enabled: bool,
) -> Option<BunClient> {
    if !cluster_enabled {
        return Some(entry.clone());
    }
    endpoints
        .iter()
        .find(|endpoint| endpoint.status.is_leader)
        .and_then(|endpoint| endpoint.client.clone().ok())
}

fn collect_node_evidence(
    membership: Option<&[NodeStatus]>,
    endpoints: &[NodeEndpoint],
    collected: &[NodeCollection],
    observed_at: u64,
) -> Evidence<Vec<NodeObservation>> {
    let Some(membership) = membership else {
        return Evidence::Unavailable {
            reason: "cluster membership could not be collected".to_string(),
        };
    };
    if membership.is_empty() {
        return Evidence::available(
            observed_at,
            vec![NodeObservation {
                unreachable_since_unix_ms: None,
                node_id: endpoints[0].status.node_id.clone(),
                membership_state: "alive".to_string(),
                agent_reachable: collected[0].reachable,
            }],
        );
    }
    let health = collected
        .iter()
        .map(|node| (node.node_id.as_str(), node.reachable))
        .collect::<BTreeMap<_, _>>();
    Evidence::available(
        observed_at,
        membership
            .iter()
            .map(|node| NodeObservation {
                unreachable_since_unix_ms: node.unreachable_since_unix_ms,
                node_id: node.node_id.clone(),
                membership_state: node.state.clone(),
                agent_reachable: health.get(node.node_id.as_str()).copied().unwrap_or(false),
            })
            .collect(),
    )
}

/// Every node's managed volumes that no app claims (#2121). Without the
/// desired state, nothing says which volumes are claimed.
fn collect_orphan_volumes(
    desired: &Result<Vec<crate::bun::diagnostics::DesiredAppEvidence>, String>,
    collected: &[NodeCollection],
    observed_at: u64,
) -> Evidence<Vec<OrphanVolumeObservation>> {
    let desired = match desired {
        Ok(desired) => desired,
        Err(reason) => {
            return Evidence::Unavailable {
                reason: format!("desired apps: {reason}"),
            };
        }
    };
    let mut builder = EvidenceBuilder::default();
    for node in collected {
        match &node.volumes {
            Ok(volumes) => builder.values.extend(
                crate::relish::volumes_cmd::classify(vec![volumes.clone()], desired)
                    .into_iter()
                    .filter(|row| {
                        row.is_unclaimed()
                            || row.state == crate::relish::volumes_cmd::VolumeState::Owed
                    })
                    .map(|row| OrphanVolumeObservation {
                        node_id: row.node,
                        removing: row.state == crate::relish::volumes_cmd::VolumeState::Removing,
                        namespace: row.volume.namespace,
                        app: row.volume.app,
                        path: row.volume.path,
                        disk_bytes: row.volume.disk_bytes,
                        reason: row.reason,
                        owed_copy: row.volume.owed_copy,
                    }),
            ),
            Err(error) => builder.unavailable(format!("node {}: {error}", node.node_id)),
        }
    }
    builder.finish(observed_at)
}

/// Every node's move tombstones whose move didn't complete (#3189): the
/// council's record of the move says it was released or needs recovery.
/// Each says what kind of move set it aside, since a failover's or a
/// restore's may hold writes the new copy doesn't have.
///
/// A tombstone whose move the council no longer lists can't be judged from
/// here (only its node's ledger knows), so it isn't evidence. Nor is one
/// part-way through removal, which `volume-orphaned` reports.
fn collect_move_tombstones(
    moves: &Result<Vec<crate::moves::MoveRecord>, String>,
    collected: &[NodeCollection],
    observed_at: u64,
) -> Evidence<Vec<MoveTombstoneObservation>> {
    use crate::moves::tombstones::TombstoneName;
    let mut builder = EvidenceBuilder::default();
    let mut unjudged = Vec::new();
    for node in collected {
        let volumes = match &node.volumes {
            Ok(volumes) => volumes,
            Err(error) => {
                builder.unavailable(format!("node {}: {error}", node.node_id));
                continue;
            }
        };
        for volume in volumes.volumes.iter().filter(|volume| !volume.retiring) {
            let Some(name) = TombstoneName::parse(&volume.path) else {
                continue;
            };
            let moves = match moves {
                Ok(moves) => moves,
                Err(_) => {
                    unjudged.push(format!(
                        "{} of {}/{} on {}",
                        volume.path, volume.namespace, volume.app, volumes.node
                    ));
                    continue;
                }
            };
            // A data directory that came from another cluster can hold a
            // tombstone whose id is some other move's here.
            let record = moves.iter().find(|record| {
                record.id == name.id
                    && record.epoch == name.epoch
                    && record.source.0 == volumes.node
                    && record.replica.app.name == volume.app
                    && record.replica.app.namespace == volume.namespace
            });
            let Some(record) = record else {
                continue;
            };
            if !matches!(
                record.phase,
                crate::moves::MovePhase::Released | crate::moves::MovePhase::RecoveryRequired
            ) {
                continue;
            }
            // A failover's tombstone may hold writes the failover lost,
            // so it's one if either source says so. The node's ledger
            // (`volume.tombstone`, #3353) is the authority: it's what
            // makes the node keep the tombstone. But it's `None` until
            // the node has read its ledger, and a ledger entry written
            // without the flag reads as a move's, so the council's record
            // backs it up. Only the record tells a restore from a cold
            // move: the ledger files both under `Move`.
            let mode = match volume.tombstone {
                Some(crate::moves::tombstones::TombstoneOrigin::Failover) => {
                    crate::moves::MoveMode::Failover
                }
                Some(crate::moves::tombstones::TombstoneOrigin::Move) | None => record.mode,
            };
            builder.values.push(MoveTombstoneObservation {
                node_id: volumes.node.clone(),
                namespace: volume.namespace.clone(),
                app: volume.app.clone(),
                ordinal: record.replica.ordinal,
                path: volume.path.clone(),
                disk_bytes: volume.disk_bytes,
                move_id: record.id,
                phase: record.phase,
                target: record.target.0.clone(),
                mode,
                reason: record.reason.clone(),
            });
        }
    }
    if let (Err(reason), false) = (moves, unjudged.is_empty()) {
        return Evidence::Unavailable {
            reason: format!(
                "{reason}, so nothing says whether the move of {} completed",
                unjudged.join(", ")
            ),
        };
    }
    builder.values.sort_by(|left, right| {
        (&left.node_id, &left.namespace, &left.app, &left.path).cmp(&(
            &right.node_id,
            &right.namespace,
            &right.app,
            &right.path,
        ))
    });
    builder.finish(observed_at)
}

fn collect_builds(
    collected: &[NodeCollection],
    observed_at: u64,
) -> Evidence<Vec<BuildObservation>> {
    let mut builder = EvidenceBuilder::default();
    for node in collected {
        match &node.version {
            Ok(version) => builder.values.push(BuildObservation {
                node_id: node.node_id.clone(),
                version: version.version.clone(),
                commit: version.commit.clone(),
                binary_sha256: version.binary_sha256.clone(),
                os_version: version.os_version.clone(),
                os_update: version.os_update.clone(),
                runc_version: version.runc_version.clone(),
            }),
            Err(error) => builder.unavailable(format!("node {}: {error}", node.node_id)),
        }
    }
    builder.finish(observed_at)
}

fn collect_council_evidence(
    cluster_enabled: bool,
    collected: &[NodeCollection],
    council: Result<CouncilStatus, String>,
    observed_at: u64,
) -> Evidence<CouncilObservation> {
    if !cluster_enabled {
        return Evidence::available(
            observed_at,
            CouncilObservation {
                enabled: false,
                member_count: 0,
                reachable_members: 0,
                leader: None,
                missing_members: Vec::new(),
                nodes: Vec::new(),
            },
        );
    }
    let health = collected
        .iter()
        .map(|node| (node.node_id.as_str(), node.reachable))
        .collect::<BTreeMap<_, _>>();
    // Every node's own view: one node's answer can't show a split (#424).
    let nodes = collected
        .iter()
        .map(|node| match &node.council {
            Ok(status) => CouncilNodeObservation::answered(&node.node_id, status),
            Err(error) => CouncilNodeObservation::unanswered(&node.node_id, error.clone()),
        })
        .collect::<Vec<_>>();
    match council {
        Ok(council) if !council.members.is_empty() => {
            let missing_members = council
                .members
                .iter()
                .filter(|member| !health.get(member.name.as_str()).copied().unwrap_or(false))
                .map(|member| member.name.clone())
                .collect::<Vec<_>>();
            Evidence::available(
                observed_at,
                CouncilObservation {
                    enabled: true,
                    member_count: council.members.len(),
                    reachable_members: council.members.len() - missing_members.len(),
                    leader: council.leader,
                    missing_members,
                    nodes,
                },
            )
        }
        result => Evidence::Unavailable {
            // Gossip role flags can lag Raft membership changes. They cannot
            // establish the voter denominator for a quorum diagnosis.
            reason: result
                .err()
                .unwrap_or_else(|| "council endpoint returned no configured members".to_string()),
        },
    }
}

fn collect_restarts(
    collected: &[NodeCollection],
    observed_at: u64,
) -> Evidence<Vec<RestartObservation>> {
    let window_start = observed_at.saturating_sub(CRASHLOOP_WINDOW_SECONDS);
    let mut builder = EvidenceBuilder::default();
    for node in collected {
        match &node.events {
            Ok(events) => {
                if ring_may_miss_window(events, window_start) {
                    builder.unavailable(format!(
                        "node {} event ring reached its {}-entry response limit inside the {}-minute crash-loop window",
                        node.node_id,
                        EVENT_LIMIT,
                        CRASHLOOP_WINDOW_SECONDS / 60
                    ));
                }
                builder.values.extend(events.iter().filter_map(|event| {
                    if event.kind != EventKind::Restart {
                        return None;
                    }
                    Some(RestartObservation {
                        app: event.app.clone()?,
                        namespace: event
                            .namespace
                            .clone()
                            .unwrap_or_else(|| "default".to_string()),
                        instance: event.details.get("instance").cloned(),
                        timestamp: event.timestamp,
                        reason: event.message.clone(),
                    })
                }));
            }
            Err(error) => builder.unavailable(format!("node {}: {error}", node.node_id)),
        }
    }
    builder.finish_with_caveat(
        observed_at,
        "restart history is held in node-local, bounded, non-durable event rings",
    )
}

/// The orphaned host workloads each node refused to stop and that still
/// stand (#3102). Bun reports a refusal once per workload, so the event
/// stays the record until a later event on the same node names the
/// instance again: an `orphaned-workload` kill, or a `restart`, which means
/// its launch retired (someone killed the group by hand) and it started
/// again. Events are compared by the node's sequence number, not their
/// second.
fn collect_orphan_refusals(
    collected: &[NodeCollection],
    observed_at: u64,
) -> Evidence<Vec<OrphanRefusalObservation>> {
    let mut builder = EvidenceBuilder::default();
    for node in collected {
        let events = match &node.events {
            Ok(events) => events,
            Err(error) => {
                builder.unavailable(format!("node {}: {error}", node.node_id));
                continue;
            }
        };
        for refusal in events.iter().filter(|event| {
            event.kind == EventKind::OrphanedWorkload
                && event.details.get("outcome").map(String::as_str) == Some("refused")
        }) {
            let (Some(app), Some(instance)) = (&refusal.app, refusal.details.get("instance"))
            else {
                continue;
            };
            let settled = events.iter().any(|later| {
                later.sequence > refusal.sequence
                    && matches!(later.kind, EventKind::OrphanedWorkload | EventKind::Restart)
                    && later.details.get("instance") == Some(instance)
            });
            if settled {
                continue;
            }
            builder.values.push(OrphanRefusalObservation {
                node: refusal.node.clone().unwrap_or_else(|| node.node_id.clone()),
                app: app.clone(),
                namespace: refusal
                    .namespace
                    .clone()
                    .unwrap_or_else(|| "default".to_string()),
                instance: instance.clone(),
                process_group: refusal
                    .details
                    .get("process_group")
                    .and_then(|group| group.parse().ok()),
                refusal: refusal.details.get("refusal").cloned().unwrap_or_default(),
                timestamp: refusal.timestamp,
            });
        }
    }
    builder.finish_with_caveat(
        observed_at,
        "refusals are held in node-local, bounded, non-durable event rings",
    )
}

/// The stopped apps whose last snapshot each node gave up on, and that
/// still stand (#3367): the event stays the record until a later one on the
/// same node says the app deployed there again, so its schedule takes it, or
/// that somebody snapshotted or removed its volumes. Compared by the node's
/// sequence number, as refusals are.
fn collect_last_snapshot_failures(
    collected: &[NodeCollection],
    observed_at: u64,
) -> Evidence<Vec<LastSnapshotFailureObservation>> {
    let mut builder = EvidenceBuilder::default();
    for node in collected {
        let events = match &node.events {
            Ok(events) => events,
            Err(error) => {
                builder.unavailable(format!("node {}: {error}", node.node_id));
                continue;
            }
        };
        for failure in events.iter().filter(|event| {
            event.kind == EventKind::Stop
                && event
                    .details
                    .get(crate::bun::last_snapshot::EVENT_DETAIL)
                    .is_some_and(|state| state == "failed")
        }) {
            let (Some(app), Some(namespace)) = (&failure.app, &failure.namespace) else {
                continue;
            };
            let settled = events.iter().any(|later| {
                later.sequence > failure.sequence
                    && later.app.as_ref() == Some(app)
                    && later.namespace.as_ref() == Some(namespace)
                    && (later.kind == EventKind::Deploy
                        || matches!(
                            later.action.as_deref(),
                            Some("snapshot.created" | "volume.removed")
                        ))
            });
            if settled {
                continue;
            }
            builder.values.push(LastSnapshotFailureObservation {
                node: failure.node.clone().unwrap_or_else(|| node.node_id.clone()),
                app: app.clone(),
                namespace: namespace.clone(),
                error: failure.details.get("error").cloned().unwrap_or_default(),
                timestamp: failure.timestamp,
            });
        }
    }
    builder.finish_with_caveat(
        observed_at,
        "failures are held in node-local, bounded, non-durable event rings",
    )
}

/// Whether a node's events may have lost restarts from the crash-loop window.
///
/// A response below [`EVENT_LIMIT`] holds everything the ring still has. A
/// full one dropped older events, but that only matters when they could fall
/// inside the window: once the oldest event returned is older than
/// `window_start`, everything the window holds came back (#3004). An oldest
/// event at `window_start` itself may share its second with dropped ones, so
/// it doesn't count as reaching past the window.
fn ring_may_miss_window(events: &[crate::bun::events::ClusterEvent], window_start: u64) -> bool {
    events.len() >= EVENT_LIMIT
        && events
            .iter()
            .map(|event| event.timestamp)
            .min()
            .is_none_or(|oldest| oldest >= window_start)
}

fn collect_deploys(
    collected: &[NodeCollection],
    observed_at: u64,
) -> Evidence<Vec<DeployObservation>> {
    let mut builder = EvidenceBuilder::default();
    let mut seen = BTreeSet::new();
    for node in collected {
        match &node.deploys {
            Ok(snapshot) => {
                for (active, operation) in snapshot
                    .active_deploys
                    .iter()
                    .map(|operation| (true, operation))
                    .chain(snapshot.history.iter().map(|operation| (false, operation)))
                {
                    for target in operation
                        .targets
                        .iter()
                        .filter(|target| target.kind == DeployTargetKind::App)
                    {
                        let key = (
                            operation.id.to_string(),
                            target.name.clone(),
                            target.namespace.clone(),
                        );
                        if !seen.insert(key.clone()) {
                            continue;
                        }
                        builder.values.push(DeployObservation {
                            operation_id: key.0,
                            app: key.1,
                            namespace: key.2,
                            version: None,
                            started_at: operation.started_at,
                            phase: deploy_phase(operation.phase).to_string(),
                            active,
                        });
                    }
                }
            }
            Err(error) => builder.unavailable(format!("node {}: {error}", node.node_id)),
        }
    }
    builder.finish_with_caveat(
        observed_at,
        "terminal deploy history is bounded and process-local; operation targets do not yet carry image versions",
    )
}

fn deploy_phase(phase: DeployOperationPhase) -> &'static str {
    match phase {
        DeployOperationPhase::Accepted => "accepted",
        DeployOperationPhase::DeployingApps => "deploying_apps",
        DeployOperationPhase::DeployingJobs => "deploying_jobs",
        DeployOperationPhase::RebuildingRoutes => "rebuilding_routes",
        DeployOperationPhase::Finished => "finished",
    }
}

fn collect_services(
    desired: Result<Vec<crate::bun::diagnostics::DesiredAppEvidence>, String>,
    resolved: Result<Vec<ResolveResponse>, String>,
    app_scope: Option<&str>,
    observed_at: u64,
) -> Evidence<Vec<ServiceObservation>> {
    let (desired, resolved) = match (desired, resolved) {
        (Ok(desired), Ok(resolved)) => (desired, resolved),
        (desired, resolved) => {
            let mut reasons = Vec::new();
            if let Err(error) = desired {
                reasons.push(error);
            }
            if let Err(error) = resolved {
                reasons.push(error);
            }
            return Evidence::Unavailable {
                reason: reasons.join("; "),
            };
        }
    };
    let resolved = resolved
        .into_iter()
        .map(|service| {
            (
                (service.app_name.clone(), service.namespace.clone()),
                service,
            )
        })
        .collect::<BTreeMap<_, _>>();
    let services = desired
        .into_iter()
        .filter(|desired| desired.service_port.is_some())
        .filter(|desired| app_scope.is_none_or(|app| desired.app == app))
        .map(|desired| {
            let resolved = resolved.get(&(desired.app.clone(), desired.namespace.clone()));
            ServiceObservation {
                app: desired.app,
                namespace: desired.namespace,
                desired_replicas: desired.desired_replicas,
                healthy_backends: resolved.map_or(0, |service| service.healthy_backends),
                total_backends: resolved.map_or(0, |service| service.total_backends),
            }
        })
        .collect();
    Evidence::available(observed_at, services)
}

/// Desired replicas against what each node reports running. A node that
/// doesn't answer runs nothing as far as anyone can tell, and says so.
fn collect_replicas(
    desired: &Result<Vec<crate::bun::diagnostics::DesiredAppEvidence>, String>,
    collected: &[NodeCollection],
    app_scope: Option<&str>,
    observed_at: u64,
) -> Evidence<Vec<ReplicaObservation>> {
    let desired = match desired {
        Ok(desired) => desired,
        Err(error) => {
            return Evidence::Unavailable {
                reason: error.clone(),
            };
        }
    };
    let unanswered: Vec<String> = collected
        .iter()
        .filter(|node| node.instances.is_err())
        .map(|node| node.node_id.clone())
        .collect();
    let replicas = desired
        .iter()
        .filter(|desired| app_scope.is_none_or(|app| desired.app == app))
        .map(|desired| {
            let mut running = BTreeMap::new();
            let mut launch_failures = Vec::new();
            let mut exited = Vec::new();
            let mut refused_sidecars = Vec::new();
            let mut crashing_sidecars = Vec::new();
            let mut down_sidecars = Vec::new();
            let mut health = Vec::new();
            let mut never_ready = Vec::new();
            for node in collected {
                let Ok(instances) = &node.instances else {
                    continue;
                };
                let own = || {
                    instances.iter().filter(|instance| {
                        instance.app_name == desired.app && instance.namespace == desired.namespace
                    })
                };
                health.extend(own().filter_map(|instance| {
                    let observed = instance.health.clone()?;
                    let worth_a_look = observed.phase != crate::bun::health::HealthPhase::Ready
                        || observed.withdrawals_last_hour > 0;
                    worth_a_look.then(|| HealthObservation {
                        node: node.node_id.clone(),
                        instance: instance.id.clone(),
                        health: observed,
                    })
                }));
                // A `restart.never_healthy` decision for an instance that's
                // still failed: given up, and nothing has started it since.
                if let Ok(events) = &node.events {
                    for event in events {
                        // The rule's id is spelt out only where it's
                        // decided (`relish agent explain` finds it there).
                        if !event
                            .details
                            .get("rule")
                            .is_some_and(|rule| rule.ends_with(".never_healthy"))
                        {
                            continue;
                        }
                        let Some(id) = event.details.get("instance") else {
                            continue;
                        };
                        let still_failed =
                            own().any(|instance| &instance.id == id && instance.state == "failed");
                        if still_failed
                            && !never_ready
                                .iter()
                                .any(|seen: &LaunchFailureObservation| &seen.instance == id)
                        {
                            never_ready.push(LaunchFailureObservation {
                                node: node.node_id.clone(),
                                instance: id.clone(),
                                reason: event.message.clone(),
                            });
                        }
                    }
                }
                refused_sidecars.extend(
                    instances
                        .iter()
                        .filter(|instance| {
                            instance.app_name == desired.app
                                && instance.namespace == desired.namespace
                        })
                        .flat_map(|instance| &instance.sidecars)
                        .filter_map(|sidecar| {
                            Some(LaunchFailureObservation {
                                node: node.node_id.clone(),
                                instance: sidecar.id.clone(),
                                reason: sidecar.refused.clone()?,
                            })
                        }),
                );
                for sidecar in own()
                    .filter(|instance| instance.has_live_process())
                    .flat_map(|instance| &instance.sidecars)
                {
                    let observed = || SidecarObservation {
                        node: node.node_id.clone(),
                        sidecar: sidecar.id.clone(),
                        state: sidecar.state,
                        restart_count: sidecar.restart_count,
                    };
                    match sidecar_trouble(sidecar) {
                        Some(SidecarTrouble::CrashLoop) => crashing_sidecars.push(observed()),
                        Some(SidecarTrouble::Down) => down_sidecars.push(observed()),
                        None => {}
                    }
                }
                // A `failed` instance's reason is a launch the runtime
                // refused; any other's is how its process ended (#3444).
                for instance in instances.iter().filter(|instance| {
                    instance.app_name == desired.app && instance.namespace == desired.namespace
                }) {
                    let Some(reason) = instance.reason.clone() else {
                        continue;
                    };
                    let observed = LaunchFailureObservation {
                        node: node.node_id.clone(),
                        instance: instance.id.clone(),
                        reason,
                    };
                    if instance.state == "failed" {
                        launch_failures.push(observed);
                    } else {
                        exited.push(observed);
                    }
                }
                let count = instances
                    .iter()
                    .filter(|instance| {
                        instance.app_name == desired.app
                            && instance.namespace == desired.namespace
                            && instance.is_ready()
                    })
                    .count();
                if count > 0 {
                    running.insert(
                        node.node_id.clone(),
                        u32::try_from(count).unwrap_or(u32::MAX),
                    );
                }
            }
            ReplicaObservation {
                app: desired.app.clone(),
                namespace: desired.namespace.clone(),
                desired_replicas: desired.desired_replicas,
                placed: desired.placements.clone(),
                running,
                unanswered: unanswered.clone(),
                blocked: desired.blocked.as_ref().map(ToString::to_string),
                volume_home_problem: desired.volume_home_problem.clone(),
                force_stopped_on: desired.force_stopped_on.clone(),
                volume_held_on: desired.volume_held_on.clone(),
                unschedulable: desired.unschedulable.clone(),
                rollout_failed: desired.rollout_failed.clone(),
                rollout_waiting_on: desired.rollout_waiting_on.clone(),
                launch_failures,
                exited,
                refused_sidecars,
                crashing_sidecars,
                down_sidecars,
                health,
                never_ready,
                cpu_autoscale: desired.cpu_autoscale,
                standby: desired.standby.clone(),
                unprotected_volume: !desired.stopped
                    && desired.desired_replicas == 1
                    && !desired.managed_volumes.is_empty()
                    && desired.standby.is_none(),
                last_rehearsal: desired.last_rehearsal.clone(),
            }
        })
        .collect();
    Evidence::available(observed_at, replicas)
}

fn collect_faults(
    collected: &[NodeCollection],
    observed_at: u64,
) -> Evidence<Vec<FaultObservation>> {
    let mut builder = EvidenceBuilder::default();
    let mut held = Vec::new();
    for node in collected {
        match &node.faults {
            Ok(faults) => held.extend(faults.iter().cloned().map(|mut fault| {
                fault.node = Some(node.node_id.clone());
                fault
            })),
            Err(error) => builder.unavailable(format!("node {}: {error}", node.node_id)),
        }
    }
    // One observation per injection, however many nodes hold a copy (#2876).
    builder.values = crate::smoker::types::group_injections(held)
        .into_iter()
        .map(fault_observation)
        .collect();
    builder.finish(observed_at)
}

/// One injection, as `wtf` and `relish agent` describe it: its target with
/// the nodes it's on, and the caller a network fault is limited to.
/// `fault` is a row of a cluster-wide listing, one per injection (#2876).
pub(crate) fn fault_observation(fault: crate::smoker::types::FaultSummary) -> FaultObservation {
    // A node fault has no service. A routed workload fault names its owner
    // in `target_node`, but targets its service.
    let node_fault = fault.target_service.is_empty();
    let target = match &fault.target_node {
        Some(target) if node_fault => format!("node {target}"),
        _ => fault.target_service.clone(),
    };
    let target_app = (!node_fault).then(|| fault.target_service.clone());
    FaultObservation {
        id: fault.id,
        target: format!("{target} (on {})", fault.nodes.join(", ")),
        source_app: target_app
            .as_ref()
            .and_then(|_| fault.kind.source_app())
            .map(str::to_string),
        fault_type: fault.fault_type,
        kind: fault.kind,
        target_app,
        namespace: fault.namespace,
        injected_by: fault.injected_by,
        remaining_seconds: fault.remaining_secs,
        started_at: fault.started_at_unix_secs,
        duration_seconds: fault.duration_secs,
        reason: fault.reason,
        node: fault.node,
        nodes: fault.nodes,
    }
}

fn collect_alerts(
    collected: &[NodeCollection],
    app_scope: Option<&str>,
    observed_at: u64,
) -> Evidence<Vec<AlertObservation>> {
    if app_scope.is_some() {
        return Evidence::Unsupported {
            reason: "application-scoped alert collection is not supported; inspect cluster alerts and their series labels".to_string(),
        };
    }
    let mut builder = EvidenceBuilder::default();
    let mut seen = BTreeSet::new();
    for node in collected {
        match &node.alerts {
            Ok(alerts) => {
                for alert in alerts {
                    if alert.state != crate::mayo::alert::AlertPhase::Firing {
                        continue;
                    }
                    let rule = &alert.rule_name;
                    let description = &alert.description;
                    let labels = &alert.labels;
                    let message = if labels.is_empty() {
                        format!("{rule}: {description}")
                    } else {
                        format!("{rule}: {description} {labels:?}")
                    };
                    if seen.insert(message.clone()) {
                        builder.values.push(AlertObservation {
                            app: None,
                            namespace: None,
                            message,
                        });
                    }
                }
            }
            Err(error) => builder.unavailable(format!("node {}: {error}", node.node_id)),
        }
    }
    builder.finish(observed_at)
}

fn collect_local_diagnostics(collected: &[NodeCollection], observed_at: u64) -> LocalEvidenceSet {
    let mut disks = EvidenceBuilder::default();
    let mut export_holds = EvidenceBuilder::default();
    let mut image_collection = EvidenceBuilder::default();
    let mut move_fence = EvidenceBuilder::default();
    let mut archiving_nodes = EvidenceBuilder::default();
    let mut cpu = EvidenceBuilder::default();
    let mut latency = EvidenceBuilder::default();
    let mut certificates = EvidenceBuilder::default();
    for node in collected {
        let snapshot = match &node.diagnostics {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let reason = format!("node {}: {error}", node.node_id);
                disks.unavailable(reason.clone());
                export_holds.unavailable(reason.clone());
                image_collection.unavailable(reason.clone());
                move_fence.unavailable(reason.clone());
                archiving_nodes.unavailable(reason.clone());
                cpu.unavailable(reason.clone());
                latency.unavailable(reason.clone());
                certificates.unavailable(reason);
                continue;
            }
        };
        append_diagnostic_source(&snapshot.disks, &node.node_id, &mut disks, |disk| {
            DiskObservation {
                filesystem_id: disk.filesystem_id.clone(),
                node_id: node.node_id.clone(),
                storage_domains: vec![disk.storage_domain.clone()],
                used_bytes: disk.used_bytes,
                total_bytes: disk.total_bytes,
                used_percent: disk.used_percent,
            }
        });
        export_holds
            .values
            .extend(
                snapshot
                    .export_holds
                    .iter()
                    .map(|hold| ExportHoldObservation {
                        node_id: node.node_id.clone(),
                        storage_domain: hold.storage_domain.clone(),
                        failing_since: hold.failing_since,
                    }),
            );
        image_collection
            .values
            .extend(
                snapshot
                    .image_collection
                    .iter()
                    .map(|image| ImageCollectionObservation {
                        node_id: node.node_id.clone(),
                        problem: image.problem,
                        since: image.since,
                        unpacked_bytes: image.unpacked_bytes,
                    }),
            );
        move_fence.values.extend(
            snapshot
                .move_fence
                .iter()
                .map(|fence| MoveFenceObservation {
                    node_id: node.node_id.clone(),
                    problem: fence.problem,
                    since: fence.since,
                }),
        );
        if snapshot.archives_volumes {
            archiving_nodes.values.push(node.node_id.clone());
        }
        append_diagnostic_source(&snapshot.cpu_throttling, &node.node_id, &mut cpu, |item| {
            CpuThrottleObservation {
                app: item.app.clone(),
                namespace: item.namespace.clone(),
                instance: item.instance.clone(),
                node: node.node_id.clone(),
                periods: item.periods,
                throttled_periods: item.throttled_periods,
                throttled_seconds: item.throttled_seconds,
                window_seconds: item.window_seconds,
                cpu_limit_millicores: item.cpu_limit_millicores,
                minutes: item.minutes.clone(),
            }
        });
        append_diagnostic_source(&snapshot.latency, &node.node_id, &mut latency, |item| {
            LatencyObservation {
                app: item.app.clone(),
                namespace: item.namespace.clone(),
                instance: item.instance.clone(),
                node: node.node_id.clone(),
                metric: item.metric.clone(),
                bounds: item.bounds.clone(),
                minutes: item.minutes.clone(),
            }
        });
        append_diagnostic_source(
            &snapshot.certificates,
            &node.node_id,
            &mut certificates,
            |item| CertificateObservation {
                certificate_kind: item.certificate_kind.clone(),
                identity: item.identity.clone(),
                issuer: item.issuer.clone(),
                serial: item.serial.clone(),
                not_after: item.not_after,
                rotation_state: item.rotation_state.clone(),
                automatic_rotation: item.automatic_rotation,
            },
        );
    }
    coalesce_disk_filesystems(&mut disks.values);
    LocalEvidenceSet {
        disks: disks.finish(observed_at),
        export_holds: export_holds.finish(observed_at),
        image_collection: image_collection.finish(observed_at),
        move_fence: move_fence.finish(observed_at),
        archiving_nodes: archiving_nodes.finish(observed_at),
        cpu_throttling: cpu.finish(observed_at),
        latency: latency.finish(observed_at),
        certificates: certificates.finish(observed_at),
    }
}

fn coalesce_disk_filesystems(disks: &mut Vec<DiskObservation>) {
    let mut grouped = BTreeMap::<(String, String), DiskObservation>::new();
    for disk in std::mem::take(disks) {
        let Some(identity) = disk.filesystem_id.as_ref().filter(|id| !id.is_empty()) else {
            // Matching capacities do not prove two observations share a device.
            disks.push(disk);
            continue;
        };
        let key = (disk.node_id.clone(), identity.clone());
        grouped
            .entry(key)
            .and_modify(|existing| {
                existing
                    .storage_domains
                    .extend(disk.storage_domains.clone());
                // Readings can change during collection. Preserve the busiest
                // observed reading as a whole, rather than mixing its counters.
                if disk.used_percent > existing.used_percent {
                    existing.used_bytes = disk.used_bytes;
                    existing.total_bytes = disk.total_bytes;
                    existing.used_percent = disk.used_percent;
                }
            })
            .or_insert(disk);
    }
    for disk in grouped.values_mut() {
        disk.storage_domains.sort();
        disk.storage_domains.dedup();
    }
    disks.extend(grouped.into_values());
    disks.sort_by(|left, right| {
        (&left.node_id, &left.storage_domains).cmp(&(&right.node_id, &right.storage_domains))
    });
}

fn append_diagnostic_source<T, U, F>(
    source: &DiagnosticSource<Vec<T>>,
    node_id: &str,
    builder: &mut EvidenceBuilder<U>,
    map: F,
) where
    F: Fn(&T) -> U,
{
    match source {
        DiagnosticSource::Available { value, .. } => {
            builder.values.extend(value.iter().map(map));
        }
        DiagnosticSource::Degraded { value, reason, .. } => {
            builder.values.extend(value.iter().map(map));
            builder.unavailable(format!("node {node_id}: {reason}"));
        }
        DiagnosticSource::Unavailable { reason } => {
            builder.unavailable(format!("node {node_id}: {reason}"));
        }
        DiagnosticSource::Unsupported { reason } => {
            builder.unsupported(format!("node {node_id}: {reason}"));
        }
    }
}

/// Each node's council backup loop, from its diagnostics (#2016). `endpoints`
/// and `collected` are parallel: the endpoint says whether the node votes
/// and leads.
/// The leader's resilience assessment (#631). One it couldn't make (stale
/// evidence about a member) is unavailable, with the leader's reason.
fn collect_resilience(
    assessment: Result<crate::cluster::resilience::Assessment, String>,
    collected_at: u64,
) -> Evidence<crate::cluster::resilience::Assessment> {
    match assessment {
        Ok(assessment) => match &assessment.unknown {
            Some(reason) => Evidence::Unavailable {
                reason: reason.clone(),
            },
            None => Evidence::available(collected_at, assessment),
        },
        Err(reason) => Evidence::Unavailable { reason },
    }
}

/// How many apps' specs are read at once.
const SPEC_READS_AT_ONCE: usize = 8;

/// The nodes that hold a volume of an app and lack a label it requires
/// (#3457), worked out here from what the cluster already answers: the
/// leader names each app's homes, `members` carry their labels, and the
/// app's spec has what it requires. A home that's suspect or dead is left
/// out, since its node is the problem then, and so is one whose labels
/// haven't been heard, which `volume_home_problem` covers.
async fn read_mislabelled_homes(
    client: &BunClient,
    desired: &Result<Vec<crate::bun::diagnostics::DesiredAppEvidence>, String>,
    members: Option<&[NodeStatus]>,
    app_scope: Option<&str>,
    observed_at: u64,
) -> Evidence<Vec<MislabelledHomeObservation>> {
    use futures_util::StreamExt;
    let desired = match desired {
        Ok(desired) => desired,
        Err(reason) => {
            return Evidence::Unavailable {
                reason: reason.clone(),
            };
        }
    };
    let Some(members) = members else {
        return Evidence::Unavailable {
            reason: "the nodes' labels couldn't be read".to_string(),
        };
    };
    let labels: BTreeMap<&str, &BTreeMap<String, String>> = members
        .iter()
        .filter(|member| !super::causes::is_dead(&member.state) && !member.labels_unheard)
        .map(|member| (member.node_id.as_str(), &member.labels))
        .collect();
    let volume_apps: Vec<_> = desired
        .iter()
        .filter(|app| app_scope.is_none_or(|scope| app.app == scope))
        .filter(|app| !app.stopped && app.desired_replicas > 0)
        .filter(|app| {
            app.volume_homes
                .iter()
                .any(|home| labels.contains_key(home.as_str()))
        })
        .cloned()
        .collect();
    let specs: Vec<_> = futures_util::stream::iter(volume_apps)
        .map(|app| async move {
            let spec = read_spec(client, &app.app, &app.namespace).await;
            (app, spec)
        })
        .buffered(SPEC_READS_AT_ONCE)
        .collect()
        .await;
    let mut builder = EvidenceBuilder::default();
    for (app, spec) in specs {
        let spec = match spec {
            Ok(Some(spec)) => spec,
            Ok(None) => continue,
            Err(reason) => {
                builder.unavailable(reason);
                continue;
            }
        };
        let required = spec
            .placement
            .map(|placement| crate::meat::scheduler::parse_label_list(&placement.required))
            .unwrap_or_default();
        let missing_on = |labels: &BTreeMap<String, String>| -> Vec<String> {
            required
                .iter()
                .filter(|(key, value)| labels.get(*key) != Some(value))
                .map(|(key, value)| format!("{key}={value}"))
                .collect()
        };
        for home in &app.volume_homes {
            let Some(missing) = labels.get(home.as_str()).map(|labels| missing_on(labels)) else {
                continue;
            };
            if missing.is_empty() {
                continue;
            }
            builder.values.push(MislabelledHomeObservation {
                node: home.clone(),
                app: app.app.clone(),
                namespace: app.namespace.clone(),
                missing,
                matching: labels
                    .iter()
                    .filter(|(_, labels)| missing_on(labels).is_empty())
                    .map(|(node, _)| node.to_string())
                    .collect(),
            });
        }
    }
    builder.finish(observed_at)
}

/// The spec the cluster runs for an app, or `None` when it has been deleted
/// since the leader listed it.
async fn read_spec(
    client: &BunClient,
    app: &str,
    namespace: &str,
) -> Result<Option<crate::config::AppSpec>, String> {
    let name = format!("spec of {app}/{namespace}");
    match tokio::time::timeout(REQUEST_TIMEOUT, client.app_spec(app, namespace)).await {
        Ok(Ok(view)) => Ok(Some(view.spec)),
        Ok(Err(RelishError::ApiError { status: 404, .. })) => Ok(None),
        Ok(Err(error)) => Err(format!("{name}: {error}")),
        Err(_) => Err(format!(
            "{name}: timed out after {}s",
            REQUEST_TIMEOUT.as_secs()
        )),
    }
}

/// The runs in the leader's run list (`GET /v1/batch/summaries`) that wait
/// because every node that could run them is withheld (#2763).
fn collect_job_waits(
    summaries: Result<serde_json::Value, String>,
    collected_at: u64,
) -> Evidence<Vec<JobWaitObservation>> {
    let summaries = match summaries {
        Ok(summaries) => summaries,
        Err(reason) => return Evidence::Unavailable { reason },
    };
    let waits = summaries["batches"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|run| {
            let reason = run["withheld_reason"].as_str()?;
            // A mixed run's withheld nodes are on its waiting profile.
            let nodes = std::iter::once(run)
                .chain(run["cohorts"].as_array().into_iter().flatten())
                .flat_map(|row| row["withheld_nodes"].as_array().into_iter().flatten())
                .filter_map(|node| {
                    let cause: crate::bun::withheld::WithheldCause =
                        serde_json::from_value(node["cause"].clone()).ok()?;
                    Some(format!("{} ({cause})", node["node"].as_str()?))
                })
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();
            Some(JobWaitObservation {
                batch_id: run["batch_id"].as_u64()?,
                name: run["name"].as_str().unwrap_or("?").to_string(),
                namespace: run["namespace"].as_str().unwrap_or("default").to_string(),
                reason: reason.to_string(),
                nodes,
            })
        })
        .collect();
    Evidence::available(collected_at, waits)
}

/// One node's drain, read for the cordon evidence: its status, `None` when
/// the leader says it isn't draining, or why it couldn't be read.
type DrainRead = (String, Result<Option<DrainStatus>, String>);

/// The cordoned nodes and their drains (#656), through the entry node: the
/// leader's capacity view has the cordon record's marks (`GET
/// /v1/cluster/capacity`, what `relish nodes` reads), and `GET
/// /v1/nodes/{node}/drain` has each drain. Both forward to the leader.
async fn read_cordons(client: &BunClient, collected_at: u64) -> Evidence<Vec<CordonObservation>> {
    let capacity = bounded("cluster capacity", client.cluster_capacity()).await;
    let asked = capacity.as_ref().map(drain_candidates).unwrap_or_default();
    let drains = read_drains(client, asked).await;
    let restarts = match &capacity {
        Ok(capacity) => read_restarts(client, capacity).await,
        Err(_) => BTreeMap::new(),
    };
    collect_cordons(capacity, drains, &restarts, collected_at)
}

/// The nodes a rollout is restarting. It asks only for the rollouts that
/// hold a node, and one it can't read restarts nothing: a finding must not
/// count on a rollout nobody can see.
async fn read_restarts(
    client: &BunClient,
    capacity: &ClusterCapacity,
) -> BTreeMap<String, NodeRestart> {
    let holds = |reason: CordonReason| {
        capacity
            .cordoned_nodes()
            .any(|(_, marks)| marks.iter().any(|mark| mark.reason == reason))
    };
    let os = if holds(CordonReason::OsRollout) {
        bounded("OS rollout", client.os_rollouts())
            .await
            .ok()
            .and_then(|rollouts| rollouts.active)
    } else {
        None
    };
    let upgrade = if holds(CordonReason::Upgrade) {
        bounded("bun upgrade", client.upgrade_cluster())
            .await
            .ok()
            .and_then(|answer| serde_json::from_value(answer["active"].clone()).ok())
    } else {
        None
    };
    restarting_nodes(os.as_ref(), upgrade.as_ref())
}

/// The nodes that `os` and `upgrade` are restarting. A paused rollout may
/// still hold a node, but it gives up on it, so it restarts none; and a node
/// an OS rollout is still draining hasn't been told to restart.
fn restarting_nodes(
    os: Option<&crate::os::rollout::OsRollout>,
    upgrade: Option<&crate::upgrade::types::ClusterUpgradeState>,
) -> BTreeMap<String, NodeRestart> {
    use crate::upgrade::types::ClusterUpgradePhase;
    let mut restarts = BTreeMap::new();
    if let Some(rollout) = os {
        for node in &rollout.nodes {
            if rollout.hold_on(&node.node_id) == Some(RolloutHold::Updating) {
                restarts.insert(
                    node.node_id.clone(),
                    NodeRestart {
                        by: CordonReason::OsRollout,
                        began_at: Some(node.since),
                        allowed_secs: crate::os::rollout::UPDATE_TIMEOUT.as_secs(),
                    },
                );
            }
        }
    }
    for upgrade in upgrade.into_iter().filter(|upgrade| {
        !matches!(
            upgrade.phase,
            ClusterUpgradePhase::Paused { .. }
                | ClusterUpgradePhase::Completed
                | ClusterUpgradePhase::Aborted { .. }
        )
    }) {
        for node in &upgrade.nodes {
            if upgrade.is_node_cordoned(&node.node_id) {
                restarts.insert(
                    node.node_id.clone(),
                    NodeRestart {
                        by: CordonReason::Upgrade,
                        began_at: node
                            .since
                            .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|at| at.as_secs()),
                        allowed_secs: crate::upgrade::orchestrator::NODE_TIMEOUT.as_secs(),
                    },
                );
            }
        }
    }
    restarts
}

/// How many drains are read at once. A leader that has just been elected
/// has no fresh report from any node, so every node is asked.
const DRAIN_READS_AT_ONCE: usize = 8;

/// Each of `nodes`' drains.
async fn read_drains(client: &BunClient, nodes: Vec<String>) -> Vec<DrainRead> {
    use futures_util::StreamExt;
    futures_util::stream::iter(nodes)
        .map(|node| async move {
            let drain = read_drain(client, &node).await;
            (node, drain)
        })
        .buffer_unordered(DRAIN_READS_AT_ONCE)
        .collect()
        .await
}

/// The nodes whose drain is worth asking for: those the record holds for a
/// drain, a node that was stopped after its drain or has died among them,
/// and those with no fresh report.
fn drain_candidates(capacity: &ClusterCapacity) -> Vec<String> {
    capacity
        .cordoned_nodes()
        .filter(|(_, marks)| marks.iter().any(|mark| mark.reason == CordonReason::Drain))
        .map(|(node, _)| node.to_string())
        .chain(capacity.not_reporting.iter().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

async fn read_drain(client: &BunClient, node: &str) -> Result<Option<DrainStatus>, String> {
    match tokio::time::timeout(REQUEST_TIMEOUT, client.drain_status(node)).await {
        Ok(Ok(status)) => Ok(Some(status)),
        // The leader's answer for a node with no drain.
        Ok(Err(RelishError::ApiError { status: 404, .. })) => Ok(None),
        Ok(Err(error)) => Err(format!("drain status of {node}: {error}")),
        Err(_) => Err(format!(
            "drain status of {node}: timed out after {}s",
            REQUEST_TIMEOUT.as_secs()
        )),
    }
}

/// Cordon evidence from the capacity view and the drains read beside it.
/// A drain that couldn't be read degrades the evidence and leaves its node
/// out: the row is UNKNOWN and says what's missing, and the node gets no
/// note that reads as if all were known about it.
fn collect_cordons(
    capacity: Result<ClusterCapacity, String>,
    drains: Vec<DrainRead>,
    restarts: &BTreeMap<String, NodeRestart>,
    observed_at: u64,
) -> Evidence<Vec<CordonObservation>> {
    let capacity = match capacity {
        Ok(capacity) => capacity,
        Err(reason) => {
            // A namespace-scoped token is refused: the view names every node.
            let hint = if reason.contains("status 403") {
                " (cordons and drains need an unscoped credential)"
            } else {
                ""
            };
            return Evidence::Unavailable {
                reason: format!("{reason}{hint}"),
            };
        }
    };
    let mut builder = EvidenceBuilder::default();
    let mut unread = BTreeSet::new();
    let mut failures = Vec::new();
    let mut drains: BTreeMap<String, Option<DrainStatus>> = drains
        .into_iter()
        .filter_map(|(node, drain)| match drain {
            Ok(drain) => Some((node, drain)),
            Err(reason) => {
                failures.push(reason);
                unread.insert(node);
                None
            }
        })
        .collect();
    // In node order, whatever order the reads came back in.
    failures.sort();
    for reason in failures {
        builder.unavailable(reason);
    }
    // #3215: a node with no fresh report keeps its marks in the view too.
    for (node, marks) in capacity.cordoned_nodes() {
        if unread.contains(node) {
            continue;
        }
        builder.values.push(CordonObservation {
            drain: drains.remove(node).flatten(),
            restart: restarts.get(node).copied(),
            node_id: node.to_string(),
            cordoned_by: marks.to_vec(),
        });
    }
    // A draining node with no fresh report: the capacity view leaves it
    // out, but its drain names who started it and when, which is its mark.
    for (node, drain) in drains {
        let Some(drain) = drain else {
            continue;
        };
        builder.values.push(CordonObservation {
            node_id: node,
            cordoned_by: vec![NodeCordon {
                reason: CordonReason::Drain,
                set_by: drain.set_by.clone(),
                set_at_unix_ms: drain.started_at_unix_secs.saturating_mul(1000),
            }],
            drain: Some(drain),
            restart: None,
        });
    }
    builder
        .values
        .sort_by(|left, right| left.node_id.cmp(&right.node_id));
    builder.finish(observed_at)
}

fn collect_backups(
    endpoints: &[NodeEndpoint],
    collected: &[NodeCollection],
    observed_at: u64,
) -> Evidence<Vec<BackupObservation>> {
    let mut builder = EvidenceBuilder::default();
    for (endpoint, node) in endpoints.iter().zip(collected) {
        let snapshot = match &node.diagnostics {
            Ok(snapshot) => snapshot,
            Err(error) => {
                builder.unavailable(format!("node {}: {error}", node.node_id));
                continue;
            }
        };
        match &snapshot.backup {
            DiagnosticSource::Available { value, .. }
            | DiagnosticSource::Degraded { value, .. } => builder.values.push(BackupObservation {
                node_id: node.node_id.clone(),
                is_council: endpoint.status.is_council,
                is_leader: endpoint.status.is_leader,
                status: value.clone(),
            }),
            DiagnosticSource::Unavailable { reason } => {
                builder.unavailable(format!("node {}: {reason}", node.node_id))
            }
            DiagnosticSource::Unsupported { reason } => {
                builder.unsupported(format!("node {}: {reason}", node.node_id))
            }
        }
    }
    builder.finish(observed_at)
}

/// Token lifetimes from `GET /v1/token/list`. Only an unscoped Admin may
/// read it, so with a lesser credential the evidence is unavailable and
/// says why.
fn collect_tokens(
    listing: Result<crate::relish::client::TokenListing, String>,
    observed_at: u64,
) -> Evidence<Vec<TokenObservation>> {
    match listing {
        Ok(listing) => Evidence::available(
            observed_at,
            listing
                .tokens
                .into_iter()
                .map(|token| TokenObservation {
                    name: token.name,
                    role: token.role,
                    kind: token.kind,
                    created_at: token.created_at,
                    expires_at: token.expires_at,
                })
                .collect(),
        ),
        Err(reason) => Evidence::Unavailable {
            reason: format!("{reason} (token lifetimes need an unscoped admin credential)"),
        },
    }
}

fn collect_registry(
    report: Result<ClusterCapabilityReport, String>,
    observed_at: u64,
) -> Evidence<Vec<RegistryObservation>> {
    let report = match report {
        Ok(report) => report,
        Err(reason) => return Evidence::Unavailable { reason },
    };
    let mut builder = EvidenceBuilder::default();
    for node in report.nodes {
        match node {
            CollectedNodeCapability::Unknown {
                node_id, reason, ..
            } => builder.unavailable(format!("node {node_id}: {reason}")),
            CollectedNodeCapability::Evidence {
                node_id, report, ..
            } => {
                if !report.registry {
                    builder.unsupported(format!("node {node_id}: Pickle registry is disabled"));
                    continue;
                }
                let Some(placement) = report.placement else {
                    builder.unavailable(format!(
                        "node {node_id}: live registry placement evidence is absent"
                    ));
                    continue;
                };
                let registry = placement.registry;
                builder.values.push(RegistryObservation {
                    node_id,
                    clustered: report.cluster,
                    ready: registry.ready,
                    peer_reachable: registry.peer_reachable,
                    redundancy_possible: registry.redundancy_possible,
                    under_replicated_layers: registry.under_replicated_layers,
                    lost_images: registry.lost_images,
                    lost_image_count: registry.lost_image_count,
                    needs_mtls: registry.needs_mtls,
                    api_listen_mismatch: registry.api_listen_mismatch,
                });
            }
        }
    }
    builder.finish(observed_at)
}

/// The `gitops` row's reason when the answer was trimmed for a token scoped
/// to some apps or namespaces.
pub(crate) const GITOPS_NEEDS_UNSCOPED: &str = "GitOps needs an unscoped token";

/// Whether `status` leaves out a cluster configuration the answering node
/// knows of: it compared its own `[gitops]` with one. That's the answer a
/// token scoped to some apps or namespaces gets.
pub(crate) fn gitops_hidden(status: &crate::lettuce::types::GitOpsStatus) -> bool {
    use crate::lettuce::types::LocalConfigCheck;
    status.config.is_none()
        && matches!(
            status.local,
            LocalConfigCheck::NoLocalConfig
                | LocalConfigCheck::Matches
                | LocalConfigCheck::Differs { .. }
                | LocalConfigCheck::Unreadable { .. }
        )
}

/// The ACME evidence in `status`. Hosts with no settings is the answer a
/// token scoped to some apps or namespaces gets: its own hosts, without the
/// account. The hosts are still judged, and the check can't say the
/// account is well.
pub(crate) fn acme_evidence(
    status: crate::wrapper::acme::status::AcmeStatus,
    observed_at: u64,
) -> Evidence<crate::wrapper::acme::status::AcmeStatus> {
    if status.settings.is_none() && !status.hosts.is_empty() {
        return Evidence::Degraded {
            observed_at,
            value: status,
            reason: "the ACME account needs an unscoped token".to_string(),
        };
    }
    Evidence::available(observed_at, status)
}

/// Ask every node how the cluster's GitOps looks from there (#693).
///
/// The sync warnings live in Raft, so any node's answer carries them. Each
/// node also reports whether its own `[gitops]` differs from the cluster's,
/// which only that node knows.
async fn collect_gitops(
    endpoints: &[NodeEndpoint],
    observed_at: u64,
) -> Evidence<GitOpsObservation> {
    let answers = futures_util::future::join_all(endpoints.iter().map(|endpoint| async move {
        let status = match &endpoint.client {
            Ok(client) => bounded("gitops status", client.gitops_status()).await,
            Err(reason) => Err(reason.clone()),
        };
        (endpoint.status.node_id.clone(), status)
    }))
    .await;
    let mut value = GitOpsObservation::default();
    let mut answered = false;
    let mut hidden = false;
    let mut missing = Vec::new();
    for (node_id, status) in answers {
        let status = match status {
            Ok(status) => status,
            Err(reason) => {
                missing.push(format!("node {node_id}: {reason}"));
                continue;
            }
        };
        if !answered {
            value.warnings = status
                .sync
                .as_ref()
                .map(|sync| sync.warnings.clone())
                .unwrap_or_default();
        }
        answered = true;
        hidden |= gitops_hidden(&status);
        value.configured |= status.config.is_some();
        match status.local {
            crate::lettuce::types::LocalConfigCheck::Differs { fields } => {
                value
                    .differing_nodes
                    .push(NodeGitOpsDifference { node_id, fields });
            }
            crate::lettuce::types::LocalConfigCheck::Unreadable { reason } => {
                value
                    .unreadable_nodes
                    .push(NodeGitOpsUnreadable { node_id, reason });
            }
            _ => {}
        }
    }
    if !answered {
        return Evidence::Unavailable {
            reason: missing.join("; "),
        };
    }
    // No node sent the configuration and one of them knows there is one:
    // the token is scoped, and the warnings weren't sent either.
    if hidden && !value.configured {
        return Evidence::Unavailable {
            reason: GITOPS_NEEDS_UNSCOPED.to_string(),
        };
    }
    if missing.is_empty() {
        Evidence::available(observed_at, value)
    } else {
        Evidence::Degraded {
            observed_at,
            value,
            reason: missing.join("; "),
        }
    }
}

/// Every namespace with a desired app, and whether each node can keep them
/// apart: its live hooks and runtime can enforce isolation.
fn collect_isolation(
    desired: &Result<Vec<crate::bun::diagnostics::DesiredAppEvidence>, String>,
    report: Result<&ClusterCapabilityReport, &String>,
    observed_at: u64,
) -> Evidence<IsolationObservation> {
    let (desired, report) = match (desired, report) {
        (Ok(desired), Ok(report)) => (desired, report),
        (Err(reason), _) | (_, Err(reason)) => {
            return Evidence::Unavailable {
                reason: reason.clone(),
            };
        }
    };
    let namespaces: BTreeSet<String> = desired.iter().map(|app| app.namespace.clone()).collect();
    let mut nodes = Vec::new();
    let mut missing = Vec::new();
    for node in &report.nodes {
        match node {
            CollectedNodeCapability::Unknown {
                node_id, reason, ..
            } => missing.push(format!("node {node_id}: {reason}")),
            CollectedNodeCapability::Evidence {
                node_id, report, ..
            } => match &report.placement {
                Some(placement) => nodes.push(NodeIsolation {
                    node_id: node_id.clone(),
                    enforced: placement.egress.can_enforce_isolation(),
                }),
                None => missing.push(format!(
                    "node {node_id}: live enforcement evidence is absent"
                )),
            },
        }
    }
    let value = IsolationObservation {
        namespaces: namespaces.into_iter().collect(),
        nodes,
    };
    if missing.is_empty() {
        Evidence::available(observed_at, value)
    } else {
        Evidence::Degraded {
            observed_at,
            value,
            reason: missing.join("; "),
        }
    }
}

async fn collect_logs(
    client: &BunClient,
    app_scope: Option<&str>,
    restarts: &Evidence<Vec<RestartObservation>>,
    observed_at: u64,
) -> Evidence<Vec<LogObservation>> {
    let Some(restarts) = restarts.value() else {
        return Evidence::Unavailable {
            reason: "restart evidence is unavailable, so unhealthy applications are unknown"
                .to_string(),
        };
    };
    let cutoff = observed_at.saturating_sub(CRASHLOOP_WINDOW_SECONDS);
    let mut counts = BTreeMap::<(String, String), usize>::new();
    for restart in restarts
        .iter()
        .filter(|restart| restart.timestamp >= cutoff)
    {
        *counts
            .entry((restart.app.clone(), restart.namespace.clone()))
            .or_default() += 1;
    }
    let mut apps = counts
        .into_iter()
        .filter(|(_, count)| *count >= 3)
        .map(|(resource, _)| resource)
        .filter(|(app, _)| app_scope.is_none_or(|scope| scope == app))
        .collect::<Vec<_>>();
    apps.sort();
    if apps.len() > MAX_LOG_APPS {
        return Evidence::Unavailable {
            reason: format!(
                "{} crashlooping applications exceeds the log correlation limit of {}",
                apps.len(),
                MAX_LOG_APPS
            ),
        };
    }
    let tail = if app_scope.is_some() { 200 } else { 50 };
    let start = observed_at.saturating_sub(30 * 60);
    let results = futures_util::future::join_all(apps.into_iter().map(|(app, namespace)| {
        let client = client.clone();
        async move {
            let result = bounded(
                "recent logs",
                client.log_entries(&app, &namespace, tail, start),
            )
            .await;
            (app, namespace, result)
        }
    }))
    .await;
    let mut builder = EvidenceBuilder::default();
    for (app, namespace, result) in results {
        match result {
            Ok(result) => append_logs(&app, &namespace, result, &mut builder),
            Err(error) => builder.unavailable(format!("{app}/{namespace}: {error}")),
        }
    }
    builder.finish(observed_at)
}

fn append_logs(
    app: &str,
    namespace: &str,
    result: LogQueryResult,
    builder: &mut EvidenceBuilder<LogObservation>,
) {
    for warning in result.warnings {
        builder.unavailable(format!("{app}/{namespace}: {warning}"));
    }
    builder
        .values
        .extend(result.entries.into_iter().map(|entry| {
            let is_error = entry.stream == LogStream::Stderr || line_is_error(&entry.line);
            LogObservation {
                app: app.to_string(),
                namespace: namespace.to_string(),
                timestamp: entry.timestamp,
                is_error,
                line: entry.line,
            }
        }));
}

fn line_is_error(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|value| {
            value
                .get("level")
                .or_else(|| value.get("severity"))
                .and_then(serde_json::Value::as_str)
                .map(|level| level.eq_ignore_ascii_case("error"))
        })
        .unwrap_or_else(|| line.trim_start().to_ascii_lowercase().starts_with("error"))
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Why `wtf` names a sidecar beside a running instance (#1315).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SidecarTrouble {
    /// In backoff or restarting after
    /// [`super::findings::SIDECAR_CRASH_LOOP_RESTARTS`] restarts or more.
    CrashLoop,
    /// Down short of that: failing its health check, or in backoff or
    /// restarting after fewer restarts. `relish status` counts it as down.
    Down,
}

/// What's wrong with `sidecar`, if anything. A refused sidecar has a
/// finding of its own (`sidecar-refused`).
fn sidecar_trouble(sidecar: &crate::bun::agent::SidecarStatus) -> Option<SidecarTrouble> {
    use crate::bun::agent::SidecarState;
    match sidecar.state {
        SidecarState::Backoff | SidecarState::Restarting
            if sidecar.restart_count >= super::findings::SIDECAR_CRASH_LOOP_RESTARTS =>
        {
            Some(SidecarTrouble::CrashLoop)
        }
        SidecarState::Backoff | SidecarState::Restarting | SidecarState::NotReady => {
            Some(SidecarTrouble::Down)
        }
        SidecarState::Starting | SidecarState::Running | SidecarState::Stopped => None,
    }
}

#[cfg(test)]
mod tests {
    /// An answer with its settings means the whole ACME state was read; so
    /// does one with no hosts, which a cluster without ACME gives. Hosts
    /// without settings is what a scoped token gets.
    #[test]
    fn an_acme_answer_without_settings_but_with_hosts_is_degraded() {
        use crate::wrapper::acme::status::{AcmeHostReport, AcmeSettingsView, AcmeStatus};
        let host = AcmeHostReport {
            host: "shop.example.com".to_string(),
            routed: true,
            certificate: None,
            failing: None,
        };
        let whole = AcmeStatus {
            settings: Some(AcmeSettingsView {
                directory: "https://ca.example/dir".to_string(),
                contact: "ops@example.com".to_string(),
                extra_roots: false,
            }),
            hosts: vec![host.clone()],
            ..AcmeStatus::default()
        };
        assert_eq!(super::acme_evidence(whole, 1).unknown_reason(), None);
        assert_eq!(
            super::acme_evidence(AcmeStatus::default(), 1).unknown_reason(),
            None
        );
        let trimmed = AcmeStatus {
            hosts: vec![host],
            ..AcmeStatus::default()
        };
        assert_eq!(
            super::acme_evidence(trimmed, 1).unknown_reason(),
            Some("the ACME account needs an unscoped token")
        );
    }

    /// A node that compared its own `[gitops]` with the cluster's knows
    /// there is a cluster configuration. An answer from it without one was
    /// trimmed for a scoped token.
    #[test]
    fn a_gitops_answer_is_hidden_when_the_node_saw_a_configuration_it_doesnt_send() {
        use crate::lettuce::types::{GitOpsConfig, GitOpsStatus, LocalConfigCheck};
        let answer = |config: bool, local: LocalConfigCheck| GitOpsStatus {
            config: config
                .then(|| toml::from_str::<GitOpsConfig>("repo = \"https://git/x.git\"").unwrap()),
            local,
            ..GitOpsStatus::default()
        };
        for local in [
            LocalConfigCheck::NoLocalConfig,
            LocalConfigCheck::Matches,
            LocalConfigCheck::Differs { fields: Vec::new() },
            LocalConfigCheck::Unreadable {
                reason: String::new(),
            },
        ] {
            assert!(
                super::gitops_hidden(&answer(false, local.clone())),
                "{local:?}"
            );
            assert!(!super::gitops_hidden(&answer(true, local)));
        }
        for local in [LocalConfigCheck::NoClusterConfig, LocalConfigCheck::Unknown] {
            assert!(!super::gitops_hidden(&answer(false, local)));
        }
    }

    /// #1315: every sidecar `relish status` counts as down beside a running
    /// instance is named by `wtf`: a crash loop from three restarts, the
    /// rest as down. Running, starting and stopped ones aren't trouble.
    #[test]
    fn each_sidecar_status_counts_as_down_is_named() {
        use crate::bun::agent::{SidecarState, SidecarStatus};
        let sidecar = |state, restart_count| SidecarStatus {
            name: "proxy".to_string(),
            id: "default__web-0__sidecar-proxy".to_string(),
            state,
            restart_count,
            refused: None,
        };
        let threshold = super::super::findings::SIDECAR_CRASH_LOOP_RESTARTS;
        for state in [SidecarState::Backoff, SidecarState::Restarting] {
            assert_eq!(
                super::sidecar_trouble(&sidecar(state, threshold)),
                Some(super::SidecarTrouble::CrashLoop)
            );
            assert_eq!(
                super::sidecar_trouble(&sidecar(state, 0)),
                Some(super::SidecarTrouble::Down)
            );
        }
        assert_eq!(
            super::sidecar_trouble(&sidecar(SidecarState::NotReady, 0)),
            Some(super::SidecarTrouble::Down)
        );
        for state in [
            SidecarState::Running,
            SidecarState::Starting,
            SidecarState::Stopped,
        ] {
            assert_eq!(super::sidecar_trouble(&sidecar(state, 9)), None);
        }
    }

    use super::*;
    use crate::bun::diagnostics::{
        CpuThrottleEvidence, DiagnosticSource, DiskUsageEvidence, PublicCertificateMetadata,
    };
    use crate::smoker::types::FaultType;

    fn node(address: &str) -> NodeStatus {
        NodeStatus {
            unreachable_since_unix_ms: None,
            labels_unheard: false,
            node_id: "node-1".to_string(),
            address: address.to_string(),
            api_address: None,
            state: "alive".to_string(),
            incarnation: 1,
            is_council: true,
            is_leader: true,
            labels: BTreeMap::new(),
        }
    }

    /// #282: wtf's log evidence names why a node's lines are missing.
    #[test]
    fn log_evidence_keeps_the_reason_a_node_sent_no_logs() {
        use crate::ketchup::types::{LogQueryWarning, NodeFailureReason};
        let mut builder = EvidenceBuilder::default();
        append_logs(
            "web",
            "default",
            LogQueryResult {
                entries: vec![],
                node_count: 2,
                warnings: vec![LogQueryWarning::NodeFailed {
                    node_id: "wolf4".to_string(),
                    reason: NodeFailureReason::TimedOut { after_ms: 10_000 },
                    suspect: false,
                }],
            },
            &mut builder,
        );
        assert_eq!(
            builder.errors,
            ["web/default: no logs from node wolf4: timed out after 10s"]
        );
    }

    #[test]
    fn node_clients_go_through_the_entry_node_never_the_advertised_address() {
        let entry = BunClient::new_with_token("https://127.0.0.1:19117", Some("secret"));

        let mut guest = node("192.168.104.3:7946");
        guest.node_id = "rb-0123456789ab-2".to_string();
        guest.api_address = Some("192.168.104.3:9117".parse().unwrap());
        let relayed = node_client(&entry, &guest).unwrap();
        assert_eq!(
            relayed.base_url(),
            "https://127.0.0.1:19117/v1/nodes/rb-0123456789ab-2/relay"
        );
        // A node with no advertised API address is still reachable.
        assert!(node_client(&entry, &node("10.0.0.8:7946")).is_ok());

        let mut hostile = node("10.0.0.9:7946");
        hostile.node_id = "../v1/token/create?".to_string();
        assert!(node_client(&entry, &hostile).is_err());
    }

    #[test]
    fn service_evidence_uses_desire_even_when_resolver_has_no_entry() {
        let evidence = collect_services(
            Ok(vec![crate::bun::diagnostics::DesiredAppEvidence {
                drain_waiting: Vec::new(),
                force_stopped_on: Vec::new(),
                moving_copies: Vec::new(),
                owner: None,
                app: "api".to_string(),
                namespace: "default".to_string(),
                desired_replicas: 2,
                scheduled_replicas: 0,
                placements: Default::default(),
                service_port: Some(8080),
                volume_held_on: Vec::new(),
                blocked: None,
                volume_home_problem: crate::cluster::home_problem::VolumeHomeProblem::None,
                unschedulable: None,
                volume_homes: Vec::new(),
                managed_volumes: Vec::new(),
                stopped: false,
                rollout_failed: None,
                rollout_waiting_on: Vec::new(),
                cpu_autoscale: None,
                standby: None,
                last_rehearsal: None,
            }]),
            Ok(Vec::new()),
            None,
            10,
        );

        let services = evidence.value().unwrap();
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].desired_replicas, 2);
        assert_eq!(services[0].healthy_backends, 0);
    }

    #[test]
    fn degraded_node_diagnostics_keep_values_and_unknown_reason() {
        let snapshot = LocalDiagnosticSnapshot {
            schema_version: 1,
            node_id: "node-1".to_string(),
            observed_at: 10,
            disks: DiagnosticSource::Degraded {
                observed_at: 10,
                value: vec![
                    DiskUsageEvidence {
                        filesystem_id: Some("device:a".into()),
                        storage_domain: "images".to_string(),
                        used_bytes: 95,
                        total_bytes: 100,
                        used_percent: 95.0,
                    },
                    DiskUsageEvidence {
                        filesystem_id: Some("device:a".into()),
                        storage_domain: "logs".to_string(),
                        used_bytes: 95,
                        total_bytes: 100,
                        used_percent: 95.0,
                    },
                ],
                reason: "logs filesystem unavailable".to_string(),
            },
            cpu_throttling: DiagnosticSource::Available {
                observed_at: 10,
                value: vec![CpuThrottleEvidence {
                    app: "api".to_string(),
                    namespace: "default".to_string(),
                    instance: "default__api-0".to_string(),
                    periods: 100,
                    throttled_periods: 38,
                    throttled_seconds: 0.5,
                    window_seconds: 600,
                    cpu_limit_millicores: Some(250),
                    minutes: Vec::new(),
                }],
            },
            latency: DiagnosticSource::Available {
                observed_at: 10,
                value: vec![crate::bun::diagnostics::LatencyEvidence {
                    app: "api".to_string(),
                    namespace: "default".to_string(),
                    instance: "default__api-0".to_string(),
                    metric: "http_request_duration_seconds".to_string(),
                    bounds: vec!["0.1".to_string(), "+Inf".to_string()],
                    minutes: vec![crate::bun::diagnostics::LatencyMinute {
                        minute: 0,
                        counts: vec![30.0, 40.0],
                    }],
                }],
            },
            certificates: DiagnosticSource::Degraded {
                observed_at: 10,
                value: vec![PublicCertificateMetadata {
                    certificate_kind: "node".to_string(),
                    identity: "node-1".to_string(),
                    issuer: "CN=node-ca".to_string(),
                    serial: "01".to_string(),
                    not_after: 20,
                    rotation_state: "restart_required".to_string(),
                    automatic_rotation: false,
                }],
                reason: "workload inventory unavailable".to_string(),
            },
            backup: DiagnosticSource::Unsupported {
                reason: "fixture".to_string(),
            },
            export_holds: vec![crate::bun::diagnostics::ExportHoldEvidence {
                storage_domain: "logs".to_string(),
                failing_since: 7,
            }],
            image_collection: Some(crate::bun::diagnostics::ImageCollectionEvidence {
                problem: crate::grill::image::CollectionProblem::Refused,
                since: 5,
                unpacked_bytes: 1 << 30,
            }),
            move_fence: Some(crate::bun::diagnostics::MoveFenceEvidence {
                problem: crate::moves::fence::FenceProblem::StaleCouncil,
                since: 6,
            }),
            archives_volumes: false,
        };
        let collected = vec![NodeCollection {
            node_id: "node-1".to_string(),
            reachable: true,
            diagnostics: Ok(snapshot),
            events: Ok(Vec::new()),
            deploys: Err("unused".to_string()),
            alerts: Err("unused".to_string()),
            faults: Err("unused".to_string()),
            instances: Err("unused".to_string()),
            version: Err("unused".into()),
            council: Err("unused".into()),
            volumes: Err("unused".into()),
        }];

        let evidence = collect_local_diagnostics(&collected, 10);

        assert_eq!(
            evidence.export_holds.value().unwrap(),
            &[ExportHoldObservation {
                node_id: "node-1".to_string(),
                storage_domain: "logs".to_string(),
                failing_since: 7,
            }]
        );
        // #2524: a node's failing image collection reaches wtf.
        assert_eq!(
            evidence.image_collection.value().unwrap(),
            &[ImageCollectionObservation {
                node_id: "node-1".to_string(),
                problem: crate::grill::image::CollectionProblem::Refused,
                since: 5,
                unpacked_bytes: 1 << 30,
            }]
        );
        // #3099 review F1: a node whose move fence blocks it reaches wtf.
        assert_eq!(
            evidence.move_fence.value().unwrap(),
            &[MoveFenceObservation {
                node_id: "node-1".to_string(),
                problem: crate::moves::fence::FenceProblem::StaleCouncil,
                since: 6,
            }]
        );
        assert!(matches!(evidence.disks, Evidence::Degraded { .. }));
        assert_eq!(evidence.disks.value().unwrap().len(), 1);
        assert_eq!(evidence.disks.value().unwrap()[0].used_percent, 95.0);
        assert_eq!(
            evidence.disks.value().unwrap()[0].storage_domains,
            ["images", "logs"]
        );
        // #2847: each instance's stored throttling reaches wtf, with the
        // node that runs it.
        let throttling = &evidence.cpu_throttling.value().unwrap()[0];
        assert_eq!(
            (throttling.periods, throttling.throttled_periods),
            (100, 38)
        );
        assert_eq!(throttling.node, "node-1");
        assert_eq!(throttling.cpu_limit_millicores, Some(250));
        // #2849: and each instance's latency minutes, with its node.
        let latency = &evidence.latency.value().unwrap()[0];
        assert_eq!(
            (latency.node.as_str(), latency.metric.as_str()),
            ("node-1", "http_request_duration_seconds")
        );
        assert_eq!(latency.minutes[0].counts, vec![30.0, 40.0]);
        assert!(matches!(evidence.certificates, Evidence::Degraded { .. }));
    }

    /// #2876: a delay routed to three nodes is one fault to wtf (and so to
    /// `relish agent context`), naming its app and every node it's on,
    /// though each node names itself in the copy's `target_node`.
    /// #2763: the runs that wait on withheld nodes come from the leader's
    /// run list, a mixed run's nodes from its waiting profile.
    #[test]
    fn job_waits_are_the_runs_the_leader_says_wait_on_withheld_nodes() {
        let reason = "every node that could run it is withheld from new work: a (not ready)";
        let summaries = serde_json::json!({"batches": [
            {"kind": "array", "batch_id": 3, "name": "render", "namespace": "default",
             "withheld_reason": reason,
             "withheld_nodes": [{"node": "a", "cause": "not_ready"}]},
            {"kind": "array", "batch_id": 4, "name": "free", "namespace": "default",
             "withheld_reason": null, "withheld_nodes": []},
            {"kind": "manifest", "batch_id": 5, "name": "mixed", "namespace": "ops",
             "withheld_reason": reason,
             "cohorts": [{"withheld_nodes": [{"node": "b", "cause": "cordoned_by_os_rollout"}]}]},
            {"kind": "schedule", "batch_id": null, "name": "nightly"},
        ]});
        let waits = collect_job_waits(Ok(summaries), 9);
        let waits = waits.value().unwrap();
        assert_eq!(
            waits,
            &vec![
                JobWaitObservation {
                    batch_id: 3,
                    name: "render".into(),
                    namespace: "default".into(),
                    reason: reason.into(),
                    nodes: vec!["a (not ready)".into()],
                },
                JobWaitObservation {
                    batch_id: 5,
                    name: "mixed".into(),
                    namespace: "ops".into(),
                    reason: reason.into(),
                    nodes: vec!["b (cordoned by the OS rollout)".into()],
                },
            ]
        );
        assert!(matches!(
            collect_job_waits(Err("timed out".into()), 9),
            Evidence::Unavailable { .. }
        ));
    }

    /// #3457: which homes lack a label is worked out from the leader's app
    /// list, the members' labels and the app's spec. A dead home, one whose
    /// labels are unheard, a stopped app and an app without a volume are
    /// somebody else's finding, or nobody's; and a spec that can't be read is
    /// unknown, never "nothing wrong".
    #[tokio::test]
    async fn mislabelled_homes_come_from_the_labels_and_the_apps_spec() {
        use crate::meat::types::AppId;
        use axum::{Json, Router, extract::Path, http::StatusCode, response::IntoResponse};

        let member = |node_id: &str, disk: &str, state: &str, labels_unheard: bool| NodeStatus {
            unreachable_since_unix_ms: None,
            labels_unheard,
            node_id: node_id.into(),
            address: "127.0.0.1:1".into(),
            api_address: None,
            state: state.into(),
            incarnation: 0,
            is_council: true,
            is_leader: false,
            labels: BTreeMap::from([("disk".to_string(), disk.to_string())]),
        };
        let members = [
            member("node-1", "ssd", "alive", false),
            member("node-2", "hdd", "alive", false),
            member("node-3", "hdd", "dead", false),
            member("node-4", "hdd", "alive", true),
        ];
        // The evidence as the leader makes it, from apps that all require an
        // SSD, each with its volume where its name says.
        let mut desired = crate::council::types::DesiredState::default();
        for (name, homes) in [
            ("matches", vec!["node-1"]),
            ("split", vec!["node-1", "node-2"]),
            ("waits", vec!["node-2"]),
            ("dead", vec!["node-3"]),
            ("unheard", vec!["node-4"]),
            ("stopped", vec!["node-2"]),
            ("gone", vec!["node-2"]),
            ("broken", vec!["node-2"]),
            ("stateless", vec!["node-2"]),
        ] {
            let id = AppId::new(name, "default");
            let volume = if name == "stateless" {
                ""
            } else {
                "[[volumes]]\npath = '/data'\n"
            };
            let spec = toml::from_str(&format!(
                "image = 'db:1'\n{volume}[placement]\nrequired = ['disk=ssd']\n"
            ))
            .unwrap();
            desired.apps.insert(id.clone(), spec);
            desired.last_placed_nodes.insert(
                id.clone(),
                (0..)
                    .zip(homes.into_iter().map(crate::meat::NodeId::new))
                    .collect(),
            );
            if name == "stopped" {
                desired.stopped_apps.insert(id);
            }
        }
        let evidence = crate::bun::api::council_app_evidence(&desired, None, &Default::default());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new().route(
            "/v1/apps/{app}/{namespace}/spec",
            axum::routing::get(move |Path((app, namespace)): Path<(String, String)>| {
                let view = crate::bun::spec_read::app_spec_view(
                    &desired,
                    &AppId::new(&app, &namespace),
                    Default::default(),
                );
                async move {
                    match app.as_str() {
                        "gone" => StatusCode::NOT_FOUND.into_response(),
                        "broken" => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                        _ => Json(view.unwrap()).into_response(),
                    }
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let client = BunClient::new(&format!("http://{address}"));

        let read =
            read_mislabelled_homes(&client, &Ok(evidence.clone()), Some(&members), None, 9).await;

        let Evidence::Degraded { value, reason, .. } = &read else {
            panic!("{read:?}");
        };
        assert!(reason.starts_with("spec of broken/default:"), "{reason}");
        let found: Vec<(&str, &str)> = value
            .iter()
            .map(|home| (home.app.as_str(), home.node.as_str()))
            .collect();
        assert_eq!(found, [("split", "node-2"), ("waits", "node-2")]);
        assert_eq!(value[0].missing, ["disk=ssd"]);
        assert_eq!(value[0].matching, ["node-1"]);

        // `--app` reads that app's spec only.
        let scoped = Some("waits");
        let read =
            read_mislabelled_homes(&client, &Ok(evidence.clone()), Some(&members), scoped, 9).await;
        assert!(matches!(&read, Evidence::Available { value, .. } if value.len() == 1));
        let unread = read_mislabelled_homes(&client, &Ok(evidence), None, None, 9).await;
        assert!(unread.value().is_none(), "{unread:?}");
        server.abort();
    }

    /// The run list is read from the entry node, which forwards it to the
    /// leader, never through the node relay, which doesn't carry it: a 3-VM
    /// qualification whose entry node wasn't the leader lost the evidence.
    #[tokio::test]
    async fn job_waits_are_read_from_the_entry_node_not_the_leader_relay() {
        use axum::{Json, Router, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let member = |node_id: &str, is_leader: bool| NodeStatus {
            unreachable_since_unix_ms: None,
            labels_unheard: false,
            node_id: node_id.into(),
            address: address.to_string(),
            api_address: Some(address),
            state: "alive".into(),
            incarnation: 0,
            is_council: true,
            is_leader,
            labels: BTreeMap::new(),
        };
        // The entry node is a follower; another node leads.
        let members = vec![member("entry", false), member("leader", true)];
        let entry_reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let relayed = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let reason = "every node that could run it is withheld from new work: entry (not ready)";
        let app = Router::new()
            .route(
                "/v1/health",
                get(|| async { Json(serde_json::json!({"status":"ok"})) }),
            )
            .route(
                "/v1/cluster/nodes",
                get(move || {
                    let members = members.clone();
                    async move { Json(members) }
                }),
            )
            .route(
                "/v1/batch/summaries",
                get({
                    let entry_reads = entry_reads.clone();
                    move || async move {
                        entry_reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Json(serde_json::json!({"batches": [
                            {"kind": "array", "batch_id": 7, "name": "render",
                             "namespace": "default", "withheld_reason": reason,
                             "withheld_nodes": [{"node": "entry", "cause": "not_ready"}]},
                        ]}))
                    }
                }),
            )
            // Every other path, the relay among them, is refused and noted.
            .fallback({
                let relayed = relayed.clone();
                move |uri: axum::http::Uri| async move {
                    relayed.lock().unwrap().push(uri.path().to_string());
                    (
                        axum::http::StatusCode::NOT_FOUND,
                        "the node relay does not forward this path",
                    )
                }
            });
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let inputs = collect(&BunClient::new(&format!("http://{address}")), None)
            .await
            .unwrap();
        server.abort();
        let _ = server.await;
        let relayed_summaries: Vec<String> = relayed
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.ends_with("/v1/batch/summaries"))
            .cloned()
            .collect();
        assert!(
            relayed_summaries.is_empty(),
            "the run list went through the relay: {relayed_summaries:?}"
        );
        assert_eq!(
            entry_reads.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the run list is read from the entry node once"
        );
        let waits = inputs
            .cluster
            .job_waits
            .value()
            .unwrap_or_else(|| panic!("job runs unknown: {:?}", inputs.cluster.job_waits));
        assert_eq!(
            waits.iter().map(|wait| wait.batch_id).collect::<Vec<_>>(),
            vec![7]
        );
    }

    #[test]
    fn copies_of_one_injection_are_one_fault() {
        let copy = |node: &str, id: u64, injection: Option<u64>| {
            let mut fault =
                crate::smoker::types::FaultSummary::from(&crate::smoker::types::FaultRule::new(
                    crate::smoker::types::FaultId(id),
                    crate::smoker::types::FaultType::DnsNxdomain,
                    "db".to_string(),
                    std::time::Duration::from_secs(60),
                    "dana".to_string(),
                ));
            fault.namespace = Some("shop".to_string());
            fault.target_node = Some(node.to_string());
            fault.injection = injection.map(|id| crate::smoker::types::InjectionId {
                node: "node-1".to_string(),
                id,
            });
            fault
        };
        let collected: Vec<NodeCollection> = [
            ("node-1", copy("node-1", 3, None)),
            ("node-2", copy("node-2", 1, Some(3))),
            ("node-3", copy("node-3", 5, Some(3))),
        ]
        .into_iter()
        .map(|(node, fault)| NodeCollection {
            node_id: node.to_string(),
            reachable: true,
            diagnostics: Err("unused".to_string()),
            events: Ok(Vec::new()),
            deploys: Err("unused".to_string()),
            alerts: Err("unused".to_string()),
            faults: Ok(vec![fault]),
            instances: Err("unused".to_string()),
            version: Err("unused".into()),
            council: Err("unused".into()),
            volumes: Err("unused".into()),
        })
        .collect();

        let faults = collect_faults(&collected, 10);
        let faults = faults.value().unwrap();
        assert_eq!(faults.len(), 1, "{faults:?}");
        assert_eq!(faults[0].id, 3);
        assert_eq!(faults[0].target_app.as_deref(), Some("db"));
        assert_eq!(faults[0].nodes, ["node-1", "node-2", "node-3"]);
        assert_eq!(faults[0].target, "db (on node-1, node-2, node-3)");
    }

    /// #2841, #2843: a fault reaches wtf with its app, namespace, caller,
    /// start, duration and reason; a node fault names no app.
    #[test]
    fn a_fault_carries_its_app_caller_start_duration_and_reason() {
        let fault = |id: u64, service: &str, node: Option<&str>, kind: FaultType| {
            crate::smoker::types::FaultSummary {
                author: None,
                id,
                fault_type: kind.to_string(),
                kind,
                target_service: service.to_string(),
                namespace: node.is_none().then(|| "shop".to_string()),
                target_instance: None,
                task_index: None,
                target_node: node.map(str::to_string),
                remaining_secs: 600,
                started_at_unix_secs: Some(1_000),
                duration_secs: Some(1_800),
                reason: Some("game day".to_string()),
                injected_by: "dana".to_string(),
                node: None,
                routed: Vec::new(),
                injection: None,
                nodes: Vec::new(),
            }
        };
        let collected = vec![NodeCollection {
            node_id: "node-1".to_string(),
            reachable: true,
            diagnostics: Err("unused".to_string()),
            events: Ok(Vec::new()),
            deploys: Err("unused".to_string()),
            alerts: Err("unused".to_string()),
            faults: Ok(vec![
                fault(
                    4,
                    "api",
                    None,
                    FaultType::Delay {
                        delay_ns: 300_000_000,
                        jitter_ns: 0,
                        source_app: Some("web".to_string()),
                    },
                ),
                fault(5, "", Some("node-2"), FaultType::NodeDrain),
            ]),
            instances: Err("unused".to_string()),
            version: Err("unused".into()),
            council: Err("unused".into()),
            volumes: Err("unused".into()),
        }];

        let faults = collect_faults(&collected, 10);
        let faults = faults.value().unwrap();

        assert_eq!(faults[0].target_app.as_deref(), Some("api"));
        assert_eq!(faults[0].source_app.as_deref(), Some("web"));
        assert_eq!(faults[0].namespace.as_deref(), Some("shop"));
        assert_eq!(faults[0].started_at, Some(1_000));
        assert_eq!(faults[0].duration_seconds, Some(1_800));
        assert_eq!(faults[0].reason.as_deref(), Some("game day"));
        assert_eq!(faults[1].target_app, None);
        assert_eq!(faults[1].source_app, None);
    }

    #[test]
    fn labelled_alerts_remain_distinct_across_collected_nodes() {
        let alerts = ["hot-a", "hot-b"].map(|node| crate::mayo::alert::AlertStatus {
            rule_name: "cpu".into(),
            description: "CPU high".into(),
            state: crate::mayo::alert::AlertPhase::Firing,
            severity: crate::mayo::alert::AlertSeverity::Critical,
            labels: BTreeMap::from([("node".into(), node.into())]),
            since: Some(1),
        });
        let collected = ["reporter-a", "reporter-b"].map(|node| NodeCollection {
            node_id: node.into(),
            reachable: true,
            diagnostics: Err("unused".into()),
            events: Ok(Vec::new()),
            deploys: Err("unused".into()),
            alerts: Ok(alerts.to_vec()),
            faults: Err("unused".into()),
            instances: Err("unused".into()),
            version: Err("unused".into()),
            council: Err("unused".into()),
            volumes: Err("unused".into()),
        });
        let evidence = collect_alerts(&collected, None, 10);
        let observed = evidence.value().unwrap();
        assert_eq!(observed.len(), 2);
        assert!(observed[0].message.contains("hot-a"));
        assert!(observed[1].message.contains("hot-b"));
    }

    #[test]
    fn clean_restart_collection_is_a_caveat_not_a_degrade() {
        let collected = vec![NodeCollection {
            node_id: "node-1".to_string(),
            reachable: true,
            diagnostics: Err("unused".to_string()),
            events: Ok(Vec::new()),
            deploys: Err("unused".to_string()),
            alerts: Err("unused".to_string()),
            faults: Err("unused".to_string()),
            instances: Err("unused".to_string()),
            version: Err("unused".into()),
            council: Err("unused".into()),
            volumes: Err("unused".into()),
        }];

        let evidence = collect_restarts(&collected, 10);

        assert!(matches!(evidence, Evidence::AvailableWithCaveat { .. }));
        assert!(evidence.unknown_reason().is_none());
        assert!(evidence.caveat().is_some());
    }

    /// #2121: each node's volumes reach wtf, and only those no app claims
    /// become evidence; a move's tombstone isn't one. A node that didn't
    /// list its volumes degrades it.
    #[test]
    fn volumes_no_app_claims_reach_wtf_with_their_node_and_size() {
        use crate::bun::volume_retirement::NodeVolumes;
        use crate::grill::volume::ManagedVolumeRecord;
        let record = |app: &str| ManagedVolumeRecord {
            namespace: "prod".into(),
            app: app.into(),
            path: "/data".into(),
            backend: crate::grill::btrfs::VolumeBackend::Plain,
            size_limit_bytes: None,
            disk_bytes: 4096,
            retiring: false,
            owed_copy: None,
            tombstone: None,
        };
        let node = |name: &str, volumes| NodeCollection {
            node_id: name.to_string(),
            reachable: true,
            diagnostics: Err("unused".to_string()),
            events: Err("unused".to_string()),
            deploys: Err("unused".to_string()),
            alerts: Err("unused".to_string()),
            faults: Err("unused".to_string()),
            instances: Err("unused".to_string()),
            version: Err("unused".into()),
            council: Err("unused".into()),
            volumes,
        };
        let collected = vec![
            node(
                "node-1",
                Ok(NodeVolumes {
                    node: "node-1".into(),
                    volumes: vec![
                        record("db"),
                        record("gone"),
                        ManagedVolumeRecord {
                            path: "/data.move-tombstone-m4-e2".into(),
                            ..record("db")
                        },
                    ],
                }),
            ),
            node("node-2", Err("volumes: timed out".into())),
        ];
        let db = crate::bun::diagnostics::DesiredAppEvidence {
            drain_waiting: Vec::new(),
            force_stopped_on: Vec::new(),
            moving_copies: Vec::new(),
            app: "db".into(),
            namespace: "prod".into(),
            desired_replicas: 1,
            scheduled_replicas: 1,
            placements: [("node-1".to_string(), 1)].into_iter().collect(),
            service_port: None,
            volume_held_on: Vec::new(),
            blocked: None,
            volume_home_problem: crate::cluster::home_problem::VolumeHomeProblem::None,
            unschedulable: None,
            volume_homes: vec!["node-1".into()],
            managed_volumes: vec!["/data".into()],
            stopped: false,
            cpu_autoscale: None,
            last_rehearsal: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            owner: None,
            standby: None,
        };

        let evidence = collect_orphan_volumes(&Ok(vec![db]), &collected, 10);

        let Evidence::Degraded { value, reason, .. } = evidence else {
            panic!("expected degraded evidence, got {evidence:?}");
        };
        assert!(reason.contains("node-2"), "{reason}");
        assert_eq!(
            value,
            [OrphanVolumeObservation {
                node_id: "node-1".into(),
                namespace: "prod".into(),
                app: "gone".into(),
                path: "/data".into(),
                disk_bytes: 4096,
                reason: "prod/gone was deleted".into(),
                removing: false,
                owed_copy: None,
            }]
        );
        assert!(matches!(
            collect_orphan_volumes(&Err("no leader".into()), &collected, 10),
            Evidence::Unavailable { .. }
        ));
    }

    fn node_with_volumes(
        name: &str,
        volumes: Result<Vec<crate::grill::volume::ManagedVolumeRecord>, String>,
    ) -> NodeCollection {
        NodeCollection {
            node_id: name.to_string(),
            reachable: true,
            diagnostics: Err("unused".to_string()),
            events: Err("unused".to_string()),
            deploys: Err("unused".to_string()),
            alerts: Err("unused".to_string()),
            faults: Err("unused".to_string()),
            instances: Err("unused".to_string()),
            version: Err("unused".into()),
            council: Err("unused".into()),
            volumes: volumes.map(|volumes| crate::bun::volume_retirement::NodeVolumes {
                node: name.to_string(),
                volumes,
            }),
        }
    }

    fn tombstone_record(app: &str, path: &str) -> crate::grill::volume::ManagedVolumeRecord {
        crate::grill::volume::ManagedVolumeRecord {
            namespace: "prod".into(),
            app: app.into(),
            path: path.into(),
            backend: crate::grill::btrfs::VolumeBackend::Plain,
            size_limit_bytes: None,
            disk_bytes: 4096,
            retiring: false,
            owed_copy: None,
            tombstone: None,
        }
    }

    /// A move of `prod/<app>` replica 0 from `node-1` to `node-2` at epoch
    /// 2, in `phase`.
    fn move_record(id: u64, app: &str, phase: crate::moves::MovePhase) -> crate::moves::MoveRecord {
        crate::moves::MoveRecord {
            id: crate::moves::MoveId(id),
            replica: crate::moves::Replica {
                app: crate::meat::types::AppId::new(app, "prod"),
                ordinal: 0,
            },
            source: crate::meat::NodeId::new("node-1"),
            target: crate::meat::NodeId::new("node-2"),
            mode: Default::default(),
            epoch: 2,
            spec_fingerprint: "f".into(),
            phase,
            carries_volumes: true,
            volumes: vec!["/data".into()],
            sized_volumes: false,
            requested_by: "alice".into(),
            cause: Default::default(),
            requested_at_unix_ms: 1,
            changed_at_unix_ms: 2,
            imported_bytes: 0,
            imported_entries: 0,
            transfer: None,
            reason: Some("target node-2 was lost".into()),
            restore: None,
            stopped_in: None,
            failover: None,
        }
    }

    /// #3189: a tombstone becomes evidence only when the council's record
    /// of its move says the move was released or needs recovery. One whose
    /// move completed goes by itself in a day, one whose move is still
    /// finishing isn't decided, and one whose record the council no longer
    /// keeps, or whose record is another replica's move with the same id
    /// (a data directory from another cluster), can't be judged.
    #[test]
    fn only_tombstones_of_moves_that_did_not_complete_reach_wtf() {
        use crate::moves::MovePhase;
        let collected = vec![
            node_with_volumes(
                "node-1",
                Ok(vec![
                    tombstone_record("db", "/data"),
                    tombstone_record("db", "/data.move-tombstone-m4-e2"),
                    tombstone_record("cache", "/data.move-tombstone-m5-e2"),
                    tombstone_record("done", "/data.move-tombstone-m6-e2"),
                    tombstone_record("going", "/data.move-tombstone-m7-e2"),
                    tombstone_record("old", "/data.move-tombstone-m1-e2"),
                    tombstone_record("other", "/data.move-tombstone-m8-e2"),
                    tombstone_record("epoch", "/data.move-tombstone-m9-e1"),
                    tombstone_record("orphan", "/data.move-orphan-m10"),
                    crate::grill::volume::ManagedVolumeRecord {
                        retiring: true,
                        ..tombstone_record("leaving", "/data.move-tombstone-m11-e2")
                    },
                ]),
            ),
            // The move's target holds no tombstone of it, whatever a
            // directory there is called.
            node_with_volumes(
                "node-2",
                Ok(vec![tombstone_record("db", "/data.move-tombstone-m4-e2")]),
            ),
        ];
        let moves = Ok(vec![
            move_record(4, "db", MovePhase::Released),
            move_record(5, "cache", MovePhase::RecoveryRequired),
            move_record(6, "done", MovePhase::Completed),
            move_record(7, "going", MovePhase::SourceIndependent),
            move_record(8, "another", MovePhase::Released),
            move_record(9, "epoch", MovePhase::Released),
            move_record(10, "orphan", MovePhase::Released),
            move_record(11, "leaving", MovePhase::Released),
        ]);

        let evidence = collect_move_tombstones(&moves, &collected, 10);

        let Evidence::Available { value, .. } = evidence else {
            panic!("expected available evidence, got {evidence:?}");
        };
        assert_eq!(
            value,
            [
                MoveTombstoneObservation {
                    node_id: "node-1".into(),
                    namespace: "prod".into(),
                    app: "cache".into(),
                    ordinal: 0,
                    path: "/data.move-tombstone-m5-e2".into(),
                    disk_bytes: 4096,
                    move_id: crate::moves::MoveId(5),
                    phase: MovePhase::RecoveryRequired,
                    target: "node-2".into(),
                    mode: crate::moves::MoveMode::Cold,
                    reason: Some("target node-2 was lost".into()),
                },
                MoveTombstoneObservation {
                    node_id: "node-1".into(),
                    namespace: "prod".into(),
                    app: "db".into(),
                    ordinal: 0,
                    path: "/data.move-tombstone-m4-e2".into(),
                    disk_bytes: 4096,
                    move_id: crate::moves::MoveId(4),
                    phase: MovePhase::Released,
                    target: "node-2".into(),
                    mode: crate::moves::MoveMode::Cold,
                    reason: Some("target node-2 was lost".into()),
                },
            ]
        );
    }

    /// The mode `collect_move_tombstones` gives the one tombstone of move
    /// 4, whose record says `mode` and whose node's ledger says `origin`.
    fn collected_mode(
        mode: crate::moves::MoveMode,
        origin: Option<crate::moves::tombstones::TombstoneOrigin>,
    ) -> crate::moves::MoveMode {
        let collected = vec![node_with_volumes(
            "node-1",
            Ok(vec![crate::grill::volume::ManagedVolumeRecord {
                tombstone: origin,
                ..tombstone_record("db", "/data.move-tombstone-m4-e2")
            }]),
        )];
        let moves = Ok(vec![crate::moves::MoveRecord {
            mode,
            ..move_record(4, "db", crate::moves::MovePhase::Released)
        }]);
        let Evidence::Available { value, .. } = collect_move_tombstones(&moves, &collected, 10)
        else {
            panic!("expected available evidence");
        };
        assert_eq!(value.len(), 1);
        value[0].mode
    }

    /// #3189 review: a cold move's tombstone reads as one, whether or not
    /// the node's ledger has said what set it aside.
    #[test]
    fn a_cold_moves_tombstone_is_collected_as_a_cold_moves() {
        use crate::moves::{MoveMode, tombstones::TombstoneOrigin};
        assert_eq!(collected_mode(MoveMode::Cold, None), MoveMode::Cold);
        assert_eq!(
            collected_mode(MoveMode::Cold, Some(TombstoneOrigin::Move)),
            MoveMode::Cold
        );
    }

    /// #3189 review: a failover's tombstone may hold writes the failover
    /// lost, so it's a failover's if either source says so: the node's
    /// ledger, which is what keeps it, or the council's record, when the
    /// node hasn't read its ledger or it predates the ledger's flag.
    #[test]
    fn a_failovers_tombstone_is_collected_as_a_failovers_from_either_source() {
        use crate::moves::{MoveMode, tombstones::TombstoneOrigin};
        assert_eq!(collected_mode(MoveMode::Failover, None), MoveMode::Failover);
        assert_eq!(
            collected_mode(MoveMode::Failover, Some(TombstoneOrigin::Failover)),
            MoveMode::Failover
        );
        assert_eq!(
            collected_mode(MoveMode::Failover, Some(TombstoneOrigin::Move)),
            MoveMode::Failover
        );
        assert_eq!(
            collected_mode(MoveMode::Cold, Some(TombstoneOrigin::Failover)),
            MoveMode::Failover
        );
    }

    /// #3189 review: only the council's record tells a restore from a cold
    /// move, since the node's ledger files both under "move".
    #[test]
    fn a_restores_tombstone_is_collected_as_a_restores() {
        use crate::moves::{MoveMode, tombstones::TombstoneOrigin};
        assert_eq!(collected_mode(MoveMode::Restore, None), MoveMode::Restore);
        assert_eq!(
            collected_mode(MoveMode::Restore, Some(TombstoneOrigin::Move)),
            MoveMode::Restore
        );
    }

    /// #3189: without the council's moves a tombstone can't be judged, so
    /// the evidence is unknown and names the tombstones; with no tombstone
    /// anywhere the moves aren't needed. A node that didn't list its
    /// volumes degrades it.
    #[test]
    fn tombstones_are_unknown_without_the_moves_and_degraded_without_a_node() {
        use crate::moves::MovePhase;
        let holder = || {
            node_with_volumes(
                "node-1",
                Ok(vec![tombstone_record("db", "/data.move-tombstone-m4-e2")]),
            )
        };
        let no_moves = Err("moves: timed out after 5s".to_string());

        let evidence = collect_move_tombstones(&no_moves, &[holder()], 10);
        let Evidence::Unavailable { reason } = evidence else {
            panic!("expected unavailable evidence, got {evidence:?}");
        };
        assert_eq!(
            reason,
            "moves: timed out after 5s, so nothing says whether the move of \
             /data.move-tombstone-m4-e2 of prod/db on node-1 completed"
        );

        let plain = node_with_volumes("node-1", Ok(vec![tombstone_record("db", "/data")]));
        assert_eq!(
            collect_move_tombstones(&no_moves, &[plain], 10),
            Evidence::available(10, Vec::new())
        );

        let silent = node_with_volumes("node-3", Err("volumes: timed out".into()));
        let evidence = collect_move_tombstones(
            &Ok(vec![move_record(4, "db", MovePhase::Released)]),
            &[holder(), silent],
            10,
        );
        let Evidence::Degraded { value, reason, .. } = evidence else {
            panic!("expected degraded evidence, got {evidence:?}");
        };
        assert_eq!(value.len(), 1);
        assert_eq!(reason, "node node-3: volumes: timed out");
    }

    /// Bun records a restart's instance as the decision's `instance`
    /// evidence. The crash-loop check counts per instance, so it must read
    /// that key (#2197).
    #[test]
    fn a_restart_names_the_instance_its_decision_recorded() {
        let mut store = crate::bun::events::EventStore::new();
        let decision = crate::bun::restart::restart_decision(
            "restart.health_failed",
            "default__web-1",
            1,
            &Default::default(),
        );
        store.record_with_details(
            5,
            EventKind::Restart,
            crate::bun::events::EventSeverity::Warning,
            Some("web".to_string()),
            Some("default".to_string()),
            None,
            "instance default__web-1 restarted (attempt 1)".to_string(),
            decision.into_details(),
        );
        let collected = vec![NodeCollection {
            node_id: "node-1".to_string(),
            reachable: true,
            diagnostics: Err("unused".to_string()),
            events: Ok(store.recent(EVENT_LIMIT, None, None)),
            deploys: Err("unused".to_string()),
            alerts: Err("unused".to_string()),
            faults: Err("unused".to_string()),
            instances: Err("unused".to_string()),
            version: Err("unused".into()),
            council: Err("unused".into()),
            volumes: Err("unused".into()),
        }];

        let evidence = collect_restarts(&collected, 10);

        let restarts = evidence.value().unwrap();
        assert_eq!(restarts[0].instance.as_deref(), Some("default__web-1"));
    }

    /// The agent gym's crash loop (#1652): an app that exits a few seconds
    /// after each start, restarted at once each time. Its node's events hold
    /// one `restart` per restart, as the agent records them, and its status
    /// shows the replica stopped. `wtf` names the crash loop.
    #[test]
    fn an_app_restarted_after_every_exit_is_diagnosed_as_a_crashloop() {
        use super::super::diagnose::tests::{NOW, healthy_inputs};
        let mut store = crate::bun::events::EventStore::new();
        for attempt in 1..=5u64 {
            store.record(
                NOW - 300 + attempt * 10,
                EventKind::Restart,
                crate::bun::events::EventSeverity::Warning,
                Some("web".to_string()),
                Some("default".to_string()),
                None,
                format!("instance default__web-0 restarted (attempt {attempt})"),
            );
        }
        let collected = vec![NodeCollection {
            node_id: "gym-1".to_string(),
            reachable: true,
            diagnostics: Err("unused".to_string()),
            events: Ok(store.recent(EVENT_LIMIT, None, None)),
            deploys: Err("unused".to_string()),
            alerts: Err("unused".to_string()),
            faults: Err("unused".to_string()),
            instances: Ok(vec![InstanceStatus {
                id: "default__web-0".to_string(),
                app_name: "web".to_string(),
                namespace: "default".to_string(),
                state: "stopped".to_string(),
                restart_count: 5,
                host_port: None,
                exit_code: Some(1),
                pid: None,
                runtime_unknown: false,
                status_age_ms: None,
                age_seconds: None,
                image: None,
                data_on_node: false,
                sidecars: Vec::new(),
                reason: None,
                health: None,
                runtime_state: None,
            }]),
            version: Err("unused".into()),
            council: Err("unused".into()),
            volumes: Err("unused".into()),
        }];
        let desired = Ok(vec![crate::bun::diagnostics::DesiredAppEvidence {
            drain_waiting: Vec::new(),
            force_stopped_on: Vec::new(),
            moving_copies: Vec::new(),
            owner: None,
            app: "web".to_string(),
            namespace: "default".to_string(),
            desired_replicas: 1,
            scheduled_replicas: 1,
            placements: BTreeMap::from([("gym-1".to_string(), 1)]),
            service_port: None,
            volume_held_on: Vec::new(),
            blocked: None,
            volume_home_problem: crate::cluster::home_problem::VolumeHomeProblem::None,
            unschedulable: None,
            volume_homes: Vec::new(),
            managed_volumes: Vec::new(),
            stopped: false,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            cpu_autoscale: None,
            standby: None,
            last_rehearsal: None,
        }]);
        let mut inputs = healthy_inputs();
        inputs.applications.restarts = collect_restarts(&collected, NOW);
        inputs.applications.replicas = collect_replicas(&desired, &collected, None, NOW);

        let report = crate::relish::wtf::diagnose(&inputs);

        let finding = report
            .critical
            .iter()
            .find(|finding| finding.id == "crashloop")
            .unwrap_or_else(|| panic!("no crashloop finding: {report:?}"));
        assert_eq!(finding.title, "app web/default restarted repeatedly");
        assert!(finding.details[0].contains("5 restarts that name no instance"));
    }

    /// #3444: an app whose process keeps exiting isn't ready and hasn't
    /// failed to launch. `wtf` says how it ended, and doesn't advise
    /// installing a binary that's there.
    #[test]
    fn a_short_app_says_how_its_instance_exited() {
        use super::super::diagnose::tests::{NOW, healthy_inputs};
        let mut node = node_with_events(Vec::new());
        node.instances = Ok(serde_json::from_value(serde_json::json!([{
            "id": "default__web-0", "app_name": "web", "namespace": "default",
            "state": "starting", "restart_count": 1, "host_port": 30000,
            "pid": 4121, "reason": "exited with code 1"
        }]))
        .unwrap());
        let name = node.node_id.clone();
        let desired = Ok(serde_json::from_value(serde_json::json!([{
            "app": "web", "namespace": "default", "desired_replicas": 1,
            "scheduled_replicas": 1, "placements": { name.clone(): 1 },
            "volume_home_problem": { "status": "none" }
        }]))
        .unwrap());
        let mut inputs = healthy_inputs();
        inputs.applications.replicas = collect_replicas(&desired, &[node], None, NOW);

        let report = crate::relish::wtf::diagnose(&inputs);

        let finding = report
            .warnings
            .iter()
            .find(|finding| finding.id == "under-replicated")
            .unwrap_or_else(|| panic!("no under-replicated finding: {report:?}"));
        assert!(
            finding
                .details
                .contains(&format!("default__web-0 on {name} exited with code 1")),
            "{:?}",
            finding.details
        );
        assert!(
            !report
                .critical
                .iter()
                .any(|finding| finding.id == "launch-failed"),
            "{report:?}"
        );
    }

    /// A node's collection whose only answered source is its event ring.
    fn node_with_events(events: Vec<crate::bun::events::ClusterEvent>) -> NodeCollection {
        NodeCollection {
            node_id: "busy-1".to_string(),
            reachable: true,
            diagnostics: Err("unused".to_string()),
            events: Ok(events),
            deploys: Err("unused".to_string()),
            alerts: Err("unused".to_string()),
            faults: Err("unused".to_string()),
            instances: Err("unused".to_string()),
            version: Err("unused".into()),
            council: Err("unused".into()),
            volumes: Err("unused".into()),
        }
    }

    /// An `orphaned-workload` event as the agent records it (#3102).
    fn record_orphan(
        store: &mut crate::bun::events::EventStore,
        timestamp: u64,
        instance: &str,
        outcome: &str,
    ) {
        let mut details = BTreeMap::from([
            ("instance".to_string(), instance.to_string()),
            ("outcome".to_string(), outcome.to_string()),
            ("process_group".to_string(), "4242".to_string()),
            ("reason".to_string(), "owner_died".to_string()),
            ("stop".to_string(), "graceful".to_string()),
        ]);
        if outcome == "refused" {
            details.insert(
                "refusal".to_string(),
                "it has no workload cgroup of its own to stop it by".to_string(),
            );
        }
        store.record_with_details(
            timestamp,
            EventKind::OrphanedWorkload,
            crate::bun::events::EventSeverity::Critical,
            Some("web".to_string()),
            Some("default".to_string()),
            Some("busy-1".to_string()),
            format!("instance {instance}: orphaned"),
            details,
        );
    }

    #[test]
    fn a_refused_orphan_is_collected_with_its_process_group_and_reason() {
        let mut store = crate::bun::events::EventStore::new();
        record_orphan(&mut store, 100, "default__web-0", "refused");
        let collected = vec![node_with_events(store.recent(EVENT_LIMIT, None, None))];

        let evidence = collect_orphan_refusals(&collected, 200);

        assert_eq!(
            evidence.value().unwrap(),
            &[OrphanRefusalObservation {
                node: "busy-1".into(),
                app: "web".into(),
                namespace: "default".into(),
                instance: "default__web-0".into(),
                process_group: Some(4242),
                refusal: "it has no workload cgroup of its own to stop it by".into(),
                timestamp: 100,
            }]
        );
    }

    #[test]
    fn a_refused_orphan_settles_once_a_later_event_names_its_instance_again() {
        let mut store = crate::bun::events::EventStore::new();
        record_orphan(&mut store, 100, "default__web-0", "refused");
        record_orphan(&mut store, 100, "default__web-1", "refused");
        record_orphan(&mut store, 100, "default__web-2", "refused");
        record_orphan(&mut store, 100, "default__web-3", "killed");
        // web-0's workload was killed by hand, so the instance started again.
        store.record_with_details(
            100,
            EventKind::Restart,
            crate::bun::events::EventSeverity::Warning,
            Some("web".to_string()),
            Some("default".to_string()),
            None,
            "instance default__web-0 restarted".to_string(),
            BTreeMap::from([("instance".to_string(), "default__web-0".to_string())]),
        );
        // A later look at web-1 could stop it after all.
        record_orphan(&mut store, 100, "default__web-1", "killed");
        let collected = vec![node_with_events(store.recent(EVENT_LIMIT, None, None))];

        let evidence = collect_orphan_refusals(&collected, 200);

        let instances: Vec<&str> = evidence
            .value()
            .unwrap()
            .iter()
            .map(|refusal| refusal.instance.as_str())
            .collect();
        assert_eq!(instances, ["default__web-2"]);
    }

    #[test]
    fn orphan_refusals_are_unknown_when_a_node_returned_no_events() {
        let mut node = node_with_events(Vec::new());
        node.events = Err("events: timed out".into());

        let evidence = collect_orphan_refusals(&[node], 200);

        assert!(evidence.value().is_none(), "{evidence:?}");
        assert!(evidence.unknown_reason().unwrap().contains("busy-1"));
    }

    /// #3367 review: a last snapshot the node gave up on stands until the app
    /// starts there again, where the schedule takes it, or somebody takes a
    /// snapshot by hand. Another app's events, and a stop that took its
    /// snapshot, say nothing about it.
    #[test]
    fn a_failed_last_snapshot_stands_until_the_app_starts_or_is_snapshotted() {
        use crate::bun::events::{AuditEvent, EventSeverity, EventStore};
        let mut store = EventStore::new();
        let stop = |store: &mut EventStore, app: &str, failed: bool| {
            let details = if failed {
                BTreeMap::from([
                    ("last_snapshot".to_string(), "failed".to_string()),
                    ("error".to_string(), "/data: disk full".to_string()),
                ])
            } else {
                BTreeMap::new()
            };
            store.record_with_details(
                100,
                EventKind::Stop,
                EventSeverity::Warning,
                Some(app.to_string()),
                Some("default".to_string()),
                Some("busy-1".to_string()),
                format!("{app} stopped"),
                details,
            );
        };
        for app in ["db", "restarted", "by-hand"] {
            stop(&mut store, app, true);
        }
        stop(&mut store, "fine", false);
        store.record(
            100,
            EventKind::Deploy,
            EventSeverity::Info,
            Some("restarted".to_string()),
            Some("default".to_string()),
            None,
            "deployed".to_string(),
        );
        let _ = store.record_audit(AuditEvent {
            timestamp: 100,
            kind: EventKind::Operation,
            severity: EventSeverity::Info,
            action: "snapshot.created".to_string(),
            principal: "alice".to_string(),
            principal_kind: crate::sesame::types::PrincipalKind::Human,
            app: Some("by-hand".to_string()),
            namespace: Some("default".to_string()),
            node: None,
            source_address: None,
            details: BTreeMap::new(),
            message: "snapshot".to_string(),
        });
        let collected = vec![node_with_events(store.recent(EVENT_LIMIT, None, None))];

        let evidence = collect_last_snapshot_failures(&collected, 200);

        assert_eq!(
            evidence.value().unwrap(),
            &[LastSnapshotFailureObservation {
                node: "busy-1".into(),
                app: "db".into(),
                namespace: "default".into(),
                error: "/data: disk full".into(),
                timestamp: 100,
            }]
        );
    }

    /// A busy node's ring: `filler` job completions at `filler_at`, then five
    /// restarts of `web` in the five minutes before `NOW`, read the way
    /// `collect_node` reads it.
    fn busy_ring(filler: usize, filler_at: u64) -> Vec<crate::bun::events::ClusterEvent> {
        use super::super::diagnose::tests::NOW;
        let mut store = crate::bun::events::EventStore::new();
        for job in 0..filler {
            store.record(
                filler_at,
                EventKind::JobCompleted,
                crate::bun::events::EventSeverity::Info,
                Some(format!("job-{job}")),
                Some("default".to_string()),
                None,
                "job completed".to_string(),
            );
        }
        for attempt in 1..=5u64 {
            store.record(
                NOW - 300 + attempt * 10,
                EventKind::Restart,
                crate::bun::events::EventSeverity::Warning,
                Some("web".to_string()),
                Some("default".to_string()),
                None,
                format!("instance default__web-0 restarted (attempt {attempt})"),
            );
        }
        store.recent(EVENT_LIMIT, None, None)
    }

    /// A ring that filled up a day ago still covers the crash-loop window:
    /// its oldest event is older than the window's start, so nothing the
    /// check counts was pushed out (#3004).
    #[test]
    fn a_full_ring_that_reaches_past_the_window_is_complete_restart_evidence() {
        use super::super::diagnose::tests::{NOW, healthy_inputs};
        let events = busy_ring(EVENT_LIMIT * 2, NOW - 24 * 60 * 60);
        assert_eq!(events.len(), EVENT_LIMIT);

        let evidence = collect_restarts(&[node_with_events(events)], NOW);

        assert!(
            evidence.unknown_reason().is_none(),
            "a full ring reaching past the window was judged incomplete: {evidence:?}"
        );
        let mut inputs = healthy_inputs();
        inputs.applications.restarts = evidence;
        let report = crate::relish::wtf::diagnose(&inputs);
        assert!(
            report
                .critical
                .iter()
                .any(|finding| finding.id == "crashloop"),
            "no crashloop finding: {report:?}"
        );
        assert!(
            !report
                .unknown
                .iter()
                .any(|unknown| unknown.source == "restarts"),
            "restarts reported unknown: {report:?}"
        );
    }

    /// A ring that filled up inside the window may have dropped restarts the
    /// check would have counted, so the evidence stays incomplete, with what
    /// was seen kept.
    #[test]
    fn a_full_ring_whose_oldest_event_is_inside_the_window_is_incomplete() {
        use super::super::diagnose::tests::NOW;
        let events = busy_ring(EVENT_LIMIT * 2, NOW - CRASHLOOP_WINDOW_SECONDS);
        assert_eq!(events.len(), EVENT_LIMIT);

        let evidence = collect_restarts(&[node_with_events(events)], NOW);

        let reason = evidence
            .unknown_reason()
            .unwrap_or_else(|| panic!("a ring full inside the window was complete: {evidence:?}"));
        assert!(reason.contains("node busy-1"), "{reason}");
        assert!(reason.contains("1024-entry response limit"), "{reason}");
        assert!(
            reason.contains("inside the 15-minute crash-loop window"),
            "{reason}"
        );
        assert_eq!(evidence.value().map(Vec::len), Some(5));
    }

    /// A ring below the limit holds everything the node still has, however
    /// recent its oldest event.
    #[test]
    fn a_ring_below_the_limit_is_complete_restart_evidence() {
        use super::super::diagnose::tests::NOW;
        let events = busy_ring(10, NOW - 60);
        assert!(events.len() < EVENT_LIMIT);

        let evidence = collect_restarts(&[node_with_events(events)], NOW);

        assert!(evidence.unknown_reason().is_none(), "{evidence:?}");
        assert_eq!(evidence.value().map(Vec::len), Some(5));
    }

    #[test]
    fn failed_restart_collection_stays_unknown() {
        let collected = vec![NodeCollection {
            node_id: "node-1".to_string(),
            reachable: false,
            diagnostics: Err("unused".to_string()),
            events: Err("event ring unreachable".to_string()),
            deploys: Err("unused".to_string()),
            alerts: Err("unused".to_string()),
            faults: Err("unused".to_string()),
            instances: Err("unused".to_string()),
            version: Err("unused".into()),
            council: Err("unused".into()),
            volumes: Err("unused".into()),
        }];

        let evidence = collect_restarts(&collected, 10);

        assert!(evidence.caveat().is_none());
        assert!(evidence.unknown_reason().is_some());
    }

    #[test]
    fn structured_and_plain_error_logs_are_classified() {
        assert!(line_is_error(r#"{"level":"ERROR","message":"boom"}"#));
        assert!(line_is_error("ERROR connection refused"));
        assert!(!line_is_error("request completed"));
    }

    #[tokio::test]
    async fn disk_collection_groups_by_identity_not_matching_capacity() {
        use axum::{Json, Router, routing::get};
        for (identities, usages, expected_count) in [
            ([None, None], [50, 50], 2),
            ([Some("device-a"), Some("device-b")], [50, 50], 2),
            ([Some("device-a"), Some("device-a")], [50, 60], 1),
        ] {
            let mut disks = Vec::new();
            for (index, domain) in ["images", "logs"].into_iter().enumerate() {
                let mut disk = serde_json::json!({"storage_domain":domain, "used_bytes":usages[index], "total_bytes":100, "used_percent":usages[index] as f64});
                if let Some(identity) = identities[index] {
                    disk["filesystem_id"] = identity.into();
                }
                disks.push(disk);
            }
            let snapshot = serde_json::json!({
                "schema_version":1, "node_id":"node-a", "observed_at":10,
                "disks":{"state":"available","observed_at":10,"value":disks},
                "cpu_throttling":{"state":"unsupported","reason":"fixture"},
                "certificates":{"state":"unsupported","reason":"fixture"},
                "backup":{"state":"unsupported","reason":"fixture"},
                "archives_volumes":false,
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let app = Router::new()
                .route(
                    "/v1/health",
                    get(|| async { Json(serde_json::json!({"status":"ok"})) }),
                )
                .route(
                    "/v1/cluster/nodes",
                    get(|| async { Json(Vec::<NodeStatus>::new()) }),
                )
                .route(
                    "/v1/diagnostics",
                    get(move || {
                        let snapshot = snapshot.clone();
                        async move { Json(snapshot) }
                    }),
                );
            let server = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            let inputs = collect(&BunClient::new(&format!("http://{address}")), None)
                .await
                .unwrap();
            server.abort();
            let _ = server.await;
            let disks = inputs.cluster.disks.value().expect("disk evidence");
            assert_eq!(disks.len(), expected_count);
            if expected_count == 1 {
                assert_eq!(disks[0].storage_domains, ["images", "logs"]);
                assert_eq!(disks[0].used_percent, 60.0);
            }
        }
    }

    #[tokio::test]
    async fn missing_council_membership_never_invents_quorum_loss() {
        use axum::{Json, Router, routing::get};
        for (stale_council_flag, empty_answer) in [(false, false), (true, false), (true, true)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let app = Router::new()
                .route(
                    "/v1/cluster/council",
                    get(move || async move {
                        (
                            if empty_answer {
                                axum::http::StatusCode::OK
                            } else {
                                axum::http::StatusCode::SERVICE_UNAVAILABLE
                            },
                            Json(CouncilStatus::default()),
                        )
                    }),
                )
                .route(
                    "/v1/health",
                    get(|| async { Json(serde_json::json!({"status":"ok"})) }),
                )
                .route(
                    "/v1/cluster/nodes",
                    get(move || async move {
                        Json(vec![NodeStatus {
                            unreachable_since_unix_ms: None,
                            labels_unheard: false,
                            node_id: "node-a".into(),
                            address: address.to_string(),
                            api_address: Some(address),
                            state: "alive".into(),
                            incarnation: 0,
                            is_council: stale_council_flag,
                            is_leader: false,
                            labels: BTreeMap::new(),
                        }])
                    }),
                );
            let server = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            let inputs = collect(&BunClient::new(&format!("http://{address}")), None)
                .await
                .unwrap();
            server.abort();
            let _ = server.await;
            assert!(
                inputs.cluster.council.value().is_none(),
                "gossip flags cannot establish configured voters"
            );
            let report = super::super::diagnose(&inputs);
            assert!(
                report
                    .unknown
                    .iter()
                    .any(|finding| finding.source == "council")
            );
            assert!(
                !report
                    .critical
                    .iter()
                    .any(|finding| ["quorum-loss", "no-leader"].contains(&finding.id.as_str()))
            );
        }
    }

    #[test]
    fn builds_come_from_every_node_that_answered_and_name_the_rest() {
        let answered = crate::relish::client::AgentVersion {
            version: "v0.1.1".into(),
            commit: Some("3fcb1fd".into()),
            binary_sha256: Some("aaaa".into()),
            os_version: None,
            os_update: Default::default(),
            runc_version: Some("runc version 1.3.4".into()),
            platform: None,
            compatibility: None,
            node: None,
        };
        let collected = [
            ("node-1", Ok(answered)),
            ("node-2", Err("version: timed out after 10s".to_string())),
        ]
        .map(|(node, version)| NodeCollection {
            node_id: node.into(),
            reachable: true,
            diagnostics: Err("unused".into()),
            events: Err("unused".into()),
            deploys: Err("unused".into()),
            alerts: Err("unused".into()),
            faults: Err("unused".into()),
            instances: Err("unused".into()),
            version,
            council: Err("unused".into()),
            volumes: Err("unused".into()),
        });

        let evidence = collect_builds(&collected, 10);

        let Evidence::Degraded { value, reason, .. } = evidence else {
            panic!("one silent node degrades the evidence: {evidence:?}");
        };
        assert_eq!(value.len(), 1);
        assert_eq!(value[0].node_id, "node-1");
        assert_eq!(value[0].commit.as_deref(), Some("3fcb1fd"));
        assert_eq!(value[0].runc_version.as_deref(), Some("runc version 1.3.4"));
        assert!(reason.contains("node node-2"), "{reason}");
    }

    #[test]
    fn standalone_council_is_an_observed_non_requirement() {
        let evidence = collect_council_evidence(false, &[], Ok(CouncilStatus::default()), 10);
        let council = evidence.value().unwrap();

        assert!(!council.enabled);
    }

    // The cordon evidence (#656).

    fn capacity_node(
        name: &str,
        reasons: &[(CordonReason, &str)],
    ) -> crate::bun::summary::NodeCapacity {
        crate::bun::summary::NodeCapacity {
            node: name.to_string(),
            cordoned: !reasons.is_empty(),
            cordoned_by: reasons
                .iter()
                .map(|(reason, set_by)| NodeCordon {
                    reason: *reason,
                    set_by: set_by.to_string(),
                    set_at_unix_ms: 5_000,
                })
                .collect(),
            ..Default::default()
        }
    }

    fn drain_of(node: &str) -> DrainStatus {
        DrainStatus {
            node: node.to_string(),
            phase: crate::cluster::drain::DrainPhase::Draining,
            set_by: "alice".to_string(),
            owner: crate::cluster::drain::DrainOwner::Operator,
            rollout_hold: None,
            started_at_unix_secs: 7,
            deadline_unix_secs: 1807,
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

    /// #3485: only a rollout that's moving restarts a node, and only one it
    /// has told to. Its own record says when it began and how long it waits.
    #[test]
    fn a_rollout_restarts_the_nodes_it_has_told_to_and_none_once_it_pauses() {
        use crate::os::rollout::{OsNodePhase, OsRolloutPhase};
        use crate::upgrade::types::{ClusterUpgradePhase, ClusterUpgradeState};
        let nodes = ["a", "b", "c"]
            .map(|node| (node.to_string(), "x:1".to_string(), false, "1".to_string()));
        let mut os = crate::os::rollout::plan("os-3", "2", "url", "c", nodes.to_vec(), 50);
        os.phase = OsRolloutPhase::Running;
        os.nodes[0].phase = OsNodePhase::Updating;
        os.nodes[0].since = 100;
        os.nodes[1].phase = OsNodePhase::Draining;
        let updating = os.nodes[0].node_id.clone();
        let expected = NodeRestart {
            by: CordonReason::OsRollout,
            began_at: Some(100),
            allowed_secs: 45 * 60,
        };
        assert_eq!(
            restarting_nodes(Some(&os), None),
            BTreeMap::from([(updating, expected)])
        );
        os.phase = OsRolloutPhase::Paused {
            reason: "a failed".to_string(),
        };
        assert!(restarting_nodes(Some(&os), None).is_empty());

        // As `GET /v1/upgrade/cluster` has it. A paused upgrade still holds
        // the node it told to swap.
        let record = |node: &str, phase: &str, since: serde_json::Value| {
            serde_json::json!({
                "node_id": node, "address": "x:1", "role": "Worker", "from_version": null,
                "phase": phase, "since": since,
            })
        };
        let at = |secs: u64| serde_json::to_value(UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
        let mut upgrade: ClusterUpgradeState = serde_json::from_value(serde_json::json!({
            "upgrade_id": "up-1", "target_version": "0.5.0", "binaries": [], "parallel": 2,
            "direction": "Upgrade", "phase": "UpgradingWorkers", "allow_downgrade": false,
            "nodes": [
                record("a", "Directed", at(200)),
                record("b", "Verifying", serde_json::Value::Null),
                record("c", "Pending", serde_json::Value::Null),
                record("d", "Healthy", at(150)),
            ],
        }))
        .unwrap();
        let restart = |began_at| NodeRestart {
            by: CordonReason::Upgrade,
            began_at,
            allowed_secs: 300,
        };
        assert_eq!(
            restarting_nodes(None, Some(&upgrade)),
            BTreeMap::from([
                ("a".to_string(), restart(Some(200))),
                ("b".to_string(), restart(None)),
            ])
        );
        upgrade.phase = ClusterUpgradePhase::Paused {
            reason: "a failed".to_string(),
        };
        assert!(restarting_nodes(None, Some(&upgrade)).is_empty());
    }

    #[test]
    fn cordons_are_the_capacity_views_marks_with_each_drain_beside_its_node() {
        let capacity = ClusterCapacity {
            nodes: vec![
                capacity_node("a", &[]),
                capacity_node("b", &[(CordonReason::Operator, "bob")]),
                capacity_node("c", &[(CordonReason::Drain, "alice")]),
            ],
            not_reporting: vec!["d".to_string()],
            not_reporting_cordons: Default::default(),
        };
        assert_eq!(drain_candidates(&capacity), ["c", "d"]);

        let cordons = collect_cordons(
            Ok(capacity),
            vec![
                ("c".to_string(), Ok(Some(drain_of("c")))),
                ("d".to_string(), Ok(None)),
            ],
            &BTreeMap::new(),
            9,
        );

        let Evidence::Available { value, .. } = cordons else {
            panic!("{cordons:?}");
        };
        assert_eq!(
            value
                .iter()
                .map(|cordon| (cordon.node_id.as_str(), cordon.drain.is_some()))
                .collect::<Vec<_>>(),
            [("b", false), ("c", true)],
            "a is not cordoned and d is not draining"
        );
        assert_eq!(value[0].cordoned_by[0].set_by, "bob");
    }

    /// A drained node that has stopped reporting is left out of the
    /// capacity view; its drain still says it's cordoned, and by whom.
    #[test]
    fn a_draining_node_with_no_fresh_report_is_cordoned_by_its_drain() {
        let capacity = ClusterCapacity {
            nodes: vec![capacity_node("a", &[])],
            not_reporting: vec!["d".to_string()],
            not_reporting_cordons: Default::default(),
        };
        let cordons = collect_cordons(
            Ok(capacity),
            vec![("d".to_string(), Ok(Some(drain_of("d"))))],
            &BTreeMap::new(),
            9,
        );
        let value = cordons.value().unwrap();
        assert_eq!(value.len(), 1);
        assert_eq!(value[0].node_id, "d");
        assert_eq!(
            value[0].cordoned_by,
            [NodeCordon {
                reason: CordonReason::Drain,
                set_by: "alice".to_string(),
                set_at_unix_ms: 7_000,
            }]
        );
    }

    /// #3215: a node the OS rollout holds through its reboot, back with no
    /// fresh report yet, carries the record's own marks, the rollout's
    /// among them, not one made up from its drain.
    #[test]
    fn a_node_with_no_fresh_report_carries_the_records_marks() {
        let marks = vec![
            NodeCordon {
                reason: CordonReason::Drain,
                set_by: "OS rollout os-1".to_string(),
                set_at_unix_ms: 7_000,
            },
            NodeCordon {
                reason: CordonReason::OsRollout,
                set_by: "OS rollout os-1".to_string(),
                set_at_unix_ms: 7_000,
            },
        ];
        let capacity = ClusterCapacity {
            nodes: vec![capacity_node("a", &[])],
            not_reporting: vec!["d".to_string()],
            not_reporting_cordons: BTreeMap::from([("d".to_string(), marks.clone())]),
        };
        let cordons = collect_cordons(
            Ok(capacity),
            vec![("d".to_string(), Ok(Some(drain_of("d"))))],
            &BTreeMap::new(),
            9,
        );
        let value = cordons.value().unwrap();
        assert_eq!(value.len(), 1);
        assert_eq!(value[0].node_id, "d");
        assert_eq!(value[0].cordoned_by, marks);
        assert!(value[0].drain.is_some());
    }

    /// The review of #3120: a node whose drain couldn't be read is left
    /// out, so `wtf` gives it no OK note beside the UNKNOWN row; the other
    /// cordoned nodes stay.
    #[test]
    fn a_drain_that_cannot_be_read_degrades_the_cordons_and_leaves_its_node_out() {
        let capacity = ClusterCapacity {
            nodes: vec![
                capacity_node("b", &[(CordonReason::Operator, "bob")]),
                capacity_node("c", &[(CordonReason::Drain, "alice")]),
            ],
            not_reporting: Vec::new(),
            not_reporting_cordons: Default::default(),
        };
        let cordons = collect_cordons(
            Ok(capacity),
            vec![(
                "c".to_string(),
                Err("drain status of c: no leader".to_string()),
            )],
            &BTreeMap::new(),
            9,
        );
        let Evidence::Degraded { value, reason, .. } = cordons else {
            panic!("{cordons:?}");
        };
        assert_eq!(reason, "drain status of c: no leader");
        assert_eq!(
            value
                .iter()
                .map(|cordon| cordon.node_id.as_str())
                .collect::<Vec<_>>(),
            ["b"]
        );
    }

    /// The drains are read a few at a time, however many nodes are asked.
    #[tokio::test]
    async fn drain_reads_are_capped_at_a_few_at_once() {
        use axum::{Router, http::StatusCode, routing::get};
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NOW: AtomicUsize = AtomicUsize::new(0);
        static MOST: AtomicUsize = AtomicUsize::new(0);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/v1/nodes/{node}/drain",
            get(|| async {
                let now = NOW.fetch_add(1, Ordering::SeqCst) + 1;
                MOST.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(50)).await;
                NOW.fetch_sub(1, Ordering::SeqCst);
                StatusCode::NOT_FOUND
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let client = BunClient::new(&format!("http://{address}"));
        let nodes: Vec<String> = (0..40).map(|index| format!("node-{index}")).collect();

        let drains = read_drains(&client, nodes).await;

        assert_eq!(drains.len(), 40);
        assert!(drains.iter().all(|(_, drain)| drain == &Ok(None)));
        let most = MOST.load(Ordering::SeqCst);
        assert!(
            (2..=DRAIN_READS_AT_ONCE).contains(&most),
            "{most} reads at once"
        );
        server.abort();
    }

    #[test]
    fn a_refused_capacity_read_is_unknown_and_says_which_credential_it_needs() {
        let refused = collect_cordons(
            Err("cluster capacity: API error (status 403): scoped token".to_string()),
            Vec::new(),
            &BTreeMap::new(),
            9,
        );
        assert_eq!(
            refused.unknown_reason(),
            Some(
                "cluster capacity: API error (status 403): scoped token (cordons and drains \
                 need an unscoped credential)"
            )
        );
        let down = collect_cordons(
            Err("cluster capacity: no leader".to_string()),
            Vec::new(),
            &BTreeMap::new(),
            9,
        );
        assert_eq!(down.unknown_reason(), Some("cluster capacity: no leader"));
    }

    /// The leader answers 404 for a node with no drain: that's "not
    /// draining", not a failed read.
    #[tokio::test]
    async fn a_node_the_leader_says_is_not_draining_has_no_drain() {
        use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/v1/nodes/{node}/drain",
            get(
                |axum::extract::Path(node): axum::extract::Path<String>| async move {
                    match node.as_str() {
                        "c" => Json(drain_of("c")).into_response(),
                        "broken" => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                        _ => (
                            StatusCode::NOT_FOUND,
                            Json(serde_json::json!({"error": "isn't being drained"})),
                        )
                            .into_response(),
                    }
                },
            ),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let client = BunClient::new(&format!("http://{address}"));

        assert_eq!(read_drain(&client, "c").await, Ok(Some(drain_of("c"))));
        assert_eq!(read_drain(&client, "d").await, Ok(None));
        let failed = read_drain(&client, "broken").await.unwrap_err();
        assert!(failed.starts_with("drain status of broken:"), "{failed}");
        server.abort();
    }
}
