//! `relish port-forward` against a running node (#2111): a real `BunAgent`
//! on the process runtime, the authenticated HTTP API on a real socket, and
//! the relish side of the tunnel, with bytes flowing end to end.
//!
//! The process runtime runs host apps, which share the node's network, so
//! each app here is a `sleep` that declares the `port` a listener this test
//! owns holds. The tunnel reaches that listener on loopback, exactly as it
//! reaches a host app that listens itself. The runc path, where the tunnel
//! connects into the instance's own network namespace, is `tests/owned_runc.rs`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{RwLock, mpsc};
use tokio_util::sync::CancellationToken;

use reliaburger::bun::agent::BunAgent;
use reliaburger::bun::api;
use reliaburger::bun::audit::{AuditFilter, AuditLimits, AuditLog};
use reliaburger::bun::events::EventStore;
use reliaburger::bun::port_forward::ForwardQuery;
use reliaburger::bun::testapp::{TestApp, TestAppMode};
use reliaburger::config::Config;
use reliaburger::grill::port::PortAllocator;
use reliaburger::grill::process::ProcessGrill;
use reliaburger::relish::RelishError;
use reliaburger::relish::client::BunClient;
use reliaburger::relish::port_forward::{ForwardEnd, ForwardTargetSpec, locate, serve};
use reliaburger::sesame::types::{ApiRole, TokenScope};

use crate::task_harness::TestTasks;

/// An agent and its authenticated API, with a deployer's and a read-only
/// caller's clients and the node's audit log.
struct Node {
    deployer: BunClient,
    reader: BunClient,
    audit: AuditLog,
    _audit_directory: tempfile::TempDir,
    _tasks: TestTasks,
}

impl Node {
    async fn start() -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(256);
        let shutdown = CancellationToken::new();
        let grill = ProcessGrill::new();
        let port_allocator = PortAllocator::new(43000, 44000).without_host_probe();
        let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, shutdown.clone());
        let volumes = tempfile::tempdir().unwrap();
        agent.set_volumes_dir(volumes.path().to_path_buf());
        agent.set_process_config(
            reliaburger::config::process_workloads::ProcessWorkloadsConfig {
                allowed_binaries: vec!["/bin/sh".into()],
                mount_isolation: false,
            },
        );
        let agent_task = tokio::spawn(async move {
            agent.run().await;
            drop(agent);
            drop(volumes);
        });

        let audit_directory = tempfile::tempdir().unwrap();
        let audit = AuditLog::open(
            audit_directory.path().join("audit"),
            AuditLimits::from_total(1 << 20),
        )
        .unwrap();
        let mut events = EventStore::new();
        events.set_audit_log(audit.clone());

        let deployer = token("deployer", ApiRole::Deployer);
        let reader = token("reader", ApiRole::ReadOnly);
        let store = reliaburger::sesame::auth::new_token_store();
        *store.write().await = vec![deployer.token.clone(), reader.token.clone()];

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = api::router(
            cmd_tx,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(store),
            None,
            None,
            None,
            None,
            address.port(),
            Some(Arc::new(RwLock::new(events))),
        );
        let serving = shutdown.clone();
        let server_task = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move { serving.cancelled().await })
            .await
            .ok();
        });

        let base = BunClient::new(&format!("http://{address}"));
        let deployer_client = base.with_token(&deployer.plaintext);
        for _ in 0..40 {
            if deployer_client.health().await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Self {
            deployer: deployer_client,
            reader: base.with_token(&reader.plaintext),
            audit,
            _audit_directory: audit_directory,
            _tasks: TestTasks::new(shutdown, vec![agent_task, server_task]),
        }
    }

    /// Deploy `web`, a host app whose `port` is `port`, and wait until it
    /// runs.
    async fn deploy_web(&self, port: u16, generation: &str) {
        let config = Config::parse(&format!(
            r#"
            [app.web]
            script = "exec sleep 86400"
            port = {port}
            env = {{ GENERATION = "{generation}" }}
            "#
        ))
        .unwrap();
        self.deployer.apply(&config).await.unwrap();
        self.wait_running().await;
    }

    async fn wait_running(&self) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let running = self.deployer.status().await.is_ok_and(|instances| {
                instances
                    .iter()
                    .any(|instance| instance.app_name == "web" && instance.state == "running")
            });
            if running {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "web never ran: {:?}",
                self.deployer.status().await
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

fn token(name: &str, role: ApiRole) -> reliaburger::sesame::token::CreatedToken {
    reliaburger::sesame::token::create_token(name, role, TokenScope::default(), None).unwrap()
}

fn web() -> ForwardTargetSpec {
    ForwardTargetSpec::parse("default/web", "default").unwrap()
}

/// A forward running in a task: its local address, the way to stop it, and
/// how it ended.
struct Forward {
    local: SocketAddr,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    ended: tokio::task::JoinHandle<ForwardEnd>,
}

impl Forward {
    async fn start(client: &BunClient, remote: u16) -> Self {
        let located = locate(client, &web(), remote).await.unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let ended = tokio::spawn(async move {
            serve(listener, &web(), &located, async move {
                let _ = stopped.await;
            })
            .await
        });
        Self {
            local,
            stop: Some(stop),
            ended,
        }
    }

    async fn stop(mut self) -> ForwardEnd {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        tokio::time::timeout(Duration::from_secs(10), self.ended)
            .await
            .expect("the forward didn't stop")
            .unwrap()
    }
}

/// A TCP server that echoes every byte back and counts its open
/// connections.
async fn echo_server() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let open = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&open);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let counter = Arc::clone(&counter);
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let (mut read, mut write) = stream.split();
                let _ = tokio::io::copy(&mut read, &mut write).await;
                let _ = write.shutdown().await;
                counter.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    (port, open)
}

async fn wait_for_count(open: &AtomicUsize, expected: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while open.load(Ordering::SeqCst) != expected {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the backend has {} connections open, not {expected}",
            open.load(Ordering::SeqCst)
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Send `payload` through `stream` and read the echo back, both at once.
async fn echo_through(stream: TcpStream, payload: &[u8]) -> Vec<u8> {
    let (mut read, mut write) = stream.into_split();
    let outgoing = payload.to_vec();
    let sender = tokio::spawn(async move {
        write.write_all(&outgoing).await.unwrap();
        write.shutdown().await.unwrap();
    });
    let mut echoed = Vec::new();
    read.read_to_end(&mut echoed).await.unwrap();
    sender.await.unwrap();
    echoed
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_page_is_fetched_through_the_tunnel_from_an_app_published_nowhere() {
    let backend = TestApp::start(TestAppMode::Healthy).await.unwrap();
    let node = Node::start().await;
    node.deploy_web(backend.port(), "one").await;

    let forward = Forward::start(&node.deployer, backend.port()).await;
    let response = reqwest::get(format!("http://{}/healthz", forward.local))
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);

    assert_eq!(forward.stop().await, ForwardEnd::Stopped);
    backend.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_connections_run_through_one_forward_at_once() {
    let (port, open) = echo_server().await;
    let node = Node::start().await;
    node.deploy_web(port, "one").await;
    let forward = Forward::start(&node.deployer, port).await;

    let first = TcpStream::connect(forward.local).await.unwrap();
    let second = TcpStream::connect(forward.local).await.unwrap();
    // Both are open on the far side before either finishes.
    wait_for_count(&open, 2).await;
    let (one, two) = tokio::join!(
        echo_through(first, b"first connection"),
        echo_through(second, b"second connection")
    );
    assert_eq!(one, b"first connection");
    assert_eq!(two, b"second connection");

    forward.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_transfer_arrives_whole_in_both_directions() {
    let (port, _open) = echo_server().await;
    let node = Node::start().await;
    node.deploy_web(port, "one").await;
    let forward = Forward::start(&node.deployer, port).await;

    // Far more than any socket or WebSocket buffer holds, sent while the
    // echo comes back: the tunnel has to apply backpressure both ways
    // rather than buffer it all or stall.
    let payload: Vec<u8> = (0..48 * 1024 * 1024u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    let stream = TcpStream::connect(forward.local).await.unwrap();
    let echoed = tokio::time::timeout(Duration::from_secs(120), echo_through(stream, &payload))
        .await
        .expect("the transfer stalled");
    assert_eq!(echoed.len(), payload.len());
    assert!(echoed == payload, "the echo differs from what was sent");

    forward.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stopping_the_forward_leaves_nothing_open_on_the_node() {
    let (port, open) = echo_server().await;
    let node = Node::start().await;
    node.deploy_web(port, "one").await;
    let forward = Forward::start(&node.deployer, port).await;
    let local = forward.local;

    let mut idle = Vec::new();
    for _ in 0..3 {
        idle.push(TcpStream::connect(local).await.unwrap());
    }
    wait_for_count(&open, 3).await;

    assert_eq!(forward.stop().await, ForwardEnd::Stopped);
    // The node closed its side of every tunnel: the instance sees no
    // connection left.
    wait_for_count(&open, 0).await;
    // And the local connections were closed too.
    for mut stream in idle {
        let mut rest = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut rest))
            .await
            .expect("a local connection outlived the forward");
        assert!(read.is_ok_and(|n| n == 0) || rest.is_empty());
    }
    // Nothing listens locally any more.
    assert!(TcpStream::connect(local).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_only_token_is_refused() {
    let (port, open) = echo_server().await;
    let node = Node::start().await;
    node.deploy_web(port, "one").await;

    let refused = locate(&node.reader, &web(), port).await;
    assert!(
        matches!(refused, Err(RelishError::ApiError { status: 403, .. })),
        "{:?}",
        refused.err()
    );
    // Asking for the tunnel directly is refused before any upgrade.
    let query = ForwardQuery {
        port: Some(port),
        instance: None,
        generation: None,
    };
    let refused = node.reader.ws_port_forward("web", "default", &query).await;
    assert!(
        matches!(refused, Err(RelishError::ApiError { status: 403, .. })),
        "{:?}",
        refused.err()
    );
    // And nothing reached the instance.
    assert_eq!(open.load(Ordering::SeqCst), 0);
    assert!(
        node.audit
            .query(AuditFilter {
                action: Some("app.port_forward".to_string()),
                ..AuditFilter::default()
            })
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_tunnelled_connection_is_audited_with_its_instance_and_port() {
    let (port, _open) = echo_server().await;
    let node = Node::start().await;
    node.deploy_web(port, "one").await;
    let forward = Forward::start(&node.deployer, port).await;

    for message in [&b"one"[..], &b"two"[..]] {
        let stream = TcpStream::connect(forward.local).await.unwrap();
        assert_eq!(echo_through(stream, message).await, message);
    }
    forward.stop().await;

    let records = node
        .audit
        .query(AuditFilter {
            action: Some("app.port_forward".to_string()),
            ..AuditFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(records.len(), 2, "{records:?}");
    for record in &records {
        assert_eq!(record.app.as_deref(), Some("web"));
        assert_eq!(record.namespace.as_deref(), Some("default"));
        assert_eq!(
            record.details.get("token_name").map(String::as_str),
            Some("deployer")
        );
        assert_eq!(
            record.details.get("port").map(String::as_str),
            Some(port.to_string().as_str())
        );
        assert!(
            record
                .details
                .get("instance")
                .is_some_and(|instance| instance.starts_with("default__web-")),
            "{record:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_forward_closes_and_says_so_when_its_instance_is_replaced() {
    let (port, open) = echo_server().await;
    let node = Node::start().await;
    node.deploy_web(port, "one").await;
    let forward = Forward::start(&node.deployer, port).await;
    let held = TcpStream::connect(forward.local).await.unwrap();
    wait_for_count(&open, 1).await;

    // A changed spec replaces the instance.
    node.deploy_web(port, "two").await;

    let ended = tokio::time::timeout(Duration::from_secs(30), forward.ended)
        .await
        .expect("the forward outlived its instance")
        .unwrap();
    let ForwardEnd::InstanceGone(reason) = ended else {
        panic!("the forward ended for another reason: {ended:?}");
    };
    assert!(
        reason.contains("default__web-"),
        "the reason doesn't name the instance: {reason}"
    );
    // The open connection was closed on the node too.
    wait_for_count(&open, 0).await;
    drop(held);
}
