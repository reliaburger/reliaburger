//! The node relay's streaming half: a WebSocket to another node, carried
//! through this one (#2111).
//!
//! On a laptop cluster `relish` reaches only the first node's API; it gets
//! to every other node through `/v1/nodes/{node}/relay/...`. The buffered
//! relay in `nodes.rs` answers one request with one whole response, which
//! can't carry a stream. This half takes a WebSocket handshake for an
//! allowlisted path, repeats it to the named node with the caller's own
//! credential, and once that node switches protocols, splices the two
//! connections together byte for byte. The relay never reads the frames;
//! the node that serves the path does every authentication and
//! authorisation check and records the audit entry.
//!
//! Any streaming route that must run on a particular node can use it: add
//! its path to [`streaming_relay_path`]. `relish port-forward` (#2111) and
//! `relish exec` sessions (#710) do.

use super::*;

/// How long the relay waits for the target node to answer the handshake.
const HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Most of a refused handshake's body the relay passes back.
const MAX_REFUSAL_BYTES: usize = 64 * 1024;

/// The handshake headers the relay repeats to the target node, besides the
/// caller's credential. Extensions aren't repeated: the relay can't promise
/// the target supports what the client offered.
const HANDSHAKE_HEADERS: [axum::http::HeaderName; 3] = [
    axum::http::header::SEC_WEBSOCKET_KEY,
    axum::http::header::SEC_WEBSOCKET_VERSION,
    axum::http::header::SEC_WEBSOCKET_PROTOCOL,
];

/// The target node's `101` headers the relay passes back to the client.
const ACCEPT_HEADERS: [axum::http::HeaderName; 4] = [
    axum::http::header::UPGRADE,
    axum::http::header::CONNECTION,
    axum::http::header::SEC_WEBSOCKET_ACCEPT,
    axum::http::header::SEC_WEBSOCKET_PROTOCOL,
];

/// The path the target node receives for a streamed relay of `path`, the
/// request's path after the relay prefix, when the relay streams it.
///
/// Like the buffered relay's allowlist, only a path that needed no encoding
/// passes, so no segment can reach a route the list never named.
pub(super) fn streaming_relay_path(path: &str) -> Option<String> {
    let segments: Vec<&str> = path.split('/').collect();
    let peer_path = crate::cluster::http::peer_path(&segments).ok()?;
    let sent = peer_path.strip_prefix('/')?;
    if sent != path {
        return None;
    }
    (is_app_stream_path(sent, "port-forward") || is_app_stream_path(sent, "exec"))
        .then_some(peer_path)
}

/// `v1/ws/{route}/{app}/{namespace}` and nothing longer: a port-forward
/// tunnel (#2111) or an exec session (#710).
fn is_app_stream_path(path: &str, route: &str) -> bool {
    let mut segments = path.split('/');
    segments.next() == Some("v1")
        && segments.next() == Some("ws")
        && segments.next() == Some(route)
        && segments.next().is_some_and(|app| !app.is_empty())
        && segments
            .next()
            .is_some_and(|namespace| !namespace.is_empty())
        && segments.next().is_none()
}

/// Relay the WebSocket handshake in `request` to `node`, and splice the two
/// connections once it accepts. A refusal (`401`, `403`, `404`, `410`,
/// `502`) comes back as the target answered it.
pub(super) async fn relay_upgrade(
    state: &ApiState,
    known: Option<&KnownMembers>,
    node: &str,
    path: &str,
    mut request: axum::extract::Request,
) -> Response {
    let Some(peer_path) = streaming_relay_path(path) else {
        return (
            StatusCode::NOT_FOUND,
            format!("the node relay does not stream /{}", path.escape_debug()),
        )
            .into_response();
    };
    let mut url = match known_node_api_url(state, known, node, &peer_path).await {
        Ok(url) => url,
        Err(response) => return response,
    };
    if let Some(query) = request.uri().query() {
        url.push('?');
        url.push_str(query);
    }
    let client_upgrade = hyper::upgrade::on(&mut request);
    let headers = request.headers();
    let mut outbound = state
        .cluster_http
        .client()
        .get(url)
        .header(axum::http::header::CONNECTION.as_str(), "Upgrade")
        .header(axum::http::header::UPGRADE.as_str(), "websocket");
    for name in &HANDSHAKE_HEADERS {
        if let Some(value) = headers.get(name) {
            outbound = outbound.header(name.as_str(), value.as_bytes());
        }
    }
    let outbound = copy_forwarded_auth(outbound, headers);
    let answer = match tokio::time::timeout(HANDSHAKE_TIMEOUT, outbound.send()).await {
        Ok(Ok(answer)) => answer,
        Ok(Err(error)) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("node {node} did not answer: {error}"),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::GATEWAY_TIMEOUT,
                format!(
                    "node {node} did not answer within {}s",
                    HANDSHAKE_TIMEOUT.as_secs()
                ),
            )
                .into_response();
        }
    };
    if answer.status() != reqwest::StatusCode::SWITCHING_PROTOCOLS {
        return relay_refusal(answer, node).await;
    }
    let mut accepted = Response::builder().status(StatusCode::SWITCHING_PROTOCOLS);
    for name in &ACCEPT_HEADERS {
        if let Some(value) = answer.headers().get(name.as_str()) {
            accepted = accepted.header(name, value.as_bytes());
        }
    }
    let Ok(accepted) = accepted.body(axum::body::Body::empty()) else {
        return (
            StatusCode::BAD_GATEWAY,
            format!("node {node} accepted with headers the relay can't repeat"),
        )
            .into_response();
    };
    let mut peer = match answer.upgrade().await {
        Ok(peer) => peer,
        Err(error) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("node {node} broke off the handshake: {error}"),
            )
                .into_response();
        }
    };
    // The splice lives exactly as long as the two connections: when either
    // side closes, the copy ends and both are dropped.
    tokio::spawn(async move {
        let Ok(client) = client_upgrade.await else {
            return;
        };
        let mut client = hyper_util::rt::TokioIo::new(client);
        let _ = tokio::io::copy_bidirectional(&mut client, &mut peer).await;
    });
    accepted
}

/// Pass back the target's refusal of a handshake, body bounded.
async fn relay_refusal(answer: reqwest::Response, node: &str) -> Response {
    let status = StatusCode::from_u16(answer.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = answer
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| axum::http::HeaderValue::from_bytes(value.as_bytes()).ok());
    let mut body = Vec::new();
    let mut stream = answer.bytes_stream();
    let read = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        while let Some(Ok(chunk)) = stream.next().await {
            let room = MAX_REFUSAL_BYTES.saturating_sub(body.len());
            body.extend_from_slice(&chunk[..chunk.len().min(room)]);
            if body.len() >= MAX_REFUSAL_BYTES {
                break;
            }
        }
    })
    .await;
    if read.is_err() && body.is_empty() {
        return (
            StatusCode::GATEWAY_TIMEOUT,
            format!("node {node} refused the stream but never said why"),
        )
            .into_response();
    }
    let mut response = (status, body).into_response();
    if let Some(content_type) = content_type {
        response
            .headers_mut()
            .insert(axum::http::header::CONTENT_TYPE, content_type);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_port_forward_tunnel_or_an_exec_session_is_streamed() {
        assert_eq!(
            streaming_relay_path("v1/ws/port-forward/web/default").as_deref(),
            Some("/v1/ws/port-forward/web/default")
        );
        assert_eq!(
            streaming_relay_path("v1/ws/exec/web/default").as_deref(),
            Some("/v1/ws/exec/web/default")
        );
        for path in [
            "v1/ws/logs/web/default",
            "v1/ws/events",
            "v1/exec/web/default",
            "v1/ws/port-forward/web",
            "v1/ws/port-forward/web/default/extra",
            "v1/ws/port-forward//default",
            "v1/ws/port-forward/../apply",
            "v1/ws/port-forward/web/..",
            "v1/ws/port-forward/%2e%2e/default",
            "v1/ws/port-forward/web/de%2Ffault",
            "v1/ws/exec/web",
            "v1/ws/exec/web/default/extra",
            "v1/ws/exec/../apply",
        ] {
            assert_eq!(streaming_relay_path(path), None, "streamed /{path}");
        }
    }
}
