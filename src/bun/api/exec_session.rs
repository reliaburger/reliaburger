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
    /// The runtime couldn't start the command (#2830).
    NotStarted(crate::grill::StartFailure),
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
            SessionEnd::NotStarted(failure) => format!("not started: {}", failure.reason),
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
        Ok(Err(error)) => return apps::exec_error_response(&state, &error).await,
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
        // A client's message is a chunk of stdin or a control message.
        // Bounding it bounds what a session's stdin queue can hold.
        .max_message_size(exec_wire::MAX_CLIENT_MESSAGE)
        .max_frame_size(exec_wire::MAX_CLIENT_MESSAGE)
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

/// How many messages wait for a slow client before the session stops
/// taking the command's output (and the command blocks at its next write).
const WRITE_QUEUE: usize = 8;

/// How long the session's last word (its exit or its error) and the close
/// may take to reach a client before the connection is dropped anyway.
const FINAL_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Copy between `socket` and `session` until the session ends, and say
/// how. Dropping `session` on return kills the command if it still runs.
///
/// A task of its own writes to the socket, behind a bounded queue, so a
/// client that stops reading (a stalled TCP window holds a send forever)
/// can't keep this loop from noticing the idle timeout or a revoked token.
pub(super) async fn run_session(
    socket: WebSocket,
    session: ExecSession,
    started: ServerControl,
    watch: Option<crate::sesame::auth::CredentialWatch>,
    idle_timeout: std::time::Duration,
) -> SessionEnd {
    use futures_util::StreamExt;
    let ExecSession {
        mut stdin,
        resize,
        mut events,
        guard,
    } = session;
    let terminal = resize.is_some();
    let (sink, mut receiver) = socket.split();
    let (outgoing_tx, outgoing_rx) = mpsc::channel::<Message>(WRITE_QUEUE);
    let mut writer = tokio::spawn(write_messages(sink, outgoing_rx));
    if outgoing_tx.try_send(control_message(&started)).is_err() {
        writer.abort();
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
    // Output waiting for room in the write queue. While it waits, no more
    // is taken from the command, which then blocks: backpressure.
    let mut outgoing: Option<Message> = None;
    let end = loop {
        // Clones for this turn's reservations, so the branches below can
        // still drop `stdin` itself.
        let reserving = stdin.clone().filter(|_| pending.is_some());
        let writing = outgoing_tx.clone();
        tokio::select! {
            () = &mut credential_ended => {
                break SessionEnd::CredentialEnded;
            }
            () = &mut idle => break SessionEnd::Idle,
            event = events.recv(), if outgoing.is_none() => {
                match event {
                    Some(ExecEvent::Output { stream, bytes }) => {
                        let stream = match stream {
                            OutputStream::Stdout => STDOUT,
                            OutputStream::Stderr => STDERR,
                        };
                        outgoing = Some(Message::Binary(exec_wire::data_message(stream, &bytes).into()));
                    }
                    Some(ExecEvent::Exit(exit)) => break match exit.start_failure {
                        Some(failure) => SessionEnd::NotStarted(failure),
                        None => SessionEnd::Exited(exit.code),
                    },
                    Some(ExecEvent::Failed(reason)) => break SessionEnd::Failed(reason),
                    None => break SessionEnd::Failed("the session ended without an exit".into()),
                }
            }
            permit = writing.reserve_owned(), if outgoing.is_some() => {
                let (Ok(permit), Some(message)) = (permit, outgoing.take()) else {
                    // The writer has gone: the client did.
                    break SessionEnd::ClientGone;
                };
                permit.send(message);
                // Only output the client takes counts as activity.
                idle.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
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
            message = receiver.next(), if pending.is_none() => {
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
        SessionEnd::NotStarted(failure) => Some(ServerControl::NotStarted(failure.clone())),
        SessionEnd::ClientGone => None,
        SessionEnd::CredentialEnded => Some(ServerControl::Error {
            message: crate::sesame::auth::CREDENTIAL_ENDED_MESSAGE.to_string(),
        }),
        other => Some(ServerControl::Error {
            message: format!("exec session {}", other.detail()),
        }),
    };
    // Output already queued goes first, then the last word, then the
    // close; a client that isn't reading gets none of it after the timeout.
    let finish = async {
        if let Some(message) = outgoing.take()
            && outgoing_tx.send(message).await.is_err()
        {
            return;
        }
        if let Some(last) = last {
            let _ = outgoing_tx.send(control_message(&last)).await;
        }
        drop(outgoing_tx);
        let _ = (&mut writer).await;
    };
    if tokio::time::timeout(FINAL_SEND_TIMEOUT, finish)
        .await
        .is_err()
    {
        writer.abort();
    }
    drop(receiver);
    end
}

/// Write each queued message to the client, then close. Returns when the
/// queue is closed and empty, or the client has gone.
async fn write_messages(
    mut sink: futures_util::stream::SplitSink<WebSocket, Message>,
    mut messages: mpsc::Receiver<Message>,
) {
    use futures_util::SinkExt;
    while let Some(message) = messages.recv().await {
        if sink.send(message).await.is_err() {
            return;
        }
    }
    let _ = sink.send(Message::Close(None)).await;
}

fn control_message(control: &ServerControl) -> Message {
    let text = serde_json::to_string(control).unwrap_or_default();
    Message::Text(text.into())
}
