//! `relish port-forward` routes (#2111): where a tunnel would go, and the
//! tunnel itself.
//!
//! Both need what `relish exec` needs: a deployer token, a scope that covers
//! the app, and the `exec` action in any `[permission]` spec. A tunnel is an
//! operator's way into one instance, like exec, so it's authorised and
//! audited like exec. The framing and the copy loop are in
//! [`crate::bun::port_forward`].

use super::*;

use crate::bun::port_forward::{
    CLOSE_INSTANCE_GONE, CLOSE_POLICY, ForwardQuery, Refusal, Resolved, Stop,
};

/// How long the node waits for the instance to accept the tunnel's
/// connection before it answers `502`.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How often an open tunnel checks that its instance still runs.
const INSTANCE_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// The answer to a refused tunnel.
fn refusal_response(refusal: &Refusal) -> Response {
    let status = StatusCode::from_u16(refusal.status()).unwrap_or(StatusCode::BAD_REQUEST);
    (
        status,
        Json(serde_json::json!({ "error": refusal.to_string() })),
    )
        .into_response()
}

/// Ask the agent where a tunnel for `query` goes.
// `Response` is large but it IS the HTTP reply to send on failure.
#[allow(clippy::result_large_err)]
async fn resolve(
    state: &ApiState,
    app: &str,
    namespace: &str,
    query: &ForwardQuery,
) -> Result<Resolved, Response> {
    let Some(port) = query.port else {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "name the instance's port: ?port=N" })),
        )
            .into_response());
    };
    let answer = ask_agent_bounded(&state.cmd_tx, |response| AgentCommand::PortForwardTarget {
        app_name: app.to_string(),
        namespace: namespace.to_string(),
        instance: query.instance.clone(),
        generation: query.generation,
        port,
        response,
    })
    .await?;
    answer.map_err(|refusal| refusal_response(&refusal))
}

/// `GET /v1/port-forward/{app}/{namespace}?port=N[&instance=I]`: the
/// instance on this node a tunnel to port `N` would reach.
///
/// `relish port-forward` asks once before it listens, so a mistake (no such
/// app, a port the instance can't be reached on) is reported before anyone
/// connects, and then every few seconds, to notice the instance going.
pub(super) async fn port_forward_target_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Path((app, namespace)): Path<(String, String)>,
    Query(query): Query<ForwardQuery>,
) -> Response {
    // The checks `relish exec` makes, inline so the route matrix's source
    // scan sees them: a deployer, a scope that covers the app, and `exec`
    // in any `[permission]` spec.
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
        crate::config::PermissionAction::Exec,
        &app,
        &namespace,
    )
    .await
    {
        return response;
    }
    match resolve(&state, &app, &namespace, &query).await {
        Ok(resolved) => Json(resolved.target).into_response(),
        Err(response) => response,
    }
}

/// `GET /v1/ws/port-forward/{app}/{namespace}?port=N[&instance=I][&generation=G]`:
/// one tunnelled TCP connection to port `N` of an instance on this node.
///
/// Every check happens before the upgrade, while there's still a status to
/// refuse with: the caller's authority, the instance, and the connection to
/// its port. The audit layer records the tunnel once the upgrade succeeds.
/// The tunnel then lasts until either side is done, the instance stops or
/// is replaced ([`CLOSE_INSTANCE_GONE`]), or the caller's credential stops
/// authenticating.
pub(super) async fn ws_port_forward_handler(
    watch: Option<axum::Extension<crate::sesame::auth::CredentialWatch>>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Path((app, namespace)): Path<(String, String)>,
    Query(query): Query<ForwardQuery>,
    upgrade: WebSocketUpgrade,
) -> Response {
    // The checks `relish exec` makes, inline so the route matrix's source
    // scan sees them: a deployer, a scope that covers the app, and `exec`
    // in any `[permission]` spec.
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
        crate::config::PermissionAction::Exec,
        &app,
        &namespace,
    )
    .await
    {
        return response;
    }
    let resolved = match resolve(&state, &app, &namespace, &query).await {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let target = resolved.target.clone();
    let connected = tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio::net::TcpStream::connect(resolved.address),
    )
    .await;
    let tcp = match connected {
        Ok(Ok(tcp)) => tcp,
        Ok(Err(error)) => {
            return forward_connect_failed(&target, &error.to_string());
        }
        Err(_) => {
            return forward_connect_failed(&target, "timed out");
        }
    };
    let _ = tcp.set_nodelay(true);
    crate::bun::audit::annotate(crate::bun::audit::AuditNote {
        app: Some(app.clone()),
        namespace: Some(namespace.clone()),
        details: [
            ("instance".to_string(), target.instance.clone()),
            ("port".to_string(), target.port.to_string()),
        ]
        .into_iter()
        .collect(),
    });
    let watch = watch.map(|extension| extension.0);
    upgrade
        .on_upgrade(move |socket| async move {
            let stop = forward_stop(state, app, namespace, target, watch);
            crate::bun::port_forward::bridge(tcp, socket, stop).await;
        })
        .into_response()
}

/// `502`: the instance runs, but nothing accepted a connection on its port.
fn forward_connect_failed(
    target: &crate::bun::port_forward::ForwardTarget,
    reason: &str,
) -> Response {
    (
        StatusCode::BAD_GATEWAY,
        Json(serde_json::json!({
            "error": format!(
                "nothing accepted a connection on port {} of instance {}: {reason}",
                target.port, target.instance
            )
        })),
    )
        .into_response()
}

/// Resolves when an open tunnel must end early: its instance went, or the
/// caller's credential stopped authenticating.
async fn forward_stop(
    state: ApiState,
    app: String,
    namespace: String,
    target: crate::bun::port_forward::ForwardTarget,
    watch: Option<crate::sesame::auth::CredentialWatch>,
) -> Stop {
    let instance_gone = async {
        loop {
            tokio::time::sleep(INSTANCE_CHECK_INTERVAL).await;
            // An agent too busy to answer isn't an instance gone: ask again.
            let answer =
                ask_agent_bounded(&state.cmd_tx, |response| AgentCommand::PortForwardTarget {
                    app_name: app.clone(),
                    namespace: namespace.clone(),
                    instance: Some(target.instance.clone()),
                    generation: Some(target.generation),
                    port: target.port,
                    response,
                })
                .await;
            if let Ok(Err(refusal)) = answer {
                return refusal.to_string();
            }
        }
    };
    tokio::select! {
        reason = instance_gone => Stop { code: CLOSE_INSTANCE_GONE, reason },
        () = crate::sesame::auth::credential_ended(watch) => Stop {
            code: CLOSE_POLICY,
            reason: crate::sesame::auth::CREDENTIAL_ENDED_MESSAGE.to_string(),
        },
    }
}
