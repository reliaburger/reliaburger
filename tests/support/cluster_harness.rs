//! Shared in-process cluster harness for integration tests.
//!
//! Starts a real `BunAgent` over `ProcessGrill` with its HTTP API on an
//! ephemeral port, and hands back a `BunClient` pointed at it. Everything a
//! test starts is owned here and torn down on `Drop`, including while
//! unwinding from a panic.
//!
//! Lives in `tests/support/` rather than inside one test file because
//! Phase 15's `relish test` machinery needs the same fixture: a real agent,
//! a real API, no cluster. Included with
//! `#[path = "support/cluster_harness.rs"] mod cluster_harness;`.
//!
//! Some helpers are used by one caller today and exist for the next; the
//! module allows dead code rather than making every consumer import
//! everything.
#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

#[path = "process_scratch.rs"]
mod process_scratch;

use reliaburger::bun::agent::InstanceStatus;
use reliaburger::bun::agent::{AgentCommand, BunAgent};
use reliaburger::bun::api;
use reliaburger::config::Config;
use reliaburger::grill::port::PortAllocator;
use reliaburger::grill::process::ProcessGrill;
use reliaburger::relish::client::{BunClient, LogOptions};
use tokio::sync::{RwLock, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// How long a test waits for a short job to finish.
///
/// A job's run is durable at every step: the apply, the leader's grant, the
/// node's fence and grant files, its ledger and output, and the result each
/// fsync before the next step starts: about thirty `F_FULLFSYNC`s in a row on
/// macOS. Alone the wait takes about 0.3 s. While other processes flush the
/// same disk, each flush, and each file create or rename behind one, can wait
/// hundreds of milliseconds (#809): with 32 copies of `job_runs_to_completion`
/// beside 100 busy loops and 12 flushing loops on a 12-core Mac, half the runs
/// missed the old 3 s, and whole runs took up to 13.3 s. Thirty seconds is
/// more than twice the worst of those. A job that never runs
/// still fails, later, naming the state it was stuck in.
pub const JOB_COMPLETION_WAIT: Duration = Duration::from_secs(30);

/// Test harness: starts a real agent with ProcessGrill on an ephemeral port.
pub struct TestHarness {
    pub client: BunClient,
    pub cmd_tx: mpsc::Sender<AgentCommand>,
    shutdown: CancellationToken,
    agent_task: Option<JoinHandle<()>>,
    server_task: Option<JoinHandle<()>>,
}

impl TestHarness {
    pub async fn start() -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(256);
        let shutdown = CancellationToken::new();

        let grill = ProcessGrill::new();
        let port_allocator = PortAllocator::new(40000, 41000);
        let agent_shutdown = shutdown.clone();
        let mut agent = BunAgent::new(
            reliaburger::grill::AnyGrill::Process(grill),
            port_allocator,
            cmd_rx,
            agent_shutdown,
        );
        let volumes = tempfile::tempdir().unwrap();
        agent.set_volumes_dir(volumes.path().to_path_buf());
        // The process runtime runs only host workloads (#914), so fixture apps
        // are `script` apps through `/bin/sh`.
        agent.set_process_config(
            reliaburger::config::process_workloads::ProcessWorkloadsConfig {
                allowed_binaries: vec!["/bin/sh".into()],
                mount_isolation: false,
            },
        );
        // Tests mount host paths from their own temp directories; the
        // managed volumes directory stays off limits, as on a real node.
        agent.set_host_path_policy(reliaburger::bun::host_paths::HostPathPolicy::new(
            vec![std::env::temp_dir()],
            vec![volumes.path().to_path_buf()],
        ));
        let deploy_history = agent.deploy_history_handle();
        let status_reader = agent.status_reader();
        let event_store = Arc::new(RwLock::new(reliaburger::bun::events::EventStore::new()));
        agent.set_event_store(Arc::clone(&event_store));

        // Not a `TempDir`: the agent and the leader loop outlive the
        // harness, and wrote the tasks again after it was deleted (#3039).
        let jobs = process_scratch::process_scratch_dir();
        let runner = agent.delegated_task_runner(&jobs).unwrap();
        let node = reliaburger::bun::task_array_node::TaskArrayNode::new(
            reliaburger::bun::task_array_node::TaskArrayNodeConfig {
                audit_dir: None,
                root: jobs.join("tasks"),
                policy: reliaburger::config::process_workloads::ProcessWorkloadsConfig {
                    allowed_binaries: ["/bin/echo", "/bin/false", "/bin/sh", "/usr/bin/true"]
                        .into_iter()
                        .map(Into::into)
                        .collect(),
                    mount_isolation: false,
                },
                default_concurrency: 8,
                backoff: (Duration::from_millis(1), Duration::from_millis(5)),
                group_commit: Default::default(),
            },
            reliaburger::bun::task_array_node::NodeRunner::Owned(Box::new(runner)),
        )
        .with_budget(agent.execution_budget());
        let service = Arc::new(
            reliaburger::bun::task_array_leader::TaskArrayService::with_timings(
                Some(Arc::new(node)),
                Duration::from_millis(20),
                Duration::from_secs(30),
            )
            .with_storage(&jobs)
            .await
            .unwrap(),
        );
        let agent_task = tokio::spawn(async move {
            agent.run().await;
            drop(agent);
            drop(volumes);
        });

        // Bind API to ephemeral port
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let static_capabilities = reliaburger::bun::capabilities::StaticCapabilities {
            test_policy: reliaburger::testkit::safety::ClusterTestPolicy {
                safety_class: reliaburger::testkit::safety::ClusterSafetyClass::Development,
                allowed_operations: std::collections::BTreeSet::from([
                    reliaburger::testkit::safety::OperationPermission::InjectWorkloadFaults,
                ]),
                ..reliaburger::testkit::safety::ClusterTestPolicy::default()
            },
            ..reliaburger::bun::capabilities::StaticCapabilities::default()
        };
        let app = api::router_with_upgrade(
            cmd_tx.clone(),
            None,
            None,
            Some(deploy_history),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            9117,
            Some(event_store),
            None,
            None,
            "default".to_string(),
            None,
            reliaburger::bun::build_runner::BuildSettings::with_timeout(900),
            reliaburger::cluster::ClusterHttp::plaintext(),
            5050,
            "http",
            256 * 1024 * 1024,
            false,
            static_capabilities,
            reliaburger::bun::readiness::ReadinessTracker::new(),
            None,
            None,
            Some(status_reader),
            Some(service),
            None,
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

        // Wait for API readiness. A bounded predicate reports a useful
        // failure instead of letting the first unrelated request fail.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if client.health().await.is_ok() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "test API did not become ready"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        Self {
            client,
            cmd_tx,
            shutdown,
            agent_task: Some(agent_task),
            server_task: Some(server_task),
        }
    }

    pub async fn wait_for_instance(
        &self,
        app_name: &str,
        timeout: Duration,
        predicate: impl Fn(&InstanceStatus) -> bool,
    ) -> InstanceStatus {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let statuses = self.client.status().await.unwrap();
            let seen: Vec<String> = statuses
                .iter()
                .filter(|status| status.app_name == app_name)
                .map(|status| format!("{} {}", status.id, status.state))
                .collect();
            if let Some(status) = statuses
                .into_iter()
                .find(|status| status.app_name == app_name && predicate(status))
            {
                return status;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{app_name} did not reach the expected state before {timeout:?}; last seen: {seen:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub async fn wait_for_logs(
        &self,
        app_name: &str,
        options: &LogOptions,
        minimum_lines: usize,
    ) -> String {
        // A hang guard: a shell spawn and its log capture take milliseconds,
        // but each runs a process and writes a file on a host that may be
        // busy, and the failure is lines that never come (#2955).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(logs) = self.client.logs(app_name, "default", options).await
                && logs.lines().count() >= minimum_lines
            {
                return logs;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{app_name} did not produce {minimum_lines} log line(s)"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Deploy a config that runs a TestApp on the given port.
    pub fn config_for_test_app(port: u16) -> Config {
        Config::parse(&format!(
            r#"
            [app.testapp]
            script = "exec sleep 86400"
            port = {port}

            [app.testapp.health]
            path = "/healthz"
            interval = 1
            timeout = 1
            threshold_unhealthy = 2
            threshold_healthy = 1
            # Restart after 3 s of failure, not the default 60 s (#634), so the
            # wall-clock restart tests finish inside their waits.
            restart_after = 3
        "#
        ))
        .unwrap()
    }

    pub fn config_no_health() -> Config {
        Config::parse(
            r#"
            [app.worker]
            script = "exec sleep 86400"
        "#,
        )
        .unwrap()
    }
}

impl Drop for TestHarness {
    fn drop(&mut self) {
        self.shutdown.cancel();

        // Every test in this file uses Tokio's multi-thread runtime. Waiting
        // here gives Bun time to stop ProcessGrill children before the runtime
        // disappears; this also runs while a test is unwinding after a panic.
        for mut task in [self.agent_task.take(), self.server_task.take()]
            .into_iter()
            .flatten()
        {
            let completed = tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(async {
                    tokio::time::timeout(Duration::from_secs(5), &mut task)
                        .await
                        .is_ok()
                })
            });
            if !completed {
                task.abort();
            }
        }
    }
}
