//! Integration tests for Onion service discovery.
//!
//! Tests exercise the service map lifecycle through the Bun agent
//! and HTTP API: deploy registers services, resolve returns VIPs
//! and backends, stop unregisters.
//!
//! These tests use ProcessGrill (no eBPF, no Linux dependency).
//! eBPF-specific tests are gated behind RELIABURGER_EBPF_TESTS=1
//! and require Linux with root.

use std::time::Duration;

use reliaburger::bun::agent::BunAgent;
use reliaburger::bun::api;
use reliaburger::config::Config;
use reliaburger::grill::port::PortAllocator;
use reliaburger::grill::process::ProcessGrill;
use reliaburger::onion::service_id::ServiceId;
use reliaburger::onion::vip::VirtualIP;
use reliaburger::relish::client::BunClient;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::task_harness;
use task_harness::TestTasks;

/// Test harness: starts a real agent with ProcessGrill on an ephemeral port.
struct TestHarness {
    client: BunClient,
    _tasks: TestTasks,
}

impl TestHarness {
    async fn start() -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(256);
        let shutdown = CancellationToken::new();

        let grill = ProcessGrill::new();
        let port_allocator = PortAllocator::new(42000, 43000);
        let agent_shutdown = shutdown.clone();
        let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, agent_shutdown);
        let volumes = tempfile::tempdir().unwrap();
        agent.set_volumes_dir(volumes.path().to_path_buf());
        // The process runtime runs host workloads only (#914): fixture apps are
        // `script` apps through `/bin/sh`.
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

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = api::router(
            cmd_tx, None, None, None, None, None, None, None, None, None, None, None, 9117, None,
        );
        let server_shutdown = shutdown.clone();

        let server_task = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    server_shutdown.cancelled().await;
                })
                .await
                .ok();
        });

        let client = BunClient::new(&format!("http://127.0.0.1:{port}"));

        for _ in 0..20 {
            if client.health().await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        Self {
            client,
            _tasks: TestTasks::new(shutdown, vec![agent_task, server_task]),
        }
    }
}

fn app_with_port_config() -> Config {
    Config::parse(
        r#"
        [app.redis]
        port = 6379
        script = "exec sleep 86400"
    "#,
    )
    .unwrap()
}

fn app_without_port_config() -> Config {
    Config::parse(
        r#"
        [app.worker]
        script = "exec sleep 86400"
    "#,
    )
    .unwrap()
}

fn multi_app_config() -> Config {
    Config::parse(
        r#"
        [app.redis]
        port = 6379
        script = "exec sleep 86400"

        [app.web]
        port = 8080
        script = "exec sleep 86400"

        [app.api]
        port = 3000
        script = "exec sleep 86400"
    "#,
    )
    .unwrap()
}

// ---------------------------------------------------------------------------
// Resolve tests
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deploy_app_with_port_registers_in_service_map() {
    let harness = TestHarness::start().await;
    harness.client.apply(&app_with_port_config()).await.unwrap();

    let info = harness.client.resolve("redis").await.unwrap();
    assert_eq!(info.app_name, "redis");
    assert_eq!(info.port, 6379);

    let expected_vip = VirtualIP::from_service_id(&ServiceId::new("default", "redis"));
    assert_eq!(info.vip, expected_vip.to_string());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deploy_app_without_port_not_in_service_map() {
    let harness = TestHarness::start().await;
    harness
        .client
        .apply(&app_without_port_config())
        .await
        .unwrap();

    let err = harness.client.resolve("worker").await.unwrap_err();
    // Should be a 404
    match err {
        reliaburger::relish::RelishError::ApiError { status, .. } => {
            assert_eq!(status, 404);
        }
        other => panic!("expected ApiError(404), got: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolve_nonexistent_returns_not_found() {
    let harness = TestHarness::start().await;

    let err = harness.client.resolve("nonexistent").await.unwrap_err();
    match err {
        reliaburger::relish::RelishError::ApiError { status, .. } => {
            assert_eq!(status, 404);
        }
        other => panic!("expected ApiError(404), got: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deploy_app_with_port_has_backend() {
    let harness = TestHarness::start().await;
    harness.client.apply(&app_with_port_config()).await.unwrap();

    let info = harness.client.resolve("redis").await.unwrap();
    // ProcessGrill apps get a backend after reaching Running
    assert_eq!(info.total_backends, 1);
    assert_eq!(info.backends[0].instance_id, "default__redis-0");
}

/// #2601: the backend a service name resolves to for a host app is the
/// address the app itself listens on. A host app runs on the node with no
/// port mapping, so a backend on a port drawn from Bun's allocator
/// (42000-43000 here) would point at a port nobody listens on.
///
/// #3030: the app's port is leased from the fixtures' range, outside every
/// ephemeral range. A port from `bind(0)` is free only until the test drops
/// it, and on macOS a wildcard bind succeeds beside another process's
/// `127.0.0.1` listener on the same port, which then takes every loopback
/// connection. And the wait is in two parts: a generous one for the app to
/// pass its health check, which on a loaded host includes a cold start of
/// `testapp`, then a tight one for the answer from an app known to listen.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_app_backend_is_the_port_the_app_listens_on() {
    let port = crate::bun_process::reserve_port_block(1);
    let harness = TestHarness::start().await;
    let config = Config::parse(&format!(
        r#"
        [app.web]
        script = "exec {testapp} --mode healthy --port {port}"
        port = {port}
        env = {{ GREETING = "served-by-the-host-app" }}

        [app.web.health]
        path = "/healthz"
        interval = 1
    "#,
        testapp = env!("CARGO_BIN_EXE_testapp"),
    ))
    .unwrap();
    harness.client.apply(&config).await.unwrap();

    // A hang guard only: a healthy host returns as soon as the first probe
    // passes. The check probes the app where it listens, so "ready" means
    // something answered HTTP on `port`. 45 s leaves this test's own failure,
    // with the node's status, inside nextest's 60 s termination.
    wait_ready(&harness.client, "web", Duration::from_secs(45)).await;

    let info = harness.client.resolve("web").await.unwrap();
    assert_eq!(info.port, port);
    assert_eq!(info.total_backends, 1);
    let backend = &info.backends[0];
    assert_eq!(
        (backend.node_ip.as_str(), backend.host_port),
        ("127.0.0.1", port),
        "the backend isn't where the host app listens"
    );

    // And the app answers there, through the resolved address. It already
    // passed a probe on this port, so this bound covers only the requests.
    let url = format!(
        "http://{}:{}/env/GREETING",
        backend.node_ip, backend.host_port
    );
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let error = match http.get(&url).send().await {
            Ok(reply) => {
                assert_eq!(reply.text().await.unwrap(), "served-by-the-host-app");
                break;
            }
            Err(error) => error,
        };
        assert!(
            tokio::time::Instant::now() < deadline,
            "nothing answered at the resolved backend {url} of a ready app: \
             {error}; status {:?}",
            harness.client.status().await
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Wait until every instance of `app` is ready, or fail after `guard` with
/// the node's status, which says whether the app never started, keeps
/// restarting or runs without passing its check.
async fn wait_ready(client: &BunClient, app: &str, guard: Duration) {
    let deadline = tokio::time::Instant::now() + guard;
    loop {
        let ready = client.status().await.is_ok_and(|instances| {
            let mine: Vec<_> = instances.iter().filter(|i| i.app_name == app).collect();
            !mine.is_empty() && mine.iter().all(|instance| instance.is_ready())
        });
        if ready {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{app} never became ready in {guard:?}: {:?}",
            client.status().await
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolve_all_lists_deployed_services() {
    let harness = TestHarness::start().await;
    harness.client.apply(&multi_app_config()).await.unwrap();

    let all = harness.client.resolve_all().await.unwrap();
    assert_eq!(all.len(), 3);

    let names: Vec<&str> = all.iter().map(|r| r.app_name.as_str()).collect();
    assert!(names.contains(&"redis"));
    assert!(names.contains(&"web"));
    assert!(names.contains(&"api"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolve_all_empty_when_nothing_deployed() {
    let harness = TestHarness::start().await;

    let all = harness.client.resolve_all().await.unwrap();
    assert!(all.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_app_removes_from_service_map() {
    let harness = TestHarness::start().await;
    harness.client.apply(&app_with_port_config()).await.unwrap();

    // Verify it's registered
    let info = harness.client.resolve("redis").await.unwrap();
    assert_eq!(info.app_name, "redis");

    // Stop it
    harness.client.stop("redis", "default").await.unwrap();
    // Should be gone
    let err = harness.client.resolve("redis").await.unwrap_err();
    match err {
        reliaburger::relish::RelishError::ApiError { status, .. } => {
            assert_eq!(status, 404);
        }
        other => panic!("expected ApiError(404), got: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vip_is_deterministic_across_agents() {
    // Two independent agents should assign the same VIP to the same app name
    let harness1 = TestHarness::start().await;
    let harness2 = TestHarness::start().await;

    harness1
        .client
        .apply(&app_with_port_config())
        .await
        .unwrap();
    harness2
        .client
        .apply(&app_with_port_config())
        .await
        .unwrap();

    let vip1 = harness1.client.resolve("redis").await.unwrap().vip;
    let vip2 = harness2.client.resolve("redis").await.unwrap().vip;

    assert_eq!(vip1, vip2);
}
