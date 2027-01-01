//! Node information routes: health, readiness, version, capabilities,
//! diagnostics, desired apps and the path probe.

use std::collections::{HashMap, HashSet};

use super::*;

/// Liveness check. Also says whether this node is an unfenced voter of a
/// council (#694): `relish council recover` probes every voter a stopped
/// node's stores name, before it starts a rival council, and has no token
/// to ask anything that needs one. Gossip already advertises council
/// membership, so this reveals nothing new.
pub(super) async fn health_handler(State(state): State<ApiState>) -> impl IntoResponse {
    let council_voter = state
        .council
        .as_deref()
        .is_some_and(serves_as_council_voter);
    Json(serde_json::json!({ "status": "ok", "council_voter": council_voter }))
}

/// Whether `council` holds a voter's seat in its membership and isn't
/// fenced. A restarting voter still probing its peers counts: it is about
/// to serve the council it belongs to.
pub(super) fn serves_as_council_voter(council: &crate::council::CouncilNode) -> bool {
    if council
        .recovery_fence()
        .is_some_and(|fence| fence.is_fenced())
    {
        return false;
    }
    let metrics = council.metrics();
    let metrics = metrics.borrow();
    let own_id = metrics.id;
    metrics
        .membership_config
        .membership()
        .voter_ids()
        .any(|id| id == own_id)
}

/// Return live critical-subsystem evidence. Unlike `/v1/health`, this is an
/// authenticated scheduling signal and returns 503 while the node is fenced.
pub(super) async fn readiness_handler(State(state): State<ApiState>) -> Response {
    let evidence = state.readiness.snapshot().await;
    let status = if evidence.ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(evidence)).into_response()
}

/// Report the running binary version (public, dependency-free, fast).
///
/// The upgrade orchestrator polls this to decide whether a node has
/// reached its target version, so it must answer even when the agent
/// loop is busy — hence direct manager access, not an AgentCommand.
/// `GET /v1/capabilities` — what this node has wired up.
///
/// The `Option` fields on `ApiState` are the source of truth for the
/// subsystems: a `None` there means the subsystem was never built, which is
/// exactly what a caller needs to distinguish from "built but failing".
pub(super) async fn capabilities_handler(State(state): State<ApiState>) -> impl IntoResponse {
    Json(local_capability_report(&state).await)
}

pub(super) async fn local_capability_report(
    state: &ApiState,
) -> crate::bun::capabilities::ClusterCapabilities {
    let wired = crate::bun::capabilities::WiredSubsystems {
        metrics: state.mayo.is_some(),
        logs: state.log_store.is_some(),
        rollups: state.rollup_store.is_some(),
        council: state.council.is_some(),
        registry: state.pickle_catalog.is_some(),
        events: state.events.is_some(),
        upgrade: state.upgrade.is_some(),
        member_count: match &state.membership {
            Some(members) => Some(members.read().await.len() as u32),
            None => None,
        },
    };
    let (readiness, placement) = state.readiness.snapshots().await;
    let gossip_fresh = readiness.subsystems.iter().any(|subsystem| {
        subsystem.name == "cluster:gossip"
            && subsystem.state == crate::bun::readiness::SubsystemState::Ready
    });
    let raft_fresh = readiness.subsystems.iter().any(|subsystem| {
        subsystem.name == "cluster:raft-rpc"
            && subsystem.state == crate::bun::readiness::SubsystemState::Ready
    });
    let members = match &state.membership {
        Some(membership) if !state.static_capabilities.cluster_mode || gossip_fresh => {
            Some(membership.read().await.clone())
        }
        Some(_) => None,
        None if state.static_capabilities.cluster_mode => None,
        None => Some(Vec::new()),
    };
    let membership_count = members.as_ref().map(|members| {
        let includes_self = members
            .iter()
            .any(|member| member.node_id.0 == state.static_capabilities.node_id);
        (members.len() + usize::from(!includes_self))
            .try_into()
            .unwrap_or(u32::MAX)
    });
    let council_quorum = match (&state.council, &members) {
        (Some(council), Some(members)) if raft_fresh => Some(council_has_live_quorum(
            council,
            members,
            &state.static_capabilities.node_id,
        )),
        (None, _) if !state.static_capabilities.cluster_mode => Some(false),
        _ => None,
    };
    let cluster_id = match &state.council {
        Some(council) => {
            let security = council.security_state().await;
            security
                .active_ca(crate::sesame::types::CaRole::Root)
                .map(|root| {
                    let digest = ring::digest::digest(&ring::digest::SHA256, &root.certificate_der);
                    format!("sha256:{}", hex::encode(digest.as_ref()))
                })
        }
        None => None,
    };
    let mut wired = wired;
    wired.member_count = membership_count;
    // Probe now rather than trust startup: the host may have enabled the cpu
    // and memory controllers (#2242), or installed Buildah, since.
    let policy = &state.static_capabilities.test_policy;
    let (node_pressure, buildah) = tokio::join!(
        crate::smoker::node_pressure::probe(crate::smoker::node_pressure::NodePressureLimits {
            max_cpu_percentage: policy.max_node_pressure_cpu_percent,
            max_memory_percentage: policy.max_node_pressure_memory_percent,
        }),
        crate::bun::build_runner::reported_buildah(),
    );
    crate::bun::capabilities::ClusterCapabilities::derive_with_observations(
        &state.static_capabilities,
        &wired,
        crate::bun::capabilities::CapabilityObservations {
            readiness: Some(readiness),
            placement: Some(placement),
            cluster_id,
            council_quorum,
            node_pressure: Some(node_pressure),
            buildah,
        },
    )
}

pub(super) fn council_has_live_quorum(
    council: &crate::council::CouncilNode,
    members: &[NodeMembershipInfo],
    self_node_id: &str,
) -> bool {
    let metrics = council.metrics().borrow().clone();
    let voters: std::collections::BTreeSet<u64> =
        metrics.membership_config.membership().voter_ids().collect();
    if voters.is_empty() || metrics.current_leader.is_none() {
        return false;
    }
    let live: std::collections::BTreeSet<u64> = members
        .iter()
        .map(|member| crate::cluster::identity::raft_id_from_name(&member.node_id.0))
        .chain(std::iter::once(
            crate::cluster::identity::raft_id_from_name(self_node_id),
        ))
        .collect();
    voters.iter().filter(|id| live.contains(id)).count() > voters.len() / 2
}

pub(super) async fn cluster_capabilities_handler(
    State(state): State<ApiState>,
) -> Json<crate::bun::capabilities::ClusterCapabilityReport> {
    Json(collect_cluster_capabilities(&state).await)
}

/// This node's capability report and every live peer's, or why a peer's is
/// missing, within one shared deadline.
pub(super) async fn collect_cluster_capabilities(
    state: &ApiState,
) -> crate::bun::capabilities::ClusterCapabilityReport {
    let started = std::time::SystemTime::now();
    let deadline =
        tokio::time::Instant::now() + crate::bun::capabilities::CLUSTER_COLLECTION_TIMEOUT;
    let local = local_capability_report(state).await;
    let mut nodes = vec![
        crate::bun::capabilities::CollectedNodeCapability::Evidence {
            node_id: local.node_id.clone(),
            address: "local".to_string(),
            report: Box::new(local),
        },
    ];
    let members = match &state.membership {
        Some(membership) => membership.read().await.clone(),
        None => Vec::new(),
    };
    let peers = members
        .into_iter()
        .filter(|member| member.node_id.0 != state.static_capabilities.node_id)
        .map(|member| {
            let cluster_http = state.cluster_http.clone();
            let service_token = state.service_token.clone();
            async move {
                crate::bun::capabilities::collect_peer_capability(
                    &cluster_http,
                    service_token.as_deref(),
                    &member.node_id.0,
                    member.address,
                    deadline,
                )
                .await
            }
        });
    nodes.extend(futures_util::future::join_all(peers).await);
    nodes.sort_by(|left, right| {
        collected_capability_node_id(left).cmp(collected_capability_node_id(right))
    });

    crate::bun::capabilities::ClusterCapabilityReport {
        schema_version: crate::bun::capabilities::CAPABILITY_SCHEMA_VERSION,
        collected_by: state.static_capabilities.node_id.clone(),
        observed_at_unix_ms: system_time_millis(started),
        deadline_at_unix_ms: system_time_millis(
            started + crate::bun::capabilities::CLUSTER_COLLECTION_TIMEOUT,
        ),
        nodes,
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DiagnosticsQuery {
    pub(super) window_seconds: Option<u64>,
}

/// `GET /v1/diagnostics` — bounded local evidence for `relish wtf`.
///
/// CPU throttling is read from the metrics this node stored over the last
/// `window_seconds` (#2847), not sampled live, so a peak that has ended
/// still shows and the request doesn't wait. The window is 60 s to an
/// hour; twenty minutes is the default, what `relish wtf` reads (#2880).
///
/// A caller scoped to some apps or namespaces reads the throttling and
/// latency of the instances in its scope, as `/v1/diagnostics/apps` and
/// `/v1/top` answer it. The node's own evidence (disks, its certificate,
/// the backup loop) names no tenant and is the same for every caller. The
/// node relay forwards this route with the caller's own credential, so the
/// node that answers is the one that filters.
pub(super) async fn diagnostics_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    live_identity: Option<axum::Extension<crate::sesame::credentials::LiveNodeIdentity>>,
    renewal: Option<axum::Extension<crate::sesame::renewal_worker::RenewalMonitor>>,
    backup: Option<axum::Extension<crate::council::backup::BackupMonitor>>,
    State(state): State<ApiState>,
    Query(query): Query<DiagnosticsQuery>,
) -> Json<crate::bun::diagnostics::LocalDiagnosticSnapshot> {
    use crate::bun::diagnostics::{DiagnosticSource, LocalDiagnosticSnapshot};

    let window_seconds = query
        .window_seconds
        .unwrap_or(crate::bun::diagnostics::CPU_THROTTLE_WINDOW_SECONDS)
        .clamp(60, 3600);
    let first_observed_at = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let storage_paths = state.static_capabilities.diagnostics.storage_paths.clone();
    let disk_task = tokio::task::spawn_blocking(move || {
        crate::bun::diagnostics::collect_disk_usage(&storage_paths, first_observed_at)
    });

    let auth = auth.as_deref();
    let cpu_throttling = scope_instance_evidence(
        local_cpu_throttling(&state, window_seconds, first_observed_at).await,
        |row| crate::sesame::auth::authorize_scoped(auth, &row.app, &row.namespace).is_ok(),
    );
    let latency = scope_instance_evidence(
        local_latency(&state, window_seconds, first_observed_at).await,
        |row| crate::sesame::auth::authorize_scoped(auth, &row.app, &row.namespace).is_ok(),
    );

    let observed_at = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let disks = match disk_task.await {
        Ok(disks) => disks,
        Err(error) => DiagnosticSource::Unavailable {
            reason: format!("disk capacity collector failed: {error}"),
        },
    };
    let certificates = match live_identity {
        Some(identity) => {
            let current = identity.snapshot();
            let worker_state = renewal.as_ref().map(|monitor| monitor.state());
            let rotation_state = if std::time::SystemTime::now() >= current.not_after {
                "expired"
            } else {
                worker_state.map_or("manual", |state| state.as_str())
            };
            let automatic_rotation = worker_state
                .is_some_and(|state| state != crate::sesame::renewal_worker::RenewalState::Stopped);
            match crate::bun::diagnostics::public_certificate_metadata(
                "node",
                &current.node_id,
                &current.certificate_der,
                rotation_state,
                automatic_rotation,
            ) {
                Ok(metadata) => DiagnosticSource::Available {
                    observed_at,
                    value: vec![metadata],
                },
                Err(reason) => DiagnosticSource::Unavailable { reason },
            }
        }
        None => match &state.static_capabilities.diagnostics.node_certificate {
            Some(certificate) => DiagnosticSource::Available {
                observed_at,
                value: vec![certificate.clone()],
            },
            None if !state.static_capabilities.identity => DiagnosticSource::Unsupported {
                reason: "workload identity issuance is disabled and no node mTLS leaf is loaded"
                    .to_string(),
            },
            None => DiagnosticSource::Unavailable {
                reason:
                    "identity issuance is enabled but no safe certificate inventory is available"
                        .to_string(),
            },
        },
    };

    // Copied out of the watch borrow in one statement (CLAUDE.md).
    let backup = match backup {
        Some(axum::Extension(monitor)) => DiagnosticSource::Available {
            observed_at,
            value: monitor.0.borrow().clone(),
        },
        None => DiagnosticSource::Unsupported {
            reason: "a standalone node has no council to back up".to_string(),
        },
    };

    let image_store = &state.static_capabilities.diagnostics.image_store;
    let image_collection = match image_store.problem() {
        Some((problem, since)) => Some(crate::bun::diagnostics::ImageCollectionEvidence {
            problem,
            since,
            unpacked_bytes: image_store.unpacked_total().await.unwrap_or_default(),
        }),
        None => None,
    };

    Json(LocalDiagnosticSnapshot {
        schema_version: crate::bun::diagnostics::LOCAL_DIAGNOSTIC_SCHEMA_VERSION,
        node_id: state.static_capabilities.node_id.clone(),
        observed_at,
        disks,
        cpu_throttling,
        latency,
        certificates,
        backup,
        export_holds: state.static_capabilities.diagnostics.export_holds.current(),
        image_collection,
        move_fence: crate::moves::fence::problem(&state.static_capabilities.node_id)
            .map(|(problem, since)| crate::bun::diagnostics::MoveFenceEvidence { problem, since }),
        archives_volumes: state.static_capabilities.diagnostics.archives_volumes,
    })
}

/// Keep the rows of per-instance evidence that `visible` allows. A source
/// that couldn't be read says so to every caller.
fn scope_instance_evidence<T>(
    mut source: crate::bun::diagnostics::DiagnosticSource<Vec<T>>,
    visible: impl Fn(&T) -> bool,
) -> crate::bun::diagnostics::DiagnosticSource<Vec<T>> {
    use crate::bun::diagnostics::DiagnosticSource;
    if let DiagnosticSource::Available { value, .. } | DiagnosticSource::Degraded { value, .. } =
        &mut source
    {
        value.retain(visible);
    }
    source
}

/// This node's instances' CPU throttling over the last `window_seconds`,
/// from its metrics store (#2847).
async fn local_cpu_throttling(
    state: &ApiState,
    window_seconds: u64,
    now: u64,
) -> crate::bun::diagnostics::DiagnosticSource<Vec<crate::bun::diagnostics::CpuThrottleEvidence>> {
    use crate::bun::diagnostics::{
        DiagnosticSource, cpu_throttle_history, drop_departed_apps, read_cpu_limits,
    };
    use crate::mayo::collector::{
        CPU_PERIODS_METRIC, CPU_THROTTLED_PERIODS_METRIC, CPU_THROTTLED_SECONDS_METRIC,
    };
    let Some(mayo) = &state.mayo else {
        return DiagnosticSource::Unavailable {
            reason: "this node keeps no metrics store".to_string(),
        };
    };
    let since = now.saturating_sub(window_seconds);
    // Copy a snapshot under the read guard, in one statement, and query it
    // after (#2530).
    let snapshot = mayo.read().await.snapshot_since(since).await;
    let rows = match snapshot {
        Ok(snapshot) => {
            snapshot
                .query_names_since(
                    &[
                        CPU_PERIODS_METRIC,
                        CPU_THROTTLED_PERIODS_METRIC,
                        CPU_THROTTLED_SECONDS_METRIC,
                    ],
                    since,
                )
                .await
        }
        Err(error) => Err(error),
    };
    let rows = match rows {
        Ok(rows) => rows,
        Err(error) => {
            return DiagnosticSource::Unavailable {
                reason: format!("could not read the stored CPU throttling counters: {error}"),
            };
        }
    };
    if rows.is_empty() && !state.static_capabilities.cgroup_faults {
        return DiagnosticSource::Unsupported {
            reason: "CPU throttling needs Linux cgroup v2's cpu controller".to_string(),
        };
    }
    // A deleted app's counters stay in the store for the whole lookback;
    // only apps with an instance here now are reported (#3369). Without the
    // instance list, nothing is dropped: a stale row beats a missing one.
    let statuses = local_statuses(state).await;
    let limits = read_cpu_limits(statuses.as_deref().unwrap_or_default()).await;
    let mut value = cpu_throttle_history(&rows, window_seconds, &limits);
    if let Ok(statuses) = &statuses {
        let present = statuses
            .iter()
            .map(|status| (status.namespace.clone(), status.app_name.clone()))
            .collect();
        value = drop_departed_apps(value, &present);
    }
    DiagnosticSource::Available {
        observed_at: now,
        value,
    }
}

/// This node's instances' latency histograms over the last
/// `window_seconds`, minute by minute, from its metrics store (#2849).
/// Only `_bucket` series whose name reads as latency are read, so the
/// query stays small however many histograms the apps export.
async fn local_latency(
    state: &ApiState,
    window_seconds: u64,
    now: u64,
) -> crate::bun::diagnostics::DiagnosticSource<Vec<crate::bun::diagnostics::LatencyEvidence>> {
    use crate::bun::diagnostics::{DiagnosticSource, latency_history};
    let Some(mayo) = &state.mayo else {
        return DiagnosticSource::Unavailable {
            reason: "this node keeps no metrics store".to_string(),
        };
    };
    let since = now.saturating_sub(window_seconds);
    // Copy a snapshot under the read guard, in one statement, and query it
    // after (#2530).
    let snapshot = mayo.read().await.snapshot_since(since).await;
    let rows = match snapshot {
        Ok(snapshot) => stored_latency_rows(&snapshot, since).await,
        Err(error) => Err(format!("could not read the metrics store: {error}")),
    };
    match rows {
        Ok(rows) => DiagnosticSource::Available {
            observed_at: now,
            value: latency_history(&rows),
        },
        Err(reason) => DiagnosticSource::Unavailable { reason },
    }
}

/// The rows since `since` in `snapshot` of every `_bucket` series whose
/// name reads as latency, for `/v1/diagnostics` and `relish top` (#2849).
/// Only those are read, so the query stays small however many histograms
/// the apps export. The error says what couldn't be read.
pub(super) async fn stored_latency_rows(
    snapshot: &crate::mayo::store::MetricsSnapshot,
    since: u64,
) -> Result<Vec<(u64, String, String, f64)>, String> {
    let names = snapshot
        .metric_names_since(since)
        .await
        .map_err(|error| format!("could not read the stored latency histograms: {error}"))?;
    let buckets: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|name| {
            name.strip_suffix("_bucket").is_some_and(|base| {
                crate::mayo::series::pick_latency_histogram(std::iter::once(base)).is_some()
            })
        })
        .collect();
    if buckets.is_empty() {
        return Ok(Vec::new());
    }
    snapshot
        .query_names_since(&buckets, since)
        .await
        .map_err(|error| format!("could not read the stored latency histograms: {error}"))
}

/// `GET /v1/diagnostics/apps` — desired replicas and scheduler coverage.
pub(super) async fn desired_apps_handler(
    State(state): State<ApiState>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    known: Option<axum::Extension<KnownMembers>>,
    headers: HeaderMap,
) -> Response {
    // Either marker means another node forwarded this read here; it is
    // never forwarded again.
    let source = if headers.contains_key(DESIRED_APPS_FORWARDED_HEADER)
        || headers.contains_key(LEADER_FORWARDED_HEADER)
    {
        DesiredAppsSource::ForwardedRequest
    } else {
        DesiredAppsSource::Caller(directory.as_deref())
    };
    match gather_desired_apps(&state, source, known.as_deref()).await {
        Ok(apps) => Json(filter_desired_apps_for_scope(apps, auth.as_deref())).into_response(),
        Err(error) => unavailable_response(error),
    }
}

/// Desired replicas (the autoscaler's count for an app it has scaled),
/// placements, any quota block and any volume home it waits for, for every
/// app the council knows, sorted by namespace and name.
///
/// `live` names the cluster's live members; `None` when this node can't
/// tell, and then no app is reported as waiting for its volume home.
pub(crate) fn council_app_evidence(
    desired: &crate::council::types::DesiredState,
    live: Option<&HashSet<String>>,
    known: &LeaderKnowledge,
) -> Vec<crate::bun::diagnostics::DesiredAppEvidence> {
    let live_nodes = live.map_or(1, |live| live.len().max(1));
    let now_unix_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    let mut apps = desired
        .apps
        .iter()
        .map(|(app_id, spec)| {
            // The autoscaler's override is the count the scheduler targets
            // (`effective_replicas`), so it's the one to judge against
            // (#2895). The council drops it when the spec re-declares the
            // count or loses `[autoscale]`. A stopped app runs nothing for the
            // autoscaler to judge, so it shows its file's count (maintainer
            // decision, 10 December 2026).
            let override_replicas = desired
                .autoscale_overrides
                .iter()
                .find(|(app, _)| *app == app_id.to_string())
                .map(|(_, replicas)| *replicas);
            let home_heard_unix_ms = known
                .home_heard_unix_ms
                .get(app_id)
                .copied()
                .unwrap_or(now_unix_secs.saturating_mul(1000));
            crate::bun::diagnostics::DesiredAppEvidence {
                moving_copies: crate::moves::moving_copies(&desired.moves, app_id),
                app: app_id.name.clone(),
                namespace: app_id.namespace.clone(),
                desired_replicas: override_replicas
                    .filter(|_| !desired.stopped_apps.contains(app_id))
                    .unwrap_or_else(|| {
                        crate::bun::diagnostics::desired_replica_count(spec.replicas, live_nodes)
                    }),
                scheduled_replicas: desired.scheduling.get(app_id).map_or(0, |placements| {
                    placements.len().try_into().unwrap_or(u32::MAX)
                }),
                placements: desired.scheduling.get(app_id).map_or_else(
                    Default::default,
                    |placements| {
                        let mut per_node = std::collections::BTreeMap::new();
                        for placement in placements {
                            *per_node.entry(placement.node_id.0.clone()).or_insert(0u32) += 1;
                        }
                        per_node
                    },
                ),
                service_port: spec.port,
                volume_held_on: crate::cluster::volume_hold::held_nodes(desired, app_id),
                blocked: desired.quota_blocked.get(app_id).cloned(),
                volume_home_away: live.and_then(|live| {
                    crate::cluster::orchestrate::volume_home_away(desired, app_id, spec, live)
                        .map(|node| node.0)
                }),
                volume_home_unheard: crate::cluster::orchestrate::volume_home_unheard(
                    desired,
                    app_id,
                    spec,
                    &known.labels_unheard_secs,
                ),
                unschedulable: desired.unschedulable.get(app_id).copied(),
                volume_homes: crate::cluster::orchestrate::volume_homes(desired, app_id, spec)
                    .into_iter()
                    .map(|node| node.0)
                    .collect(),
                managed_volumes: crate::bun::volume_retirement::declared_managed_volumes(spec),
                stopped: desired.stopped_apps.contains(app_id),
                force_stopped_on: crate::cluster::drain::force_stopped_on(desired, app_id, spec),
                rollout_failed: desired.rollouts.get(app_id).and_then(|rollouts| {
                    rollouts
                        .failed_for(&crate::meat::deploy_types::rollout_fingerprint(spec))
                        .cloned()
                }),
                rollout_waiting_on: live.map_or_else(Vec::new, |live| {
                    crate::cluster::rollout::rollout_waits(desired, app_id, live, now_unix_secs)
                }),
                drain_waiting: crate::cluster::drain::waiting_for_a_node(desired, app_id, spec),
                owner: spec.owner.clone(),
                cpu_autoscale: crate::bun::diagnostics::CpuAutoscaleEvidence::for_spec(
                    spec,
                    override_replicas,
                ),
                standby: crate::standby::evidence::evidence(
                    &desired.standbys,
                    app_id,
                    spec,
                    desired
                        .scheduling
                        .get(app_id)
                        .and_then(|placements| placements.first())
                        .map(|placement| &placement.node_id),
                    now_unix_secs.saturating_mul(1000),
                    home_heard_unix_ms,
                )
                .map(|mut standby| {
                    let failover = crate::standby::evidence::failover_evidence(
                        desired,
                        app_id,
                        home_heard_unix_ms,
                        &known.fencing,
                        live,
                    );
                    standby.withheld = failover.withheld;
                    standby.failover_stuck = failover.stuck;
                    standby.no_failover = failover.no_failover;
                    standby
                }),
                last_rehearsal: desired
                    .rehearsals
                    .latest(
                        app_id,
                        &desired.test_leases,
                        now_unix_secs.saturating_mul(1_000),
                    )
                    .as_ref()
                    .map(crate::rehearsal::LastRehearsal::from),
            }
        })
        .collect::<Vec<_>>();
    apps.sort_by(|left, right| (&left.namespace, &left.app).cmp(&(&right.namespace, &right.app)));
    apps
}

/// Marks a desired-apps read a non-leader has already forwarded, so two nodes
/// that disagree about the leader can't pass it back and forth.
pub(super) const DESIRED_APPS_FORWARDED_HEADER: &str = "x-reliaburger-desired-apps-forwarded";

/// How long a non-leader waits for the leader's desired-apps answer.
const DESIRED_APPS_FORWARD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Who is asking for desired apps, which decides what a non-leader may do.
#[derive(Clone, Copy)]
pub(super) enum DesiredAppsSource<'a> {
    /// A caller on this node (CLI, dashboard). A non-leader forwards to the
    /// leader, found through the gossip directory when there is one.
    Caller(Option<&'a LeaderDirectory>),
    /// Another node already forwarded this read; never forward it again.
    ForwardedRequest,
}

/// Desired replicas and scheduler coverage, from the current leader.
///
/// Only a leader that still holds a quorum answers from its own state. A
/// worker outside Raft has an empty, unreplicated state machine, so its own
/// view would claim the cluster runs nothing (#436). Any other node forwards
/// the read to the leader, so `relish apps` and the dashboard work from
/// every node, and reports an error when no leader answers.
pub(super) async fn gather_desired_apps(
    state: &ApiState,
    source: DesiredAppsSource<'_>,
    members: Option<&KnownMembers>,
) -> Result<Vec<crate::bun::diagnostics::DesiredAppEvidence>, String> {
    let apps = if let Some(council) = &state.council {
        if !confirmed_lease_leader(council).await {
            return match source {
                DesiredAppsSource::Caller(directory) => {
                    desired_apps_from_leader(state, council, directory).await
                }
                DesiredAppsSource::ForwardedRequest => Err(
                    "this node was named the leader but isn't; retry once the election settles"
                        .into(),
                ),
            };
        }
        let desired = council.desired_state().await;
        let live = match &state.membership {
            Some(membership) => {
                let mut live: HashSet<String> = membership
                    .read()
                    .await
                    .iter()
                    .map(|member| member.node_id.0.clone())
                    .collect();
                // The node answering is live, whether or not its own table
                // lists it.
                if !state.static_capabilities.node_id.is_empty() {
                    live.insert(state.static_capabilities.node_id.clone());
                }
                Some(live)
            }
            None => None,
        };
        let known = leader_knowledge(state, council, &desired, members).await;
        council_app_evidence(&desired, live.as_ref(), &known)
    } else {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let (response, receiver) = oneshot::channel();
            state
                .cmd_tx
                .send(AgentCommand::DesiredApps { response })
                .await
                .map_err(|_| "agent unavailable".to_string())?;
            receiver
                .await
                .map_err(|_| "agent dropped desired-app response".to_string())
        })
        .await
        .map_err(|_| "desired-app query timed out".to_string())??
    };
    Ok(apps)
}

/// What the leader knows that the council's state doesn't say, for its
/// evidence about standby copies.
#[derive(Debug, Default)]
pub(crate) struct LeaderKnowledge {
    /// What the nodes' reports say of their fencing.
    fencing: crate::standby::failover::FencingMap,
    /// When each app with a standby was last heard from, on this node's
    /// clock: its home's last lease renewal, or this leader's takeover. An
    /// app that isn't here is judged as heard from now.
    home_heard_unix_ms: HashMap<crate::meat::types::AppId, u64>,
    /// The live nodes whose labels this node hasn't heard, each with how many
    /// seconds ago it learned they're in the cluster.
    pub(crate) labels_unheard_secs: HashMap<crate::meat::NodeId, u64>,
}

/// [`LeaderKnowledge`] now. Only a node that has just confirmed it leads may
/// ask: what it heard means nothing once another node grants the leases.
///
/// It only reads. In a term the failover loop hasn't started counting in,
/// every home counts as heard from now, until the loop's next round.
pub(super) async fn leader_knowledge(
    state: &ApiState,
    council: &crate::council::CouncilNode,
    desired: &crate::council::types::DesiredState,
    members: Option<&KnownMembers>,
) -> LeaderKnowledge {
    let fencing = fencing_now(state);
    let labels_unheard_secs = match members {
        Some(members) => members.labels_unheard_secs(std::time::Instant::now()).await,
        None => HashMap::new(),
    };
    let contacts = council.writer_contacts().lock().await;
    let term = council.current_term();
    let now = std::time::Instant::now();
    let now_ms = crate::mustard::stats::now_unix_ms();
    let home_heard_unix_ms = crate::standby::failover::candidates(desired, false)
        .into_iter()
        .map(|change| {
            let silence = contacts
                .silence_in_term(term, &change.replica(), now)
                .as_millis();
            let heard = now_ms.saturating_sub(u64::try_from(silence).unwrap_or(u64::MAX));
            (change.app, heard)
        })
        .collect();
    LeaderKnowledge {
        fencing,
        home_heard_unix_ms,
        labels_unheard_secs,
    }
}

/// What this node's reports say of each node's fencing, now: empty
/// without an aggregator (every node then reads as not reported yet).
pub(super) fn fencing_now(state: &ApiState) -> crate::standby::failover::FencingMap {
    let now = tokio::time::Instant::now();
    state
        .aggregated_rx
        .as_ref()
        .map_or_else(Default::default, |reports| {
            crate::standby::failover::fencing_map(&reports.borrow(), now)
        })
}

/// Ask the leader's API for its desired apps.
async fn desired_apps_from_leader(
    state: &ApiState,
    council: &crate::council::CouncilNode,
    directory: Option<&LeaderDirectory>,
) -> Result<Vec<crate::bun::diagnostics::DesiredAppEvidence>, String> {
    read_from_leader(
        state,
        council,
        directory,
        "/v1/diagnostics/apps",
        LeaderRead {
            read: "desired-apps",
            what: "desired apps",
        },
    )
    .await
}

/// How a leader read names itself in its errors.
pub(super) struct LeaderRead {
    /// `the leader did not answer the {read} read in time`.
    pub(super) read: &'static str,
    /// `could not read {what} from the leader`.
    pub(super) what: &'static str,
}

/// GET `path` from the leader's API, marked as forwarded so the leader
/// never forwards it again, and decode the answer.
pub(super) async fn read_from_leader<T: serde::de::DeserializeOwned>(
    state: &ApiState,
    council: &crate::council::CouncilNode,
    directory: Option<&LeaderDirectory>,
    path: &str,
    names: LeaderRead,
) -> Result<T, String> {
    let what = names.what;
    match read_from_leader_or_missing(state, council, directory, path, names).await? {
        LeaderAnswer::Found(answer) => Ok(answer),
        LeaderAnswer::Missing(body) => Err(format!(
            "could not read {what} from the leader: the leader answered 404 Not Found: {body}"
        )),
    }
}

/// What the leader answered a read that may name something it doesn't have.
enum LeaderAnswer<T> {
    /// The decoded answer.
    Found(T),
    /// A 404, with the leader's body: empty when the leader doesn't serve
    /// the route at all.
    Missing(String),
}

/// [`read_from_leader`], telling a 404 apart from a failed read.
async fn read_from_leader_or_missing<T: serde::de::DeserializeOwned>(
    state: &ApiState,
    council: &crate::council::CouncilNode,
    directory: Option<&LeaderDirectory>,
    path: &str,
    names: LeaderRead,
) -> Result<LeaderAnswer<T>, String> {
    // A read another node forwarded never gets here (it is refused
    // first), so there's no inbound marker to check.
    let leader_url = super::upgrade::leader_base_url(state, council, directory, &HeaderMap::new())
        .await
        .map_err(|refusal| match refusal {
            NoLeaderRoute::Unknown => "desired cluster state requires a current leader, \
                    and none is known yet; retry shortly"
                .to_string(),
            other => other.to_string(),
        })?;
    let mut request = mark_leader_forwarded(
        state
            .cluster_http
            .client()
            .get(format!("{leader_url}{path}"))
            .header(DESIRED_APPS_FORWARDED_HEADER, "1"),
    );
    if let Some(token) = &state.service_token {
        request = request.bearer_auth(token);
    }
    let exchange = async {
        let response = request.send().await.map_err(|error| error.to_string())?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(LeaderAnswer::Missing(
                response.text().await.unwrap_or_default(),
            ));
        }
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(format!("the leader answered {status}: {body}"));
        }
        response
            .json::<T>()
            .await
            .map(LeaderAnswer::Found)
            .map_err(|error| format!("the leader's answer was unreadable: {error}"))
    };
    tokio::time::timeout(DESIRED_APPS_FORWARD_TIMEOUT, exchange)
        .await
        .map_err(|_| format!("the leader did not answer the {} read in time", names.read))?
        .map_err(|error| format!("could not read {} from the leader: {error}", names.what))
}

/// `GET /v1/diagnostics/rollouts` — whether each app's current spec has
/// finished rolling out, for `relish apply --wait` (#2240). The leader
/// answers from the rollouts it records; any other node forwards the read
/// to it, as `/v1/diagnostics/apps` does. A node with no council has no
/// rollouts and answers an empty list. A token sees only the apps in its
/// scope.
///
/// A leader that doesn't serve the read (an older release during a rolling
/// upgrade) answers 404, and the follower passes the 404 on (#2302): relish
/// then sees what it would see asking the old node itself, and waits on the
/// instances alone.
pub(super) async fn rollouts_handler(
    State(state): State<ApiState>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    headers: HeaderMap,
) -> Response {
    let forwarded = headers.contains_key(DESIRED_APPS_FORWARDED_HEADER)
        || headers.contains_key(LEADER_FORWARDED_HEADER);
    let Some(council) = &state.council else {
        return Json(Vec::<crate::bun::diagnostics::RolloutEvidence>::new()).into_response();
    };
    let rollouts = if confirmed_lease_leader(council).await {
        Ok(LeaderAnswer::Found(council_rollout_evidence(
            &council.desired_state().await,
        )))
    } else if forwarded {
        Err("this node was named the leader but isn't; retry once the election settles".into())
    } else {
        read_from_leader_or_missing(
            &state,
            council,
            directory.as_deref(),
            "/v1/diagnostics/rollouts",
            LeaderRead {
                read: "rollouts",
                what: "rollouts",
            },
        )
        .await
    };
    match rollouts {
        Ok(LeaderAnswer::Missing(_)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": "the leader doesn't serve rollouts; it may run an older release"
            })),
        )
            .into_response(),
        Ok(LeaderAnswer::Found(mut rollouts)) => {
            rollouts.retain(|rollout: &crate::bun::diagnostics::RolloutEvidence| {
                crate::sesame::auth::authorize_scoped(
                    auth.as_deref(),
                    &rollout.app,
                    &rollout.namespace,
                )
                .is_ok()
            });
            Json(rollouts).into_response()
        }
        Err(error) => unavailable_response(error),
    }
}

/// `GET /v1/apps/{app}/{namespace}/spec` — the spec the cluster runs for
/// one app and, where it kept one apart, the spec as declared, with every
/// secret left out (#1322). A token reads only an app its scope allows.
///
/// The leader answers from desired state. Any other node forwards the read
/// to it, as `/v1/diagnostics/apps` does, and the leader redacts before it
/// answers, so no secret crosses the wire. A node with no council answers
/// from its own agent's copy of the spec.
pub(super) async fn app_spec_handler(
    State(state): State<ApiState>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    headers: HeaderMap,
    Path((app, namespace)): Path<(String, String)>,
) -> Response {
    if let Err(resp) = crate::sesame::auth::authorize_scoped(auth.as_deref(), &app, &namespace) {
        return resp;
    }
    let id = crate::meat::AppId::new(&app, &namespace);
    let not_found = || {
        (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": format!("no app {app:?} in namespace {namespace:?}")
            })),
        )
            .into_response()
    };
    let Some(council) = &state.council else {
        return match ask_agent(&state.cmd_tx, |response| AgentCommand::AppConfig {
            app_name: app.clone(),
            namespace: namespace.clone(),
            response,
        })
        .await
        {
            Ok(Some(spec)) => {
                let mut desired = crate::council::types::DesiredState::default();
                desired.apps.insert(id.clone(), spec);
                match crate::bun::spec_read::app_spec_view(
                    &desired,
                    &id,
                    state.static_capabilities.spec_redaction,
                ) {
                    Some(view) => Json(view).into_response(),
                    None => not_found(),
                }
            }
            Ok(None) => not_found(),
            Err(_) => unavailable_response("agent unavailable".to_string()),
        };
    };
    if confirmed_lease_leader(council).await {
        let mode = state.static_capabilities.spec_redaction;
        return match council
            .read_desired(|desired| crate::bun::spec_read::app_spec_view(desired, &id, mode))
            .await
        {
            Some(view) => Json(view).into_response(),
            None => not_found(),
        };
    }
    if headers.contains_key(DESIRED_APPS_FORWARDED_HEADER)
        || headers.contains_key(LEADER_FORWARDED_HEADER)
    {
        return unavailable_response(
            "this node was named the leader but isn't; retry once the election settles".into(),
        );
    }
    let path = match crate::cluster::http::peer_path(&["v1", "apps", &app, &namespace, "spec"]) {
        Ok(path) => path,
        Err(error) => return peer_path_refusal(&error),
    };
    let names = LeaderRead {
        read: "app-spec",
        what: "the app's spec",
    };
    match read_from_leader_or_missing::<crate::bun::spec_read::AppSpecView>(
        &state,
        council,
        directory.as_deref(),
        &path,
        names,
    )
    .await
    {
        // The leader redacted with its own setting; this node's may be
        // stricter, and the stricter one wins (#2857).
        Ok(LeaderAnswer::Found(view)) => Json(crate::bun::spec_read::reredact(
            view,
            state.static_capabilities.spec_redaction,
        ))
        .into_response(),
        // A leader that doesn't know the route at all (an older release
        // during a rolling upgrade) answers an empty 404. Pass the 404 on,
        // saying why, rather than claim the app doesn't exist (#2302).
        Ok(LeaderAnswer::Missing(body)) if body.is_empty() => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": "the leader doesn't serve spec reads; it may run an older release"
            })),
        )
            .into_response(),
        Ok(LeaderAnswer::Missing(_)) => not_found(),
        Err(error) => unavailable_response(error),
    }
}

/// Every app the council knows, with whether its current spec rolled out,
/// sorted by namespace and name.
pub(super) fn council_rollout_evidence(
    desired: &crate::council::types::DesiredState,
) -> Vec<crate::bun::diagnostics::RolloutEvidence> {
    let mut rollouts: Vec<_> = desired
        .apps
        .iter()
        .map(|(app_id, spec)| crate::bun::diagnostics::RolloutEvidence {
            app: app_id.name.clone(),
            namespace: app_id.namespace.clone(),
            fingerprint: crate::meat::deploy_types::rollout_fingerprint(spec),
            rolled_out: crate::cluster::rollout::is_rolled_out(spec, desired.rollouts.get(app_id)),
        })
        .collect();
    rollouts
        .sort_by(|left, right| (&left.namespace, &left.app).cmp(&(&right.namespace, &right.app)));
    rollouts
}

/// `POST /v1/path` — fixed DNS and TCP probes from a local source workload.
pub(super) async fn path_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Json(mut request): Json<crate::onion::trace::TraceRequest>,
) -> Response {
    if let Err(response) =
        crate::sesame::auth::authorize(auth.as_deref(), crate::sesame::types::ApiRole::ReadOnly)
    {
        return response;
    }
    if request.port == Some(0) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "path destination port must be between 1 and 65535"})),
        )
            .into_response();
    }
    if request
        .count
        .is_some_and(|count| count == 0 || count > crate::onion::trace::MAX_TRACE_CONNECTS)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": format!(
                "path probe count must be between 1 and {}",
                crate::onion::trace::MAX_TRACE_CONNECTS
            )})),
        )
            .into_response();
    }
    if !valid_path_label(&request.source) || !valid_path_label(&request.source_namespace) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "path source and namespace must be DNS labels"})),
        )
            .into_response();
    }
    if let Err(response) = crate::sesame::auth::authorize_scoped(
        auth.as_deref(),
        &request.source,
        &request.source_namespace,
    ) {
        return response;
    }

    let internal_destination = valid_path_label(&request.destination);
    if internal_destination {
        if !valid_path_label(&request.destination_namespace) {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "internal destination namespace must be a DNS label"})),
            )
                .into_response();
        }
        if let Err(response) = crate::sesame::auth::authorize_scoped(
            auth.as_deref(),
            &request.destination,
            &request.destination_namespace,
        ) {
            return response;
        }
        let (sender, receiver) = oneshot::channel();
        if state
            .cmd_tx
            .send(AgentCommand::ResolveAll { response: sender })
            .await
            .is_err()
        {
            return (StatusCode::SERVICE_UNAVAILABLE, "agent unavailable").into_response();
        }
        let services = match receiver.await {
            Ok(services) => services,
            Err(_) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "agent dropped service-map response",
                )
                    .into_response();
            }
        };
        let Some(service) = services.iter().find(|service| {
            service.app_name == request.destination
                && service.namespace == request.destination_namespace
        }) else {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "internal destination is absent from the live service map"})),
            )
                .into_response();
        };
        request.port.get_or_insert(service.port);
    } else {
        let Some(port) = request.port else {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "external path destination requires --port"})),
            )
                .into_response();
        };
        let Some(auth) = auth.as_deref() else {
            return (
                StatusCode::FORBIDDEN,
                "an external path requires an authenticated Admin credential",
            )
                .into_response();
        };
        if let Err(error) = state.static_capabilities.test_policy.authorise(
            crate::testkit::safety::OperationPermission::ProbeExternalDestination,
            &crate::testkit::safety::OperationAuthorisation {
                principal: &auth.principal_id,
                role: auth.role,
                acknowledged: false,
            },
        ) {
            return (StatusCode::FORBIDDEN, error.to_string()).into_response();
        }
        if !state
            .static_capabilities
            .test_policy
            .permits_external_probe(&request.destination, port)
        {
            return (
                StatusCode::FORBIDDEN,
                "external path destination is not exactly allowlisted as host:port",
            )
                .into_response();
        }
    }

    let (sender, receiver) = oneshot::channel();
    if state
        .cmd_tx
        .send(AgentCommand::Trace {
            request,
            internal_destination,
            source_node: state.static_capabilities.node_id.clone(),
            response: sender,
        })
        .await
        .is_err()
    {
        return (StatusCode::SERVICE_UNAVAILABLE, "agent unavailable").into_response();
    }
    // DNS (8s) plus up to ten connects at three seconds each.
    match tokio::time::timeout(std::time::Duration::from_secs(45), receiver).await {
        Ok(Ok(Ok(result))) => Json(result).into_response(),
        Ok(Ok(Err(crate::bun::BunError::AppNotFound { .. }))) => (
            StatusCode::NOT_FOUND,
            "source app has no running instance on this node",
        )
            .into_response(),
        Ok(Ok(Err(crate::bun::BunError::TraceBusy))) => (
            StatusCode::TOO_MANY_REQUESTS,
            "too many path probes are already running on this node",
        )
            .into_response(),
        Ok(Ok(Err(error))) => (StatusCode::UNPROCESSABLE_ENTITY, error.to_string()).into_response(),
        Ok(Err(_)) => (StatusCode::SERVICE_UNAVAILABLE, "agent dropped response").into_response(),
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            "path probe timed out after 45 seconds",
        )
            .into_response(),
    }
}

pub(super) fn valid_path_label(value: &str) -> bool {
    crate::config::valid_workload_label(value)
}

pub(super) fn filter_desired_apps_for_scope(
    mut apps: Vec<crate::bun::diagnostics::DesiredAppEvidence>,
    auth: Option<&crate::sesame::auth::AuthContext>,
) -> Vec<crate::bun::diagnostics::DesiredAppEvidence> {
    apps.retain(|app| {
        crate::sesame::auth::authorize_scoped(auth, &app.app, &app.namespace).is_ok()
    });
    apps
}

pub(super) fn collected_capability_node_id(
    entry: &crate::bun::capabilities::CollectedNodeCapability,
) -> &str {
    match entry {
        crate::bun::capabilities::CollectedNodeCapability::Evidence { node_id, .. }
        | crate::bun::capabilities::CollectedNodeCapability::Unknown { node_id, .. } => node_id,
    }
}

/// Report the running binary version (public, dependency-free, fast).
///
/// The upgrade orchestrator polls this to decide whether a node has
/// reached its target version, so it must answer even when the agent
/// loop is busy — hence direct manager access, not an AgentCommand.
pub(super) async fn version_handler(State(state): State<ApiState>) -> impl IntoResponse {
    let mut version = version_body(&state).await;
    // Which node answered, so `relish` can say which node it acted on when
    // it acts on the one it's connected to (#2682).
    version["node"] = serde_json::json!(super::local_node_name(&state));
    // The runc the node runs containers with, as `runc --version` said at
    // start-up, so `relish wtf` can name one that misses a fast exec's exit
    // (runc#5208, #2897). Absent on a node without runc.
    if let Some(runc) = runc_version(&state.static_capabilities) {
        version["runc_version"] = serde_json::json!(runc);
    }
    // The appliance OS (W6): what's running and the update in progress, so
    // the OS rollout can tell a node that updated from one that fell back.
    if let Some(slot) = crate::os::slot::installed() {
        version["os_version"] = serde_json::json!(slot.running());
        version["os_update"] = serde_json::json!(slot.state().await);
        version["os_trial"] = serde_json::json!(slot.on_trial().await);
    }
    Json(version)
}

/// The first line of `runc --version` when the node runs runc containers.
fn runc_version(statics: &crate::bun::capabilities::StaticCapabilities) -> Option<&str> {
    match statics.container_runtime.as_str() {
        "runc" | "runc+process" => statics.runtime_version.as_deref(),
        _ => None,
    }
}

async fn version_body(state: &ApiState) -> serde_json::Value {
    match &state.upgrade {
        Some(manager) => serde_json::json!({
            "version": manager.running_version().to_string(),
            // The version alone doesn't identify the bytes: the upgrade
            // start gate and the orchestrator compare this digest with the
            // candidate's so a same-version build can't pass as a swap.
            "binary_sha256": manager.running_binary_sha256().await,
            // The commit the running bytes were built from, so two builds
            // with the same version are told apart at a glance.
            "commit": crate::upgrade::version::build_commit(),
            "compatibility": crate::compatibility::CURRENT,
            // Which release artefact fits this node: `relish upgrade`
            // picks each node's build by it, not by the CLI host's.
            "platform": crate::upgrade::metadata::platform_key(),
            // Both read the data directory, on the blocking pool (#2915).
            "upgrade_in_flight": manager.upgrade_in_flight_off_runtime().await.unwrap_or(false),
            // Ids this node attempted and reverted — the orchestrator
            // reads these to detect node-side reverts.
            "failed_upgrade_ids": manager.reverted_upgrade_ids().await.unwrap_or_default(),
            // The leader refuses a cluster upgrade up front when a node
            // reports false, rather than recording a run the node will
            // refuse and leaving it paused.
            "accepts_network_upgrades": manager.accepts_network_upgrades(),
            // What a rollback could return to. The leader refuses a
            // cluster rollback up front when a node lacks the target.
            "installed_versions": manager.installed_versions().await,
        }),
        None => serde_json::json!({
            "version": crate::upgrade::version::compiled_version().to_string(),
            "commit": crate::upgrade::version::build_commit(),
            "compatibility": crate::compatibility::CURRENT,
            "platform": crate::upgrade::metadata::platform_key(),
            "upgrade_in_flight": false,
            "failed_upgrade_ids": [],
            // No upgrade manager, so no way to apply a directive at all.
            "accepts_network_upgrades": false,
        }),
    }
}
