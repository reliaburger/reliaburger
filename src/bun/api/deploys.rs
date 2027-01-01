//! Deploy routes: cancel, active and recorded operations, history and
//! rollback.

use super::*;

/// Request node-local cooperative cancellation under the same authority as apply.
pub(super) async fn deploy_cancel_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) =
        crate::sesame::auth::authorize(auth.as_deref(), crate::sesame::types::ApiRole::Deployer)
    {
        return response;
    }
    let snapshot = match deploy_operation_snapshot(&state).await {
        Ok(snapshot) => snapshot,
        Err(response) => return response,
    };
    let Some(operation) = snapshot
        .active_deploys
        .iter()
        .chain(&snapshot.history)
        .find(|operation| operation.id.as_str() == id)
    else {
        // A node with no council seat knows its own agent's operations and
        // none of the council's (#3487): the leader looks for this one.
        if let Some(council) = super::seatless::council_without_a_seat(&state) {
            return match crate::cluster::http::peer_path(&[
                "v1",
                "deploys",
                "operations",
                id.as_str(),
                "cancel",
            ]) {
                Ok(path) => {
                    crate::bun::batch::forward_to_leader(
                        &state,
                        council,
                        &path,
                        String::new(),
                        &headers,
                    )
                    .await
                }
                Err(error) => peer_path_refusal(&error),
            };
        }
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "deploy operation not found on this node"})),
        )
            .into_response();
    };
    let permissions = permission_map(&state).await;
    for target in &operation.targets {
        if let Err(response) =
            crate::sesame::auth::authorize_scoped(auth.as_deref(), &target.name, &target.namespace)
        {
            return response;
        }
        if let Err(response) = crate::sesame::auth::authorize_permission(
            auth.as_deref(),
            crate::config::PermissionAction::Deploy,
            &target.name,
            &target.namespace,
            &permissions,
        ) {
            return response;
        }
    }
    let arrays = crate::bun::task_array_leader::read_task_arrays(&state).await;
    if arrays.deployments().any(|(operation, _)| operation == id) {
        if let Some(council) = &state.council
            && !crate::bun::leadership::leads(council).await
        {
            let path = match crate::cluster::http::peer_path(&[
                "v1",
                "deploys",
                "operations",
                id.as_str(),
                "cancel",
            ]) {
                Ok(path) => path,
                Err(error) => return peer_path_refusal(&error),
            };
            return crate::bun::batch::forward_to_leader(
                &state,
                council,
                &path,
                String::new(),
                &headers,
            )
            .await;
        }
        let _gate = if state.council.is_none() {
            Some(state.task_arrays.apply_gate.clone().lock_owned().await)
        } else {
            None
        };
        if let Err(error) = crate::bun::task_array_leader::write_task_array(
            &state,
            crate::meat::task_array_store::TaskArrayWrite::DeployCancel {
                operation_id: id.clone(),
                now_epoch_secs: crate::meat::batch_ids::epoch_now_secs(),
            },
        )
        .await
        {
            return crate::bun::job_api::write_error(error);
        }
        let arrays = crate::bun::task_array_leader::read_task_arrays(&state).await;
        if let Some((_, record)) = arrays.deployments().find(|(operation, _)| *operation == id) {
            let operation = durable_operation(&id, record, &arrays);
            return (
                if operation.outcome.is_some() {
                    StatusCode::OK
                } else {
                    StatusCode::ACCEPTED
                },
                Json(operation),
            )
                .into_response();
        }
        return (StatusCode::NOT_FOUND, "deploy operation no longer retained").into_response();
    }
    let (response, result) = oneshot::channel();
    let request = async {
        state
            .cmd_tx
            .send(AgentCommand::CancelDeploy {
                operation_id: id.into(),
                response,
            })
            .await
            .ok()?;
        result.await.ok()
    };
    match tokio::time::timeout(std::time::Duration::from_secs(2), request).await {
        Ok(Some(Some(operation))) => {
            let status = if operation.outcome.is_some() {
                StatusCode::OK
            } else {
                StatusCode::ACCEPTED
            };
            (status, Json(operation)).into_response()
        }
        Ok(Some(None)) => {
            (StatusCode::NOT_FOUND, "deploy operation no longer retained").into_response()
        }
        Ok(None) => (StatusCode::SERVICE_UNAVAILABLE, "agent unavailable").into_response(),
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            "cancellation receipt unknown; query or retry the same operation ID",
        )
            .into_response(),
    }
}

/// `GET /v1/deploys/active` — bounded, scoped operation summaries.
pub(super) async fn deploys_active_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
) -> Response {
    match scoped_snapshot(&state, auth.as_deref()).await {
        Ok(snapshot) => Json(crate::bun::deploy_operations::ActiveDeployOperations {
            active_deploys: snapshot.active_deploys,
        })
        .into_response(),
        Err(response) => response,
    }
}

/// `GET /v1/deploys/operations` — active intent and bounded settled receipts.
pub(super) async fn deploys_operations_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
) -> Response {
    match scoped_snapshot(&state, auth.as_deref()).await {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(response) => response,
    }
}

#[allow(clippy::result_large_err)]
async fn scoped_snapshot(
    state: &ApiState,
    auth: Option<&crate::sesame::auth::AuthContext>,
) -> Result<crate::bun::deploy_operations::DeployOperationSnapshot, Response> {
    let mut snapshot = deploy_operation_snapshot(state).await?;
    let visible = |operation: &crate::bun::deploy_operations::DeployOperation| {
        operation.targets.iter().all(|target| {
            crate::sesame::auth::authorize_scoped(auth, &target.name, &target.namespace).is_ok()
        })
    };
    snapshot.active_deploys.retain(visible);
    snapshot.history.retain(visible);
    Ok(snapshot)
}

fn durable_operation(
    id: &str,
    record: &crate::meat::job_deploy::DeploymentRecord,
    arrays: &crate::meat::task_array_store::TaskArrays,
) -> crate::bun::deploy_operations::DeployOperation {
    use crate::bun::deploy_operations::{
        DeployOperation, DeployOperationOutcome, DeployOperationPhase, DeployTarget,
        DeployTargetKind,
    };
    let mut targets: Vec<_> = record
        .config
        .app
        .iter()
        .map(|(name, spec)| DeployTarget {
            kind: DeployTargetKind::App,
            name: name.clone(),
            namespace: spec.namespace.clone().unwrap_or_else(|| "default".into()),
        })
        .chain(record.config.job.iter().map(|(name, spec)| DeployTarget {
            kind: DeployTargetKind::Job,
            name: name.clone(),
            namespace: spec.namespace.clone().unwrap_or_else(|| "default".into()),
        }))
        .collect();
    targets.sort();
    let unknown = record.runs().any(|id| {
        arrays
            .jobs()
            .run(id)
            .is_some_and(|run| !run.unknown_owners.is_empty())
    });
    let outcome = record.outcome.map(|outcome| match outcome {
        crate::meat::job_deploy::DeploymentOutcome::Completed => DeployOperationOutcome::Completed,
        crate::meat::job_deploy::DeploymentOutcome::Failed => DeployOperationOutcome::Failed,
        crate::meat::job_deploy::DeploymentOutcome::Cancelled => DeployOperationOutcome::Cancelled,
    });
    DeployOperation {
        id: id.into(),
        phase: if record.completed {
            DeployOperationPhase::Finished
        } else if record.apps_committed {
            DeployOperationPhase::DeployingJobs
        } else {
            DeployOperationPhase::Accepted
        },
        outcome,
        started_at: record.submitted_at_epoch_secs,
        phase_changed_at: record.finished_at.unwrap_or(record.submitted_at_epoch_secs),
        finished_at: record.finished_at,
        cancellation_requested_at: record.cancelled_at,
        targets,
        current_target: None,
        message: if record.completed {
            "durable deployment settled"
        } else if unknown {
            "unknown run ownership; inspect runs before acknowledging replay"
        } else if record.cancelled() {
            "cancellation recorded; waiting for positive retirement"
        } else if record.apps_committed {
            "apps published; jobs admitted"
        } else {
            "waiting for accepted successful hooks"
        }
        .into(),
    }
}

// Response is the exact HTTP failure returned by callers.
#[allow(clippy::result_large_err)]
pub(super) async fn deploy_operation_snapshot(
    state: &ApiState,
) -> Result<crate::bun::deploy_operations::DeployOperationSnapshot, Response> {
    use crate::bun::deploy_operations::DeployOperationSnapshot;
    let arrays = crate::bun::task_array_leader::read_task_arrays(state).await;
    let mut snapshot = DeployOperationSnapshot {
        active_deploys: Vec::new(),
        history: Vec::new(),
    };
    for (id, record) in arrays.deployments() {
        let operation = durable_operation(id, record, &arrays);
        if record.completed {
            snapshot.history.push(operation);
        } else {
            snapshot.active_deploys.push(operation);
        }
    }
    let (response, result) = oneshot::channel();
    let request = async {
        state
            .cmd_tx
            .send(AgentCommand::DeployOperations { response })
            .await
            .ok()?;
        result.await.ok()
    };
    match tokio::time::timeout(std::time::Duration::from_secs(2), request).await {
        Ok(Some(local)) => {
            snapshot.active_deploys.extend(local.active_deploys);
            snapshot.history.extend(local.history);
        }
        _ if snapshot.active_deploys.is_empty() && snapshot.history.is_empty() => {
            return Err((StatusCode::SERVICE_UNAVAILABLE, "agent unavailable").into_response());
        }
        _ => {}
    }
    snapshot
        .history
        .sort_by_key(|operation| std::cmp::Reverse(operation.finished_at));
    snapshot.history.truncate(70);
    Ok(snapshot)
}

#[derive(Deserialize)]
pub(super) struct NamespaceQuery {
    pub(super) namespace: Option<String>,
    /// Answer from this node's records only (set on fan-out requests).
    #[serde(default)]
    pub(super) local: bool,
}

/// An app's deploy history across the cluster.
///
/// Every node records its own rollout of the replicas placed on it, so the
/// full history is the merge of every live member's records. `local_only`
/// answers with this node's records alone, as a peer does for a fan-out.
pub(super) async fn cluster_deploy_history(
    state: &ApiState,
    app: &str,
    namespace: &str,
    local_only: bool,
) -> crate::bun::cluster_view::ClusterDeployHistory {
    let local: Vec<DeployHistoryEntry> = match &state.deploy_history {
        Some(history) => history
            .read()
            .await
            .of_app(&crate::meat::AppId::new(app, namespace))
            .cloned()
            .collect(),
        None => Vec::new(),
    };
    let mut answers = vec![(local_node_name(state), local)];
    let mut warnings = Vec::new();
    let mut spec_redaction = state.static_capabilities.spec_redaction;
    if !local_only {
        let namespace_value: String =
            url::form_urlencoded::byte_serialize(namespace.as_bytes()).collect();
        let (peers, failures) =
            match crate::cluster::http::peer_path(&["v1", "deploys", "history", app]) {
                Ok(app_path) => {
                    let path = format!("{app_path}?namespace={namespace_value}&local=true");
                    fan_out_to_peers::<crate::bun::cluster_view::ClusterDeployHistory>(
                        state,
                        &path,
                        CLUSTER_STATUS_TIMEOUT,
                    )
                    .await
                }
                // No peer can hold history for an app whose name can't be
                // a path segment.
                Err(error) => (
                    Vec::new(),
                    vec![format!("history not asked of peers: {error}")],
                ),
            };
        answers.extend(peers.into_iter().map(|(node, view)| {
            spec_redaction = spec_redaction.max(view.spec_redaction);
            let entries = view.history.into_iter().map(|entry| entry.row).collect();
            (node, entries)
        }));
        warnings = failures;
    }
    // The council's rollouts are the same on every member, so the node
    // answering for the cluster reads them once.
    let (rollouts, rollout_in_flight) = match (&state.council, local_only) {
        (Some(council), false) => {
            let app_id = crate::meat::AppId::new(app, namespace);
            council
                .read_desired(|desired| {
                    desired
                        .rollouts
                        .get(&app_id)
                        .map(|rollouts| (rollouts.history.clone(), rollouts.active.clone()))
                        .unwrap_or_default()
                })
                .await
        }
        _ => (Vec::new(), None),
    };
    // Which steps wait on a node the cluster no longer counts alive
    // (#3082). Only the node answering for the cluster says.
    let rollout_waiting_on = match (&state.council, &state.membership, local_only) {
        (Some(council), Some(membership), false) => {
            let mut live: std::collections::HashSet<String> = membership
                .read()
                .await
                .iter()
                .map(|member| member.node_id.0.clone())
                .collect();
            if !state.static_capabilities.node_id.is_empty() {
                live.insert(state.static_capabilities.node_id.clone());
            }
            let app_id = crate::meat::AppId::new(app, namespace);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs())
                .unwrap_or_default();
            council
                .read_desired(|desired| {
                    crate::cluster::rollout::rollout_waits(desired, &app_id, &live, now)
                })
                .await
        }
        _ => Vec::new(),
    };
    crate::bun::cluster_view::ClusterDeployHistory {
        app: app.to_string(),
        namespace: namespace.to_string(),
        history: crate::bun::cluster_view::merge_deploy_history(answers),
        warnings,
        spec_redaction,
        rollouts,
        rollout_in_flight,
        rollout_waiting_on,
    }
}

/// `GET /v1/deploys/history/{app}` — deploy history for an app, from every
/// node, each entry tagged with the node that recorded it.
///
/// The namespace rides in as a query parameter rather than a path segment
/// so the route (and every client bookmarking it) keeps its shape. It
/// matters for more than tidiness: since DEP1 two apps of the same name can
/// coexist in different namespaces, so filtering on the bare name returned
/// both tenants' history to whoever asked (C3).
pub(super) async fn deploys_history_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Path(app): Path<String>,
    Query(query): Query<NamespaceQuery>,
) -> Response {
    let namespace = query.namespace.as_deref().unwrap_or("default");
    if let Err(resp) = crate::sesame::auth::authorize_scoped(auth.as_deref(), &app, namespace) {
        return resp;
    }
    let mut view = cluster_deploy_history(&state, &app, namespace, query.local).await;
    // Each entry carries the spec it deployed, and the spec is where an
    // app's secrets live. Leave them out as the spec route does (#2400).
    // A peer node, reading history for a rollback it will apply, gets the
    // spec whole: as the service principal, or with no `AuthContext` at
    // all on a node with no tokens yet, where nothing is access-controlled
    // and a peer has no token to send. An in-process rollback never comes
    // through here.
    let whole = auth
        .as_deref()
        .is_none_or(|context| context.token_name == crate::sesame::auth::SYSTEM_PRINCIPAL);
    if !whole {
        for entry in &mut view.history {
            if let Some(spec) = entry.row.spec.as_mut() {
                // The strictest setting of every node that answered.
                **spec = crate::bun::spec_read::redact_spec(
                    spec,
                    "spec",
                    view.spec_redaction,
                    &mut crate::bun::spec_read::Redactions::default(),
                );
            }
        }
    }
    Json(view).into_response()
}

/// The spec a rollback goes back to when the council has no released one
/// (after a crash loop, say): the newest successful deploy in every node's
/// history that differs from `current`. `relish rollback` and a proposed
/// rollback (#1682) both fall back to it, so they pick the same spec.
pub(super) async fn history_rollback_target(
    state: &ApiState,
    app: &str,
    namespace: &str,
    current: Option<&crate::config::app::AppSpec>,
) -> Option<crate::config::app::AppSpec> {
    // Every node's records, not just this one's: the node asked may never
    // have run the app.
    let history: Vec<DeployHistoryEntry> = cluster_deploy_history(state, app, namespace, false)
        .await
        .history
        .into_iter()
        .map(|tagged| tagged.row)
        .collect();
    crate::bun::cluster_view::rollback_target(&history, current)
}

/// How long a follower waits for the leader to start answering a
/// forwarded rollback or scale, as a forwarded apply does.
const ROLLBACK_FORWARD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// What a rollback keeps from today's spec rather than the old one: the
/// fields that aren't part of a version. Who manages the app (#1125), and
/// its resilience goals (#631), which `wtf` checks and nothing runs with,
/// so rolling back an image neither drops a goal declared since nor brings
/// back one removed since.
fn keep_unversioned(
    spec: &mut crate::config::app::AppSpec,
    current: Option<&crate::config::app::AppSpec>,
) {
    spec.owner = current.and_then(|current| current.owner.clone());
    spec.clear_resilience_goals();
    let goals = current
        .and_then(|current| current.placement.as_ref())
        .filter(|placement| placement.survive_node_loss || placement.spread_across.is_some());
    if let Some(goals) = goals {
        let placement = spec.placement.get_or_insert_with(Default::default);
        placement.survive_node_loss = goals.survive_node_loss;
        placement.spread_across = goals.spread_across.clone();
    }
}

/// `POST /v1/rollback/{app}/{namespace}` — redeploy the app's previous
/// successful spec (X3).
///
/// On a cluster, "previous" is the newest spec in the council's rollout
/// record (#692) that differs from the current one. Without one (a single
/// node, or an app that never finished rolling out) it is the last-but-one
/// distinct successful deploy in the nodes' histories: the most recent
/// completed entry is the *current* version, so rollback targets the one
/// before it. Re-applies through the same path as
/// `apply` (Raft in cluster mode, local deploy otherwise). The recorded
/// spec carries the digest it ran, so the rollback runs those bytes; only
/// a record from before binding (a bare tag) is resolved again.
///
/// A follower forwards the whole rollback to the leader before it reads
/// anything, so the target, the owner and the GitOps check all come from
/// the leader's state. A follower's replica can lag a deploy that has
/// already committed, and a target picked there rolled back two versions
/// instead of one.
///
/// An app GitOps manages is refused without `?force=true`: the next sync
/// would put back what git declares (#693).
pub(super) async fn rollback_handler(
    watch: Option<axum::Extension<crate::sesame::auth::CredentialWatch>>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    binder: Option<axum::Extension<crate::pickle::binding::ImageBinder>>,
    State(state): State<ApiState>,
    Path((app, namespace)): Path<(String, String)>,
    Query(query): Query<super::apps::ForceQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) =
        crate::sesame::auth::authorize(auth.as_deref(), crate::sesame::types::ApiRole::Deployer)
    {
        return resp;
    }
    // Like `apply --wait`: a token revoked mid-rollback ends the progress
    // stream, not the rollback (#2399).
    let watch = watch.map(|extension| extension.0);
    if let Err(resp) = crate::sesame::auth::authorize_scoped(auth.as_deref(), &app, &namespace) {
        return resp;
    }
    if let Err(resp) = enforce_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Deploy,
        &app,
        &namespace,
    )
    .await
    {
        return resp;
    }
    if let Some(council) = &state.council
        && !crate::bun::leadership::leads(council).await
    {
        let response =
            forward_rollback_to_leader(&state, council, &app, &namespace, query.force, &headers)
                .await;
        return crate::sesame::auth::end_with_credential(
            response,
            watch,
            super::apply::credential_ended_apply_event(),
        );
    }
    // Who may roll back comes before whether we can (#1125).
    if let Some(council) = &state.council
        && let Some(refusal) = super::apply::owner_command_refusal(
            council,
            auth.as_deref(),
            &crate::meat::AppId::new(&app, &namespace),
            "roll back",
        )
        .await
    {
        return refusal;
    }
    if state.deploy_history.is_none() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "deploy history unavailable"})),
        )
            .into_response();
    }
    if let Some(council) = &state.council
        && let Some(refusal) =
            super::apps::gitops_managed_refusal(council, &app, &namespace, "rollback", query.force)
                .await
    {
        return refusal;
    }

    // On a cluster the council keeps the specs that rolled out everywhere
    // (#692), which survive every node restarting. The spec in Raft is the
    // current version.
    let (current, released) = match &state.council {
        Some(council) => {
            let desired = council.desired_state().await;
            let app_id = crate::meat::AppId::new(&app, &namespace);
            let current = desired.apps.get(&app_id).cloned();
            let released = current.as_ref().and_then(|current| {
                desired.rollouts.get(&app_id).and_then(|rollouts| {
                    crate::bun::cluster_view::released_rollback_target(rollouts, current)
                })
            });
            (current, released)
        }
        None => (None, None),
    };
    let target_spec = match released {
        Some(target) => Some(target),
        None => history_rollback_target(&state, &app, &namespace, current.as_ref()).await,
    };

    let Some(mut spec) = target_spec else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": format!("no previous successful deploy to roll {app} back to")
            })),
        )
            .into_response();
    };

    // This node recorded its own share, under the ordinals the leader gave
    // it. Those belong to the placement, not the spec, and an apply refuses
    // them; the leader numbers the replicas again (#398).
    spec.ordinals = None;
    keep_unversioned(&mut spec, current.as_ref());
    // Rolling a host app back to another version changes what runs on the
    // host (an earlier `LD_PRELOAD`, say), so it needs `host-exec`, as
    // applying that spec would.
    let version = crate::meat::deploy_types::version_fingerprint;
    let host_code = spec.needs_host_access()
        && current
            .as_ref()
            .is_none_or(|current| version(current) != version(&spec));
    if host_code {
        let permissions = super::permission_map(&state).await;
        if let Err(response) = crate::sesame::auth::authorize_workload(
            auth.as_deref(),
            &app,
            &namespace,
            true,
            &permissions,
        ) {
            return response;
        }
    }
    // Re-apply the previous spec through the standard deploy path.
    let mut config = Config::default();
    config.app.insert(app.clone(), spec);
    let raw = toml::to_string(&config).unwrap_or_default();
    let binder = binder.map(|extension| extension.0);

    if let Some(council) = &state.council {
        let response = cluster_apply(
            state.clone(),
            Arc::clone(council),
            config,
            raw,
            None,
            // Leadership can move after the check above. The re-apply
            // then goes to the new leader as the caller, so its owner
            // rules judge it against its own state and the caller's token
            // (#1442).
            headers,
            None,
            binder,
            auth.map(|extension| extension.0),
            None,
        )
        .await;
        return crate::sesame::auth::end_with_credential(
            response,
            watch,
            super::apply::credential_ended_apply_event(),
        );
    }

    let bindings = match &binder {
        Some(binder) => match super::apply::bind_images(&state, binder, &mut config).await {
            Ok(bindings) => bindings,
            Err(response) => return response,
        },
        None => Vec::new(),
    };
    let (event_tx, event_rx) = mpsc::channel::<ApplyEvent>(32 + bindings.len());
    for binding in &bindings {
        let _ = event_tx
            .send(ApplyEvent::Progress {
                message: binding.to_string(),
            })
            .await;
    }
    if state
        .cmd_tx
        .send(AgentCommand::Deploy {
            config,
            events: event_tx,
        })
        .await
        .is_err()
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "agent unavailable"})),
        )
            .into_response();
    }
    let stream = ReceiverStream::new(event_rx).map(|e| {
        Ok::<_, std::convert::Infallible>(
            Event::default().data(serde_json::to_string(&e).unwrap_or_default()),
        )
    });
    crate::sesame::auth::end_with_credential(
        Sse::new(stream)
            .keep_alive(axum::response::sse::KeepAlive::default())
            .into_response(),
        watch,
        super::apply::credential_ended_apply_event(),
    )
}

/// Send a rollback on to the leader as the caller, and stream its answer
/// back. The leader picks the target from its own state, so a rollback
/// never goes back further than the caller meant because this node's
/// replica hadn't applied the latest deploy yet.
async fn forward_rollback_to_leader(
    state: &ApiState,
    council: &crate::council::CouncilNode,
    app: &str,
    namespace: &str,
    force: bool,
    caller_headers: &HeaderMap,
) -> Response {
    forward_streamed_to_leader(
        state,
        council,
        StreamedChange {
            verb: "rollback",
            app,
            namespace,
            force,
            body: String::new(),
        },
        caller_headers,
    )
    .await
}

/// A change to one app that a follower forwards to the leader whole, and
/// whose answer streams back as an apply's does: a rollback or a scale.
pub(super) struct StreamedChange<'a> {
    /// The route's first segment after `/v1/`: `rollback` or `scale`.
    pub(super) verb: &'a str,
    pub(super) app: &'a str,
    pub(super) namespace: &'a str,
    /// `?force=true`: change an app GitOps manages anyway.
    pub(super) force: bool,
    /// The request body, sent on unchanged.
    pub(super) body: String,
}

/// Forward `change` to the leader as the caller, and relay the leader's
/// answer back as it streams.
pub(super) async fn forward_streamed_to_leader(
    state: &ApiState,
    council: &crate::council::CouncilNode,
    change: StreamedChange<'_>,
    caller_headers: &HeaderMap,
) -> Response {
    let leader_url = match leader_api_url(state, council, caller_headers).await {
        Ok(url) => url,
        Err(refusal) => return refusal.into_response(),
    };
    let path =
        match crate::cluster::http::peer_path(&["v1", change.verb, change.app, change.namespace]) {
            Ok(path) => path,
            Err(error) => return peer_path_refusal(&error),
        };
    let force = if change.force { "?force=true" } else { "" };
    let mut request = state
        .cluster_http
        .client()
        .post(format!("{leader_url}{path}{force}"));
    if !change.body.is_empty() {
        request = request
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(change.body);
    }
    let request = copy_forwarded_auth(mark_leader_forwarded(request), caller_headers);
    let verb = change.verb;
    match tokio::time::timeout(ROLLBACK_FORWARD_TIMEOUT, request.send()).await {
        Ok(Ok(response)) => {
            let mut builder = Response::builder().status(response.status());
            if let Some(content_type) = response.headers().get(axum::http::header::CONTENT_TYPE) {
                builder = builder.header(axum::http::header::CONTENT_TYPE, content_type);
            }
            let headers = response.headers().clone();
            let mut relayed = builder
                .body(axum::body::Body::from_stream(response.bytes_stream()))
                .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response());
            carry_leader_audit(&headers, &mut relayed);
            relayed
        }
        Ok(Err(error)) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "error": format!("failed to forward {verb} to the leader: {error}")
            })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(serde_json::json!({"error": format!("leader {verb} request timed out")})),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    /// #631: a rollback takes today's goals and owner, not the old spec's:
    /// a goal declared since the old version stays, one removed since
    /// doesn't come back.
    #[test]
    fn a_rollback_keeps_todays_resilience_goals_and_owner() {
        let parse = |toml: &str| -> crate::config::app::AppSpec { toml::from_str(toml).unwrap() };
        let current = parse(
            "image = 'web:2'\nowner = 'ctl'\n[placement]\nrequired = ['zone=a']\nsurvive_node_loss = true\n",
        );
        let mut old =
            parse("image = 'web:1'\n[placement]\nspread_across = 'rack'\nstrategy = 'pack'\n");
        super::keep_unversioned(&mut old, Some(&current));
        let placement = old.placement.as_ref().unwrap();
        assert!(placement.survive_node_loss);
        assert_eq!(placement.spread_across, None);
        assert_eq!(
            placement.strategy,
            crate::meat::types::PlacementStrategy::Pack
        );
        assert!(
            placement.required.is_empty(),
            "labels are the old version's"
        );
        assert_eq!(old.owner.as_deref(), Some("ctl"));

        let mut old = parse("image = 'web:1'\n[placement]\nsurvive_node_loss = true\n");
        super::keep_unversioned(&mut old, Some(&parse("image = 'web:2'")));
        assert_eq!(old.placement, None);
        assert_eq!(old.owner, None);
    }

    use super::*;
    use crate::meat::task_array_store::{TaskArrayWrite, TaskArrays};

    /// A cancelled deployment reports when the cancel was requested, not
    /// when the deployment was submitted, and a second cancel doesn't move
    /// that time (#2047).
    #[test]
    fn a_cancelled_deployment_reports_its_cancel_time() {
        let mut arrays = TaskArrays::default();
        let mut next = 0;
        let mut ids = move || {
            next += 1;
            next
        };
        let operation_id = "c".repeat(32);
        let config = crate::config::Config::parse(
            "[app.web]\nimage='web:v1'\n[job.migrate]\nruntime='process'\nexec='/bin/true'\nrun_before=['app.web']",
        )
        .unwrap();
        arrays
            .apply(
                &TaskArrayWrite::DeployBegin {
                    operation_id: operation_id.clone(),
                    config: Box::new(config),
                    declared_images: Default::default(),
                    now_epoch_secs: 2,
                },
                &mut ids,
            )
            .unwrap();
        for now_epoch_secs in [50, 90] {
            arrays
                .apply(
                    &TaskArrayWrite::DeployCancel {
                        operation_id: operation_id.clone(),
                        now_epoch_secs,
                    },
                    &mut ids,
                )
                .unwrap();
        }
        let record = arrays.deployment(&operation_id).unwrap();
        let operation = durable_operation(&operation_id, record, &arrays);
        assert_eq!(operation.started_at, 2);
        assert_eq!(operation.cancellation_requested_at, Some(50));
    }
}
