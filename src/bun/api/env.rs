//! `POST /v1/env/{app}/{namespace}`: set or unset an app's environment
//! variables without a manifest (#2858), as `relish set env` does.

use std::collections::BTreeMap;

use super::apps::{SpecChangeCaller, StoredSpecChange, change_stored_spec};
use super::*;
use crate::config::types::EnvValue;

/// The longest key a change may name, in bytes. Real names are a few dozen.
pub(super) const MAX_KEY_BYTES: usize = 256;

/// The most keys one change may set and unset together.
pub(super) const MAX_KEYS: usize = 100;

/// The longest value a change may set, in bytes: Linux refuses a single
/// `KEY=VALUE` string longer than 128 KiB (`MAX_ARG_STRLEN`) at `execve`.
pub(super) const MAX_VALUE_BYTES: usize = 128 * 1024;

/// The body of `POST /v1/env/{app}/{namespace}`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EnvRequest {
    /// Keys to add or change, with their new values. A value is read the
    /// way a manifest's is: `ENC[AGE:...]` stays ciphertext and
    /// `PROVIDER[...]` a reference.
    #[serde(default)]
    set: BTreeMap<String, EnvValue>,
    /// Keys to remove. One that isn't set is left alone.
    #[serde(default)]
    unset: Vec<String>,
}

/// `POST /v1/env/{app}/{namespace}`: change an app's `env` (#2858).
///
/// The stored spec with the change made is applied through the apply's own
/// path, as a scale is ([`change_stored_spec`]): validation, policy,
/// owners, agent leases, the audit record, the Raft write and the rolling
/// deploy are all the apply's. The `[permission]` action is `deploy`: new
/// env means new instances. It isn't an override: the next apply of the
/// app's file puts back the file's env.
///
/// Refused: a change that names no key or more than [`MAX_KEYS`], a key
/// both set and unset, a key or value no environment can hold, the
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

/// The one-app config an env change applies: the app's stored spec with
/// `request` made to its env, or why there's none. Like a scale's, the
/// stored spec has its images bound to digests, so the deploy runs the
/// same bytes with the new environment.
fn env_config(
    desired: &crate::council::types::DesiredState,
    app_id: &crate::meat::AppId,
    request: EnvRequest,
) -> Result<Config, (StatusCode, String)> {
    let refused = |message: String| Err((StatusCode::BAD_REQUEST, message));
    if request.set.is_empty() && request.unset.is_empty() {
        return refused("name at least one key to set or unset".to_string());
    }
    if request.set.len() + request.unset.len() > MAX_KEYS {
        return refused(format!(
            "a change may name at most {MAX_KEYS} keys; split it, or put them in the app's file"
        ));
    }
    if let Some(key) = request
        .set
        .keys()
        .chain(&request.unset)
        .find(|key| !is_env_name(key))
    {
        return refused(format!(
            "{key:?} can't be an environment variable's name: it must be 1 to \
             {MAX_KEY_BYTES} bytes, with no `=` and no NUL"
        ));
    }
    if let Some((key, _)) = request.set.iter().find(|(_, value)| {
        let value = value.as_str();
        value.len() > MAX_VALUE_BYTES || value.contains('\0')
    }) {
        // The value isn't echoed: it may be a secret.
        return refused(format!(
            "the value for {key} can't be an environment variable's value: it must be at \
             most {MAX_VALUE_BYTES} bytes, with no NUL"
        ));
    }
    if let Some(key) = request
        .unset
        .iter()
        .find(|key| request.set.contains_key(*key))
    {
        return refused(format!("{key} is both set and unset; name it once"));
    }
    let Some(spec) = desired.apps.get(app_id) else {
        return Err((
            StatusCode::NOT_FOUND,
            format!("there's no app {app_id} to change"),
        ));
    };
    // Unsetting a key that isn't set changes nothing and succeeds, as
    // `kubectl set env X-` does, so a retry after a lost answer is safe.
    let joined = |keys: Vec<&String>| {
        keys.into_iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(",")
    };
    let mut unset: Vec<&String> = request.unset.iter().collect();
    unset.sort();
    unset.dedup();
    // Key names only: a value may be a password typed on the command line.
    crate::bun::audit::annotate(crate::bun::audit::AuditNote {
        app: Some(app_id.name.clone()),
        namespace: Some(app_id.namespace.clone()),
        details: [
            ("env_set".to_string(), joined(request.set.keys().collect())),
            ("env_unset".to_string(), joined(unset)),
        ]
        .into(),
    });
    let mut spec = spec.clone();
    for key in &request.unset {
        spec.env.remove(key);
    }
    spec.env.extend(request.set);
    spec.namespace = Some(app_id.namespace.clone());
    // Ordinals belong to the placement, not the spec; an apply refuses
    // them, and the leader numbers the replicas again (#398).
    spec.ordinals = None;
    let mut config = Config::default();
    config.app.insert(app_id.name.clone(), spec);
    Ok(config)
}

/// Whether `key` can name an environment variable: `execve` takes
/// `KEY=VALUE` strings ending in NUL, so a name can't be empty or hold
/// either, and [`MAX_KEY_BYTES`] keeps it a name.
fn is_env_name(key: &str) -> bool {
    !key.is_empty() && key.len() <= MAX_KEY_BYTES && !key.contains(['=', '\0'])
}
