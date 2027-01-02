//! App lifecycle routes: stop, delete, release, scale and exec, and the
//! shared path that changes one app's stored spec without a manifest.

use super::*;

/// Stop an app.
///
/// In cluster mode, stopping an app is a desired-state change: the app is
/// deleted from Raft (`AppDelete`) so the scheduler stops placing it and no
/// reconciler resurrects it on the next tick (DEP2). The local supervisor
/// stop is then best-effort. Because the delete goes through the council,
/// a leader that holds no local replica still clears cluster state instead
/// of returning a spurious 404. In standalone mode there is no desired
/// state, so we just stop the local instances as before.
pub(super) async fn stop_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Path((app, namespace)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) =
        crate::sesame::auth::authorize(auth.as_deref(), crate::sesame::types::ApiRole::Deployer)
    {
        return resp;
    }
    if let Err(resp) = crate::sesame::auth::authorize_scoped(auth.as_deref(), &app, &namespace) {
        return resp;
    }
    if let Err(resp) = enforce_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Scale,
        &app,
        &namespace,
    )
    .await
    {
        return resp;
    }

    if let Some(response) = crate::bun::job_api::stop_definition(
        &state,
        auth.as_deref(),
        &app,
        &namespace,
        false,
        &headers,
    )
    .await
    {
        return response;
    }
    let _gate = if state.council.is_none() {
        Some(state.task_arrays.apply_gate.clone().lock_owned().await)
    } else {
        None
    };
    if crate::bun::task_array_leader::read_task_arrays(&state)
        .await
        .deployment_owner(&app, &namespace)
        .is_some()
    {
        return (
            StatusCode::CONFLICT,
            "an unsettled deployment owns this workload",
        )
            .into_response();
    }
    if let Some(council) = state.council.clone() {
        return cluster_app_change(
            state,
            council,
            app,
            namespace,
            AppChange::Stop,
            auth.as_deref(),
            &headers,
        )
        .await;
    }

    stop_local(&state, app, namespace).await
}

/// `?force=true` on a delete or rollback: change a GitOps-managed app anyway.
#[derive(Debug, Default, Deserialize)]
pub(super) struct ForceQuery {
    #[serde(default)]
    pub(super) force: bool,
}

/// `POST /v1/delete/{app}/{namespace}` — remove an app from the cluster.
///
/// In cluster mode the app leaves desired state and every node retires its
/// instances. A standalone node has no desired state beyond its running
/// instances, so deleting is the same as stopping there. An app GitOps
/// manages is refused without `?force=true`: the next sync would put it
/// back (#693).
pub(super) async fn delete_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Path((app, namespace)): Path<(String, String)>,
    Query(query): Query<ForceQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) =
        crate::sesame::auth::authorize(auth.as_deref(), crate::sesame::types::ApiRole::Deployer)
    {
        return resp;
    }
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

    if let Some(response) = crate::bun::job_api::stop_definition(
        &state,
        auth.as_deref(),
        &app,
        &namespace,
        true,
        &headers,
    )
    .await
    {
        return response;
    }
    let _gate = if state.council.is_none() {
        Some(state.task_arrays.apply_gate.clone().lock_owned().await)
    } else {
        None
    };
    if crate::bun::task_array_leader::read_task_arrays(&state)
        .await
        .deployment_owner(&app, &namespace)
        .is_some()
    {
        return (
            StatusCode::CONFLICT,
            "an unsettled deployment owns this workload",
        )
            .into_response();
    }
    if let Some(council) = state.council.clone() {
        let change = AppChange::Delete { force: query.force };
        return cluster_app_change(
            state,
            council,
            app,
            namespace,
            change,
            auth.as_deref(),
            &headers,
        )
        .await;
    }

    stop_local(&state, app, namespace).await
}

/// `POST /v1/release/{app}/{namespace}`: clear an app's `owner`, handing
/// it back to `relish apply` and GitOps (#1125). Only the owner's token or
/// an admin may release an app. Owners live in the council, so a standalone
/// node has nothing to release.
pub(super) async fn release_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Path((app, namespace)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) =
        crate::sesame::auth::authorize(auth.as_deref(), crate::sesame::types::ApiRole::Deployer)
    {
        return resp;
    }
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
    let Some(council) = state.council.clone() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "app owners live in a cluster's council" })),
        )
            .into_response();
    };
    cluster_app_change(
        state,
        council,
        app,
        namespace,
        AppChange::Release,
        auth.as_deref(),
        &headers,
    )
    .await
}

/// The body of `POST /v1/scale/{app}/{namespace}`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ScaleRequest {
    /// The new replica count, at least 1.
    replicas: u32,
    /// The count the caller saw in the app's spec, as `kubectl scale
    /// --current-replicas` takes it: when the spec has another count now,
    /// the scale is refused rather than overwriting whoever changed it.
    /// `None` skips the check.
    #[serde(default)]
    current_replicas: Option<u32>,
}

/// `POST /v1/scale/{app}/{namespace}`: set an app's replica count (#2176).
///
/// The count goes into the app's spec in the council, through the same
/// path as `relish apply` (`cluster_apply`): policy, owners, agent leases,
/// the audit record and the Raft write are all the apply's. The rest of
/// the spec is the one the council holds, so the scale changes nothing
/// else, and the image stays the bytes it was bound to. It isn't an
/// override: the next apply of the app's file puts back the file's count,
/// and a plan against the file shows the difference until then.
///
/// Refused: zero (that's `relish stop`), an autoscaled app, a daemon set,
/// an app GitOps manages without `?force=true`, and a `current_replicas`
/// that isn't the count now. A follower forwards the whole request to the
/// leader, which reads the spec from its own state. A standalone node has
/// no desired state to change.
// An axum handler takes one argument per extractor; the credential watch
// made it eight.
#[allow(clippy::too_many_arguments)]
pub(super) async fn scale_handler(
    watch: Option<axum::Extension<crate::sesame::auth::CredentialWatch>>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    binder: Option<axum::Extension<crate::pickle::binding::ImageBinder>>,
    State(state): State<ApiState>,
    Path((app, namespace)): Path<(String, String)>,
    Query(query): Query<ForceQuery>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::sesame::auth::authorize(auth.as_deref(), crate::sesame::types::ApiRole::Deployer)
    {
        return resp;
    }
    if let Err(resp) = crate::sesame::auth::authorize_scoped(auth.as_deref(), &app, &namespace) {
        return resp;
    }
    if let Err(resp) = enforce_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Scale,
        &app,
        &namespace,
    )
    .await
    {
        return resp;
    }
    let change = StoredSpecChange {
        verb: "scale",
        body_shape: "the body is {\"replicas\": N}, optionally with \"current_replicas\"",
        standalone: "a standalone node keeps no desired state to scale; change `replicas` in \
                     the app's file and run `relish apply`",
        judge_as_workload: false,
        build: |desired, app_id, request: ScaleRequest| {
            scaled_config(desired, app_id, request.replicas, request.current_replicas)
        },
    };
    let caller = SpecChangeCaller {
        watch: watch.map(|extension| extension.0),
        auth: auth.map(|extension| extension.0),
        binder: binder.map(|extension| extension.0),
        headers,
    };
    change_stored_spec(state, caller, app, namespace, query.force, body, change).await
}

/// A change to one app's stored spec that a route makes without a
/// manifest: `relish scale` (#2176) and `relish set env` (#2858).
pub(super) struct StoredSpecChange<R> {
    /// The route's first segment after `/v1/`, which a follower forwards
    /// to, and the word refusals use.
    pub(super) verb: &'static str,
    /// What the body should look like, for the 400 when it doesn't.
    pub(super) body_shape: &'static str,
    /// What a standalone node, which keeps no desired state, says instead.
    pub(super) standalone: &'static str,
    /// Judge the changed spec as a workload apply judges it: an app that
    /// runs on the host needs `host-exec` as well as `deploy`
    /// (`authorize_workload`). An env change decides what code runs (one
    /// `LD_PRELOAD` does); a scale runs more of the same, so it doesn't.
    pub(super) judge_as_workload: bool,
    /// The one-app config to apply: the stored spec with the change made,
    /// or why there's none. It runs on the leader, against its own state.
    pub(super) build: BuildChangedConfig<R>,
}

/// Builds the one-app config a [`StoredSpecChange`] applies from the
/// leader's desired state, the app and the parsed request body, or answers
/// with the status and message of a refusal.
pub(super) type BuildChangedConfig<R> = fn(
    &crate::council::types::DesiredState,
    &crate::meat::AppId,
    R,
) -> Result<Config, (StatusCode, String)>;

/// Who asked for a [`StoredSpecChange`], and with what.
pub(super) struct SpecChangeCaller {
    pub(super) watch: Option<crate::sesame::auth::CredentialWatch>,
    pub(super) auth: Option<crate::sesame::auth::AuthContext>,
    pub(super) binder: Option<crate::pickle::binding::ImageBinder>,
    pub(super) headers: HeaderMap,
}

/// Make `change` to an app's stored spec and apply the result through
/// `cluster_apply`, the path `relish apply` takes: validation, policy,
/// owners, agent leases, the audit record, the Raft write and the rollout
/// are all the apply's. The route has already checked the caller's role,
/// scope and `[permission]` action, in its own handler, where the
/// route-matrix tests look for them; an app GitOps manages needs `force`.
///
/// A test lease namespace (`rbtest-*`) is refused with 409 before anything
/// else: only an apply carrying its lease may change an app there.
///
/// The read and the write both happen on the leader, in this one request,
/// so the change lands on the spec the leader holds and not on a copy the
/// caller fetched earlier. A follower forwards the request whole.
pub(super) async fn change_stored_spec<R: serde::de::DeserializeOwned>(
    state: ApiState,
    caller: SpecChangeCaller,
    app: String,
    namespace: String,
    force: bool,
    body: String,
    change: StoredSpecChange<R>,
) -> Response {
    let SpecChangeCaller {
        watch,
        auth,
        binder,
        headers,
    } = caller;
    // Only an apply carrying the namespace's test lease writes to a test
    // namespace, and the council refuses anything else when it commits.
    // Refuse here, as `apply_handler` does, so a doomed change judges no
    // policy, binds no image and breaks no agent lease first (#2873).
    if crate::testkit::lease::valid_test_namespace(&namespace) {
        return change_refused(
            StatusCode::CONFLICT,
            format!(
                "{} can't change an app in test lease namespace {namespace}: only an apply \
                 with its x-reliaburger-test-lease changes it",
                change.verb
            ),
        );
    }
    // Parsed after the checks above, so a caller who may not change the
    // app learns that, not what's wrong with their body.
    let request: R = match serde_json::from_str(&body) {
        Ok(request) => request,
        Err(error) => {
            return change_refused(
                StatusCode::BAD_REQUEST,
                format!("{}: {error}", change.body_shape),
            );
        }
    };
    let Some(council) = state.council.clone() else {
        return change_refused(StatusCode::BAD_REQUEST, change.standalone.to_string());
    };
    // Like `apply --wait`: a token revoked mid-change ends the progress
    // stream, not the change (#2399, #2526).
    if !crate::bun::leadership::leads(&council).await {
        let response = super::deploys::forward_streamed_to_leader(
            &state,
            &council,
            super::deploys::StreamedChange {
                verb: change.verb,
                app: &app,
                namespace: &namespace,
                force,
                body,
            },
            &headers,
        )
        .await;
        return crate::sesame::auth::end_with_credential(
            response,
            watch,
            super::apply::credential_ended_apply_event(),
        );
    }
    let app_id = crate::meat::AppId::new(&app, &namespace);
    if let Some(refusal) =
        super::apply::owner_command_refusal(&council, auth.as_ref(), &app_id, change.verb).await
    {
        return refusal;
    }
    if let Some(refusal) =
        gitops_managed_refusal(&council, &app, &namespace, change.verb, force).await
    {
        return refusal;
    }
    // One stored-spec change at a time on the leader, from this read to
    // its Raft write, and the write fenced on the revision read here: a
    // concurrent scale or env change waits its turn and lands on top of
    // this one, and an apply that lands in between makes this one a
    // conflict instead of being undone (#2872).
    let turn = Arc::clone(&state.stored_spec_changes).lock_owned().await;
    let desired = council.desired_state().await;
    let revision = crate::proposal::revision::current_revision(&desired, &app_id);
    let config = match (change.build)(&desired, &app_id, request) {
        Ok(config) => config,
        Err((status, message)) => return change_refused(status, message),
    };
    drop(desired);
    // The checks `apply_handler` makes before it calls `cluster_apply`,
    // which doesn't make them itself: a `[redacted]` placeholder sent back
    // as a value would overwrite the secret it stands for, and a host app's
    // spec needs `host-exec`.
    if let Err(error) = config.refuse_redaction_placeholders() {
        return change_refused(StatusCode::BAD_REQUEST, error.to_string());
    }
    if change.judge_as_workload {
        let permissions = super::permission_map(&state).await;
        for (name, spec) in &config.app {
            if let Err(response) = crate::sesame::auth::authorize_workload(
                auth.as_ref(),
                name,
                spec.namespace.as_deref().unwrap_or("default"),
                spec.needs_host_access(),
                &permissions,
            ) {
                return response;
            }
        }
    }
    let raw = toml::to_string(&config).unwrap_or_default();
    let response = cluster_apply(
        state.clone(),
        council,
        config,
        raw,
        None,
        headers,
        None,
        binder,
        auth,
        Some(super::apply::RevisionFence {
            app_id,
            revision,
            _turn: turn,
        }),
    )
    .await;
    crate::sesame::auth::end_with_credential(
        response,
        watch,
        super::apply::credential_ended_apply_event(),
    )
}

/// The one-app config a scale applies: the app's stored spec with
/// `replicas` in place of its count, or why there's none. The stored spec
/// is the effective one, images bound to digests, so re-applying it runs
/// the same bytes; a tag isn't resolved again.
fn scaled_config(
    desired: &crate::council::types::DesiredState,
    app_id: &crate::meat::AppId,
    replicas: u32,
    current_replicas: Option<u32>,
) -> Result<Config, (StatusCode, String)> {
    use crate::config::app::ScaleRefusal;
    let Some(spec) = desired.apps.get(app_id) else {
        return Err((
            StatusCode::NOT_FOUND,
            format!("there's no app {app_id} to scale"),
        ));
    };
    if let Some(refusal) = spec.scale_refusal(replicas) {
        return Err(match refusal {
            ScaleRefusal::ToZero => (
                StatusCode::BAD_REQUEST,
                format!(
                    "an app runs at least 1 replica; `relish stop {}` scales it to zero and \
                     keeps its count for the next start",
                    app_id.name
                ),
            ),
            ScaleRefusal::Autoscaled => (
                StatusCode::CONFLICT,
                format!(
                    "{app_id} is autoscaled, so the autoscaler sets its count; change \
                     [autoscale] min and max in its file instead"
                ),
            ),
            ScaleRefusal::DaemonSet => (
                StatusCode::CONFLICT,
                format!("{app_id} runs one replica on every node, so it has no count to set"),
            ),
            ScaleRefusal::TooMany => (
                StatusCode::BAD_REQUEST,
                format!(
                    "{replicas} replicas is more than the {} an app may run",
                    crate::config::MAX_REPLICAS
                ),
            ),
        });
    }
    // The count in the spec, which a scale changes. A stopped app keeps
    // it, and a scale starts the app again with the new one, as an apply
    // does.
    let current = match spec.replicas {
        crate::config::Replicas::Fixed(count) => count,
        // `scale_refusal` refused a daemon set above.
        crate::config::Replicas::DaemonSet => 0,
    };
    if let Some(expected) = current_replicas
        && expected != current
    {
        return Err((
            StatusCode::CONFLICT,
            format!(
                "{app_id} has {current} replicas in its spec now, not {expected}: someone \
                 changed it since you looked; look again, then scale"
            ),
        ));
    }
    crate::bun::audit::annotate(crate::bun::audit::AuditNote {
        app: Some(app_id.name.clone()),
        namespace: Some(app_id.namespace.clone()),
        details: [
            ("replicas_from".to_string(), current.to_string()),
            ("replicas_to".to_string(), replicas.to_string()),
        ]
        .into(),
    });
    let mut spec = spec.clone();
    spec.replicas = crate::config::Replicas::Fixed(replicas);
    keep_stored_namespace(&mut spec, &app_id.namespace);
    // Ordinals belong to the placement, not the spec; an apply refuses
    // them, and the leader numbers the replicas again (#398).
    spec.ordinals = None;
    let mut config = Config::default();
    config.app.insert(app_id.name.clone(), spec);
    Ok(config)
}

/// Make sure the one-app config a stored-spec change applies lands on the
/// app it was read from, without rewriting the spec's `namespace`.
///
/// A file that names no namespace is stored with `namespace` unset, which
/// means `default`. Writing `Some("default")` over it changes no behaviour
/// but does change the spec, and the rollout fingerprint with it: every
/// node then rolls the replicas it already runs, for a scale that should
/// start or stop only the difference. So the field is set only when
/// the stored one names another namespace than the app's key.
pub(super) fn keep_stored_namespace(spec: &mut crate::config::app::AppSpec, namespace: &str) {
    if spec.namespace.as_deref().unwrap_or("default") != namespace {
        spec.namespace = Some(namespace.to_string());
    }
}

fn change_refused(status: StatusCode, message: String) -> Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

/// Whether `relish stop`, `relish delete` or `relish release` is changing
/// an app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AppChange {
    /// Scale to zero, keeping the specification, until the next apply.
    Stop,
    /// Remove the app from desired state; `force` removes one GitOps
    /// manages.
    Delete { force: bool },
    /// Clear the app's owner (#1125).
    Release,
}

impl AppChange {
    pub(super) fn verb(self) -> &'static str {
        match self {
            AppChange::Stop => "stop",
            AppChange::Delete { .. } => "delete",
            AppChange::Release => "release",
        }
    }
}

/// The 409 for a delete or rollback of a GitOps-managed app without
/// `force`, or `None` when the change may go ahead (#693).
pub(super) async fn gitops_managed_refusal(
    council: &crate::council::CouncilNode,
    app: &str,
    namespace: &str,
    verb: &str,
    force: bool,
) -> Option<Response> {
    if force {
        return None;
    }
    let app_id = crate::meat::AppId::new(app, namespace);
    if !council
        .desired_state()
        .await
        .gitops_owned
        .apps
        .contains(&app_id)
    {
        return None;
    }
    Some(
        (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": crate::lettuce::types::managed_change_refusal(verb, app, namespace)
            })),
        )
            .into_response(),
    )
}

/// Stop or delete an app in cluster mode through Raft. Nodes' reconcilers
/// then retire its instances, the leader's own included. Stopping the local
/// replica directly used to leave the reconciler believing it still ran, so
/// an apply straight afterwards never brought it back.
pub(super) async fn cluster_app_change(
    state: ApiState,
    council: Arc<crate::council::CouncilNode>,
    app: String,
    namespace: String,
    change: AppChange,
    auth: Option<&crate::sesame::auth::AuthContext>,
    caller_headers: &HeaderMap,
) -> Response {
    let app_id = crate::meat::AppId::new(&app, &namespace);
    // Followers can't write to Raft (openraft does not forward client
    // writes), so forward the whole request to the leader's API, as the
    // caller: the leader checks the owner below against its own desired
    // state, which a follower's replica can lag (#1442).
    if !crate::bun::leadership::leads(&council).await {
        let leader_url = match leader_api_url(&state, &council, caller_headers).await {
            Ok(url) => url,
            Err(refusal) => return refusal.into_response(),
        };
        let force = if matches!(change, AppChange::Delete { force: true }) {
            "?force=true"
        } else {
            ""
        };
        let path = match crate::cluster::http::peer_path(&[
            "v1",
            change.verb(),
            app.as_str(),
            namespace.as_str(),
        ]) {
            Ok(path) => path,
            Err(error) => return peer_path_refusal(&error),
        };
        let url = format!("{leader_url}{path}{force}");
        let request = copy_forwarded_auth(
            mark_leader_forwarded(state.cluster_http.client().post(url)),
            caller_headers,
        );
        return crate::bun::batch::relay_leader_answer(
            request,
            crate::bun::batch::LEADER_FORWARD_TIMEOUT,
        )
        .await;
    }

    // Only the owner's token or an admin changes an owned app (#1125),
    // checked here on the leader, which proposes the write.
    if let Some(refusal) =
        super::apply::owner_command_refusal(&council, auth, &app_id, change.verb()).await
    {
        return refusal;
    }
    if let AppChange::Delete { force } = change
        && let Some(refusal) =
            gitops_managed_refusal(&council, &app, &namespace, "delete", force).await
    {
        return refusal;
    }
    // Someone else's lease on the app stops a person's write, by name,
    // unless they asked to break it (#1686).
    let break_lease = match crate::bun::lease_fence::break_lease_requested(caller_headers) {
        Ok(requested) => requested,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": error })),
            )
                .into_response();
        }
    };
    let apps = [app_id.clone()];
    let request = match change {
        AppChange::Stop => crate::council::types::RaftRequest::AppStop { app_id },
        AppChange::Delete { .. } => crate::council::types::RaftRequest::AppDelete { app_id },
        AppChange::Release => crate::council::types::RaftRequest::AppRelease { app_id },
    };
    let mut written = None;
    for _ in 0..crate::bun::lease_fence::LEASE_ATTEMPTS {
        let generation =
            match super::leases::clear_leases_for_write(&state, &council, auth, &apps, break_lease)
                .await
            {
                Ok(generation) => generation,
                Err(refusal) => return refusal.into_response(),
            };
        let fenced = crate::bun::lease_fence::fence(generation, request.clone());
        match council.write(fenced).await {
            Ok(crate::council::CouncilResponse::LeaseGenerationMoved { .. }) => continue,
            other => {
                written = Some(other);
                break;
            }
        }
    }
    let Some(written) = written else {
        return super::leases::LeaseWriteRefusal::Churn.into_response();
    };
    match written {
        Ok(crate::council::CouncilResponse::Refused { reason }) => {
            let status = match change {
                AppChange::Release => StatusCode::CONFLICT,
                AppChange::Stop | AppChange::Delete { .. } => StatusCode::NOT_FOUND,
            };
            (status, Json(serde_json::json!({ "error": reason }))).into_response()
        }
        Ok(_) => {
            let status = match change {
                AppChange::Stop => "stopping",
                AppChange::Delete { .. } => "deleting",
                AppChange::Release => "released",
            };
            (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({ "status": status })),
            )
                .into_response()
        }
        // A council that can't commit in time is unavailable, not broken.
        Err(e) => {
            let status = match e {
                crate::council::CouncilError::WriteTimedOut { .. } => {
                    StatusCode::SERVICE_UNAVAILABLE
                }
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (
                status,
                Json(serde_json::json!({
                    "error": format!("failed to update desired state: {e}")
                })),
            )
                .into_response()
        }
    }
}

/// Stop an app on this node only (standalone mode).
pub(super) async fn stop_local(state: &ApiState, app: String, namespace: String) -> Response {
    match ask_agent(&state.cmd_tx, |response| AgentCommand::Stop {
        app_name: app,
        namespace,
        response,
    })
    .await
    {
        Ok(Ok(())) => Json(serde_json::json!({ "status": "stopped" })).into_response(),
        Ok(Err(error)) => {
            let status = match error {
                crate::bun::BunError::AppNotFound { .. } => StatusCode::NOT_FOUND,
                crate::bun::BunError::WorkloadBusy { .. } => StatusCode::CONFLICT,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (
                status,
                Json(serde_json::json!({ "error": error.to_string() })),
            )
                .into_response()
        }
        Err(response) => response,
    }
}

/// Request body for the exec endpoint.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExecRequest {
    pub(super) command: Vec<String>,
    /// The instance to run in; any running one of the app's on this node
    /// when absent (#2682).
    #[serde(default)]
    pub(super) instance: Option<String>,
    /// How long the command may run, in seconds. Absent means the
    /// agent's cap; a larger value is held to it.
    #[serde(default)]
    pub(super) timeout_seconds: Option<u64>,
}

/// Execute a command inside a running instance.
pub(super) async fn exec_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Path((app, namespace)): Path<(String, String)>,
    Json(body): Json<ExecRequest>,
) -> Response {
    if let Err(resp) =
        crate::sesame::auth::authorize(auth.as_deref(), crate::sesame::types::ApiRole::Deployer)
    {
        return resp;
    }
    if let Err(resp) = crate::sesame::auth::authorize_scoped(auth.as_deref(), &app, &namespace) {
        return resp;
    }
    if let Err(resp) = enforce_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Exec,
        &app,
        &namespace,
    )
    .await
    {
        return resp;
    }
    match ask_agent(&state.cmd_tx, |response| AgentCommand::Exec {
        app_name: app,
        namespace,
        instance: body.instance,
        command: body.command,
        timeout: crate::bun::agent::exec_timeout(body.timeout_seconds),
        response,
    })
    .await
    {
        // A command that ran answers 200 whatever its exit code: the code is
        // the command's answer, not the API's (D34).
        Ok(Ok(output)) => Json(output).into_response(),
        Ok(Err(error)) => exec_error_response(&state, &error).await,
        Err(response) => response,
    }
}

/// The answer to an exec, one-shot or streaming, that couldn't run.
pub(super) async fn exec_error_response(
    state: &ApiState,
    error: &crate::bun::BunError,
) -> Response {
    if let crate::bun::BunError::NotRunningHere {
        app_name,
        namespace,
        instance,
    } = error
    {
        let message = not_running_here(state, app_name, namespace, instance.as_deref()).await;
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": message })),
        )
            .into_response();
    }
    let status = match error {
        crate::bun::BunError::AppNotFound { .. }
        | crate::bun::BunError::InstanceNotFound { .. }
        | crate::bun::BunError::Grill(crate::grill::GrillError::NotFound { .. }) => {
            StatusCode::NOT_FOUND
        }
        crate::bun::BunError::ExecTimeout { .. } => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (
        status,
        Json(serde_json::json!({ "error": error.to_string() })),
    )
        .into_response()
}

/// The 404 for an exec this node has no running instance for (#2764). An
/// exec runs only in the answering node's own instances, so the message
/// names this node, and then what the node's copy of the desired state
/// says about where the app is placed: no extra round trip. When that copy
/// places the app nowhere, it says only the first part.
async fn not_running_here(
    state: &ApiState,
    app_name: &str,
    namespace: &str,
    instance: Option<&str>,
) -> String {
    let node = (state.node_name.is_some() || state.council.is_some())
        .then(|| super::local_node_name(state));
    let mut message =
        crate::bun::no_running_instance(app_name, namespace, instance, node.as_deref());
    let Some(council) = state.council.as_ref() else {
        return message;
    };
    let app_id = crate::meat::AppId::new(app_name, namespace);
    let (placed, stopped): (Vec<(String, u32)>, bool) = council
        .read_desired(|desired| {
            let placed = desired
                .scheduling
                .get(&app_id)
                .map(|placements| {
                    placements
                        .iter()
                        .map(|placement| (placement.node_id.0.clone(), placement.ordinal))
                        .collect()
                })
                .unwrap_or_default();
            (placed, desired.stopped_apps.contains(&app_id))
        })
        .await;
    message.push_str(&placement_hint(
        &placed,
        stopped,
        app_name,
        namespace,
        instance,
        node.as_deref(),
    ));
    message
}

/// Where the desired state places the app, as a clause for the end of the
/// exec 404: the other nodes it's placed on, or that it's placed here but
/// isn't running. A named instance narrows it to the node its ordinal is
/// placed on, when one is. A stopped app is placed nowhere on purpose, and
/// says so. Empty when nothing is placed.
fn placement_hint(
    placed: &[(String, u32)],
    stopped: bool,
    app_name: &str,
    namespace: &str,
    instance: Option<&str>,
    this_node: Option<&str>,
) -> String {
    let named = instance.and_then(|wanted| {
        placed
            .iter()
            .find(|(_, ordinal)| wanted == format!("{namespace}__{app_name}-{ordinal}"))
    });
    let mut nodes: Vec<&str> = match named {
        Some((node, _)) => vec![node.as_str()],
        None => placed.iter().map(|(node, _)| node.as_str()).collect(),
    };
    nodes.sort_unstable();
    nodes.dedup();
    let here = this_node.is_some_and(|this| nodes.contains(&this));
    nodes.retain(|node| Some(*node) != this_node);
    match nodes.as_slice() {
        [] if here => {
            "; it's placed on this node but isn't running (relish status shows why)".to_string()
        }
        [] if stopped => "; it's stopped (relish apply starts it again)".to_string(),
        [] => String::new(),
        others => format!(
            "; it's placed on {} (relish exec finds the node for you)",
            join_names(others)
        ),
    }
}

/// `a`, `a and b`, `a, b and c`.
fn join_names(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [only] => (*only).to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}
