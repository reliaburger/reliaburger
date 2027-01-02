//! Multi-node API tests: several real routers on loopback listeners, each
//! with a scripted agent, sharing one membership table. They exercise the
//! cross-node routing paths without starting gossip or Raft.

use super::faults::ClusterFaultList;
use super::nodes::relay_peer_path;
use super::*;

/// Whether the relay forwards `method /path` (`path` decoded, no leading `/`).
fn relay_allows(method: &axum::http::Method, path: &str) -> bool {
    relay_peer_path(method, path).is_some()
}
use crate::smoker::types::{FaultRequest, FaultSummary, FaultType, InjectionId, ReplicaEvidence};
use tokio_util::sync::CancellationToken;

const SERVICE_TOKEN: &str = "cluster-routing-internal";

/// One fault a fake agent holds, under the local id it gave it.
struct FakeFault {
    id: u64,
    request: FaultRequest,
    evidence: Option<ReplicaEvidence>,
    injection: Option<InjectionId>,
}

type Injected = Arc<tokio::sync::Mutex<Vec<FakeFault>>>;
/// The snapshot operations one fake agent carried out, as `"create db/a"`.
type SnapshotLog = Arc<tokio::sync::Mutex<Vec<String>>>;

struct FakeNode {
    url: String,
    injected: Injected,
    snapshots: SnapshotLog,
}

struct FakeCluster {
    nodes: Vec<FakeNode>,
    membership: Arc<RwLock<Vec<NodeMembershipInfo>>>,
    known: KnownMembers,
    operator: String,
    /// A read-only token confined to the `api` app.
    api_reader: String,
    /// A Deployer confined to the `team-a` namespace, a team's chaos token.
    team_a_deployer: String,
    /// An agent token with the fault grant, confined to `team-a`.
    team_a_agent: String,
    stop: CancellationToken,
    /// Each node's log store, deleted with the cluster.
    _log_dirs: Vec<tempfile::TempDir>,
}

impl FakeCluster {
    /// List a member whose address has nothing listening, like a node
    /// that died before gossip noticed.
    async fn add_unreachable_member(&self, name: &str) {
        let address = crate::refused_address::refused_address();
        self.membership.write().await.push(NodeMembershipInfo {
            node_id: crate::meat::NodeId::new(name),
            address,
            api_advertised: true,
            jobs: None,
        });
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, entry: usize, path: &str) -> T {
        reqwest::Client::new()
            .get(format!("{}{path}", self.nodes[entry].url))
            .bearer_auth(&self.operator)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }
}

impl Drop for FakeCluster {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

fn instance(id: &str, app: &str, state: &str) -> InstanceStatus {
    InstanceStatus {
        id: id.to_string(),
        app_name: app.to_string(),
        namespace: "default".to_string(),
        state: state.to_string(),
        restart_count: 0,
        host_port: None,
        exit_code: None,
        pid: Some(4242),
        runtime_unknown: false,
        status_age_ms: None,
        age_seconds: None,
        image: None,
        data_on_node: false,
        sidecars: Vec::new(),
        reason: None,
        health: None,
        runtime_state: None,
    }
}

fn summary_of(fault: &FakeFault) -> FaultSummary {
    FaultSummary {
        injection: fault.injection.clone(),
        ..request_summary(fault.id, &fault.request)
    }
}

fn request_summary(id: u64, request: &FaultRequest) -> FaultSummary {
    FaultSummary {
        author: None,
        task_index: None,
        id,
        fault_type: request.fault_type.to_string(),
        kind: request.fault_type.clone(),
        target_service: request.target_service.clone(),
        namespace: request.namespace.clone(),
        target_instance: request.target_instance.clone(),
        target_node: request.target_node.clone(),
        // A kill is listed only while it settles (`KILL_SETTLE`, 10 s);
        // this one was sent 4-5 s ago.
        remaining_secs: if matches!(request.fault_type, FaultType::Kill { .. }) {
            5
        } else {
            60
        },
        started_at_unix_secs: None,
        duration_secs: None,
        reason: None,
        injected_by: request.injected_by.clone(),
        node: None,
        routed: Vec::new(),
        injection: None,
        nodes: Vec::new(),
    }
}

/// One snapshot of `/data` called `name`, as a fake agent reports it.
fn snapshot_meta(namespace: &str, app: &str, name: &str) -> crate::grill::snapshot::SnapshotMeta {
    crate::grill::snapshot::SnapshotMeta {
        schema: 1,
        namespace: namespace.to_string(),
        app: app.to_string(),
        volume_path: "/data".to_string(),
        name: name.to_string(),
        created_at: std::time::SystemTime::UNIX_EPOCH,
        size_bytes: 23,
        exports: Vec::new(),
    }
}

/// Answer the agent commands the routing paths use from a fixed script.
#[allow(clippy::too_many_arguments)]
fn spawn_fake_agent(
    name: String,
    members: Vec<String>,
    instances: Vec<InstanceStatus>,
    desired: Vec<crate::bun::diagnostics::DesiredAppEvidence>,
    injected: Injected,
    snapshots: SnapshotLog,
    mut commands: mpsc::Receiver<AgentCommand>,
    stop: CancellationToken,
) {
    tokio::spawn(async move {
        // Local ids count up and are never reused, as the registry's are.
        let mut next_id = 1;
        loop {
            let command = tokio::select! {
                () = stop.cancelled() => return,
                command = commands.recv() => match command {
                    Some(command) => command,
                    None => return,
                },
            };
            match command {
                AgentCommand::Status { response } => {
                    let _ = response.send(instances.clone());
                }
                AgentCommand::ResolveExecutionLogs {
                    app_name,
                    instance,
                    response,
                    ..
                } => {
                    let _ = response.send(Ok(crate::bun::agent::LogExecutionSelection {
                        logical_name: app_name,
                        instances: instance.iter().cloned().collect(),
                        selected_instance: instance,
                    }));
                }
                AgentCommand::DesiredApps { response } => {
                    let _ = response.send(desired.clone());
                }
                AgentCommand::Nodes { response, .. } => {
                    let nodes = members
                        .iter()
                        .map(|member| crate::bun::agent::NodeStatus {
                            unreachable_since_unix_ms: None,
                            labels_unheard: false,
                            node_id: member.clone(),
                            address: String::new(),
                            api_address: None,
                            state: "alive".to_string(),
                            incarnation: 1,
                            is_council: false,
                            is_leader: false,
                            labels: Default::default(),
                        })
                        .collect();
                    let _ = response.send(nodes);
                }
                // Each instance has its own address, loopback, so a tunnel
                // reaches whatever listens on the port it names.
                AgentCommand::PortForwardTarget {
                    app_name,
                    namespace,
                    instance,
                    generation,
                    port,
                    response,
                } => {
                    let candidates: Vec<_> = instances
                        .iter()
                        .filter(|candidate| {
                            candidate.app_name == app_name && candidate.namespace == namespace
                        })
                        .map(|candidate| crate::bun::port_forward::Candidate {
                            instance: candidate.id.clone(),
                            running: candidate.state == "ready",
                            container_ip: Some(std::net::Ipv4Addr::LOCALHOST),
                            host_port: None,
                            generation: 1,
                        })
                        .collect();
                    let _ = response.send(crate::bun::port_forward::choose_target(
                        &candidates,
                        &app_name,
                        &namespace,
                        None,
                        instance.as_deref(),
                        generation,
                        port,
                    ));
                }
                // An exec answers with the node it ran on, so a test can
                // tell which node `relish exec` picked (#2682).
                AgentCommand::Exec {
                    app_name,
                    namespace,
                    instance: wanted,
                    response,
                    ..
                } => {
                    let found = instances.iter().find(|candidate| {
                        candidate.app_name == app_name
                            && candidate.namespace == namespace
                            && candidate.has_live_process()
                            && wanted.as_deref().is_none_or(|id| candidate.id == id)
                    });
                    let _ = response.send(match found {
                        Some(found) => Ok(crate::grill::ExecOutput {
                            output: format!("{name} {}", found.id),
                            exit_code: 0,
                            start_failure: None,
                        }),
                        None => Err(crate::bun::BunError::AppNotFound {
                            app_name,
                            namespace,
                        }),
                    });
                }
                // Every node's service map holds every app it runs, on port 80.
                AgentCommand::ResolveAll { response } => {
                    let _ = response.send(
                        instances
                            .iter()
                            .map(|instance| crate::onion::types::ResolveResponse {
                                app_name: instance.app_name.clone(),
                                namespace: instance.namespace.clone(),
                                vip: "127.128.0.2".to_string(),
                                port: 80,
                                healthy_backends: 1,
                                total_backends: 1,
                                backends: Vec::new(),
                            })
                            .collect(),
                    );
                }
                // A path probe passes, and says which node it ran on.
                AgentCommand::Trace {
                    request, response, ..
                } => {
                    let _ = response.send(Ok(crate::onion::trace::TraceResult {
                        schema_version: crate::onion::trace::TRACE_SCHEMA_VERSION,
                        source: format!("{}/{}", request.source_namespace, request.source),
                        destination: request.destination.clone(),
                        destination_port: request.port.unwrap_or(80),
                        source_node: name.clone(),
                        steps: Vec::new(),
                        overall_result: crate::onion::trace::TraceVerdict::Pass,
                        latency_ms: None,
                        connects: None,
                    }));
                }
                AgentCommand::SnapshotCreate {
                    namespace,
                    app_name,
                    name: snapshot,
                    response,
                    ..
                } => {
                    let snapshot = snapshot.unwrap_or_default();
                    snapshots
                        .lock()
                        .await
                        .push(format!("create {app_name}/{snapshot}"));
                    let _ =
                        response.send(Ok(vec![snapshot_meta(&namespace, &app_name, &snapshot)]));
                }
                AgentCommand::SnapshotList {
                    namespace,
                    app_name,
                    response,
                } => {
                    snapshots.lock().await.push(format!("list {app_name}"));
                    // Each node's listing names the node, so a test can tell whose copy it read.
                    let _ = response.send(Ok(vec![snapshot_meta(&namespace, &app_name, &name)]));
                }
                AgentCommand::SnapshotRestore {
                    app_name,
                    name: snapshot,
                    response,
                    ..
                } => {
                    snapshots
                        .lock()
                        .await
                        .push(format!("restore {app_name}/{snapshot}"));
                    let _ = response.send(Ok(()));
                }
                AgentCommand::SnapshotDelete {
                    app_name,
                    name: snapshot,
                    response,
                    ..
                } => {
                    snapshots
                        .lock()
                        .await
                        .push(format!("delete {app_name}/{snapshot}"));
                    let _ = response.send(Ok(()));
                }
                AgentCommand::ListFaults { response } => {
                    let faults = injected.lock().await.iter().map(summary_of).collect();
                    let _ = response.send(faults);
                }
                AgentCommand::InjectFault {
                    request,
                    replica_evidence,
                    injection,
                    response,
                    ..
                } => {
                    let fault = FakeFault {
                        id: next_id,
                        request,
                        evidence: replica_evidence,
                        injection,
                    };
                    next_id += 1;
                    let summary = summary_of(&fault);
                    injected.lock().await.push(fault);
                    let _ = response.send(Ok(summary));
                }
                AgentCommand::ClearAllFaults { response } => {
                    let count = injected.lock().await.drain(..).count();
                    let _ = response.send(Ok(format!("{name} cleared {count}")));
                }
                AgentCommand::ClearFaultsById { ids, response } => {
                    let mut injected = injected.lock().await;
                    let before = injected.len();
                    injected
                        .retain(|fault| !ids.contains(&crate::smoker::types::FaultId(fault.id)));
                    let cleared = before - injected.len();
                    let _ = response.send(Ok(format!("{name} cleared {cleared}")));
                }
                AgentCommand::ClearFault {
                    fault_id,
                    allow_workload_fault,
                    allow_node_fault,
                    allow_node_pressure,
                    response,
                } => {
                    let mut injected = injected.lock().await;
                    // The real agent's rule: each class of fault needs its
                    // own reversal grant.
                    let allowed = injected
                        .iter()
                        .find(|fault| fault.id == fault_id)
                        .is_none_or(|fault| match &fault.request.fault_type {
                            kind if kind.is_node_operation() => allow_node_fault,
                            FaultType::NodePressure { .. } => allow_node_pressure,
                            _ => allow_workload_fault,
                        });
                    if !allowed {
                        let _ = response.send(Err(crate::bun::BunError::FaultRejected {
                            reason: format!("fault {fault_id} needs a reversal grant"),
                        }));
                        continue;
                    }
                    let before = injected.len();
                    injected.retain(|fault| fault.id != fault_id);
                    let result = if injected.len() < before {
                        Ok(crate::bun::agent::FaultClearance {
                            message: format!("{name} cleared fault {fault_id}"),
                            reservation: None,
                        })
                    } else {
                        Err(crate::bun::BunError::FaultRejected {
                            reason: format!("no fault {fault_id}"),
                        })
                    };
                    let _ = response.send(result);
                }
                _ => {}
            }
        }
    });
}

/// Start one router per `(name, instances)` pair, all sharing a
/// membership table, a service token and one operator token.
async fn start_cluster(layout: Vec<(&str, Vec<InstanceStatus>)>) -> FakeCluster {
    start_cluster_with_desired(layout, Vec::new()).await
}

/// [`start_cluster`] whose agents all report `desired` as the cluster's
/// desired apps, as a council-less node answers the desired-apps read.
async fn start_cluster_with_desired(
    layout: Vec<(&str, Vec<InstanceStatus>)>,
    desired: Vec<crate::bun::diagnostics::DesiredAppEvidence>,
) -> FakeCluster {
    start_cluster_with_metrics(layout, desired, None).await
}

/// [`start_cluster_with_desired`] whose nodes all read `metrics` as their
/// metrics store, when given.
async fn start_cluster_with_metrics(
    layout: Vec<(&str, Vec<InstanceStatus>)>,
    desired: Vec<crate::bun::diagnostics::DesiredAppEvidence>,
    metrics: Option<Arc<RwLock<MayoStore>>>,
) -> FakeCluster {
    let created = crate::sesame::token::create_token(
        "operator",
        crate::sesame::types::ApiRole::Admin,
        crate::sesame::types::TokenScope::default(),
        None,
    )
    .unwrap();
    let api_reader = crate::sesame::token::create_token(
        "api-reader",
        crate::sesame::types::ApiRole::ReadOnly,
        crate::sesame::types::TokenScope {
            apps: Some(vec!["api".to_string()]),
            namespaces: None,
        },
        None,
    )
    .unwrap();
    let team_a_deployer = crate::sesame::token::create_token(
        "team-a-chaos",
        crate::sesame::types::ApiRole::Deployer,
        crate::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["team-a".to_string()]),
        },
        None,
    )
    .unwrap();
    let mut team_a_agent = crate::sesame::token::create_token(
        "team-a-agent",
        crate::sesame::types::ApiRole::Deployer,
        crate::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["team-a".to_string()]),
        },
        None,
    )
    .unwrap();
    team_a_agent.token.kind = crate::sesame::types::TokenKind::Agent;
    team_a_agent.token.fault_grant = Some(crate::sesame::types::FaultGrant {
        sponsor: "operator".to_string(),
        sponsor_principal: "token:operator".to_string(),
    });
    let stop = CancellationToken::new();
    let mut listeners = Vec::new();
    let mut membership = Vec::new();
    for (name, _) in &layout {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        membership.push(NodeMembershipInfo {
            node_id: crate::meat::NodeId::new(*name),
            address: listener.local_addr().unwrap(),
            api_advertised: true,
            jobs: None,
        });
        listeners.push(listener);
    }
    let known = KnownMembers::default();
    known
        .refresh(
            roster_of(&membership, crate::mustard::state::NodeState::Alive),
            &Default::default(),
            std::time::Instant::now(),
        )
        .await;
    let members: Vec<String> = layout.iter().map(|(name, _)| name.to_string()).collect();
    let membership = Arc::new(RwLock::new(membership));
    let mut nodes = Vec::new();
    let mut log_dirs = Vec::new();
    for ((name, instances), listener) in layout.into_iter().zip(listeners) {
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let injected: Injected = Arc::default();
        let snapshots: SnapshotLog = Arc::default();
        let logs = tempfile::tempdir().unwrap();
        let mut log_store = LogStore::new(logs.path().to_path_buf());
        for row in &instances {
            for line in 1..=8 {
                log_store.ingest(&crate::ketchup::types::LogRecord {
                    app: row.app_name.clone(),
                    namespace: row.namespace.clone(),
                    instance: row.id.clone(),
                    stream: crate::ketchup::types::LogStream::Stdout,
                    line: format!("{} line {line} on {name}", row.id),
                    position: None,
                });
            }
        }
        log_dirs.push(logs);
        spawn_fake_agent(
            name.to_string(),
            members.clone(),
            instances,
            desired.clone(),
            Arc::clone(&injected),
            Arc::clone(&snapshots),
            cmd_rx,
            stop.clone(),
        );
        let store = crate::sesame::auth::new_token_store();
        *store.write().await = vec![
            created.token.clone(),
            api_reader.token.clone(),
            team_a_deployer.token.clone(),
            team_a_agent.token.clone(),
        ];
        let static_capabilities = crate::bun::capabilities::StaticCapabilities {
            test_policy: crate::testkit::safety::ClusterTestPolicy {
                safety_class: crate::testkit::safety::ClusterSafetyClass::Development,
                // Every class of fault, so a refusal in these tests is about
                // the caller and the fault, never the node's policy.
                allowed_operations: std::collections::BTreeSet::from([
                    crate::testkit::safety::OperationPermission::InjectWorkloadFaults,
                    crate::testkit::safety::OperationPermission::InjectAgentWorkloadFaults,
                    crate::testkit::safety::OperationPermission::AlterNodeState,
                    crate::testkit::safety::OperationPermission::SaturateCapacity,
                ]),
                ..crate::testkit::safety::ClusterTestPolicy::default()
            },
            ..crate::bun::capabilities::StaticCapabilities::default()
        };
        let app = router_with_upgrade(
            cmd_tx,
            metrics.clone(),
            Some(Arc::new(RwLock::new(log_store))),
            None,
            None,
            None,
            None,
            Some(store),
            Some(SERVICE_TOKEN.to_string()),
            None,
            Some(Arc::clone(&membership)),
            None,
            None,
            listener.local_addr().unwrap().port(),
            None,
            None,
            None,
            "default".to_string(),
            Some(name.to_string()),
            crate::bun::build_runner::BuildSettings::with_timeout(900),
            crate::cluster::ClusterHttp::plaintext(),
            5050,
            "http",
            256 * 1024 * 1024,
            false,
            static_capabilities,
            super::super::readiness::ReadinessTracker::new(),
            None,
            None,
            None,
            None,
        )
        .layer(axum::Extension(known.clone()));
        let url = format!("http://{}", listener.local_addr().unwrap());
        let cancelled = stop.clone();
        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { cancelled.cancelled().await })
                .await
                .ok();
        });
        nodes.push(FakeNode {
            url,
            injected,
            snapshots,
        });
    }
    FakeCluster {
        nodes,
        membership,
        known,
        operator: created.plaintext,
        api_reader: api_reader.plaintext,
        team_a_deployer: team_a_deployer.plaintext,
        team_a_agent: team_a_agent.plaintext,
        stop,
        _log_dirs: log_dirs,
    }
}

fn kill(count: u32) -> FaultRequest {
    FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: FaultType::Kill { count },
        target_service: "web".to_string(),
        namespace: None,
        target_instance: None,
        target_node: None,
        duration: std::time::Duration::from_secs(0),
        injected_by: String::new(),
        reason: None,
        include_leader: false,
        override_safety: false,
        acknowledged: true,
    }
}

async fn inject(
    cluster: &FakeCluster,
    entry: usize,
    request: &FaultRequest,
) -> (StatusCode, serde_json::Value) {
    let response = reqwest::Client::new()
        .post(format!("{}/v1/fault", cluster.nodes[entry].url))
        .bearer_auth(&cluster.operator)
        .json(request)
        .send()
        .await
        .unwrap();
    let status = StatusCode::from_u16(response.status().as_u16()).unwrap();
    let text = response.text().await.unwrap();
    let body = serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text));
    (status, body)
}

async fn injected_count(cluster: &FakeCluster) -> usize {
    let mut total = 0;
    for node in &cluster.nodes {
        total += node.injected.lock().await.len();
    }
    total
}

#[tokio::test]
async fn a_workload_fault_reaches_the_node_that_runs_its_target() {
    let cluster = start_cluster(vec![
        ("node-1", vec![]),
        (
            "node-2",
            vec![
                instance("default/web-0", "web", "ready"),
                instance("default/web-1", "web", "ready"),
            ],
        ),
    ])
    .await;

    let (status, body) = inject(&cluster, 0, &kill(1)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let summary: FaultSummary = serde_json::from_value(body).unwrap();
    assert_eq!(summary.node.as_deref(), Some("node-2"));
    assert_eq!(summary.target_node.as_deref(), Some("node-2"));

    assert!(cluster.nodes[0].injected.lock().await.is_empty());
    let owner = cluster.nodes[1].injected.lock().await;
    assert_eq!(owner.len(), 1);
    let FakeFault {
        request, evidence, ..
    } = &owner[0];
    assert_eq!(request.fault_type, FaultType::Kill { count: 1 });
    // The owner recorded the caller's token, not a node identity.
    assert_eq!(request.injected_by, "operator");
    assert_eq!(
        *evidence,
        Some(ReplicaEvidence {
            replicas: 2,
            faulted_replicas: 0,
        })
    );
}

#[tokio::test]
async fn the_replica_rail_counts_replicas_on_every_node() {
    // One replica on each node: killing both leaves nothing, even though
    // each node alone would think it was only losing its own copy.
    let cluster = start_cluster(vec![
        ("node-1", vec![instance("default/web-0", "web", "ready")]),
        ("node-2", vec![instance("default/web-0", "web", "ready")]),
    ])
    .await;

    let (status, body) = inject(&cluster, 0, &kill(2)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("replica"), "{body}");
    assert_eq!(injected_count(&cluster).await, 0);

    let (status, body) = inject(&cluster, 0, &kill(1)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(injected_count(&cluster).await, 1);
}

/// #2833: two kills a few seconds apart on a two-replica app. Both
/// replicas still read `running`, so the refusal names the first kill, how
/// long ago it was and when it settles, as text and as fields.
#[tokio::test]
async fn a_replica_refusal_names_the_recent_kill_it_counted() {
    let cluster = start_cluster(vec![
        ("node-1", vec![instance("default/web-0", "web", "ready")]),
        ("node-2", vec![instance("default/web-0", "web", "ready")]),
    ])
    .await;
    let (status, body) = inject(&cluster, 0, &kill(1)).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let response = reqwest::Client::new()
        .post(format!("{}/v1/fault", cluster.nodes[0].url))
        .bearer_auth(&cluster.operator)
        .json(&kill(1))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 400);
    let retry_after = response
        .headers()
        .get("retry-after")
        .map(|value| value.to_str().unwrap().to_string());
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(retry_after.as_deref(), Some("6"), "{body}");

    let error = body["error"].as_str().unwrap();
    assert!(
        error.starts_with("replica minimum: web has 2 replicas, only 0 would survive"),
        "{error}"
    );
    assert!(
        error.contains("fault 1 killed 1 replica on node-1 4s ago"),
        "{error}"
    );
    assert!(error.contains("settles in 6s"), "{error}");

    assert_eq!(body["code"], "replica_minimum", "{body}");
    let detail = &body["replica_minimum"];
    assert_eq!(detail["service"], "web");
    assert_eq!(detail["replicas"], 2);
    assert_eq!(detail["surviving"], 0);
    let settling = detail["settling"].as_array().unwrap();
    assert_eq!(settling.len(), 1, "{body}");
    assert_eq!(settling[0]["fault_id"], 1);
    assert_eq!(settling[0]["node"], "node-1");
    assert_eq!(settling[0]["replicas"], 1);
    assert_eq!(settling[0]["ago_secs"], 4);
    assert_eq!(settling[0]["settles_in_secs"], 6);
    assert_eq!(body["retry_after_secs"], 6);
    assert!(body["hint"].as_str().unwrap().contains("wait 6s"), "{body}");
    assert_eq!(injected_count(&cluster).await, 1);
}

/// A refusal no kill contributed to has nothing to wait for: no
/// `retry_after_secs`, no hint, no `Retry-After`.
#[tokio::test]
async fn a_replica_refusal_without_recent_kills_has_no_wait() {
    let cluster = start_cluster(vec![(
        "node-1",
        vec![instance("default/web-0", "web", "ready")],
    )])
    .await;
    let response = reqwest::Client::new()
        .post(format!("{}/v1/fault", cluster.nodes[0].url))
        .bearer_auth(&cluster.operator)
        .json(&kill(0))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 400);
    assert!(response.headers().get("retry-after").is_none());
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["code"], "replica_minimum", "{body}");
    assert_eq!(body["replica_minimum"]["settling"], serde_json::json!([]));
    assert!(body.get("retry_after_secs").is_none(), "{body}");
    assert!(body.get("hint").is_none(), "{body}");
}

#[tokio::test]
async fn a_fault_on_several_owners_reports_every_fault_it_created() {
    let cluster = start_cluster(vec![
        ("node-1", vec![instance("default/web-0", "web", "ready")]),
        ("node-2", vec![instance("default/web-0", "web", "ready")]),
        ("node-3", vec![instance("default/web-0", "web", "ready")]),
    ])
    .await;

    let (status, body) = inject(&cluster, 1, &kill(2)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let summary: FaultSummary = serde_json::from_value(body).unwrap();
    let mut nodes: Vec<_> = std::iter::once(&summary)
        .chain(&summary.routed)
        .map(|fault| fault.node.clone().unwrap())
        .collect();
    nodes.sort();
    assert_eq!(nodes, vec!["node-1", "node-2"]);
    assert!(cluster.nodes[2].injected.lock().await.is_empty());
}

#[tokio::test]
async fn a_fault_with_no_running_target_is_refused_before_anything_runs() {
    let cluster = start_cluster(vec![
        ("node-1", vec![]),
        ("node-2", vec![instance("default/web-0", "web", "stopped")]),
    ])
    .await;
    let (status, body) = inject(&cluster, 0, &kill(1)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("no running instances"), "{body}");
    assert_eq!(injected_count(&cluster).await, 0);
}

fn network(fault_type: FaultType) -> FaultRequest {
    FaultRequest {
        workload: Default::default(),
        task_index: None,
        fault_type,
        duration: std::time::Duration::from_secs(60),
        ..kill(0)
    }
}

async fn nodes_that_got_a_fault(cluster: &FakeCluster) -> Vec<usize> {
    let mut nodes = Vec::new();
    for (index, node) in cluster.nodes.iter().enumerate() {
        if !node.injected.lock().await.is_empty() {
            nodes.push(index);
        }
    }
    nodes
}

#[tokio::test]
async fn a_network_fault_on_every_caller_lands_on_every_node() {
    // The target runs on node-2 only, but its callers could be anywhere:
    // the connect hook and the DNS responder act on the caller's node.
    let cluster = start_cluster(vec![
        ("node-1", vec![]),
        ("node-2", vec![instance("default/web-0", "web", "ready")]),
        ("node-3", vec![]),
    ])
    .await;

    let (status, body) = inject(&cluster, 0, &network(FaultType::DnsNxdomain)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let summary: FaultSummary = serde_json::from_value(body).unwrap();
    let mut holders: Vec<_> = std::iter::once(&summary)
        .chain(&summary.routed)
        .map(|fault| fault.node.clone().unwrap())
        .collect();
    holders.sort();
    assert_eq!(holders, vec!["node-1", "node-2", "node-3"]);
    assert_eq!(nodes_that_got_a_fault(&cluster).await, vec![0, 1, 2]);
    for node in &cluster.nodes {
        let injected = node.injected.lock().await;
        // Each node's share names that node, and the owner re-plans it
        // as a network fault rather than a target-owner fault.
        assert_eq!(injected[0].request.fault_type, FaultType::DnsNxdomain);
        assert_eq!(
            injected[0].evidence, None,
            "no replica evidence for traffic"
        );
    }
}

#[tokio::test]
async fn a_network_fault_from_one_source_lands_only_where_that_source_runs() {
    let mut other_tenant = instance("team-b/frontend-0", "frontend", "ready");
    other_tenant.namespace = "team-b".to_string();
    let cluster = start_cluster(vec![
        ("node-1", vec![instance("default/web-0", "web", "ready")]),
        ("node-2", vec![other_tenant]),
        (
            "node-3",
            vec![instance("default/frontend-0", "frontend", "ready")],
        ),
    ])
    .await;

    let partition = network(FaultType::Partition {
        source_app: Some("frontend".to_string()),
    });
    let (status, body) = inject(&cluster, 0, &partition).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(nodes_that_got_a_fault(&cluster).await, vec![2]);

    // A source with no running instance anywhere is refused up front.
    let nowhere = network(FaultType::Delay {
        delay_ns: 300_000_000,
        jitter_ns: 0,
        source_app: Some("worker".to_string()),
    });
    let (status, body) = inject(&cluster, 0, &nowhere).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("worker"), "{body}");
    assert_eq!(injected_count(&cluster).await, 1);
}

#[tokio::test]
async fn the_cluster_fault_list_and_clear_reach_every_node() {
    let cluster = start_cluster(vec![
        ("node-1", vec![]),
        (
            "node-2",
            vec![
                instance("default/web-0", "web", "ready"),
                instance("default/web-1", "web", "ready"),
            ],
        ),
    ])
    .await;
    assert_eq!(inject(&cluster, 0, &kill(1)).await.0, StatusCode::OK);

    let client = reqwest::Client::new();
    let listing: ClusterFaultList = client
        .get(format!("{}/v1/fault?cluster=true", cluster.nodes[0].url))
        .bearer_auth(&cluster.operator)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(listing.warnings.is_empty(), "{:?}", listing.warnings);
    assert_eq!(listing.faults.len(), 1);
    assert_eq!(listing.faults[0].node.as_deref(), Some("node-2"));

    let response = client
        .delete(format!("{}/v1/fault", cluster.nodes[0].url))
        .bearer_auth(&cluster.operator)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let message = response.text().await.unwrap();
    assert!(message.contains("node-2: node-2 cleared 1"), "{message}");
    assert!(cluster.nodes[1].injected.lock().await.is_empty());
}

/// A team's chaos token reads and clears its own faults on every node
/// (#2844), and never sees or touches another tenant's.
#[tokio::test]
async fn a_scoped_token_lists_and_clears_only_its_own_faults_on_every_node() {
    let mut team_b_web = instance("team-b/web-0", "web", "ready");
    team_b_web.namespace = "team-b".to_string();
    let mut team_a_web = instance("team-a/web-0", "web", "ready");
    team_a_web.namespace = "team-a".to_string();
    let cluster = start_cluster(vec![
        ("node-1", vec![team_a_web]),
        ("node-2", vec![team_b_web]),
    ])
    .await;
    for namespace in ["team-a", "team-b"] {
        let mut request = network(FaultType::DnsNxdomain);
        request.namespace = Some(namespace.to_string());
        let (status, body) = inject(&cluster, 0, &request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    assert_eq!(injected_count(&cluster).await, 4, "one per tenant per node");

    let client = reqwest::Client::new();
    let list = |token: String| {
        let client = client.clone();
        let url = format!("{}/v1/fault?cluster=true", cluster.nodes[1].url);
        async move {
            let listing: ClusterFaultList = client
                .get(url)
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            // One row per injection, with every node it's on (#2876).
            let mut seen: Vec<String> = listing
                .faults
                .iter()
                .map(|fault| {
                    format!(
                        "{}@{}",
                        fault.namespace.as_deref().unwrap_or("-"),
                        fault.nodes.join("+")
                    )
                })
                .collect();
            seen.sort();
            seen
        }
    };
    assert_eq!(
        list(cluster.team_a_deployer.clone()).await,
        vec!["team-a@node-1+node-2"]
    );

    let refused = client
        .delete(format!(
            "{}/v1/fault?namespace=team-b",
            cluster.nodes[1].url
        ))
        .bearer_auth(&cluster.team_a_deployer)
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);
    assert_eq!(injected_count(&cluster).await, 4);

    let response = client
        .delete(format!("{}/v1/fault", cluster.nodes[1].url))
        .bearer_auth(&cluster.team_a_deployer)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let message = response.text().await.unwrap();
    assert!(message.contains("node-2 cleared 1"), "{message}");
    assert!(message.contains("node-1: node-1 cleared 1"), "{message}");
    assert_eq!(
        list(cluster.operator.clone()).await,
        vec!["team-b@node-1+node-2"]
    );
}

/// A delay on `db` from every caller, the way an agent injects one.
fn delay_on_db() -> FaultRequest {
    FaultRequest {
        target_service: "db".to_string(),
        ..network(FaultType::Delay {
            delay_ns: 200_000_000,
            jitter_ns: 0,
            source_app: None,
        })
    }
}

/// #2876: one injection is one fault with one id, however many nodes run
/// its callers. The cluster list shows one row naming every node, and
/// clearing that id, from any node, clears every node's copy.
#[tokio::test]
async fn one_injection_on_three_nodes_is_one_fault_cleared_everywhere_by_its_id() {
    let cluster = start_cluster(vec![
        ("node-1", vec![]),
        ("node-2", vec![instance("default/db-0", "db", "ready")]),
        ("node-3", vec![]),
    ])
    .await;
    let everywhere = vec!["node-1", "node-2", "node-3"];

    let (status, body) = inject(&cluster, 1, &delay_on_db()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let injected: FaultSummary = serde_json::from_value(body).unwrap();
    assert_eq!(injected.nodes, everywhere);
    assert_eq!(injected_count(&cluster).await, 3);

    let listing: ClusterFaultList = cluster.get_json(2, "/v1/fault?cluster=true").await;
    assert_eq!(listing.faults.len(), 1, "{:?}", listing.faults);
    let fault = &listing.faults[0];
    assert_eq!(fault.id, injected.id);
    assert_eq!(fault.node, injected.node);
    assert_eq!(fault.nodes, everywhere);

    // `relish fault clear ID`, connected to node-3, as an agent runs it.
    let message = crate::relish::fault::clear_with(
        &operator_at(&cluster, 2),
        Some(fault.id.to_string()),
        None,
        None,
        false,
    )
    .await
    .unwrap();
    assert_eq!(injected_count(&cluster).await, 0, "{message}");
    for node in &everywhere {
        assert!(message.contains(node), "{node} not in: {message}");
    }
}

/// #2876: clearing any copy of an injection, by the id its own node gave
/// it, clears the injection's other copies too.
#[tokio::test]
async fn clearing_one_copy_of_an_injection_clears_every_copy() {
    let cluster = start_cluster(vec![
        ("node-1", vec![]),
        ("node-2", vec![instance("default/db-0", "db", "ready")]),
        ("node-3", vec![]),
    ])
    .await;
    // Something else first, so node-3's copy gets an id of its own.
    let mut other = network(FaultType::DnsNxdomain);
    other.target_node = Some("node-3".to_string());
    assert_eq!(inject(&cluster, 2, &other).await.0, StatusCode::OK);
    assert_eq!(inject(&cluster, 0, &delay_on_db()).await.0, StatusCode::OK);
    let copy = cluster.nodes[2]
        .injected
        .lock()
        .await
        .iter()
        .find(|fault| fault.injection.is_some())
        .map(|fault| fault.id)
        .unwrap();

    let (status, body) = relay(
        &cluster,
        reqwest::Method::DELETE,
        &format!("/v1/fault/{copy}?node=node-3"),
        Some(cluster.operator.as_str()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Only the unrelated fault on node-3 is left.
    assert_eq!(injected_count(&cluster).await, 1, "{body}");
    let left = cluster.nodes[2].injected.lock().await;
    assert_eq!(left[0].request.fault_type, FaultType::DnsNxdomain);
}

/// #2877: `relish fault clear` with no target clears every fault the token
/// may clear (in scope for a scoped token, cluster-wide unscoped) and says
/// what it cleared; `--node` narrows it to one node. Nothing prompts, so
/// `--yes` and `-o json` need nothing more.
#[tokio::test]
async fn a_clear_with_no_target_clears_what_the_token_may_clear() {
    let mut team_b_web = instance("team-b/web-0", "web", "ready");
    team_b_web.namespace = "team-b".to_string();
    let mut team_a_web = instance("team-a/web-0", "web", "ready");
    team_a_web.namespace = "team-a".to_string();
    let cluster = start_cluster(vec![
        ("node-1", vec![team_a_web]),
        ("node-2", vec![team_b_web]),
    ])
    .await;
    for namespace in ["team-a", "team-b"] {
        let mut request = network(FaultType::DnsNxdomain);
        request.namespace = Some(namespace.to_string());
        assert_eq!(inject(&cluster, 0, &request).await.0, StatusCode::OK);
    }
    assert_eq!(injected_count(&cluster).await, 4);

    // A scoped token: its own namespace, on both nodes, and nothing else.
    let team_a = crate::relish::client::BunClient::new(&cluster.nodes[1].url)
        .with_token(&cluster.team_a_deployer);
    let message = crate::relish::fault::clear_with(&team_a, None, None, None, true)
        .await
        .unwrap();
    assert_eq!(injected_count(&cluster).await, 2, "{message}");
    assert!(message.contains("node-1: node-1 cleared 1"), "{message}");
    for node in &cluster.nodes {
        for fault in node.injected.lock().await.iter() {
            assert_eq!(fault.request.namespace.as_deref(), Some("team-b"));
        }
    }

    // Unscoped, narrowed to one node: only that node's copy goes.
    let operator = operator_at(&cluster, 0);
    let message = crate::relish::fault::clear_with(&operator, None, None, Some("node-2"), true)
        .await
        .unwrap();
    assert!(message.starts_with("node-2: "), "{message}");
    assert_eq!(cluster.nodes[0].injected.lock().await.len(), 1);
    assert!(cluster.nodes[1].injected.lock().await.is_empty());

    // Unscoped with no target: everything left, cluster-wide. As JSON the
    // answer is one message, with nothing asked on the way.
    let message = crate::relish::fault::clear_with(&operator, None, None, None, false)
        .await
        .unwrap();
    assert_eq!(injected_count(&cluster).await, 0, "{message}");
    let json = crate::relish::output::format_output(
        &crate::relish::output::Message {
            message: message.clone(),
        },
        crate::relish::OutputFormat::Json,
    )
    .unwrap();
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["message"], message);
}

#[tokio::test]
async fn top_merges_every_node_and_warns_about_the_missing_one() {
    let cluster = start_cluster(vec![
        ("node-1", vec![instance("default/web-0", "web", "ready")]),
        (
            "node-2",
            vec![
                instance("default/web-0", "web", "ready"),
                instance("default/api-0", "api", "ready"),
            ],
        ),
    ])
    .await;
    cluster.add_unreachable_member("node-3").await;

    let top: crate::bun::top::ClusterTop = cluster.get_json(0, "/v1/top?cluster=true").await;
    let rows: Vec<_> = top
        .rows
        .iter()
        .map(|row| (row.node.as_str(), row.instance.app_name.as_str()))
        .collect();
    assert_eq!(
        rows,
        vec![("node-1", "web"), ("node-2", "api"), ("node-2", "web")]
    );
    assert_eq!(top.warnings.len(), 1, "{:?}", top.warnings);
    assert!(
        top.warnings[0].starts_with("node node-3"),
        "{:?}",
        top.warnings
    );

    // Without `cluster`, a node answers for itself only.
    let local: Vec<crate::bun::top::TopRow> = cluster.get_json(1, "/v1/top").await;
    assert!(local.iter().all(|row| row.node == "node-2"));
    assert_eq!(local.len(), 2);
}

async fn relay(
    cluster: &FakeCluster,
    method: reqwest::Method,
    path: &str,
    token: Option<&str>,
) -> (StatusCode, String) {
    let mut request =
        reqwest::Client::new().request(method, format!("{}{path}", cluster.nodes[0].url));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let response = request.send().await.unwrap();
    let status = StatusCode::from_u16(response.status().as_u16()).unwrap();
    (status, response.text().await.unwrap())
}

#[tokio::test]
async fn the_relay_reaches_a_peer_with_the_callers_own_credential() {
    let cluster = start_cluster(vec![
        ("node-1", vec![]),
        (
            "node-2",
            vec![
                instance("default/web-0", "web", "ready"),
                instance("default/api-0", "api", "ready"),
            ],
        ),
    ])
    .await;
    let operator = Some(cluster.operator.as_str());

    let (status, body) = relay(
        &cluster,
        reqwest::Method::GET,
        "/v1/nodes/node-2/relay/v1/status",
        operator,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let statuses: Vec<InstanceStatus> = serde_json::from_str(&body).unwrap();
    assert_eq!(statuses.len(), 2);

    // A scoped caller stays scoped on the far side: the peer filtered with
    // the caller's token, not a node identity that sees everything.
    let (status, body) = relay(
        &cluster,
        reqwest::Method::GET,
        "/v1/nodes/node-2/relay/v1/status",
        Some(&cluster.api_reader),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let statuses: Vec<InstanceStatus> = serde_json::from_str(&body).unwrap();
    let apps: Vec<_> = statuses.iter().map(|s| s.app_name.as_str()).collect();
    assert_eq!(apps, vec!["api"]);

    // No credential, no relay.
    let (status, _) = relay(
        &cluster,
        reqwest::Method::GET,
        "/v1/nodes/node-2/relay/v1/status",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// `relish wtf` reads each node's `/v1/diagnostics` through the relay,
/// which forwards the caller's own credential. So the node that answers
/// filters the per-instance evidence to the caller's scope: a token scoped
/// to `api` relayed to node-2 reads `api`'s latency and not `web`'s.
#[tokio::test]
async fn relayed_diagnostics_are_filtered_by_the_node_that_answers() {
    use crate::mayo::types::{MetricKey, Sample};
    let now = Sample::now(0.0).timestamp;
    let directory = tempfile::tempdir().unwrap();
    let mut store = MayoStore::new(directory.path().to_path_buf());
    for (app, instance) in [("default/web", "web-0"), ("default/api", "api-0")] {
        for le in ["0.1", "+Inf"] {
            for (at, value) in [(now - 70, 10.0), (now - 10, 20.0)] {
                let labels = std::collections::BTreeMap::from([
                    ("app".to_string(), app.to_string()),
                    ("instance".to_string(), instance.to_string()),
                    ("namespace".to_string(), "default".to_string()),
                    ("le".to_string(), le.to_string()),
                ]);
                let key = MetricKey::with_labels("http_request_duration_seconds_bucket", labels);
                store.insert(&key, Sample::at(at, value));
            }
        }
    }
    store.flush().await.unwrap();
    let cluster = start_cluster_with_metrics(
        vec![("node-1", vec![]), ("node-2", vec![])],
        Vec::new(),
        Some(Arc::new(RwLock::new(store))),
    )
    .await;
    let latency_apps = |body: &str| -> Vec<String> {
        let snapshot: crate::bun::diagnostics::LocalDiagnosticSnapshot =
            serde_json::from_str(body).unwrap();
        let mut apps: Vec<String> = snapshot
            .latency
            .value()
            .expect("latency")
            .iter()
            .map(|row| row.app.clone())
            .collect();
        apps.sort();
        apps
    };
    let path = "/v1/nodes/node-2/relay/v1/diagnostics";

    let (status, body) = relay(
        &cluster,
        reqwest::Method::GET,
        path,
        Some(&cluster.operator),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(latency_apps(&body), ["api", "web"]);

    let (status, body) = relay(
        &cluster,
        reqwest::Method::GET,
        path,
        Some(&cluster.api_reader),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(latency_apps(&body), ["api"]);
}

/// A node-kill fault leaves the target's API open while gossip calls it
/// dead. The relay must still reach it, or nobody outside the cluster
/// network can watch it or clear the fault.
#[tokio::test]
async fn the_relay_reaches_a_member_gossip_no_longer_counts_as_alive() {
    let cluster = start_cluster(vec![
        ("node-1", vec![]),
        ("node-2", vec![instance("default/web-0", "web", "ready")]),
    ])
    .await;
    cluster
        .membership
        .write()
        .await
        .retain(|member| member.node_id != crate::meat::NodeId::new("node-2"));

    let (status, body) = relay(
        &cluster,
        reqwest::Method::GET,
        "/v1/nodes/node-2/relay/v1/status",
        Some(cluster.operator.as_str()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let statuses: Vec<InstanceStatus> = serde_json::from_str(&body).unwrap();
    assert_eq!(statuses.len(), 1);
    cluster.stop.cancel();
}

/// Gossip stops publishing a member once it declares it dead, which is
/// exactly when a node-kill fault needs clearing. The entry node must
/// still reach the killed node's open API, or the clear that would heal
/// it is refused and the node stays dead until the fault expires.
#[tokio::test]
async fn a_node_fault_clear_reaches_a_member_gossip_has_declared_dead() {
    let cluster = start_cluster(vec![
        ("node-1", vec![]),
        (
            "node-2",
            vec![
                instance("default/web-0", "web", "ready"),
                instance("default/web-1", "web", "ready"),
            ],
        ),
    ])
    .await;
    assert_eq!(inject(&cluster, 0, &kill(1)).await.0, StatusCode::OK);
    assert_eq!(cluster.nodes[1].injected.lock().await.len(), 1);

    // Gossip declares node-2 dead: it vanishes from the published view.
    let dead = crate::meat::NodeId::new("node-2");
    let live: Vec<_> = cluster
        .membership
        .read()
        .await
        .iter()
        .filter(|member| member.node_id != dead)
        .cloned()
        .collect();
    *cluster.membership.write().await = live.clone();
    cluster
        .known
        .refresh(
            roster_of(&live, crate::mustard::state::NodeState::Alive),
            &Default::default(),
            std::time::Instant::now(),
        )
        .await;

    let (status, body) = relay(
        &cluster,
        reqwest::Method::DELETE,
        "/v1/fault/1?node=node-2",
        Some(cluster.operator.as_str()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("node-2 cleared fault 1"), "{body}");
    assert!(cluster.nodes[1].injected.lock().await.is_empty());
    cluster.stop.cancel();
}

/// Put `request` on `cluster.nodes[node]` as fault `id`, as if it had been
/// injected there.
async fn plant(cluster: &FakeCluster, node: usize, id: u64, request: FaultRequest) {
    cluster.nodes[node].injected.lock().await.push(FakeFault {
        id,
        request,
        evidence: None,
        injection: None,
    });
}

/// A node-kill fault on `node`.
fn node_kill(node: &str) -> FaultRequest {
    FaultRequest {
        fault_type: FaultType::NodeKill {
            kill_containers: false,
        },
        target_service: String::new(),
        target_node: Some(node.to_string()),
        duration: std::time::Duration::from_secs(60),
        ..kill(0)
    }
}

/// A DNS fault on `web` in `namespace`.
fn dns_in(namespace: &str) -> FaultRequest {
    FaultRequest {
        namespace: Some(namespace.to_string()),
        ..network(FaultType::DnsNxdomain)
    }
}

/// `DELETE path` on `cluster.nodes[entry]` as `token`.
async fn clear_as(
    cluster: &FakeCluster,
    entry: usize,
    path: &str,
    token: &str,
) -> (StatusCode, String) {
    let response = reqwest::Client::new()
        .delete(format!("{}{path}", cluster.nodes[entry].url))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    let status = StatusCode::from_u16(response.status().as_u16()).unwrap();
    (status, response.text().await.unwrap())
}

async fn fault_ids(cluster: &FakeCluster, node: usize) -> Vec<u64> {
    let injected = cluster.nodes[node].injected.lock().await;
    injected.iter().map(|fault| fault.id).collect()
}

/// `relish fault clear ID` and `relish agent fault clear ID` send
/// `?node=OWNER`, which only routes the clear. A granted agent
/// clears a workload fault in its namespace that way, on the node that
/// holds it.
#[tokio::test]
async fn a_granted_agent_clears_a_workload_fault_by_id_on_the_node_it_names() {
    let cluster = start_cluster(vec![("node-1", vec![]), ("node-2", vec![])]).await;
    plant(&cluster, 0, 2, dns_in("team-a")).await;

    let (status, body) = clear_as(
        &cluster,
        0,
        "/v1/fault/2?node=node-1&acknowledged=true",
        &cluster.team_a_agent,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(fault_ids(&cluster, 0).await.is_empty());
    cluster.stop.cancel();
}

/// A node fault's clear is a person's: an agent token with the fault grant
/// is refused it, and the refusal comes from the fault the node holds, not
/// from the request's query. Two node faults, a kill and node pressure, on
/// the node asked, with and without `?node=`, and as a peer's fan-out
/// (`?local=true`). The operator then clears the same faults, so nothing
/// but the caller stood in the way.
#[tokio::test]
async fn an_agent_never_clears_a_node_fault() {
    let cluster = start_cluster(vec![("node-1", vec![]), ("node-2", vec![])]).await;
    plant(&cluster, 0, 1, node_kill("node-1")).await;
    let pressure = FaultRequest {
        fault_type: FaultType::NodePressure {
            cpu_percentage: 50,
            memory_percentage: 50,
        },
        ..node_kill("node-1")
    };
    plant(&cluster, 0, 2, pressure).await;

    for id in [1, 2] {
        for query in [
            "?node=node-1&acknowledged=true",
            "?acknowledged=true",
            "?node=node-1&acknowledged=true&local=true",
        ] {
            let path = format!("/v1/fault/{id}{query}");
            let (status, body) = clear_as(&cluster, 0, &path, &cluster.team_a_agent).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
            assert!(
                body.contains("an agent token never clears a node fault"),
                "{path}: {body}"
            );
        }
    }
    assert_eq!(fault_ids(&cluster, 0).await, vec![1, 2]);

    for id in [1, 2] {
        let path = format!("/v1/fault/{id}?node=node-1&acknowledged=true");
        let (status, body) = clear_as(&cluster, 0, &path, &cluster.operator).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
    assert!(fault_ids(&cluster, 0).await.is_empty());
    cluster.stop.cancel();
}

/// The request arrives at a node that doesn't hold the fault. It forwards
/// the clear with the caller's own credential, and the node that holds the
/// fault judges it: a node fault and another namespace's fault are
/// refused, the agent's own namespace's fault is cleared.
#[tokio::test]
async fn a_forwarded_agent_clear_is_judged_by_the_node_that_holds_the_fault() {
    let cluster = start_cluster(vec![("node-1", vec![]), ("node-2", vec![])]).await;
    plant(&cluster, 1, 1, node_kill("node-2")).await;
    plant(&cluster, 1, 2, dns_in("team-a")).await;
    plant(&cluster, 1, 3, dns_in("team-b")).await;
    let clear = |id: u64| {
        let path = format!("/v1/fault/{id}?node=node-2&acknowledged=true");
        let cluster = &cluster;
        async move { clear_as(cluster, 0, &path, &cluster.team_a_agent).await }
    };

    let (status, body) = clear(1).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body.contains("an agent token never clears a node fault"),
        "{body}"
    );
    let (status, body) = clear(3).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("team-b"), "{body}");
    assert_eq!(fault_ids(&cluster, 1).await, vec![1, 2, 3]);

    let (status, body) = clear(2).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("node-2 cleared fault 2"), "{body}");
    assert_eq!(fault_ids(&cluster, 1).await, vec![1, 3]);
    cluster.stop.cancel();
}

/// Gossip's roster for `members`, every one in `state`.
fn roster_of(
    members: &[NodeMembershipInfo],
    state: crate::mustard::state::NodeState,
) -> Vec<RosterMember> {
    members
        .iter()
        .map(|info| RosterMember {
            info: info.clone(),
            gossip_address: info.address,
            state,
            incarnation: 1,
            labels: crate::meat::NodeLabels::Heard(Default::default()),
        })
        .collect()
}

fn known_member(name: &str, port: u16) -> NodeMembershipInfo {
    NodeMembershipInfo {
        node_id: crate::meat::NodeId::new(name),
        address: std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        api_advertised: true,
        jobs: None,
    }
}

async fn known_ports(known: &KnownMembers) -> Vec<(String, u16)> {
    let mut ports = Vec::new();
    for name in ["node-1", "node-2", "node-3"] {
        if let Some(address) = known.api_address(&crate::meat::NodeId::new(name)).await {
            ports.push((name.to_string(), address.port()));
        }
    }
    ports
}

#[tokio::test]
async fn known_members_take_a_returning_members_new_address_once() {
    use crate::mustard::state::NodeState::Alive;
    let known = KnownMembers::default();
    let none = Default::default();
    let now = std::time::Instant::now();
    let both = [known_member("node-1", 1001), known_member("node-2", 1002)];
    known.refresh(roster_of(&both, Alive), &none, now).await;
    let one = [known_member("node-1", 1001)];
    known.refresh(roster_of(&one, Alive), &none, now).await;
    let returned = [known_member("node-1", 1001), known_member("node-2", 2002)];
    known.refresh(roster_of(&returned, Alive), &none, now).await;

    assert_eq!(
        known_ports(&known).await,
        vec![("node-1".to_string(), 1001), ("node-2".to_string(), 2002)]
    );
}

/// The #244 behaviour: a node gossip declared dead, then reaped, keeps
/// its last address so a node-kill fault on it can still be cleared.
#[tokio::test]
async fn known_members_keep_a_dead_member_after_gossip_reaps_it() {
    use crate::mustard::state::NodeState::{Alive, Dead};
    let known = KnownMembers::default();
    let none = Default::default();
    let now = std::time::Instant::now();
    let alive = [known_member("node-1", 1001), known_member("node-2", 1002)];
    known.refresh(roster_of(&alive, Alive), &none, now).await;
    let mut roster = roster_of(&alive[..1], Alive);
    roster.extend(roster_of(&alive[1..], Dead));
    known.refresh(roster, &none, now).await;
    known
        .refresh(roster_of(&alive[..1], Alive), &none, now)
        .await;

    assert_eq!(
        known_ports(&known).await,
        vec![("node-1".to_string(), 1001), ("node-2".to_string(), 1002)]
    );
    let down = known.down().await;
    assert_eq!(down.len(), 1);
    assert_eq!(down[0].info.node_id.0, "node-2");
    assert_eq!(down[0].state, Dead);
}

// A member gossip passed on before it spoke for itself counts from when this
// node first listed it so, and stops once its labels arrive or it goes down
// (#3454).
#[tokio::test]
async fn known_members_time_how_long_a_members_labels_have_been_unheard() {
    use crate::mustard::state::NodeState::{Alive, Dead};
    let known = KnownMembers::default();
    let none = Default::default();
    let start = std::time::Instant::now();
    let at = |secs| start + std::time::Duration::from_secs(secs);
    let members = [known_member("node-1", 1001), known_member("node-2", 1002)];
    let heard = roster_of(&members, Alive);
    let mut unheard = heard.clone();
    unheard[1].labels = crate::meat::NodeLabels::Unheard;

    known.refresh(unheard.clone(), &none, start).await;
    known.refresh(unheard.clone(), &none, at(70)).await;
    assert_eq!(
        known.labels_unheard_secs(at(75)).await,
        std::collections::HashMap::from([(crate::meat::NodeId::new("node-2"), 75)])
    );
    known.refresh(heard, &none, at(80)).await;
    assert!(known.labels_unheard_secs(at(81)).await.is_empty());

    // Unheard again after a return: the count starts again.
    known.refresh(unheard.clone(), &none, at(100)).await;
    assert_eq!(
        known.labels_unheard_secs(at(101)).await,
        std::collections::HashMap::from([(crate::meat::NodeId::new("node-2"), 1)])
    );
    unheard[1].state = Dead;
    known.refresh(unheard, &none, at(110)).await;
    assert!(known.labels_unheard_secs(at(111)).await.is_empty());
}

// A clean shutdown announces a graceful leave, but a rebooting council
// voter still holds its seat: `relish nodes` must keep showing it, as
// `left`, after gossip reaps it, until it comes back or is retired (#2164).
#[tokio::test]
async fn known_members_keep_a_member_that_left_until_it_returns_or_is_retired() {
    use crate::mustard::state::NodeState::{Alive, Left};
    let known = KnownMembers::default();
    let none = Default::default();
    let now = std::time::Instant::now();
    let alive = [known_member("node-1", 1001), known_member("node-2", 1002)];
    known.refresh(roster_of(&alive, Alive), &none, now).await;
    let mut roster = roster_of(&alive[..1], Alive);
    roster.extend(roster_of(&alive[1..], Left));
    known.refresh(roster.clone(), &none, now).await;
    let down = known.down().await;
    assert_eq!(down.len(), 1);
    assert_eq!(down[0].info.node_id.0, "node-2");
    assert_eq!(down[0].state, Left);

    // Gossip reaps the Left entry; it stays left, not dead.
    known
        .refresh(roster_of(&alive[..1], Alive), &none, now)
        .await;
    let down = known.down().await;
    assert_eq!(down.len(), 1);
    assert_eq!(down[0].state, Left);

    // It comes back: no longer down.
    known.refresh(roster_of(&alive, Alive), &none, now).await;
    assert!(known.down().await.is_empty());

    // It leaves again and is retired: forgotten at once.
    known.refresh(roster, &none, now).await;
    let retired = std::collections::BTreeSet::from(["node-2".to_string()]);
    known
        .refresh(roster_of(&alive[..1], Alive), &retired, now)
        .await;
    assert_eq!(
        known_ports(&known).await,
        vec![("node-1".to_string(), 1001)]
    );
    assert!(known.down().await.is_empty());
}

#[tokio::test]
async fn known_members_forget_a_retired_member_live_or_remembered() {
    use crate::mustard::state::NodeState::{Alive, Dead};
    let known = KnownMembers::default();
    let none = std::collections::BTreeSet::new();
    let now = std::time::Instant::now();
    let all = [
        known_member("node-1", 1001),
        known_member("node-2", 1002),
        known_member("node-3", 1003),
    ];
    known.refresh(roster_of(&all, Alive), &none, now).await;
    // node-2 dies and is reaped; node-3 is still dead in gossip's table.
    let mut roster = roster_of(&all[..1], Alive);
    roster.extend(roster_of(&all[2..], Dead));
    known.refresh(roster.clone(), &none, now).await;

    let retired = std::collections::BTreeSet::from(["node-2".to_string(), "node-3".to_string()]);
    known.refresh(roster, &retired, now).await;

    assert_eq!(
        known_ports(&known).await,
        vec![("node-1".to_string(), 1001)]
    );
}

#[tokio::test]
async fn known_members_forget_a_dead_member_unheard_of_for_the_retention() {
    use crate::mustard::state::NodeState::Alive;
    let known = KnownMembers::default();
    let none = Default::default();
    let start = std::time::Instant::now();
    let alive = [known_member("node-1", 1001), known_member("node-2", 1002)];
    known.refresh(roster_of(&alive, Alive), &none, start).await;
    // node-2 dies and is reaped at once.
    let later = start + std::time::Duration::from_secs(60);
    known
        .refresh(roster_of(&alive[..1], Alive), &none, later)
        .await;

    let just_inside = start + KNOWN_MEMBER_RETENTION;
    known
        .refresh(roster_of(&alive[..1], Alive), &none, just_inside)
        .await;
    assert_eq!(known_ports(&known).await.len(), 2);

    let past = just_inside + std::time::Duration::from_secs(1);
    known
        .refresh(roster_of(&alive[..1], Alive), &none, past)
        .await;
    assert_eq!(
        known_ports(&known).await,
        vec![("node-1".to_string(), 1001)]
    );
}

#[test]
fn known_member_retention_covers_the_longest_fault() {
    assert_eq!(
        KNOWN_MEMBER_RETENTION,
        std::time::Duration::from_secs(24 * 3600)
    );
}

#[test]
fn the_relay_forwards_one_apps_deploy_history_and_nothing_nested() {
    let get = axum::http::Method::GET;
    assert!(relay_allows(&get, "v1/deploys/history/web"));
    assert!(!relay_allows(&get, "v1/deploys/history/"));
    assert!(!relay_allows(&get, "v1/deploys/history/web/extra"));
    assert!(!relay_allows(&get, "v1/deploys/history"));
    assert!(!relay_allows(
        &axum::http::Method::POST,
        "v1/deploys/history/web"
    ));
}

#[test]
fn the_relay_forwards_each_nodes_version_for_wtf() {
    let get = axum::http::Method::GET;
    assert!(relay_allows(&get, "v1/version"));
    assert!(!relay_allows(&axum::http::Method::POST, "v1/version"));
}

/// `relish apply --wait` asks every node for its routing, which only that
/// node knows: a service is ready once every node routes to it (#2570).
/// Only the whole list; one name's answer isn't needed.
#[test]
fn the_relay_forwards_each_nodes_routing_for_apply_wait() {
    let get = axum::http::Method::GET;
    assert!(relay_allows(&get, "v1/resolve"));
    assert!(!relay_allows(&axum::http::Method::POST, "v1/resolve"));
    assert!(!relay_allows(&get, "v1/resolve/web"));
}

/// `relish apply --wait` shows the last lines of an instance that's failing
/// its check, and asks only the node that runs it, so a node that doesn't
/// answer can't hold them up (#3375). The target checks the caller's token
/// for the app's logs, as it does without the relay.
#[test]
fn the_relay_forwards_one_nodes_log_entries_for_apply_wait() {
    let get = axum::http::Method::GET;
    assert!(relay_allows(&get, "v1/logs/entries/web/default"));
    assert!(!relay_allows(
        &axum::http::Method::POST,
        "v1/logs/entries/web/default"
    ));
    assert!(!relay_allows(&get, "v1/logs/entries/web"));
    assert!(!relay_allows(&get, "v1/logs/entries/web/default/more"));
    assert!(!relay_allows(&get, "v1/logs/query/web/default"));
    assert!(!relay_allows(&get, "v1/logs/sql"));
}

/// #3375: the lines `relish apply --wait` shows for a failing check come
/// through the entry node from the node the instance runs on, last ones
/// only, and a token that can't read the app's logs there gets none.
#[tokio::test]
async fn a_failing_checks_log_lines_come_from_its_own_node_through_the_relay() {
    let failing = || {
        let mut row = instance("default__web-0", "web", "starting");
        row.health = Some(crate::bun::health::InstanceHealth {
            phase: crate::bun::health::HealthPhase::Starting,
            for_seconds: Some(1),
            limit_seconds: Some(60),
            probe: "http port 8080 path /healthz".to_string(),
            last_failure: Some("404".to_string()),
            failing_seconds: Some(1),
            failed_probes: 2,
            max_failed_probes: None,
            withdrawals_last_hour: 0,
        });
        row
    };
    // Each node has an instance of this name, as after a move.
    let cluster = start_cluster(vec![
        ("node-1", vec![failing()]),
        ("node-2", vec![failing()]),
    ])
    .await;
    let rows = vec![crate::bun::agent::ClusterInstanceStatus {
        node: "node-2".to_string(),
        instance: failing(),
    }];
    let client = |token: &str| {
        crate::relish::client::BunClient::new_with_token(&cluster.nodes[0].url, Some(token))
    };
    let operator = client(&cluster.operator);
    let mut reader = crate::relish::failing_checks::TailReader::default();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let tails = loop {
        let tails = reader.read(&operator, &rows, |_, _| true);
        if !tails.is_empty() {
            break tails;
        }
        assert!(std::time::Instant::now() < deadline, "no lines arrived");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    let key = ("node-2".to_string(), "default__web-0".to_string());
    let expected: Vec<String> = (3..=8)
        .map(|line| format!("default__web-0 line {line} on node-2"))
        .collect();
    assert_eq!(tails.get(&key), Some(&expected));
    // This one may read only the `api` app.
    let refused = client(&cluster.api_reader)
        .via_node("node-2")
        .unwrap()
        .instance_log_tail("web", "default", "default__web-0", 6)
        .await;
    assert!(
        matches!(
            refused,
            Err(crate::relish::RelishError::ApiError { status: 403, .. })
        ),
        "{refused:?}"
    );
}

/// `relish wtf` asks every node for its GitOps view, since only a node knows
/// whether its own `[gitops]` drifts; without this every cluster's check
/// came back UNKNOWN (#1286). Configuring GitOps stays off the relay.
#[test]
fn the_relay_forwards_each_nodes_gitops_status_for_wtf() {
    let get = axum::http::Method::GET;
    assert!(relay_allows(&get, "v1/gitops"));
    assert!(!relay_allows(&axum::http::Method::POST, "v1/gitops"));
    assert!(!relay_allows(&axum::http::Method::POST, "v1/gitops/config"));
    assert!(!relay_allows(&get, "v1/gitops/config"));
}

#[test]
fn the_relay_forwards_exec_to_one_app_and_nothing_nested() {
    let post = axum::http::Method::POST;
    assert!(relay_allows(&post, "v1/exec/web/default"));
    assert!(!relay_allows(&post, "v1/exec/web/default/extra"));
    assert!(!relay_allows(&post, "v1/exec/web"));
    assert!(!relay_allows(&post, "v1/exec//default"));
    assert!(!relay_allows(
        &axum::http::Method::GET,
        "v1/exec/web/default"
    ));
}

#[tokio::test]
async fn the_relay_forwards_only_the_diagnostic_reads() {
    let cluster = start_cluster(vec![
        ("node-1", vec![]),
        ("node-2", vec![instance("default/web-0", "web", "ready")]),
    ])
    .await;
    let operator = Some(cluster.operator.as_str());
    for (method, path) in [
        (reqwest::Method::POST, "/v1/nodes/node-2/relay/v1/fault"),
        (reqwest::Method::GET, "/v1/nodes/node-2/relay/v1/token/list"),
        (reqwest::Method::DELETE, "/v1/nodes/node-2/relay/v1/fault"),
        (
            reqwest::Method::GET,
            "/v1/nodes/node-2/relay/v1/nodes/node-1/relay/v1/status",
        ),
    ] {
        let (status, body) = relay(&cluster, method.clone(), path, operator).await;
        assert!(
            status == StatusCode::NOT_FOUND || status == StatusCode::METHOD_NOT_ALLOWED,
            "{method} {path} was relayed: {status} {body}"
        );
    }
    assert_eq!(injected_count(&cluster).await, 0);

    let (status, body) = relay(
        &cluster,
        reqwest::Method::GET,
        "/v1/nodes/node-9/relay/v1/status",
        operator,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(body.contains("node-9"), "{body}");
}

/// An encoded `\` decodes into one segment, which a URL would read as `/`
/// and then resolve its `..`s: the relay refuses it at the entry node, so it
/// never leaves for the peer as `GET /v1/token/list`. The same goes
/// for encoded tabs and newlines, which a URL drops.
#[tokio::test]
async fn the_relay_refuses_encoded_backslashes_tabs_and_newlines() {
    let cluster = start_cluster(vec![
        ("node-1", vec![]),
        ("node-2", vec![instance("default/web-0", "web", "ready")]),
    ])
    .await;
    let operator = Some(cluster.operator.as_str());
    for path in [
        "/v1/nodes/node-2/relay/v1/deploys/history/..%5C..%5Ctoken%5Clist",
        "/v1/nodes/node-2/relay/v1/deploys/history/..%5c..%5cstatus",
        "/v1/nodes/node-2/relay/v1/deploys/history/.%09.",
        "/v1/nodes/node-2/relay/v1/deploys/history/.%0A.",
        "/v1/nodes/node-2/relay/v1/status%09",
    ] {
        let (status, body) = relay(&cluster, reqwest::Method::GET, path, operator).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "GET {path} was relayed: {body}"
        );
        assert!(
            body.contains("does not forward"),
            "GET {path} was not refused by the relay: {body}"
        );
    }

    // The ordinary relay still works beside them.
    let (status, body) = relay(
        &cluster,
        reqwest::Method::GET,
        "/v1/nodes/node-2/relay/v1/status",
        operator,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn the_relay_keeps_the_query_string() {
    let cluster = start_cluster(vec![
        ("node-1", vec![]),
        (
            "node-2",
            vec![
                instance("default/web-0", "web", "ready"),
                instance("default/web-1", "web", "ready"),
            ],
        ),
    ])
    .await;
    assert_eq!(inject(&cluster, 1, &kill(1)).await.0, StatusCode::OK);
    let (status, body) = relay(
        &cluster,
        reqwest::Method::GET,
        "/v1/nodes/node-2/relay/v1/fault?cluster=true",
        Some(&cluster.operator),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listing: ClusterFaultList = serde_json::from_str(&body).unwrap();
    assert_eq!(listing.faults.len(), 1);
}

/// A followed event stream never ends, and the relay buffers a whole answer
/// before it replies, so it used to hold the request until 8 MiB of events
/// had arrived (#2393). It refuses one instead.
#[tokio::test]
async fn the_relay_refuses_a_followed_event_stream() {
    let cluster = start_cluster(vec![("node-1", vec![]), ("node-2", vec![])]).await;
    let (status, body) = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        relay(
            &cluster,
            reqwest::Method::GET,
            "/v1/nodes/node-2/relay/v1/events?follow=true",
            Some(&cluster.operator),
        ),
    )
    .await
    .expect("the relay answers instead of buffering the stream");
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("/v1/events?follow=true"), "{body}");

    // A page of events is still relayed: whatever node-2 answers (this
    // fake keeps no event store), it isn't the relay's refusal.
    let (status, body) = relay(
        &cluster,
        reqwest::Method::GET,
        "/v1/nodes/node-2/relay/v1/events?follow=false",
        Some(&cluster.operator),
    )
    .await;
    assert_ne!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// `default/db`, a managed-volume app whose volumes live on `homes`.
fn volume_app(homes: &[&str]) -> crate::bun::diagnostics::DesiredAppEvidence {
    crate::bun::diagnostics::DesiredAppEvidence {
        drain_waiting: Vec::new(),
        force_stopped_on: Vec::new(),
        moving_copies: Vec::new(),
        owner: None,
        app: "db".to_string(),
        namespace: "default".to_string(),
        desired_replicas: u32::try_from(homes.len()).unwrap(),
        scheduled_replicas: u32::try_from(homes.len()).unwrap(),
        placements: homes.iter().map(|home| (home.to_string(), 1)).collect(),
        service_port: None,
        volume_held_on: Vec::new(),
        blocked: None,
        volume_home_away: None,
        volume_home_unheard: None,
        unschedulable: None,
        rollout_failed: None,
        rollout_waiting_on: Vec::new(),
        volume_homes: homes.iter().map(ToString::to_string).collect(),
        managed_volumes: Vec::new(),
        stopped: false,
        cpu_autoscale: None,
        standby: None,
        last_rehearsal: None,
    }
}

/// Send one snapshot request to the node at `entry` as the operator.
async fn snapshot_call(
    cluster: &FakeCluster,
    entry: usize,
    method: reqwest::Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, String) {
    let mut request = reqwest::Client::new()
        .request(method, format!("{}{path}", cluster.nodes[entry].url))
        .bearer_auth(&cluster.operator);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = StatusCode::from_u16(response.status().as_u16()).unwrap();
    (status, response.text().await.unwrap())
}

/// Run create, list, restore and delete of `db` through the node at `entry`.
async fn every_snapshot_command(cluster: &FakeCluster, entry: usize) -> Vec<(StatusCode, String)> {
    vec![
        snapshot_call(
            cluster,
            entry,
            reqwest::Method::POST,
            "/v1/snapshots/default/db",
            Some(serde_json::json!({ "volume": "/data", "name": "before" })),
        )
        .await,
        snapshot_call(
            cluster,
            entry,
            reqwest::Method::GET,
            "/v1/snapshots/default/db",
            None,
        )
        .await,
        snapshot_call(
            cluster,
            entry,
            reqwest::Method::POST,
            "/v1/snapshots/default/db/restore",
            Some(serde_json::json!({ "name": "before" })),
        )
        .await,
        snapshot_call(
            cluster,
            entry,
            reqwest::Method::DELETE,
            "/v1/snapshots/default/db/before",
            None,
        )
        .await,
    ]
}

async fn snapshot_log(cluster: &FakeCluster, entry: usize) -> Vec<String> {
    cluster.nodes[entry].snapshots.lock().await.clone()
}

const EVERY_SNAPSHOT_COMMAND: [&str; 4] = [
    "create db/before",
    "list db",
    "restore db/before",
    "delete db/before",
];

/// #482: a node with a stale copy of an app's volume (or none) must not
/// answer snapshot requests from it. Whichever node receives them, they act
/// on the node that holds the app's volume.
#[tokio::test]
async fn snapshot_commands_reach_the_node_that_holds_the_apps_volume() {
    let cluster = start_cluster_with_desired(
        vec![("node-1", vec![]), ("node-2", vec![]), ("node-3", vec![])],
        vec![volume_app(&["node-2"])],
    )
    .await;
    for entry in [0, 2] {
        let answers = every_snapshot_command(&cluster, entry).await;
        let statuses: Vec<StatusCode> = answers.iter().map(|(status, _)| *status).collect();
        assert_eq!(
            statuses,
            [
                StatusCode::CREATED,
                StatusCode::OK,
                StatusCode::OK,
                StatusCode::OK
            ],
            "{answers:?}"
        );
        let listed: Vec<crate::grill::snapshot::SnapshotMeta> =
            serde_json::from_str(&answers[1].1).unwrap();
        assert_eq!(listed[0].name, "node-2", "listed another node's snapshots");
    }
    assert!(snapshot_log(&cluster, 0).await.is_empty());
    assert!(snapshot_log(&cluster, 2).await.is_empty());
    let mut expected = EVERY_SNAPSHOT_COMMAND.to_vec();
    expected.extend(EVERY_SNAPSHOT_COMMAND);
    assert_eq!(snapshot_log(&cluster, 1).await, expected);
}

/// A replica's own node acts on its own volume: each replica of a
/// multi-replica volume app has its own copy, and the node that holds one is
/// the right place for it.
#[tokio::test]
async fn a_snapshot_request_on_one_of_the_volume_homes_stays_there() {
    let cluster = start_cluster_with_desired(
        vec![("node-1", vec![]), ("node-2", vec![]), ("node-3", vec![])],
        vec![volume_app(&["node-1", "node-2"])],
    )
    .await;
    for entry in [0, 1] {
        for (status, body) in every_snapshot_command(&cluster, entry).await {
            assert!(status.is_success(), "{status} {body}");
        }
        assert_eq!(snapshot_log(&cluster, entry).await, EVERY_SNAPSHOT_COMMAND);
    }
    assert!(snapshot_log(&cluster, 2).await.is_empty());
}

/// #3367 review: a node where a forced drain stopped one of several replicas
/// isn't among the app's homes, but its copy is the one an operator there
/// means: it may hold writes no snapshot has.
#[tokio::test]
async fn a_snapshot_request_where_a_forced_drain_stopped_a_replica_stays_there() {
    let mut db = volume_app(&["node-2"]);
    db.force_stopped_on = vec!["node-1".to_string()];
    let cluster = start_cluster_with_desired(
        vec![("node-1", vec![]), ("node-2", vec![]), ("node-3", vec![])],
        vec![db],
    )
    .await;
    for (status, body) in every_snapshot_command(&cluster, 0).await {
        assert!(status.is_success(), "{status} {body}");
    }
    assert_eq!(snapshot_log(&cluster, 0).await, EVERY_SNAPSHOT_COMMAND);
    // Anywhere else, the running replica's copy is the one meant.
    for (status, body) in every_snapshot_command(&cluster, 2).await {
        assert!(status.is_success(), "{status} {body}");
    }
    assert_eq!(snapshot_log(&cluster, 1).await, EVERY_SNAPSHOT_COMMAND);
}

/// Away from every home of a multi-replica app there is no one right copy,
/// so the request is refused with the nodes that hold one.
#[tokio::test]
async fn a_snapshot_request_away_from_several_volume_homes_names_them() {
    let cluster = start_cluster_with_desired(
        vec![("node-1", vec![]), ("node-2", vec![]), ("node-3", vec![])],
        vec![volume_app(&["node-1", "node-2"])],
    )
    .await;
    for (status, body) in every_snapshot_command(&cluster, 2).await {
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.contains("node-1") && body.contains("node-2"), "{body}");
    }
    for entry in 0..3 {
        assert!(snapshot_log(&cluster, entry).await.is_empty());
    }
}

/// An app the desired state gives no volume home (a standalone node, an
/// unknown app) is handled where the request lands, as before.
#[tokio::test]
async fn a_snapshot_request_for_an_app_without_a_volume_home_stays_local() {
    let cluster =
        start_cluster_with_desired(vec![("node-1", vec![]), ("node-2", vec![])], Vec::new()).await;
    for (status, body) in every_snapshot_command(&cluster, 0).await {
        assert!(status.is_success(), "{status} {body}");
    }
    assert_eq!(snapshot_log(&cluster, 0).await, EVERY_SNAPSHOT_COMMAND);
    assert!(snapshot_log(&cluster, 1).await.is_empty());
}

/// A forwarded snapshot request is answered where it arrives, so two nodes
/// that disagree about the volume's home can't pass it back and forth.
#[tokio::test]
async fn a_forwarded_snapshot_request_is_never_forwarded_again() {
    let cluster = start_cluster_with_desired(
        vec![("node-1", vec![]), ("node-2", vec![])],
        vec![volume_app(&["node-2"])],
    )
    .await;
    let response = reqwest::Client::new()
        .get(format!("{}/v1/snapshots/default/db", cluster.nodes[0].url))
        .bearer_auth(&cluster.operator)
        .header(super::snapshots::SNAPSHOT_FORWARDED_HEADER, "1")
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    assert_eq!(snapshot_log(&cluster, 0).await, ["list db"]);
    assert!(snapshot_log(&cluster, 1).await.is_empty());
}

/// `relish nodes` reads each node's own share of the summary (its version
/// and usage) through the entry node, as `wtf` reads the rest.
#[test]
fn the_relay_forwards_each_nodes_summary_share_for_relish_nodes() {
    let get = axum::http::Method::GET;
    assert!(relay_allows(&get, "v1/cluster/summary/node"));
    assert!(!relay_allows(&get, "v1/cluster/summary/leader"));
    assert!(!relay_allows(
        &axum::http::Method::POST,
        "v1/cluster/summary/node"
    ));
}

/// #2111: on a laptop cluster `relish` reaches only the first node, so a
/// forward to an instance on another node streams through the first node's
/// relay. The tunnel is opened on the node that runs the instance (node-1
/// runs none of `web`, so a tunnel opened there would be refused), with the
/// caller's own credential.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forward_streams_through_the_relay_to_the_node_that_runs_the_instance() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let cluster = start_cluster(vec![
        ("node-1", vec![instance("default/api-0", "api", "ready")]),
        ("node-2", vec![instance("default__web-0", "web", "ready")]),
    ])
    .await;
    let echo = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = echo.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = echo.accept().await {
            tokio::spawn(async move {
                let (mut read, mut write) = stream.split();
                let _ = tokio::io::copy(&mut read, &mut write).await;
                let _ = write.shutdown().await;
            });
        }
    });

    let entry =
        crate::relish::client::BunClient::new(&cluster.nodes[0].url).with_token(&cluster.operator);
    let spec =
        crate::relish::port_forward::ForwardTargetSpec::parse("default/web", "default").unwrap();
    let located = crate::relish::port_forward::locate(&entry, &spec, port)
        .await
        .unwrap();
    assert_eq!(located.node, "node-2");
    assert_eq!(located.target.instance, "default__web-0");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let forward = tokio::spawn(async move {
        crate::relish::port_forward::serve(listener, &spec, &located, async move {
            let _ = stopped.await;
        })
        .await
    });
    let mut stream = tokio::net::TcpStream::connect(local).await.unwrap();
    stream.write_all(b"through the relay").await.unwrap();
    stream.shutdown().await.unwrap();
    let mut echoed = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        stream.read_to_end(&mut echoed),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(echoed, b"through the relay");

    let _ = stop.send(());
    assert_eq!(
        forward.await.unwrap(),
        crate::relish::port_forward::ForwardEnd::Stopped
    );
}

/// The streamed relay passes back the far node's refusal as it was given,
/// so a read-only caller hears `403` from the node that judged it.
#[tokio::test]
async fn the_streamed_relay_passes_back_a_refusal() {
    let cluster = start_cluster(vec![
        ("node-1", vec![]),
        ("node-2", vec![instance("default__web-0", "web", "ready")]),
    ])
    .await;
    let reader = crate::relish::client::BunClient::new(&cluster.nodes[0].url)
        .with_token(&cluster.api_reader)
        .via_node("node-2")
        .unwrap();
    let query = crate::bun::port_forward::ForwardQuery {
        port: Some(80),
        instance: None,
        generation: None,
    };
    let refused = reader.ws_port_forward("web", "default", &query).await;
    assert!(
        matches!(
            refused,
            Err(crate::relish::RelishError::ApiError { status: 403, .. })
        ),
        "{:?}",
        refused.err()
    );
    // A path the streamed relay doesn't carry is refused by the entry node.
    let logs = crate::relish::client::BunClient::new(&cluster.nodes[0].url)
        .with_token(&cluster.operator)
        .via_node("node-2")
        .unwrap()
        .ws_logs("web", "default", 10)
        .await;
    assert!(
        matches!(
            logs,
            Err(crate::relish::RelishError::ApiError { status: 404, .. })
        ),
        "{:?}",
        logs.err()
    );
}

/// Two nodes running `web`, a third running nothing: the layout the
/// node-choice tests below share (#2682).
async fn web_on_two_of_three_nodes() -> FakeCluster {
    start_cluster(vec![
        ("node-1", vec![instance("default__web-0", "web", "ready")]),
        ("node-2", vec![instance("default__web-1", "web", "ready")]),
        ("node-3", vec![]),
    ])
    .await
}

fn operator_at(cluster: &FakeCluster, entry: usize) -> crate::relish::client::BunClient {
    crate::relish::client::BunClient::new(&cluster.nodes[entry].url).with_token(&cluster.operator)
}

/// #2682: `relish exec` sent to node-2, which runs `web`, runs there and not
/// on node-1, the lowest-named node with an instance. Sent to node-3, which
/// runs none, it falls back to node-1. The target names the instance and
/// the node it ran on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exec_runs_on_the_node_relish_is_connected_to_when_it_has_an_instance() {
    let cluster = web_on_two_of_three_nodes().await;
    let command = ["hostname".to_string()];
    for (entry, node, instance) in [
        (1, "node-2", "default__web-1"),
        (2, "node-1", "default__web-0"),
    ] {
        let target = crate::relish::node_choice::exec_client(
            &operator_at(&cluster, entry),
            "web",
            "default",
            None,
        )
        .await
        .unwrap();
        // What relish names (on stderr and in `-o json`) is where it ran.
        assert_eq!(target.node, node, "entry node-{}", entry + 1);
        assert_eq!(target.instance, instance, "entry node-{}", entry + 1);
        let output = target
            .client
            .exec_in("web", "default", &command, Some(&target.instance), None)
            .await
            .unwrap();
        assert_eq!(
            output.output,
            format!("{node} {instance}"),
            "entry node-{}",
            entry + 1
        );
    }
}

/// `relish exec --instance` takes an instance's short names, as
/// port-forward does: `web-0` and `0` find node-1's `default__web-0` from
/// node-2, and the request then names the full id.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exec_finds_an_instance_by_its_short_name_on_another_node() {
    let cluster = web_on_two_of_three_nodes().await;
    for wanted in ["default__web-0", "web-0", "0"] {
        let target = crate::relish::node_choice::exec_client(
            &operator_at(&cluster, 1),
            "web",
            "default",
            Some(wanted),
        )
        .await
        .unwrap();
        assert_eq!(target.node, "node-1", "--instance {wanted}");
        assert_eq!(target.instance, "default__web-0", "--instance {wanted}");
    }
    let missing = crate::relish::node_choice::exec_client(
        &operator_at(&cluster, 1),
        "web",
        "default",
        Some("7"),
    )
    .await;
    assert!(
        matches!(
            &missing,
            Err(crate::relish::RelishError::ApiError { status: 404, body })
                if body.contains("no running instance 7 of default/web")
                    && body.contains("relish apps web --namespace default")
        ),
        "{:?}",
        missing.err()
    );
}

/// #3001: a not-ready instance is kept up, withdrawn from traffic, so an
/// operator can get in and fix it (#634). `relish exec` must find it: on
/// the node it's connected to, and from a node that runs nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exec_reaches_a_not_ready_instance() {
    let cluster = start_cluster(vec![
        (
            "node-1",
            vec![instance("default__web-0", "web", "not-ready")],
        ),
        ("node-2", vec![]),
    ])
    .await;
    for entry in [0, 1] {
        let target = crate::relish::node_choice::exec_client(
            &operator_at(&cluster, entry),
            "web",
            "default",
            None,
        )
        .await
        .unwrap();
        assert_eq!(target.node, "node-1", "entry node-{}", entry + 1);
        assert_eq!(
            target.instance,
            "default__web-0",
            "entry node-{}",
            entry + 1
        );
        let output = target
            .client
            .exec_in(
                "web",
                "default",
                &["true".to_string()],
                Some(&target.instance),
                None,
            )
            .await
            .unwrap();
        assert_eq!(output.output, "node-1 default__web-0");
    }
}

/// With no `--instance`, `relish exec` lands where the app is serving: a
/// ready instance before a not-ready one, on the node and across nodes.
/// An instance with no process to run in is never chosen.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exec_prefers_a_ready_instance_and_never_picks_a_stopped_one() {
    let cluster = start_cluster(vec![
        (
            "node-1",
            vec![
                instance("default__web-0", "web", "not-ready"),
                instance("default__web-1", "web", "ready"),
                instance("default__api-0", "api", "stopped"),
            ],
        ),
        (
            "node-2",
            vec![instance("default__web-2", "web", "not-ready")],
        ),
        ("node-3", vec![instance("default__web-3", "web", "ready")]),
        ("node-4", vec![]),
    ])
    .await;
    let target = async |entry: usize| {
        crate::relish::node_choice::exec_client(
            &operator_at(&cluster, entry),
            "web",
            "default",
            None,
        )
        .await
    };
    let on_node_1 = target(0).await.unwrap();
    assert_eq!(on_node_1.instance, "default__web-1");
    // node-2 runs only a not-ready one, and is where relish is connected:
    // that's the node the operator pointed at.
    let on_node_2 = target(1).await.unwrap();
    assert_eq!(on_node_2.instance, "default__web-2");
    // From a node with none, the lowest-named node with a ready instance.
    let elsewhere = target(3).await.unwrap();
    assert_eq!(
        (elsewhere.node.as_str(), elsewhere.instance.as_str()),
        ("node-1", "default__web-1")
    );
    let stopped =
        crate::relish::node_choice::exec_client(&operator_at(&cluster, 0), "api", "default", None)
            .await;
    assert!(
        matches!(
            &stopped,
            Err(crate::relish::RelishError::ApiError { status: 404, .. })
        ),
        "{:?}",
        stopped.err()
    );
}

/// #2682: `relish path` sent to node-2 probes from node-2's instance, not
/// from node-1's, and its answer names node-2.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn path_probes_from_the_node_relish_is_connected_to_when_it_has_an_instance() {
    let cluster = web_on_two_of_three_nodes().await;
    let request = crate::onion::trace::TraceRequest {
        source: "web".to_string(),
        source_namespace: "default".to_string(),
        destination: "web".to_string(),
        destination_namespace: "default".to_string(),
        port: None,
        count: Some(1),
    };
    for (entry, expected) in [(1, "node-2"), (2, "node-1")] {
        let result = crate::relish::path_cmd::probe_path(&request, &operator_at(&cluster, entry))
            .await
            .unwrap();
        assert_eq!(result.source_node, expected, "entry node-{}", entry + 1);
    }
}

/// #2682: `relish port-forward` sent to node-2 reaches node-2's instance,
/// and says so, though node-1's has the lower id. Sent to node-3, which
/// runs none, it reaches the lowest-named node's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forward_reaches_the_instance_on_the_node_relish_is_connected_to() {
    let cluster = web_on_two_of_three_nodes().await;
    let spec =
        crate::relish::port_forward::ForwardTargetSpec::parse("default/web", "default").unwrap();
    for (entry, node, instance) in [
        (1, "node-2", "default__web-1"),
        (2, "node-1", "default__web-0"),
    ] {
        let located = crate::relish::port_forward::locate(&operator_at(&cluster, entry), &spec, 80)
            .await
            .unwrap();
        assert_eq!(located.node, node, "entry node-{}", entry + 1);
        assert_eq!(
            located.target.instance,
            instance,
            "entry node-{}",
            entry + 1
        );
    }
    // A named instance is found wherever it runs.
    let named =
        crate::relish::port_forward::ForwardTargetSpec::parse("default/web:0", "default").unwrap();
    let located = crate::relish::port_forward::locate(&operator_at(&cluster, 1), &named, 80)
        .await
        .unwrap();
    assert_eq!(located.node, "node-1");
    assert_eq!(located.target.instance, "default__web-0");
}

/// #2926: the log query read the live-only table, so a member gossip
/// suspected for a moment wasn't asked and a dead one looked absent. It
/// now takes every remembered member with its state.
#[tokio::test]
async fn a_log_query_sees_suspect_and_dead_members_with_their_state() {
    use crate::mustard::state::NodeState::{Alive, Dead, Suspect};
    let known = KnownMembers::default();
    let none = std::collections::BTreeSet::new();
    let now = std::time::Instant::now();
    let mut roster = roster_of(&[known_member("n1", 9101)], Alive);
    roster.extend(roster_of(&[known_member("n2", 9102)], Suspect));
    roster.extend(roster_of(&[known_member("n3", 9103)], Dead));
    known.refresh(roster, &none, now).await;
    let live = RwLock::new(vec![known_member("n1", 9101)]);

    let mut members: Vec<(String, u16, crate::mustard::state::NodeState)> =
        super::logs::log_query_members(Some(&known), &live)
            .await
            .into_iter()
            .map(|(info, state)| (info.node_id.0, info.address.port(), state))
            .collect();
    members.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        members,
        vec![
            ("n1".to_string(), 9101, Alive),
            ("n2".to_string(), 9102, Suspect),
            ("n3".to_string(), 9103, Dead),
        ]
    );

    // Without the remembered-member table, the live members alone.
    let fallback = super::logs::log_query_members(None, &live).await;
    assert_eq!(fallback.len(), 1);
    assert_eq!(fallback[0].1, Alive);
}
