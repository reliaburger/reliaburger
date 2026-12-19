//! Streaming exec sessions through the real router and a real WebSocket
//! (#710): who may open one, what crosses the socket, how one ends, and
//! what the audit log says. The agent here hands back a session made of
//! channels, so each test plays the command's part.

use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as ClientMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::sync::CancellationToken;

use super::tests::named_user_token;
use super::*;
use crate::bun::audit::{AuditFilter, AuditLimits, AuditLog, AuditRecord};
use crate::bun::events::EventStore;
use crate::bun::exec_wire::{ClientControl, STDERR, STDIN, STDOUT, ServerControl};
use crate::grill::exec_stream::{AttachRequest, ExecEvent, ExecExit, OutputStream, TerminalSize};
use crate::sesame::types::ApiRole;

/// The command's side of one session the fake agent started.
struct Command {
    app: String,
    instance: Option<String>,
    request: AttachRequest,
    stdin: mpsc::Receiver<Vec<u8>>,
    resize: mpsc::Receiver<TerminalSize>,
    events: mpsc::Sender<ExecEvent>,
    /// Fires when the API drops the session: the runtime kills the command.
    killed: CancellationToken,
}

struct Fixture {
    address: std::net::SocketAddr,
    tokens: crate::sesame::auth::TokenStore,
    commands: mpsc::Receiver<Command>,
    log: AuditLog,
    stop: CancellationToken,
    _directory: tempfile::TempDir,
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

impl Fixture {
    async fn start(tokens: Vec<crate::sesame::types::ApiToken>) -> Fixture {
        let directory = tempfile::tempdir().unwrap();
        let log = AuditLog::open(
            directory.path().join("audit"),
            AuditLimits::from_total(1 << 20),
        )
        .unwrap();
        let mut store = EventStore::new();
        store.set_audit_log(log.clone());
        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        let (commands_tx, commands) = mpsc::channel(8);
        tokio::spawn(async move {
            while let Some(command) = cmd_rx.recv().await {
                let AgentCommand::Attach {
                    app_name,
                    instance,
                    request,
                    response,
                    ..
                } = command
                else {
                    continue;
                };
                let (stdin_tx, stdin) = mpsc::channel(4);
                let (resize_tx, resize) = mpsc::channel(4);
                let (events, events_rx) = mpsc::channel(4);
                let killed = CancellationToken::new();
                let session = crate::grill::exec_stream::ExecSession::from_channels(
                    request.stdin.then_some(stdin_tx),
                    request.terminal.map(|_| resize_tx),
                    events_rx,
                    killed.clone(),
                );
                let _ = response.send(Ok(crate::bun::agent::AttachedSession {
                    instance: crate::grill::InstanceId(
                        instance.clone().unwrap_or_else(|| "default__web-0".into()),
                    ),
                    session,
                }));
                let _ = commands_tx
                    .send(Command {
                        app: app_name,
                        instance,
                        request,
                        stdin,
                        resize,
                        events,
                        killed,
                    })
                    .await;
            }
        });
        let token_store = crate::sesame::auth::new_token_store();
        *token_store.write().await = tokens;
        let app = router(
            cmd_tx,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(token_store.clone()),
            None,
            None,
            None,
            None,
            9117,
            Some(Arc::new(RwLock::new(store))),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let serving = stop.clone();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(async move { serving.cancelled().await })
            .await
            .unwrap();
        });
        Fixture {
            address,
            tokens: token_store,
            commands,
            log,
            stop,
            _directory: directory,
        }
    }

    /// Open a session as `bearer`, or the HTTP status that refused it.
    async fn open(&self, path_and_query: &str, bearer: &str) -> Result<Socket, u16> {
        let mut request = format!("ws://{}{path_and_query}", self.address)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {bearer}").parse().unwrap());
        match tokio_tungstenite::connect_async(request).await {
            Ok((socket, _)) => Ok(socket),
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                Err(response.status().as_u16())
            }
            Err(other) => panic!("handshake failed: {other:?}"),
        }
    }

    async fn command(&mut self) -> Command {
        tokio::time::timeout(std::time::Duration::from_secs(10), self.commands.recv())
            .await
            .expect("the agent was never asked")
            .unwrap()
    }

    async fn records(&self, action: &str) -> Vec<AuditRecord> {
        self.log
            .query(AuditFilter {
                action: Some(action.to_string()),
                ..AuditFilter::default()
            })
            .await
            .unwrap()
    }

    /// Wait for `action`'s records to reach `count`; the end record is
    /// written after the socket closes.
    async fn wait_for_records(&self, action: &str, count: usize) -> Vec<AuditRecord> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let records = self.records(action).await;
            if records.len() >= count || tokio::time::Instant::now() > deadline {
                return records;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// The next message from the node, within ten seconds.
async fn next(socket: &mut Socket) -> ClientMessage {
    tokio::time::timeout(std::time::Duration::from_secs(10), socket.next())
        .await
        .expect("the node said nothing")
        .expect("the socket closed")
        .unwrap()
}

async fn next_control(socket: &mut Socket) -> ServerControl {
    match next(socket).await {
        ClientMessage::Text(text) => serde_json::from_str(&text).unwrap(),
        other => panic!("expected a control message, got {other:?}"),
    }
}

async fn next_data(socket: &mut Socket) -> (u8, Vec<u8>) {
    match next(socket).await {
        ClientMessage::Binary(bytes) => (bytes[0], bytes[1..].to_vec()),
        other => panic!("expected data, got {other:?}"),
    }
}

fn deployer() -> (crate::sesame::types::ApiToken, String) {
    named_user_token("alice", ApiRole::Deployer)
}

const SHELL: &str = "/v1/ws/exec/web/default?command=sh&stdin=true&tty=true&rows=30&cols=100";

#[tokio::test]
async fn a_read_only_token_cannot_open_a_session_and_the_refusal_is_audited() {
    let (reader, plaintext) = named_user_token("reader", ApiRole::ReadOnly);
    let fixture = Fixture::start(vec![reader]).await;
    assert_eq!(fixture.open(SHELL, &plaintext).await.err(), Some(403));
    let refusals = fixture.wait_for_records("api.refused", 1).await;
    assert_eq!(refusals.len(), 1, "{refusals:?}");
    assert_eq!(
        refusals[0].details.get("route").map(String::as_str),
        Some("GET /v1/ws/exec/{app}/{namespace}")
    );
    assert!(fixture.records("app.exec_session_started").await.is_empty());
}

#[tokio::test]
async fn a_session_is_scoped_to_the_tokens_namespace() {
    let created = crate::sesame::token::create_token(
        "team-a",
        ApiRole::Deployer,
        crate::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["team-a".into()]),
        },
        None,
    )
    .unwrap();
    let fixture = Fixture::start(vec![created.token]).await;
    assert_eq!(
        fixture.open(SHELL, &created.plaintext).await.err(),
        Some(403)
    );
}

#[tokio::test]
async fn a_session_with_no_command_is_a_bad_request() {
    let (token, plaintext) = deployer();
    let fixture = Fixture::start(vec![token]).await;
    assert_eq!(
        fixture
            .open("/v1/ws/exec/web/default?tty=true", &plaintext)
            .await
            .err(),
        Some(400)
    );
}

#[tokio::test]
async fn output_streams_before_the_command_exits_and_the_exit_code_comes_last() {
    let (token, plaintext) = deployer();
    let mut fixture = Fixture::start(vec![token]).await;
    let mut socket = fixture
        .open(
            "/v1/ws/exec/web/default?command=tail&command=-f&command=/var/log/app.log",
            &plaintext,
        )
        .await
        .unwrap();
    let command = fixture.command().await;
    assert_eq!(command.app, "web");
    assert_eq!(
        command.request.command,
        vec!["tail", "-f", "/var/log/app.log"]
    );
    assert!(!command.request.stdin);
    assert_eq!(command.request.terminal, None);
    assert_eq!(
        next_control(&mut socket).await,
        ServerControl::Started {
            instance: "default__web-0".into(),
            node: "local".into()
        }
    );
    command
        .events
        .send(ExecEvent::Output {
            stream: OutputStream::Stdout,
            bytes: b"line one\n".to_vec(),
        })
        .await
        .unwrap();
    // It arrives while the command is still running.
    assert_eq!(
        next_data(&mut socket).await,
        (STDOUT, b"line one\n".to_vec())
    );
    command
        .events
        .send(ExecEvent::Output {
            stream: OutputStream::Stderr,
            bytes: b"warning\n".to_vec(),
        })
        .await
        .unwrap();
    assert_eq!(
        next_data(&mut socket).await,
        (STDERR, b"warning\n".to_vec())
    );
    command
        .events
        .send(ExecEvent::Exit(ExecExit::exited(Some(42))))
        .await
        .unwrap();
    assert_eq!(
        next_control(&mut socket).await,
        ServerControl::Exit { code: Some(42) }
    );
}

#[tokio::test]
async fn stdin_resizes_and_end_of_input_reach_the_command() {
    let (token, plaintext) = deployer();
    let mut fixture = Fixture::start(vec![token]).await;
    let mut socket = fixture.open(SHELL, &plaintext).await.unwrap();
    let mut command = fixture.command().await;
    assert_eq!(
        command.request.terminal,
        Some(TerminalSize {
            rows: 30,
            cols: 100
        })
    );
    assert!(command.request.stdin);
    next_control(&mut socket).await;
    socket
        .send(ClientMessage::Binary(
            crate::bun::exec_wire::data_message(STDIN, b"ls\r").into(),
        ))
        .await
        .unwrap();
    assert_eq!(command.stdin.recv().await.unwrap(), b"ls\r");
    let resize = serde_json::to_string(&ClientControl::Resize {
        rows: 50,
        cols: 160,
    })
    .unwrap();
    socket
        .send(ClientMessage::Text(resize.into()))
        .await
        .unwrap();
    assert_eq!(
        command.resize.recv().await.unwrap(),
        TerminalSize {
            rows: 50,
            cols: 160
        }
    );
    // A terminal's end of input is its Ctrl-D byte: an end-of-stdin
    // message leaves the terminal open.
    let eof = serde_json::to_string(&ClientControl::StdinEof).unwrap();
    socket.send(ClientMessage::Text(eof.into())).await.unwrap();
    socket
        .send(ClientMessage::Binary(
            crate::bun::exec_wire::data_message(STDIN, &[0x04]).into(),
        ))
        .await
        .unwrap();
    assert_eq!(command.stdin.recv().await.unwrap(), vec![0x04]);
}

#[tokio::test]
async fn without_a_terminal_end_of_input_closes_stdin() {
    let (token, plaintext) = deployer();
    let mut fixture = Fixture::start(vec![token]).await;
    let mut socket = fixture
        .open("/v1/ws/exec/web/default?command=cat&stdin=true", &plaintext)
        .await
        .unwrap();
    let mut command = fixture.command().await;
    next_control(&mut socket).await;
    socket
        .send(ClientMessage::Binary(
            crate::bun::exec_wire::data_message(STDIN, b"piped").into(),
        ))
        .await
        .unwrap();
    let eof = serde_json::to_string(&ClientControl::StdinEof).unwrap();
    socket.send(ClientMessage::Text(eof.into())).await.unwrap();
    assert_eq!(command.stdin.recv().await.unwrap(), b"piped");
    assert_eq!(command.stdin.recv().await, None, "stdin was never closed");
}

#[tokio::test]
async fn closing_the_socket_kills_the_command_and_the_session_is_audited() {
    let (token, plaintext) = deployer();
    let mut fixture = Fixture::start(vec![token]).await;
    let mut socket = fixture
        .open(
            "/v1/ws/exec/web/default?command=sleep&command=300&instance=default__web-1",
            &plaintext,
        )
        .await
        .unwrap();
    let command = fixture.command().await;
    assert_eq!(command.instance.as_deref(), Some("default__web-1"));
    next_control(&mut socket).await;
    socket.close(None).await.unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        command.killed.cancelled(),
    )
    .await
    .expect("the command outlived its socket");

    let started = fixture.records("app.exec_session_started").await;
    assert_eq!(started.len(), 1, "{started:?}");
    let record = &started[0];
    assert_eq!(record.app.as_deref(), Some("web"));
    assert_eq!(record.namespace.as_deref(), Some("default"));
    assert_ne!(record.principal, "anonymous");
    assert_eq!(
        record.details.get("token_name").map(String::as_str),
        Some("alice")
    );
    assert_eq!(
        record.details.get("instance").map(String::as_str),
        Some("default__web-1")
    );
    assert_eq!(
        record.details.get("command").map(String::as_str),
        Some(r#"["sleep","300"]"#)
    );
    assert!(record.source_address.is_some());
    let ended = fixture.wait_for_records("app.exec_session_ended", 1).await;
    assert_eq!(ended.len(), 1, "{ended:?}");
    assert_eq!(
        ended[0].details.get("outcome").map(String::as_str),
        Some("client disconnected")
    );
}

#[tokio::test]
async fn a_finished_session_records_its_exit_code() {
    let (token, plaintext) = deployer();
    let mut fixture = Fixture::start(vec![token]).await;
    let mut socket = fixture
        .open("/v1/ws/exec/web/default?command=false", &plaintext)
        .await
        .unwrap();
    let command = fixture.command().await;
    next_control(&mut socket).await;
    command
        .events
        .send(ExecEvent::Exit(ExecExit::exited(Some(1))))
        .await
        .unwrap();
    assert_eq!(
        next_control(&mut socket).await,
        ServerControl::Exit { code: Some(1) }
    );
    let ended = fixture.wait_for_records("app.exec_session_ended", 1).await;
    assert_eq!(
        ended[0].details.get("exit_code").map(String::as_str),
        Some("1")
    );
}

/// A command the runtime couldn't start ends the session as `not_started`,
/// with the errno, not as an exit, and the audit record says so (#2830).
#[tokio::test]
async fn a_command_that_never_started_ends_the_session_as_not_started() {
    let (token, plaintext) = deployer();
    let mut fixture = Fixture::start(vec![token]).await;
    let mut socket = fixture
        .open("/v1/ws/exec/web/default?command=nosuchcmd", &plaintext)
        .await
        .unwrap();
    let command = fixture.command().await;
    next_control(&mut socket).await;
    let missing = crate::grill::StartFailure::from_errno(nix::libc::ENOENT);
    command
        .events
        .send(ExecEvent::Exit(ExecExit {
            code: Some(1),
            start_failure: Some(missing.clone()),
        }))
        .await
        .unwrap();
    assert_eq!(
        next_control(&mut socket).await,
        ServerControl::NotStarted(missing)
    );
    let ended = fixture.wait_for_records("app.exec_session_ended", 1).await;
    assert_eq!(
        ended[0].details.get("outcome").map(String::as_str),
        Some("not started: No such file or directory")
    );
    assert_eq!(ended[0].details.get("exit_code"), None);
}

/// An idle session is closed, with a reason, and its command killed.
#[tokio::test]
async fn an_idle_session_is_closed_after_the_timeout() {
    let (events_tx, events) = mpsc::channel(1);
    let killed = CancellationToken::new();
    let session =
        crate::grill::exec_stream::ExecSession::from_channels(None, None, events, killed.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (ended_tx, ended_rx) = oneshot::channel();
    let slot = Arc::new(std::sync::Mutex::new(Some((session, ended_tx))));
    let app = Router::new().route(
        "/session",
        get(move |upgrade: WebSocketUpgrade| {
            let taken = slot.lock().unwrap().take();
            async move {
                let (session, ended_tx) = taken.unwrap();
                upgrade.on_upgrade(move |socket| async move {
                    let end = exec_session::run_session(
                        socket,
                        session,
                        ServerControl::Started {
                            instance: "i".into(),
                            node: "n".into(),
                        },
                        None,
                        std::time::Duration::from_millis(300),
                    )
                    .await;
                    let _ = ended_tx.send(end);
                })
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await });
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/session"))
        .await
        .unwrap();
    next_control(&mut socket).await;
    match next_control(&mut socket).await {
        ServerControl::Error { message } => assert!(message.contains("idle"), "{message}"),
        other => panic!("expected an idle error, got {other:?}"),
    }
    assert_eq!(ended_rx.await.unwrap(), exec_session::SessionEnd::Idle);
    assert!(killed.is_cancelled());
    drop(events_tx);
}

/// Keep sending large output until the session stops taking it.
fn flood(events: mpsc::Sender<ExecEvent>) {
    tokio::spawn(async move {
        let chunk = vec![b'y'; crate::grill::exec_stream::OUTPUT_CHUNK];
        while events
            .send(ExecEvent::Output {
                stream: OutputStream::Stdout,
                bytes: chunk.clone(),
            })
            .await
            .is_ok()
        {}
    });
}

/// Serve one session over `run_session` with `idle_timeout`; returns the
/// address and how the session ended.
async fn serve_one_session(
    session: crate::grill::exec_stream::ExecSession,
    idle_timeout: std::time::Duration,
) -> (
    std::net::SocketAddr,
    oneshot::Receiver<exec_session::SessionEnd>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (ended_tx, ended_rx) = oneshot::channel();
    let slot = Arc::new(std::sync::Mutex::new(Some((session, ended_tx))));
    let app = Router::new().route(
        "/session",
        get(move |upgrade: WebSocketUpgrade| {
            let taken = slot.lock().unwrap().take();
            async move {
                let (session, ended_tx) = taken.unwrap();
                upgrade.on_upgrade(move |socket| async move {
                    let end = exec_session::run_session(
                        socket,
                        session,
                        ServerControl::Started {
                            instance: "i".into(),
                            node: "n".into(),
                        },
                        None,
                        idle_timeout,
                    )
                    .await;
                    let _ = ended_tx.send(end);
                })
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await });
    (address, ended_rx)
}

/// A client that stops reading while the command floods it must not hold
/// the session: once the write queue is full nothing moves, and the idle
/// timeout ends it and kills the command.
#[tokio::test]
async fn a_client_that_stops_reading_is_closed_at_the_idle_timeout() {
    let (events_tx, events) = mpsc::channel(4);
    let killed = CancellationToken::new();
    let session =
        crate::grill::exec_stream::ExecSession::from_channels(None, None, events, killed.clone());
    let (address, ended) = serve_one_session(session, std::time::Duration::from_millis(500)).await;
    let (socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/session"))
        .await
        .unwrap();
    flood(events_tx);
    // The client holds its socket open and never reads a byte.
    let end = tokio::time::timeout(std::time::Duration::from_secs(20), ended)
        .await
        .expect("a stalled client pinned the session")
        .unwrap();
    assert_eq!(end, exec_session::SessionEnd::Idle);
    assert!(killed.is_cancelled());
    drop(socket);
}

#[tokio::test]
async fn a_stalled_client_is_cut_off_when_its_token_is_revoked() {
    let (token, plaintext) = deployer();
    let mut fixture = Fixture::start(vec![token]).await;
    let socket = fixture
        .open("/v1/ws/exec/web/default?command=yes", &plaintext)
        .await
        .unwrap();
    let command = fixture.command().await;
    flood(command.events.clone());
    // Let the client's and the node's buffers fill before the revoke.
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    fixture.tokens.write().await.clear();
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        command.killed.cancelled(),
    )
    .await
    .expect("a stalled client outlived its revoked token");
    let ended = fixture.wait_for_records("app.exec_session_ended", 1).await;
    assert_eq!(
        ended[0].details.get("outcome").map(String::as_str),
        Some("token revoked or expired")
    );
    drop(socket);
}

#[tokio::test]
async fn a_node_runs_at_most_its_session_limit_and_a_finished_one_frees_a_place() {
    let (token, plaintext) = deployer();
    let mut fixture = Fixture::start(vec![token]).await;
    let mut open = Vec::new();
    for _ in 0..exec_session::MAX_EXEC_SESSIONS {
        let socket = fixture
            .open("/v1/ws/exec/web/default?command=sh", &plaintext)
            .await
            .unwrap();
        open.push((socket, fixture.command().await));
    }
    assert_eq!(
        fixture
            .open("/v1/ws/exec/web/default?command=sh", &plaintext)
            .await
            .err(),
        Some(429)
    );
    let (mut socket, command) = open.pop().unwrap();
    socket.close(None).await.unwrap();
    command.killed.cancelled().await;
    fixture.wait_for_records("app.exec_session_ended", 1).await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match fixture
            .open("/v1/ws/exec/web/default?command=sh", &plaintext)
            .await
        {
            Ok(_) => break,
            Err(429) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Err(status) => panic!("the freed place was never given back: {status}"),
        }
    }
}

#[tokio::test]
async fn an_oversized_message_ends_the_session_and_kills_the_command() {
    let (token, plaintext) = deployer();
    let mut fixture = Fixture::start(vec![token]).await;
    let mut socket = fixture
        .open("/v1/ws/exec/web/default?command=cat&stdin=true", &plaintext)
        .await
        .unwrap();
    let command = fixture.command().await;
    next_control(&mut socket).await;
    let huge = vec![b'x'; crate::bun::exec_wire::MAX_CLIENT_MESSAGE * 4];
    let _ = socket
        .send(ClientMessage::Binary(
            crate::bun::exec_wire::data_message(STDIN, &huge).into(),
        ))
        .await;
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        command.killed.cancelled(),
    )
    .await
    .expect("an oversized message was taken");
}
