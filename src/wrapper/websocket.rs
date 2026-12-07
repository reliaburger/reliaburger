//! WebSocket upgrade detection and proxying.
//!
//! Detects HTTP upgrade requests for WebSocket, forwards the upgrade
//! handshake to the backend, and if the backend responds with 101,
//! switches to raw bidirectional TCP proxying. Wrapper does not
//! inspect or modify WebSocket frames — it operates as a transparent
//! TCP proxy after the upgrade.

use std::net::SocketAddr;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Cap on the backend's handshake response head we buffer before giving up.
const MAX_HANDSHAKE_HEAD: usize = 16 * 1024;

/// Most of a refused upgrade's body we relay to the client (#2470).
const MAX_REFUSAL_BODY: usize = 64 * 1024;

/// Deadline for the backend WebSocket handshake (connect + request + response
/// head). Bounds a backend that accepts TCP but never completes the handshake,
/// so it can't pin the handler, its permit, and the drain guard forever (M16).
const WS_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long a drained WebSocket's client gets to take its Close frame
/// before the connection is dropped anyway.
const CLOSE_FRAME_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// Check whether a request is a WebSocket upgrade.
///
/// A valid WebSocket upgrade has both `Connection: Upgrade` (or
/// containing "upgrade" as a token) and `Upgrade: websocket`.
pub fn is_websocket_upgrade(req: &Request<Body>) -> bool {
    let has_upgrade_connection = req
        .headers()
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_lowercase().contains("upgrade"));

    let has_websocket_upgrade = req
        .headers()
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));

    has_upgrade_connection && has_websocket_upgrade
}

/// Handle a WebSocket upgrade by connecting to the backend, relaying the
/// handshake, and then transparently proxying bytes in both directions.
///
/// Forwards the backend's own `101` response (including its
/// `Sec-WebSocket-Accept` header) to the client, then splices the client's
/// upgraded connection to the backend socket with
/// [`tokio::io::copy_bidirectional`]. A backend that answers with a final
/// status other than 101 has its answer relayed, body bounded (#2470).
/// Returns `502 Bad Gateway` if the connection fails, the handshake times
/// out, or the answer isn't a well-formed HTTP head.
///
/// `permit` is the proxy's connection permit and `drain_guard` the optional
/// drain accounting guard. Both are `Box<dyn Any>` so the WebSocket module
/// doesn't depend on the proxy's private types. They move into the splice
/// task and are dropped only when the splice ends, so the permit is held for
/// the live connection (not released at the 101) and a draining backend
/// isn't reported done while a WebSocket is still open (ING2/ING4).
pub async fn handle_websocket_upgrade(
    mut req: Request<Body>,
    backend: SocketAddr,
    view: &super::proxy::ClientView,
    permit: tokio::sync::OwnedSemaphorePermit,
    drain_guard: Option<Box<dyn std::any::Any + Send>>,
    terminate: Vec<tokio_util::sync::CancellationToken>,
) -> Response {
    // Capture the client-side upgrade future before consuming the request.
    // It resolves to the raw client stream once our 101 is written.
    let client_upgrade = hyper::upgrade::on(&mut req);

    // Bound the whole backend handshake (connect + request write + response
    // head) with a deadline (M16): a backend that accepts the TCP connection
    // but never completes the WebSocket handshake would otherwise pin this
    // handler, its connection permit, and the drain guard indefinitely — the
    // 30s reqwest timeout only covers the non-WS path.
    let upgrade_request = build_upgrade_request(&req, view);
    let started = tokio::time::Instant::now();
    let handshake = tokio::time::timeout(WS_HANDSHAKE_TIMEOUT, async {
        let mut backend_stream = TcpStream::connect(backend).await.ok()?;
        backend_stream
            .write_all(upgrade_request.as_bytes())
            .await
            .ok()?;
        // `leftover` is any payload the backend sent past the head — it must be
        // forwarded to the client before the bidirectional splice begins.
        let (head, leftover) = read_http_head(&mut backend_stream).await?;
        Some((backend_stream, head, leftover))
    });
    let handshake_result = tokio::select! {
        biased;
        _ = super::draining::wait_for_termination(&terminate) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        result = handshake => result,
    };
    let (mut backend_stream, head, leftover) = match handshake_result {
        Ok(Some(triple)) => triple,
        // Timed out, or connect/write/read failed.
        _ => return StatusCode::BAD_GATEWAY.into_response(),
    };

    let Some(handshake) = parse_handshake(&head) else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    if handshake.status != StatusCode::SWITCHING_PROTOCOLS {
        // A backend that refuses the upgrade (401, 403, 429, a redirect to
        // a login page) made an application decision: relay it, so the
        // client doesn't retry what looks like a gateway fault (#2470). An
        // informational status other than 101 is a broken handshake.
        if handshake.status.is_informational() {
            return StatusCode::BAD_GATEWAY.into_response();
        }
        let deadline = started + WS_HANDSHAKE_TIMEOUT;
        return relay_refusal(handshake, leftover, backend_stream, deadline).await;
    }

    // Rebuild the backend's 101 for the client, carrying its handshake
    // headers (crucially `Sec-WebSocket-Accept`) so the client accepts.
    let mut builder = Response::builder().status(StatusCode::SWITCHING_PROTOCOLS);
    for (name, value) in &handshake.headers {
        builder = builder.header(name, value);
    }
    let response = match builder.body(Body::empty()) {
        Ok(r) => r,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    // Once the client connection upgrades, splice it to the backend. The
    // permit and drain guard are captured here and dropped when this task
    // ends, i.e. when the WebSocket actually closes (ING2/ING4).
    tokio::spawn(async move {
        // Bind the guards so they live for the whole splice, then release.
        let _permit = permit;
        let _drain_guard = drain_guard;
        let upgraded = tokio::select! {
            biased;
            _ = super::draining::wait_for_termination(&terminate) => return,
            upgraded = client_upgrade => match upgraded {
                Ok(upgraded) => upgraded,
                Err(_) => return,
            },
        };
        let mut client_io = TokioIo::new(upgraded);
        if !leftover.is_empty() && client_io.write_all(&leftover).await.is_err() {
            return;
        }
        // Decide first, act after: the copy borrows both streams, and the
        // borrow has to end before the Close frame can be written.
        let terminated = tokio::select! {
            biased;
            _ = super::draining::wait_for_termination(&terminate) => true,
            _ = tokio::io::copy_bidirectional(&mut client_io, &mut backend_stream) => false,
        };
        if terminated {
            // F08: a drain deadline ends the connection, or for a backend
            // another node runs, its withdrawal here (#2712). Tell the client
            // why: Close with 1001 Going Away, so it reconnects rather than
            // reporting an error. The splice copies bytes, not frames, so if
            // the deadline fell in the middle of a backend frame the client
            // sees a protocol error instead. Either way it's bounded.
            let close = build_close_frame(1001);
            let _ = tokio::time::timeout(CLOSE_FRAME_TIMEOUT, async {
                client_io.write_all(&close).await?;
                client_io.shutdown().await
            })
            .await;
        }
    });

    response
}

/// The parsed backend handshake response.
struct Handshake {
    status: StatusCode,
    headers: Vec<(String, String)>,
}

/// Turn a backend's refusal of an upgrade into the client's response: its
/// status and end-to-end headers, and its body, bounded by
/// [`MAX_REFUSAL_BODY`] and by what is left of the handshake deadline. This
/// path holds a request permit and a drain count, so it must not wait long.
///
/// The body is the `Content-Length` bytes the backend declared, or what it
/// sends before closing. A chunked body isn't decoded: the client gets the
/// status and headers with an empty body.
async fn relay_refusal(
    handshake: Handshake,
    leftover: Vec<u8>,
    mut backend_stream: TcpStream,
    deadline: tokio::time::Instant,
) -> Response {
    let header = |name: &str| {
        handshake
            .headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    };
    let chunked = header("transfer-encoding").is_some();
    let declared = header("content-length").and_then(|value| value.parse::<usize>().ok());
    let want = declared.unwrap_or(MAX_REFUSAL_BODY).min(MAX_REFUSAL_BODY);
    let mut body = leftover;
    if chunked {
        body.clear();
    } else {
        let mut chunk = [0u8; 4096];
        while body.len() < want {
            match tokio::time::timeout_at(deadline, backend_stream.read(&mut chunk)).await {
                Ok(Ok(n)) if n > 0 => body.extend_from_slice(&chunk[..n]),
                _ => break,
            }
        }
        body.truncate(want);
    }

    let mut connection_tokens = std::collections::HashSet::new();
    if let Some(value) = header("connection") {
        for token in value.split(',') {
            connection_tokens.insert(token.trim().to_ascii_lowercase());
        }
    }
    let mut builder = Response::builder().status(handshake.status);
    for (name, value) in &handshake.headers {
        let lower = name.to_ascii_lowercase();
        if super::proxy::is_hop_by_hop(&lower)
            || connection_tokens.contains(&lower)
            || lower == "content-length"
        {
            continue;
        }
        builder = builder.header(name, value);
    }
    builder
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
}

/// Parse a raw HTTP/1.1 response head into its status and headers.
///
/// `None` when the status line has no three-digit status code.
fn parse_handshake(head: &str) -> Option<Handshake> {
    let mut lines = head.split("\r\n");
    let status_line = lines.next()?;
    let code = status_line
        .strip_prefix("HTTP/1.")?
        .split(' ')
        .nth(1)
        .filter(|code| code.len() == 3)?;
    let status = StatusCode::from_u16(code.parse().ok()?).ok()?;

    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':')?;
        headers.push((name.trim().to_string(), value.trim().to_string()));
    }
    Some(Handshake { status, headers })
}

/// Read from `stream` until the end of the HTTP head (`\r\n\r\n`).
///
/// Returns the head as a string and any bytes read past it, or `None` on I/O
/// error, EOF before the head completes, or an oversized head.
async fn read_http_head(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None; // EOF before the head completed
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_head_end(&buf) {
            let head = String::from_utf8_lossy(&buf[..pos]).into_owned();
            let leftover = buf[pos + 4..].to_vec();
            return Some((head, leftover));
        }
        if buf.len() > MAX_HANDSHAKE_HEAD {
            return None;
        }
    }
}

/// Index of the `\r\n\r\n` that terminates an HTTP head, if present.
fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Build a raw HTTP/1.1 upgrade request string to send to the backend.
///
/// Like the non-WS forward path, the client's own `X-Forwarded-*`/`Forwarded`
/// headers are dropped and replaced with the proxy's own view (ING5/M9): a
/// client opening a WebSocket must not be able to spoof `X-Forwarded-For` and
/// lie to a backend that trusts it for rate-limiting or IP allow-listing.
/// `Host` is the one the client sent, not the backend's address (#2404).
fn build_upgrade_request(req: &Request<Body>, view: &super::proxy::ClientView) -> String {
    let remote = view.address;
    let method = req.method().as_str();
    let path = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");

    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {}\r\n", view.host);

    // Hop-by-hop headers and the ones the client's `Connection` names belong
    // to the client's leg, as on the plain HTTP path: `Proxy-Authorization`
    // is the proxy's credential, not the backend's (#2046). This leg's own
    // `Connection` and `Upgrade` are set explicitly below.
    let connection_tokens = super::proxy::connection_tokens(req.headers());
    for (name, value) in req.headers() {
        if name == header::HOST {
            continue; // Already set above
        }
        if super::proxy::is_hop_by_hop(name.as_str()) || connection_tokens.contains(name.as_str()) {
            continue;
        }
        if super::proxy::is_forwarded_header(name.as_str())
            || name.as_str().eq_ignore_ascii_case("x-real-ip")
            || name.as_str().eq_ignore_ascii_case("x-request-id")
        {
            continue; // Replaced with the proxy's own view below.
        }
        let Ok(v) = value.to_str() else {
            continue;
        };
        if name == header::COOKIE {
            // The node's dashboard session is never the backend's.
            if let Some(kept) = super::proxy::without_session_cookie(v) {
                request.push_str(&format!("cookie: {kept}\r\n"));
            }
            continue;
        }
        request.push_str(&format!("{}: {v}\r\n", name.as_str()));
    }
    // `is_websocket_upgrade` admitted the request, so it names a protocol.
    let upgrade = req
        .headers()
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("websocket");
    request.push_str(&format!("connection: upgrade\r\nupgrade: {upgrade}\r\n"));
    for (name, value) in super::proxy::forwarded_headers(view) {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    // The same proxy-owned headers as a plain request (F08): the client's
    // address as the proxy saw it, and the client's request id or a new one.
    let request_id = req
        .headers()
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map_or_else(super::proxy::generate_request_id, str::to_string);
    request.push_str(&format!("x-real-ip: {}\r\n", remote.ip()));
    request.push_str(&format!("x-request-id: {request_id}\r\n"));
    request.push_str("\r\n");
    request
}

/// Construct a WebSocket Close frame.
///
/// The frame format is:
/// - 1 byte: 0x88 (FIN + opcode 8 = Close)
/// - 1 byte: payload length (2 for just the status code)
/// - 2 bytes: status code in network byte order
///
/// Status 1001 = "Going Away" (used during connection draining).
pub fn build_close_frame(status: u16) -> Vec<u8> {
    vec![
        0x88,                  // FIN + opcode Close
        0x02,                  // payload length = 2
        (status >> 8) as u8,   // status high byte
        (status & 0xFF) as u8, // status low byte
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The proxy's view of a client at `remote` that asked for `app.example`.
    fn view(remote: SocketAddr, over_tls: bool) -> super::super::proxy::ClientView {
        super::super::proxy::ClientView {
            address: remote,
            over_tls,
            host: "app.example".to_string(),
            port: if over_tls { 443 } else { 80 },
        }
    }

    fn make_ws_request() -> Request<Body> {
        Request::builder()
            .uri("/ws")
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "websocket")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
            .header("Sec-WebSocket-Version", "13")
            .body(Body::empty())
            .unwrap()
    }

    #[test]
    fn is_websocket_upgrade_detects_headers() {
        let req = make_ws_request();
        assert!(is_websocket_upgrade(&req));
    }

    #[test]
    fn rejects_missing_upgrade_header() {
        let req = Request::builder()
            .uri("/ws")
            .header(header::CONNECTION, "keep-alive")
            .body(Body::empty())
            .unwrap();
        assert!(!is_websocket_upgrade(&req));
    }

    #[test]
    fn rejects_missing_connection_upgrade() {
        let req = Request::builder()
            .uri("/ws")
            .header(header::UPGRADE, "websocket")
            .body(Body::empty())
            .unwrap();
        assert!(!is_websocket_upgrade(&req));
    }

    #[test]
    fn detects_case_insensitive_websocket() {
        let req = Request::builder()
            .uri("/ws")
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, "WebSocket")
            .body(Body::empty())
            .unwrap();
        assert!(is_websocket_upgrade(&req));
    }

    #[test]
    fn detects_connection_with_multiple_values() {
        // Connection header can contain multiple tokens
        let req = Request::builder()
            .uri("/ws")
            .header(header::CONNECTION, "keep-alive, Upgrade")
            .header(header::UPGRADE, "websocket")
            .body(Body::empty())
            .unwrap();
        assert!(is_websocket_upgrade(&req));
    }

    /// #2470: the parsed handshake keeps the backend's status, so a refusal
    /// can be relayed rather than turned into 502.
    #[test]
    fn parse_handshake_reports_the_backends_status() {
        let refused = parse_handshake("HTTP/1.1 403 Forbidden\r\nX-Reason: no\r\n\r\n").unwrap();
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        assert_eq!(
            refused.headers,
            vec![("X-Reason".to_string(), "no".to_string())]
        );
        let switching = parse_handshake("HTTP/1.1 101 Switching Protocols\r\n\r\n").unwrap();
        assert_eq!(switching.status, StatusCode::SWITCHING_PROTOCOLS);
        assert!(parse_handshake("HTTP/1.1 abc Nope\r\n\r\n").is_none());
        assert!(parse_handshake("garbage\r\n\r\n").is_none());
    }

    #[test]
    fn close_frame_construction() {
        let frame = build_close_frame(1001);
        assert_eq!(frame.len(), 4);
        assert_eq!(frame[0], 0x88); // FIN + Close opcode
        assert_eq!(frame[1], 0x02); // payload length
        // 1001 = 0x03E9
        assert_eq!(frame[2], 0x03); // high byte
        assert_eq!(frame[3], 0xE9); // low byte
    }

    #[test]
    fn close_frame_going_away() {
        let frame = build_close_frame(1001);
        let status = u16::from_be_bytes([frame[2], frame[3]]);
        assert_eq!(status, 1001);
    }

    #[test]
    fn build_upgrade_request_format() {
        let req = make_ws_request();
        let remote: SocketAddr = "203.0.113.7:5000".parse().unwrap();
        let raw = build_upgrade_request(&req, &view(remote, false));

        assert!(raw.starts_with("GET /ws HTTP/1.1\r\n"));
        assert!(raw.contains("Host: app.example\r\n"));
        assert!(!raw.contains("10.0.2.2"));
        assert!(raw.contains("upgrade: websocket\r\n"));
        assert!(raw.contains("sec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\n"));
        assert!(raw.ends_with("\r\n\r\n"));
    }

    /// The upgrade drops what the plain HTTP path drops: the hop-by-hop
    /// set, the proxy's own credentials, and every header the client's
    /// `Connection` names. It keeps one `Connection: upgrade` and the
    /// client's `Upgrade` (#2046).
    #[test]
    fn build_upgrade_request_strips_hop_by_hop_headers_and_proxy_credentials() {
        let req = Request::builder()
            .uri("/ws")
            .header(header::CONNECTION, "keep-alive, Upgrade, X-Leg-Secret")
            .header(header::UPGRADE, "websocket")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
            .header("Proxy-Authorization", "Basic cHJveHk6c2VjcmV0")
            .header("Keep-Alive", "timeout=5")
            .header("TE", "trailers")
            .header("Trailer", "Expires")
            .header("Transfer-Encoding", "chunked")
            .header("X-Leg-Secret", "for-the-proxy")
            .header("X-End-To-End", "kept")
            .body(Body::empty())
            .unwrap();
        let remote: SocketAddr = "203.0.113.7:5000".parse().unwrap();
        let raw = build_upgrade_request(&req, &view(remote, false)).to_lowercase();

        for dropped in [
            "\r\nproxy-authorization:",
            "\r\nkeep-alive:",
            "\r\nte:",
            "\r\ntrailer:",
            "\r\ntransfer-encoding:",
            "\r\nx-leg-secret:",
            "cHJveHk6c2VjcmV0",
        ] {
            assert!(
                !raw.contains(&dropped.to_lowercase()),
                "{dropped} reached the backend: {raw}"
            );
        }
        assert_eq!(raw.matches("connection:").count(), 1, "{raw}");
        assert!(raw.contains("connection: upgrade\r\n"), "{raw}");
        assert_eq!(raw.matches("upgrade: websocket\r\n").count(), 1, "{raw}");
        assert!(raw.contains("x-end-to-end: kept\r\n"), "{raw}");
        assert!(raw.contains("sec-websocket-key: dghlihnhbxbszsbub25jzq==\r\n"));
    }

    /// M9: a WebSocket client cannot spoof `X-Forwarded-For`. The client's
    /// forwarded headers are dropped and the proxy sets its own from the real
    /// peer address, exactly like the non-WS forward path.
    #[test]
    fn build_upgrade_request_strips_client_forwarded_headers() {
        let req = Request::builder()
            .uri("/ws")
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "websocket")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
            .header("X-Forwarded-For", "1.2.3.4")
            .header("X-Forwarded-Proto", "https")
            .header("Forwarded", "for=1.2.3.4")
            .body(Body::empty())
            .unwrap();
        let remote: SocketAddr = "203.0.113.7:5000".parse().unwrap();
        let raw = build_upgrade_request(&req, &view(remote, true)).to_lowercase();

        // The spoofed client value is gone; the proxy's real view is present.
        assert!(
            !raw.contains("1.2.3.4"),
            "client XFF must be stripped: {raw}"
        );
        assert!(raw.contains("x-forwarded-for: 203.0.113.7\r\n"));
        assert!(raw.contains("x-forwarded-proto: https\r\n"));
        // Exactly one x-forwarded-for line (no duplicate from the client).
        assert_eq!(raw.matches("x-forwarded-for:").count(), 1);
    }

    /// #2404: the upgrade carries the host the client asked for, as `Host`
    /// and `X-Forwarded-Host`, and never the client's own forwarded host.
    #[test]
    fn build_upgrade_request_keeps_the_clients_host() {
        let req = Request::builder()
            .uri("/ws")
            .header(header::HOST, "app.example")
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "websocket")
            .header("X-Forwarded-Host", "evil.example")
            .header("X-Forwarded-Port", "1")
            .body(Body::empty())
            .unwrap();
        let remote: SocketAddr = "203.0.113.7:5000".parse().unwrap();
        let raw = build_upgrade_request(&req, &view(remote, false));

        assert!(raw.contains("Host: app.example\r\n"), "{raw}");
        assert_eq!(raw.to_lowercase().matches("\r\nhost:").count(), 1, "{raw}");
        assert!(!raw.contains("evil.example"), "{raw}");
        assert!(raw.contains("x-forwarded-host: app.example\r\n"), "{raw}");
        assert!(raw.contains("x-forwarded-port: 80\r\n"), "{raw}");
        assert_eq!(raw.matches("x-forwarded-port:").count(), 1, "{raw}");
    }

    /// F08: the upgrade carries the same proxy-owned headers as a plain
    /// request. `X-Real-IP` is the proxy's view of the client, never the
    /// client's own claim, and a request id is minted when the client sent
    /// none, so a backend can correlate the connection across the hop.
    #[test]
    fn build_upgrade_request_sets_real_ip_and_mints_a_request_id() {
        let req = Request::builder()
            .uri("/ws")
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "websocket")
            .header("X-Real-IP", "1.2.3.4")
            .body(Body::empty())
            .unwrap();
        let remote: SocketAddr = "203.0.113.7:5000".parse().unwrap();
        let raw = build_upgrade_request(&req, &view(remote, false)).to_lowercase();

        assert!(!raw.contains("1.2.3.4"), "client x-real-ip leaked: {raw}");
        assert!(raw.contains("x-real-ip: 203.0.113.7\r\n"), "{raw}");
        assert_eq!(raw.matches("x-real-ip:").count(), 1);
        let ids: Vec<&str> = raw
            .lines()
            .filter_map(|line| line.strip_prefix("x-request-id: "))
            .collect();
        assert_eq!(ids.len(), 1, "{raw}");
        assert_eq!(ids[0].len(), 32, "{raw}");
        assert!(ids[0].chars().all(|c| c.is_ascii_hexdigit()), "{raw}");
    }

    #[test]
    fn build_upgrade_request_keeps_a_client_request_id() {
        let req = Request::builder()
            .uri("/ws")
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "websocket")
            .header("X-Request-ID", "client-supplied-id-123")
            .body(Body::empty())
            .unwrap();
        let remote: SocketAddr = "203.0.113.7:5000".parse().unwrap();
        let raw = build_upgrade_request(&req, &view(remote, false)).to_lowercase();
        assert!(
            raw.contains("x-request-id: client-supplied-id-123\r\n"),
            "{raw}"
        );
        assert_eq!(raw.matches("x-request-id:").count(), 1, "{raw}");
    }

    #[test]
    fn build_upgrade_request_never_forwards_the_dashboard_session_cookie() {
        let req = Request::builder()
            .uri("/ws")
            .header(header::UPGRADE, "websocket")
            .header(header::COOKIE, "rb_session=abc123; theme=dark")
            .body(Body::empty())
            .unwrap();
        let remote: SocketAddr = "203.0.113.7:5000".parse().unwrap();
        let raw = build_upgrade_request(&req, &view(remote, false));
        assert!(!raw.contains("rb_session"), "{raw}");
        assert!(raw.contains("cookie: theme=dark\r\n"), "{raw}");
    }
}
