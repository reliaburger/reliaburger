//! Managed volume routes (#2121): list a node's volumes, and remove one that
//! no app claims.
//!
//! A managed volume lives on one node, and `relish stop` and `relish delete`
//! leave it there on purpose. Removing it is a separate, explicit request
//! naming the app, the mount path and the node. Whichever node receives it
//! sends it on, under the caller's own credential, to the node named; that
//! node asks the desired state whether an app still claims its copy, then
//! hands the removal to its agent, which refuses while an instance of the app
//! is there.

use super::*;

use crate::bun::volume_retirement::{
    NodeVolumes, VolumeOwnership, VolumeRemoval, VolumeRemovalError,
};

/// Marks a removal another node has already sent on, so it is answered on
/// the node it reaches and never sent on again.
pub(super) const VOLUME_FORWARDED_HEADER: &str = "x-reliaburger-volume-forwarded";

/// How long a removal sent to the volume's node may take. Unmounting and
/// deleting a large volume walks all its files.
const VOLUME_FORWARD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// `GET /v1/volumes`: this node's managed volumes, those of apps the
/// caller's token reaches. `relish volumes` and `relish wtf` ask each node
/// through the node relay.
pub(super) async fn volumes_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
) -> Response {
    let volumes = match ask_agent(&state.cmd_tx, |response| AgentCommand::VolumeInventory {
        response,
    })
    .await
    {
        Ok(volumes) => volumes,
        Err(response) => return response,
    };
    let node = local_node_name(&state);
    let volumes = volumes
        .into_iter()
        .filter(|volume| {
            crate::sesame::auth::authorize_scoped(auth.as_deref(), &volume.app, &volume.namespace)
                .is_ok()
        })
        .map(|mut volume| {
            // What set a tombstone aside decides when it goes (#3353).
            volume.tombstone = crate::moves::tombstones::origin_of(
                &node,
                &volume.namespace,
                &volume.app,
                &volume.path,
            );
            volume
        })
        .collect();
    Json(NodeVolumes { node, volumes }).into_response()
}

/// Which volume to remove, and on which node, as the query names them.
#[derive(Debug, serde::Deserialize)]
pub(super) struct VolumeDeleteParams {
    /// The container mount path, exactly as `relish volumes` lists it.
    /// Optional here only so a caller without the right role hears 403,
    /// not 400: the handler requires it after the auth checks.
    path: Option<String>,
    /// The node that holds the copy; omitted, this node.
    node: Option<String>,
}

/// A removal's parameters once the path is known to be there.
struct VolumeDeleteQuery {
    path: String,
    node: Option<String>,
}

fn volume_refusal(status: StatusCode, message: String) -> Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

/// `DELETE /v1/volumes/{namespace}/{app}?path=…&node=…`: remove one managed
/// volume that no app claims.
///
/// A Deployer in the app's namespace may: removing an app's volume is as
/// destructive as `relish delete` or a snapshot restore over it, which need
/// the same, and under a `[permission]` block it needs `deploy` on the app.
#[allow(clippy::too_many_arguments)]
pub(super) async fn volume_delete_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    Path((namespace, app)): Path<(String, String)>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    Query(query): Query<VolumeDeleteParams>,
) -> Response {
    if let Err(response) =
        crate::sesame::auth::authorize(auth.as_deref(), crate::sesame::types::ApiRole::Deployer)
    {
        return response;
    }
    if let Err(response) = crate::sesame::auth::authorize_scoped(auth.as_deref(), &app, &namespace)
    {
        return response;
    }
    if let Err(response) = enforce_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Deploy,
        &app,
        &namespace,
    )
    .await
    {
        return response;
    }
    let Some(path) = query.path.clone() else {
        return volume_refusal(
            StatusCode::BAD_REQUEST,
            "name the volume to remove with `path`, its container mount path".to_string(),
        );
    };
    let query = VolumeDeleteQuery {
        path,
        node: query.node,
    };
    let here = local_node_name(&state);
    let mut details = std::collections::BTreeMap::from([
        ("volume".to_string(), query.path.clone()),
        (
            "node".to_string(),
            query.node.clone().unwrap_or_else(|| here.clone()),
        ),
    ]);
    if let Some(node) = query.node.as_deref().filter(|node| *node != here) {
        if headers.contains_key(VOLUME_FORWARDED_HEADER) {
            return volume_refusal(
                StatusCode::CONFLICT,
                format!("this removal was sent to {here}, but it names {node}"),
            );
        }
        details.insert("forwarded_to".to_string(), node.to_string());
        annotate_removal(details);
        return forward_removal(&state, node, &namespace, &app, &uri, &headers).await;
    }

    // Fail closed: without the desired state, nothing says the volume is
    // unused.
    let source = super::node_info::DesiredAppsSource::Caller(directory.as_deref());
    let apps = match super::node_info::gather_desired_apps(&state, source, None).await {
        Ok(apps) => apps,
        Err(error) => {
            return volume_refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                format!(
                    "cannot tell whether an app still uses volume {} of {namespace}/{app}: {error}",
                    query.path
                ),
            );
        }
    };
    // A stopped app's volume may go (the maintainer's call on #2121); the
    // answer says the app starts on an empty volume next time.
    let app_stopped = match crate::bun::volume_retirement::volume_ownership(
        &apps,
        &here,
        &namespace,
        &app,
        &query.path,
    ) {
        VolumeOwnership::Claimed(claim) => {
            return volume_refusal(
                StatusCode::CONFLICT,
                claim.refusal(&namespace, &app, &query.path),
            );
        }
        VolumeOwnership::Stopped { .. } => true,
        VolumeOwnership::Unclaimed(_) => false,
    };

    let removed = ask_agent(&state.cmd_tx, |response| AgentCommand::VolumeRemove {
        namespace: namespace.clone(),
        app_name: app.clone(),
        path: query.path.clone(),
        node: here.clone(),
        response,
    })
    .await;
    match removed {
        Ok(Ok(retired)) => {
            details.insert("backend".to_string(), backend_name(retired.backend));
            details.insert("freed_bytes".to_string(), retired.freed_bytes.to_string());
            annotate_removal(details);
            Json(VolumeRemoval {
                node: here,
                namespace,
                app,
                path: query.path,
                backend: retired.backend,
                freed_bytes: retired.freed_bytes,
                app_stopped,
            })
            .into_response()
        }
        Ok(Err(error)) => volume_removal_error_response(&error),
        Err(response) => response,
    }
}

/// Add the volume, its node and what went to the request's audit record.
fn annotate_removal(details: std::collections::BTreeMap<String, String>) {
    crate::bun::audit::annotate(crate::bun::audit::AuditNote {
        app: None,
        namespace: None,
        details,
    });
}

fn backend_name(backend: crate::grill::btrfs::VolumeBackend) -> String {
    serde_json::to_value(backend)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// Map a refused or failed removal to an honest status: in use or busy is a
/// conflict, nothing Bun owns at that name is 404, a malformed name is the
/// caller's problem, anything else is ours.
fn volume_removal_error_response(error: &VolumeRemovalError) -> Response {
    use crate::grill::volume::VolumeError;
    let status = match error {
        VolumeRemovalError::InstanceRunning { .. } | VolumeRemovalError::Busy { .. } => {
            StatusCode::CONFLICT
        }
        VolumeRemovalError::Volume(VolumeError::NotOwned { .. }) => StatusCode::NOT_FOUND,
        VolumeRemovalError::Volume(VolumeError::PathTraversal(_)) => StatusCode::BAD_REQUEST,
        VolumeRemovalError::Volume(
            VolumeError::RestorePending(_) | VolumeError::RetirePending(_),
        ) => StatusCode::CONFLICT,
        VolumeRemovalError::Volume(_) | VolumeRemovalError::Task(_) => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    volume_refusal(status, error.to_string())
}

/// Send the removal to `node`, marked as forwarded and carrying the
/// caller's own credential, so that node repeats every check, and pass its
/// answer back.
async fn forward_removal(
    state: &ApiState,
    node: &str,
    namespace: &str,
    app: &str,
    uri: &axum::http::Uri,
    headers: &HeaderMap,
) -> Response {
    let mut path = match crate::cluster::http::peer_path(&["v1", "volumes", namespace, app]) {
        Ok(path) => path,
        Err(error) => return peer_path_refusal(&error),
    };
    if let Some(query) = uri.query() {
        path.push('?');
        path.push_str(query);
    }
    let Ok(url) = target_node_api_url(state, node, &path).await else {
        return volume_refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("node {node} is not a live member; retry once it is back"),
        );
    };
    let request = state
        .cluster_http
        .client()
        .delete(url)
        .header(VOLUME_FORWARDED_HEADER, "1");
    let request = copy_forwarded_auth(request, headers);
    let exchange = async {
        let response = request.send().await?;
        let status = response.status().as_u16();
        let body = response.bytes().await?;
        Ok::<_, reqwest::Error>((status, body))
    };
    match tokio::time::timeout(VOLUME_FORWARD_TIMEOUT, exchange).await {
        Ok(Ok((_, body))) if body.len() > super::nodes::MAX_RELAY_RESPONSE_BYTES => volume_refusal(
            StatusCode::BAD_GATEWAY,
            format!("{node} answered the removal with more than 8 MiB"),
        ),
        Ok(Ok((status, body))) => (
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            body,
        )
            .into_response(),
        Ok(Err(error)) => volume_refusal(
            StatusCode::BAD_GATEWAY,
            format!("failed to send the removal to {node}: {error}"),
        ),
        Err(_) => volume_refusal(
            StatusCode::GATEWAY_TIMEOUT,
            format!(
                "{node} did not answer the removal within {}s",
                VOLUME_FORWARD_TIMEOUT.as_secs()
            ),
        ),
    }
}
