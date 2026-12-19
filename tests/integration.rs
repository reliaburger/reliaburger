//! Integration tests for Reliaburger.
//!
//! Tests here exercise the full system: deploying apps, health checking,
//! restart logic, and CLI output. Each test spins up a real Bun agent
//! with a ProcessGrill backend and interacts with it via the HTTP API.

use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use futures_util::StreamExt;
use reliaburger::bun::agent::AgentCommand;
use reliaburger::bun::testapp::{TestApp, TestAppMode};
use reliaburger::config::Config;
use reliaburger::relish::client::{BunClient, LogOptions};
use reliaburger::relish::tui::app::{DetailTab, TuiApp, View};
use reliaburger::relish::tui::data::{DataProvider, HttpDataProvider};
use reliaburger::relish::tui::fixtures::render_to_string;
use reliaburger::relish::tui::msg::{DataUpdate, Msg};
use tokio::sync::mpsc;

#[path = "support/cluster_harness.rs"]
mod cluster_harness;
use cluster_harness::{JOB_COMPLETION_WAIT, TestHarness};

// ---------------------------------------------------------------------------
// Integration tests
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deploy_app_reaches_running() {
    let harness = TestHarness::start().await;

    let result = harness
        .client
        .apply(&TestHarness::config_no_health())
        .await
        .unwrap();
    assert_eq!(result.created, 1);

    let statuses = harness.client.status().await.unwrap();
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].state, "ready");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_check_healthy_app_transitions_to_running() {
    let test_app = TestApp::start(TestAppMode::Healthy).await.unwrap();
    let harness = TestHarness::start().await;

    let config = TestHarness::config_for_test_app(test_app.port());
    harness.client.apply(&config).await.unwrap();

    // A hang guard: the first probe passes about a second after the start,
    // but a busy or instrumented host can stretch that (#2955).
    let status = harness
        .wait_for_instance("testapp", Duration::from_secs(30), |status| {
            status.is_ready()
        })
        .await;
    assert_eq!(
        status.state, "ready",
        "expected running after health check passes, got {}",
        status.state
    );

    test_app.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "wall-clock health probe acceptance; run with make test-slow"]
async fn health_check_failing_app_never_reaches_running() {
    let test_app = TestApp::start(TestAppMode::UnhealthyAfter(0))
        .await
        .unwrap();
    let harness = TestHarness::start().await;

    let config = TestHarness::config_for_test_app(test_app.port());
    harness.client.apply(&config).await.unwrap();

    // This is intentionally a wall-clock acceptance test: wait for two
    // production-interval probes before asserting that readiness was denied.
    tokio::time::sleep(Duration::from_secs(3)).await;

    let statuses = harness.client.status().await.unwrap();
    // Should still be in health-wait (never got healthy) or possibly restarted
    assert!(
        statuses[0].state == "starting" || statuses[0].state == "pending",
        "expected health-wait or pending, got {}",
        statuses[0].state
    );

    test_app.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_status_returns_deployed_worker() {
    let harness = TestHarness::start().await;

    // Deploy via channel
    let (event_tx, mut event_rx) = mpsc::channel(64);
    harness
        .cmd_tx
        .send(AgentCommand::Deploy {
            config: TestHarness::config_no_health(),
            events: event_tx,
        })
        .await
        .unwrap();
    // Drain events until the channel closes
    while event_rx.recv().await.is_some() {}

    let statuses = harness.client.status().await.unwrap();
    assert!(!statuses.is_empty());
    assert_eq!(statuses[0].app_name, "worker");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bun_client_reports_unreachable_agent() {
    // No agent running — BunClient pointing at a port nobody listens on
    let client = BunClient::new("http://127.0.0.1:1");
    let result = client.health().await;
    assert!(result.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_app_transitions_to_stopped() {
    let harness = TestHarness::start().await;

    harness
        .client
        .apply(&TestHarness::config_no_health())
        .await
        .unwrap();

    // Verify running
    let statuses = harness.client.status().await.unwrap();
    assert_eq!(statuses[0].state, "ready");

    // Stop
    harness.client.stop("worker", "default").await.unwrap();

    // Verify stopped
    let statuses = harness.client.status().await.unwrap();
    assert_eq!(statuses[0].state, "stopped");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logs_for_deployed_app() {
    let harness = TestHarness::start().await;

    harness
        .client
        .apply(&TestHarness::config_no_health())
        .await
        .unwrap();

    // ProcessGrill returns empty logs for sleep, but the call should succeed
    let result = harness
        .client
        .logs("worker", "default", &LogOptions::default())
        .await;
    assert!(result.is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_empty_when_nothing_deployed() {
    let harness = TestHarness::start().await;

    let statuses = harness.client.status().await.unwrap();
    assert!(statuses.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deploy_multiple_apps() {
    let harness = TestHarness::start().await;

    let config = Config::parse(
        r#"
        [app.web]
        script = "exec sleep 86400"
        port = 8080

        [app.api]
        script = "exec sleep 86400"
    "#,
    )
    .unwrap();

    let result = harness.client.apply(&config).await.unwrap();
    assert_eq!(result.created, 2);

    let statuses = harness.client.status().await.unwrap();
    assert_eq!(statuses.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_runs_to_completion() {
    let harness = TestHarness::start().await;

    let config = Config::parse(
        r#"
        [job.migrate]
        runtime = "process"
        exec = "/bin/echo"
        command = [ "migration complete"]
    "#,
    )
    .unwrap();

    harness.client.apply(&config).await.unwrap();

    let status = harness
        .wait_for_instance("migrate", JOB_COMPLETION_WAIT, |status| {
            status.state == "stopped"
        })
        .await;
    assert_eq!(
        status.state, "stopped",
        "expected stopped after successful job, got {}",
        status.state
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_events_endpoint_records_successful_deploy() {
    let harness = TestHarness::start().await;
    harness
        .client
        .apply(&TestHarness::config_no_health())
        .await
        .unwrap();

    let events = harness.client.events(20).await.unwrap();
    assert!(events.events.iter().any(|event| {
        event.kind == reliaburger::bun::events::EventKind::Deploy
            && event.app.as_deref() == Some("worker")
    }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_jobs_endpoint_lists_supervisor_job_state() {
    let harness = TestHarness::start().await;
    let config = Config::parse(
        r#"
        [job.listed]
        runtime = "process"
        exec = "/bin/echo"
        command = [ "done"]
    "#,
    )
    .unwrap();
    harness.client.apply(&config).await.unwrap();

    let jobs = harness.client.jobs().await.unwrap();
    assert!(jobs.warnings.is_empty(), "{:?}", jobs.warnings);
    assert_eq!(jobs.jobs.len(), 1);
    assert_eq!(jobs.jobs[0].row.name, "listed");
    assert_eq!(jobs.jobs[0].row.namespace, "default");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_fetches_renders_and_navigates_real_api_data() {
    let harness = TestHarness::start().await;
    harness
        .client
        .apply(&TestHarness::config_no_health())
        .await
        .unwrap();
    let provider = HttpDataProvider {
        client: harness.client.clone(),
    };
    let mut app = TuiApp::new();
    app.update(Msg::Data(DataUpdate::Summary(
        provider.summary().await.map(Box::new),
    )));
    app.update(Msg::Data(DataUpdate::Status(provider.status().await)));
    app.update(Msg::Data(DataUpdate::Nodes(provider.nodes().await)));
    app.update(Msg::Data(DataUpdate::Council(provider.council().await)));
    app.update(Msg::Data(DataUpdate::EventsSeed(
        provider.recent_events(100).await,
    )));

    // The dashboard is the cluster summary's screen; the apps view lists.
    let dashboard = render_to_string(&app, 120, 40);
    assert!(dashboard.contains("Cluster "), "{dashboard}");
    assert!(dashboard.contains("apps       1:"), "{dashboard}");

    app.update(Msg::Key(KeyEvent::new(
        KeyCode::Char('a'),
        KeyModifiers::NONE,
    )));
    assert!(render_to_string(&app, 120, 40).contains("worker"));
    app.update(Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    assert!(matches!(app.view(), View::AppDetail { app, .. } if app == "worker"));
    app.view_stack.pop();
    app.view_stack.push(View::AppDetail {
        app: "worker".into(),
        namespace: "default".into(),
        tab: DetailTab::Instances,
    });
    // The instance view names the health phase (#634): a running worker
    // with no check is ready.
    assert!(render_to_string(&app, 120, 40).contains("ready"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_search_filters_and_jumps_to_app() {
    let mut app =
        TuiApp::with_test_data(reliaburger::relish::tui::fixtures::TestScenario::HealthyCluster);
    app.update(Msg::Key(KeyEvent::new(
        KeyCode::Char('s'),
        KeyModifiers::NONE,
    )));
    for character in "web".chars() {
        app.update(Msg::Key(KeyEvent::new(
            KeyCode::Char(character),
            KeyModifiers::NONE,
        )));
    }
    assert!(app.search.results.iter().any(|hit| hit.name == "web"));
    assert!(app.search.results.iter().all(|hit| hit.name != "worker"));
    app.update(Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    assert!(matches!(app.view(), View::AppDetail { app, .. } if app == "web"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_websocket_events_replay_deploy_event() {
    let harness = TestHarness::start().await;
    harness
        .client
        .apply(&TestHarness::config_no_health())
        .await
        .unwrap();
    let mut socket = harness.client.ws_events().await.unwrap();
    // The apply's own audit record (`app.applied`) is replayed too, before
    // or after the deploy event, so read until the deploy shows up.
    let mut kinds = Vec::new();
    while !kinds.contains(&reliaburger::bun::events::EventKind::Deploy) {
        assert!(kinds.len() < 10, "no deploy event among {kinds:?}");
        let frame = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let event: reliaburger::bun::events::ClusterEvent =
            serde_json::from_str(frame.to_text().unwrap()).unwrap();
        kinds.push(event.kind);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_websocket_logs_replay_known_line() {
    let harness = TestHarness::start().await;
    let config = Config::parse(
        r#"
        [app.streamer]
        script = "echo phase-thirteen-line; sleep 2"
    "#,
    )
    .unwrap();
    harness.client.apply(&config).await.unwrap();
    harness
        .wait_for_logs("streamer", &LogOptions::default(), 1)
        .await;

    let mut socket = harness
        .client
        .ws_logs("streamer", "default", 100)
        .await
        .unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(10), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(frame.to_text().unwrap().contains("phase-thirteen-line"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "production retry backoff acceptance; run with make test-slow"]
async fn job_failed_retries_then_fails() {
    let harness = TestHarness::start().await;

    // `/bin/sh` is at that path on every Unix host. macOS has no
    // `/bin/false` (it's `/usr/bin/false`), so a job naming it is refused
    // there as a missing binary, without a retry (#934).
    let config = Config::parse(
        r#"
        [job.broken]
        runtime = "process"
        exec = "/bin/sh"
        command = ["-c", "exit 1"]
    "#,
    )
    .unwrap();

    harness.client.apply(&config).await.unwrap();

    // The backoff itself is covered with virtual time in unit tests. This
    // ignored acceptance test keeps one check of the production durations.
    let status = harness
        .wait_for_instance("broken", Duration::from_secs(15), |status| {
            status.state == "failed"
        })
        .await;
    assert_eq!(
        status.state, "failed",
        "expected failed after exhausting retries, got {}",
        status.state
    );
    assert!(
        status.restart_count > 0,
        "expected restart_count > 0, got {}",
        status.restart_count
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn init_container_success_allows_app_start() {
    let harness = TestHarness::start().await;

    let config = Config::parse(
        r#"
        [app.web]
        script = "exec sleep 60"

        [[app.web.init]]
        command = ["/bin/sh", "-c", "echo init done"]
    "#,
    )
    .unwrap();

    let result = harness.client.apply(&config).await.unwrap();
    assert_eq!(result.created, 1);

    let statuses = harness.client.status().await.unwrap();
    assert_eq!(statuses[0].state, "ready");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn init_container_failure_prevents_start() {
    let harness = TestHarness::start().await;

    let config = Config::parse(
        r#"
        [app.web]
        script = "exec sleep 60"

        [[app.web.init]]
        command = ["/bin/sh", "-c", "false"]
    "#,
    )
    .unwrap();

    let result = harness.client.apply(&config).await;
    assert!(
        result.is_err(),
        "expected deploy to fail when init container fails"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "wall-clock health timeout acceptance; run with make test-slow"]
async fn health_check_hang_stays_in_health_wait() {
    let test_app = TestApp::start(TestAppMode::Hang).await.unwrap();
    let harness = TestHarness::start().await;

    let config = TestHarness::config_for_test_app(test_app.port());
    harness.client.apply(&config).await.unwrap();

    // Intentionally exercise one production 1s request timeout.
    tokio::time::sleep(Duration::from_millis(1500)).await;

    let statuses = harness.client.status().await.unwrap();
    assert_eq!(
        statuses[0].state, "starting",
        "expected starting when probes hang, got {}",
        statuses[0].state
    );

    test_app.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_includes_process_details() {
    let harness = TestHarness::start().await;

    harness
        .client
        .apply(&TestHarness::config_no_health())
        .await
        .unwrap();

    let statuses = harness.client.status().await.unwrap();
    let matching: Vec<_> = statuses.iter().filter(|s| s.app_name == "worker").collect();
    assert_eq!(matching.len(), 1);
    assert_eq!(matching[0].namespace, "default");
    assert!(matching[0].pid.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "wall-clock health restart acceptance; run with make test-slow"]
async fn health_check_triggers_restart() {
    // App goes unhealthy after 3 healthy responses, then stays unhealthy
    let test_app = TestApp::start(TestAppMode::UnhealthyAfter(3))
        .await
        .unwrap();
    let harness = TestHarness::start().await;

    let config = TestHarness::config_for_test_app(test_app.port());
    harness.client.apply(&config).await.unwrap();

    // Probe completion schedules a restart; the following agent tick drives
    // creation. Observe completed re-drive, not its legitimate pending state.
    let status = harness
        .wait_for_instance("testapp", Duration::from_secs(15), |status| {
            status.restart_count > 0
                && matches!(status.state.as_str(), "ready" | "starting" | "not-ready")
        })
        .await;
    assert!(
        status.restart_count > 0,
        "expected restart_count > 0, got {} (state: {})",
        status.restart_count,
        status.state
    );
    // The old bug: re-drive rejected the same-id create and left the instance
    // wedged in Preparing (old process leaked). A working re-drive tears down
    // the old container, re-creates, and re-starts — so the instance reaches a
    // live post-create state, never stuck in Preparing/Pending.
    assert!(
        matches!(status.state.as_str(), "ready" | "starting" | "not-ready"),
        "restart re-drive stalled: instance stuck in {}",
        status.state
    );

    test_app.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logs_with_tail_returns_limited_lines() {
    let harness = TestHarness::start().await;

    // Deploy an app that echoes multiple lines
    let config = Config::parse(
        r#"
        [app.echoer]
        script = "echo line1; echo line2; echo line3"
    "#,
    )
    .unwrap();

    harness.client.apply(&config).await.unwrap();

    let options = LogOptions {
        tail: Some(1),
        ..LogOptions::default()
    };
    let result = harness.wait_for_logs("echoer", &options, 1).await;

    let lines: Vec<&str> = result.lines().collect();
    assert_eq!(lines.len(), 1, "expected 1 line, got: {result:?}");
    assert_eq!(lines[0], "line3");
}

/// X4 regression: `--grep` used to be parsed then silently discarded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logs_grep_filters_lines() {
    let harness = TestHarness::start().await;

    let config = Config::parse(
        r#"
        [app.grepper]
        script = "echo alpha-one; echo beta-two; echo alpha-three"
    "#,
    )
    .unwrap();

    harness.client.apply(&config).await.unwrap();
    let options = LogOptions {
        grep: Some("alpha".to_string()),
        ..LogOptions::default()
    };
    let result = harness.wait_for_logs("grepper", &options, 2).await;

    let lines: Vec<&str> = result.lines().collect();
    assert_eq!(lines.len(), 2, "expected 2 alpha lines, got: {result:?}");
    assert!(lines.iter().all(|l| l.contains("alpha")), "got: {result:?}");
}

/// X4: `--json-field key=value` keeps only matching JSON lines.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logs_json_field_filters_structured_lines() {
    let harness = TestHarness::start().await;

    let config = Config::parse(
        r#"
        [app.jsonlogger]
        script = "echo '{\"level\":\"error\",\"msg\":\"boom\"}'; echo '{\"level\":\"info\",\"msg\":\"fine\"}'; echo plain-text"
    "#,
    )
    .unwrap();

    harness.client.apply(&config).await.unwrap();
    let options = LogOptions {
        json_field: Some(("level".to_string(), "error".to_string())),
        ..LogOptions::default()
    };
    let result = harness.wait_for_logs("jsonlogger", &options, 1).await;

    let lines: Vec<&str> = result.lines().collect();
    assert_eq!(lines.len(), 1, "expected 1 error line, got: {result:?}");
    assert!(lines[0].contains("boom"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logs_follow_returns_output_for_completed_job() {
    let harness = TestHarness::start().await;

    // Deploy a job (not an app). Its run finishes on the common job
    // lifecycle, which lets the follow terminate.
    let config = Config::parse(
        r#"
        [job.echoer2]
        runtime = "process"
        exec = "/bin/sh"
        command = [ "-c", "echo follow-line1; echo follow-line2"]
    "#,
    )
    .unwrap();

    harness.client.apply(&config).await.unwrap();

    harness
        .wait_for_instance("echoer2", JOB_COMPLETION_WAIT, |status| {
            status.state == "stopped"
        })
        .await;

    let logs = tokio::time::timeout(Duration::from_secs(5), async {
        let response = reqwest::Client::new()
            .get(format!(
                "{}/v1/logs/echoer2/default?follow=true",
                harness.client.base_url()
            ))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        response.text().await.unwrap()
    })
    .await
    .expect("common run follow did not close");
    assert!(logs.contains("follow-line1"), "{logs}");
    assert!(logs.contains("follow-line2"), "{logs}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_runs_command_and_returns_output() {
    let harness = TestHarness::start().await;

    // Deploy a long-running app so it stays in Running state
    let config = Config::parse(
        r#"
        [app.sleeper]
        script = "exec sleep 60"
    "#,
    )
    .unwrap();

    harness.client.apply(&config).await.unwrap();

    let output = harness
        .client
        .exec(
            "sleeper",
            "default",
            &["echo".to_string(), "hello".to_string()],
        )
        .await
        .unwrap();

    assert_eq!(output.output.trim(), "hello");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_nonexistent_app_returns_error() {
    let harness = TestHarness::start().await;

    let result = harness
        .client
        .exec("nope", "default", &["echo".to_string()])
        .await;

    assert!(result.is_err(), "expected error for nonexistent app");
}

/// #914: a volume app runs an image, so it needs a container runtime. The
/// process runtime used to "deploy" it by running its command on the host
/// with no mount at all; now it refuses it and says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_app_is_refused_for_want_of_a_container_runtime() {
    let harness = TestHarness::start().await;

    let dir = tempfile::tempdir().unwrap();
    let host_path = dir.path().join("data");
    std::fs::create_dir_all(&host_path).unwrap();

    let config = Config::parse(&format!(
        r#"
        [app.volapp]
        image = "test:v1"
        command = ["sleep", "60"]

        [[app.volapp.volumes]]
        path = "/data"
        source = "{}"
    "#,
        host_path.display()
    ))
    .unwrap();

    let error = harness.client.apply(&config).await.unwrap_err().to_string();
    assert!(
        error.contains("default__volapp-0")
            && error.contains("needs a container runtime to run image test:v1"),
        "{error}"
    );

    // Status answers from the snapshot the agent loop publishes after each
    // turn, so the turn that failed the instance may not have published yet
    // when the apply returns (#1723).
    // A hang guard: the failure is a state that never comes (#2955).
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let statuses = harness.client.status().await.unwrap();
        assert_eq!(statuses[0].app_name, "volapp");
        if statuses[0].state == "failed" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "volapp is still {}",
            statuses[0].state
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// #2599: a host app listens on its `port` on the node itself. The default
/// surge-first rollout started v2 while v1 still held the port, v2 exited
/// with "Address already in use", and the health wait, asking that port,
/// heard v1. A host app with a port rolls stop-first, so v2 gets the port.
///
/// #3030: the port is leased from the test range, not taken from `bind(0)`
/// and released, which on macOS can leave another process's `127.0.0.1`
/// listener answering on it. And v1 gets a generous wait to pass its health
/// check, which on a loaded host includes `testapp`'s cold start, before a
/// tight one for its answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_replica_host_app_with_a_fixed_port_redeploys() {
    let port = reliaburger::testkit::ports::reserve_port_block(1).unwrap();
    // The pre-stop hook holds the old instance (and its port) for a second
    // once its retirement starts, so a replacement started beside it is
    // sure to find the port taken.
    let version = |version: &str| {
        Config::parse(&format!(
            r#"
            [app.web]
            script = "exec {testapp} --mode healthy --port {port}"
            port = {port}
            env = {{ VERSION = "{version}" }}
            pre_stop = ["/bin/sh", "-c", "sleep 1"]

            [app.web.health]
            path = "/healthz"
            interval = 1
            timeout = 1

            [app.web.deploy]
            health_timeout = "20s"
            drain_timeout = "0s"
        "#,
            testapp = env!("CARGO_BIN_EXE_testapp"),
        ))
        .unwrap()
    };
    let served = || async {
        let reply = reqwest::get(format!("http://127.0.0.1:{port}/env/VERSION"))
            .await
            .ok()?;
        reply.text().await.ok()
    };
    let harness = TestHarness::start().await;

    harness.client.apply(&version("v1")).await.unwrap();
    // A hang guard only: a healthy host returns at the first passing probe.
    // 45 s leaves this test's own failure, with the node's status, inside
    // nextest's termination.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
    loop {
        let ready = harness.client.status().await.is_ok_and(|instances| {
            !instances.is_empty() && instances.iter().all(|instance| instance.is_ready())
        });
        if ready {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "v1 never became ready: {:?}",
            harness.client.status().await
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while served().await.as_deref() != Some("v1") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "a ready v1 never served: {:?}",
            harness.client.status().await
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    harness
        .client
        .apply(&version("v2"))
        .await
        .expect("the redeploy of a one-replica app with a fixed port failed");
    assert_eq!(
        served().await.as_deref(),
        Some("v2"),
        "the deploy finished without v2 serving on its port"
    );
    let statuses = harness.client.status().await.unwrap();
    assert_eq!(statuses.len(), 1, "one replica, one instance: {statuses:?}");
    assert_eq!(
        statuses[0].restart_count, 0,
        "v2 failed to start beside v1 and was restarted: {statuses:?}"
    );
}

/// X3 regression: `relish rollback` used to only print advice. The
/// server now redeploys the previous successful spec, and the deploy
/// history carries the spec needed to do so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_redeploys_the_previous_spec() {
    let harness = TestHarness::start().await;
    let http = reqwest::Client::new();

    // Deploy v1, then v2 (a redeploy of the same app, new command).
    let v1 = Config::parse(
        r#"
        [app.svc]
        script = "echo VERSION-ONE; sleep 300"
    "#,
    )
    .unwrap();
    harness.client.apply(&v1).await.unwrap();

    let v2 = Config::parse(
        r#"
        [app.svc]
        script = "echo VERSION-TWO; sleep 300"
    "#,
    )
    .unwrap();
    harness.client.apply(&v2).await.unwrap();

    // History should hold both, with specs attached.
    let history: serde_json::Value = http
        .get(format!(
            "{}/v1/deploys/history/svc",
            harness.client.base_url()
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let entries = history["history"].as_array().unwrap();
    assert!(entries.len() >= 2, "expected v1 + v2 in history");
    assert!(
        entries.iter().all(|e| e["spec"].is_object()),
        "history entries must carry the spec for rollback"
    );

    // Roll back: redeploys v1's spec.
    harness.client.rollback("svc", "default").await.unwrap();

    // The newest history entry is now v1 again.
    let history: serde_json::Value = http
        .get(format!(
            "{}/v1/deploys/history/svc",
            harness.client.base_url()
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let entries = history["history"].as_array().unwrap();
    let newest = entries.last().unwrap();
    assert_eq!(
        newest["spec"]["script"].as_str(),
        Some("echo VERSION-ONE; sleep 300"),
        "rollback should have redeployed v1: {newest}"
    );
}

/// Rollback with no prior version is a clean 404, not a panic.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_without_history_returns_not_found() {
    let harness = TestHarness::start().await;

    let config = Config::parse(
        r#"
        [app.only]
        script = "exec sleep 300"
    "#,
    )
    .unwrap();
    harness.client.apply(&config).await.unwrap();

    // Only one deploy: nothing to roll back to.
    let err = harness
        .client
        .rollback("only", "default")
        .await
        .unwrap_err();
    match err {
        reliaburger::relish::RelishError::ApiError { status, .. } => {
            assert_eq!(status, 404);
        }
        other => panic!("expected 404 ApiError, got {other:?}"),
    }
}

/// L14 regression: a Kill fault used to only insert a registry entry —
/// it killed nothing. Now it actually sends SIGKILL to the instance.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kill_fault_actually_kills_the_instance() {
    use reliaburger::smoker::types::{FaultRequest, FaultType};

    let harness = TestHarness::start().await;

    // Two replicas so killing one leaves a survivor — the replica-minimum
    // safety rail (M1) refuses a Kill that would take out a service's last
    // replica, so a single-replica victim can't be killed by design.
    let config = Config::parse(
        r#"
        [app.victim]
        script = "exec sleep 600"
        replicas = 2
    "#,
    )
    .unwrap();
    harness.client.apply(&config).await.unwrap();

    // Wait until both replicas have live PIDs.
    let mut pids_before: Vec<u32> = Vec::new();
    // Hang guards here and below: processes start and die in milliseconds, but
    // a busy host can stretch that, and the failure is never (#2955).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while tokio::time::Instant::now() < deadline {
        pids_before = harness
            .client
            .status()
            .await
            .unwrap()
            .iter()
            .filter(|s| s.app_name == "victim")
            .filter_map(|s| s.pid)
            .collect();
        if pids_before.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        pids_before.len(),
        2,
        "both victim replicas should have pids"
    );

    // Kill one of the two replicas — within the safety budget (one survives).
    let fault = FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: FaultType::Kill { count: 1 },
        target_service: "victim".into(),
        namespace: None,
        target_instance: None,
        target_node: None,
        duration: Duration::from_secs(5),
        injected_by: "test".into(),
        reason: Some("kill test".into()),
        include_leader: false,
        override_safety: false,
        acknowledged: true,
    };
    harness.client.inject_fault(&fault).await.unwrap();

    // At least one of the original PIDs must be dead (the supervisor may
    // restart with a NEW pid, but the killed process is gone).
    let killed = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut ok = false;
        while tokio::time::Instant::now() < deadline {
            // kill -0 to an old pid: an error means it's gone.
            let any_dead = pids_before.iter().any(|pid| libc_kill(*pid as i32, 0) != 0);
            if any_dead {
                ok = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        ok
    };
    assert!(
        killed,
        "no victim process among {pids_before:?} died after the Kill fault"
    );
}

/// #2841, #2842, #2843: a fault on an app is on that app's own `wtf`
/// findings, scoped or not, with who injected it and when, and a scoped
/// diagnosis of another app leaves it out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wtf_puts_a_kill_on_the_app_it_hit_and_only_there() {
    use reliaburger::relish::wtf;
    use reliaburger::smoker::types::{FaultRequest, FaultType};

    let harness = TestHarness::start().await;
    // Two replicas, so the replica-minimum rail lets one be killed.
    let config = Config::parse(
        r#"
        [app.victim]
        script = "exec sleep 600"
        replicas = 2

        [app.bystander]
        script = "exec sleep 600"
    "#,
    )
    .unwrap();
    harness.client.apply(&config).await.unwrap();
    // A hang guard: the failure is replicas that never start (#2955).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let running = harness
            .client
            .status()
            .await
            .unwrap()
            .iter()
            .filter(|status| status.pid.is_some())
            .count();
        if running == 3 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "three instances never ran"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let fault = FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: FaultType::Kill { count: 1 },
        target_service: "victim".into(),
        namespace: None,
        target_instance: None,
        target_node: None,
        duration: Duration::from_secs(5),
        injected_by: "test".into(),
        reason: Some("wtf link test".into()),
        include_leader: false,
        override_safety: false,
        acknowledged: true,
    };
    let injected = harness.client.inject_fault(&fault).await.unwrap();

    // A kill stays listed for ten seconds, long enough to ask twice.
    let inputs = wtf::collect(&harness.client, Some("victim")).await.unwrap();
    let observed = inputs.cluster.faults.value().expect("fault evidence");
    assert_eq!(observed[0].reason.as_deref(), Some("wtf link test"));
    assert!(observed[0].started_at.is_some(), "{observed:?}");
    let report = wtf::diagnose(&inputs);
    let on_app = report
        .warnings
        .iter()
        .find(|finding| finding.id == "fault-on-app")
        .unwrap_or_else(|| panic!("no fault-on-app finding: {report:#?}"));
    assert_eq!(on_app.affected_resource, "app.victim/default");
    assert!(
        on_app.title.starts_with(&format!(
            "victim's instances were killed by fault {}, injected by ",
            injected.id
        )),
        "{}",
        on_app.title
    );

    let elsewhere = wtf::diagnose(
        &wtf::collect(&harness.client, Some("bystander"))
            .await
            .unwrap(),
    );
    assert!(
        elsewhere
            .warnings
            .iter()
            .all(|finding| finding.id != "active-faults" && finding.id != "fault-on-app"),
        "{elsewhere:#?}"
    );
}

/// L14: eBPF-only network faults are rejected honestly when eBPF isn't
/// loaded, instead of being recorded as active while injecting nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn network_fault_without_ebpf_is_rejected_not_faked() {
    use reliaburger::smoker::types::{FaultRequest, FaultType};

    let harness = TestHarness::start().await;
    let config = Config::parse(
        r#"
        [app.svc]
        script = "exec sleep 600"
    "#,
    )
    .unwrap();
    harness.client.apply(&config).await.unwrap();
    // A hang guard: the failure is an instance that's never ready (#2955).
    harness
        .wait_for_instance("svc", Duration::from_secs(30), |status| status.is_ready())
        .await;

    let fault = FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: FaultType::Delay {
            delay_ns: 100_000_000,
            jitter_ns: 0,
            source_app: None,
        },
        target_service: "svc".into(),
        namespace: None,
        target_instance: None,
        target_node: None,
        duration: Duration::from_secs(5),
        injected_by: "test".into(),
        reason: None,
        include_leader: false,
        override_safety: false,
        acknowledged: true,
    };
    let result = harness.client.inject_fault(&fault).await;
    assert!(
        result.is_err(),
        "a network fault without eBPF should be rejected, not silently accepted"
    );

    // And it must NOT be recorded as an active fault.
    let active = harness.client.list_faults().await.unwrap();
    assert!(
        active.is_empty(),
        "rejected fault must not appear in the active list: {active:?}"
    );
}

// Minimal FFI to `kill(2)` for the liveness probe above (no extra crate).
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}
fn libc_kill(pid: i32, sig: i32) -> i32 {
    unsafe { kill(pid, sig) }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn common_live_follow_tails_the_selected_run_without_replaying_earlier_lines() {
    let harness = TestHarness::start().await;
    let root = tempfile::tempdir().unwrap();
    let ready = root.path().join("ready");
    let release = root.path().join("release");
    let mut config = Config::parse("[job.live-run]\nruntime='process'\nexec='/bin/sh'").unwrap();
    config.job.get_mut("live-run").unwrap().command = Some(vec![
        "-c".into(),
        format!(
            "echo old-first; echo old-last; touch '{}'; while [ ! -e '{}' ]; do sleep 0.02; done; echo live-next",
            ready.display(),
            release.display()
        ),
    ]);
    harness.client.apply(&config).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ready.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let run = harness
        .client
        .status()
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.app_name == "live-run")
        .unwrap();
    assert!(run.id.starts_with("run-"));
    assert!(run.pid.is_some());
    let response = reqwest::Client::new()
        .get(format!(
            "{}/v1/logs/live-run/default?follow=true&tail=1&instance={}",
            harness.client.base_url(),
            run.id
        ))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let mut stream = response.bytes_stream();
    let first = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    std::fs::write(&release, "release").unwrap();
    let output = tokio::time::timeout(Duration::from_secs(5), async {
        let mut bytes = first.to_vec();
        while let Some(chunk) = stream.next().await {
            bytes.extend_from_slice(&chunk.unwrap());
        }
        String::from_utf8(bytes).unwrap()
    })
    .await
    .unwrap();
    assert!(!output.contains("old-first"), "{output}");
    assert_eq!(output.matches("old-last").count(), 1, "{output}");
    assert_eq!(output.matches("live-next").count(), 1, "{output}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_common_run_logs_are_available_without_a_log_store() {
    let harness = TestHarness::start().await;
    let config = Config::parse(
        "[job.selected]\nruntime='process'\nexec='/bin/sh'\ncommand=['-c','echo selected-output']",
    )
    .unwrap();
    harness.client.apply(&config).await.unwrap();
    let run = harness
        .wait_for_instance("selected", JOB_COMPLETION_WAIT, |row| {
            row.state == "stopped"
        })
        .await;
    let logs = harness
        .client
        .logs(
            "selected",
            "default",
            &LogOptions {
                instance: Some(run.id),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(logs.contains("selected-output"), "{logs}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_apps_and_common_definitions_cannot_share_a_logical_identity() {
    let harness = TestHarness::start().await;
    harness
        .client
        .apply(&Config::parse("[app.app-first]\nscript='exec sleep 30'").unwrap())
        .await
        .unwrap();
    let result = harness
        .client
        .apply(&Config::parse("[job.app-first]\nruntime='process'\nexec='/usr/bin/true'").unwrap())
        .await;
    assert!(
        result.is_err(),
        "a common job aliased an existing standalone application"
    );
    harness
        .client
        .apply(&Config::parse("[job.job-first]\nruntime='process'\nexec='/usr/bin/true'").unwrap())
        .await
        .unwrap();
    harness
        .wait_for_instance("job-first", JOB_COMPLETION_WAIT, |row| {
            row.state == "stopped"
        })
        .await;
    let result = harness
        .client
        .apply(&Config::parse("[app.job-first]\nscript='exec sleep 30'").unwrap())
        .await;
    assert!(
        result.is_err(),
        "an application aliased a retained common definition"
    );
}
