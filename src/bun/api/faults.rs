//! Chaos routes: fault injection, listing and clearing, and the node-fault
//! reservations that keep a node kill within the cluster's safety bounds.

use super::*;

/// Show the locally replicated node-experiment reservation, if any.
pub(super) async fn chaos_status_handler(State(state): State<ApiState>) -> Response {
    let reservation = match &state.council {
        Some(council) => council.desired_state().await.node_fault_reservations.active,
        None => None,
    };
    Json(serde_json::json!({
        "node_fault_reservation": reservation.map(|grant| serde_json::json!({
            "sequence": grant.sequence,
            "target_node": grant.request.target_node,
            "fault_type": grant.request.fault_type,
            "cleanup_after_unix_ms": grant.cleanup_after_unix_ms,
        })),
    }))
    .into_response()
}

/// Why the appliance console may not send a fault: the only one it may
/// send is a kill of one named instance on its own node, with no safety
/// rail overridden (#2151).
pub(super) fn console_kill_refusal(
    request: &crate::smoker::types::FaultRequest,
    node_name: Option<&str>,
) -> Option<&'static str> {
    if request.fault_type != (crate::smoker::types::FaultType::Kill { count: 1 })
        || !request.duration.is_zero()
    {
        return Some("the console only kills one instance at a time");
    }
    if request.task_index.is_some() {
        return Some("the console only kills app instances, not job tasks");
    }
    if request
        .target_instance
        .as_deref()
        .is_none_or(|instance| instance.is_empty())
    {
        return Some("the console's kill must name its instance");
    }
    if node_name.is_none() || request.target_node.as_deref() != node_name {
        return Some("the console only kills instances on its own node");
    }
    if request.include_leader || request.override_safety {
        return Some("the console can't override Smoker's safety rails");
    }
    None
}

/// Admit a kill the appliance console sends from its invaders game in kill
/// mode (#2151), or refuse it. The console's principal is read-only, so
/// this is the one way it changes anything: the cluster must have opted in
/// with `[appliance] console_chaos = true`, a council setting no keyboard
/// reaches, and the request must be [`console_kill_refusal`]'s one shape.
/// What happens next is what happens to `relish fault kill`.
// `Response` is large but it IS the HTTP reply to send on failure;
// boxing it would tax every call site for a value that lives one frame.
#[allow(clippy::result_large_err)]
async fn admit_console_kill(
    state: &ApiState,
    directory: Option<&LeaderDirectory>,
    request: &crate::smoker::types::FaultRequest,
) -> Result<(), Response> {
    let forbidden = |reason: String| {
        (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": reason })),
        )
            .into_response()
    };
    if let Some(reason) = console_kill_refusal(request, state.node_name.as_deref()) {
        return Err(forbidden(reason.to_string()));
    }
    // The instance must be one this node runs, of the app the request names,
    // and running: there's nothing to kill in one that's starting or gone.
    // Smoker's routing reads a job's `--instance` as a task index, and an
    // instance id (`namespace__name-N`) never parses as one, so this also
    // keeps the console off job tasks.
    let statuses = ask_agent(&state.cmd_tx, |response| AgentCommand::Status { response }).await?;
    let namespace = request.namespace.as_deref().unwrap_or("default");
    let runs_here = statuses.iter().any(|status| {
        Some(status.id.as_str()) == request.target_instance.as_deref()
            && status.app_name == request.target_service
            && status.namespace == namespace
            && status.is_ready()
    });
    if !runs_here {
        return Err(forbidden(format!(
            "the console only kills running instances of {namespace}/{} on this node",
            request.target_service
        )));
    }
    match super::os::appliance_settings(state, directory).await {
        Ok(settings) if settings.console_chaos => Ok(()),
        Ok(_) => Err(forbidden(
            "kill mode is off: the cluster hasn't set [appliance] console_chaos = true".to_string(),
        )),
        Err(reason) => Err(forbidden(format!(
            "kill mode is off: can't read the cluster's [appliance] settings: {reason}"
        ))),
    }
}

/// `?injection_node=NODE&injection_id=ID` on a forwarded share of a routed
/// fault: the injection it's a further copy of (#2876). A caller's own
/// request carries neither.
#[derive(Debug, Default, Deserialize)]
pub(super) struct FaultInjectQuery {
    pub(super) injection_node: Option<String>,
    pub(super) injection_id: Option<u64>,
}

impl FaultInjectQuery {
    fn injection(self) -> Option<crate::smoker::types::InjectionId> {
        Some(crate::smoker::types::InjectionId {
            node: self.injection_node.filter(|node| !node.is_empty())?,
            id: self.injection_id?,
        })
    }
}

/// Inject a fault (Smoker).
pub(super) async fn fault_inject_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    headers: HeaderMap,
    Query(query): Query<FaultInjectQuery>,
    Json(mut request): Json<crate::smoker::types::FaultRequest>,
) -> Response {
    let injection = query.injection();
    // The console's elevation lives in this local copy of the request's
    // context, so it ends with this request.
    let mut auth = auth;
    if let Some(axum::Extension(context)) = auth.as_mut()
        && crate::sesame::auth::is_console(context)
    {
        if let Err(response) = admit_console_kill(&state, directory.as_deref(), &request).await {
            return response;
        }
        *context = crate::sesame::auth::console_kill_context();
    }
    // An agent token with the fault grant (#2845): its own rails, then the
    // granted role for this request only, as the console's above.
    if let Some(axum::Extension(context)) = auth.as_mut()
        && let Some(token) = super::agent_faults::granted_agent_token(&state, context).await
    {
        match super::agent_faults::admit_agent_injection(&state, context, &token, &mut request)
            .await
        {
            Ok(admitted) => *context = admitted,
            Err(response) => return response,
        }
    }
    if let Err(resp) = crate::sesame::auth::authorize_user(
        auth.as_deref(),
        crate::sesame::types::ApiRole::Deployer,
    ) {
        return resp;
    }
    // Checked before routing: a node fault's request, reason included, goes
    // into the council's reservation.
    if let Err(error) = crate::smoker::types::check_fault_reason(request.reason.as_deref()) {
        return (StatusCode::BAD_REQUEST, error).into_response();
    }
    if request.fault_type.is_node_targeted() {
        let Some(auth) = auth.as_deref() else {
            return (StatusCode::UNAUTHORIZED, "authentication required").into_response();
        };
        // A node fault acts on every tenant the node runs, so a token
        // scoped to some apps or namespaces is refused. Checked here, after
        // the console's and an agent grant's elevation above, which leave
        // their scope as it was.
        if let Err(response) = crate::sesame::auth::require_unscoped(Some(auth)) {
            return response;
        }
        // A node fault targets no app, so under a `[permission]` block only
        // a cluster-wide `fault` grant covers it (D5).
        if let Err(response) =
            enforce_cluster_permission(&state, Some(auth), crate::config::PermissionAction::Fault)
                .await
        {
            return response;
        }
        let operation = if matches!(
            request.fault_type,
            crate::smoker::types::FaultType::NodePressure { .. }
        ) {
            crate::testkit::safety::OperationPermission::SaturateCapacity
        } else {
            crate::testkit::safety::OperationPermission::AlterNodeState
        };
        if let Err(response) = state.static_capabilities.test_policy.authorise(
            operation,
            &crate::testkit::safety::OperationAuthorisation {
                principal: &auth.principal_id,
                role: auth.role,
                acknowledged: request.acknowledged,
            },
        ) {
            return (StatusCode::FORBIDDEN, response.to_string()).into_response();
        }
        let Some(target_node) = request
            .target_node
            .as_deref()
            .filter(|target| !target.is_empty())
        else {
            return (
                StatusCode::BAD_REQUEST,
                "node-targeted faults require target_node",
            )
                .into_response();
        };
        if let Err(response) = check_node_fault_cluster_safety(&state, &request).await {
            return response;
        }
        // A node with no cluster identity can't decide whether it *is* the
        // target, so applying locally would pressure/kill the wrong (unnamed)
        // node. Refuse rather than mis-route.
        let Some(self_name) = state.node_name.as_deref() else {
            return (
                StatusCode::BAD_REQUEST,
                "this node has no cluster identity; cannot route node-targeted faults",
            )
                .into_response();
        };
        if self_name != target_node {
            return forward_node_fault(&state, target_node, &headers, &request, None).await;
        }
    } else {
        // Workload fault: normalise the namespace (apps default to `default`)
        // and enforce the caller's token scope against it, so a Deployer scoped
        // to one namespace cannot inject a fault into another tenant's
        // same-named service (AUTH1 for faults). The normalised namespace is
        // written back so the agent targets only the intended tenant.
        let namespace = request
            .namespace
            .clone()
            .unwrap_or_else(|| "default".to_string());
        request.namespace = Some(namespace.clone());
        // Whether the target is an app or a job is Bun's call, from what
        // runs, never the caller's: an app relabelled as a job would step
        // around the replica rail (#704).
        request.workload = crate::smoker::types::WorkloadKind::App;
        if let Err(response) = crate::sesame::auth::authorize_scoped(
            auth.as_deref(),
            &request.target_service,
            &namespace,
        ) {
            return response;
        }
        if let Err(response) = enforce_permission(
            &state,
            auth.as_deref(),
            crate::config::PermissionAction::Fault,
            &request.target_service,
            &namespace,
        )
        .await
        {
            return response;
        }
        let (principal, role) = auth
            .as_deref()
            .map(|auth| (auth.principal_id.as_str(), auth.role))
            .unwrap_or(("local-bootstrap", crate::sesame::types::ApiRole::Admin));
        if let Err(response) = state.static_capabilities.test_policy.authorise(
            crate::testkit::safety::OperationPermission::InjectWorkloadFaults,
            &crate::testkit::safety::OperationAuthorisation {
                principal,
                role,
                acknowledged: request.acknowledged,
            },
        ) {
            return (StatusCode::FORBIDDEN, response.to_string()).into_response();
        }
        // Workload faults act on processes, so they have to reach the node
        // that runs them. A cluster member routes every one, including those
        // it keeps for itself, so the replica rail always sees the whole
        // service.
        if let Some(self_name) = state.node_name.clone()
            && state.membership.is_some()
        {
            return route_workload_fault(
                &state,
                auth.as_deref(),
                &headers,
                request,
                &self_name,
                injection,
            )
            .await;
        }
    }

    // The caller controls the JSON body, so it cannot be the audit identity.
    // Token names are already authenticated by the middleware.
    request.injected_by = auth
        .as_deref()
        .map(|auth| auth.token_name.clone())
        .unwrap_or_else(|| "local-bootstrap".to_string());
    // Before the reservation: a node fault's grant must match the request
    // the agent applies exactly, and `apply_fault_locally` sets this too.
    request.author = super::agent_faults::fault_author(&state, auth.as_deref()).await;
    let reservation = if request.fault_type.is_node_targeted() {
        match prepare_and_reserve_node_fault(&state, request.clone()).await {
            Ok(grant) => {
                request = grant.request.clone();
                Some(grant)
            }
            Err(response) => return *response,
        }
    } else {
        None
    };
    match apply_fault_locally(
        &state,
        auth.as_deref(),
        request,
        reservation,
        None,
        injection,
    )
    .await
    {
        Ok(summary) => Json(summary).into_response(),
        Err(response) => response,
    }
}

/// Apply a fault on this node and record its audit event.
///
/// `replica_evidence` carries the cluster-wide replica counts a routed
/// workload fault was judged against; `None` keeps the agent's local view.
/// `injection` stamps a further copy of a routed fault with its injection.
// `Response` is large but it IS the HTTP reply to send on failure;
// boxing it would tax every call site for a value that lives one frame.
#[allow(clippy::result_large_err)]
pub(super) async fn apply_fault_locally(
    state: &ApiState,
    auth: Option<&crate::sesame::auth::AuthContext>,
    mut request: crate::smoker::types::FaultRequest,
    reservation: Option<crate::smoker::reservation::NodeFaultReservation>,
    replica_evidence: Option<crate::smoker::types::ReplicaEvidence>,
    injection: Option<crate::smoker::types::InjectionId>,
) -> Result<crate::smoker::types::FaultSummary, Response> {
    // A routed fault reaches here from a peer, past the public handler's
    // check, so the cap holds on every path into the registry.
    if let Err(error) = crate::smoker::types::check_fault_reason(request.reason.as_deref()) {
        return Err((StatusCode::BAD_REQUEST, error).into_response());
    }
    request.injected_by = auth
        .map(|auth| auth.token_name.clone())
        .unwrap_or_else(|| "local-bootstrap".to_string());
    request.author = super::agent_faults::fault_author(state, auth).await;
    let audit_principal = auth
        .map(|auth| auth.principal_id.clone())
        .unwrap_or_else(|| "local-bootstrap".to_string());
    let audit_target_node = request.target_node.clone();
    let audit_target_service = request.target_service.clone();
    let audit_target_instance = request.target_instance.clone();
    let audit_fault_type = serde_json::to_value(&request.fault_type)
        .ok()
        .and_then(|value| value.get("type")?.as_str().map(str::to_string))
        .unwrap_or_else(|| request.fault_type.to_string());
    let audit_duration_seconds = request.duration.as_secs();
    let audit_reason = request.reason.clone();
    let audit_namespace = request.namespace.clone();
    let audit_include_leader = request.include_leader;
    let audit_override_safety = request.override_safety;
    let audit_injection = injection
        .as_ref()
        .map(|injection| format!("{}/{}", injection.node, injection.id));
    match ask_agent(&state.cmd_tx, |response| AgentCommand::InjectFault {
        reservation: reservation.map(Box::new),
        request,
        replica_evidence,
        injection,
        response,
    })
    .await
    {
        Ok(Ok(summary)) => {
            let mut details = std::collections::BTreeMap::from([
                ("fault_id".to_string(), summary.id.to_string()),
                ("fault_type".to_string(), audit_fault_type.clone()),
                (
                    "duration_seconds".to_string(),
                    audit_duration_seconds.to_string(),
                ),
            ]);
            if let Some(instance) = audit_target_instance {
                details.insert("target_instance".to_string(), instance);
            }
            if let Some(reason) = audit_reason {
                details.insert("reason".to_string(), reason);
            }
            if let Some(injection) = audit_injection {
                details.insert("injection".to_string(), injection);
            }
            // Design §6.3: an override is logged with extra prominence, so
            // the flags are always present and the record is raised to
            // Critical when either is set.
            details.insert(
                "include_leader".to_string(),
                audit_include_leader.to_string(),
            );
            details.insert(
                "override_safety".to_string(),
                audit_override_safety.to_string(),
            );
            let overridden = audit_include_leader || audit_override_safety;
            record_fault_audit(
                state,
                auth,
                FaultAudit {
                    action: "fault.injected",
                    severity: if overridden {
                        crate::bun::events::EventSeverity::Critical
                    } else {
                        crate::bun::events::EventSeverity::Warning
                    },
                    app: (!audit_target_service.is_empty()).then_some(audit_target_service),
                    namespace: audit_namespace,
                    node: audit_target_node,
                    details,
                    message: format!(
                        "fault {} ({}) injected for {}s by principal {}{}",
                        summary.id,
                        summary.fault_type,
                        audit_duration_seconds,
                        audit_principal,
                        if overridden {
                            " with safety overrides"
                        } else {
                            ""
                        }
                    ),
                },
            )
            .await;
            Ok(summary)
        }
        Ok(Err(e)) => Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response()),
        Err(response) => Err(response),
    }
}

/// A fault action to audit, attributed to its caller by
/// [`record_fault_audit`].
pub(super) struct FaultAudit<'a> {
    pub(super) action: &'a str,
    pub(super) severity: crate::bun::events::EventSeverity,
    pub(super) app: Option<String>,
    pub(super) namespace: Option<String>,
    pub(super) node: Option<String>,
    pub(super) details: std::collections::BTreeMap<String, String>,
    pub(super) message: String,
}

/// Record a fault action in the ring and the durable audit log.
pub(super) async fn record_fault_audit(
    state: &ApiState,
    auth: Option<&crate::sesame::auth::AuthContext>,
    mut audit: FaultAudit<'_>,
) {
    audit
        .details
        .extend(super::agent_faults::agent_audit_details(state, auth).await);
    record_caller_action(
        state,
        auth,
        CallerAction {
            kind: crate::bun::events::EventKind::Fault,
            severity: audit.severity,
            action: audit.action,
            app: audit.app,
            namespace: audit.namespace,
            node: audit.node,
            details: audit.details,
            message: audit.message,
        },
    )
    .await;
}

/// Re-evaluate node safety from API-owned live cluster state before routing.
///
/// Fault registries are node-local. A killed voter is therefore counted from
/// the replicated voter set minus live SWIM members, so a request reaching a
/// different node cannot silently exceed quorum. The target agent repeats its
/// local checks immediately before applying the effect.
// `Response` is large but it IS the HTTP reply to send on failure —
// boxing it would tax every call site for a value that lives one frame.
#[allow(clippy::result_large_err)]
pub(super) async fn check_node_fault_cluster_safety(
    state: &ApiState,
    request: &crate::smoker::types::FaultRequest,
) -> Result<(), Response> {
    let Some(council) = &state.council else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "node fault safety requires live council evidence",
        )
            .into_response());
    };
    let metrics = council.metrics().borrow().clone();
    let raft_membership = metrics.membership_config.membership();
    let council_voters: std::collections::BTreeSet<_> = raft_membership.voter_ids().collect();
    if council_voters.is_empty() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "node fault safety requires a known council membership",
        )
            .into_response());
    }
    let Some(membership) = &state.membership else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "node fault safety requires live membership evidence",
        )
            .into_response());
    };
    let members = membership.read().await;
    let alive_voters: std::collections::BTreeSet<_> = members
        .iter()
        .map(|member| crate::cluster::identity::raft_id_from_name(&member.node_id.0))
        .collect();
    let unavailable_council_nodes = council_voters.difference(&alive_voters).count() as u32;
    let Some(leader) = metrics.current_leader else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "node fault safety requires a known council leader",
        )
            .into_response());
    };
    let Some(leader_node_id) = members
        .iter()
        .find(|member| crate::cluster::identity::raft_id_from_name(&member.node_id.0) == leader)
        .map(|member| member.node_id.0.clone())
    else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "node fault safety cannot map the council leader to live membership",
        )
            .into_response());
    };
    let context = crate::smoker::types::SafetyContext {
        workload: Default::default(),
        council_size: council_voters.len() as u32,
        council_nodes_with_active_faults: unavailable_council_nodes,
        leader_node_id,
        total_nodes: members.len().max(council_voters.len()) as u32,
        nodes_with_active_faults: unavailable_council_nodes,
        target_service_replicas: 0,
        target_service_faulted_replicas: 0,
        settling_kills: Vec::new(),
    };
    let decision = crate::smoker::safety::evaluate_safety(request, &context);
    if decision.approved {
        Ok(())
    } else {
        let reason = decision
            .violation
            .map(|violation| violation.to_string())
            .unwrap_or_else(|| "node fault safety check failed".to_string());
        Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": reason })),
        )
            .into_response())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct NodeFaultPreparation {
    pub(super) boot_id: String,
    pub(super) request: crate::smoker::types::FaultRequest,
}

/// The public endpoint remains an operator action; only a trusted target API
/// may obtain the internal grant after it has checked its own server policy.
pub(super) async fn node_fault_reserve_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Json(prepared): Json<NodeFaultPreparation>,
) -> Response {
    if let Err(response) = crate::sesame::auth::require_system(auth.as_deref()) {
        return response;
    }
    match reserve_node_fault_on_leader(&state, prepared).await {
        Ok(grant) => Json(grant).into_response(),
        Err(response) => *response,
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct NodeFaultFenceRequest {
    pub(super) reservation: crate::smoker::reservation::NodeFaultReservation,
    pub(super) only_if_finished: bool,
}

pub(super) async fn node_fault_fence_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Json(request): Json<NodeFaultFenceRequest>,
) -> Response {
    if let Err(response) = crate::sesame::auth::require_system(auth.as_deref()) {
        return response;
    }
    if request.reservation.request.target_node.as_deref() != state.node_name.as_deref() {
        return (
            StatusCode::BAD_REQUEST,
            "node fault fence targets another node",
        )
            .into_response();
    }
    match fence_node_fault_locally(&state, request.reservation, request.only_if_finished).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => (StatusCode::SERVICE_UNAVAILABLE, error).into_response(),
    }
}

pub(super) async fn prepare_and_reserve_node_fault(
    state: &ApiState,
    request: crate::smoker::types::FaultRequest,
) -> Result<crate::smoker::reservation::NodeFaultReservation, Box<Response>> {
    let operation = async {
        let (response, receiver) = oneshot::channel();
        state
            .cmd_tx
            .send(AgentCommand::PrepareNodeFault { request, response })
            .await
            .map_err(|_| "agent unavailable".to_string())?;
        receiver
            .await
            .map_err(|_| "agent dropped preparation response".to_string())?
            .map_err(|error| error.to_string())
    };
    let (boot_id, request) =
        match tokio::time::timeout(std::time::Duration::from_secs(5), operation).await {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => return Err((StatusCode::BAD_REQUEST, error).into_response().into()),
            Err(_) => {
                return Err((
                    StatusCode::GATEWAY_TIMEOUT,
                    "node fault preparation timed out",
                )
                    .into_response()
                    .into());
            }
        };
    let prepared = NodeFaultPreparation { boot_id, request };
    let Some(council) = &state.council else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "node fault safety requires live council evidence",
        )
            .into_response()
            .into());
    };
    if crate::bun::leadership::leads(council).await {
        return reserve_node_fault_on_leader(state, prepared).await;
    }
    // This node starts the reservation itself, and the leader's reserve
    // route never forwards, so there's no inbound marker to pass on. A
    // leader that can't confirm it leads gets a 503, not a call to itself.
    let leader = match leader_api_url(state, council, &HeaderMap::new()).await {
        Ok(leader) => leader,
        Err(NoLeaderRoute::Unknown) => {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "node fault safety requires a known council leader",
            )
                .into_response()
                .into());
        }
        Err(refusal) => return Err(Box::new(refusal.into_response())),
    };
    let bytes = post_node_fault_internal(state, format!("{leader}/v1/chaos/reserve"), &prepared)
        .await
        .map_err(|error| Box::new((StatusCode::SERVICE_UNAVAILABLE, error).into_response()))?;
    serde_json::from_slice(&bytes)
        .map_err(|error| Box::new((StatusCode::BAD_GATEWAY, error.to_string()).into_response()))
}

pub(super) async fn reserve_node_fault_on_leader(
    state: &ApiState,
    prepared: NodeFaultPreparation,
) -> Result<crate::smoker::reservation::NodeFaultReservation, Box<Response>> {
    check_node_fault_cluster_safety(state, &prepared.request).await?;
    let council = state
        .council
        .as_ref()
        .ok_or_else(|| Box::new(StatusCode::SERVICE_UNAVAILABLE.into_response()))?;
    if !crate::bun::leadership::leads(council).await {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "node fault leader changed; retry",
        )
            .into_response()
            .into());
    }
    let metrics = council.metrics().borrow().clone();
    let voters: std::collections::BTreeSet<_> =
        metrics.membership_config.membership().voter_ids().collect();
    let membership = state
        .membership
        .as_ref()
        .ok_or_else(|| Box::new(StatusCode::SERVICE_UNAVAILABLE.into_response()))?;
    let members = membership.read().await;
    if !members
        .iter()
        .any(|member| Some(member.node_id.0.as_str()) == prepared.request.target_node.as_deref())
    {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "node fault target is not in live membership",
        )
            .into_response()
            .into());
    }
    let alive: std::collections::BTreeSet<_> = members
        .iter()
        .map(|member| crate::cluster::identity::raft_id_from_name(&member.node_id.0))
        .collect();
    drop(members);
    let ledger = council.desired_state().await.node_fault_reservations;
    let Some(sequence) = ledger.last_sequence.checked_add(1) else {
        return Err((StatusCode::CONFLICT, "node fault sequence exhausted")
            .into_response()
            .into());
    };
    let reservation = crate::smoker::reservation::NodeFaultReservation {
        sequence,
        boot_id: prepared.boot_id,
        cleanup_after_unix_ms: crate::testkit::lease::now_unix_millis()
            .saturating_add(prepared.request.duration.as_millis().min(u64::MAX as u128) as u64),
        request: prepared.request,
    };
    let write = council.write(crate::council::RaftRequest::ReserveNodeFault {
        reservation: Box::new(reservation.clone()),
        membership_log_id: *metrics.membership_config.log_id(),
        unavailable_voters: voters.difference(&alive).copied().collect(),
    });
    match tokio::time::timeout(std::time::Duration::from_secs(5), write).await {
        Ok(Ok(crate::council::CouncilResponse::Refused { reason })) => {
            Err((StatusCode::CONFLICT, reason).into_response().into())
        }
        Ok(Ok(_)) => Ok(reservation),
        Ok(Err(error)) => Err((StatusCode::SERVICE_UNAVAILABLE, error.to_string())
            .into_response()
            .into()),
        Err(_) => Err((
            StatusCode::GATEWAY_TIMEOUT,
            "node fault reservation outcome unknown; capacity retained until fenced",
        )
            .into_response()
            .into()),
    }
}

pub(super) async fn post_node_fault_internal<T: Serialize>(
    state: &ApiState,
    url: String,
    body: &T,
) -> Result<Vec<u8>, String> {
    let token = state
        .service_token
        .as_ref()
        .ok_or("node fault coordination requires a service identity")?;
    let operation = async {
        let mut response = state
            .cluster_http
            .client()
            .post(url)
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let status = response.status();
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
            if bytes.len().saturating_add(chunk.len()) > MAX_FAULT_FORWARD_RESPONSE_BYTES {
                return Err("node fault coordination response exceeds 64 KiB".to_string());
            }
            bytes.extend_from_slice(&chunk);
        }
        if !status.is_success() {
            return Err(format!(
                "node fault coordination refused ({status}): {}",
                String::from_utf8_lossy(&bytes)
            ));
        }
        Ok(bytes)
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), operation)
        .await
        .map_err(|_| "node fault coordination timed out; ownership remains reserved".to_string())?
}

pub(super) async fn fence_node_fault_locally(
    state: &ApiState,
    reservation: crate::smoker::reservation::NodeFaultReservation,
    only_if_finished: bool,
) -> Result<(), String> {
    let operation = async {
        let (response, receiver) = oneshot::channel();
        state
            .cmd_tx
            .send(AgentCommand::FenceNodeFault {
                only_if_finished,
                reservation,
                response,
            })
            .await
            .map_err(|_| "agent unavailable".to_string())?;
        receiver
            .await
            .map_err(|_| "agent dropped fence response".to_string())?
            .map_err(|error| error.to_string())
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), operation)
        .await
        .map_err(|_| "node fault fence outcome unknown".to_string())?
}

pub(super) fn spawn_node_fault_reaper(state: ApiState) {
    let Some(council) = state.council.clone() else {
        return;
    };
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! { _ = state.cmd_tx.closed() => return, _ = interval.tick() => {} }
            let cleanup = async {
                // A background loop: a missed tick tries again in a second (#1393).
                if !council.is_leader().await {
                    return;
                }
                let Some(grant) = council.desired_state().await.node_fault_reservations.active
                else {
                    return;
                };
                let only_if_finished =
                    grant.cleanup_after_unix_ms > crate::testkit::lease::now_unix_millis();
                let result = if grant.request.target_node.as_deref() == state.node_name.as_deref() {
                    fence_node_fault_locally(&state, grant.clone(), only_if_finished).await
                } else if let Some(target) = grant.request.target_node.as_deref() {
                    match target_node_api_url(&state, target, "/v1/chaos/fence").await {
                        Ok(url) => post_node_fault_internal(
                            &state,
                            url,
                            &NodeFaultFenceRequest {
                                reservation: grant.clone(),
                                only_if_finished,
                            },
                        )
                        .await
                        .map(|_| ()),
                        Err(_) => Err("node fault target is unavailable for fencing".to_string()),
                    }
                } else {
                    Err("node fault reservation has no target".to_string())
                };
                if result.is_ok() {
                    // A new leader either inherits this slot or sees the release.
                    // No deadline or failed acknowledgement can clear ownership.
                    let _ = council
                        .write(crate::council::RaftRequest::ReleaseNodeFault {
                            sequence: grant.sequence,
                        })
                        .await;
                }
            };
            tokio::select! {
                _ = state.cmd_tx.closed() => return,
                _ = tokio::time::timeout(std::time::Duration::from_secs(10), cleanup) => {}
            }
        }
    });
}

pub(super) const MAX_FAULT_FORWARD_RESPONSE_BYTES: usize = 64 * 1024;

/// Send a node-level operation to the named node while preserving the caller's
/// credential. The target repeats role, policy and acknowledgement checks.
pub(super) async fn forward_node_fault(
    state: &ApiState,
    target_node: &str,
    headers: &HeaderMap,
    request: &crate::smoker::types::FaultRequest,
    injection: Option<&crate::smoker::types::InjectionId>,
) -> Response {
    let url = match target_node_api_url(state, target_node, "/v1/fault").await {
        Ok(url) => url,
        Err(response) => return response,
    };
    let mut forwarded = state.cluster_http.client().post(url).json(request);
    if let Some(injection) = injection {
        forwarded = forwarded.query(&[
            ("injection_node", injection.node.as_str()),
            ("injection_id", &injection.id.to_string()),
        ]);
    }
    send_node_request(
        target_node,
        copy_forwarded_auth(forwarded, headers),
        "fault",
    )
    .await
}

/// How long a peer may take to report its instances or faults while a
/// workload fault is being routed. It stays well under the 5-second deadline
/// a forwarding node gives the owner, which gathers the same evidence again.
pub(super) const FAULT_EVIDENCE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Route a workload fault to the nodes that run its targets.
///
/// The node that receives the request plans one request per owner from live
/// cluster status, checks the replica rail against cluster-wide counts, then
/// applies its own share and forwards the rest under the caller's credential.
/// An owner receiving a forwarded share (its `target_node` names the owner)
/// repeats the same steps, so its own server policy and its own view of the
/// replica rail decide before anything happens there.
///
/// A target with no app instances may be a job or task array: then every
/// node's running attempts are the candidates, and the replica rail stands
/// aside (#704).
pub(super) async fn route_workload_fault(
    state: &ApiState,
    auth: Option<&crate::sesame::auth::AuthContext>,
    headers: &HeaderMap,
    mut request: crate::smoker::types::FaultRequest,
    self_name: &str,
    injection: Option<crate::smoker::types::InjectionId>,
) -> Response {
    use crate::smoker::routing::{
        WorkloadInstance, plan_workload_fault, replica_evidence, scope_workload_fault,
        settling_kills,
    };

    if request.fault_type.acts_on_callers() {
        return route_network_fault(state, auth, headers, request, self_name, injection).await;
    }
    let namespace = request.namespace.clone().unwrap_or_default();
    let (statuses, faults) = tokio::join!(
        collect_cluster_statuses(state, FAULT_EVIDENCE_TIMEOUT),
        collect_cluster_faults(state, FAULT_EVIDENCE_TIMEOUT),
    );
    // A peer that didn't answer contributes no replicas, which only makes the
    // replica rail stricter.
    let statuses = match statuses {
        Ok((statuses, _unreachable)) => statuses,
        Err(error) => return unavailable_response(error),
    };
    let instances: Vec<WorkloadInstance> = statuses
        .into_iter()
        .filter(|status| {
            status.instance.app_name == request.target_service
                && status.instance.namespace == namespace
        })
        .map(|status| WorkloadInstance {
            running: status.instance.is_ready(),
            node: status.node,
            instance_id: status.instance.id,
            task_index: None,
            kind: crate::smoker::types::WorkloadKind::App,
        })
        .collect();
    let attempts = if instances.is_empty() {
        cluster_attempts(state, &namespace, &request.target_service).await
    } else {
        Vec::new()
    };
    let instances = match scope_workload_fault(&mut request, instances, attempts) {
        Ok(instances) => instances,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": error.to_string() })),
            )
                .into_response();
        }
    };
    let evidence = replica_evidence(&request, &instances, &faults.0);

    let context = crate::smoker::types::SafetyContext {
        workload: request.workload,
        // Workload faults only meet the replica rail; zeroed cluster fields
        // make the node rails stand aside, as they do in standalone mode.
        council_size: 0,
        council_nodes_with_active_faults: 0,
        leader_node_id: String::new(),
        total_nodes: 0,
        nodes_with_active_faults: 0,
        target_service_replicas: evidence.replicas,
        target_service_faulted_replicas: evidence.faulted_replicas,
        settling_kills: settling_kills(&request, &faults.0),
    };
    let check = crate::smoker::safety::evaluate_safety(&request, &context);
    if !check.approved {
        return workload_safety_refusal(check.violation);
    }

    let plan = match plan_workload_fault(&request, &instances) {
        Ok(plan) => plan,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": error.to_string() })),
            )
                .into_response();
        }
    };

    send_routed_faults(
        state,
        auth,
        headers,
        plan,
        self_name,
        Some(evidence),
        injection,
    )
    .await
}

/// The 400 a workload fault refused by a safety rail answers with.
///
/// `error` is the rail's sentence. A replica-minimum refusal also carries
/// what the rail counted as fields (#2833): `code` is `replica_minimum`, and
/// `replica_minimum` holds the service, its replicas, how many would survive
/// and each recent kill still counted as out (`settling`). When waiting for
/// those kills to settle would let the same fault through,
/// `retry_after_secs` and `hint` say so, and so does a `Retry-After` header.
fn workload_safety_refusal(violation: Option<crate::smoker::types::SafetyViolation>) -> Response {
    use crate::smoker::types::SafetyViolation;

    let Some(violation) = violation else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "safety check failed" })),
        )
            .into_response();
    };
    let reason = violation.to_string();
    let retry_after = violation.retry_after_secs();
    let SafetyViolation::ReplicaMinimum {
        service,
        current_replicas,
        surviving,
        settling,
    } = violation
    else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": reason })),
        )
            .into_response();
    };
    let mut body = serde_json::json!({
        "error": reason,
        "code": "replica_minimum",
        "replica_minimum": {
            "service": service,
            "replicas": current_replicas,
            "surviving": surviving,
            "settling": settling,
        },
    });
    let Some(wait) = retry_after else {
        return (StatusCode::BAD_REQUEST, Json(body)).into_response();
    };
    body["retry_after_secs"] = wait.into();
    body["hint"] = format!(
        "wait {wait}s for the recent kills to settle, then send the same fault again; \
         `relish fault list` shows them until then"
    )
    .into();
    (
        StatusCode::BAD_REQUEST,
        [(axum::http::header::RETRY_AFTER, wait.to_string())],
        Json(body),
    )
        .into_response()
}

/// Route a network fault to the nodes that run its callers.
///
/// Network faults act where a connection starts, so a destination-wide fault
/// goes to every live node and a `--from` fault to the nodes that run the
/// source app in the fault's namespace. No replica rail applies: nothing is
/// stopped, only traffic towards the target changes.
pub(super) async fn route_network_fault(
    state: &ApiState,
    auth: Option<&crate::sesame::auth::AuthContext>,
    headers: &HeaderMap,
    request: crate::smoker::types::FaultRequest,
    self_name: &str,
    injection: Option<crate::smoker::types::InjectionId>,
) -> Response {
    use crate::smoker::routing::{WorkloadInstance, plan_network_fault};

    let namespace = request.namespace.clone().unwrap_or_default();
    let mut nodes: Vec<String> = match &state.membership {
        Some(membership) => membership
            .read()
            .await
            .iter()
            .map(|member| member.node_id.0.clone())
            .collect(),
        None => Vec::new(),
    };
    nodes.push(self_name.to_string());
    let mut sources: Vec<WorkloadInstance> = match request.fault_type.source_app() {
        Some(source) => match collect_cluster_statuses(state, FAULT_EVIDENCE_TIMEOUT).await {
            Ok((statuses, _unreachable)) => statuses
                .into_iter()
                .filter(|status| {
                    status.instance.app_name == source && status.instance.namespace == namespace
                })
                .map(|status| WorkloadInstance {
                    running: status.instance.is_ready(),
                    node: status.node,
                    instance_id: status.instance.id,
                    task_index: None,
                    kind: crate::smoker::types::WorkloadKind::App,
                })
                .collect(),
            Err(error) => return unavailable_response(error),
        },
        None => Vec::new(),
    };
    // A source with no app instances may be a job: its running attempts
    // make the calls, on whichever nodes run them (#704).
    if let Some(source) = request.fault_type.source_app()
        && sources.is_empty()
    {
        sources = cluster_attempts(state, &namespace, source).await;
    }
    let plan = match plan_network_fault(&request, &nodes, &sources) {
        Ok(plan) => plan,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": error.to_string() })),
            )
                .into_response();
        }
    };
    send_routed_faults(state, auth, headers, plan, self_name, None, injection).await
}

/// The running attempts of `job` in `namespace` on every node, as routing
/// candidates. A peer that doesn't answer contributes none.
pub(super) async fn cluster_attempts(
    state: &ApiState,
    namespace: &str,
    job: &str,
) -> Vec<crate::smoker::routing::WorkloadInstance> {
    let local = state
        .task_arrays
        .node
        .as_ref()
        .map(|node| node.attempt_statuses())
        .unwrap_or_default();
    let (peers, _unreachable) = fan_out_to_peers::<Vec<crate::bun::live_attempts::AttemptStatus>>(
        state,
        "/v1/fault/attempts",
        FAULT_EVIDENCE_TIMEOUT,
    )
    .await;
    std::iter::once((local_node_name(state), local))
        .chain(peers)
        .flat_map(|(node, attempts)| {
            attempts
                .into_iter()
                .map(move |attempt| (node.clone(), attempt))
        })
        .filter(|(_, attempt)| attempt.namespace == namespace && attempt.job == job)
        .map(|(node, attempt)| crate::smoker::routing::WorkloadInstance {
            node,
            instance_id: format!("{}[{}]", attempt.job, attempt.index),
            running: true,
            task_index: Some(attempt.index),
            kind: crate::smoker::types::WorkloadKind::of_run(attempt.task_count),
        })
        .collect()
}

/// `GET /v1/fault/attempts`: the job and task-array attempts running on this
/// node, for a peer routing a fault to them. Scoped callers see only their
/// own namespaces' jobs.
pub(super) async fn fault_attempts_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
) -> Response {
    let auth = auth.as_deref();
    let mut attempts = state
        .task_arrays
        .node
        .as_ref()
        .map(|node| node.attempt_statuses())
        .unwrap_or_default();
    attempts.retain(|attempt| {
        crate::sesame::auth::authorize_scoped(auth, &attempt.job, &attempt.namespace).is_ok()
    });
    Json(attempts).into_response()
}

/// Apply this node's share of a routed fault and forward every other share,
/// returning one summary whose `routed` lists the rest and whose `nodes`
/// names every node it's on.
///
/// The first copy is the injection; every later copy is stamped with its
/// node and id, so a listing shows them as one fault and a clear of any
/// copy clears them all (#2876). `injection` is set when this node is
/// itself carrying out a share another node forwarded.
pub(super) async fn send_routed_faults(
    state: &ApiState,
    auth: Option<&crate::sesame::auth::AuthContext>,
    headers: &HeaderMap,
    plan: Vec<crate::smoker::routing::RoutedFault>,
    self_name: &str,
    evidence: Option<crate::smoker::types::ReplicaEvidence>,
    mut injection: Option<crate::smoker::types::InjectionId>,
) -> Response {
    let mut applied: Vec<crate::smoker::types::FaultSummary> = Vec::new();
    for routed in plan {
        let result = if routed.node == self_name {
            apply_fault_locally(
                state,
                auth,
                routed.request,
                None,
                evidence,
                injection.clone(),
            )
            .await
        } else {
            forward_workload_fault(
                state,
                &routed.node,
                headers,
                &routed.request,
                injection.as_ref(),
            )
            .await
        };
        match result {
            Ok(mut summary) => {
                if injection.is_none() {
                    injection = Some(crate::smoker::types::InjectionId {
                        node: routed.node.clone(),
                        id: summary.id,
                    });
                }
                summary.node = Some(routed.node);
                applied.push(summary);
            }
            Err(response) if applied.is_empty() => return response,
            Err(response) => {
                return partial_fault_response(&routed.node, response, applied).await;
            }
        }
    }
    let mut applied = applied.into_iter();
    let Some(mut first) = applied.next() else {
        return (StatusCode::BAD_REQUEST, "fault matched no instances").into_response();
    };
    first.routed = applied.collect();
    let mut nodes: Vec<String> = std::iter::once(&first)
        .chain(&first.routed)
        .filter_map(|fault| fault.node.clone())
        .collect();
    nodes.sort();
    nodes.dedup();
    first.nodes = nodes;
    Json(first).into_response()
}

/// Forward one owner's share of a workload fault and read back its summary.
// `Response` is large but it IS the HTTP reply to send on failure;
// boxing it would tax every call site for a value that lives one frame.
#[allow(clippy::result_large_err)]
pub(super) async fn forward_workload_fault(
    state: &ApiState,
    node: &str,
    headers: &HeaderMap,
    request: &crate::smoker::types::FaultRequest,
    injection: Option<&crate::smoker::types::InjectionId>,
) -> Result<crate::smoker::types::FaultSummary, Response> {
    let response = forward_node_fault(state, node, headers, request, injection).await;
    if !response.status().is_success() {
        return Err(response);
    }
    let body = axum::body::to_bytes(response.into_body(), MAX_FAULT_FORWARD_RESPONSE_BYTES)
        .await
        .map_err(|error| {
            (
                StatusCode::BAD_GATEWAY,
                format!("failed to read fault response from {node}: {error}"),
            )
                .into_response()
        })?;
    serde_json::from_slice(&body).map_err(|error| {
        (
            StatusCode::BAD_GATEWAY,
            format!("node {node} returned an unreadable fault summary: {error}"),
        )
            .into_response()
    })
}

/// A routed fault took effect on some owners and failed on another. Report
/// both, so the operator can clear what did land.
pub(super) async fn partial_fault_response(
    failed_node: &str,
    failure: Response,
    applied: Vec<crate::smoker::types::FaultSummary>,
) -> Response {
    let status = failure.status();
    let body = axum::body::to_bytes(failure.into_body(), MAX_FAULT_FORWARD_RESPONSE_BYTES)
        .await
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    let landed: Vec<String> = applied
        .iter()
        .map(|summary| {
            format!(
                "{} on {}",
                summary.id,
                summary.node.as_deref().unwrap_or("?")
            )
        })
        .collect();
    (
        status,
        Json(serde_json::json!({
            "error": format!(
                "fault failed on {failed_node} ({body}) after it took effect as {}",
                landed.join(", ")
            ),
            "applied": applied,
        })),
    )
        .into_response()
}

/// Every node's active faults, each tagged with the node that holds it, plus
/// one message per peer that didn't answer.
pub(super) async fn collect_cluster_faults(
    state: &ApiState,
    peer_timeout: std::time::Duration,
) -> (Vec<crate::smoker::types::FaultSummary>, Vec<String>) {
    let local_name = local_node_name(state);
    let mut failures = Vec::new();
    let mut faults: Vec<_> = match ask_agent(&state.cmd_tx, |response| AgentCommand::ListFaults {
        response,
    })
    .await
    {
        Ok(local) => local
            .into_iter()
            .map(|mut fault| {
                fault.node = Some(local_name.clone());
                fault
            })
            .collect(),
        Err(_) => {
            failures.push(format!("node {local_name}: agent unavailable"));
            Vec::new()
        }
    };
    let members = match &state.membership {
        Some(membership) => membership.read().await.clone(),
        None => Vec::new(),
    };
    let requests = futures_util::stream::iter(
        members
            .into_iter()
            .filter(|member| member.node_id.0 != local_name)
            .map(|member| async move {
                let name = member.node_id.0;
                let result = tokio::time::timeout(peer_timeout, async {
                    let url = state
                        .cluster_http
                        .url(&member.address.to_string(), "/v1/fault");
                    let mut request = state.cluster_http.client().get(url);
                    if let Some(token) = &state.service_token {
                        request = request.bearer_auth(token);
                    }
                    request
                        .send()
                        .await?
                        .error_for_status()?
                        .json::<Vec<crate::smoker::types::FaultSummary>>()
                        .await
                })
                .await;
                match result {
                    Ok(Ok(faults)) => Ok(faults
                        .into_iter()
                        .map(|mut fault| {
                            fault.node = Some(name.clone());
                            fault
                        })
                        .collect::<Vec<_>>()),
                    Ok(Err(error)) => Err(format!("node {name}: {error}")),
                    Err(_) => Err(format!("node {name} timed out")),
                }
            }),
    )
    .buffer_unordered(8);
    tokio::pin!(requests);
    while let Some(result) = requests.next().await {
        match result {
            Ok(node_faults) => faults.extend(node_faults),
            Err(failure) => failures.push(failure),
        }
    }
    failures.sort();
    faults.sort_by(|left, right| (&left.node, left.id).cmp(&(&right.node, right.id)));
    (faults, failures)
}

/// Complete a forwarded node request with one deadline and a bounded body.
pub(super) async fn send_node_request(
    target_node: &str,
    request: reqwest::RequestBuilder,
    operation: &str,
) -> Response {
    let deadline = tokio::time::Instant::now() + NODE_REQUEST_TIMEOUT;
    let response = match tokio::time::timeout_at(deadline, request.send()).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("failed to forward node {operation} to {target_node}: {error}"),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::GATEWAY_TIMEOUT,
                format!("node {operation} request to {target_node} timed out"),
            )
                .into_response();
        }
    };
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    if response
        .content_length()
        .is_some_and(|length| length > MAX_FAULT_FORWARD_RESPONSE_BYTES as u64)
    {
        return (
            StatusCode::BAD_GATEWAY,
            "target node response exceeded the 64 KiB limit",
        )
            .into_response();
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = match tokio::time::timeout_at(deadline, stream.next()).await {
        Ok(chunk) => chunk,
        Err(_) => {
            return (
                StatusCode::GATEWAY_TIMEOUT,
                format!("node {operation} response from {target_node} timed out"),
            )
                .into_response();
        }
    } {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    format!("failed to read node {operation} response from {target_node}: {error}"),
                )
                    .into_response();
            }
        };
        if body.len().saturating_add(chunk.len()) > MAX_FAULT_FORWARD_RESPONSE_BYTES {
            return (
                StatusCode::BAD_GATEWAY,
                "target node response exceeded the 64 KiB limit",
            )
                .into_response();
        }
        body.extend_from_slice(&chunk);
    }
    (status, body).into_response()
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct FaultClearQuery {
    pub(super) node: Option<String>,
    #[serde(default)]
    pub(super) acknowledged: bool,
    /// The `clear_fault` proposal this clear carries out, when a person's
    /// approval of it is what's clearing the fault. Its facts go on the
    /// `fault.cleared` record (see [`clear_fault_proposal_facts`]).
    #[serde(default)]
    pub(super) proposal: Option<u64>,
    /// This clear is another node's fan-out: clear only here.
    #[serde(default)]
    pub(super) local: bool,
}

/// Clear a specific fault by ID.
///
/// A fault that one request put on several nodes is one injection, so
/// clearing any copy clears every node's (#2876): this node clears its own,
/// then asks every peer to clear theirs, each under the caller's own
/// credential.
pub(super) async fn fault_clear_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    known: Option<axum::Extension<KnownMembers>>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    Query(query): Query<FaultClearQuery>,
) -> Response {
    let mut auth = auth;
    // An agent token with the fault grant. `?node=` is not what it may or
    // may not clear: that only routes the request.
    let mut granted_agent = false;
    if let Some(axum::Extension(context)) = auth.as_mut()
        && let Some(token) = super::agent_faults::granted_agent_token(&state, context).await
    {
        match super::agent_faults::admit_agent_clear(&state, context, &token) {
            Ok(admitted) => {
                *context = admitted;
                granted_agent = true;
            }
            Err(response) => return response,
        }
    }
    if let Err(resp) = crate::sesame::auth::authorize_user(
        auth.as_deref(),
        crate::sesame::types::ApiRole::Deployer,
    ) {
        return resp;
    }
    let (principal, role) = auth
        .as_deref()
        .map(|auth| (auth.principal_id.as_str(), auth.role))
        .unwrap_or(("local-bootstrap", crate::sesame::types::ApiRole::Admin));
    let caller = crate::testkit::safety::OperationAuthorisation {
        principal,
        role,
        acknowledged: query.acknowledged,
    };
    let allow_workload_fault = state
        .static_capabilities
        .test_policy
        .authorise_reversal(
            crate::testkit::safety::OperationPermission::InjectWorkloadFaults,
            &caller,
        )
        .is_ok();
    let allow_node_pressure = state
        .static_capabilities
        .test_policy
        .authorise_reversal(
            crate::testkit::safety::OperationPermission::SaturateCapacity,
            &caller,
        )
        .is_ok();
    let allow_node_fault =
        if let Some(target_node) = query.node.as_deref().filter(|target| !target.is_empty()) {
            // Node routing is not itself authority. Preserve the three independent
            // reversal grants and let the owning agent inspect the actual fault
            // before it removes anything.
            let allow_node_fault = state
                .static_capabilities
                .test_policy
                .authorise_reversal(
                    crate::testkit::safety::OperationPermission::AlterNodeState,
                    &caller,
                )
                .is_ok();
            if state
                .node_name
                .as_deref()
                .is_some_and(|name| name != target_node)
            {
                return forward_node_fault_clear(
                    &state,
                    known.as_deref(),
                    target_node,
                    &headers,
                    id,
                    query.acknowledged,
                    query.proposal,
                )
                .await;
            }
            allow_node_fault
        } else {
            false
        };
    // This node holds the fault, or nobody does. An agent is refused a node
    // fault by what the fault is, and the agent loop gets no node grant
    // from it either, in case the fault changes between the two looks.
    if granted_agent
        && let Err(response) = super::agent_faults::refuse_agent_node_fault_clear(&state, id).await
    {
        return response;
    }
    let allow_node_fault = allow_node_fault && !granted_agent;
    let allow_node_pressure = allow_node_pressure && !granted_agent;
    if let Err(response) = authorize_on_fault(
        &state,
        auth.as_deref(),
        id,
        crate::config::PermissionAction::Fault,
    )
    .await
    {
        return response;
    }
    let has_any_reversal_grant = allow_workload_fault || allow_node_fault || allow_node_pressure;
    if query.node.is_some() && !has_any_reversal_grant {
        return (
            StatusCode::FORBIDDEN,
            "cluster policy does not allow reversal of this fault class",
        )
            .into_response();
    }
    if query.node.is_none() && !allow_workload_fault {
        return (
            StatusCode::FORBIDDEN,
            "workload fault reversal requires inject_workload_faults authorisation",
        )
            .into_response();
    }
    // One budget covers the agent's answers, the release wait and the other
    // copies, so a node that forwarded this clear hears this node's own
    // verdict, not its own deadline passing.
    let deadline = tokio::time::Instant::now() + NODE_FAULT_CLEAR_BUDGET;
    // Read before the fault is gone: the injection it belongs to, so the
    // clear can reach the copies on other nodes. A busy agent that doesn't
    // say in time leaves the clear to its own budget below.
    let injection = if query.local {
        None
    } else {
        tokio::time::timeout_at(deadline, injection_of(&state, id))
            .await
            .ok()
            .flatten()
    };
    let cleared = ask_agent(&state.cmd_tx, |response| AgentCommand::ClearFault {
        fault_id: id,
        allow_workload_fault,
        allow_node_fault,
        allow_node_pressure,
        response,
    });
    let Ok(cleared) = tokio::time::timeout_at(deadline, cleared).await else {
        // A clear already queued still runs; asking again is idempotent.
        return (
            StatusCode::GATEWAY_TIMEOUT,
            Json(serde_json::json!({
                "error": format!(
                    "the agent has not answered the clear of fault {id} yet; retry the clear"
                )
            })),
        )
            .into_response();
    };
    match cleared {
        Ok(Ok(clearance)) => {
            if let Some(sequence) = clearance.reservation
                && !wait_for_node_fault_release(&state, sequence, deadline).await
            {
                return (
                    StatusCode::GATEWAY_TIMEOUT,
                    Json(serde_json::json!({
                        "error": format!(
                            "fault {id} is reversed on this node, but the cluster has not yet \
                             released its reservation; retry the clear before injecting again"
                        )
                    })),
                )
                    .into_response();
            }
            let mut details =
                clear_fault_proposal_facts(&state, auth.as_deref(), query.proposal, id).await;
            details.insert("fault_id".to_string(), id.to_string());
            record_fault_audit(
                &state,
                auth.as_deref(),
                FaultAudit {
                    action: "fault.cleared",
                    severity: crate::bun::events::EventSeverity::Info,
                    app: None,
                    namespace: None,
                    node: query.node,
                    details,
                    message: format!("fault {id} cleared by principal {principal}"),
                },
            )
            .await;
            let mut message = clearance.message;
            if let Some(injection) = injection {
                let params = std::collections::HashMap::from([
                    ("injection_node".to_string(), injection.node),
                    ("injection_id".to_string(), injection.id.to_string()),
                ]);
                match tokio::time::timeout_at(
                    deadline,
                    clear_faults_on_peers(&state, &headers, &params),
                )
                .await
                {
                    Ok(others) => {
                        for other in others {
                            message.push_str("; ");
                            message.push_str(&other);
                        }
                    }
                    Err(_) => message.push_str(
                        "; the other nodes didn't confirm clearing their copies in time: \
                         retry the clear, or they expire on their own",
                    ),
                }
            }
            Json(serde_json::json!({ "message": message })).into_response()
        }
        Ok(Err(e)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
        Err(response) => response,
    }
}

/// The injection local fault `id` belongs to, when it's a workload fault: a
/// node fault is only ever on its own node. `None` when this node doesn't
/// hold it.
async fn injection_of(state: &ApiState, id: u64) -> Option<crate::smoker::types::InjectionId> {
    let faults = ask_agent(&state.cmd_tx, |response| AgentCommand::ListFaults {
        response,
    })
    .await
    .ok()?;
    faults
        .into_iter()
        .find(|fault| fault.id == id && !fault.target_service.is_empty())
        .map(|fault| fault.injection_on(&local_node_name(state)))
}

/// Hold an action on fault `id` (its clear) to the caller's scope and
/// `[permission]` block, judged against the fault itself: `action` on its
/// service, or across the whole cluster for a node fault, which targets no
/// app.
///
/// A caller with neither a scope nor a block is governed by its role alone,
/// so this asks the agent nothing for it. An id this node doesn't hold is
/// left to the agent, which answers that it doesn't exist.
// `Response` is large but it IS the HTTP reply to send on failure.
#[allow(clippy::result_large_err)]
pub(super) async fn authorize_on_fault(
    state: &ApiState,
    auth: Option<&crate::sesame::auth::AuthContext>,
    id: u64,
    action: crate::config::PermissionAction,
) -> Result<(), Response> {
    let Some(ctx) = auth else {
        return Ok(());
    };
    if crate::sesame::auth::is_system_principal(ctx) {
        return Ok(());
    }
    let permissions = permission_map(state).await;
    let scoped = ctx.scoped_apps.is_some() || ctx.scoped_namespaces.is_some();
    if !scoped && !permissions.contains_key(&ctx.token_name) {
        return Ok(());
    }
    let faults = ask_agent(&state.cmd_tx, |response| AgentCommand::ListFaults {
        response,
    })
    .await?;
    let Some(fault) = faults.into_iter().find(|fault| fault.id == id) else {
        return Ok(());
    };
    match fault.namespace.as_deref() {
        Some(namespace) if !fault.target_service.is_empty() => {
            crate::sesame::auth::authorize_scoped(auth, &fault.target_service, namespace)?;
            crate::sesame::auth::authorize_permission(
                auth,
                action,
                &fault.target_service,
                namespace,
                &permissions,
            )
        }
        _ => {
            crate::sesame::auth::require_unscoped(auth)?;
            crate::sesame::auth::authorize_cluster_permission(auth, action, &permissions)
        }
    }
}

/// How long a node that forwards a node-level request waits for the owning
/// node's answer.
pub(super) const NODE_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a clear may spend on the owning node: the injection lookup, the
/// agent's answer, the wait for the council to release a node fault's
/// reservation and the peers' clears of their copies. It stays a
/// second under [`NODE_REQUEST_TIMEOUT`], so a forwarded clear reports this
/// node's own verdict rather than the forwarder's timeout.
pub(super) const NODE_FAULT_CLEAR_BUDGET: std::time::Duration =
    NODE_REQUEST_TIMEOUT.saturating_sub(std::time::Duration::from_secs(1));

/// Wait until the council no longer holds the reservation a cleared node fault
/// owned, or `deadline` passes. Returns whether it was released.
///
/// The leader's reaper releases a reservation only after it has fenced the
/// target node through its own live membership view. So once this returns
/// `true`, the leader that will judge the next node fault has already seen
/// this node back, and the single experiment slot is free again.
pub(super) async fn wait_for_node_fault_release(
    state: &ApiState,
    sequence: u64,
    deadline: tokio::time::Instant,
) -> bool {
    let Some(council) = &state.council else {
        return true;
    };
    loop {
        let released = council
            .desired_state()
            .await
            .node_fault_reservations
            .active
            .is_none_or(|grant| grant.sequence != sequence);
        if released {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// Route manual reversal to the node which owns the local fault id.
pub(super) async fn forward_node_fault_clear(
    state: &ApiState,
    known: Option<&KnownMembers>,
    target_node: &str,
    headers: &HeaderMap,
    fault_id: u64,
    acknowledged: bool,
    proposal: Option<u64>,
) -> Response {
    let path = format!("/v1/fault/{fault_id}");
    // A node-killed target is dead to gossip but still holds its fault.
    let url = match known_node_api_url(state, known, target_node, &path).await {
        Ok(url) => url,
        Err(response) => return response,
    };
    let mut forwarded = state.cluster_http.client().delete(url).query(&[
        ("node", target_node),
        ("acknowledged", if acknowledged { "true" } else { "false" }),
    ]);
    if let Some(proposal) = proposal {
        forwarded = forwarded.query(&[("proposal", proposal)]);
    }
    send_node_request(
        target_node,
        copy_forwarded_auth(forwarded, headers),
        "fault reversal",
    )
    .await
}

/// The proposal facts a `fault.cleared` record carries when the clear is
/// a person's approval of a `clear_fault` proposal (#2116): the proposal,
/// its kind, its agent author and the author's reason, and the person
/// approving it, as an applied proposal's app records carry them. Empty
/// unless `proposal` names a pending `clear_fault` for fault `fault_id` on
/// this node, so a clear can't borrow the facts of a proposal for another
/// fault. The approval checks the proposal again when it records it.
async fn clear_fault_proposal_facts(
    state: &ApiState,
    auth: Option<&crate::sesame::auth::AuthContext>,
    proposal: Option<u64>,
    fault_id: u64,
) -> std::collections::BTreeMap<String, String> {
    let (Some(id), Some(council), Some(auth)) = (proposal, &state.council, auth) else {
        return std::collections::BTreeMap::new();
    };
    let proposal = council
        .read_desired(|desired| {
            desired
                .proposals
                .get(crate::proposal::ProposalId(id))
                .cloned()
        })
        .await;
    let Some(proposal) = proposal else {
        return std::collections::BTreeMap::new();
    };
    let this_fault = proposal.fault.as_ref().is_some_and(|fault| {
        fault.id == fault_id
            && state
                .node_name
                .as_deref()
                .is_none_or(|name| name == fault.node)
    });
    if proposal.kind != crate::proposal::ProposalKind::ClearFault
        || !proposal.state.is_pending()
        || !this_fault
    {
        return std::collections::BTreeMap::new();
    }
    let mut facts = crate::bun::proposals::proposal_facts(&proposal);
    facts.insert("approved_by".to_string(), auth.token_name.clone());
    facts
}

/// Clear all active faults the caller may clear, or those of one service.
///
/// `?node=NODE` narrows any clear to the faults on that node (#2877);
/// `?injection_node=NODE&injection_id=ID` clears one injection's copies
/// (#2876). `?local=true` marks another node's fan-out, cleared here only.
pub(super) async fn fault_clear_all_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(mut params): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let mut auth = auth;
    if let Some(axum::Extension(context)) = auth.as_mut()
        && let Some(token) = super::agent_faults::granted_agent_token(&state, context).await
    {
        match super::agent_faults::admit_agent_clear(&state, context, &token) {
            Ok(admitted) => *context = admitted,
            Err(response) => return response,
        }
    }
    if let Err(resp) = crate::sesame::auth::authorize_user(
        auth.as_deref(),
        crate::sesame::types::ApiRole::Deployer,
    ) {
        return resp;
    }
    let local = params.get("local").is_some_and(|local| local == "true");
    let narrowed = params
        .get("node")
        .filter(|node| !local && !node.is_empty())
        .cloned();
    if let Some(node) = narrowed {
        if state.node_name.as_deref().is_some_and(|name| name != node) {
            return clear_faults_on_node(&state, &headers, &params, &node).await;
        }
        params.insert("local".to_string(), "true".to_string());
    }
    if params.contains_key("injection_node") || params.contains_key("agent_token") {
        return clear_faults_in_scope(&state, auth.as_deref(), &headers, &params).await;
    }
    // `?service=NAME` clears only that service's faults; no query clears all
    // workload faults. An *empty* `?service=` is neither: every node-class
    // fault carries an empty `target_service`, so it would match them all —
    // reject it rather than let this Deployer-authorised path reverse Admin
    // faults by omission.
    let target = match params.get("service") {
        Some(service) if service.is_empty() => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "service must be non-empty; omit ?service to clear all workload faults"
                })),
            )
                .into_response();
        }
        Some(service) => match params.get("namespace") {
            // Confined clear: scope-check the named namespace, so a Deployer
            // scoped to one tenant cannot reverse another tenant's same-named
            // service faults (AUTH1).
            Some(namespace) => {
                if let Err(response) =
                    crate::sesame::auth::authorize_scoped(auth.as_deref(), service, namespace)
                {
                    return response;
                }
                if let Err(response) = enforce_permission(
                    &state,
                    auth.as_deref(),
                    crate::config::PermissionAction::Fault,
                    service,
                    namespace,
                )
                .await
                {
                    return response;
                }
                Some((service.clone(), Some(namespace.clone())))
            }
            // Cross-namespace clear: reversing a service's faults in every
            // namespace is a cluster-wide action, so a scoped token is refused
            // and told to name a namespace it may touch (C3, as for reads).
            None => {
                if let Err(response) = crate::sesame::auth::require_unscoped(auth.as_deref()) {
                    return response;
                }
                Some((service.clone(), None))
            }
        },
        // No service: a namespace's faults, or every fault the caller may
        // touch. A scoped token's clear stays inside its scope (#2844); an
        // unscoped token with no namespace clears every workload fault.
        None => match params.get("namespace") {
            Some(namespace) if namespace.is_empty() => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": "namespace must be non-empty; omit ?namespace to clear every fault you may clear"
                    })),
                )
                    .into_response();
            }
            Some(namespace) => {
                if let Err(response) = namespace_in_scope(auth.as_deref(), namespace) {
                    return response;
                }
                return clear_faults_in_scope(&state, auth.as_deref(), &headers, &params).await;
            }
            None if crate::sesame::auth::require_unscoped(auth.as_deref()).is_err() => {
                return clear_faults_in_scope(&state, auth.as_deref(), &headers, &params).await;
            }
            None => None,
        },
    };
    // Every clear but one confined to a named service in a named namespace
    // reaches across tenants, so a `[permission]` block must grant `fault`
    // on the whole cluster for it.
    if !matches!(target, Some((_, Some(_))))
        && let Err(response) = enforce_cluster_permission(
            &state,
            auth.as_deref(),
            crate::config::PermissionAction::Fault,
        )
        .await
    {
        return response;
    }
    let (principal, role) = auth
        .as_deref()
        .map(|auth| (auth.principal_id.as_str(), auth.role))
        .unwrap_or(("local-bootstrap", crate::sesame::types::ApiRole::Admin));
    if let Err(error) = state.static_capabilities.test_policy.authorise_reversal(
        crate::testkit::safety::OperationPermission::InjectWorkloadFaults,
        &crate::testkit::safety::OperationAuthorisation {
            principal,
            role,
            acknowledged: false,
        },
    ) {
        return (StatusCode::FORBIDDEN, error.to_string()).into_response();
    }
    let command = |response| match target {
        Some((service, namespace)) => AgentCommand::ClearFaultsByService {
            service,
            namespace,
            response,
        },
        None => AgentCommand::ClearAllFaults { response },
    };
    match ask_agent(&state.cmd_tx, command).await {
        Ok(Ok(msg)) => {
            // Workload faults are routed to the nodes that run their targets,
            // so a clear has to reach those nodes too. Peers get `local=true`
            // and the caller's own credential, so each repeats every check.
            let msg = if params.get("local").is_some_and(|local| local == "true") {
                msg
            } else {
                let mut messages = vec![msg];
                messages.extend(clear_faults_on_peers(&state, &headers, &params).await);
                messages.join("; ")
            };
            let service = params.get("service").cloned();
            let mut details = std::collections::BTreeMap::new();
            let action = if let Some(service) = &service {
                details.insert("target_service".to_string(), service.clone());
                "fault.cleared-by-service"
            } else {
                "fault.cleared-all-workload"
            };
            record_fault_audit(
                &state,
                auth.as_deref(),
                FaultAudit {
                    action,
                    severity: crate::bun::events::EventSeverity::Info,
                    app: service,
                    namespace: params.get("namespace").cloned(),
                    node: None,
                    details,
                    message: format!("{msg} by principal {principal}"),
                },
            )
            .await;
            Json(serde_json::json!({ "message": msg })).into_response()
        }
        Ok(Err(e)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
        Err(response) => response,
    }
}

/// Refuse a scoped token a namespace its scope doesn't name.
#[allow(clippy::result_large_err)]
fn namespace_in_scope(
    auth: Option<&crate::sesame::auth::AuthContext>,
    namespace: &str,
) -> Result<(), Response> {
    let namespaces = auth.and_then(|auth| {
        (!crate::sesame::auth::is_system_principal(auth))
            .then_some(auth.scoped_namespaces.as_ref())
            .flatten()
    });
    match namespaces {
        Some(namespaces) if !namespaces.iter().any(|allowed| allowed == namespace) => {
            Err(crate::sesame::auth::scope_refusal(format!(
                "token scope does not allow namespace {namespace}"
            )))
        }
        _ => Ok(()),
    }
}

/// The ids of the faults a clear that names no service may reverse: the
/// workload faults in `namespace` (any, when `None`) that the caller's scope
/// and `[permission]` block both cover. Node faults belong to no tenant, so
/// they are never among them.
pub(super) fn fault_ids_in_clear_scope(
    auth: Option<&crate::sesame::auth::AuthContext>,
    faults: &[crate::smoker::types::FaultSummary],
    namespace: Option<&str>,
    permissions: &std::collections::BTreeMap<String, crate::config::PermissionSpec>,
) -> Vec<crate::smoker::types::FaultId> {
    faults
        .iter()
        .filter(|fault| {
            let Some(fault_namespace) = fault.namespace.as_deref() else {
                return false;
            };
            !fault.target_service.is_empty()
                && namespace.is_none_or(|wanted| wanted == fault_namespace)
                && crate::sesame::auth::authorize_scoped(
                    auth,
                    &fault.target_service,
                    fault_namespace,
                )
                .is_ok()
                && crate::sesame::auth::authorize_permission(
                    auth,
                    crate::config::PermissionAction::Fault,
                    &fault.target_service,
                    fault_namespace,
                    permissions,
                )
                .is_ok()
        })
        .map(|fault| crate::smoker::types::FaultId(fault.id))
        .collect()
}

/// Clear the faults a clear naming no service may reach (#2844): on this
/// node, then on every peer unless this is a peer's share (`local=true`).
/// Each peer gets the caller's own credential and repeats every check, so
/// none clears more than the caller's scope. Audited on each node with the
/// ids it cleared.
pub(super) async fn clear_faults_in_scope(
    state: &ApiState,
    auth: Option<&crate::sesame::auth::AuthContext>,
    headers: &HeaderMap,
    params: &std::collections::HashMap<String, String>,
) -> Response {
    let (principal, role) = auth
        .map(|auth| (auth.principal_id.as_str(), auth.role))
        .unwrap_or(("local-bootstrap", crate::sesame::types::ApiRole::Admin));
    if let Err(error) = state.static_capabilities.test_policy.authorise_reversal(
        crate::testkit::safety::OperationPermission::InjectWorkloadFaults,
        &crate::testkit::safety::OperationAuthorisation {
            principal,
            role,
            acknowledged: false,
        },
    ) {
        return (StatusCode::FORBIDDEN, error.to_string()).into_response();
    }
    let namespace = params.get("namespace").cloned();
    let mut faults = match ask_agent(&state.cmd_tx, |response| AgentCommand::ListFaults {
        response,
    })
    .await
    {
        Ok(faults) => faults,
        Err(response) => return response,
    };
    let injection = match injection_param(params) {
        Ok(injection) => injection,
        Err(response) => return response,
    };
    if let Some(injection) = &injection {
        let here = local_node_name(state);
        faults.retain(|fault| fault.injection_on(&here) == *injection);
    }
    // `?agent_token=NAME`: only the faults that agent token injected, as a
    // revoke clears them (#2845).
    let revoked = params.get("agent_token").filter(|name| !name.is_empty());
    if let Some(name) = revoked {
        faults.retain(|fault| {
            fault.injected_by == *name
                && fault
                    .author
                    .as_ref()
                    .is_some_and(crate::smoker::types::FaultAuthor::is_agent)
        });
    }
    let permissions = permission_map(state).await;
    let ids = fault_ids_in_clear_scope(auth, &faults, namespace.as_deref(), &permissions);
    let cleared = ids.clone();
    let msg = match ask_agent(&state.cmd_tx, |response| AgentCommand::ClearFaultsById {
        ids,
        response,
    })
    .await
    {
        Ok(Ok(msg)) => msg,
        Ok(Err(error)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": error.to_string() })),
            )
                .into_response();
        }
        Err(response) => return response,
    };
    let msg = if params.get("local").is_some_and(|local| local == "true") {
        msg
    } else {
        let mut messages = vec![msg];
        messages.extend(clear_faults_on_peers(state, headers, params).await);
        messages.join("; ")
    };
    let mut details = std::collections::BTreeMap::new();
    details.insert("count".to_string(), cleared.len().to_string());
    details.insert(
        "fault_ids".to_string(),
        cleared
            .iter()
            .map(|id| id.0.to_string())
            .collect::<Vec<_>>()
            .join(","),
    );
    if let Some(injection) = &injection {
        details.insert(
            "injection".to_string(),
            format!("{}/{}", injection.node, injection.id),
        );
    }
    if let Some(name) = revoked {
        details.insert("revoked_token".to_string(), name.clone());
    }
    record_fault_audit(
        state,
        auth,
        FaultAudit {
            action: if revoked.is_some() {
                "fault.cleared-on-revoke"
            } else if injection.is_some() {
                "fault.cleared-copies"
            } else {
                "fault.cleared-in-scope"
            },
            severity: crate::bun::events::EventSeverity::Info,
            app: None,
            namespace,
            node: None,
            details,
            message: format!("{msg} by principal {principal}"),
        },
    )
    .await;
    Json(serde_json::json!({ "message": msg })).into_response()
}

/// The injection named by `?injection_node=NODE&injection_id=ID`, if any.
#[allow(clippy::result_large_err)]
fn injection_param(
    params: &std::collections::HashMap<String, String>,
) -> Result<Option<crate::smoker::types::InjectionId>, Response> {
    let Some(node) = params.get("injection_node") else {
        return Ok(None);
    };
    match params.get("injection_id").map(|id| id.parse::<u64>()) {
        Some(Ok(id)) if !node.is_empty() => Ok(Some(crate::smoker::types::InjectionId {
            node: node.clone(),
            id,
        })),
        _ => Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "injection_node needs a non-empty node and a numeric injection_id"
            })),
        )
            .into_response()),
    }
}

/// One peer's answer to a forwarded clear.
struct PeerClear {
    node: String,
    status: reqwest::StatusCode,
    text: String,
}

impl PeerClear {
    fn describe(&self) -> String {
        if self.status.is_success() {
            format!("{}: {}", self.node, self.text)
        } else {
            format!(
                "{}: not cleared ({}): {}",
                self.node, self.status, self.text
            )
        }
    }
}

/// Send a clear-all, clear-by-service or injection clear to every other
/// live member and describe each answer. A peer that can't be reached is
/// reported, not fatal: its faults still expire on their own.
pub(super) async fn clear_faults_on_peers(
    state: &ApiState,
    headers: &HeaderMap,
    params: &std::collections::HashMap<String, String>,
) -> Vec<String> {
    let local_name = local_node_name(state);
    let members = match &state.membership {
        Some(membership) => membership.read().await.clone(),
        None => return Vec::new(),
    };
    let peers = members
        .into_iter()
        .filter(|member| member.node_id.0 != local_name)
        .map(|member| (member.node_id.0, member.address.to_string()));
    // Concurrently, so one slow peer doesn't hold up the rest.
    futures_util::future::join_all(
        peers.map(|(node, address)| send_peer_clear(state, headers, params, node, address)),
    )
    .await
    .iter()
    .map(PeerClear::describe)
    .collect()
}

/// `?node=NODE` on a clear: clear on that node alone and say so (#2877).
async fn clear_faults_on_node(
    state: &ApiState,
    headers: &HeaderMap,
    params: &std::collections::HashMap<String, String>,
    node: &str,
) -> Response {
    let address = match &state.membership {
        Some(membership) => membership
            .read()
            .await
            .iter()
            .find(|member| member.node_id.0 == node)
            .map(|member| member.address.to_string()),
        None => None,
    };
    let Some(address) = address else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": format!(
                    "node {node} isn't a live cluster member; `relish nodes` lists them"
                )
            })),
        )
            .into_response();
    };
    let answer = send_peer_clear(state, headers, params, node.to_string(), address).await;
    let status = StatusCode::from_u16(answer.status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    if status.is_success() {
        Json(serde_json::json!({ "message": answer.describe() })).into_response()
    } else {
        (
            status,
            Json(serde_json::json!({ "error": answer.describe() })),
        )
            .into_response()
    }
}

/// Forward one clear to `node` at `address` as its local share, under the
/// caller's own credential.
async fn send_peer_clear(
    state: &ApiState,
    headers: &HeaderMap,
    params: &std::collections::HashMap<String, String>,
    node: String,
    address: String,
) -> PeerClear {
    let mut query: Vec<(&str, &str)> = params
        .iter()
        .filter(|(key, _)| {
            matches!(
                key.as_str(),
                "service" | "namespace" | "injection_node" | "injection_id" | "agent_token"
            )
        })
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    query.push(("local", "true"));
    let url = state.cluster_http.url(&address, "/v1/fault");
    let request = state.cluster_http.client().delete(url).query(&query);
    let response =
        send_node_request(&node, copy_forwarded_auth(request, headers), "fault clear").await;
    let status = reqwest::StatusCode::from_u16(response.status().as_u16())
        .unwrap_or(reqwest::StatusCode::BAD_GATEWAY);
    let body = axum::body::to_bytes(response.into_body(), MAX_FAULT_FORWARD_RESPONSE_BYTES)
        .await
        .unwrap_or_default();
    let text = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|value| {
            value["message"]
                .as_str()
                .or_else(|| value["error"].as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| String::from_utf8_lossy(&body).into_owned());
    PeerClear { node, status, text }
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct FaultListQuery {
    #[serde(default)]
    pub(super) cluster: bool,
}

/// Every node's active faults, as `GET /v1/fault?cluster=true` returns them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterFaultList {
    /// Active faults, one per injection: `node` holds the copy to clear
    /// it by, and `nodes` names every node it's on (#2876).
    pub faults: Vec<crate::smoker::types::FaultSummary>,
    /// One message per node whose faults couldn't be read.
    pub warnings: Vec<String>,
}

/// List active faults: this node's by default, every node's with
/// `?cluster=true`, one row per injection with the nodes it's on.
///
/// A scoped caller (a workload's JWT, or a tenant token) sees only the faults
/// on its own apps, here and cluster-wide (#2844), and a caller with a
/// `[permission]` block only those it grants `fault` on (#2986). Node faults
/// belong to no tenant, so only an unscoped caller sees them.
pub(super) async fn fault_list_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Query(query): Query<FaultListQuery>,
) -> Response {
    let permissions = permission_map(&state).await;
    if query.cluster {
        // Peers answer the service token with every fault they hold, so the
        // scope filter runs here, on the node the caller asked.
        let (faults, warnings) = collect_cluster_faults(&state, CLUSTER_STATUS_TIMEOUT).await;
        let faults = faults
            .into_iter()
            .filter(|fault| fault_visible_to(auth.as_deref(), fault, &permissions))
            .collect();
        // One row per injection, however many nodes it's on (#2876).
        let faults = crate::smoker::types::group_injections(faults);
        return Json(ClusterFaultList { faults, warnings }).into_response();
    }
    match ask_agent(&state.cmd_tx, |response| AgentCommand::ListFaults {
        response,
    })
    .await
    {
        Ok(summaries) => {
            let visible: Vec<_> = summaries
                .into_iter()
                .filter(|fault| fault_visible_to(auth.as_deref(), fault, &permissions))
                .collect();
            Json(serde_json::json!(visible)).into_response()
        }
        Err(response) => response,
    }
}

/// Whether `auth` may see `fault` in a list: exactly when it could clear it.
///
/// A workload fault needs the caller's scope to cover its target app and
/// namespace, and its `[permission]` block, if it has one, to grant `fault`
/// there, the two checks [`fault_ids_in_clear_scope`] makes (#2986). A node
/// fault belongs to no tenant, so it needs an unscoped caller whose block,
/// if any, grants `fault` across the cluster.
///
/// A network fault counts as its target's, never its source's. Its source
/// app is always in the fault's own namespace, so for a namespace-scoped
/// token the two ends agree. A token scoped to the source app alone could
/// not have injected or cleared the fault (both check the target), and
/// showing it would tell it about an app outside its scope.
pub(super) fn fault_visible_to(
    auth: Option<&crate::sesame::auth::AuthContext>,
    fault: &crate::smoker::types::FaultSummary,
    permissions: &std::collections::BTreeMap<String, crate::config::PermissionSpec>,
) -> bool {
    fault_target_visible_to(
        auth,
        &fault.target_service,
        fault.namespace.as_deref(),
        permissions,
    )
}

/// [`fault_visible_to`] for a fault known only by its target: `service` in
/// `namespace` for a workload fault, no namespace or no service for a node
/// fault. The cluster summary's fault lines carry no more than that, and
/// pass the same check (#3019).
pub(super) fn fault_target_visible_to(
    auth: Option<&crate::sesame::auth::AuthContext>,
    service: &str,
    namespace: Option<&str>,
    permissions: &std::collections::BTreeMap<String, crate::config::PermissionSpec>,
) -> bool {
    let action = crate::config::PermissionAction::Fault;
    match namespace {
        Some(namespace) if !service.is_empty() => {
            crate::sesame::auth::authorize_scoped(auth, service, namespace).is_ok()
                && crate::sesame::auth::authorize_permission(
                    auth,
                    action,
                    service,
                    namespace,
                    permissions,
                )
                .is_ok()
        }
        _ => {
            crate::sesame::auth::require_unscoped(auth).is_ok()
                && crate::sesame::auth::authorize_cluster_permission(auth, action, permissions)
                    .is_ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sesame::auth::AuthContext;
    use crate::sesame::types::ApiRole;

    fn fault(
        id: u64,
        service: &str,
        namespace: Option<&str>,
    ) -> crate::smoker::types::FaultSummary {
        crate::smoker::types::FaultSummary {
            author: None,
            id,
            fault_type: "pause".to_string(),
            kind: crate::smoker::types::FaultType::Pause,
            target_service: service.to_string(),
            namespace: namespace.map(str::to_string),
            target_instance: None,
            task_index: None,
            target_node: None,
            remaining_secs: 60,
            started_at_unix_secs: None,
            duration_secs: None,
            reason: None,
            injected_by: "test".to_string(),
            node: None,
            routed: Vec::new(),
            injection: None,
            nodes: Vec::new(),
        }
    }

    fn deployer(namespaces: Option<&[&str]>) -> AuthContext {
        AuthContext {
            token_name: "chaos".to_string(),
            principal_id: "token:chaos".to_string(),
            role: ApiRole::Deployer,
            kind: crate::sesame::types::TokenKind::Human,
            granted_role: ApiRole::Deployer,
            scoped_apps: None,
            scoped_namespaces: namespaces
                .map(|namespaces| namespaces.iter().map(|ns| ns.to_string()).collect()),
        }
    }

    fn ids(found: Vec<crate::smoker::types::FaultId>) -> Vec<u64> {
        found.into_iter().map(|id| id.0).collect()
    }

    /// Three workload faults in two tenants and a node fault.
    fn faults() -> Vec<crate::smoker::types::FaultSummary> {
        vec![
            fault(1, "web", Some("team-a")),
            fault(2, "api", Some("team-a")),
            fault(3, "web", Some("team-b")),
            fault(4, "", None),
        ]
    }

    #[test]
    fn a_scoped_clear_finds_only_the_workload_faults_in_its_scope() {
        let none = std::collections::BTreeMap::new();
        let scoped = deployer(Some(&["team-a"]));
        assert_eq!(
            ids(fault_ids_in_clear_scope(
                Some(&scoped),
                &faults(),
                None,
                &none
            )),
            vec![1, 2]
        );
        assert!(
            fault_ids_in_clear_scope(Some(&scoped), &faults(), Some("team-b"), &none).is_empty()
        );
        // A namespace clear by an unscoped token stays in that namespace and
        // still leaves the node fault alone.
        let unscoped = deployer(None);
        assert_eq!(
            ids(fault_ids_in_clear_scope(
                Some(&unscoped),
                &faults(),
                Some("team-b"),
                &none
            )),
            vec![3]
        );
    }

    #[test]
    fn a_scoped_clear_leaves_the_apps_its_permission_block_does_not_grant() {
        let mut permissions = std::collections::BTreeMap::new();
        permissions.insert(
            "chaos".to_string(),
            crate::config::PermissionSpec {
                actions: vec!["fault".to_string()],
                apps: vec!["web".to_string()],
                namespaces: None,
            },
        );
        let scoped = deployer(Some(&["team-a"]));
        assert_eq!(
            ids(fault_ids_in_clear_scope(
                Some(&scoped),
                &faults(),
                None,
                &permissions
            )),
            vec![1]
        );
    }

    #[test]
    fn a_list_leaves_out_the_apps_its_permission_block_does_not_grant() {
        // A token scoped to `shop` whose block grants `fault` on `web` only
        // sees `shop/web`'s fault, and not `shop/api`'s (#2986).
        let mut permissions = std::collections::BTreeMap::new();
        permissions.insert(
            "chaos".to_string(),
            crate::config::PermissionSpec {
                actions: vec!["fault".to_string()],
                apps: vec!["web".to_string()],
                namespaces: None,
            },
        );
        let on_web = fault(1, "web", Some("shop"));
        let on_api = fault(2, "api", Some("shop"));
        let on_node = fault(3, "", None);
        let scoped = deployer(Some(&["shop"]));
        assert!(fault_visible_to(Some(&scoped), &on_web, &permissions));
        assert!(!fault_visible_to(Some(&scoped), &on_api, &permissions));
        assert!(!fault_visible_to(Some(&scoped), &on_node, &permissions));
        // The block narrows an unscoped token the same way, and a grant on
        // one app doesn't reach the node faults, which need it cluster-wide.
        let unscoped = deployer(None);
        assert!(fault_visible_to(Some(&unscoped), &on_web, &permissions));
        assert!(!fault_visible_to(Some(&unscoped), &on_api, &permissions));
        assert!(!fault_visible_to(Some(&unscoped), &on_node, &permissions));
    }

    #[test]
    fn a_list_without_a_permission_block_follows_the_scope_alone() {
        let none = std::collections::BTreeMap::new();
        let on_api = fault(2, "api", Some("shop"));
        let elsewhere = fault(4, "api", Some("other"));
        let on_node = fault(3, "", None);
        let scoped = deployer(Some(&["shop"]));
        assert!(fault_visible_to(Some(&scoped), &on_api, &none));
        assert!(!fault_visible_to(Some(&scoped), &elsewhere, &none));
        assert!(!fault_visible_to(Some(&scoped), &on_node, &none));
        let unscoped = deployer(None);
        for listed in [&on_api, &elsewhere, &on_node] {
            assert!(fault_visible_to(Some(&unscoped), listed, &none));
            assert!(fault_visible_to(None, listed, &none));
        }
    }
}
