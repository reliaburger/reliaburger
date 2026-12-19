//! `POST /v1/cluster/export`: the cluster's configuration, for `relish
//! cluster export` (#2108).
//!
//! It reads and writes nothing in Raft. It's a POST so the audit log records
//! it: with `seal_to` it hands every secret over, sealed to someone else's
//! key. A follower passes it to the leader, whose state is the newest and
//! which always holds the wrapping key that opens the namespace keys.

use super::*;

use crate::bun::cluster_export::{ExportRequest, Sealing, collect_export, seal_secrets};

/// Answer with the cluster's configuration, its secrets sealed to the
/// request's key or left out.
pub(super) async fn cluster_export_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    // Only a person exports: the service principal never needs the secrets.
    if let Err(response) =
        crate::sesame::auth::authorize_user(auth.as_deref(), crate::sesame::types::ApiRole::Admin)
    {
        return response;
    }
    if let Err(response) = authorize_cluster_admin(&state, auth.as_deref()).await {
        return response;
    }
    let request: ExportRequest = if body.trim().is_empty() {
        ExportRequest::default()
    } else {
        match serde_json::from_str(&body) {
            Ok(request) => request,
            Err(error) => return bad_request(format!("invalid export request: {error}")),
        }
    };
    if let Some(key) = &request.seal_to
        && crate::sesame::age_classic::parse_recipient(key).is_err()
    {
        return bad_request(format!(
            "--seal-to takes an age public key (age1…), not {key:?}"
        ));
    }
    let Some(council) = &state.council else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "a cluster's configuration lives in its council, and this node is \
                          standalone, so there's nothing to export: apply the files you applied \
                          to it to the new cluster instead"
            })),
        )
            .into_response();
    };
    if let Some(forwarded) = super::upgrade::forward_upgrade_to_leader(
        &state,
        council,
        directory.as_deref(),
        "/v1/cluster/export",
        &headers,
        &body,
    )
    .await
    {
        return forwarded;
    }

    let export = council.read_desired(collect_export).await;
    let Some(public_key) = request.seal_to else {
        return match seal_secrets(export, &Sealing::LeaveOut) {
            Ok(export) => Json(export).into_response(),
            Err(error) => internal_error(&error.to_string()),
        };
    };
    let Some(ikm) = council.wrapping_ikm().copied() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": "this node holds no wrapping key, so it can't open the cluster's secrets"
            })),
        )
            .into_response();
    };
    let security = council.security_state().await;
    let namespaces: std::collections::BTreeSet<String> = export
        .apps
        .keys()
        .chain(export.jobs.keys())
        .cloned()
        .collect();
    // Unwrapping keys and age's X25519 are CPU work: off the async threads.
    let sealed = tokio::task::spawn_blocking(move || {
        let identities = namespaces
            .into_iter()
            .map(|namespace| {
                let keys = crate::sesame::secret::namespace_identities(&security, &namespace, &ikm);
                (namespace, keys)
            })
            .collect();
        seal_secrets(
            export,
            &Sealing::SealTo {
                public_key: &public_key,
                identities: &identities,
            },
        )
    })
    .await;
    match sealed {
        Ok(Ok(export)) => Json(export).into_response(),
        Ok(Err(error)) => internal_error(&format!("sealing the secrets failed: {error}")),
        Err(error) => internal_error(&format!("sealing the secrets failed: {error}")),
    }
}

fn bad_request(error: String) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({ "error": error })),
    )
        .into_response()
}
