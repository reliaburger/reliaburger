//! `POST /v1/env/{app}/{namespace}`: set or unset an app's environment
//! variables without a manifest (#2858), as `relish set env` does.

use super::apps::{SpecChangeCaller, StoredSpecChange, change_stored_spec};
use super::*;

/// The body of `POST /v1/env/{app}/{namespace}`: `{"set": {...}, "unset":
/// [...]}`, the change `relish agent propose set-env` proposes too.
pub(super) type EnvRequest = crate::config::env_change::EnvChange;

/// `POST /v1/env/{app}/{namespace}`: change an app's `env` (#2858).
///
/// The stored spec with the change made is applied through the apply's own
/// path, as a scale is ([`change_stored_spec`]): validation, policy,
/// owners, agent leases, the audit record, the Raft write and the rolling
/// deploy are all the apply's. The `[permission]` action is `deploy`: new
/// env means new instances. It isn't an override: the next apply of the
/// app's file puts back the file's env.
///
/// Refused: a change that names no key or more than
/// [`crate::config::env_change::MAX_KEYS`], a key both set and unset, a key
/// or value no environment can hold, the
/// `[redacted]` placeholder as a value, a host app's change by a caller
/// without `host-exec`, and an app GitOps manages without `?force=true`.
/// Unsetting a key that isn't set succeeds. The audit record names the
/// keys and never a value, which may be a secret.
// An axum handler takes one argument per extractor.
#[allow(clippy::too_many_arguments)]
pub(super) async fn env_handler(
    watch: Option<axum::Extension<crate::sesame::auth::CredentialWatch>>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    binder: Option<axum::Extension<crate::pickle::binding::ImageBinder>>,
    State(state): State<ApiState>,
    Path((app, namespace)): Path<(String, String)>,
    Query(query): Query<super::apps::ForceQuery>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::sesame::auth::authorize(auth.as_deref(), crate::sesame::types::ApiRole::Deployer)
    {
        return propose_instead(auth.as_deref(), &app, &namespace).unwrap_or(resp);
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
    let change = StoredSpecChange {
        verb: "env",
        judge_as_workload: true,
        body_shape: "the body is {\"set\": {\"KEY\": \"VALUE\"}, \"unset\": [\"KEY\"]}",
        standalone: "a standalone node keeps no desired state to change; change `env` in the \
                     app's file and run `relish apply`",
        build: env_config,
    };
    let caller = SpecChangeCaller {
        watch: watch.map(|extension| extension.0),
        auth: auth.map(|extension| extension.0),
        binder: binder.map(|extension| extension.0),
        headers,
    };
    change_stored_spec(state, caller, app, namespace, query.force, body, change).await
}

/// For an agent token, the 403 that names the exact proposal to make
/// instead: an agent never changes the cluster itself (#1682), and one that
/// tries `relish set env` shouldn't have to guess the proposal's kind.
fn propose_instead(
    auth: Option<&crate::sesame::auth::AuthContext>,
    app: &str,
    namespace: &str,
) -> Option<Response> {
    let auth = auth?;
    (auth.kind == crate::sesame::types::TokenKind::Agent).then(|| {
        (
            StatusCode::FORBIDDEN,
            format!(
                "an agent token can't change the cluster directly; propose the change for a \
                 person to approve: `relish agent propose set-env {app} KEY=VALUE --namespace \
                 {namespace} --reason WHY` (`--unset KEY` removes a key)"
            ),
        )
            .into_response()
    })
}

/// The one-app config an env change applies: the app's stored spec with
/// `request` made to its env, or why there's none. Like a scale's, the
/// stored spec has its images bound to digests, so the deploy runs the
/// same bytes with the new environment.
fn env_config(
    desired: &crate::council::types::DesiredState,
    app_id: &crate::meat::AppId,
    request: EnvRequest,
) -> Result<Config, (StatusCode, String)> {
    if let Err(error) = request.check() {
        return Err((StatusCode::BAD_REQUEST, error.to_string()));
    }
    let Some(spec) = desired.apps.get(app_id) else {
        return Err((
            StatusCode::NOT_FOUND,
            format!("there's no app {app_id} to change"),
        ));
    };
    // Unsetting a key that isn't set changes nothing and succeeds, as
    // `kubectl set env X-` does, so a retry after a lost answer is safe.
    // Key names only: a value may be a password typed on the command line.
    crate::bun::audit::annotate(crate::bun::audit::AuditNote {
        app: Some(app_id.name.clone()),
        namespace: Some(app_id.namespace.clone()),
        details: [
            ("env_set".to_string(), request.set_keys().join(",")),
            ("env_unset".to_string(), request.unset_keys().join(",")),
        ]
        .into(),
    });
    let mut spec = spec.clone();
    request.apply_to(&mut spec);
    super::apps::keep_stored_namespace(&mut spec, &app_id.namespace);
    // Ordinals belong to the placement, not the spec; an apply refuses
    // them, and the leader numbers the replicas again (#398).
    spec.ordinals = None;
    let mut config = Config::default();
    config.app.insert(app_id.name.clone(), spec);
    Ok(config)
}
