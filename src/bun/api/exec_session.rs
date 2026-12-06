//! `GET /v1/ws/exec/{app}/{namespace}`: a streaming exec over a WebSocket
//! (#710). The wire protocol is in [`crate::bun::exec_wire`].
//!
//! The handler checks everything a one-shot exec checks (the deployer role,
//! the token's scope and the `exec` permission) and starts the command
//! *before* it upgrades, so a refusal or an unknown app is an ordinary HTTP
//! answer. Once upgraded, one task copies between the socket and the
//! session until the command exits, the client goes, the session sits
//! idle for [`IDLE_TIMEOUT`], or the token that opened it ends. Whichever
//! comes first drops the session, and dropping it kills the command.

use super::*;

use crate::bun::exec_wire::{
    self, ClientControl, STDERR, STDIN, STDOUT, ServerControl, SessionParameters,
};
use crate::grill::exec_stream::{ExecEvent, ExecSession, OutputStream};

/// How long a session may go with no input and no output before the node
/// closes it.
pub(super) const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Most streaming exec sessions one node runs at once.
pub(crate) const MAX_EXEC_SESSIONS: usize = 16;

/// How one session ended, for its audit record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SessionEnd {
    /// The command exited with this code, or was killed by a signal.
    Exited(Option<i32>),
    /// The client closed the socket or went away.
    ClientGone,
    /// No input or output for [`IDLE_TIMEOUT`].
    Idle,
    /// The token that opened the session was revoked or expired.
    CredentialEnded,
    /// The runtime lost the command, or the client broke the protocol.
    Failed(String),
}

impl SessionEnd {
    fn detail(&self) -> String {
        match self {
            SessionEnd::Exited(Some(code)) => format!("exited with code {code}"),
            SessionEnd::Exited(None) => "killed by a signal".to_string(),
            SessionEnd::ClientGone => "client disconnected".to_string(),
            SessionEnd::Idle => format!("idle for {} minutes", IDLE_TIMEOUT.as_secs() / 60),
            SessionEnd::CredentialEnded => "token revoked or expired".to_string(),
            SessionEnd::Failed(reason) => format!("failed: {reason}"),
        }
    }
}

/// Upgrade an authorised request to a streaming exec session.
pub(super) async fn ws_exec_handler(
    watch: Option<axum::Extension<crate::sesame::auth::CredentialWatch>>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Path((app, namespace)): Path<(String, String)>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    upgrade: WebSocketUpgrade,
) -> Response {
    // Exactly the checks of a one-shot exec: a session can do anything a
    // command can, for as long as it lasts.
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
    let parameters = match SessionParameters::from_query(query.as_deref()) {
        Ok(parameters) => parameters,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": error.to_string() })),
            )
                .into_response();
        }
    };
    let Ok(permit) = state.exec_sessions.clone().try_acquire_owned() else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({
                "error": format!(
                    "this node already runs {MAX_EXEC_SESSIONS} exec sessions; \
                     end one and try again"
                )
            })),
        )
            .into_response();
    };
    let request = crate::grill::exec_stream::AttachRequest {
        command: parameters.command.clone(),
        terminal: parameters.terminal,
        stdin: parameters.stdin || parameters.terminal.is_some(),
    };
    let attached = match ask_agent(&state.cmd_tx, |response| AgentCommand::Attach {
        app_name: app.clone(),
        namespace: namespace.clone(),
        instance: parameters.instance.clone(),
        request,
        response,
    })
    .await
    {
        Ok(Ok(attached)) => attached,
        Ok(Err(error)) => return apps::exec_error_response(&error),
        Err(response) => return response,
    };
    let audit = SessionAudit {
        state: state.clone(),
        auth: auth.as_deref().cloned(),
        source_address: crate::bun::audit::caller_address(),
        app,
        namespace,
        instance: attached.instance.0.clone(),
        command: parameters.command,
        terminal: parameters.terminal.is_some(),
        started: std::time::Instant::now(),
    };
    audit.record_start().await;
    let failed_audit = audit.clone();
    let node = local_node_name(&state);
    upgrade
        .on_failed_upgrade(move |error| {
            // The session dropped with the upgrade; say so in the log.
            tokio::spawn(async move {
                failed_audit
                    .record_end(&SessionEnd::Failed(format!("upgrade failed: {error}")))
                    .await;
            });
        })
        .on_upgrade(move |socket| async move {
            let started = ServerControl::Started {
                instance: audit.instance.clone(),
                node,
            };
            let end = run_session(
                socket,
                attached.session,
                started,
                watch.map(|extension| extension.0),
                IDLE_TIMEOUT,
            )
            .await;
            audit.record_end(&end).await;
            drop(permit);
        })
        .into_response()
}

/// What a session's two audit records say about it (#685): who, where,
/// what command. Never the stream contents.
#[derive(Clone)]
struct SessionAudit {
    state: ApiState,
    auth: Option<crate::sesame::auth::AuthContext>,
    source_address: Option<std::net::SocketAddr>,
    app: String,
    namespace: String,
    instance: String,
    command: Vec<String>,
    terminal: bool,
    started: std::time::Instant,
}

impl SessionAudit {
    fn details(&self) -> std::collections::BTreeMap<String, String> {
        let (_, token_name) = audit_principal(self.auth.as_ref());
        std::collections::BTreeMap::from([
            ("token_name".to_string(), token_name),
            ("instance".to_string(), self.instance.clone()),
            (
                "command".to_string(),
                serde_json::to_string(&self.command).unwrap_or_default(),
            ),
            ("tty".to_string(), self.terminal.to_string()),
        ])
    }

    async fn record(
        &self,
        action: &str,
        details: std::collections::BTreeMap<String, String>,
        message: String,
    ) {
        let (principal, _) = audit_principal(self.auth.as_ref());
        write_audit(
            &self.state,
            crate::bun::events::AuditEvent {
                timestamp: unix_now_seconds(),
                kind: crate::bun::events::EventKind::Operation,
                severity: crate::bun::events::EventSeverity::Info,
                action: action.to_string(),
                principal,
                principal_kind: audit_principal_kind(self.auth.as_ref()),
                app: Some(self.app.clone()),
                namespace: Some(self.namespace.clone()),
                node: Some(local_node_name(&self.state)),
                source_address: self.source_address,
                details,
                message,
            },
        )
        .await;
    }

    async fn record_start(&self) {
        let (_, token_name) = audit_principal(self.auth.as_ref());
        let message = format!(
            "exec session started in {} ({}/{}) by {token_name}",
            self.instance, self.namespace, self.app
        );
        self.record("app.exec_session_started", self.details(), message)
            .await;
    }

    async fn record_end(&self, end: &SessionEnd) {
        let mut details = self.details();
        details.insert("outcome".to_string(), end.detail());
        details.insert(
            "duration_seconds".to_string(),
            self.started.elapsed().as_secs().to_string(),
        );
        if let SessionEnd::Exited(Some(code)) = end {
            details.insert("exit_code".to_string(), code.to_string());
        }
        let message = format!(
            "exec session in {} ({}/{}) ended: {}",
            self.instance,
            self.namespace,
            self.app,
            end.detail()
        );
        self.record("app.exec_session_ended", details, message)
            .await;
    }
}

/// Copy between `socket` and `session` until the session ends, and say
/// how. Dropping `session` on return kills the command if it still runs.
pub(super) async fn run_session(
    mut socket: WebSocket,
    session: ExecSession,
    started: ServerControl,
    watch: Option<crate::sesame::auth::CredentialWatch>,
    idle_timeout: std::time::Duration,
) -> SessionEnd {
    let ExecSession {
        mut stdin,
        resize,
        mut events,
        guard,
    } = session;
    let terminal = resize.is_some();
    if send_control(&mut socket, &started).await.is_err() {
        return SessionEnd::ClientGone;
    }
    let credential_ended = crate::sesame::auth::credential_ended(watch);
    tokio::pin!(credential_ended);
    let idle = tokio::time::sleep(idle_timeout);
    tokio::pin!(idle);
    // Stdin the client sent that the command hasn't taken yet. While it
    // waits, the socket isn't read: the client's input backs up to it,
    // and the command's output keeps flowing the other way.
    let mut pending: Option<Vec<u8>> = None;
    let end = loop {
        // A clone for this turn's reservation, so the branches below can
        // still drop `stdin` itself.
        let reserving = stdin.clone().filter(|_| pending.is_some());
        tokio::select! {
            () = &mut credential_ended => {
                break SessionEnd::CredentialEnded;
            }
            () = &mut idle => break SessionEnd::Idle,
            event = events.recv() => {
                idle.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
                match event {
                    Some(ExecEvent::Output { stream, bytes }) => {
                        let stream = match stream {
                            OutputStream::Stdout => STDOUT,
                            OutputStream::Stderr => STDERR,
                        };
                        let message = Message::Binary(exec_wire::data_message(stream, &bytes).into());
                        if socket.send(message).await.is_err() {
                            break SessionEnd::ClientGone;
                        }
                    }
                    Some(ExecEvent::Exit(exit)) => break SessionEnd::Exited(exit.code),
                    Some(ExecEvent::Failed(reason)) => break SessionEnd::Failed(reason),
                    None => break SessionEnd::Failed("the session ended without an exit".into()),
                }
            }
            permit = async move {
                match reserving {
                    Some(sender) => sender.reserve_owned().await.ok(),
                    None => None,
                }
            }, if pending.is_some() => {
                match (permit, pending.take()) {
                    (Some(permit), Some(bytes)) => {
                        permit.send(bytes);
                    }
                    // The command closed its stdin; what's left has nowhere to go.
                    _ => stdin = None,
                }
            }
            message = socket.recv(), if pending.is_none() => {
                idle.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
                let Some(Ok(message)) = message else { break SessionEnd::ClientGone };
                match message {
                    Message::Binary(bytes) => match exec_wire::split_data(&bytes) {
                        Some((STDIN, data)) if !data.is_empty() && stdin.is_some() => {
                            pending = Some(data.to_vec());
                        }
                        Some((STDIN, _)) => {}
                        _ => break SessionEnd::Failed("a binary message with no stdin byte".into()),
                    },
                    Message::Text(text) => match serde_json::from_str::<ClientControl>(&text) {
                        Ok(ClientControl::Resize { rows, cols }) => {
                            if let Some(resize) = &resize {
                                // A full queue drops this size; the next one wins.
                                let _ = resize.try_send(crate::grill::exec_stream::TerminalSize { rows, cols });
                            }
                        }
                        // A terminal's end of input is its own Ctrl-D byte;
                        // closing the terminal would hang the session up.
                        Ok(ClientControl::StdinEof) if terminal => {}
                        Ok(ClientControl::StdinEof) => stdin = None,
                        Err(error) => break SessionEnd::Failed(format!("invalid control message: {error}")),
                    },
                    Message::Close(_) => break SessionEnd::ClientGone,
                    Message::Ping(_) | Message::Pong(_) => {}
                }
            }
        }
    };
    // The command dies before the client hears the session is over.
    drop(guard);
    drop(events);
    let last = match &end {
        SessionEnd::Exited(code) => Some(ServerControl::Exit { code: *code }),
        SessionEnd::ClientGone => None,
        SessionEnd::CredentialEnded => Some(ServerControl::Error {
            message: crate::sesame::auth::CREDENTIAL_ENDED_MESSAGE.to_string(),
        }),
        other => Some(ServerControl::Error {
            message: format!("exec session {}", other.detail()),
        }),
    };
    if let Some(last) = last {
        let _ = send_control(&mut socket, &last).await;
        let _ = socket.send(Message::Close(None)).await;
    }
    end
}

async fn send_control(socket: &mut WebSocket, control: &ServerControl) -> Result<(), axum::Error> {
    let text = serde_json::to_string(control).unwrap_or_default();
    socket.send(Message::Text(text.into())).await
}

/// `GET /v1/nodes/{node}/relay/v1/ws/exec/{app}/{namespace}`: open a
/// streaming exec session on another node, through this one (#710).
///
/// The relay a laptop uses to reach every node (`relish` on a host that
/// can only reach node 1) passes the WebSocket handshake through under the
/// caller's own credential, then copies bytes both ways until either side
/// closes. The target repeats every check, opens the session and audits
/// it; this node checks the same role, scope and permission first, so a
/// caller who can't exec doesn't get a connection to another node.
pub(super) async fn relay_exec_session_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    known: Option<axum::Extension<KnownMembers>>,
    Path((node, app, namespace)): Path<(String, String, String)>,
    mut request: axum::extract::Request,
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
    let Some(client_upgrade) = request
        .extensions_mut()
        .remove::<hyper::upgrade::OnUpgrade>()
    else {
        return (
            StatusCode::BAD_REQUEST,
            "an exec session is a WebSocket: send an upgrade request",
        )
            .into_response();
    };
    let peer_path = match crate::cluster::http::peer_path(&["v1", "ws", "exec", &app, &namespace]) {
        Ok(path) => path,
        Err(error) => return peer_path_refusal(&error),
    };
    let mut url = match known_node_api_url(&state, known.as_deref(), &node, &peer_path).await {
        Ok(url) => url,
        Err(response) => return response,
    };
    if let Some(query) = request.uri().query() {
        url.push('?');
        url.push_str(query);
    }
    let headers = request.headers();
    let mut upstream = state
        .cluster_http
        .client()
        .get(url)
        .header("connection", "upgrade")
        .header("upgrade", "websocket");
    // The handshake's key and version go through untouched, so the
    // target's accept answers the client's own key. Extensions don't: the
    // two ends would agree on compression this node can't see into.
    for name in ["sec-websocket-key", "sec-websocket-version"] {
        if let Some(value) = headers.get(name) {
            upstream = upstream.header(name, value.as_bytes());
        }
    }
    let upstream = copy_forwarded_auth(upstream, headers);
    let answer = match tokio::time::timeout(RELAY_HANDSHAKE_TIMEOUT, upstream.send()).await {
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
                    RELAY_HANDSHAKE_TIMEOUT.as_secs()
                ),
            )
                .into_response();
        }
    };
    if answer.status() != reqwest::StatusCode::SWITCHING_PROTOCOLS {
        // A refusal or an unknown app: pass the target's answer back.
        let status =
            StatusCode::from_u16(answer.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let body = tokio::time::timeout(RELAY_HANDSHAKE_TIMEOUT, answer.bytes())
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        return (status, body).into_response();
    }
    let Some(accept) = answer.headers().get("sec-websocket-accept").cloned() else {
        return (
            StatusCode::BAD_GATEWAY,
            format!("node {node} accepted the session without a WebSocket accept key"),
        )
            .into_response();
    };
    tokio::spawn(async move {
        let (Ok(target), Ok(client)) = (answer.upgrade().await, client_upgrade.await) else {
            return;
        };
        let mut client = hyper_util::rt::TokioIo::new(client);
        let mut target = target;
        // Either side closing ends the copy, and the session with it.
        let _ = tokio::io::copy_bidirectional(&mut client, &mut target).await;
    });
    let mut response = StatusCode::SWITCHING_PROTOCOLS.into_response();
    let response_headers = response.headers_mut();
    response_headers.insert(
        axum::http::header::CONNECTION,
        axum::http::HeaderValue::from_static("upgrade"),
    );
    response_headers.insert(
        axum::http::header::UPGRADE,
        axum::http::HeaderValue::from_static("websocket"),
    );
    response_headers.insert(axum::http::header::SEC_WEBSOCKET_ACCEPT, accept);
    response
}

/// How long the relay waits for the target node to accept a session.
const RELAY_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
