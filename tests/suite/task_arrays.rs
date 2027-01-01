//! Task arrays through the real API, Raft and node executor (million-jobs
//! plan, M5).
//!
//! One node with its API on an ephemeral port: `POST /v1/batch/array`
//! registers the array (through a single-node council, or in memory when
//! standalone), the leader loop syncs the node's own executor, and
//! `GET /v1/batch/{id}` shows the array's summary. The executor runs real
//! processes where the test is about processes, and the fake runner where
//! it's about numbers.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use reliaburger::bun::api;
use reliaburger::bun::task_array_leader::{CronClock, TaskArrayService};
use reliaburger::bun::task_array_node::{NodeRunner, TaskArrayNode, TaskArrayNodeConfig};
use reliaburger::bun::task_executor::{AttemptOutcome, FakeRunner, ProcessRunner};
use reliaburger::bun::task_ledger::GroupCommit;
use reliaburger::config::process_workloads::ProcessWorkloadsConfig;
use reliaburger::council::log_store::MemLogStore;
use reliaburger::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
use reliaburger::council::node::CouncilNode;
use reliaburger::council::state_machine::CouncilStateMachine;
use reliaburger::council::types::{CouncilConfig, CouncilNodeInfo};
use reliaburger::meat::job_capability::JobCapabilities;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::raft_writes;
use crate::task_harness::TestTasks;

/// The live members the leader's API sees, as `bun` builds them from gossip.
type Members = Arc<tokio::sync::RwLock<Vec<api::NodeMembershipInfo>>>;

/// The nodes' reports as the leader's aggregator publishes them.
type Reports = tokio::sync::watch::Receiver<reliaburger::reporting::aggregator::AggregatedState>;

const SHELL: &str = "/bin/sh";
const NODE: &str = "node-1";
/// Finished runs stay readable this long unless a test shortens it.
const RETENTION: Duration = Duration::from_secs(3600);

struct Harness {
    base_url: String,
    http: reqwest::Client,
    council: Option<Arc<CouncilNode>>,
    /// The council's Raft log, so a test can read what was written.
    council_log: Option<MemLogStore>,
    /// The job capabilities this harness's node advertises (#788).
    job_capabilities: JobCapabilities,
    /// The node's data. Not a `TempDir`: the leader loop and the executor
    /// outlive the harness and would write their files again after it was
    /// deleted, so it lasts until the test process exits (#3039).
    data: std::path::PathBuf,
    _tasks: TestTasks,
}

struct Options {
    council: bool,
    runner: NodeRunner,
    allowed: Vec<&'static str>,
    slots: u32,
    retention: Duration,
    /// `[process_workloads] mount_isolation`, which keeps host arrays off
    /// the node (#714). Off unless a test is about it.
    mount_isolation: bool,
}

impl Options {
    fn processes(council: bool) -> Self {
        Self {
            council,
            runner: NodeRunner::Process(ProcessRunner::default()),
            allowed: vec![SHELL],
            slots: 8,
            retention: RETENTION,
            mount_isolation: false,
        }
    }
}

async fn single_node_leader() -> (Arc<CouncilNode>, MemLogStore) {
    let log = MemLogStore::new();
    let router = InMemoryRaftRouter::new();
    let network = InMemoryRaftNetworkFactory::new(1, router.clone());
    let config = CouncilConfig {
        heartbeat_interval_ms: 50,
        election_timeout_min_ms: 150,
        election_timeout_max_ms: 400,
        snapshot_threshold: 1000,
        max_in_snapshot_log_to_keep: 500,
    };
    let node = CouncilNode::new(
        1,
        config,
        network,
        log.clone(),
        CouncilStateMachine::new(),
        None,
    )
    .await
    .unwrap();
    router.register(1, &node).await;
    let mut members = BTreeMap::new();
    members.insert(
        1u64,
        CouncilNodeInfo::new("127.0.0.1:9001".parse().unwrap(), NODE.to_string()),
    );
    node.initialize(members).await.unwrap();
    let node = Arc::new(node);
    crate::cluster_support::wait_until_leading(&node).await;
    (node, log)
}

impl Harness {
    async fn start(options: Options) -> Self {
        Self::start_with_tokens(options, None).await
    }

    async fn start_with_tokens(
        options: Options,
        tokens: Option<reliaburger::sesame::auth::TokenStore>,
    ) -> Self {
        Self::start_with_worker_files(options, tokens, |_| {}).await
    }

    async fn start_with_worker_files(
        options: Options,
        tokens: Option<reliaburger::sesame::auth::TokenStore>,
        prepare: impl FnOnce(&std::path::Path),
    ) -> Self {
        let data = crate::process_scratch::process_scratch_dir();
        prepare(&data);
        Self::start_in(options, tokens, data).await
    }

    async fn start_in(
        options: Options,
        tokens: Option<reliaburger::sesame::auth::TokenStore>,
        data: std::path::PathBuf,
    ) -> Self {
        Self::start_in_with_cron_clock(options, tokens, data, CronClock::System, None, None).await
    }

    /// A harness whose leader sees `membership` as the cluster's live
    /// members, as `bun` builds it from gossip.
    async fn start_with_membership(options: Options, membership: Members) -> Self {
        Self::start_in_with_cron_clock(
            options,
            None,
            crate::process_scratch::process_scratch_dir(),
            CronClock::System,
            Some(membership),
            None,
        )
        .await
    }

    /// A harness whose leader reads the nodes' reports from `reports`, as
    /// `bun` aggregates them from every node.
    async fn start_with_reports(options: Options, reports: Reports) -> Self {
        Self::start_in_with_cron_clock(
            options,
            None,
            crate::process_scratch::process_scratch_dir(),
            CronClock::System,
            None,
            Some(reports),
        )
        .await
    }

    /// A harness whose leader fires cron schedules at `clock`'s time.
    async fn start_with_cron_clock(options: Options, clock: CronClock) -> Self {
        Self::start_in_with_cron_clock(
            options,
            None,
            crate::process_scratch::process_scratch_dir(),
            clock,
            None,
            None,
        )
        .await
    }

    async fn start_in_with_cron_clock(
        options: Options,
        tokens: Option<reliaburger::sesame::auth::TokenStore>,
        data: std::path::PathBuf,
        cron_clock: CronClock,
        membership: Option<Members>,
        reports: Option<Reports>,
    ) -> Self {
        let shutdown = CancellationToken::new();
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        // No agent: task arrays don't go through it. Holding the receiver
        // keeps the API's background loops alive until shutdown.
        let agent_shutdown = shutdown.clone();
        let agent = tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = agent_shutdown.cancelled() => return,
                    command = cmd_rx.recv() => match command {
                        Some(reliaburger::bun::agent::AgentCommand::CurrentResources { response }) => { let _ = response.send(Vec::new()); }
                        Some(reliaburger::bun::agent::AgentCommand::Status { response }) => { let _ = response.send(Vec::new()); }
                        Some(reliaburger::bun::agent::AgentCommand::DeployOperations { response }) => { let _ = response.send(reliaburger::bun::deploy_operations::DeployOperationSnapshot { active_deploys: Vec::new(), history: Vec::new() }); }
                        Some(_) => {}, None => return,
                    },
                }
            }
        });

        let node = TaskArrayNode::new(
            TaskArrayNodeConfig {
                audit_dir: None,
                root: data.join("task-arrays"),
                policy: ProcessWorkloadsConfig {
                    allowed_binaries: options.allowed.iter().map(PathBuf::from).collect(),
                    mount_isolation: options.mount_isolation,
                },
                default_concurrency: options.slots,
                backoff: (Duration::from_millis(1), Duration::from_millis(5)),
                group_commit: GroupCommit {
                    interval: Duration::from_millis(10),
                    max_records: 4096,
                },
            },
            options.runner,
        );
        let job_capabilities = node.job_capabilities();
        let service = Arc::new(
            TaskArrayService::with_timings(
                Some(Arc::new(node)),
                Duration::from_millis(50),
                Duration::from_secs(30),
            )
            .with_retention(options.retention)
            .with_cron_clock(cron_clock)
            .with_storage(&data)
            .await
            .unwrap(),
        );
        let (council, council_log) = if options.council {
            let (council, log) = single_node_leader().await;
            (Some(council), Some(log))
        } else {
            (None, None)
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = api::router_with_upgrade(
            cmd_tx,
            None,
            None,
            None,
            None,
            None,
            council.clone(),
            tokens,
            None,
            None,
            membership,
            None,
            None,
            port,
            None,
            None,
            reports,
            "default".to_string(),
            Some(NODE.to_string()),
            reliaburger::bun::build_runner::BuildSettings::with_timeout(900),
            reliaburger::cluster::ClusterHttp::plaintext(),
            5050,
            "http",
            256 * 1024 * 1024,
            false,
            reliaburger::bun::capabilities::StaticCapabilities::default(),
            reliaburger::bun::readiness::ReadinessTracker::new(),
            None,
            None,
            None,
            Some(service),
            None,
        );
        let server_shutdown = shutdown.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { server_shutdown.cancelled().await })
                .await
                .ok();
        });
        Self {
            base_url: format!("http://127.0.0.1:{port}"),
            http: reqwest::Client::new(),
            council,
            council_log,
            job_capabilities,
            data,
            _tasks: TestTasks::new(shutdown, vec![agent, server]),
        }
    }

    async fn submit(&self, body: Value) -> (u16, Value) {
        let response = self
            .http
            .post(format!("{}/v1/batch/array", self.base_url))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn submit_ok(&self, body: Value) -> u64 {
        let (status, answer) = self.submit(body).await;
        assert_eq!(status, 202, "{answer}");
        answer["batch_id"].as_u64().unwrap()
    }

    async fn status(&self, batch_id: u64) -> Value {
        self.http
            .get(format!("{}/v1/batch/{batch_id}", self.base_url))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn wait_until(&self, batch_id: u64, secs: u64, done: impl Fn(&Value) -> bool) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        loop {
            let summary = self.status(batch_id).await;
            if done(&summary) {
                return summary;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "array {batch_id} not there in {secs}s: {summary}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn wait_done(&self, batch_id: u64, secs: u64) -> Value {
        self.wait_until(batch_id, secs, |s| s["done"] == true).await
    }

    async fn get(&self, path: &str) -> (u16, Vec<u8>) {
        let response = self
            .http
            .get(format!("{}{path}", self.base_url))
            .send()
            .await
            .unwrap();
        (
            response.status().as_u16(),
            response.bytes().await.unwrap().to_vec(),
        )
    }
}

fn shell_array(count: u32, chunk_size: u32, script: &str) -> Value {
    json!({
        "name": "render",
        "template": { "runtime":"process","exec": SHELL, "command": ["-c", script] },
        "spec": { "count": count, "chunk_size": chunk_size },
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_leader_snapshot_still_reconciles_old_worker_files() {
    let harness = Harness::start_with_worker_files(Options::processes(false), None, |root| {
        let orphan = root.join("task-arrays/999");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join("ledger"), b"old worker evidence").unwrap();
    })
    .await;
    let orphan = harness.data.join("task-arrays/999");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while orphan.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "an empty snapshot never reached the worker"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_array_of_processes_runs_to_completion_standalone() {
    let harness = Harness::start(Options::processes(false)).await;
    let batch_id = harness
        .submit_ok(shell_array(300, 50, "test -n \"$RELIABURGER_TASK_INDEX\""))
        .await;
    let summary = harness.wait_done(batch_id, 60).await;
    assert_eq!(summary["kind"], "array");
    assert_eq!(summary["status"], "Succeeded", "{summary}");
    assert_eq!(summary["succeeded"], 300);
    assert_eq!(summary["chunks_done"], 6);
    assert_eq!(summary["nodes"][0]["node"], NODE);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failures_are_counted_and_their_output_kept() {
    let harness = Harness::start(Options::processes(true)).await;
    let mut array = shell_array(40, 10, "echo out {index}; test {index} -ne 7");
    array["spec"]["max_attempts"] = json!(2);
    let batch_id = harness.submit_ok(array).await;
    let summary = harness.wait_done(batch_id, 60).await;
    assert_eq!(summary["status"], "CompletedWithFailures", "{summary}");
    assert_eq!(summary["succeeded"], 39);
    assert_eq!(summary["failed"], 1);
    assert_eq!(summary["retried"], 1);
    assert_eq!(summary["failed_indices"], json!([[7, 7]]));

    let (status, body) = harness
        .get(&format!("/v1/batch/{batch_id}/results?failed=true"))
        .await;
    assert_eq!(status, 200);
    let results: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        results["rows"],
        json!([{ "grant_attempt": 1, "index": 7, "attempts": 2, "succeeded": false, "not_run": false, "exit_code": 1, "run_ms": results["rows"][0]["run_ms"] }])
    );
    let (_, body) = harness
        .get(&format!("/v1/batch/{batch_id}/results?limit=5"))
        .await;
    let results: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(results["rows"].as_array().unwrap().len(), 5);
    assert_eq!(results["truncated"], true);

    let (status, body) = harness
        .get(&format!("/v1/batch/{batch_id}/tasks/7/logs"))
        .await;
    assert_eq!(status, 200);
    assert_eq!(body, b"out 7\n");
    let (status, _) = harness
        .get(&format!("/v1/batch/{batch_id}/tasks/3/logs"))
        .await;
    assert_eq!(status, 404, "succeeded tasks keep no output");
}

/// Tasks in the Raft-entry test: twenty default chunks of 1,024.
///
/// Raft entries follow chunks and leader ticks, not tasks, so this many
/// shows the ratio as well as 100,000 did. 100,000 fake tasks cost about
/// 4.4 s of CPU in a debug build, which took 56 s at a load average of 80
/// on a ten-core Mac and timed out at 60 s in a loaded `make test` (#896).
const RAFT_ENTRY_TASKS: u64 = 20_000;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_launch_failure_is_retried_with_its_cause_and_a_refusal_fails_once() {
    // #889: index 3's first launch fails as an image pull would during
    // registry churn, index 5's spec is refused, the rest just run.
    let harness = Harness::start(Options {
        council: true,
        runner: NodeRunner::Fake(FakeRunner::new(Duration::ZERO, |task| {
            match (task.index, task.attempt) {
                (3, 1) => AttemptOutcome::LaunchFailed {
                    reason: "registry leader refused proposal: 503".into(),
                },
                (5, _) => AttemptOutcome::Refused {
                    reason: "invalid image reference".into(),
                },
                _ => AttemptOutcome::Exited { code: 0 },
            }
        })),
        allowed: vec![SHELL],
        slots: 4,
        retention: RETENTION,
        mount_isolation: false,
    })
    .await;
    let mut array = shell_array(10, 5, "true");
    array["spec"]["max_attempts"] = json!(3);
    let batch_id = harness.submit_ok(array).await;
    let summary = harness.wait_done(batch_id, 60).await;
    assert_eq!(summary["status"], "CompletedWithFailures", "{summary}");
    assert_eq!(summary["succeeded"], 9);
    assert_eq!(summary["failed"], 1);
    assert_eq!(summary["failed_indices"], json!([[5, 5]]));
    // The leader accepted the chunk because the causes add up to the retries.
    assert_eq!(summary["retried"], 1);
    assert_eq!(summary["retry_causes"]["launch"], 1, "{summary}");

    let (status, body) = harness
        .get(&format!("/v1/batch/{batch_id}/results?failed=true"))
        .await;
    assert_eq!(status, 200);
    let results: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(results["rows"][0]["index"], 5);
    assert_eq!(results["rows"][0]["attempts"], 1, "a refusal was retried");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn twenty_thousand_tasks_cost_a_few_dozen_raft_entries() {
    let harness = Harness::start(Options {
        council: true,
        runner: NodeRunner::Fake(FakeRunner::new(Duration::ZERO, |task| {
            AttemptOutcome::Exited {
                code: i32::from(task.index % 1000 == 7 && task.attempt == 1),
            }
        })),
        allowed: vec![SHELL],
        slots: 64,
        retention: RETENTION,
        mount_isolation: false,
    })
    .await;
    let log = harness.council_log.clone().unwrap();
    let before = raft_writes::last_index(&log).await;

    let batch_id = harness
        .submit_ok(json!({
            "name": "many",
            "template": { "runtime":"process","exec": SHELL, "command": ["{index}"] },
            "spec": { "count": RAFT_ENTRY_TASKS },
        }))
        .await;
    let summary = harness.wait_done(batch_id, 50).await;
    assert_eq!(summary["status"], "Succeeded", "{summary}");
    assert_eq!(summary["succeeded"], RAFT_ENTRY_TASKS);
    assert_eq!(summary["retried"], RAFT_ENTRY_TASKS / 1000);
    assert_eq!(summary["chunks_done"], 20);

    // Registration plus at most one entry per sync that changed
    // something: never anywhere near one per task. Three entries per
    // thousand tasks is the budget 300 was for 100,000. The leader loop's
    // cron clock records each new minute on its own timer, so it isn't
    // counted against the array (#1331).
    let entries = raft_writes::writes_after(&log, before).await.len() as u64;
    let budget = RAFT_ENTRY_TASKS / 1000 * 3;
    assert!(
        entries <= budget,
        "{entries} Raft entries for {RAFT_ENTRY_TASKS} tasks, over {budget}"
    );
    eprintln!("task_arrays: {RAFT_ENTRY_TASKS} tasks through Raft in {entries} entries");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_an_array_stops_it() {
    let harness = Harness::start(Options {
        council: true,
        runner: NodeRunner::Fake(FakeRunner::new(Duration::from_secs(60), |_| {
            AttemptOutcome::Exited { code: 0 }
        })),
        allowed: vec![SHELL],
        slots: 4,
        retention: RETENTION,
        mount_isolation: false,
    })
    .await;
    let batch_id = harness.submit_ok(shell_array(1000, 100, "exit 0")).await;
    harness
        .wait_until(batch_id, 30, |s| s["nodes"][0]["counters"]["running"] == 4)
        .await;

    let response = harness
        .http
        .post(format!("{}/v1/batch/{batch_id}/cancel", harness.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 202);
    let summary = harness.wait_done(batch_id, 30).await;
    assert_eq!(summary["status"], "Cancelled", "{summary}");
    assert_eq!(summary["not_run"], 1000);
    assert_eq!(summary["succeeded"], 0);

    let response = harness
        .http
        .post(format!("{}/v1/batch/999/cancel", harness.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_submission_is_refused_with_the_reason() {
    let harness = Harness::start(Options::processes(true)).await;
    let (status, answer) = harness
        .submit(json!({
            "name": "images",
            "template": { "image": "alpine:3", "exec": SHELL, "command": ["true"] },
            "spec": { "count": 10 },
        }))
        .await;
    assert_eq!(status, 400);
    assert!(
        answer["error"].as_str().unwrap().contains("exec"),
        "{answer}"
    );

    let (status, answer) = harness.submit(shell_array(0, 10, "exit 0")).await;
    assert_eq!(status, 400);
    assert!(
        answer["error"].as_str().unwrap().contains("count"),
        "{answer}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_no_node_may_run_fails_with_the_nodes_reason() {
    let harness = Harness::start(Options {
        allowed: vec!["/usr/bin/true"],
        ..Options::processes(true)
    })
    .await;
    let batch_id = harness.submit_ok(shell_array(20, 10, "exit 0")).await;
    let summary = harness.wait_done(batch_id, 10).await;
    assert_eq!(summary["status"], "Failed", "{summary}");
    assert_eq!(summary["not_run"], 20, "nothing ran: {summary}");
    assert!(
        summary["unrunnable_reason"]
            .as_str()
            .unwrap()
            .contains("allowed_binaries"),
        "{summary}"
    );
    assert!(
        summary["nodes"][0]["refused"]
            .as_str()
            .unwrap()
            .contains("allowed_binaries")
    );
}

/// Linux turns `mount_isolation` on by default and task arrays can't run
/// host commands under it yet (#714). A host run must be refused at once,
/// with the reason, instead of sitting "running" until its deadline (#777).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_runs_under_mount_isolation_are_refused_with_the_reason() {
    // Standalone: this node is the only one, so admission refuses outright.
    let standalone = Harness::start(Options {
        mount_isolation: true,
        ..Options::processes(false)
    })
    .await;
    let started = tokio::time::Instant::now();
    let (status, answer) = standalone.submit(shell_array(20, 10, "exit 0")).await;
    assert_eq!(status, 422, "{answer}");
    let error = answer["error"].as_str().unwrap();
    assert!(error.contains("mount_isolation"), "{error}");
    let response = standalone
        .http
        .post(format!("{}/v1/jobs/runs", standalone.base_url))
        .json(&json!({"name":"single","definition":{"template":{"runtime":"process","exec":SHELL,"command":["-c","exit 0"]}}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 422);
    let answer: Value = response.json().await.unwrap();
    assert!(
        answer["error"]
            .as_str()
            .unwrap()
            .contains("mount_isolation"),
        "{answer}"
    );
    // The 422 is the verdict; the bound only catches a submit that hangs
    // before refusing, since one HTTP round trip can take seconds on a busy
    // host (#2955).
    assert!(started.elapsed() < Duration::from_secs(30));

    // With a council other nodes might run it, so the run is admitted and
    // the leader fails it once every node has refused it.
    let clustered = Harness::start(Options {
        mount_isolation: true,
        ..Options::processes(true)
    })
    .await;
    let batch_id = clustered.submit_ok(shell_array(20, 10, "exit 0")).await;
    let summary = clustered.wait_done(batch_id, 10).await;
    assert_eq!(summary["status"], "Failed", "{summary}");
    assert_eq!(summary["not_run"], 20, "{summary}");
    let reason = summary["unrunnable_reason"].as_str().unwrap();
    assert!(reason.contains("mount_isolation"), "{reason}");
}

/// Two nodes gossiping in memory, as `bun` wires them for #788: `NODE`,
/// the harness's leader, and a peer, each advertising its job capabilities
/// through a watch.
struct GossipPair {
    peer_jobs: tokio::sync::watch::Sender<Option<JobCapabilities>>,
    _leader_jobs: tokio::sync::watch::Sender<Option<JobCapabilities>>,
    directory: tokio::sync::watch::Receiver<reliaburger::mustard::directory::NodeDirectory>,
    membership:
        tokio::sync::watch::Receiver<Vec<reliaburger::mustard::membership::MembershipSnapshot>>,
    _tasks: TestTasks,
}

const PEER: &str = "node-2";

impl GossipPair {
    async fn start(leader: JobCapabilities, peer: JobCapabilities) -> Self {
        use reliaburger::meat::NodeId;
        use reliaburger::mustard::transport::InMemoryNetwork;
        use reliaburger::mustard::{GossipConfig, MustardNode};
        use tokio::sync::watch;

        let config = GossipConfig {
            protocol_interval: Duration::from_millis(20),
            probe_timeout: Duration::from_millis(50),
            suspicion_timeout: Duration::from_secs(5),
            indirect_probe_count: 1,
            cleanup_timeout: Duration::from_secs(30),
            push_pull_interval: Duration::from_millis(200),
        };
        let net = InMemoryNetwork::new();
        let leader_address = "127.0.0.1:17901".parse().unwrap();
        let peer_address = "127.0.0.1:17902".parse().unwrap();
        let mut leader_node = MustardNode::new(
            NodeId::new(NODE),
            leader_address,
            config.clone(),
            net.register(leader_address).await,
        );
        let mut peer_node = MustardNode::new(
            NodeId::new(PEER),
            peer_address,
            config,
            net.register(peer_address).await,
        );
        // Port 9 refuses connections, so the leader's syncs to the peer
        // fail at once rather than hanging.
        leader_node.set_advertised_endpoints(9, 9, BTreeMap::new());
        peer_node.set_advertised_endpoints(9, 9, BTreeMap::new());
        let (leader_jobs, leader_jobs_rx) = watch::channel(Some(leader));
        leader_node.set_job_capabilities_watch(leader_jobs_rx);
        let (peer_jobs, peer_jobs_rx) = watch::channel(Some(peer));
        peer_node.set_job_capabilities_watch(peer_jobs_rx);
        let (directory_tx, directory) = watch::channel(Default::default());
        leader_node.set_directory_watch(directory_tx);
        let (membership_tx, membership) = watch::channel(Vec::new());
        leader_node.set_membership_watch(membership_tx);
        leader_node.add_seed(NodeId::new(PEER), peer_address);

        let shutdown = CancellationToken::new();
        let leader_shutdown = shutdown.clone();
        let peer_shutdown = shutdown.clone();
        let tasks = vec![
            tokio::spawn(async move { leader_node.run(leader_shutdown).await }),
            tokio::spawn(async move { peer_node.run(peer_shutdown).await }),
        ];
        Self {
            peer_jobs,
            _leader_jobs: leader_jobs,
            directory,
            membership,
            _tasks: TestTasks::new(shutdown, tasks),
        }
    }

    /// Whether the leader has heard the peer advertising `peer`, and lists
    /// itself and the peer as members, the peer as alive. A probe slower
    /// than the 50 ms timeout makes it suspect for a while on a busy host,
    /// and only alive members are published (#2955).
    fn heard(&self, peer: &JobCapabilities) -> bool {
        let node = reliaburger::meat::NodeId::new(PEER);
        let directory = self.directory.borrow();
        directory.jobs.get(&node) == Some(peer)
            && directory
                .jobs
                .contains_key(&reliaburger::meat::NodeId::new(NODE))
            && self.membership.borrow().iter().any(|member| {
                member.node_id == node
                    && member.state == reliaburger::mustard::state::NodeState::Alive
            })
    }

    /// Wait until the leader's directory has learned the peer advertising
    /// `peer`, then publish the live members to `members` as `bun` does.
    async fn publish_once_peer_advertises(&self, peer: JobCapabilities, members: &Members) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while !self.heard(&peer) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the leader never heard the peer's job capabilities"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let directory = self.directory.borrow().clone();
        let live: Vec<api::NodeMembershipInfo> = self
            .membership
            .borrow()
            .iter()
            .filter(|member| member.state == reliaburger::mustard::state::NodeState::Alive)
            .map(|member| api::NodeMembershipInfo::from_gossip(member, &directory, 0))
            .collect();
        *members.write().await = live;
    }
}

/// #788: in a cluster the leader refuses a run no live node can take at
/// submission, with HTTP 422 and the reason its tick would give, using the
/// job capabilities every node advertises over gossip. Once one node could
/// take the run, it is admitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cluster_refuses_a_run_no_live_node_can_take_at_submission() {
    let members: Members = Arc::default();
    let harness = Harness::start_with_membership(
        Options {
            mount_isolation: true,
            ..Options::processes(true)
        },
        Arc::clone(&members),
    )
    .await;
    let isolated = harness.job_capabilities;
    assert!(isolated.mount_isolation);
    let gossip = GossipPair::start(isolated, isolated).await;
    gossip
        .publish_once_peer_advertises(isolated, &members)
        .await;

    let started = tokio::time::Instant::now();
    let (status, answer) = harness.submit(shell_array(20, 10, "exit 0")).await;
    assert_eq!(status, 422, "{answer}");
    let error = answer["error"].as_str().unwrap();
    assert!(
        error.starts_with("no node can run job default/render: "),
        "{error}"
    );
    assert_eq!(
        error.matches("host jobs don't run under").count(),
        1,
        "both nodes give one reason, quoted once: {error}"
    );
    // The 422 is the verdict; the bound only catches a submit that hangs
    // before refusing (#2955).
    assert!(started.elapsed() < Duration::from_secs(30));
    let response = harness
        .http
        .post(format!("{}/v1/jobs/runs", harness.base_url))
        .json(&json!({"name":"single","request_id":"one","definition":{"template":{"runtime":"process","exec":SHELL,"command":["-c","exit 0"]}}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 422);

    // The peer turns mount isolation off, so it could take the run.
    let open = JobCapabilities {
        mount_isolation: false,
        ..isolated
    };
    gossip.peer_jobs.send(Some(open)).unwrap();
    gossip.publish_once_peer_advertises(open, &members).await;
    harness.submit_ok(shell_array(20, 10, "exit 0")).await;
}

/// One Raft submission accepts all profiles; the summary list never expands indexes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_manifest_has_atomic_identity_histograms_and_indexed_pages() {
    let harness = Harness::start(Options {
        council: true,
        runner: NodeRunner::Fake(FakeRunner::new(Duration::ZERO, |task| {
            AttemptOutcome::Exited {
                code: i32::from(task.index == 5000),
            }
        })),
        allowed: vec![SHELL],
        slots: 16,
        retention: RETENTION,
        mount_isolation: false,
    })
    .await;
    let cohort = |name: &str, count: u32, cpu: &str, memory: &str| json!({"name":name,"count":count,"chunk_size":256,"max_attempts":1,"template":{"image":"fixture:v1","command":["worker","{index}"],"cpu":cpu,"memory":memory}});
    let response = harness.http.post(format!("{}/v1/batch/manifest",harness.base_url)).json(&json!({"name":"mixed","namespace":"tenant-a","cohort":[cohort("small",6000,"100m","32Mi"),cohort("large",16,"1000m","64Mi")]})).send().await.unwrap();
    assert_eq!(response.status(), 202);
    let id = response.json::<Value>().await.unwrap()["batch_id"]
        .as_u64()
        .unwrap();
    let summary = harness.wait_done(id, 60).await;
    assert_eq!(summary["total"], 6016);
    assert_eq!(summary["succeeded"], 6015);
    assert_eq!(summary["failed"], 1);
    assert_eq!(summary["cohorts"].as_array().unwrap().len(), 2);
    let counts: u64 = summary["duration_final_attempt_ms"]["counts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap())
        .sum();
    assert_eq!(counts, 6016);
    let child = summary["cohorts"][0]["batch_id"].as_u64().unwrap();
    let (status, page) = harness
        .get(&format!("/v1/batch/{child}/results?failed=true&limit=20"))
        .await;
    assert_eq!(status, 200);
    let page: Value = serde_json::from_slice(&page).unwrap();
    assert!(page["rows"].as_array().unwrap().is_empty());
    assert_eq!(page["next_after"], 4095);
    let (_, page) = harness
        .get(&format!(
            "/v1/batch/{child}/results?failed=true&limit=20&after=4095"
        ))
        .await;
    let page: Value = serde_json::from_slice(&page).unwrap();
    assert_eq!(page["rows"][0]["index"], 5000);
    let (_, page) = harness
        .get(&format!("/v1/batch/{child}/results?index=5000"))
        .await;
    let page: Value = serde_json::from_slice(&page).unwrap();
    assert_eq!(page["rows"].as_array().unwrap().len(), 1);
    let (_, listing) = harness.get("/v1/batch/summaries").await;
    let listing: Value = serde_json::from_slice(&listing).unwrap();
    assert_eq!(listing["batches"].as_array().unwrap().len(), 1);
    assert_eq!(listing["batches"][0]["batch_id"], id);
    let (_, html) = harness.get("/ui/fragment/batches").await;
    assert!(String::from_utf8(html).unwrap().contains("6015 / 6016"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_profile_refuses_the_whole_manifest_and_parent_cancel_drains_all_profiles() {
    let harness = Harness::start(Options {
        council: true,
        runner: NodeRunner::Fake(FakeRunner::new(Duration::from_millis(100), |_| {
            AttemptOutcome::Exited { code: 0 }
        })),
        allowed: vec![SHELL],
        slots: 2,
        retention: RETENTION,
        mount_isolation: false,
    })
    .await;
    let profile = |name: &str, count: u32| json!({"name":name,"count":count,"chunk_size":10,"template":{"runtime":"process","exec":SHELL,"command":["-c","exit 0"]}});
    let invalid = json!({"name":"mixed","cohort":[profile("small",100),profile("large",0)]});
    let response = harness
        .http
        .post(format!("{}/v1/batch/manifest", harness.base_url))
        .json(&invalid)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert!(
        harness
            .council
            .as_ref()
            .unwrap()
            .desired_state()
            .await
            .task_arrays
            .ids()
            .is_empty()
    );
    let valid = json!({"name":"mixed","cohort":[profile("small",100),profile("large",100)]});
    let response = harness
        .http
        .post(format!("{}/v1/batch/manifest", harness.base_url))
        .json(&valid)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    let id = response.json::<Value>().await.unwrap()["batch_id"]
        .as_u64()
        .unwrap();
    assert_eq!(id, 1, "invalid submission consumed IDs");
    let response = harness
        .http
        .post(format!("{}/v1/batch/{id}/cancel", harness.base_url))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let summary = harness.wait_done(id, 30).await;
    assert_eq!(summary["status"], "Cancelled");
    assert_eq!(
        summary["total"].as_u64().unwrap(),
        summary["succeeded"].as_u64().unwrap()
            + summary["failed"].as_u64().unwrap()
            + summary["not_run"].as_u64().unwrap()
    );
    for child in summary["cohorts"].as_array().unwrap() {
        assert_eq!(child["status"], "Cancelled");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manifest_admission_and_summary_views_honour_the_callers_scope() {
    use reliaburger::sesame::types::{ApiRole, TokenScope};
    let operator = reliaburger::sesame::token::create_token(
        "operator",
        ApiRole::Admin,
        TokenScope::default(),
        None,
    )
    .unwrap();
    let scoped = reliaburger::sesame::token::create_token(
        "scoped",
        ApiRole::Deployer,
        TokenScope {
            apps: Some(vec!["allowed".into()]),
            namespaces: Some(vec!["tenant-a".into()]),
        },
        None,
    )
    .unwrap();
    let tokens = reliaburger::sesame::auth::new_token_store();
    tokens.write().await.extend([operator.token, scoped.token]);
    let harness = Harness::start_with_tokens(
        Options {
            council: true,
            runner: NodeRunner::Fake(FakeRunner::new(Duration::ZERO, |_| {
                AttemptOutcome::Exited { code: 0 }
            })),
            allowed: vec![SHELL],
            slots: 2,
            retention: RETENTION,
            mount_isolation: false,
        },
        Some(tokens),
    )
    .await;
    let request = |name: &str, namespace: &str| json!({"name":name,"namespace":namespace,"cohort":[{"name":"small","count":1,"template":{"runtime":"process","exec":SHELL,"command":["-c","true"]}}]});
    let submit = |name: &str, namespace: &str, token: &str| {
        harness
            .http
            .post(format!("{}/v1/batch/manifest", harness.base_url))
            .bearer_auth(token)
            .json(&request(name, namespace))
    };
    for (name, namespace) in [("other", "tenant-a"), ("allowed", "tenant-b")] {
        assert_eq!(
            submit(name, namespace, &scoped.plaintext)
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
    }
    let allowed = submit("allowed", "tenant-a", &scoped.plaintext)
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), 202);
    let allowed_id = allowed.json::<Value>().await.unwrap()["batch_id"]
        .as_u64()
        .unwrap();
    let hidden = submit("other", "tenant-b", &operator.plaintext)
        .send()
        .await
        .unwrap();
    assert_eq!(hidden.status(), 202);
    let hidden_id = hidden.json::<Value>().await.unwrap()["batch_id"]
        .as_u64()
        .unwrap();
    let visible: Value = harness
        .http
        .get(format!("{}/v1/batch/summaries", harness.base_url))
        .bearer_auth(&scoped.plaintext)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(visible["batches"].as_array().unwrap().len(), 1);
    assert_eq!(visible["batches"][0]["batch_id"], allowed_id);
    let html = harness
        .http
        .get(format!("{}/ui/fragment/batches", harness.base_url))
        .bearer_auth(&scoped.plaintext)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(html.contains("allowed"));
    assert!(!html.contains("other"));
    assert_eq!(
        harness
            .http
            .post(format!("{}/v1/batch/{hidden_id}/cancel", harness.base_url))
            .bearer_auth(&scoped.plaintext)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_singletons_use_common_runs_and_repeat_requests_keep_the_same_identity() {
    let harness = Harness::start(Options::processes(true)).await;
    let body = json!({"name":"single","definition":{"template":{"runtime":"process","exec":SHELL,"command":["-c","printf result"]}},"request_id":"same-operation"});
    let send = || {
        harness
            .http
            .post(format!("{}/v1/jobs/runs", harness.base_url))
            .json(&body)
    };
    let response = send().send().await.unwrap();
    assert_eq!(response.status(), 202);
    let id = response.json::<Value>().await.unwrap()["batch_id"]
        .as_u64()
        .unwrap();
    let response = send().send().await.unwrap();
    assert_eq!(response.status(), 202);
    assert_eq!(response.json::<Value>().await.unwrap()["batch_id"], id);
    let summary = harness.wait_done(id, 30).await;
    assert_eq!(summary["total"], 1);
    assert_eq!(summary["succeeded"], 1);
    assert_eq!(
        summary["execution_semantics"],
        "acknowledged_unknown_replay"
    );
    assert_eq!(
        summary["run"]["trigger"]["manual"]["request_id"],
        "same-operation"
    );
    let run = harness
        .council
        .as_ref()
        .unwrap()
        .desired_state()
        .await
        .task_arrays;
    assert_eq!(run.jobs().run(id).unwrap().name, "single");
    let output = harness
        .http
        .get(format!("{}/v1/batch/{id}/tasks/0/logs", harness.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(output.status(), 200);
    assert_eq!(output.text().await.unwrap(), "result");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cron_registration_is_durable_without_launching_a_manual_run() {
    // Cron time held at the start, so the every-minute schedule can't come
    // due if the test crosses a minute boundary (#868).
    let clock = CronClock::manual(reliaburger::meat::batch_ids::epoch_now_secs());
    let harness = Harness::start_with_cron_clock(Options::processes(true), clock).await;
    let body = json!({"name":"nightly","definition":{"template":{"runtime":"process","exec":SHELL,"command":["-c","exit 0"]},"cron":{"expression":"* * * * *"}}});
    let response = harness
        .http
        .post(format!("{}/v1/jobs/runs", harness.base_url))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    assert!(response.json::<Value>().await.unwrap()["batch_id"].is_null());
    let arrays = harness
        .council
        .as_ref()
        .unwrap()
        .desired_state()
        .await
        .task_arrays;
    assert!(
        arrays
            .jobs()
            .definition("default", "nightly")
            .unwrap()
            .definition
            .cron
            .is_some()
    );
    assert!(arrays.ids().is_empty());
}

/// The leader reads cron time from the service's cron clock, so a test can
/// hold time still and move it on exactly when it wants an occurrence.
/// Nothing fires while the clock stands before the scheduled minute, however
/// many leader ticks pass, and the occurrence fires once it gets there (#748).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cron_occurrence_fires_only_when_the_cron_clock_reaches_its_minute() {
    let start = reliaburger::meat::batch_ids::epoch_now_secs() / 60 * 60;
    let clock = CronClock::manual(start);
    let harness = Harness::start_with_cron_clock(Options::processes(true), clock.clone()).await;
    // Well past the minute registration lands in, which a schedule never fires in.
    let occurrence = start + 30 * 60;
    let at = time::OffsetDateTime::from_unix_timestamp(occurrence as i64).unwrap();
    let expression = format!(
        "{} {} {} {} *",
        at.minute(),
        at.hour(),
        at.day(),
        u8::from(at.month())
    );
    let body = json!({"name":"nightly","definition":{"template":{"runtime":"process","exec":SHELL,"command":["-c","exit 0"]},"cron":{"expression":expression}}});
    let response = harness
        .http
        .post(format!("{}/v1/jobs/runs", harness.base_url))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    let council = harness.council.as_ref().unwrap();
    let fired = async || {
        council
            .desired_state()
            .await
            .task_arrays
            .jobs()
            .runs()
            .any(|(_, run)| run.name == "nightly")
    };

    // Twenty leader ticks with the clock held still.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!fired().await, "the occurrence fired before its minute");

    clock.set(occurrence);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !fired().await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the occurrence never fired"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let arrays = council.desired_state().await.task_arrays;
    let run = arrays
        .jobs()
        .runs()
        .find(|(_, run)| run.name == "nightly")
        .unwrap()
        .1;
    assert_eq!(
        run.trigger,
        reliaburger::meat::job::RunTrigger::Cron {
            minute: (occurrence / 60) as i64
        }
    );
    assert_eq!(
        arrays
            .jobs()
            .definition("default", "nightly")
            .unwrap()
            .skipped,
        None
    );
}

/// An idle leader with no schedules writes nothing to Raft as the minutes
/// pass. Before #2587 it committed a `CronObserve` every minute whatever
/// the store held, and on a small node that one entry, fsynced on every
/// voter, was about 0.7 GB of disk writes a day.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_leader_with_no_schedules_writes_no_raft_entries() {
    let start = reliaburger::meat::batch_ids::epoch_now_secs() / 60 * 60;
    let clock = CronClock::manual(start);
    let harness = Harness::start_with_cron_clock(Options::processes(true), clock.clone()).await;
    let council = harness.council.as_ref().unwrap();
    let log = harness.council_log.clone().unwrap();
    // Ten quiet leader ticks (50 ms each) settle whatever startup writes.
    let before = raft_writes::settled_last_index(&log, Duration::from_millis(500)).await;

    for minute in 1..=5 {
        clock.set(start + minute * 60);
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    assert_eq!(
        raft_writes::last_index(&log).await,
        before,
        "the idle leader wrote to Raft with no schedule to guard"
    );
    assert_eq!(
        council
            .desired_state()
            .await
            .task_arrays
            .cron_observed_minute(),
        None
    );
}

/// Register an every-minute schedule called `name`, as `relish` would.
async fn put_every_minute_schedule(harness: &Harness, name: &str) {
    let body = json!({"name":name,"definition":{"template":{"runtime":"process","exec":SHELL,"command":["-c","exit 0"]},"cron":{"expression":"* * * * *"}}});
    let response = harness
        .http
        .post(format!("{}/v1/jobs/runs", harness.base_url))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
}

/// Wait until the store's cron high-water mark reaches `minute`.
async fn wait_for_observed_minute(council: &CouncilNode, minute: i64) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while council
        .desired_state()
        .await
        .task_arrays
        .cron_observed_minute()
        != Some(minute)
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the leader never observed minute {minute}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// The cron-fired runs of `name`, by minute.
async fn cron_minutes(council: &CouncilNode, name: &str) -> Vec<i64> {
    let mut minutes: Vec<i64> = council
        .desired_state()
        .await
        .task_arrays
        .jobs()
        .runs()
        .filter(|(_, run)| run.name == name)
        .filter_map(|(_, run)| match run.trigger {
            reliaburger::meat::job::RunTrigger::Cron { minute } => Some(minute),
            _ => None,
        })
        .collect();
    minutes.sort_unstable();
    minutes
}

/// With a schedule, the leader still records every new minute it reaches
/// before it fires anything, as it did before #2587.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_leader_with_a_schedule_observes_each_new_minute() {
    let start = reliaburger::meat::batch_ids::epoch_now_secs() / 60 * 60;
    let clock = CronClock::manual(start + 10 * 60);
    let harness = Harness::start_with_cron_clock(Options::processes(true), clock.clone()).await;
    let council = harness.council.as_ref().unwrap();
    put_every_minute_schedule(&harness, "nightly").await;
    let first = ((start + 10 * 60) / 60) as i64;
    wait_for_observed_minute(council, first).await;
    clock.set(start + 11 * 60);
    wait_for_observed_minute(council, first + 1).await;
    clock.set(start + 12 * 60);
    wait_for_observed_minute(council, first + 2).await;
}

/// A schedule that appears after an idle spell still never fires a minute
/// older than the newest one the cluster observed: the idle leader stops
/// writing `CronObserve`, but the high-water mark it wrote while schedules
/// existed stays, and a clock that goes back can't get under it (#2587).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_schedule_added_after_an_idle_spell_never_fires_an_observed_minute() {
    let start = reliaburger::meat::batch_ids::epoch_now_secs() / 60 * 60;
    let clock = CronClock::manual(start + 10 * 60);
    let harness = Harness::start_with_cron_clock(Options::processes(true), clock.clone()).await;
    let council = harness.council.as_ref().unwrap();
    let log = harness.council_log.clone().unwrap();
    let observed = ((start + 10 * 60) / 60) as i64;

    // One schedule fires at the observed minute, then stops: the cluster
    // has no schedule left.
    put_every_minute_schedule(&harness, "first").await;
    wait_for_observed_minute(council, observed).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while cron_minutes(council, "first").await.is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "first never fired");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let response = harness
        .http
        .post(format!("{}/v1/stop/first/default", harness.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);

    // Idle minutes go by without a Raft write, once the stop's own writes
    // and the run's have landed.
    let before = raft_writes::settled_last_index(&log, Duration::from_millis(500)).await;
    for minute in 11..=15 {
        clock.set(start + minute * 60);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(raft_writes::last_index(&log).await, before);

    // The clock goes back past the observed minute, and a new schedule
    // arrives. Its registration minute comes from the wall clock, earlier
    // than the cron clock, so only the high-water mark holds it back.
    clock.set(start + 9 * 60);
    put_every_minute_schedule(&harness, "later").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(cron_minutes(council, "later").await, Vec::<i64>::new());
    assert_eq!(
        council
            .desired_state()
            .await
            .task_arrays
            .cron_observed_minute(),
        Some(observed)
    );

    // At the observed minute it fires once, and no earlier.
    clock.set(start + 10 * 60);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while cron_minutes(council, "later").await.is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "never fired");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    // A later minute is claimed as usual: fired, or skipped if the first
    // run is still going (`overlap = "forbid"`), but never an earlier one.
    clock.set(start + 16 * 60);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while council
        .desired_state()
        .await
        .task_arrays
        .jobs()
        .definition("default", "later")
        .and_then(|record| record.last_observed_minute)
        != Some(observed + 6)
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "never claimed again"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let later = cron_minutes(council, "later").await;
    assert_eq!(later.first(), Some(&observed), "{later:?}");
    assert!(later.iter().all(|minute| *minute >= observed), "{later:?}");
    assert_eq!(cron_minutes(council, "first").await, vec![observed]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn toml_apply_routes_ordinary_jobs_and_hooks_through_common_runs() {
    let harness = Harness::start(Options::processes(true)).await;
    let client = reqwest::Client::new();
    let config = "[app.web]\nimage='web:v1'\n[job.prepare]\nruntime='process'\nexec='/bin/sh'\ncommand=['-c','exit 0']\nrun_before=['app.web']\n[job.finish]\nruntime='process'\nexec='/bin/sh'\ncommand=['-c','printf done']";
    let response = client
        .post(format!("{}/v1/apply", harness.base_url))
        .header("idempotency-key", "0123456789abcdef0123456789abcdef")
        .body(config)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let events = tokio::time::timeout(Duration::from_secs(10), response.text())
        .await
        .unwrap()
        .unwrap();
    assert!(events.contains("Complete"), "{events}");
    let arrays = harness
        .council
        .as_ref()
        .unwrap()
        .desired_state()
        .await
        .task_arrays;
    assert_eq!(arrays.jobs().runs().count(), 2);
    assert!(arrays.jobs().runs().all(|(_, run)| !run.replay_unknown));
    let first = arrays
        .jobs()
        .runs()
        .find(|(_, run)| run.name == "prepare")
        .unwrap()
        .0;
    assert_eq!(
        arrays.get(first).unwrap().state.status(),
        reliaburger::meat::task_array_state::TaskArrayStatus::Succeeded
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finite_batches_are_common_singletons_and_repeated_submissions_keep_the_parent() {
    let harness = Harness::start(Options::processes(true)).await;
    let body = json!({"jobs":[{"name":"alpha","spec":{"runtime":"process","exec":SHELL,"command":["-c","printf alpha"]}},{"name":"beta","spec":{"runtime":"process","exec":SHELL,"command":["-c","printf beta"]}}]});
    let response = harness
        .http
        .post(format!("{}/v1/batch", harness.base_url))
        .header("idempotency-key", "finite-parent")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    let id = response.json::<Value>().await.unwrap()["batch_id"]
        .as_u64()
        .unwrap();
    let arrays = harness
        .council
        .as_ref()
        .unwrap()
        .desired_state()
        .await
        .task_arrays;
    assert!(arrays.manifest(id).is_some());
    assert_eq!(arrays.jobs().runs().count(), 2);
    let response = harness
        .http
        .post(format!("{}/v1/batch", harness.base_url))
        .header("idempotency-key", "finite-parent")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.json::<Value>().await.unwrap()["batch_id"], id);
    let summary = harness.wait_done(id, 30).await;
    assert_eq!(summary["total"], 2);
    assert_eq!(summary["succeeded"], 2);
    assert!(
        summary["cohorts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["execution_semantics"] == "acknowledged_unknown_replay")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jobs_inventory_and_stop_use_durable_schedule_definitions() {
    // Cron time held at the start, so the every-minute schedule can't come
    // due if the test crosses a minute boundary (#868).
    let clock = CronClock::manual(reliaburger::meat::batch_ids::epoch_now_secs());
    let harness = Harness::start_with_cron_clock(Options::processes(true), clock).await;
    let body = json!({"name":"nightly","definition":{"template":{"runtime":"process","exec":SHELL,"command":["-c","exit 0"]},"cron":{"expression":"* * * * *"}}});
    assert_eq!(
        harness
            .http
            .post(format!("{}/v1/jobs/runs", harness.base_url))
            .json(&body)
            .send()
            .await
            .unwrap()
            .status(),
        202
    );
    let response = harness
        .http
        .get(format!("{}/v1/jobs", harness.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let rows = response.json::<Vec<Value>>().await.unwrap();
    assert!(
        rows.iter()
            .any(|row| row["name"] == "nightly" && row["state"] == "scheduled")
    );
    let summaries: Value = harness
        .http
        .get(format!("{}/v1/batch/summaries", harness.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        summaries["batches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == "nightly" && row["status"] == "Scheduled")
    );
    let response = harness
        .http
        .post(format!("{}/v1/stop/nightly/default", harness.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    let arrays = harness
        .council
        .as_ref()
        .unwrap()
        .desired_state()
        .await
        .task_arrays;
    assert!(
        arrays
            .jobs()
            .definition("default", "nightly")
            .unwrap()
            .definition
            .cron
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deployment_inventory_and_cancellation_use_the_durable_hook_operation() {
    let harness = Harness::start(Options::processes(true)).await;
    let operation = "0123456789abcdef0123456789abcdef";
    let response = harness.http.post(format!("{}/v1/apply", harness.base_url)).header("idempotency-key", operation).body("[app.web]\nimage='web:v1'\n[job.prepare]\nruntime='process'\nexec='/bin/sh'\ncommand=['-c','exec sleep 30']\nrun_before=['app.web']").send().await.unwrap();
    assert_eq!(response.status(), 200);
    let inventory = harness
        .http
        .get(format!("{}/v1/deploys/operations", harness.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(inventory.status(), 200);
    let inventory = inventory.json::<Value>().await.unwrap();
    assert!(
        inventory["active_deploys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == operation)
    );
    let arrays = harness
        .council
        .as_ref()
        .unwrap()
        .desired_state()
        .await
        .task_arrays;
    let hook = arrays.deployment(operation).unwrap().hook_runs["prepare"];
    harness
        .wait_until(hook, 10, |row| row["held"].as_u64().unwrap_or(0) == 1)
        .await;
    let cancellation = harness
        .http
        .post(format!(
            "{}/v1/deploys/operations/{operation}/cancel",
            harness.base_url
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(cancellation.status(), 202);
    let summary = harness.wait_done(hook, 10).await;
    assert_eq!(summary["status"], "Cancelled");
    assert!(
        harness
            .council
            .as_ref()
            .unwrap()
            .desired_state()
            .await
            .apps
            .is_empty()
    );
    drop(response);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_restart_retains_runs_requests_and_the_next_identity() {
    let harness = Harness::start(Options::processes(false)).await;
    let body = json!({"name":"once","request_id":"restarted-request","definition":{"template":{"runtime":"process","exec":SHELL,"command":["-c","printf retained"]}}});
    let response = harness
        .http
        .post(format!("{}/v1/jobs/runs", harness.base_url))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    let id = response.json::<Value>().await.unwrap()["batch_id"]
        .as_u64()
        .unwrap();
    harness.wait_done(id, 10).await;
    let Harness { data, _tasks, .. } = harness;
    drop(_tasks);
    let reopened = Harness::start_in(Options::processes(false), None, data).await;
    assert_eq!(reopened.status(id).await["status"], "Succeeded");
    let response = reopened
        .http
        .post(format!("{}/v1/jobs/runs", reopened.base_url))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    assert_eq!(response.json::<Value>().await.unwrap()["batch_id"], id);
    let mut another = body;
    another["request_id"] = json!("next-request");
    let response = reopened
        .http
        .post(format!("{}/v1/jobs/runs", reopened.base_url))
        .json(&another)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    assert!(
        response.json::<Value>().await.unwrap()["batch_id"]
            .as_u64()
            .unwrap()
            > id
    );
}

/// Bytes in every file under `path`.
fn bytes_under(path: &std::path::Path) -> u64 {
    std::fs::read_dir(path).map_or(0, |entries| {
        entries
            .flatten()
            .map(|entry| {
                let kind = entry.file_type().unwrap();
                if kind.is_dir() {
                    bytes_under(&entry.path())
                } else {
                    entry.metadata().map_or(0, |m| m.len())
                }
            })
            .sum()
    })
}

fn files_under(path: &std::path::Path) -> usize {
    std::fs::read_dir(path).map_or(0, |entries| {
        entries
            .flatten()
            .map(|entry| {
                if entry.file_type().unwrap().is_dir() {
                    files_under(&entry.path())
                } else {
                    1
                }
            })
            .sum()
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mass_failing_array_keeps_bounded_output_on_disk() {
    let harness = Harness::start(Options {
        runner: NodeRunner::Fake(FakeRunner::new(Duration::ZERO, |_| {
            AttemptOutcome::Exited { code: 1 }
        })),
        slots: 64,
        ..Options::processes(true)
    })
    .await;
    let mut array = shell_array(20_000, 1000, "exit 1");
    array["spec"]["max_attempts"] = json!(1);
    let batch_id = harness.submit_ok(array).await;
    let summary = harness.wait_done(batch_id, 120).await;
    assert_eq!(summary["failed"], 20_000, "{summary}");

    // Twenty chunks: one output segment each, holding at most sixteen
    // tasks' output, instead of twenty thousand files.
    let output = harness.data.join(format!("task-arrays/{batch_id}/output"));
    assert_eq!(files_under(&output), 20);
    let kept = reliaburger::bun::task_output::KEPT_FAILURES_PER_CHUNK as u64;
    assert!(bytes_under(&output) <= 20 * kept * (8 + 4096 + 64));

    // A failure past its chunk's share says so rather than looking absent.
    let mut gone = 0;
    for index in 0..40 {
        let (status, body) = harness
            .get(&format!("/v1/batch/{batch_id}/tasks/{index}/logs"))
            .await;
        match status {
            200 => {}
            410 => {
                gone += 1;
                let body = String::from_utf8_lossy(&body);
                assert!(body.contains("wasn't kept"), "{body}");
            }
            other => panic!("task {index}: {other} {}", String::from_utf8_lossy(&body)),
        }
    }
    assert!(gone >= 40 - 2 * kept as usize, "{gone} of 40 not kept");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_disk_returns_to_baseline_after_runs_retire() {
    let harness = Harness::start(Options {
        runner: NodeRunner::Fake(FakeRunner::new(Duration::ZERO, |task| {
            AttemptOutcome::Exited {
                code: i32::from(task.index % 7 == 0),
            }
        })),
        slots: 64,
        retention: Duration::ZERO,
        ..Options::processes(true)
    })
    .await;
    let arrays = harness.data.join("task-arrays");
    let baseline = bytes_under(&arrays);
    let mut array = shell_array(5_000, 500, "exit 0");
    array["spec"]["max_attempts"] = json!(1);
    let batch_id = harness.submit_ok(array).await;
    harness.wait_done(batch_id, 60).await;

    // No new submission: the leader's retention write alone retires the run
    // and the worker deletes its ledger, index and output.
    let directory = arrays.join(batch_id.to_string());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while directory.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "retired run's files stayed: {} bytes",
            bytes_under(&directory)
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let (status, _) = harness.get(&format!("/v1/batch/{batch_id}")).await;
    assert_eq!(status, 404, "the cluster forgot the run too");
    assert!(
        bytes_under(&arrays) <= baseline + 4096,
        "{} bytes left after retirement, {baseline} before",
        bytes_under(&arrays)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daily_named_arrays_keep_working_past_the_definition_cap() {
    // `relish run --batch render-$DATE` every day: each date is a new job
    // name. One-off definitions expire with their last run, so the
    // namespace's definition cap never fills up.
    let harness = Harness::start(Options::processes(false)).await;
    let days = reliaburger::meat::job::MAX_JOB_DEFINITIONS_PER_NAMESPACE + 6;
    for wave in (0..days).collect::<Vec<_>>().chunks(10) {
        let mut ids = Vec::new();
        for day in wave {
            let mut array = shell_array(1, 1, "exit 0");
            array["name"] = json!(format!("render-day-{day}"));
            ids.push(harness.submit_ok(array).await);
        }
        for id in ids {
            assert_eq!(harness.wait_done(id, 60).await["status"], "Succeeded");
        }
    }
    let (status, body) = harness.get("/v1/jobs/definitions").await;
    assert_eq!(status, 200);
    let definitions: Value = serde_json::from_slice(&body).unwrap();
    let held = definitions["definitions"].as_array().unwrap().len();
    assert!(
        held < reliaburger::meat::job::MAX_JOB_DEFINITIONS_PER_NAMESPACE,
        "{held} definitions still held"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jobs_definitions_shows_last_outcome_after_pruning() {
    let harness = Harness::start(Options::processes(false)).await;
    // A nightly schedule, run once now; its only task fails.
    let response = harness
        .http
        .post(format!("{}/v1/jobs/runs", harness.base_url))
        .json(&json!({
            "name": "nightly",
            "request_id": "run-now",
            "definition": {
                "template": { "runtime":"process","exec": SHELL, "command": ["-c", "exit 3"] },
                "cron": { "expression": "0 3 * * *" },
            },
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 202);
    let nightly = response.json::<Value>().await.unwrap()["batch_id"]
        .as_u64()
        .unwrap();
    let summary = harness.wait_done(nightly, 60).await;
    assert_eq!(summary["failed"], 1, "{summary}");

    // Enough newer runs in the same namespace to push its details out.
    for day in 0..=reliaburger::meat::task_array_store::MAX_TERMINAL_PER_NAMESPACE {
        let mut array = shell_array(1, 1, "exit 0");
        array["name"] = json!(format!("render-{day}"));
        let id = harness.submit_ok(array).await;
        harness.wait_done(id, 60).await;
    }
    let (status, _) = harness.get(&format!("/v1/batch/{nightly}")).await;
    assert_eq!(status, 404, "the failed run's details were not pruned");

    let (status, body) = harness.get("/v1/jobs/definitions").await;
    assert_eq!(status, 200);
    let definitions: Value = serde_json::from_slice(&body).unwrap();
    let definition = definitions["definitions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "nightly")
        .unwrap_or_else(|| panic!("nightly lost: {definitions}"));
    let last = &definition["history"][0];
    assert_eq!(last["run"], nightly, "{definition}");
    assert_eq!(last["status"], "CompletedWithFailures", "{definition}");
    assert_eq!(last["failed"], 1, "{definition}");
    assert_eq!(last["first_failed_index"], 0, "{definition}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relish_top_lists_running_array_tasks() {
    let harness = Harness::start(Options::processes(false)).await;
    let batch_id = harness.submit_ok(shell_array(4, 1, "sleep 30")).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let row = loop {
        let (status, body) = harness.get("/v1/top").await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        let rows: Value = serde_json::from_slice(&body).unwrap();
        if let Some(row) = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["app_name"] == "render" && row["tasks"].as_u64() > Some(0))
        {
            break row.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no job row in top: {rows}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(row["namespace"], "default");
    assert_eq!(row["node"], NODE);
    assert_eq!(row["id"], "tasks");
    assert!(row["tasks"].as_u64().unwrap() <= 4, "{row}");
    let cancel = harness
        .http
        .post(format!("{}/v1/batch/{batch_id}/cancel", harness.base_url))
        .send()
        .await
        .unwrap();
    assert!(cancel.status().is_success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_blocked_job_shows_its_reason_in_status() {
    let harness = Harness::start(Options {
        council: true,
        runner: NodeRunner::Fake(FakeRunner::new(Duration::from_secs(60), |_| {
            AttemptOutcome::Exited { code: 0 }
        })),
        allowed: vec![SHELL],
        slots: 4,
        retention: RETENTION,
        mount_isolation: false,
    })
    .await;
    let council = harness.council.clone().unwrap();
    // Two CPUs for the namespace; each task asks for one.
    council
        .write(reliaburger::council::RaftRequest::NamespaceSpec {
            name: "tenant".into(),
            spec: Box::new(reliaburger::config::NamespaceSpec {
                cpu: Some("2".into()),
                memory: None,
                gpu: None,
                max_apps: None,
                max_replicas: None,
                secret_key: false,
            }),
        })
        .await
        .unwrap();
    let mut array = shell_array(100, 1, "exit 0");
    array["namespace"] = json!("tenant");
    array["template"]["cpu"] = json!("1");
    let batch_id = harness.submit_ok(array).await;

    let summary = harness
        .wait_until(batch_id, 30, |s| s["quota_blocked_reason"].is_string())
        .await;
    let reason = summary["quota_blocked_reason"].as_str().unwrap();
    assert!(reason.contains("\"tenant\""), "{reason}");
    assert!(reason.contains("CPU quota"), "{reason}");
    // The quota holds: no more than two attempts are ever granted out.
    for _ in 0..10 {
        let summary = harness.status(batch_id).await;
        assert!(
            summary["held"].as_u64().unwrap() <= 2,
            "more than the quota in flight: {summary}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(harness.status(batch_id).await["held"], 2);
}

/// The aggregated reports with one readiness report from `node`.
fn readiness_of(node: &str, ready: bool) -> reliaburger::reporting::aggregator::AggregatedState {
    let node = reliaburger::meat::NodeId::new(node);
    reliaburger::reporting::aggregator::AggregatedState {
        readiness: std::collections::HashMap::from([(
            node.clone(),
            reliaburger::reporting::types::NodeReadinessReport {
                node_id: node,
                evidence: reliaburger::bun::readiness::NodeReadinessEvidence {
                    ready,
                    observed_at_unix_ms: 1,
                    subsystems: Vec::new(),
                },
            },
        )]),
        ..Default::default()
    }
}

/// #2763: a run whose only node is withheld waits, and its status says
/// why, worked out by the leader at read time. Once the node is ready
/// again the run runs, and the reason goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_waiting_on_an_unready_node_says_so_until_it_is_ready() {
    let (reports, reader) = tokio::sync::watch::channel(readiness_of(NODE, false));
    let harness = Harness::start_with_reports(Options::processes(true), reader).await;
    let batch_id = harness.submit_ok(shell_array(4, 2, "exit 0")).await;

    let summary = harness
        .wait_until(batch_id, 30, |s| s["withheld_reason"].is_string())
        .await;
    assert_eq!(
        summary["withheld_reason"],
        "every node that could run it is withheld from new work: node-1 (not ready)"
    );
    assert_eq!(
        summary["withheld_nodes"],
        json!([{"node": NODE, "cause": "not_ready"}])
    );
    assert_eq!(summary["held"], 0, "nothing is granted to the unready node");
    assert_eq!(summary["done"], false);
    // The run list says so too.
    let (status, listing) = harness.get("/v1/batch/summaries").await;
    assert_eq!(status, 200);
    let listing: Value = serde_json::from_slice(&listing).unwrap();
    let row = listing["batches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["batch_id"] == batch_id)
        .unwrap();
    assert_eq!(row["withheld_reason"], summary["withheld_reason"]);

    reports.send(readiness_of(NODE, true)).unwrap();
    let done = harness.wait_done(batch_id, 30).await;
    assert_eq!(done["succeeded"], 4, "{done}");
    assert_eq!(done["withheld_reason"], Value::Null);
    assert_eq!(done["withheld_nodes"], json!([]));
}

/// A submission that timed out is retried with the key relish printed: the
/// cluster returns the run it already admitted instead of a second array,
/// for a single array and for a mixed manifest alike.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retrying_a_submission_with_the_same_key_creates_one_array() {
    let harness = Harness::start(Options {
        council: true,
        runner: NodeRunner::Fake(FakeRunner::new(Duration::ZERO, |_| {
            AttemptOutcome::Exited { code: 0 }
        })),
        allowed: vec![SHELL],
        slots: 8,
        retention: RETENTION,
        mount_isolation: false,
    })
    .await;
    let post = |path: &str, key: &str, body: &Value| {
        harness
            .http
            .post(format!("{}{path}", harness.base_url))
            .header("Idempotency-Key", key)
            .json(body)
            .send()
    };
    let array = shell_array(16, 4, "exit 0");
    let mut ids = Vec::new();
    for _ in 0..2 {
        let response = post("/v1/batch/array", "array-retry-1", &array)
            .await
            .unwrap();
        assert_eq!(response.status(), 202);
        ids.push(response.json::<Value>().await.unwrap()["batch_id"].clone());
    }
    assert_eq!(ids[0], ids[1], "the retry admitted a second array");

    let manifest = json!({"name":"mixed","cohort":[{"name":"small","count":8,"chunk_size":4,
        "template":{"runtime":"process","exec":SHELL,"command":["-c","exit 0"]}}]});
    let mut parents = Vec::new();
    for _ in 0..2 {
        let response = post("/v1/batch/manifest", "manifest-retry-1", &manifest)
            .await
            .unwrap();
        assert_eq!(response.status(), 202);
        parents.push(response.json::<Value>().await.unwrap()["batch_id"].clone());
    }
    assert_eq!(
        parents[0], parents[1],
        "the retry admitted a second manifest"
    );
    // Reusing the key for different work is refused rather than merged.
    let mut changed = manifest.clone();
    changed["cohort"][0]["count"] = json!(9);
    let response = post("/v1/batch/manifest", "manifest-retry-1", &changed)
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let arrays = harness
        .council
        .as_ref()
        .unwrap()
        .desired_state()
        .await
        .task_arrays;
    let manifests = arrays
        .manifests()
        .filter(|(_, m)| m.name == "mixed")
        .count();
    assert_eq!(manifests, 1, "one manifest receipt");
    assert_eq!(arrays.iter().count(), 2, "one array plus one profile");
}

/// `relish batch submit --dry-run` refuses a misspelt policy key instead of
/// calling the manifest valid and quietly applying the defaults.
#[test]
fn dry_run_rejects_a_misspelt_cohort_key() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = dir.path().join("jobs.toml");
    let write = |policy: &str| {
        std::fs::write(
            &manifest,
            format!(
                "name = \"mixed\"\n[[cohort]]\nname = \"small\"\ncount = 8\n{policy}\n[cohort.template]\nruntime = \"process\"\nexec = \"/bin/true\"\n"
            ),
        )
        .unwrap();
    };
    let dry_run = || {
        crate::isolated_relish::relish_command(&dir.path().join("home"))
            .args(["batch", "submit"])
            .arg(&manifest)
            .arg("--dry-run")
            .output()
            .unwrap()
    };
    write("task_timeout_secs = 30");
    let output = dry_run();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("valid manifest"));
    write("task_timeout = 30");
    let output = dry_run();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("task_timeout"), "{stderr}");
}
