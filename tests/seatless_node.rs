//! A node with no council seat answers as the cluster does.
//!
//! Three real `bun --cluster` processes form a TLS cluster on loopback whose
//! first node sets `[cluster] council_size = 1`. The council then never
//! grows past that node, so the other two are workers: they sit outside
//! Raft, hold an empty copy of the council's state, and learn who leads
//! from gossip alone. Any cluster with more than seven nodes has such
//! nodes, and so does a smaller one with a lower `council_size`.
//!
//! Every test sends a request through the third node with an admin token
//! and holds the answer against the leader's. The fixture first proves the
//! third node has no seat, not even a learner's, and that it can already
//! reach the leader, so a refusal isn't a node that is still starting.
//!
//! #436 was the same fault on `GET /v1/diagnostics/apps`; #3487 tracks the
//! rest. These run under `make test-cluster` (a case each in
//! `tests/contracts/manifest.json`), or by hand:
//! `RELIABURGER_CLUSTER_TESTS=1 cargo nextest run --test seatless_node --run-ignored=only`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::Output;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[path = "support/bun_process.rs"]
mod bun_process;
use bun_process::{
    BunProcess, PortBlockReservation, WAIT, assert_success, reserve_port_block_lease, run_relish,
    run_relish_init, spawn_bun_with_port_retry, wait_for_relish,
};

use reliaburger::relish::client::BunClient;

/// The node that creates the cluster and holds its only council seat.
const LEADER: usize = 0;
/// A node with no council seat.
const SEATLESS: usize = 2;

const PLATFORM_POLICIES: &str = include_str!("../examples/policies/platform.toml");

/// One cluster node: its process, an authenticated client and its endpoint.
struct Node {
    name: String,
    _process: BunProcess,
    client: BunClient,
    endpoint: String,
}

impl Node {
    /// `GET path` with the admin token: the status and the body.
    async fn get(&self, path: &str) -> (u16, String) {
        let response = self
            .client
            .http()
            .unwrap()
            .get(format!("{}{path}", self.endpoint))
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .unwrap_or_else(|error| panic!("GET {path} on {}: {error}", self.name));
        let status = response.status().as_u16();
        (status, response.text().await.unwrap_or_default())
    }

    /// Whether this node refuses a token the cluster never issued. A node
    /// whose token list is still empty admits every request, as a cluster
    /// does before its first token, and a worker's list is empty until it
    /// has fetched the leader's security view.
    async fn refuses_an_unknown_token(&self) -> bool {
        self.client
            .http()
            .unwrap()
            // A read the node answers itself. One it forwards would come
            // back with the leader's 401 while its own list is still empty.
            .get(format!("{}/v1/volumes", self.endpoint))
            .header("authorization", "Bearer rbrg_never_issued")
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .is_ok_and(|response| response.status().as_u16() == 401)
    }

    /// `GET path` as JSON, or `None` unless it answered 200 with JSON.
    async fn get_json(&self, path: &str) -> Option<Value> {
        let (status, body) = self.get(path).await;
        (status == 200)
            .then(|| serde_json::from_str(&body).ok())
            .flatten()
    }
}

/// Three nodes, the first of which holds the council's only seat.
struct Cluster {
    nodes: Vec<Node>,
    ca: String,
    token: String,
    _leases: Vec<PortBlockReservation>,
    // Last, so it is dropped last: Rust drops a struct's fields in the
    // order they're declared, and a Bun that is still running when its
    // directory goes writes its metrics back into it on the way out, which
    // leaves the directory behind (#3039).
    root: tempfile::TempDir,
}

/// Poll `check` every half second until it returns true or `timeout` passes.
async fn wait_until(what: &str, timeout: Duration, mut check: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !check().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn describe(output: &Output) -> String {
    format!(
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

impl Cluster {
    /// Start the cluster and prove nodes two and three have no council seat.
    async fn start() -> Self {
        // Once selected, a gated test fails without its prerequisite: an
        // early return would report a pass that tested nothing (#2490).
        assert!(
            std::env::var("RELIABURGER_CLUSTER_TESTS").is_ok(),
            "set RELIABURGER_CLUSTER_TESTS=1: these start three real Bun processes"
        );
        let root = tempfile::tempdir().unwrap();
        let cluster_dir = root.path().join("cluster");
        assert_success(
            &run_relish_init(&cluster_dir, "seatless", "node-01"),
            "initialise the cluster",
        );
        let ca_path = cluster_dir.join("identity/root-ca.crt");
        let ca = ca_path.to_str().unwrap().to_string();
        let ca_bytes = std::fs::read(&ca_path).unwrap();
        let mut base =
            reliaburger::config::NodeConfig::from_file(&cluster_dir.join("reliaburger.toml"))
                .unwrap();
        base.ebpf.enabled = false;
        base.dns.enabled = false;
        base.network.advertise_address = Some("127.0.0.1".to_string());
        base.images.registry_bind = "127.0.0.1".to_string();
        base.process_workloads.allowed_binaries = vec![
            PathBuf::from(env!("CARGO_BIN_EXE_testapp")),
            PathBuf::from("/bin/echo"),
        ];
        base.process_workloads.mount_isolation = false;

        let mut leases = Vec::new();
        let mut spawn = |name: &str, node: &mut reliaburger::config::NodeConfig| {
            let node_root = root.path().join(name);
            node.node.name = Some(name.to_string());
            node.storage.data = node_root.join("data");
            node.storage.images = node_root.join("images");
            node.storage.logs = node_root.join("logs");
            node.storage.metrics = node_root.join("metrics");
            node.storage.volumes = node_root.join("volumes");
            std::fs::create_dir_all(&node_root).unwrap();
            let config = node_root.join("node.toml");
            spawn_bun_with_port_retry(true, || {
                let lease = reserve_port_block_lease(5);
                let port = lease.base;
                leases.push(lease);
                node.cluster.gossip_port = port;
                node.cluster.raft_port = port + 1;
                node.cluster.reporting_port = port + 2;
                node.images.registry_port = port + 4;
                std::fs::write(&config, toml::to_string_pretty(&*node).unwrap()).unwrap();
                (
                    config.clone(),
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port + 3),
                    node_root.join("bun.log"),
                )
            })
        };

        // The node that creates the cluster is the one that reads
        // `council_size` and commits it to the council.
        let mut first = base.clone();
        first.cluster.council_size = Some(reliaburger::council::CouncilSize::new(1).unwrap());
        let (mut first_process, first_address) = spawn("node-01", &mut first);
        let first_endpoint = format!("https://{first_address}");
        wait_for_relish(
            &mut first_process,
            &["--endpoint", &first_endpoint, "--ca-cert", &ca, "status"],
        );
        let created = run_relish(&[
            "--endpoint",
            &first_endpoint,
            "--ca-cert",
            &ca,
            "token",
            "create",
            "--name",
            "seatless-admin",
            "--role",
            "admin",
        ]);
        assert_success(&created, "create the administrator");
        let token = stdout(&created).trim().to_string();
        let fingerprint = {
            use rustls::pki_types::{CertificateDer, pem::PemObject};
            let root_der = CertificateDer::pem_slice_iter(&ca_bytes)
                .next()
                .unwrap()
                .unwrap();
            reliaburger::sesame::identity_store::root_ca_fingerprint(&root_der)
        };

        let mut nodes = vec![Node {
            name: "node-01".into(),
            _process: first_process,
            client: BunClient::new_with_ca(&first_endpoint, Some(&token), &ca_bytes).unwrap(),
            endpoint: first_endpoint.clone(),
        }];
        for number in 2..=3u8 {
            let name = format!("node-{number:02}");
            let issued = run_relish(&[
                "--endpoint",
                &first_endpoint,
                "--ca-cert",
                &ca,
                "--token",
                &token,
                "join-token",
                "create",
                "--node-id",
                &name,
            ]);
            assert_success(&issued, "mint a join token");
            let identity_dir = root.path().join(&name).join("identity");
            assert_success(
                &run_relish(&[
                    "join",
                    "--token",
                    stdout(&issued).trim(),
                    "--node-id",
                    &name,
                    "--identity-dir",
                    identity_dir.to_str().unwrap(),
                    "--ca-fingerprint",
                    &fingerprint,
                    &first_endpoint,
                ]),
                "enrol a node",
            );
            let mut joiner = base.clone();
            joiner.security.identity_dir = Some(identity_dir);
            joiner.security.bootstrap_path = None;
            joiner.cluster.join = vec![format!("127.0.0.1:{}", first.cluster.gossip_port)];
            let (mut process, address) = spawn(&name, &mut joiner);
            let endpoint = format!("https://{address}");
            wait_for_relish(
                &mut process,
                &[
                    "--endpoint",
                    &endpoint,
                    "--ca-cert",
                    &ca,
                    "--token",
                    &token,
                    "status",
                ],
            );
            nodes.push(Node {
                name,
                _process: process,
                client: BunClient::new_with_ca(&endpoint, Some(&token), &ca_bytes).unwrap(),
                endpoint,
            });
        }
        let cluster = Self {
            root,
            nodes,
            ca,
            token,
            _leases: leases,
        };
        cluster.wait_until_settled().await;
        cluster.assert_only_the_first_node_has_a_seat().await;
        cluster
    }

    /// Wait until the leader sees three live nodes and each worker can
    /// already reach the leader: it refuses a token nobody issued, so it
    /// holds the leader's security view, and its `GET /v1/diagnostics/apps`,
    /// which forwards through the gossip directory (#436, #3487), answers 200, so
    /// it knows who leads.
    async fn wait_until_settled(&self) {
        wait_until(
            "three live nodes that can all reach the leader",
            WAIT,
            async || {
                let Some(listed) = self.nodes[LEADER].get_json("/v1/cluster/nodes").await else {
                    return false;
                };
                let alive = listed
                    .as_array()
                    .map(|nodes| nodes.iter().filter(|node| node["state"] == "alive").count());
                if alive != Some(3) {
                    return false;
                }
                for node in &self.nodes {
                    if !node.refuses_an_unknown_token().await
                        || node.get("/v1/diagnostics/apps").await.0 != 200
                    {
                        return false;
                    }
                }
                true
            },
        )
        .await;
    }

    /// The council is the first node alone, by the leader's Raft membership
    /// and by each other node's own account: no voter, no learner.
    async fn assert_only_the_first_node_has_a_seat(&self) {
        let council = self.nodes[LEADER]
            .get_json("/v1/cluster/council")
            .await
            .expect("the leader's council view");
        assert_eq!(council["council_size"], 1, "{council}");
        assert_eq!(council["role"], "leader", "{council}");
        let members: Vec<&str> = council["members"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|member| member["name"].as_str())
            .collect();
        assert_eq!(
            members,
            ["node-01"],
            "the leader's Raft membership, voters and learners alike: {council}"
        );
        for node in &self.nodes[1..] {
            let own = node
                .get_json("/v1/cluster/council")
                .await
                .expect("a worker's council view");
            assert_eq!(own["role"], "worker", "{}: {own}", node.name);
            assert_eq!(own["members"], json!([]), "{}: {own}", node.name);
            assert_eq!(own["term"], 0, "{}: {own}", node.name);
            assert_eq!(own["last_applied_log"], Value::Null, "{}: {own}", node.name);
        }
    }

    /// Run `relish` against node `index` with the admin token.
    fn relish(&self, index: usize, args: &[&str]) -> Output {
        let mut all = vec![
            "--endpoint",
            self.nodes[index].endpoint.as_str(),
            "--ca-cert",
            self.ca.as_str(),
            "--token",
            self.token.as_str(),
        ];
        all.extend_from_slice(args);
        run_relish(&all)
    }

    fn write(&self, name: &str, contents: &str) -> String {
        let path = self.root.path().join(name);
        std::fs::write(&path, contents).unwrap();
        path.to_str().unwrap().to_string()
    }

    /// A one-replica process app's manifest.
    fn app_manifest(&self) -> String {
        self.write(
            "app.toml",
            &format!(
                "[app.seatless-probe]\nexec = \"{}\"\ncommand = [\"--mode\", \"healthy\", \"--port\", \"0\"]\n",
                env!("CARGO_BIN_EXE_testapp")
            ),
        )
    }

    /// The leader's committed replica count for the probe app, or `None`
    /// while the spec isn't readable.
    async fn leader_spec_replicas(&self) -> Option<u64> {
        self.nodes[LEADER]
            .get_json("/v1/apps/seatless-probe/default/spec")
            .await
            .and_then(|view| view["spec"]["replicas"].as_u64())
    }

    /// The names in the leader's token list.
    async fn leader_token_names(&self) -> Vec<String> {
        self.nodes[LEADER]
            .get_json("/v1/token/list")
            .await
            .map(|list| {
                list["tokens"]
                    .as_array()
                    .map(|tokens| {
                        tokens
                            .iter()
                            .filter_map(|token| token["name"].as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default()
    }

    /// The node ids in the leader's join-token list.
    async fn leader_join_token_nodes(&self) -> Vec<String> {
        self.nodes[LEADER]
            .get_json("/v1/join-token/list")
            .await
            .map(|list| {
                list["join_tokens"]
                    .as_array()
                    .map(|tokens| {
                        tokens
                            .iter()
                            .filter_map(|token| token["node_id"].as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default()
    }

    /// A one-task job's manifest.
    fn job_manifest(&self) -> String {
        self.write(
            "job.toml",
            "[job.seatless-echo]\nruntime = \"process\"\nexec = \"/bin/echo\"\ncommand = [\"hello from the batch\"]\n",
        )
    }

    /// Whether the leader's committed resources include `resource`.
    async fn leader_holds(&self, resource: &str) -> bool {
        self.nodes[LEADER]
            .get_json("/v1/apps")
            .await
            .and_then(|apps| {
                apps.as_array().map(|apps| {
                    apps.iter()
                        .any(|entry| entry["resource"].as_str() == Some(resource))
                })
            })
            .unwrap_or(false)
    }

    /// Submit the job through node `index`, returning the batch's id.
    fn submit_batch(&self, index: usize) -> Result<u64, String> {
        let job = self.job_manifest();
        let output = self.relish(index, &["-o", "json", "batch", &job]);
        if !output.status.success() {
            return Err(describe(&output));
        }
        serde_json::from_slice::<Value>(&output.stdout)
            .ok()
            .and_then(|answer| answer["batch_id"].as_u64())
            .ok_or_else(|| describe(&output))
    }
}

#[tokio::test]
#[ignore = "three real Bun processes; run with make test-cluster (#3487)"]
async fn apply_through_a_node_with_no_council_seat_commits_the_app() {
    let cluster = Cluster::start().await;
    let app = cluster.app_manifest();

    let applied = cluster.relish(SEATLESS, &["apply", &app]);

    assert!(
        applied.status.success(),
        "relish apply through a node with no council seat:\n{}",
        describe(&applied)
    );
    wait_until("the leader to hold the app", WAIT, async || {
        cluster.leader_holds("app.seatless-probe").await
    })
    .await;
}

#[tokio::test]
#[ignore = "three real Bun processes; run with make test-cluster (#3487)"]
async fn a_dry_run_through_a_node_with_no_council_seat_finds_an_applied_app_unchanged() {
    let cluster = Cluster::start().await;
    let app = cluster.app_manifest();
    assert_success(
        &cluster.relish(LEADER, &["apply", &app]),
        "apply on the leader",
    );
    wait_until("the leader to hold the app", WAIT, async || {
        cluster.leader_holds("app.seatless-probe").await
    })
    .await;

    let through_leader = cluster.relish(LEADER, &["apply", "--dry-run", &app]);
    let through_seatless = cluster.relish(SEATLESS, &["apply", "--dry-run", &app]);

    assert!(
        stdout(&through_leader).contains("0 to create, 0 to update, 1 unchanged"),
        "the leader's plan:\n{}",
        describe(&through_leader)
    );
    assert_eq!(
        stdout(&through_seatless),
        stdout(&through_leader),
        "the plan through a node with no council seat differs from the leader's"
    );
}

#[tokio::test]
#[ignore = "three real Bun processes; run with make test-cluster (#3487)"]
async fn a_batch_submitted_through_a_node_with_no_council_seat_is_admitted() {
    let cluster = Cluster::start().await;

    let submitted = cluster.submit_batch(SEATLESS);

    let batch = submitted.unwrap_or_else(|refusal| {
        panic!("relish batch through a node with no council seat:\n{refusal}")
    });
    let (status, body) = cluster.nodes[LEADER]
        .get(&format!("/v1/batch/{batch}"))
        .await;
    assert_eq!(status, 200, "the leader's view of batch {batch}: {body}");
}

#[tokio::test]
#[ignore = "three real Bun processes; run with make test-cluster (#3487)"]
async fn a_batch_reads_back_through_a_node_with_no_council_seat() {
    let cluster = Cluster::start().await;
    let batch = cluster
        .submit_batch(LEADER)
        .unwrap_or_else(|refusal| panic!("relish batch on the leader:\n{refusal}"));
    let path = format!("/v1/batch/{batch}");
    wait_until("the batch to finish", WAIT, async || {
        cluster.nodes[LEADER]
            .get_json(&path)
            .await
            .is_some_and(|status| status["succeeded"] == 1)
    })
    .await;

    let mut wrong = Vec::new();
    for path in [path.as_str(), "/v1/batch/summaries"] {
        let (leader, _) = cluster.nodes[LEADER].get(path).await;
        let (seatless, body) = cluster.nodes[SEATLESS].get(path).await;
        if seatless != leader {
            wrong.push(format!(
                "GET {path}: leader {leader}, seatless {seatless} {body}"
            ));
        }
    }
    let status = cluster.relish(SEATLESS, &["batch-status", &batch.to_string()]);
    if !status.status.success() {
        wrong.push(format!(
            "relish batch-status {batch}:\n{}",
            describe(&status)
        ));
    }
    assert!(
        wrong.is_empty(),
        "a batch the leader shows, read through a node with no council seat:\n{}",
        wrong.join("\n")
    );
}

/// The part of a council-state read that must be the same on every node:
/// the route, and what to keep of its answer (the rest is timing, or a
/// part the answering node reports about itself).
type CouncilRead = (&'static str, fn(&Value) -> Value);

fn whole(answer: &Value) -> Value {
    answer.clone()
}

/// Each element's `field`, in order.
fn each(list: &Value, field: &str) -> Value {
    Value::Array(
        list.as_array()
            .map(|entries| entries.iter().map(|entry| entry[field].clone()).collect())
            .unwrap_or_default(),
    )
}

const COUNCIL_READS: &[CouncilRead] = &[
    // What `relish apply --dry-run` diffs a file against.
    ("/v1/apps", whole),
    ("/v1/policies", whole),
    ("/v1/policies/audit", whole),
    ("/v1/jobs", |answer| each(answer, "name")),
    ("/v1/jobs/definitions", |answer| {
        each(&answer["definitions"], "name")
    }),
    ("/v1/batch/summaries", |answer| {
        each(&answer["batches"], "batch_id")
    }),
    ("/v1/leases", |answer| each(&answer["leases"], "target")),
    // Empty on both nodes here, so it shows nothing: the fixture has no
    // agent to propose a change.
    ("/v1/proposals", whole),
    ("/v1/gitops", |answer| answer["config"].clone()),
    ("/v1/join-token/list", |answer| {
        each(&answer["join_tokens"], "node_id")
    }),
    ("/v1/resilience", |answer| answer["council"].clone()),
    // The deploy of the app applied above is in the leader's history.
    ("/v1/deploys/operations", |answer| each(&answer["history"], "id")),
    // Empty on both nodes here: nothing rehearses, rolls or is reserved.
    // They show the route answers through the worker at all.
    ("/v1/deploys/active", whole),
    ("/v1/rehearsals", whole),
    ("/v1/os/rollout", whole),
    ("/v1/upgrade/cluster", whole),
    ("/v1/chaos/status", whole),
    // Already forwarded or taken from the leader's security view: these
    // pass, and show the comparison itself holds.
    ("/v1/diagnostics/apps", whole),
    ("/v1/token/list", |answer| each(&answer["tokens"], "name")),
];

#[tokio::test]
#[ignore = "three real Bun processes; run with make test-cluster (#3487)"]
async fn council_state_reads_through_a_node_with_no_council_seat_match_the_leaders() {
    let cluster = Cluster::start().await;
    // Give the leader something of each kind to show.
    let app = cluster.app_manifest();
    assert_success(
        &cluster.relish(LEADER, &["apply", &app]),
        "apply on the leader",
    );
    let batch = cluster
        .submit_batch(LEADER)
        .unwrap_or_else(|refusal| panic!("relish batch on the leader:\n{refusal}"));
    wait_until("the batch to finish", WAIT, async || {
        cluster.nodes[LEADER]
            .get_json(&format!("/v1/batch/{batch}"))
            .await
            .is_some_and(|status| status["succeeded"] == 1)
    })
    .await;
    assert_success(
        &cluster.relish(LEADER, &["lease", "take", "app", "seatless-probe"]),
        "take a lease on the leader",
    );
    let gitops = cluster.write(
        "gitops.toml",
        "[gitops]\nrepo = \"https://git.invalid/org/infra.git\"\npoll_interval_secs = 3600\n",
    );
    assert_success(
        &cluster.relish(LEADER, &["gitops", "set", &gitops]),
        "set GitOps on the leader",
    );
    let policies = cluster.write("policies.toml", PLATFORM_POLICIES);
    assert_success(
        &cluster.relish(LEADER, &["apply", &policies]),
        "apply policies on the leader",
    );

    let mut wrong = Vec::new();
    for (path, keep) in COUNCIL_READS {
        // The leader is asked before and after, so a change between the two
        // nodes' answers isn't taken for a difference between the nodes.
        let mut outcome = None;
        let mut last = String::new();
        for _ in 0..40 {
            let before = cluster.nodes[LEADER].get(path).await;
            let seatless = cluster.nodes[SEATLESS].get(path).await;
            let after = cluster.nodes[LEADER].get(path).await;
            let kept = |(status, body): &(u16, String)| {
                let parsed = serde_json::from_str::<Value>(body).unwrap_or(Value::Null);
                (*status, keep(&parsed))
            };
            last = format!("{} {}", before.0, before.1);
            if before.0 == 200 && kept(&before) == kept(&after) {
                outcome = Some((kept(&before), kept(&seatless), seatless.1));
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let (leader, seatless, body) = outcome.unwrap_or_else(|| {
            panic!("the leader's GET {path} never answered 200 twice the same: {last}")
        });
        if seatless != leader {
            let body: String = body.chars().take(200).collect();
            wrong.push(format!(
                "GET {path}\n  leader:   {} {}\n  seatless: {} {body}",
                leader.0, leader.1, seatless.0
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {} council-state reads differ through a node with no council seat:\n{}",
        wrong.len(),
        COUNCIL_READS.len(),
        wrong.join("\n")
    );
}

#[tokio::test]
#[ignore = "three real Bun processes; run with make test-cluster (#3487)"]
async fn the_node_list_through_a_node_with_no_council_seat_marks_the_council_and_the_leader() {
    let cluster = Cluster::start().await;
    let marks = |listed: Value| -> Vec<(String, bool, bool)> {
        let mut marks: Vec<_> = listed
            .as_array()
            .unwrap()
            .iter()
            .map(|node| {
                (
                    node["node_id"].as_str().unwrap_or_default().to_string(),
                    node["is_council"] == true,
                    node["is_leader"] == true,
                )
            })
            .collect();
        marks.sort();
        marks
    };

    let leader = marks(
        cluster.nodes[LEADER]
            .get_json("/v1/cluster/nodes")
            .await
            .unwrap(),
    );
    let seatless = marks(
        cluster.nodes[SEATLESS]
            .get_json("/v1/cluster/nodes")
            .await
            .unwrap(),
    );

    assert_eq!(
        leader,
        [
            ("node-01".to_string(), true, true),
            ("node-02".to_string(), false, false),
            ("node-03".to_string(), false, false),
        ],
        "the leader's node list, as (node, is_council, is_leader)"
    );
    assert_eq!(
        seatless, leader,
        "the node list through a node with no council seat, as (node, is_council, is_leader)"
    );
}

/// The writes that already reach the leader from a node outside the
/// council. Each must be applied there, not only answered: a write a worker
/// accepted and the council never saw would be lost.
#[tokio::test]
#[ignore = "three real Bun processes; run with make test-cluster (#3487)"]
async fn writes_a_node_with_no_council_seat_accepts_are_applied_on_the_leader() {
    let cluster = Cluster::start().await;
    let leader = &cluster.nodes[LEADER];
    let app = cluster.app_manifest();
    assert_success(
        &cluster.relish(LEADER, &["apply", &app]),
        "apply on the leader",
    );
    let policies = cluster.write("policies.toml", PLATFORM_POLICIES);
    assert_success(
        &cluster.relish(LEADER, &["apply", &policies]),
        "apply policies on the leader",
    );

    assert_success(
        &cluster.relish(SEATLESS, &["lease", "take", "app", "seatless-probe"]),
        "take a lease through the seatless node",
    );
    let leases = leader.get_json("/v1/leases").await.unwrap();
    assert_eq!(
        each(&leases["leases"], "target"),
        json!(["app:default/seatless-probe"]),
        "the leader's leases after a take through the seatless node"
    );
    assert_success(
        &cluster.relish(SEATLESS, &["lease", "release", "app", "seatless-probe"]),
        "release the lease through the seatless node",
    );
    let leases = leader.get_json("/v1/leases").await.unwrap();
    assert_eq!(
        leases["leases"],
        json!([]),
        "the leader's leases after the release"
    );

    let gitops = cluster.write(
        "gitops.toml",
        "[gitops]\nrepo = \"https://git.invalid/org/infra.git\"\npoll_interval_secs = 3600\n",
    );
    assert_success(
        &cluster.relish(SEATLESS, &["gitops", "set", &gitops]),
        "set GitOps through the seatless node",
    );
    let status = leader.get_json("/v1/gitops").await.unwrap();
    assert_eq!(
        status["config"]["repo"], "https://git.invalid/org/infra.git",
        "the leader's GitOps configuration after a set through the seatless node"
    );
    assert_success(
        &cluster.relish(SEATLESS, &["gitops", "disable"]),
        "turn GitOps off through the seatless node",
    );
    let status = leader.get_json("/v1/gitops").await.unwrap();
    assert_eq!(
        status["config"],
        Value::Null,
        "the leader's GitOps after the disable"
    );

    assert_success(
        &cluster.relish(SEATLESS, &["policy", "delete", "no-latest"]),
        "delete a policy through the seatless node",
    );
    let held = leader.get_json("/v1/policies").await.unwrap();
    assert!(
        held["policies"].get("no-latest").is_none() && held["policies"].get("team-env").is_some(),
        "the leader's policies after the delete: {held}"
    );

    assert_success(
        &cluster.relish(SEATLESS, &["cordon", "node-02"]),
        "cordon a node through the seatless node",
    );
    let capacity = leader.get_json("/v1/cluster/capacity").await.unwrap();
    let cordoned = |capacity: &Value| {
        capacity["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["node"] == "node-02")
            .map(|node| node["cordoned"] == true)
    };
    assert_eq!(cordoned(&capacity), Some(true), "{capacity}");
    assert_success(
        &cluster.relish(SEATLESS, &["uncordon", "node-02"]),
        "uncordon it through the seatless node",
    );
    let capacity = leader.get_json("/v1/cluster/capacity").await.unwrap();
    assert_eq!(cordoned(&capacity), Some(false), "{capacity}");
}

/// `relish scale` through a node with no council seat reaches the leader and
/// changes its committed replica count.
#[tokio::test]
#[ignore = "three real Bun processes; run with make test-cluster (#3487)"]
async fn scale_through_a_node_with_no_council_seat_reaches_the_leader() {
    let cluster = Cluster::start().await;
    let app = cluster.app_manifest();
    assert_success(
        &cluster.relish(LEADER, &["apply", &app]),
        "apply on the leader",
    );
    wait_until("the leader to hold the app", WAIT, async || {
        cluster.leader_holds("app.seatless-probe").await
    })
    .await;

    assert_success(
        &cluster.relish(SEATLESS, &["scale", "--replicas", "3", "seatless-probe"]),
        "scale through the seatless node",
    );

    wait_until("the leader's spec to reach 3 replicas", WAIT, async || {
        cluster.leader_spec_replicas().await == Some(3)
    })
    .await;
}

/// `relish stop` then `relish delete` through a node with no council seat
/// reach the leader: the app stops, then leaves the council's state.
#[tokio::test]
#[ignore = "three real Bun processes; run with make test-cluster (#3487)"]
async fn stop_and_delete_through_a_node_with_no_council_seat_reach_the_leader() {
    let cluster = Cluster::start().await;
    let app = cluster.app_manifest();
    assert_success(
        &cluster.relish(LEADER, &["apply", &app]),
        "apply on the leader",
    );
    wait_until("the leader to hold the app", WAIT, async || {
        cluster.leader_holds("app.seatless-probe").await
    })
    .await;

    // Stop forwards to the leader, which commits it before answering — a
    // follower's 503 would fail `assert_success`. The leader still lists the
    // app (a stopped app keeps its spec), so the delete below is the read-back
    // that proves a forwarded write changed the leader's committed state.
    assert_success(
        &cluster.relish(SEATLESS, &["stop", "seatless-probe"]),
        "stop through the seatless node",
    );
    assert!(
        cluster.leader_holds("app.seatless-probe").await,
        "the leader still lists a stopped app"
    );

    assert_success(
        &cluster.relish(SEATLESS, &["delete", "seatless-probe"]),
        "delete through the seatless node",
    );
    wait_until("the leader to drop the app", WAIT, async || {
        !cluster.leader_holds("app.seatless-probe").await
    })
    .await;
}

/// `relish rollback` through a node with no council seat reaches the leader
/// rather than answering 503: with no prior deploy it gives the leader's own
/// 404, the same answer the leader gives, never a follower's "no leader".
#[tokio::test]
#[ignore = "three real Bun processes; run with make test-cluster (#3487)"]
async fn a_rollback_through_a_node_with_no_council_seat_reaches_the_leader() {
    let cluster = Cluster::start().await;
    let app = cluster.app_manifest();
    assert_success(
        &cluster.relish(LEADER, &["apply", &app]),
        "apply on the leader",
    );
    wait_until("the leader to hold the app", WAIT, async || {
        cluster.leader_holds("app.seatless-probe").await
    })
    .await;

    // A forward reaches the leader, which answers from its own state. With
    // no earlier deploy that is a 404; the point is the seatless node gives
    // the leader's answer, not the 503 it used to (`no cluster leader known`).
    let leader_rollback = cluster.relish(LEADER, &["-o", "json", "rollback", "seatless-probe"]);
    let seatless_rollback = cluster.relish(SEATLESS, &["-o", "json", "rollback", "seatless-probe"]);
    assert_eq!(
        seatless_rollback.status.code(),
        leader_rollback.status.code(),
        "rollback through the seatless node differs from the leader's:\nleader:\n{}\nseatless:\n{}",
        describe(&leader_rollback),
        describe(&seatless_rollback)
    );
    let seatless_err = String::from_utf8_lossy(&seatless_rollback.stderr);
    assert!(
        !seatless_err.contains("no cluster leader known"),
        "rollback through the seatless node answered 503 instead of forwarding:\n{}",
        describe(&seatless_rollback)
    );
}

/// `relish token create`, `token revoke` and `join-token create` through a
/// node with no council seat reach the leader and change its security state.
#[tokio::test]
#[ignore = "three real Bun processes; run with make test-cluster (#3487)"]
async fn token_writes_through_a_node_with_no_council_seat_reach_the_leader() {
    let cluster = Cluster::start().await;

    assert_success(
        &cluster.relish(
            SEATLESS,
            &[
                "token",
                "create",
                "--name",
                "via-seatless",
                "--role",
                "read-only",
            ],
        ),
        "create a token through the seatless node",
    );
    wait_until("the leader to hold the new token", WAIT, async || {
        cluster
            .leader_token_names()
            .await
            .contains(&"via-seatless".to_string())
    })
    .await;

    assert_success(
        &cluster.relish(SEATLESS, &["token", "revoke", "via-seatless"]),
        "revoke the token through the seatless node",
    );
    wait_until("the leader to drop the revoked token", WAIT, async || {
        !cluster
            .leader_token_names()
            .await
            .contains(&"via-seatless".to_string())
    })
    .await;

    assert_success(
        &cluster.relish(SEATLESS, &["join-token", "create", "--node-id", "node-09"]),
        "mint a join token through the seatless node",
    );
    wait_until("the leader to hold the join token", WAIT, async || {
        cluster
            .leader_join_token_nodes()
            .await
            .contains(&"node-09".to_string())
    })
    .await;
}
