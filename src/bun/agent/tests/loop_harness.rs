//! The agent loop's starvation harness (#351).
//!
//! The loop runs one branch at a time, so a turn that awaits something slow
//! holds every caller. Each scenario here makes one await from the agent-loop
//! review's list of inline stalls slow (a runtime call through `MockGrill`, a
//! council write that never returns, a log client that never reads, or a
//! [`LoopStall`] where no mock stands behind the await), starts the work that
//! reaches it, and then checks two things:
//!
//! 1. a `Status` command queued while the slow work runs is answered within
//!    [`TURN_BUDGET`] (1 s), and
//! 2. the loop's worst turn, as the turn meter saw it, stays under the same
//!    budget.
//!
//! The slow work lasts well past the budget (usually 2.5 s), so a scenario
//! either passes clearly or fails clearly. The scenarios that fail today are
//! ignored with the stage of #351 that will fix them; un-ignore one in the
//! same change that makes it pass.

use super::commands::AgentCommand;
use super::*;
use crate::bun::loop_meter::{LoopBranch, LoopTurnMeter, TURN_BUDGET, TurnPart};
use crate::grill::mock::MockCall;

/// Long enough past the budget that a pass or a failure is unambiguous.
const STALL: std::time::Duration = std::time::Duration::from_millis(2500);

/// How long a scenario waits for the queued status before calling it
/// unanswered. A hung await never answers, so this bounds the test.
const STATUS_PATIENCE: std::time::Duration = std::time::Duration::from_secs(4);

/// An agent running its loop in a task, with the handles a scenario needs.
struct RunningAgent {
    tx: mpsc::Sender<AgentCommand>,
    shutdown: CancellationToken,
    meter: Arc<LoopTurnMeter>,
    stalls: Arc<LoopStalls>,
    task: tokio::task::JoinHandle<()>,
    /// How starved of CPU the process was while the scenario ran, which
    /// every wall-clock verdict allows for (#2955).
    host: HostLateness,
}

impl RunningAgent {
    fn start<A>(mut agent: A, tx: mpsc::Sender<AgentCommand>, shutdown: CancellationToken) -> Self
    where
        A: std::ops::DerefMut<Target = BunAgent<MockGrill>> + Send + 'static,
    {
        let meter = agent.loop_meter();
        let stalls = Arc::clone(&agent.loop_stalls);
        let task = tokio::spawn(async move { agent.run().await });
        Self {
            tx,
            shutdown,
            meter,
            stalls,
            task,
            host: HostLateness::start(),
        }
    }

    /// The turn budget plus how late the host woke threads so far: on a
    /// quiet host about [`TURN_BUDGET`], so a status or a turn that waited
    /// out the [`STALL`] still fails.
    fn budget(&self) -> std::time::Duration {
        self.host.turn_budget()
    }

    /// Forget the turns setup took, so the verdict covers the slow work only.
    fn measure_from_here(&self) {
        self.meter.reset_worst_turn();
        self.stalls.reset_most_in_a_turn();
    }

    /// Queue a status command now and time its answer.
    async fn status_latency(&self) -> Option<std::time::Duration> {
        let queued = std::time::Instant::now();
        let (response, answer) = oneshot::channel();
        self.tx.send(AgentCommand::Status { response }).await.ok()?;
        tokio::time::timeout(STATUS_PATIENCE, answer)
            .await
            .ok()?
            .ok()?;
        Some(queued.elapsed())
    }

    /// Queue a status command while `slow_work` runs, then judge the loop.
    /// The agent is stopped (aborted, if a hung await holds it) either way.
    async fn assert_responsive(self, slow_work: &str) {
        let latency = self.status_latency().await;
        let worst = self.meter.worst_turn();
        let budget = self.budget();
        self.shutdown.cancel();
        let mut task = self.task;
        if tokio::time::timeout(std::time::Duration::from_secs(2), &mut task)
            .await
            .is_err()
        {
            task.abort();
        }

        match latency {
            Some(latency) if latency < budget => {}
            Some(latency) => panic!(
                "status took {latency:?} while {slow_work}; the budget is {TURN_BUDGET:?}, \
                 {budget:?} with the host's lateness"
            ),
            None => panic!("status was not answered in {STATUS_PATIENCE:?} while {slow_work}"),
        }
        if let Some(worst) = worst {
            assert!(
                worst.took < budget,
                "the worst loop turn took {worst} while {slow_work}; the budget is \
                 {TURN_BUDGET:?}, {budget:?} with the host's lateness"
            );
        }
    }
}

/// Wait until the grill has seen `count` more `operation` calls than `before`.
pub(super) async fn wait_for_calls(
    grill: &MockGrill,
    operation: &str,
    before: usize,
    count: usize,
) {
    let seen = |grill: &MockGrill| {
        grill
            .calls()
            .iter()
            .filter(|(called, _)| called == operation)
            .count()
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while seen(grill) < before + count {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the slow work never called {operation}"));
}

pub(super) fn calls_of(grill: &MockGrill, operation: &str) -> usize {
    grill
        .calls()
        .iter()
        .filter(|(called, _)| called == operation)
        .count()
}

pub(super) fn replicated(app: &str, replicas: u32) -> Config {
    Config::parse(&listening(&format!(
        "[app.{app}]\nimage = '{app}:v1'\nport = 8080\nreplicas = {replicas}\n"
    )))
    .unwrap()
}

/// Kill the only replica of `web` behind the runtime's back; the health tick
/// notices and restarts it.
pub(super) fn crash(grill: &MockGrill) {
    let id = InstanceId("default__web-0".to_string());
    grill.set_state(&id, ContainerState::Stopped);
    grill.set_exit_code(&id, Some(1));
}

// ---- runtime calls ----------------------------------------------------------

/// `check_apps` asks the runtime for every running app's state, one at a
/// time, on the tick. Ten replicas at 250 ms each is one 2.5 s turn.
#[tokio::test]
async fn status_answers_while_the_tick_reads_every_app_state() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 10)).await);
    let running = RunningAgent::start(agent, tx, shutdown);
    let before = calls_of(&grill, "state");
    running.measure_from_here();
    grill.set_call_delay(MockCall::State, Some(STALL / 10));
    wait_for_calls(&grill, "state", before, 1).await;
    running
        .assert_responsive("check_apps read ten instance states at 250 ms each")
        .await;
}

/// A restart first kills what's left of the old container and waits for the
/// runtime to confirm, inline, before the tick's restart budget is checked.
#[tokio::test]
async fn status_answers_while_a_restart_waits_for_its_kill() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 1)).await);
    let running = RunningAgent::start(agent, tx, shutdown);
    grill.set_call_delay(MockCall::Kill, Some(STALL));
    let before = calls_of(&grill, "kill");
    running.measure_from_here();
    crash(&grill);
    wait_for_calls(&grill, "kill", before, 1).await;
    running
        .assert_responsive("a restart waited for its predecessor's kill")
        .await;
}

/// Then it creates and starts the replacement, inline too.
#[tokio::test]
async fn status_answers_while_a_restart_creates_and_starts() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 1)).await);
    let running = RunningAgent::start(agent, tx, shutdown);
    grill.set_call_delay(MockCall::Create, Some(STALL / 2));
    grill.set_call_delay(MockCall::Start, Some(STALL / 2));
    let before = calls_of(&grill, "create");
    running.measure_from_here();
    crash(&grill);
    wait_for_calls(&grill, "create", before, 1).await;
    running
        .assert_responsive("a restart created and started its replacement")
        .await;
}

/// A deploy's `ApplyNetworkPreStart` step retains the instance's network
/// reference through the runtime, under its lifecycle lock.
#[tokio::test]
async fn status_answers_while_a_deploy_step_retains_a_network_reference() {
    let (agent, tx, shutdown, grill) = test_agent_with_grill();
    let running = RunningAgent::start(agent, tx.clone(), shutdown);
    grill.set_call_delay(MockCall::RetainNetworkReference, Some(STALL));
    running.measure_from_here();
    let (events, _progress) = mpsc::channel(64);
    tx.send(AgentCommand::Deploy {
        config: replicated("web", 1),
        events,
    })
    .await
    .unwrap();
    wait_for_calls(&grill, "retain_network_reference", 0, 1).await;
    running
        .assert_responsive("a deploy step retained a network reference")
        .await;
}

/// An egress-protected instance's pre-start resolved its allowlist inside
/// the turn, under a fixed 5 s timeout (#419). The deploy worker resolves
/// it now, before it asks the loop to program it.
#[tokio::test]
async fn status_answers_while_a_deploy_resolves_an_egress_allowlist() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    // Admit the allowlist. The mock has no kernel hooks, so the loop then
    // refuses to program it, but only after the worker's lookup.
    agent
        .supervisor
        .set_egress_capability(crate::sesame::egress::EgressEnforcementCapability {
            connect_ipv4: true,
            connect_ipv6: true,
            udp_ipv4: true,
            udp_ipv6: true,
            pre_start: true,
        });
    let running = RunningAgent::start(agent, tx.clone(), shutdown);
    running.stalls.set(LoopStall::EgressDns, STALL);
    running.measure_from_here();
    let (events, _progress) = mpsc::channel(64);
    let config = Config::parse(&listening(
        "[app.web]\nimage = 'web:v1'\nport = 8080\n[app.web.egress]\nallow = ['203.0.113.9:443']\n",
    ))
    .unwrap();
    tx.send(AgentCommand::Deploy { config, events })
        .await
        .unwrap();
    wait_for_calls(&grill, "retain_network_reference", 0, 1).await;
    // The lookup comes straight after the retain; queue the status while
    // it is under way.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    running
        .assert_responsive("a deploy resolved its egress allowlist")
        .await;
}

/// Journalling a restarted backend's publication read the runtime's whole
/// launch inventory inside the turn, under a fixed 5 s timeout (#419).
/// The restart step reads the instance's execution now, with the rest of
/// what it started, and the publication takes it from there.
#[tokio::test]
async fn status_answers_while_a_restart_reads_a_slow_launch_inventory() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let root = tempfile::tempdir().unwrap();
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 1)).await);
    let running = RunningAgent::start(agent, tx, shutdown);
    grill.set_inventory_delay(Some(STALL));
    let before = calls_of(&grill, "start");
    running.measure_from_here();
    crash(&grill);
    wait_for_calls(&grill, "start", before, 1).await;
    // The step reads the inventory right after the start, then the loop
    // journals the publication. Judge the turns once both had time to meet
    // the slow inventory.
    tokio::time::sleep(STALL * 2 + std::time::Duration::from_millis(500)).await;
    let latency = running.status_latency().await;
    let worst = running.meter.worst_turn();
    stop(running).await;

    assert!(
        latency.is_some(),
        "status went unanswered while a restart read a slow launch inventory"
    );
    // Judge the inventory read, not the host disk. The publication's turn
    // journals a real fsync'd write, which a loaded runner stretched past the
    // 1 s budget on its own (1047 ms, the #508 class). An inventory read on
    // the loop would cost the whole 2.5 s stall, so the worst turn, less its
    // disk writes, stays under that stall and never reads the inventory.
    if let Some(worst) = worst {
        assert_eq!(
            worst.part(TurnPart::RuntimeInventory),
            None,
            "a loop turn read the slow launch inventory: {worst}"
        );
        let disk: std::time::Duration = [
            TurnPart::JournalWrite,
            TurnPart::InFlightWrite,
            TurnPart::EgressWrite,
        ]
        .into_iter()
        .filter_map(|part| worst.part(part))
        .sum();
        assert!(
            worst.took.saturating_sub(disk) < STALL,
            "the worst loop turn waited {:?} beside its disk writes ({worst}); a \
             launch inventory read on the loop would cost the {STALL:?} stall",
            worst.took.saturating_sub(disk)
        );
    }
}

/// `Logs` reads every instance's whole capture into memory, on the loop. A
/// 56 MB capture (#278) takes hundreds of milliseconds; a slow disk longer.
#[tokio::test]
async fn status_answers_while_logs_reads_a_large_capture() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 1)).await);
    let running = RunningAgent::start(agent, tx.clone(), shutdown);
    grill.set_call_delay(MockCall::Logs, Some(STALL));
    running.measure_from_here();
    let (response, _logs) = oneshot::channel();
    tx.send(AgentCommand::Logs {
        app_name: "web".into(),
        namespace: "default".into(),
        tail: None,
        response,
    })
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    running.assert_responsive("logs read a large capture").await;
}

/// `?tail=N` on an app with several instances on one node used to cut the
/// joined captures, so it answered with the last instance's lines alone,
/// headerless (#2472). Each instance is tailed on its own, under its header.
#[tokio::test]
async fn a_logs_tail_takes_the_last_lines_of_each_instance() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 2)).await);
    grill.set_logs(&InstanceId("default__web-0".into()), "a1\na2\na3\n");
    grill.set_logs(&InstanceId("default__web-1".into()), "b1\nb2\nb3\n");
    let _running = RunningAgent::start(agent, tx.clone(), shutdown);

    let (response, logs) = oneshot::channel();
    tx.send(AgentCommand::Logs {
        app_name: "web".into(),
        namespace: "default".into(),
        tail: Some(1),
        response,
    })
    .await
    .unwrap();
    let by_app = logs.await.unwrap().unwrap();

    let (response, logs) = oneshot::channel();
    tx.send(AgentCommand::LogCaptures {
        // The HTTP route's path, in the order it might list them.
        instances: vec!["default__web-1".into(), "default__web-0".into()],
        tail: Some(1),
        response,
    })
    .await
    .unwrap();
    let by_instances = logs.await.unwrap().unwrap();

    let expected = "==> default__web-0 <==\na3\n==> default__web-1 <==\nb3\n";
    assert_eq!(by_app, expected);
    assert_eq!(by_instances, expected);
}

/// A status answer reads every instance's pid under one shared 500 ms
/// deadline, so even a hung runtime costs a status turn half the budget.
#[tokio::test]
async fn status_answers_while_every_pid_read_hangs() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 3)).await);
    let running = RunningAgent::start(agent, tx, shutdown);
    grill.set_pid_delay(Some(std::time::Duration::from_secs(30)));
    running.measure_from_here();
    running
        .assert_responsive("every runtime pid read hung")
        .await;
}

// ---- council and peers ------------------------------------------------------

/// A single-node council on the in-memory Raft network, leading.
async fn council() -> Arc<CouncilNode> {
    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::state_machine::CouncilStateMachine;
    use crate::council::types::CouncilConfig;

    let router = InMemoryRaftRouter::new();
    let network = InMemoryRaftNetworkFactory::new(1, router.clone());
    let node = CouncilNode::new(
        1,
        CouncilConfig::default(),
        network,
        MemLogStore::new(),
        CouncilStateMachine::new(),
        None,
    )
    .await
    .unwrap();
    router.register(1, &node).await;
    node.initialize(std::collections::BTreeMap::from([(
        1u64,
        CouncilNodeInfo::new(
            std::net::SocketAddr::from(([127, 0, 0, 1], 9)),
            "node-1".to_string(),
        ),
    )]))
    .await
    .unwrap();
    for _ in 0..100 {
        if node.is_leader().await {
            return Arc::new(node);
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the single-node council never elected itself");
}

/// An agent in a cluster whose council is `council`.
fn clustered_agent(
    council: Arc<CouncilNode>,
) -> (
    BunAgent<MockGrill>,
    mpsc::Sender<AgentCommand>,
    CancellationToken,
) {
    let (_membership_tx, membership_rx) = tokio::sync::watch::channel(Vec::new());
    let (_snapshot_tx, snapshot_rx) = mpsc::channel(1);
    let (tx, rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let cluster = ClusterHandle {
        local_node_id: crate::meat::NodeId::new("node-1"),
        membership_rx,
        raft_metrics_rx: Some(council.raft().metrics()),
        council: Some(council),
        snapshot_rx,
        wrapping_ikm: Some([7; 32]),
        partition_blocklists: PartitionBlocklists::default(),
        crl_handle: Default::default(),
    };
    let mut agent = BunAgent::with_cluster(
        MockGrill::new(),
        PortAllocator::new(30000, 31000),
        rx,
        shutdown.clone(),
        cluster,
        "test".to_string(),
    );
    // Several in-process agents share the host; none may touch its firewall.
    agent.set_perimeter_enabled(false);
    (agent, tx, shutdown)
}

/// A node can be asked to start a sealed app before it has seen the
/// namespace's key: a node with no Raft seat reads the leader's view, which
/// trails a new namespace by a few seconds. The loop can't wait, so it asks
/// for the view now and tells the deploy worker the key is pending.
#[tokio::test]
async fn a_sealed_launch_before_the_namespaces_key_arrives_asks_for_it_and_says_it_is_pending() {
    let council = council().await;
    let (mut agent, _tx, _shutdown) = clustered_agent(Arc::clone(&council));
    let spec = sealed_shop_app("ENC[AGE:c2VhbGVk]");
    let ids = agent
        .supervisor
        .deploy_app("web", "shop", &spec, Instant::now())
        .await
        .unwrap();

    let Err(error) = agent
        .prepare_fresh_instance(&ids[0], "web", "shop", &spec)
        .await
    else {
        panic!("a sealed value launched with no key to open it");
    };

    assert!(
        matches!(&error, BunError::SecretKeyPending { namespace, .. } if namespace == "shop"),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "namespace shop's secret key hasn't reached this node yet"
    );
    // It asked for the leader's view now, rather than at the next tick.
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        council.security_refresh_wanted().notified(),
    )
    .await
    .expect("the refused launch asked for a security refresh");
}

/// The key never comes. A first start says so and that it will be retried,
/// which the placement reconciler does. A rolling replacement promises
/// nothing: its failure aborts the rollout.
#[tokio::test]
async fn a_key_that_never_arrives_fails_a_first_start_with_a_retry_and_a_replacement_without() {
    use super::deploy_ops::{
        fresh_start_without_its_key, replacement_without_its_key, retry_while_key_pending,
    };
    let patience = std::time::Duration::from_millis(600);
    let asks = std::sync::atomic::AtomicUsize::new(0);
    let pending = || async {
        asks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err::<(), _>(BunError::SecretKeyPending {
            app_name: "web".into(),
            namespace: "shop".into(),
        })
    };

    let error = retry_while_key_pending(patience, pending)
        .await
        .unwrap_err();

    assert!(
        asks.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "it asked again before giving up"
    );
    let waited = std::time::Duration::from_secs(15);
    let BunError::DeployFailed { reason, .. } = fresh_start_without_its_key(error, waited) else {
        panic!("a first start that gave up is a failed deploy");
    };
    assert_eq!(
        reason,
        "namespace shop's secret key hasn't reached this node after 15 s; \
         the launch will be retried"
    );
    let pending = BunError::SecretKeyPending {
        app_name: "web".into(),
        namespace: "shop".into(),
    };
    let id = InstanceId("shop__web-g2-0".into());
    let BunError::DeployFailed { reason, .. } = replacement_without_its_key(pending, &id, waited)
    else {
        panic!("a replacement that gave up is a failed deploy");
    };
    assert_eq!(
        reason,
        "cannot start shop__web-g2-0: namespace shop's secret key hasn't reached this node \
         after 15 s"
    );
}

/// A key for `namespace` wrapped with `ikm`, and a value sealed for it.
fn namespace_key_and_sealed_value(
    namespace: &str,
    ikm: &[u8],
) -> (crate::sesame::types::AgeKeypair, String) {
    let (keypair, _) = crate::sesame::secret::generate_age_keypair(
        crate::sesame::types::AgeKeyScope::Namespace(namespace.to_string()),
        ikm,
        0,
    )
    .unwrap();
    let sealed = crate::sesame::secret::encrypt_secret("db-password", &keypair.public_key).unwrap();
    (keypair, sealed)
}

fn sealed_shop_app(sealed: &str) -> AppSpec {
    toml::from_str(&format!(
        "image = \"web:v1\"\nnamespace = \"shop\"\n[env]\nDB_PASSWORD = \"{sealed}\"\n"
    ))
    .unwrap()
}

/// An agent whose node holds the cluster's security state but not yet the
/// key of `shop`, an instance of a sealed app there, and the key to arrive.
async fn agent_before_shops_key() -> (
    Arc<CouncilNode>,
    BunAgent<MockGrill>,
    tempfile::TempDir,
    AppSpec,
    InstanceId,
    crate::sesame::types::AgeKeypair,
) {
    let council = council().await;
    let (mut agent, _tx, _shutdown) = clustered_agent(Arc::clone(&council));
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    let (cluster, _) = crate::sesame::secret::generate_age_keypair(
        crate::sesame::types::AgeKeyScope::ClusterWide,
        &[7; 32],
        0,
    )
    .unwrap();
    council
        .write(crate::council::RaftRequest::SecurityStateInit(Box::new(
            crate::sesame::types::SecurityState {
                age_keypairs: vec![cluster],
                ..Default::default()
            },
        )))
        .await
        .unwrap();
    let (keypair, sealed) = namespace_key_and_sealed_value("shop", &[7; 32]);
    let spec = sealed_shop_app(&sealed);
    let ids = agent
        .supervisor
        .deploy_app("web", "shop", &spec, Instant::now())
        .await
        .unwrap();
    (council, agent, volumes, spec, ids[0].clone(), keypair)
}

/// Play the agent loop for a deploy worker: answer its first ask (the key
/// isn't here), let the key arrive, then answer until the worker is done.
async fn answer_until_the_key_arrives(
    agent: &mut BunAgent<MockGrill>,
    ops: &mut mpsc::Receiver<DeployOp>,
    council: &CouncilNode,
    keypair: crate::sesame::types::AgeKeypair,
) {
    let first = ops.recv().await.expect("the worker asks the loop");
    agent.handle_deploy_op(first).await;
    council
        .write(crate::council::RaftRequest::RotateSecretKey {
            scope: keypair.scope.clone(),
            new_keypair: keypair,
        })
        .await
        .unwrap();
    while let Some(op) = ops.recv().await {
        agent.handle_deploy_op(op).await;
    }
}

/// The retry that makes "the launch will be retried" true, at its first
/// level: the deploy worker asks the loop again, off the loop, and the
/// launch goes ahead as soon as the namespace's key is on the node.
#[tokio::test]
async fn a_sealed_launch_waits_for_the_namespaces_key_and_goes_ahead_once_it_arrives() {
    let (council, mut agent, _volumes, spec, id, keypair) = agent_before_shops_key().await;
    let (ops_tx, mut ops_rx) = mpsc::channel(8);
    let worker = tokio::spawn({
        let (spec, id) = (spec.clone(), id.clone());
        async move {
            DeployOps { tx: ops_tx }
                .prepare_fresh_instance(&id, "web", "shop", &spec)
                .await
        }
    });

    answer_until_the_key_arrives(&mut agent, &mut ops_rx, &council, keypair).await;

    let prepared = match worker.await.unwrap() {
        Ok(prepared) => prepared,
        Err(error) => panic!("the launch didn't wait for the key: {error}"),
    };
    assert!(
        prepared
            .oci_spec
            .process
            .env
            .contains(&"DB_PASSWORD=db-password".to_string()),
        "{:?}",
        prepared.oci_spec.process.env
    );
}

/// A rolling replacement that fails aborts its rollout, and the leader
/// marks the version failed. A key that is a moment late mustn't do that:
/// the replacement waits for it like a first start does.
#[tokio::test]
async fn a_rolling_replacement_waits_for_the_namespaces_key_instead_of_failing_the_rollout() {
    let (council, mut agent, _volumes, spec, id, keypair) = agent_before_shops_key().await;
    let (ops_tx, mut ops_rx) = mpsc::channel(8);
    let worker = tokio::spawn({
        let (spec, id) = (spec.clone(), id.clone());
        async move {
            DeployOps { tx: ops_tx }
                .prepare_rolling_instance(&id, "web", "shop", &spec, None)
                .await
        }
    });

    answer_until_the_key_arrives(&mut agent, &mut ops_rx, &council, keypair).await;

    let oci_spec = match worker.await.unwrap() {
        Ok(oci_spec) => oci_spec,
        Err(error) => panic!("the replacement didn't wait for the key: {error}"),
    };
    assert!(
        oci_spec
            .process
            .env
            .contains(&"DB_PASSWORD=db-password".to_string()),
        "{:?}",
        oci_spec.process.env
    );
}

/// An app that stops its old instance before it starts the new one
/// (`max_surge = 0`) has nothing running between the two. The wait for a
/// late key has to fall before the stop, while the old instance still
/// serves, and a key that never comes has to leave the old instance alone.
#[tokio::test]
async fn a_stop_first_rollout_waits_for_the_key_before_it_stops_the_old_instance() {
    let (_council, mut agent, _volumes, sealed_spec, _id, _keypair) =
        agent_before_shops_key().await;
    // `agent_before_shops_key` leaves a Pending instance behind; start from
    // a running, unsealed version instead.
    let grill = agent.supervisor.grill().clone();
    let rollout =
        "[app.shopfront.deploy]\nmax_surge = 0\nmax_unavailable = 1\ndrain_timeout = \"0s\"\n";
    let first = Config::parse(&format!(
        "[app.shopfront]\nimage = \"web:v1\"\nnamespace = \"shop\"\n{rollout}"
    ))
    .unwrap();
    let (events, mut stream) = mpsc::channel(256);
    agent.deploy(first, &events).await;
    drop(events);
    let mut started = Vec::new();
    while let Some(event) = stream.recv().await {
        started.push(event);
    }
    assert!(
        started
            .iter()
            .any(|event| matches!(event, ApplyEvent::Complete { .. })),
        "the first version runs: {started:?}"
    );
    let sealed = sealed_spec.env["DB_PASSWORD"].as_str().to_string();
    let second = Config::parse(&format!(
        "[app.shopfront]\nimage = \"web:v2\"\nnamespace = \"shop\"\n{rollout}\
         [app.shopfront.env]\nDB_PASSWORD = \"{sealed}\"\n"
    ))
    .unwrap();
    let calls_before = grill.calls().len();

    let (events, mut stream) = mpsc::channel(256);
    agent.deploy(second, &events).await;
    drop(events);
    let mut rolled = Vec::new();
    while let Some(event) = stream.recv().await {
        rolled.push(event);
    }

    assert!(
        rolled.iter().any(|event| matches!(
            event,
            ApplyEvent::Error { message, .. } if message.contains("hasn't reached this node after")
        )),
        "the rollout failed for its key: {rolled:?}"
    );
    let stopped: Vec<(String, InstanceId)> = grill
        .calls()
        .split_off(calls_before)
        .into_iter()
        .filter(|(call, _)| call == "stop" || call == "kill")
        .collect();
    assert!(
        stopped.is_empty(),
        "the old instance was stopped before the key was here: {stopped:?}"
    );
}

/// The key is on the node, but it was wrapped with another master key, so
/// this node can't open it. Waiting won't help, and saying the key hasn't
/// arrived would send the operator looking in the wrong place.
#[tokio::test]
async fn a_namespace_key_this_node_cannot_unwrap_is_its_own_refusal() {
    let council = council().await;
    let (mut agent, _tx, _shutdown) = clustered_agent(Arc::clone(&council));
    // The agent's wrapping key is [7; 32]; this key was wrapped with [8; 32].
    let (keypair, sealed) = namespace_key_and_sealed_value("shop", &[8; 32]);
    council
        .write(crate::council::RaftRequest::SecurityStateInit(Box::new(
            crate::sesame::types::SecurityState {
                age_keypairs: vec![keypair],
                ..Default::default()
            },
        )))
        .await
        .unwrap();
    let spec = sealed_shop_app(&sealed);
    let ids = agent
        .supervisor
        .deploy_app("web", "shop", &spec, Instant::now())
        .await
        .unwrap();

    let Err(error) = agent
        .prepare_fresh_instance(&ids[0], "web", "shop", &spec)
        .await
    else {
        panic!("a sealed value launched with no key that opens");
    };

    let BunError::DeployFailed { reason, .. } = &error else {
        panic!("{error:?}");
    };
    assert!(
        reason.contains("doesn't open with this node's master key"),
        "{reason}"
    );
    assert!(!reason.contains("hasn't reached"), "{reason}");
    assert!(!reason.contains("retried"), "{reason}");
}

/// `Box` stands in for the test agent wrapper: `start` wants something that
/// derefs to the agent and can move into a task.
fn boxed(agent: BunAgent<MockGrill>) -> Box<BunAgent<MockGrill>> {
    Box::new(agent)
}

/// A join consumes its token through a council write. On a leader that has
/// lost quorum the write waits until the leader steps down, or longer.
#[tokio::test]
async fn status_answers_while_a_join_waits_on_a_council_without_quorum() {
    let council = council().await;
    let (token, join_token) = crate::sesame::join::create_join_token(
        crate::sesame::join::DEFAULT_JOIN_TOKEN_TTL,
        "node-99",
    )
    .unwrap();
    council
        .write(crate::council::RaftRequest::CreateJoinToken(join_token))
        .await
        .unwrap();
    let (agent, tx, shutdown) = clustered_agent(Arc::clone(&council));
    let running = RunningAgent::start(boxed(agent), tx.clone(), shutdown);
    council.hang_writes();
    running.measure_from_here();
    let (response, _bundle) = oneshot::channel();
    tx.send(AgentCommand::JoinIssue {
        token,
        node_id: "node-99".into(),
        csr_der: vec![],
        address: None,
        response,
    })
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    running
        .assert_responsive("a join waited on a council write that never returns")
        .await;
}

/// Signing an image attaches the signature through a council write too.
#[tokio::test]
async fn status_answers_while_signing_waits_on_a_council_without_quorum() {
    let council = council().await;
    let (agent, tx, shutdown) = clustered_agent(Arc::clone(&council));
    let running = RunningAgent::start(boxed(agent), tx.clone(), shutdown);
    council.hang_writes();
    running.measure_from_here();
    let key = crate::pickle::signing::SigningKey::generate().unwrap();
    let digest = crate::pickle::types::Digest::from_sha256_hex(&"1".repeat(64));
    let (response, _signed) = oneshot::channel();
    tx.send(AgentCommand::SignImage {
        submission: key.sign(&digest).unwrap(),
        response,
    })
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    running
        .assert_responsive("signing waited on a council write that never returns")
        .await;
}

/// `Council` clones the whole desired state to answer. That's milliseconds
/// today; the scenario guards it as the state grows.
#[tokio::test]
async fn status_answers_while_council_status_clones_the_desired_state() {
    let council = council().await;
    for index in 0..200 {
        let (_, join_token) = crate::sesame::join::create_join_token(
            crate::sesame::join::DEFAULT_JOIN_TOKEN_TTL,
            &format!("node-{index}"),
        )
        .unwrap();
        council
            .write(crate::council::RaftRequest::CreateJoinToken(join_token))
            .await
            .unwrap();
    }
    let (agent, tx, shutdown) = clustered_agent(Arc::clone(&council));
    let running = RunningAgent::start(boxed(agent), tx.clone(), shutdown);
    running.measure_from_here();
    for _ in 0..20 {
        let (response, status) = oneshot::channel();
        tx.send(AgentCommand::Council { response }).await.unwrap();
        status.await.unwrap();
    }
    running
        .assert_responsive("council status cloned the desired state twenty times")
        .await;
}

/// A registry that accepts connections and never answers.
async fn silent_registry() -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let task = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    (address, task)
}

/// `UpgradeApply` fetches the new binary before it answers. Against a
/// registry that hangs, one attempt waits 5 s for headers and the fetch
/// retries for up to 75 s, all of it on the loop.
#[tokio::test]
async fn status_answers_while_an_upgrade_fetches_from_a_silent_registry() {
    use crate::upgrade::signing::{encode_public_key, generate_keypair, sha256_hex, sign};

    let dir = tempfile::tempdir().unwrap();
    let binary_dir = dir.path().join("bin");
    std::fs::create_dir_all(&binary_dir).unwrap();
    let running_version: crate::upgrade::BinaryVersion = "0.1.0".parse().unwrap();
    let store = crate::upgrade::store::BinaryStore::new(binary_dir.clone(), "bun".to_string());
    store
        .stage(
            &running_version,
            b"old binary",
            &crate::upgrade::signing::SignatureEnvelope {
                schema: 1,
                sha256: sha256_hex(b"old binary"),
                embedded: String::new(),
                external: None,
            },
        )
        .unwrap();
    store.activate(&running_version).unwrap();
    let (release_pkcs8, release_public) = generate_keypair().unwrap();
    let manager = crate::upgrade::manager::UpgradeManager::new(
        &crate::config::node::UpgradeSection {
            binary_dir: Some(binary_dir.clone()),
            release_keys_override: Some(vec![encode_public_key(&release_public)]),
            ..Default::default()
        },
        &dir.path().join("data"),
        &binary_dir.join("bun"),
        running_version,
        vec!["bun".to_string()],
    )
    .unwrap();

    let (registry, _registry) = silent_registry().await;
    let binary = b"the next bun".to_vec();
    let directive = crate::upgrade::types::UpgradeDirective {
        upgrade_id: "upgrade-1".into(),
        target_version: "0.2.0".parse().unwrap(),
        binary_sha256: sha256_hex(&binary),
        embedded_signature: sign(&release_pkcs8, &binary).unwrap(),
        external_signature: None,
        source: crate::upgrade::types::BinarySource::Pickle {
            registry_address: registry,
        },
        network_provenance: true,
        allow_downgrade: false,
    };

    let (mut agent, tx, shutdown) = test_agent();
    agent.set_upgrade_manager(manager);
    let running = RunningAgent::start(agent, tx.clone(), shutdown);
    running.measure_from_here();
    let (response, _applied) = oneshot::channel();
    tx.send(AgentCommand::UpgradeApply {
        directive,
        response,
        answer_delivered: None,
    })
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    running
        .assert_responsive("an upgrade fetched its binary from a registry that never answers")
        .await;
}

// Egress DNS re-resolution (`reresolve_egress`) has no scenario: it runs only
// with a loaded eBPF program, which a unit test can't construct. The lookups
// run in a task now; `egress_resolution`'s tests cover what it resolves and
// which bindings an answer may still change. The execution fence that follows
// a failed egress stop needs no eBPF program, and has a scenario below the
// retirement ones.

// ---- disk, kernel and subprocesses -------------------------------------------

/// Retiring an instance removes its identity directory and record inline.
#[tokio::test]
async fn status_answers_while_a_retirement_removes_artifacts() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 1)).await);
    let running = RunningAgent::start(agent, tx.clone(), shutdown);
    running.stalls.set(LoopStall::ArtifactCleanup, STALL);
    running.measure_from_here();
    let before = calls_of(&grill, "stop");
    let (response, _stopped) = oneshot::channel();
    tx.send(AgentCommand::Retire {
        app_name: "web".into(),
        namespace: "default".into(),
        response,
    })
    .await
    .unwrap();
    wait_for_calls(&grill, "stop", before, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    running
        .assert_responsive("a retirement removed the instance's artifacts")
        .await;
}

/// Past the turn's runtime budget, inside the stop's patience.
const SLOW_RUNTIME: std::time::Duration = std::time::Duration::from_millis(1500);

/// Stop `web` through the loop, check the loop stays responsive while the
/// stop retires the instance, and return the stop's answer. `slow_calls`
/// counts the slow runtime call, which the stop must reach.
async fn stop_through_a_slow_retirement(
    running: &RunningAgent,
    grill: &MockGrill,
    slow_calls: impl Fn(&MockGrill) -> usize,
) -> Result<(), BunError> {
    let before = slow_calls(grill);
    let (response, stopped) = oneshot::channel();
    running
        .tx
        .send(AgentCommand::Stop {
            app_name: "web".into(),
            namespace: "default".into(),
            response,
        })
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while slow_calls(grill) == before {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the stop never reached the slow runtime call");
    let latency = running.status_latency().await;
    assert!(
        latency.is_some_and(|latency| latency < running.budget()),
        "status took {latency:?} while retirement waited on the runtime"
    );
    tokio::time::timeout(std::time::Duration::from_secs(10), stopped)
        .await
        .expect("the stop was never answered")
        .expect("the stop's waiter was dropped")
}

/// Retiring a stopped instance asks the runtime for its network reference.
/// On runc that waits for the instance's lifecycle lock, behind the health
/// sweep's and the status reader's state reads, and the turn's budget used
/// to run out first: the stop answered "the runtime did not answer for the
/// network reference within the turn" (#387). The read now finishes off the
/// loop and the stop answers once it has, having asked the runtime once.
#[tokio::test]
async fn a_stop_waits_out_a_network_reference_read_slower_than_the_turn() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 1)).await);
    let running = RunningAgent::start(agent, tx, shutdown);
    grill.set_call_delay(MockCall::NetworkReference, Some(SLOW_RUNTIME));
    running.measure_from_here();
    let stopped =
        stop_through_a_slow_retirement(&running, &grill, MockGrill::network_reference_reads).await;
    assert!(stopped.is_ok(), "{stopped:?}");
    assert_eq!(grill.network_reference_reads(), 1);
    running
        .assert_responsive("a stop read the network reference")
        .await;
}

/// The same for the release itself, of a reference the agent holds.
#[tokio::test]
async fn a_stop_waits_out_a_network_reference_release_slower_than_the_turn() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let root = tempfile::tempdir().unwrap();
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    let reference = original_test_network_reference();
    grill.set_network_reference(reference.clone()).await;
    expect_complete(&drain_deploy(&mut agent, replicated("web", 1)).await);
    assert_eq!(
        agent.network_references.get(&reference.instance_id),
        Some(&reference)
    );
    let running = RunningAgent::start(agent, tx, shutdown);
    grill.set_call_delay(MockCall::ReleaseNetworkReference, Some(SLOW_RUNTIME));
    running.measure_from_here();
    let stopped = stop_through_a_slow_retirement(&running, &grill, |grill| {
        calls_of(grill, "release_network_reference")
    })
    .await;
    assert!(stopped.is_ok(), "{stopped:?}");
    assert_eq!(calls_of(&grill, "release_network_reference"), 1);
    running
        .assert_responsive("a stop released the network reference")
        .await;
}

/// The test above failed under load with two release calls (#1620): once
/// the release landed, the journal write that forgets the hold outlasted
/// the turn, and the retry found the hold no longer recorded and handed it
/// back again. Holding every journal write past the turn's deadline makes
/// that the path every run takes. The runtime confirmed the first release,
/// so the retry only finishes the bookkeeping.
#[tokio::test]
async fn a_stop_whose_forget_write_outlasts_the_turn_releases_the_reference_once() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let root = tempfile::tempdir().unwrap();
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    let reference = original_test_network_reference();
    grill.set_network_reference(reference.clone()).await;
    expect_complete(&drain_deploy(&mut agent, replicated("web", 1)).await);
    let running = RunningAgent::start(agent, tx, shutdown);
    running
        .stalls
        .set(LoopStall::Persist, OUTLASTS_THE_TURN_DEADLINE);
    let (response, stopped) = oneshot::channel();
    running
        .tx
        .send(AgentCommand::Stop {
            app_name: "web".into(),
            namespace: "default".into(),
            response,
        })
        .await
        .unwrap();
    let stopped = tokio::time::timeout(std::time::Duration::from_secs(30), stopped)
        .await
        .expect("the stop was never answered")
        .expect("the stop's waiter was dropped");
    assert!(stopped.is_ok(), "{stopped:?}");
    assert_eq!(calls_of(&grill, "release_network_reference"), 1);
}

/// When a stop the egress fence relies on fails, the fence force-kills the
/// app, but only once the runtime confirms each instance still holds its
/// original address (#357). On runc that read waits for the lifecycle lock,
/// as retirement's does (#387), and it used to fail on the turn's budget,
/// leaving the app running until a later egress check fenced it again
/// (#393). The read now finishes off the loop: the stop keeps its waiters
/// until the fence holds, and the runtime is asked once.
#[tokio::test]
async fn a_failed_stop_fences_through_a_network_reference_read_slower_than_the_turn() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    grill.set_container_ip(std::net::Ipv4Addr::new(10, 0, 0, 7));
    grill
        .set_network_reference(original_test_network_reference())
        .await;
    expect_complete(&drain_deploy(&mut agent, replicated("web", 1)).await);
    let id = InstanceId("default__web-0".into());
    grill.set_fail_stop(true);
    // An operator stop is pending when the egress fence comes to rely on it.
    let (response, stopped) = oneshot::channel();
    agent
        .request_app_stop("web".into(), "default".into(), StopPurpose::Stop, response)
        .await;
    agent.stop_app_unattended("web", "default").await.unwrap();
    let reads_before = grill.network_reference_reads();
    grill.set_call_delay(MockCall::NetworkReference, Some(SLOW_RUNTIME));
    let running = RunningAgent::start(agent, tx, shutdown);
    running.measure_from_here();

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while grill.network_reference_reads() == reads_before {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the fence never read the network reference");
    let latency = running.status_latency().await;
    assert!(
        latency.is_some_and(|latency| latency < running.budget()),
        "status took {latency:?} while the fence waited on the runtime"
    );
    let answer = tokio::time::timeout(std::time::Duration::from_secs(10), stopped)
        .await
        .expect("the stop was never answered")
        .expect("the stop's waiter was dropped");
    assert!(answer.is_err(), "the stop must report its failure");
    let kills = grill
        .calls()
        .iter()
        .filter(|(op, i)| op == "kill" && i == &id)
        .count();
    assert_eq!(kills, 1, "the stop was answered before the fence held");
    assert_eq!(grill.network_reference_reads(), reads_before + 1);
    running
        .assert_responsive("the execution fence read the network reference")
        .await;
}

/// The tick applies the perimeter ruleset with an `nft` subprocess when
/// membership changes (and on the first tick).
#[tokio::test]
async fn status_answers_while_the_tick_applies_the_firewall() {
    let (mut agent, tx, shutdown) = test_agent();
    agent.set_perimeter_enabled(true);
    let running = RunningAgent::start(agent, tx, shutdown);
    running.stalls.set(LoopStall::Firewall, STALL);
    running.measure_from_here();
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    running
        .assert_responsive("the tick applied the perimeter firewall")
        .await;
}

/// Injecting a workload fault reads every target's pid, one at a time, before
/// it signals or writes a cgroup.
#[tokio::test]
async fn status_answers_while_a_fault_reads_its_targets() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 5)).await);
    let running = RunningAgent::start(agent, tx.clone(), shutdown);
    // No pid comes back, so nothing is signalled; the reads are the cost. A
    // resume has no replica minimum to refuse it first.
    grill.set_pid_delay(Some(STALL / 5));
    running.measure_from_here();
    let (response, _injected) = oneshot::channel();
    tx.send(AgentCommand::InjectFault {
        reservation: None,
        replica_evidence: None,
        injection: None,
        request: crate::smoker::types::FaultRequest {
            author: None,
            workload: Default::default(),
            task_index: None,
            fault_type: crate::smoker::types::FaultType::Resume,
            target_service: "web".into(),
            namespace: Some("default".into()),
            target_instance: None,
            target_node: None,
            duration: std::time::Duration::from_secs(60),
            injected_by: "harness".into(),
            reason: None,
            include_leader: false,
            override_safety: true,
            acknowledged: true,
        },
        response,
    })
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    running
        .assert_responsive("a resume fault read five target pids at 500 ms each")
        .await;
}

/// A cluster catalogue answer republishes the discovery view and rebuilds
/// routing, O(catalogue). Two thousand services must still fit in a turn.
#[tokio::test]
async fn status_answers_while_a_large_catalogue_is_published() {
    let (agent, tx, shutdown) = test_agent();
    let services = (0..2000).map(|index| {
        (
            crate::onion::service_id::ServiceId::new("default", format!("svc{index}")),
            8080,
            (0..3)
                .map(|replica| crate::onion::catalog::CatalogBackend {
                    execution: None,
                    node_id: format!("node-{replica}"),
                    node_ip: std::net::Ipv4Addr::new(192, 168, 1, 2 + replica),
                    host_port: 30000 + (index % 1000) as u16,
                    healthy: true,
                })
                .collect::<Vec<_>>(),
        )
    });
    let catalog = crate::onion::catalog::EndpointCatalog::rebuild(services).unwrap();
    let running = RunningAgent::start(agent, tx.clone(), shutdown);
    running.measure_from_here();
    for generation in 1..=3 {
        let (response, published) = oneshot::channel();
        tx.send(AgentCommand::SyncClusterCatalog {
            generation,
            catalog: Box::new(catalog.clone()),
            ingress: vec![],
            response,
        })
        .await
        .unwrap();
        published.await.unwrap().unwrap();
    }
    running
        .assert_responsive("a two-thousand-service catalogue was published three times")
        .await;
}

// ---- consumer synchronisation (#505) ------------------------------------------

/// How long one discovery-journal write takes in the consumer scenarios.
/// The 0.1.4 candidate's compressed soak logged consumer syncs of 1.0 to
/// 1.2 s that journalled three writes each, so about 400 ms a write.
const SOAK_JOURNAL_WRITE: std::time::Duration = std::time::Duration::from_millis(400);

/// An agent enrolled as a cluster consumer that has just recovered its
/// ownership, so its view is withdrawn and nothing routes yet. Returns the
/// agent, its state directory, and a leader answer to publish.
pub(super) async fn recovered_consumer() -> (
    BunAgent<MockGrill>,
    tempfile::TempDir,
    crate::onion::catalog::EndpointCatalog,
    Vec<crate::cluster::orchestrate::IngressAssignment>,
) {
    let root = tempfile::tempdir().unwrap();
    let (mut agent, _, _) = test_cluster_fault_agent().await;
    agent.set_records_dir(root.path().to_owned());
    agent
        .supervisor
        .grill()
        .set_launch_inventory(Vec::new())
        .await;
    let identity = crate::bun::consumer_owners::ConsumerIdentity {
        node_id: crate::meat::NodeId::new("test"),
        cluster_identity: [42; 32],
    };
    agent
        .recover_consumer_ownership(&root.path().join("discovery"), identity)
        .await
        .unwrap();
    let (catalog, ingress) = cluster_publication_fixture();
    (agent, root, catalog, ingress)
}

/// The fixture's catalogue with its one remote backend moved to another
/// port: a new view, replaced in place.
fn moved_remote_backend() -> crate::onion::catalog::EndpointCatalog {
    crate::onion::catalog::EndpointCatalog::rebuild([(
        crate::onion::service_id::ServiceId::new("default", "remote"),
        8080,
        vec![crate::onion::catalog::CatalogBackend {
            execution: None,
            node_id: "other-node".into(),
            node_ip: "192.168.1.2".parse().unwrap(),
            host_port: 30011,
            healthy: true,
        }],
    )])
    .unwrap()
}

/// Send one leader answer, as the placement poll does.
async fn sync_consumer(
    tx: &mpsc::Sender<AgentCommand>,
    generation: u64,
    catalog: crate::onion::catalog::EndpointCatalog,
    ingress: Vec<crate::cluster::orchestrate::IngressAssignment>,
) -> oneshot::Receiver<Result<ConsumerUpdate, BunError>> {
    let (response, reply) = oneshot::channel();
    tx.send(AgentCommand::SyncClusterConsumer {
        generation,
        catalog: Box::new(catalog),
        ingress,
        withdrawals: vec![],
        requested_at_ns: crate::onion::lease::boot_clock_ns(),
        response,
    })
    .await
    .unwrap();
    reply
}

/// The 0.1.4 candidate's compressed soak (#505): every slow command turn
/// was `sync_cluster_consumer`, 300 to 700 ms through setup and 1.0 to
/// 1.2 s after a leader kill. A sync that changes the view journals it
/// before installing it, then marks it active, then forgets the views it
/// replaced: three fsync'd writes in one turn, and five when the first
/// answer after a recovery withdraws everything first. At the soak's
/// 400 ms a write, either sync must journal at most one write in any turn,
/// and a status queued behind it must still be answered.
///
/// The verdict counts writes per turn instead of timing the status. A
/// status may wait two turns of one slowed write each, which leaves about
/// 200 ms of the budget for the host's real fsyncs, and on a loaded hosted
/// macOS runner `F_FULLFSYNC` took about 570 ms (#585), the #508 class.
#[tokio::test]
async fn status_answers_while_a_consumer_sync_journals_to_a_slow_disk() {
    let (agent, _root, catalog, ingress) = recovered_consumer().await;
    let lease = agent.view_lease_handle();
    let running = run_restarted(agent);
    running.stalls.set(LoopStall::Persist, SOAK_JOURNAL_WRITE);
    running.measure_from_here();
    for (generation, catalog, view) in [
        (1, catalog, "the first answer after a recovery"),
        (2, moved_remote_backend(), "a changed view"),
    ] {
        let reply = sync_consumer(&running.tx, generation, catalog, ingress.clone()).await;
        let mid_sync = running.status_latency().await;
        assert!(
            mid_sync.is_some(),
            "status went unanswered while {view} journalled to a slow disk"
        );
        let update = tokio::time::timeout(std::time::Duration::from_secs(10), reply)
            .await
            .expect("the sync was never answered")
            .unwrap()
            .unwrap();
        assert!(update.published, "{view} was not published");
        assert!(lease.is_valid(), "{view} did not renew the view lease");
    }
    let after_syncs = running.status_latency().await;
    let most_in_a_turn = running.stalls.most_in_a_turn(LoopStall::Persist);
    let worst = running.meter.worst_turn();
    stop(running).await;

    assert!(
        after_syncs.is_some(),
        "status went unanswered after the consumer syncs"
    );
    assert!(
        most_in_a_turn <= 1,
        "one turn journalled {most_in_a_turn} writes to a slow disk (the worst turn \
         was {worst:?}); a consumer sync step may journal one"
    );
}

/// A file handle whose close holds the thread that runs it for
/// [`CLOSE_STALL`], the way the last close of an unlinked file waits for
/// the ext4 journal on a busy disk (#2565).
struct StalledClose;

/// How long a [`StalledClose`] holds its thread: well past the turn budget,
/// and short of [`STALL`], the journal write the turn gives up on.
///
/// It is also the bound on the worst turn, plus how starved the host was
/// ([`HostLateness`]), which makes the bound sound whatever the host's
/// speed (#2801). The sibling starts the close while a turn waits for its
/// deadline, so a close that held the timers holds that turn for longer
/// than the whole close, and a turn that waited out the stalled write
/// takes [`STALL`]. A turn that gave up at its deadline ends 1.5 s inside
/// it, room for a coverage build on a loaded host.
const CLOSE_STALL: std::time::Duration = std::time::Duration::from_millis(2000);

impl Drop for StalledClose {
    fn drop(&mut self) {
        std::thread::sleep(CLOSE_STALL);
    }
}

/// How late a plain OS thread's sleeps wake while a scenario runs: how
/// starved of CPU the whole process is, as on a host at a load average of
/// 28 with the test at background priority, where one of these scenarios
/// saw an 11 s turn (#2801).
///
/// It runs outside tokio, so a worker stuck in a system call, which is what
/// [`StalledClose`] and [`StalledStream`] provoke, doesn't make it late: on
/// a host with CPU to spare it stays near zero and the bound stays tight.
struct HostLateness {
    worst_nanos: Arc<std::sync::atomic::AtomicU64>,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl HostLateness {
    const STEP: std::time::Duration = std::time::Duration::from_millis(10);

    fn start() -> Self {
        let worst_nanos = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (worst, stopping) = (Arc::clone(&worst_nanos), Arc::clone(&stop));
        std::thread::spawn(move || {
            while !stopping.load(std::sync::atomic::Ordering::Relaxed) {
                let asked = std::time::Instant::now();
                std::thread::sleep(Self::STEP);
                let late = asked.elapsed().saturating_sub(Self::STEP);
                let nanos = u64::try_from(late.as_nanos()).unwrap_or(u64::MAX);
                worst.fetch_max(nanos, std::sync::atomic::Ordering::Relaxed);
            }
        });
        Self { worst_nanos, stop }
    }

    fn worst(&self) -> std::time::Duration {
        std::time::Duration::from_nanos(self.worst_nanos.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// [`TURN_BUDGET`] plus the worst lateness so far: the wall-clock bound
    /// for a turn or a status answer that a starved host stretched, which a
    /// coverage build at a load average of twice the cores can do by
    /// hundreds of milliseconds (#2955).
    fn turn_budget(&self) -> std::time::Duration {
        TURN_BUDGET + self.worst()
    }
}

impl Drop for HostLateness {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The 0.3.4 jobs final (#2565): a `consumer_sync/activate` turn took
/// 1,073 ms against its 500 ms deadline. The step's journal write was slow,
/// so the turn waited on `timeout_at(turn_deadline)`, but the timer fired
/// 570 ms late: no thread was driving tokio's timers. A tokio worker drives
/// them only while it parks, and the one that last did was blocked in a
/// file `close()` some other task made on it, behind a journal commit.
///
/// Here a sibling task wakes on a timer while a consumer step's journal
/// write is stalled, on a two-worker runtime like Bun's, and drops a handle
/// whose close takes 2 s. It drops it the way Bun's async code now must,
/// through [`DropOffRuntime`](crate::off_runtime_drop::DropOffRuntime), so
/// the close runs on the blocking pool and every turn still ends at its
/// deadline, well before the close does. With a plain `drop(StalledClose)`
/// in its place, the worst turn took 1.70 s (with a 1.5 s close) in every
/// one of six runs, the 0.3.4 shape exactly. That
/// variant isn't kept as a test: it pins tokio's scheduling (which worker
/// holds the timer driver), not ours.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_close_stalled_on_another_task_does_not_hold_a_consumer_turn_past_its_deadline() {
    let (agent, _root, catalog, ingress) = recovered_consumer().await;
    let running = run_restarted(agent);
    let host = HostLateness::start();
    running.stalls.set(LoopStall::Persist, STALL);
    running.measure_from_here();
    let reply = sync_consumer(&running.tx, 1, catalog, ingress).await;
    let sibling = tokio::spawn(async {
        // Woken by the timer, so on the worker that was driving it.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(crate::off_runtime_drop::DropOffRuntime::new(StalledClose));
    });
    sibling.await.unwrap();
    // Long enough for the inline close to have held the loop throughout.
    tokio::time::sleep(CLOSE_STALL).await;
    let worst = running.meter.worst_turn();
    drop(reply);
    stop(running).await;

    let worst = worst.expect("no turn ran");
    let late = host.worst();
    assert!(
        worst.took < CLOSE_STALL + late,
        "the worst loop turn took {worst} while another task's close stalled for \
         {CLOSE_STALL:?}; a turn that gives up at its {TURN_RUNTIME_BUDGET:?} deadline \
         ends before the close does (the host woke threads up to {late:?} late)"
    );
}

/// A stream whose every write holds the thread that makes it for
/// [`CLOSE_STALL`], the way `write(2)` to stderr waits when stderr is a
/// file on a busy disk or a journal that's behind (#2592).
struct StalledStream;

impl std::io::Write for StalledStream {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        std::thread::sleep(CLOSE_STALL);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// #1412's profiling (#2592): on a loaded Mac Studio, each `eprintln!` on
/// a tokio worker waited tens of milliseconds in `write(2)` to a stderr
/// redirected to a file, and the process stalled for up to 5 s at a time.
/// It's #2565's shape with a write in place of a close: the worker that
/// last drove tokio's timers is stuck in a system call, so every deadline
/// in the process fires late.
///
/// Here a sibling task wakes on a timer while a consumer step's journal
/// write is stalled, on a two-worker runtime like Bun's, and prints two
/// diagnostics to a stream whose writes take 2 s each. It prints them
/// the way Bun's code now does, through a [`Diagnostics`] writer, whose
/// thread does the waiting, so every turn still ends at its deadline,
/// before the first write does. With `writeln!(StalledStream, ..)` on the
/// worker in its place (what `eprintln!` does), the worst turn took 9.2 s
/// with 1.5 s writes in each of five runs: stderr is unbuffered, so a
/// line's pieces are separate writes, and each waited. As with #2565's,
/// that variant isn't kept: it pins which worker holds tokio's timer driver.
/// `src/diag.rs` keeps a deterministic one, with a real pipe nobody reads
/// and a one-worker runtime.
///
/// [`Diagnostics`]: crate::diag::Diagnostics
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diagnostics_to_a_stalled_stream_do_not_hold_a_consumer_turn_past_its_deadline() {
    let (agent, _root, catalog, ingress) = recovered_consumer().await;
    let running = run_restarted(agent);
    let host = HostLateness::start();
    running.stalls.set(LoopStall::Persist, STALL);
    running.measure_from_here();
    let reply = sync_consumer(&running.tx, 1, catalog, ingress).await;
    let diagnostics =
        crate::diag::Diagnostics::spawn(StalledStream, StalledStream, crate::diag::QUEUE_LINES)
            .unwrap();
    let sibling = tokio::spawn(async move {
        // Woken by the timer, so on the worker that was driving it.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        for line in 0..2 {
            diagnostics.emit(
                crate::diag::Stream::Stderr,
                format_args!("bun: diagnostic {line} on a slow disk"),
            );
        }
    });
    sibling.await.unwrap();
    // Long enough for inline writes to have held the loop throughout.
    tokio::time::sleep(2 * CLOSE_STALL).await;
    let worst = running.meter.worst_turn();
    drop(reply);
    stop(running).await;

    let worst = worst.expect("no turn ran");
    let late = host.worst();
    assert!(
        worst.took < CLOSE_STALL + late,
        "the worst loop turn took {worst} while another task printed to a stream \
         whose writes stall for {CLOSE_STALL:?}; a turn that gives up at its \
         {TURN_RUNTIME_BUDGET:?} deadline ends before the first write does (the host \
         woke threads up to {late:?} late)"
    );
}

/// Counting the writes makes the split independent of the disk: whatever a
/// write costs, no consumer step pays for two. A recovery's first answer
/// journals five (withdrawing, withdrawn, receipts proven, publishing,
/// active) and a changed view three (publishing, active, compacted), in
/// that order, as they did in one turn before (#505).
#[tokio::test]
async fn a_consumer_sync_journals_at_most_one_write_a_turn() {
    let (mut agent, _root, catalog, ingress) = recovered_consumer().await;
    let lease = agent.view_lease_handle();
    for (generation, catalog, total) in [(1, catalog, 5), (2, moved_remote_backend(), 3)] {
        let (response, mut reply) = oneshot::channel();
        let mut writes_per_turn = Vec::new();
        let before = agent.loop_stalls.reached(LoopStall::Persist);
        agent
            .handle_command(AgentCommand::SyncClusterConsumer {
                generation,
                catalog: Box::new(catalog),
                ingress: ingress.clone(),
                withdrawals: vec![],
                requested_at_ns: crate::onion::lease::boot_clock_ns(),
                response,
            })
            .await;
        writes_per_turn.push(agent.loop_stalls.reached(LoopStall::Persist) - before);
        while !agent.consumer_syncs.is_idle() {
            assert!(
                reply.try_recv().is_err(),
                "generation {generation} was answered before its last step"
            );
            let before = agent.loop_stalls.reached(LoopStall::Persist);
            agent.continue_consumer_sync().await;
            writes_per_turn.push(agent.loop_stalls.reached(LoopStall::Persist) - before);
        }
        let update = reply.await.unwrap().unwrap();
        assert!(update.published);
        assert!(lease.is_valid());
        assert_eq!(
            agent.consumer_owner().unwrap().phase,
            crate::bun::consumer_owners::ConsumerPhase::Active
        );
        assert_eq!(
            writes_per_turn.iter().sum::<usize>(),
            total,
            "generation {generation}'s writes per turn: {writes_per_turn:?}"
        );
        assert!(
            writes_per_turn.iter().all(|writes| *writes <= 1),
            "a turn of generation {generation} journalled more than one write: \
             {writes_per_turn:?}"
        );
    }
}

/// A consumer that published a view, then restarted: the new process has
/// recovered its ownership from the journal the old one left, so the view
/// it published is withdrawn and nothing routes until the leader answers.
async fn restarted_consumer() -> (
    BunAgent<MockGrill>,
    tempfile::TempDir,
    crate::onion::catalog::EndpointCatalog,
    Vec<crate::cluster::orchestrate::IngressAssignment>,
) {
    let (mut agent, root, catalog, ingress) = recovered_consumer().await;
    let published = agent
        .synchronise_consumer(1, catalog.clone(), ingress.clone(), vec![])
        .await
        .unwrap();
    assert!(published.published);
    // The old process lets go of the journal's claim as it dies.
    drop(agent);
    let (mut agent, _, _) = test_cluster_fault_agent().await;
    agent.set_records_dir(root.path().to_owned());
    agent
        .supervisor
        .grill()
        .set_launch_inventory(Vec::new())
        .await;
    let identity = crate::bun::consumer_owners::ConsumerIdentity {
        node_id: crate::meat::NodeId::new("test"),
        cluster_identity: [42; 32],
    };
    agent
        .recover_consumer_ownership(&root.path().join("discovery"), identity)
        .await
        .unwrap();
    (agent, root, catalog, ingress)
}

/// The 0.1.5 candidate's compressed soak (#603): a node's first consumer
/// sync after its bun restarted took 1092 ms in its command turn, where
/// that node's earlier syncs took 290 to 800 ms. The command turn built the
/// candidate view, which reads the runtime's whole launch inventory from
/// disk, and then journalled the view's first write: two slow awaits in one
/// turn, on a disk a restart had just left cold.
///
/// Counting both per turn keeps the verdict independent of the disk. The
/// first answer after a restart reads the inventory once and journals five
/// writes (withdrawing, withdrawn, receipts proven, publishing, active),
/// and no turn may take more than one of those six.
#[tokio::test]
async fn the_first_consumer_sync_after_a_restart_takes_one_slow_await_a_turn() {
    let (mut agent, _root, catalog, ingress) = restarted_consumer().await;
    let lease = agent.view_lease_handle();
    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::from_millis(50));
    agent
        .supervisor
        .grill()
        .set_inventory_delay(Some(std::time::Duration::from_millis(50)));
    let reached = |agent: &BunAgent<MockGrill>| {
        (
            agent.loop_stalls.reached(LoopStall::Persist),
            agent.loop_stalls.reached(LoopStall::RuntimeInventory),
        )
    };
    let mut per_turn = Vec::new();
    let (response, mut reply) = oneshot::channel();
    let before = reached(&agent);
    agent
        .handle_command(AgentCommand::SyncClusterConsumer {
            generation: 1,
            catalog: Box::new(catalog),
            ingress,
            withdrawals: vec![],
            requested_at_ns: crate::onion::lease::boot_clock_ns(),
            response,
        })
        .await;
    let after = reached(&agent);
    per_turn.push((after.0 - before.0, after.1 - before.1));
    while !agent.consumer_syncs.is_idle() {
        assert!(
            reply.try_recv().is_err(),
            "the sync was answered before its last step"
        );
        let before = reached(&agent);
        agent.continue_consumer_sync().await;
        let after = reached(&agent);
        per_turn.push((after.0 - before.0, after.1 - before.1));
    }
    let update = reply.await.unwrap().unwrap();
    assert!(update.published);
    assert!(lease.is_valid());
    assert_eq!(
        agent.consumer_owner().unwrap().phase,
        crate::bun::consumer_owners::ConsumerPhase::Active
    );
    let writes: usize = per_turn.iter().map(|(writes, _)| writes).sum();
    let reads: usize = per_turn.iter().map(|(_, reads)| reads).sum();
    assert_eq!(
        (writes, reads),
        (5, 1),
        "(writes, inventory reads) per turn: {per_turn:?}"
    );
    assert!(
        per_turn.iter().all(|(writes, reads)| writes + reads <= 1),
        "a turn took more than one slow await; (writes, inventory reads) per turn: \
         {per_turn:?}"
    );
}

/// The CPU time this process has used so far, user and system, on every
/// thread. Unlike the wall clock, it doesn't grow while a busy machine
/// leaves the test waiting for a core, so it measures work.
fn process_cpu_time() -> std::time::Duration {
    // SAFETY: `rusage` is plain old data, for which all-zero bytes are a
    // valid value, and `getrusage` only writes into the struct we pass.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `RUSAGE_SELF` is a valid target and `usage` a valid,
    // exclusively borrowed out-pointer for the duration of the call.
    let status = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    assert_eq!(status, 0, "getrusage failed");
    let duration = |time: libc::timeval| {
        std::time::Duration::from_secs(time.tv_sec as u64)
            + std::time::Duration::from_micros(time.tv_usec as u64)
    };
    duration(usage.ru_utime) + duration(usage.ru_stime)
}

/// Take the loop's next turn for the consumer synchronisation under way,
/// as `run_loop` does, and return it as the meter saw it, with the CPU time
/// the process spent in it: the loop's own work and any blocking-pool work
/// it waited on.
///
/// The loop takes no step while a step's write is in flight (#1336). Its
/// `select!` waits for the write off the loop, then takes the landing turn,
/// which takes the step's remainder. So does this: a harness that took the
/// next step at once would be refused with "a consumer journal write is
/// still in flight" whenever a slow disk let a write outlast the turn's
/// deadline (#1396). The wait comes before the turn's clock starts, as it
/// does in the loop.
async fn consumer_sync_turn_and_work(
    agent: &mut BunAgent<MockGrill>,
) -> (crate::bun::loop_meter::TurnRecord, std::time::Duration) {
    let landed = if agent.discovery_write_in_flight() {
        Some(BunAgent::<MockGrill>::discovery_write_done(&mut agent.discovery_ownership).await)
    } else {
        None
    };
    let cpu = process_cpu_time();
    let turn = match landed {
        Some(outcome) => {
            let turn = agent.begin_landing_turn();
            agent.land_write_in_flight(outcome).await;
            turn
        }
        None => {
            let turn = agent.begin_consumer_sync_turn();
            agent.continue_consumer_sync().await;
            turn
        }
    };
    agent.consumer_syncs.end_turn();
    agent.turn_deadline = None;
    agent.loop_meter.finish(turn);
    let work = process_cpu_time().saturating_sub(cpu);
    (agent.loop_meter.last_turn().unwrap(), work)
}

/// Take a leader answer through the loop's consumer-sync turns, one step a
/// turn as `run_loop` does, and return each turn as the meter saw it.
async fn consumer_sync_turns(
    agent: &mut BunAgent<MockGrill>,
    generation: u64,
    catalog: crate::onion::catalog::EndpointCatalog,
    ingress: Vec<crate::cluster::orchestrate::IngressAssignment>,
) -> Vec<crate::bun::loop_meter::TurnRecord> {
    consumer_sync_turns_and_work(agent, generation, catalog, ingress)
        .await
        .into_iter()
        .map(|(turn, _)| turn)
        .collect()
}

/// [`consumer_sync_turns`], with the CPU time the process spent in each
/// turn: the loop's own work and any blocking-pool work it waited on.
async fn consumer_sync_turns_and_work(
    agent: &mut BunAgent<MockGrill>,
    generation: u64,
    catalog: crate::onion::catalog::EndpointCatalog,
    ingress: Vec<crate::cluster::orchestrate::IngressAssignment>,
) -> Vec<(crate::bun::loop_meter::TurnRecord, std::time::Duration)> {
    let (response, reply) = oneshot::channel();
    agent
        .handle_command(AgentCommand::SyncClusterConsumer {
            generation,
            catalog: Box::new(catalog),
            ingress,
            withdrawals: vec![],
            requested_at_ns: crate::onion::lease::boot_clock_ns(),
            response,
        })
        .await;
    let mut turns = Vec::new();
    while !agent.consumer_syncs.is_idle() {
        turns.push(consumer_sync_turn_and_work(agent).await);
    }
    let update = reply.await.unwrap().unwrap();
    assert!(
        update.published,
        "generation {generation} was not published"
    );
    turns
}

/// The 0.2.0 candidate's fast soak (#890): two nodes each took a
/// `consumer_sync` turn of about 1.9 s in the same second, and the log said
/// only `follow_up (consumer_sync)`. Seven steps share that name, and the
/// one that installs a view takes a journal write, the kernel's lock for
/// every service, and a firewall sync with runtime reads. Each turn now
/// names its step, and the meter keeps what its slow awaits took, so the
/// next slow turn's log line says where the time went.
#[tokio::test]
async fn each_consumer_sync_turn_names_its_step_and_times_its_slow_awaits() {
    let (mut agent, _root, catalog, ingress) = recovered_consumer().await;
    let write = std::time::Duration::from_millis(50);
    agent.loop_stalls.set(LoopStall::Persist, write);
    agent
        .supervisor
        .grill()
        .set_inventory_delay(Some(std::time::Duration::from_millis(50)));
    let all_turns = consumer_sync_turns(&mut agent, 1, catalog, ingress).await;
    // A write that outlasts the turn's 500 ms runtime budget carries on off
    // the loop, and the rest of its step runs in a later turn once it has
    // landed: `install` after the publish step's write, `landed` after any
    // other. The stall is 50 ms, but on a loaded host the write itself can
    // take the rest of the budget (#1619), so either may appear.
    let landing = |turn: &&crate::bun::loop_meter::TurnRecord| {
        matches!(
            turn.detail,
            Some("consumer_sync/landed" | "consumer_sync/install")
        )
    };
    let turns: Vec<_> = all_turns.iter().filter(|turn| !landing(turn)).collect();
    let steps: Vec<_> = turns.iter().map(|turn| turn.detail).collect();
    assert_eq!(
        steps,
        [
            "consumer_sync/candidate",
            "consumer_sync/journal",
            "consumer_sync/withdraw",
            "consumer_sync/prove_receipts",
            "consumer_sync/publish",
            "consumer_sync/activate",
            "consumer_sync/compact",
        ]
        .map(Some),
        "turns: {turns:?}"
    );
    for turn in &turns {
        assert_eq!(turn.branch, LoopBranch::FollowUp);
        let writes = turn.detail != Some("consumer_sync/candidate")
            && turn.detail != Some("consumer_sync/compact");
        assert_eq!(
            turn.part(TurnPart::JournalWrite)
                .is_some_and(|took| took >= write),
            writes,
            "{turn}'s journal write: {:?}",
            turn.part(TurnPart::JournalWrite)
        );
    }
    let candidate = &turns[0];
    assert!(
        candidate
            .part(TurnPart::RuntimeInventory)
            .is_some_and(|took| took >= std::time::Duration::from_millis(50)),
        "{candidate}'s inventory read: {:?}",
        candidate.part(TurnPart::RuntimeInventory)
    );
    // The view is installed in the publish turn, or in the `install` turn
    // after it when the publish step's write landed late.
    let installing: Vec<_> = all_turns
        .iter()
        .filter(|turn| {
            matches!(
                turn.detail,
                Some("consumer_sync/publish" | "consumer_sync/install")
            )
        })
        .collect();
    for part in [TurnPart::ViewInstall, TurnPart::FirewallSync] {
        assert!(
            installing.iter().any(|turn| turn.part(part).is_some()),
            "{part:?}: {installing:?}"
        );
    }
}

/// The #1417 memory run of 0.2.6 (6 November 2026): a
/// `consumer_sync/journal` turn took 1,805 ms, 1,579 of them waiting for
/// the eBPF handle's lock inside one view install. Nothing holding that
/// lock did I/O or awaited; job tasks take it for a map write or two each,
/// thousands of times a second. But the install took the lock once per
/// service, and tokio's lock is fair, so each service joined the back of
/// the queue again. A view install now takes the lock once for every
/// service in the view. Without the eBPF data path, the agent records each
/// hold's services in its place, so the test sees how many holds there were.
#[cfg(not(all(feature = "ebpf", target_os = "linux")))]
#[tokio::test]
async fn a_view_install_takes_the_kernel_lock_once_for_all_its_services() {
    let (mut agent, _root, _, ingress) = recovered_consumer().await;
    crate::bun::agent::routing::take_kernel_publications();
    consumer_sync_turns(&mut agent, 1, large_catalogue(20, 30000), ingress).await;
    let holds: Vec<usize> = crate::bun::agent::routing::take_kernel_publications()
        .iter()
        .map(Vec::len)
        .collect();
    assert_eq!(
        holds,
        [20],
        "one hold of the kernel lock per view install, not one per service"
    );
}

/// A catalogue of `services` services, three remote backends each, on
/// host ports from `port_base`.
fn large_catalogue(services: usize, port_base: u16) -> crate::onion::catalog::EndpointCatalog {
    crate::onion::catalog::EndpointCatalog::rebuild((0..services).map(|index| {
        (
            crate::onion::service_id::ServiceId::new("default", format!("svc{index}")),
            8080,
            (0..3u8)
                .map(|replica| crate::onion::catalog::CatalogBackend {
                    execution: None,
                    node_id: format!("node-{replica}"),
                    node_ip: std::net::Ipv4Addr::new(192, 168, 1, 2 + replica),
                    host_port: port_base + (index % 1000) as u16,
                    healthy: true,
                })
                .collect::<Vec<_>>(),
        )
    }))
    .unwrap()
}

/// One lead for #890: a node's services rejoining change the view every
/// node consumes at once. Building, journalling and installing a view does
/// scale with its size, so a thousand services (the soak runs a handful),
/// first published after a recovery and then with every backend moved,
/// must leave each turn well inside the budget. The disk's share is the
/// slow-disk scenarios' business; this one measures what the view's size
/// costs the loop.
///
/// It counts work, not wall clock (#1140): the CPU time the process spent
/// in each turn, which a machine too busy to give the test a core doesn't
/// inflate. Timing the turn beside its journal write would have failed 33
/// of 120 runs at load average 285 to 310, with turns of up to 673 ms,
/// while no turn used more than 116 ms of CPU.
///
/// Line coverage's counters cost CPU on every branch the turn takes, so an
/// instrumented build gets the whole budget instead of half of it
/// ([`consumer_turn_cpu_budget`], #2955).
#[tokio::test]
async fn a_large_consumer_view_change_takes_each_turn_well_within_the_budget() {
    let (mut agent, _root, _catalog, _ingress) = recovered_consumer().await;
    for (generation, catalog) in [
        (1, large_catalogue(1000, 30000)),
        (2, large_catalogue(1000, 31000)),
    ] {
        for (turn, work) in
            consumer_sync_turns_and_work(&mut agent, generation, catalog, vec![]).await
        {
            assert!(
                work < consumer_turn_cpu_budget(),
                "generation {generation}: {turn} used {work:?} of CPU"
            );
        }
    }
}

/// How much CPU a consumer-sync turn may use: half the [`TURN_BUDGET`],
/// or all of it in a build instrumented for line coverage, which runs its
/// tests with `LLVM_PROFILE_FILE` set. The most a turn used was 116 ms
/// uninstrumented (#1140); a mutant that adds 2 s of CPU still fails either
/// way.
fn consumer_turn_cpu_budget() -> std::time::Duration {
    if std::env::var_os("LLVM_PROFILE_FILE").is_some() {
        TURN_BUDGET
    } else {
        TURN_BUDGET / 2
    }
}

/// A journal write a little longer than the turn's 500 ms runtime
/// deadline, so it always goes on off the loop.
const OUTLASTS_THE_TURN_DEADLINE: std::time::Duration = std::time::Duration::from_millis(600);

/// [`a_large_consumer_view_change_takes_each_turn_well_within_the_budget`]
/// failed on the 0.2.4 train's `portable Linux` runner (#1396): a thousand
/// services' journal write outlasted the turn's 500 ms deadline and went
/// on off the loop, and the harness took the next step at once, which
/// refused with "a consumer journal write is still in flight". The live
/// loop takes no step while a write is in flight; its `select!` lands the
/// write first. Holding every write past the deadline makes that the path
/// every run takes, and the landing turns must stay inside the budget too.
#[tokio::test]
async fn a_consumer_view_change_whose_writes_outlast_the_turn_takes_each_turn_well_within_the_budget()
 {
    let (mut agent, _root, _catalog, _ingress) = recovered_consumer().await;
    agent
        .loop_stalls
        .set(LoopStall::Persist, OUTLASTS_THE_TURN_DEADLINE);
    let mut landings = 0;
    for (generation, catalog) in [
        (1, large_catalogue(100, 30000)),
        (2, large_catalogue(100, 31000)),
    ] {
        for (turn, work) in
            consumer_sync_turns_and_work(&mut agent, generation, catalog, vec![]).await
        {
            assert!(
                work < consumer_turn_cpu_budget(),
                "generation {generation}: {turn} used {work:?} of CPU"
            );
            if matches!(
                turn.detail,
                Some("consumer_sync/install" | "consumer_sync/landed")
            ) {
                landings += 1;
            }
        }
    }
    assert!(landings > 0, "no write outlasted its turn");
}

/// Between a recovery's withdrawal and its publication the journal says
/// Withdrawn, and other turns run in between. The view about to be
/// published was built before, so the local addresses it names stay held.
#[tokio::test]
async fn a_local_address_stays_held_between_a_withdrawal_and_its_publication() {
    let (mut agent, _root, _catalog, _ingress) = recovered_consumer().await;
    let local = InstanceId("default__web-0".into());
    let backend = agent.local_backend(
        &local,
        &crate::onion::service_id::ServiceId::new("default", "web"),
        Some("10.0.2.2".parse().unwrap()),
        30002,
        true,
    );
    let vip = crate::onion::vip::VirtualIP(std::net::Ipv4Addr::new(127, 128, 0, 1));
    let publication = crate::bun::consumer_owners::ConsumerPublication {
        generation: 1,
        catalog: Default::default(),
        effective_services: vec![crate::onion::types::ServiceEntry {
            app_name: "web".into(),
            namespace: "default".into(),
            namespace_id: crate::onion::vip::name_to_id("default"),
            app_id: u32::from(vip.0),
            vip,
            port: 8080,
            backends: vec![backend],
            firewall_allow_from: None,
        }],
        ingress: vec![],
    };
    assert!(
        !agent.own_view_names(&local),
        "a withdrawn view names nothing"
    );
    agent.consumer_syncs.hold_for_test(publication);
    assert!(agent.own_view_names(&local));
}

/// How long one discovery-journal write took after a deploy-kill restarted
/// a node's Bun in the 0.2.0 candidate 7 soak (#890): 1,574 ms of a
/// 1,575 ms `consumer_sync/journal` turn. A throttled disk took up to 6 s.
const STALLED_JOURNAL_WRITE: std::time::Duration = std::time::Duration::from_millis(1600);

/// The host port the installed view sends `default/remote` to, if any.
fn installed_remote_port(agent: &BunAgent<MockGrill>) -> Option<u16> {
    agent
        .service_map_tx
        .borrow()
        .resolve(&crate::onion::service_id::ServiceId::new(
            "default", "remote",
        ))
        .and_then(|entry| entry.backends.first().map(|backend| backend.host_port))
}

/// A consumer that published the fixture's view, and the leader's next
/// answer for it: the same service with its backend moved.
async fn published_consumer() -> (
    BunAgent<MockGrill>,
    tempfile::TempDir,
    Vec<crate::cluster::orchestrate::IngressAssignment>,
) {
    let (mut agent, root, catalog, ingress) = recovered_consumer().await;
    let published = agent
        .synchronise_consumer(1, catalog, ingress.clone(), vec![])
        .await
        .unwrap();
    assert!(published.published);
    assert_eq!(installed_remote_port(&agent), Some(30001));
    (agent, root, ingress)
}

/// Take one consumer-sync turn as `run_loop` does, and return it as the
/// meter saw it: [`consumer_sync_turn_and_work`] without the CPU time.
async fn one_consumer_sync_turn(
    agent: &mut BunAgent<MockGrill>,
) -> crate::bun::loop_meter::TurnRecord {
    consumer_sync_turn_and_work(agent).await.0
}

/// The 0.2.0 soaks (#890): after a restart, one discovery-journal write
/// took 1.6 s, and the consumer step that waited for it held the loop for
/// all of it. A step now waits for its write only until the turn's runtime
/// budget runs out. The write goes on off the loop, the turn ends, and a
/// status queued meanwhile is answered; once the write lands, the step's
/// next part runs. Each of the changed view's three writes is this slow.
#[tokio::test]
async fn status_answers_while_a_consumer_journal_write_outlasts_the_turn() {
    let (agent, _root, ingress) = published_consumer().await;
    let lease = agent.view_lease_handle();
    let running = run_restarted(agent);
    running
        .stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    running.measure_from_here();
    let reply = sync_consumer(&running.tx, 2, moved_remote_backend(), ingress).await;
    // Let the journal step start its write before the status queues.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let mid_write = running.status_latency().await;
    let update = tokio::time::timeout(std::time::Duration::from_secs(20), reply)
        .await
        .expect("the sync was never answered")
        .unwrap()
        .unwrap();
    assert!(update.published, "the changed view was not published");
    assert!(lease.is_valid(), "the changed view did not renew the lease");
    running
        .stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    assert!(
        mid_write.is_some_and(|latency| latency < running.budget()),
        "status took {mid_write:?} while a journal write took {STALLED_JOURNAL_WRITE:?}"
    );
    running
        .assert_responsive("each of a consumer sync's journal writes took 1.6 s")
        .await;
}

/// Journal before kernel: a view reaches the kernel, DNS and Wrapper only
/// after the write that records it has landed, however long that write
/// takes and however many turns run meanwhile. The turn that starts the
/// write ends within the budget with the old view still installed; the
/// turn after the write lands installs the new one.
#[tokio::test]
async fn a_consumer_view_is_installed_only_after_its_journal_write_lands() {
    let host = HostLateness::start();
    let (mut agent, _root, ingress) = published_consumer().await;
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let (response, mut reply) = oneshot::channel();
    agent
        .request_consumer_sync(crate::bun::agent::consumer::ConsumerRequest {
            generation: 2,
            catalog: moved_remote_backend(),
            ingress,
            withdrawals: vec![],
            answer: Some(crate::bun::agent::consumer::ConsumerAnswer {
                requested_at_ns: crate::onion::lease::boot_clock_ns(),
                response,
            }),
        })
        .await;
    let candidate = one_consumer_sync_turn(&mut agent).await;
    assert_eq!(candidate.detail, Some("consumer_sync/candidate"));
    let journal = one_consumer_sync_turn(&mut agent).await;
    assert_eq!(journal.detail, Some("consumer_sync/journal"));
    assert!(journal.took < host.turn_budget(), "{journal}");
    assert!(
        agent.discovery_write_in_flight(),
        "the write was waited for: {journal}"
    );
    assert_eq!(
        installed_remote_port(&agent),
        Some(30001),
        "the view was installed before its journal write landed"
    );
    assert!(reply.try_recv().is_err(), "answered before its last step");

    agent.settle_discovery_write().await;
    assert!(!agent.discovery_write_in_flight());
    assert_eq!(
        installed_remote_port(&agent),
        Some(30001),
        "landing the write installed the view by itself"
    );
    let install = one_consumer_sync_turn(&mut agent).await;
    assert_eq!(install.detail, Some("consumer_sync/install"));
    assert_eq!(installed_remote_port(&agent), Some(30011));
    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    while !agent.consumer_syncs.is_idle() {
        one_consumer_sync_turn(&mut agent).await;
    }
    assert!(reply.await.unwrap().unwrap().published);
    assert_eq!(
        agent.consumer_owner().unwrap().phase,
        crate::bun::consumer_owners::ConsumerPhase::Active
    );
}

/// The 0.2.6 jobs final (#1606): one `consumer_sync/compact` turn took
/// 1,232 ms, all of it journal write, while every other consumer step
/// handed its slow write off at the turn's deadline. Here every write of a
/// changed view is that slow, compaction's included, and each turn of the
/// synchronisation, compaction's included, hands off within the budget.
#[tokio::test]
async fn a_consumer_compaction_hands_a_slow_journal_write_off_at_the_turn_deadline() {
    let host = HostLateness::start();
    let (mut agent, _root, ingress) = published_consumer().await;
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let (response, reply) = oneshot::channel();
    agent
        .request_consumer_sync(crate::bun::agent::consumer::ConsumerRequest {
            generation: 2,
            catalog: moved_remote_backend(),
            ingress,
            withdrawals: vec![],
            answer: Some(crate::bun::agent::consumer::ConsumerAnswer {
                requested_at_ns: crate::onion::lease::boot_clock_ns(),
                response,
            }),
        })
        .await;
    let mut compactions = 0;
    while !agent.consumer_syncs.is_idle() || agent.discovery_write_in_flight() {
        let turn = one_consumer_sync_turn(&mut agent).await;
        if turn.detail == Some("consumer_sync/compact") {
            compactions += 1;
            assert!(
                agent.discovery_write_in_flight(),
                "the compaction wrote nothing to hand off: {turn}"
            );
        }
        assert!(
            turn.took < host.turn_budget(),
            "{turn} waited for a {STALLED_JOURNAL_WRITE:?} journal write: {:?}",
            turn.part(TurnPart::JournalWrite)
        );
    }
    assert_eq!(compactions, 1, "the synchronisation never compacted");
    assert!(reply.await.unwrap().unwrap().published);
    assert_eq!(
        agent.consumer_owner().unwrap().publications.len(),
        1,
        "the earlier view was not compacted away"
    );
}

/// The 0.2.7 jobs final (#1707): a `consumer_sync/journal` turn took
/// 1,215 ms, all of it journal write. A recovered consumer's first answer
/// takes the journal step's other branch, which journals `Withdrawing`
/// before anything publishes. Its write, and every later one, is that
/// slow here, and each turn still hands off within the budget.
#[tokio::test]
async fn a_recovered_consumers_journal_step_hands_a_slow_write_off_at_the_turn_deadline() {
    let host = HostLateness::start();
    let (mut agent, _root, catalog, ingress) = recovered_consumer().await;
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let (response, reply) = oneshot::channel();
    agent
        .request_consumer_sync(crate::bun::agent::consumer::ConsumerRequest {
            generation: 1,
            catalog,
            ingress,
            withdrawals: vec![],
            answer: Some(crate::bun::agent::consumer::ConsumerAnswer {
                requested_at_ns: crate::onion::lease::boot_clock_ns(),
                response,
            }),
        })
        .await;
    let mut journal_steps = 0;
    while !agent.consumer_syncs.is_idle() || agent.discovery_write_in_flight() {
        let turn = one_consumer_sync_turn(&mut agent).await;
        if turn.detail == Some("consumer_sync/journal") {
            journal_steps += 1;
            assert!(
                agent.discovery_write_in_flight(),
                "the journal step wrote nothing to hand off: {turn}"
            );
        }
        assert!(
            turn.took < host.turn_budget(),
            "{turn} waited for a {STALLED_JOURNAL_WRITE:?} journal write: {:?}",
            turn.part(TurnPart::JournalWrite)
        );
    }
    assert_eq!(journal_steps, 1, "the synchronisation never journalled");
    assert!(reply.await.unwrap().unwrap().published);
    assert_eq!(installed_remote_port(&agent), Some(30001));
}

/// A journal write that fails after the turn moved on fences discovery as
/// a failed inline write does: ownership becomes uncertain, readiness says
/// so, the view it would have recorded never reaches the kernel, and the
/// leader hears the failure.
#[tokio::test]
async fn a_journal_write_that_fails_off_the_turn_fences_discovery_and_installs_nothing() {
    let (mut agent, _root, ingress) = published_consumer().await;
    let readiness = crate::bun::readiness::ReadinessTracker::new();
    agent.set_readiness_tracker(readiness.clone());
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let (response, reply) = oneshot::channel();
    agent
        .request_consumer_sync(crate::bun::agent::consumer::ConsumerRequest {
            generation: 2,
            catalog: moved_remote_backend(),
            ingress,
            withdrawals: vec![],
            answer: Some(crate::bun::agent::consumer::ConsumerAnswer {
                requested_at_ns: crate::onion::lease::boot_clock_ns(),
                response,
            }),
        })
        .await;
    one_consumer_sync_turn(&mut agent).await;
    let (DiscoveryOwnership::Ready(journal) | DiscoveryOwnership::Recovered(journal)) =
        &mut agent.discovery_ownership
    else {
        panic!("discovery ownership is not ready before the journal step");
    };
    journal.fail_next_write();
    one_consumer_sync_turn(&mut agent).await;
    assert!(agent.discovery_write_in_flight());

    agent.settle_discovery_write().await;
    assert!(matches!(
        agent.discovery_ownership,
        DiscoveryOwnership::Uncertain
    ));
    let degraded = readiness
        .snapshot()
        .await
        .subsystems
        .into_iter()
        .find(|subsystem| subsystem.name == "discovery:journal")
        .map(|subsystem| subsystem.state);
    assert_eq!(
        degraded,
        Some(crate::bun::readiness::SubsystemState::Degraded)
    );
    while !agent.consumer_syncs.is_idle() {
        one_consumer_sync_turn(&mut agent).await;
    }
    assert!(
        reply.await.unwrap().is_err(),
        "a failed write was published"
    );
    assert_eq!(installed_remote_port(&agent), Some(30001));
}

// ---- receipt confirmations (#1340) --------------------------------------------

/// The leader's withdrawal of the fixture's first view, sent with a later
/// answer.
fn withdrawal_of_the_first_view() -> crate::onion::withdrawal::EndpointWithdrawalInstruction {
    let (catalog, _) = cluster_publication_fixture();
    crate::onion::withdrawal::EndpointWithdrawalInstruction {
        generation: 1,
        services: catalog
            .services
            .iter()
            .map(|(id, service)| {
                (
                    id.clone(),
                    crate::onion::withdrawal::ServiceWithdrawal {
                        service: service.clone(),
                        retire_vip: true,
                    },
                )
            })
            .collect(),
    }
}

/// A consumer whose second answer withdrew its first view: receipt 1 is
/// proven locally and waits for the leader's acknowledgement.
async fn consumer_with_a_ready_receipt() -> (BunAgent<MockGrill>, tempfile::TempDir) {
    let (mut agent, root, _ingress) = published_consumer().await;
    let update = agent
        .synchronise_consumer(
            2,
            Default::default(),
            vec![],
            vec![withdrawal_of_the_first_view()],
        )
        .await
        .unwrap();
    assert_eq!(update.receipts, vec![1]);
    (agent, root)
}

/// The receipts the discovery journal itself records: not the inventory
/// before a write in flight.
fn journalled_receipts(agent: &BunAgent<MockGrill>) -> Vec<u64> {
    let (DiscoveryOwnership::Ready(journal) | DiscoveryOwnership::Recovered(journal)) =
        &agent.discovery_ownership
    else {
        panic!("discovery ownership is not settled");
    };
    receipts_of(journal)
}

/// The receipts a discovery journal records.
fn receipts_of(journal: &crate::bun::discovery_owners::DiscoveryJournal) -> Vec<u64> {
    journal
        .inventory()
        .consumer
        .as_ref()
        .unwrap()
        .receipts
        .keys()
        .copied()
        .collect()
}

/// The receipts on disk, once the agent that owned the journal is gone.
fn receipts_on_disk(root: &tempfile::TempDir) -> Vec<u64> {
    let journal =
        crate::bun::discovery_owners::DiscoveryJournal::open(&root.path().join("discovery"))
            .unwrap();
    receipts_of(&journal)
}

/// Deliver the leader's acknowledgement of receipt `generation` in a
/// command turn of its own, as the loop does. Returns the turn the meter
/// saw and the reply still to come.
async fn receipt_turn(
    agent: &mut BunAgent<MockGrill>,
    generation: u64,
) -> (
    crate::bun::loop_meter::TurnRecord,
    oneshot::Receiver<Result<(), BunError>>,
) {
    let (response, reply) = oneshot::channel();
    let turn = begin_scenario_turn(agent, LoopBranch::Command, Some("confirm_consumer_receipt"));
    agent
        .handle_command(AgentCommand::ConfirmConsumerReceipt {
            generation,
            response,
        })
        .await;
    (end_scenario_turn(agent, turn), reply)
}

/// The answer a confirmation's reply carries, waited for no longer than
/// [`LANDING_PATIENCE`]: a reply nothing will send fails here, not at
/// nextest's kill.
async fn answered(reply: oneshot::Receiver<Result<(), BunError>>) -> Result<(), BunError> {
    tokio::time::timeout(LANDING_PATIENCE, reply)
        .await
        .unwrap_or_else(|_| {
            panic!("the confirmation wasn't answered in {LANDING_PATIENCE:?}; is a write still in flight?")
        })
        .expect("the confirmation's reply was dropped unanswered")
}

/// Take the loop's turn for confirmations that waited for the journal.
async fn waiting_receipts_turn(
    agent: &mut BunAgent<MockGrill>,
) -> crate::bun::loop_meter::TurnRecord {
    assert!(
        agent.receipt_confirmations.is_waiting(),
        "no confirmation waits for the journal"
    );
    let turn = agent.begin_receipt_turn();
    agent.confirm_waiting_receipts().await;
    end_scenario_turn(agent, turn)
}

/// 0.2.2's gate met this four times during host disk stalls (#1340): the
/// leader acknowledged a receipt, and forgetting it journalled inline, a
/// 1.4 to 3.6 s `command (confirm_consumer_receipt)` turn whose only part
/// was its journal write. The write now waits only until the turn's
/// deadline. A status queued meanwhile is answered, and the confirmation
/// is answered once the write has landed.
#[tokio::test]
async fn status_answers_while_a_receipt_confirmation_journals_to_a_stalled_disk() {
    let (agent, root) = consumer_with_a_ready_receipt().await;
    let running = run_restarted(agent);
    running
        .stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    running.measure_from_here();
    let reached = running.stalls.reached(LoopStall::Persist);
    let (response, mut reply) = oneshot::channel();
    running
        .tx
        .send(AgentCommand::ConfirmConsumerReceipt {
            generation: 1,
            response,
        })
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while running.stalls.reached(LoopStall::Persist) == reached {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the confirmation never journalled");
    let mid_write = running.status_latency().await;
    let early = reply.try_recv();
    let answered_early = early.is_ok();
    let confirmed = match early {
        Ok(confirmed) => confirmed,
        Err(_) => tokio::time::timeout(std::time::Duration::from_secs(10), reply)
            .await
            .expect("the confirmation was never answered")
            .unwrap(),
    };
    running
        .stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    let worst = running.meter.worst_turn();
    let budget = running.budget();
    stop(running).await;

    assert!(
        mid_write.is_some_and(|latency| latency < budget),
        "status took {mid_write:?} while a receipt confirmation's journal write took \
         {STALLED_JOURNAL_WRITE:?}"
    );
    assert!(
        !answered_early,
        "the confirmation was answered before its write landed"
    );
    assert!(confirmed.is_ok(), "{confirmed:?}");
    if let Some(worst) = worst {
        assert!(worst.took < budget, "the worst loop turn took {worst}");
    }
    assert!(receipts_on_disk(&root).is_empty());
}

/// The confirmation's own write waits only until the turn's deadline, and
/// the confirmation is answered from the turn that lands it. Until then the
/// receipt is still on disk, so the leader keeps being told about it; a
/// second acknowledgement meanwhile writes nothing and waits for nothing.
#[tokio::test]
async fn a_receipt_confirmation_leaves_its_slow_journal_write_in_flight() {
    let host = HostLateness::start();
    let (mut agent, _root) = consumer_with_a_ready_receipt().await;
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (turn, mut reply) = receipt_turn(&mut agent, 1).await;
    assert_eq!(
        agent.loop_stalls.reached(LoopStall::Persist),
        reached + 1,
        "the confirmation didn't journal: {turn}"
    );
    assert!(turn.took < host.turn_budget(), "{turn}");
    assert!(
        agent.discovery_write_in_flight(),
        "the confirmation's turn waited for its journal write: {turn}"
    );
    assert!(
        reply.try_recv().is_err(),
        "answered before the write landed"
    );
    assert_eq!(
        agent.consumer_update(true).receipts,
        vec![1],
        "a receipt still on disk stopped being reported"
    );

    let (again_turn, mut again) = receipt_turn(&mut agent, 1).await;
    assert!(again_turn.took < host.turn_budget(), "{again_turn}");
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached + 1);
    assert!(again.try_recv().is_err());

    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    let landed = landing_turn(&mut agent).await;
    assert_eq!(landed.detail, Some("consumer_receipt/landed"), "{landed}");
    assert!(answered(reply).await.is_ok());
    assert!(journalled_receipts(&agent).is_empty());
    assert!(agent.consumer_update(true).receipts.is_empty());

    // The second acknowledgement finds the receipt already forgotten.
    waiting_receipts_turn(&mut agent).await;
    assert!(answered(again).await.is_ok());
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached + 1);
}

/// A confirmation changes the ownership as it is on disk, so it waits for
/// any write already in flight, but off the loop: the command's turn ends
/// at once, and the loop takes the confirmation in a turn of its own once
/// the journal is free.
#[tokio::test]
async fn a_receipt_confirmation_waits_off_the_loop_for_a_write_already_in_flight() {
    let host = HostLateness::start();
    let (mut agent, _root) = consumer_with_a_ready_receipt().await;
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    // Another writer's write, left in flight at its turn's deadline.
    let landing = agent
        .write_discovery_inventory(
            &crate::onion::service_id::ServiceId::new("system", "discovery"),
            |_| {},
            Some(tokio::time::Instant::now()),
            super::discovery_ownership::WriteOwner::AskAgain {
                branch: LoopBranch::FollowUp,
                detail: "another_writer/landed",
            },
        )
        .await
        .unwrap();
    assert_eq!(landing, super::discovery_ownership::Landing::InFlight);
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (turn, mut reply) = receipt_turn(&mut agent, 1).await;
    assert!(turn.took < host.turn_budget(), "{turn}");
    assert!(
        agent.discovery_write_in_flight(),
        "the confirmation's turn waited for another writer's write: {turn}"
    );
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);
    assert!(reply.try_recv().is_err());

    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    let landed = landing_turn(&mut agent).await;
    assert_eq!(landed.detail, Some("another_writer/landed"), "{landed}");
    assert!(
        reply.try_recv().is_err(),
        "answered before forgetting the receipt was journalled"
    );
    let confirmed = waiting_receipts_turn(&mut agent).await;
    assert_eq!(
        confirmed.detail,
        Some("consumer_receipt/confirm"),
        "{confirmed}"
    );
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached + 1);
    // The confirmation's own write waits only until its turn's deadline. A
    // loaded disk can keep it past that, and then only its landing turn
    // answers (#2352).
    if agent.discovery_write_in_flight() {
        let landed = landing_turn(&mut agent).await;
        assert_eq!(landed.detail, Some("consumer_receipt/landed"), "{landed}");
    }
    assert!(answered(reply).await.is_ok());
    assert!(journalled_receipts(&agent).is_empty());
}

/// The same confirmation, on a disk that keeps its own write past its turn's
/// deadline: the turn ends with the write in flight, and the turn that lands
/// it answers (#2352).
#[tokio::test]
async fn a_receipt_confirmation_that_waited_is_answered_by_the_turn_landing_its_slow_write() {
    let host = HostLateness::start();
    let (mut agent, _root) = consumer_with_a_ready_receipt().await;
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let landing = agent
        .write_discovery_inventory(
            &crate::onion::service_id::ServiceId::new("system", "discovery"),
            |_| {},
            Some(tokio::time::Instant::now()),
            super::discovery_ownership::WriteOwner::AskAgain {
                branch: LoopBranch::FollowUp,
                detail: "another_writer/landed",
            },
        )
        .await
        .unwrap();
    assert_eq!(landing, super::discovery_ownership::Landing::InFlight);
    let (_, mut reply) = receipt_turn(&mut agent, 1).await;
    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    landing_turn(&mut agent).await;

    agent
        .loop_stalls
        .set(LoopStall::Persist, OUTLASTS_THE_TURN_DEADLINE);
    let confirmed = waiting_receipts_turn(&mut agent).await;
    assert!(confirmed.took < host.turn_budget(), "{confirmed}");
    assert!(
        agent.discovery_write_in_flight(),
        "the confirmation's turn waited for its own journal write: {confirmed}"
    );
    assert!(
        reply.try_recv().is_err(),
        "answered before its write landed"
    );
    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    let landed = landing_turn(&mut agent).await;
    assert_eq!(landed.detail, Some("consumer_receipt/landed"), "{landed}");
    assert!(answered(reply).await.is_ok());
    assert!(journalled_receipts(&agent).is_empty());
}

/// Only a locally proven receipt is forgotten. One whose withdrawal the
/// published view still contradicts is refused at once, and nothing is
/// journalled.
#[tokio::test]
async fn a_receipt_without_local_withdrawal_proof_is_refused() {
    let (mut agent, _root, ingress) = published_consumer().await;
    let (catalog, _) = cluster_publication_fixture();
    let update = agent
        .synchronise_consumer(2, catalog, ingress, vec![withdrawal_of_the_first_view()])
        .await
        .unwrap();
    assert!(update.receipts.is_empty(), "{update:?}");
    assert_eq!(journalled_receipts(&agent), vec![1]);
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (_, mut reply) = receipt_turn(&mut agent, 1).await;
    assert!(
        matches!(reply.try_recv(), Ok(Err(_))),
        "an unproven receipt was not refused"
    );
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);
    assert_eq!(journalled_receipts(&agent), vec![1]);
}

/// A confirmation whose write fails after its turn moved on fences
/// discovery, answers the failure, and leaves the receipt on disk, as a
/// crash before the write lands does: the leader is asked to acknowledge
/// it again, and the next confirmation forgets it.
#[tokio::test]
async fn a_receipt_confirmation_whose_write_fails_off_the_turn_keeps_the_receipt() {
    let (mut agent, root) = consumer_with_a_ready_receipt().await;
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let (DiscoveryOwnership::Ready(journal) | DiscoveryOwnership::Recovered(journal)) =
        &mut agent.discovery_ownership
    else {
        panic!("discovery ownership is not ready");
    };
    journal.fail_next_write();
    let (turn, reply) = receipt_turn(&mut agent, 1).await;
    assert!(agent.discovery_write_in_flight(), "{turn}");
    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    landing_turn(&mut agent).await;
    assert!(
        answered(reply).await.is_err(),
        "a failed write was confirmed"
    );
    assert!(matches!(
        agent.discovery_ownership,
        DiscoveryOwnership::Uncertain
    ));
    drop(agent);
    assert_eq!(receipts_on_disk(&root), vec![1]);
}

// ---- callers that can hold a turn ---------------------------------------------

/// `relish logs -f --tail` sends the tail lines into the API's 64-slot
/// channel from the loop. A client that stops reading (`| less`, a stuck
/// proxy) holds the turn once 64 lines are queued.
#[tokio::test]
async fn status_answers_while_a_follow_tail_waits_on_a_client_that_never_reads() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 1)).await);
    let tail: String = (0..200).map(|line| format!("line {line}\n")).collect();
    grill.set_logs(&InstanceId("default__web-0".into()), tail);
    let running = RunningAgent::start(agent, tx.clone(), shutdown);
    running.measure_from_here();
    // The API's channel size; the receiver is kept and never read.
    let (lines, _never_read) = mpsc::channel::<String>(64);
    tx.send(AgentCommand::FollowLogs {
        app_name: "web".into(),
        namespace: "default".into(),
        tail: Some(200),
        instance: None,
        label: None,
        lines,
    })
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    running
        .assert_responsive("a follow's tail waited on a client that never reads")
        .await;
}

// ---- startup recovery -------------------------------------------------------

/// An agent that has just restarted after a whole-cluster stop. No runtime
/// survived, so adoption deferred the one record's cleanup as a startup
/// retirement, which the first health tick drives: it reads the runtime
/// inventory and asks the leader to release the instance's address.
/// Returns the running agent, the grill, the retired host port, and the
/// leader's confirmation for [`crate::cluster::producer::test_delayed_fixture`].
async fn restarted_with_a_startup_retirement() -> (
    BunAgent<MockGrill>,
    MockGrill,
    tempfile::TempDir,
    u16,
    String,
) {
    let (mut agent, grill, root, reference) = discovery_recovery_fixture().await;
    crate::grill::records::remove_record(&root.path().join("records"), &reference.instance_id.0)
        .unwrap();
    let journal =
        crate::bun::discovery_owners::DiscoveryJournal::open(&root.path().join("discovery"))
            .unwrap();
    let mut inventory = journal.inventory().clone();
    let identity = crate::bun::consumer_owners::ConsumerIdentity {
        node_id: crate::meat::NodeId::new("test"),
        cluster_identity: [42; 32],
    };
    inventory.consumer = Some(crate::bun::consumer_owners::ConsumerOwnership {
        identity: identity.clone(),
        publications: vec![],
        phase: crate::bun::consumer_owners::ConsumerPhase::Withdrawn,
        receipts: Default::default(),
    });
    drop(journal.persist(inventory).await.unwrap());
    let (mut clustered, _, _) = test_cluster_fault_agent().await;
    agent.cluster = clustered.cluster.take();
    agent
        .recover_consumer_ownership(&root.path().join("discovery"), identity)
        .await
        .unwrap();
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 0);
    assert!(agent.startup_cleanup_pending);
    let launch = grill.launch_inventory().await.unwrap().unwrap().remove(0);
    let host_port = launch.spec.port_mapping.unwrap().host_port;
    let confirmation = serde_json::json!({
        "node_id": "test",
        "execution": {"instance_id": reference.instance_id, "generation": launch.generation},
    })
    .to_string();
    (agent, grill, root, host_port, confirmation)
}

/// Start `agent`'s loop with a command channel a scenario can use.
fn run_restarted(mut agent: BunAgent<MockGrill>) -> RunningAgent {
    let (tx, rx) = mpsc::channel(32);
    agent.command_rx = rx;
    let shutdown = agent.shutdown.clone();
    RunningAgent::start(boxed(agent), tx, shutdown)
}

/// How long a scenario waits for a startup retirement to finish once its
/// slow work is over. It only catches a retirement that never finishes, so
/// it outlasts any loaded host (#2801).
const RELEASE_PATIENCE: std::time::Duration = std::time::Duration::from_secs(30);

/// Wait until the startup retirement has released its host port.
async fn wait_for_release(allocator: &PortAllocator, host_port: u16, within: std::time::Duration) {
    tokio::time::timeout(within, async {
        while allocator.is_allocated(host_port).await {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the startup retirement never released its port");
}

/// The readiness subsystem a startup retirement reports through.
const STARTUP_CLEANUP: &str = "discovery:startup-cleanup";

/// Wait until every startup retirement has finished, the discovery
/// recovery after them included.
async fn wait_for_startup_cleanup(
    readiness: &crate::bun::readiness::ReadinessTracker,
    within: std::time::Duration,
) {
    tokio::time::timeout(within, async {
        loop {
            let ready = readiness
                .snapshot()
                .await
                .subsystems
                .iter()
                .any(|subsystem| {
                    subsystem.name == STARTUP_CLEANUP
                        && subsystem.state == crate::bun::readiness::SubsystemState::Ready
                });
            if ready {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the startup retirement never finished");
}

/// How far past the turn's runtime budget a turn that gave up at that
/// deadline may end, besides how late the runtime's timers fired
/// ([`TimerLateness`]): the bookkeeping after the wait. Well inside the 1 s
/// [`TURN_BUDGET`], so on a host whose timers fire on time a turn that
/// waited out the slow work, or a fixed one-second timeout, still fails.
const DEADLINE_MARGIN: std::time::Duration = std::time::Duration::from_millis(250);

/// How late the runtime's own timers fire while a scenario runs (#2801).
///
/// A turn that gives up at its deadline ends as late as the deadline's
/// timer fires. Under a coverage build, on a loaded host or on an
/// efficiency core, that can be hundreds of milliseconds: the thread is
/// busy with other tasks, or waiting for a core (#2565 saw 570 ms). A
/// probe on the same current-thread runtime sleeps in short steps and
/// keeps the worst lateness it sees, so a bound can allow for the host's
/// lateness. It still catches a turn that waits past its deadline on
/// purpose: that wait is idle, and an idle runtime fires the probe's
/// timers on time.
struct TimerLateness {
    worst_nanos: Arc<std::sync::atomic::AtomicU64>,
    task: tokio::task::JoinHandle<()>,
}

impl TimerLateness {
    /// How long each of the probe's sleeps asks for.
    const STEP: std::time::Duration = std::time::Duration::from_millis(10);

    /// Start probing the runtime the caller runs on.
    fn start() -> Self {
        let worst_nanos = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let worst = Arc::clone(&worst_nanos);
        let task = tokio::spawn(async move {
            loop {
                let asked = std::time::Instant::now();
                tokio::time::sleep(Self::STEP).await;
                let late = asked.elapsed().saturating_sub(Self::STEP);
                let nanos = u64::try_from(late.as_nanos()).unwrap_or(u64::MAX);
                worst.fetch_max(nanos, std::sync::atomic::Ordering::Relaxed);
            }
        });
        Self { worst_nanos, task }
    }

    /// The latest any of the probe's timers has fired so far.
    fn worst(&self) -> std::time::Duration {
        std::time::Duration::from_nanos(self.worst_nanos.load(std::sync::atomic::Ordering::Relaxed))
    }
}

impl Drop for TimerLateness {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Long enough for two health ticks to meet the slow work.
const TWO_TICKS: std::time::Duration = std::time::Duration::from_millis(1600);

/// While a startup retirement waits on something slow, every turn ends at
/// the turn's deadline (within [`DEADLINE_MARGIN`] plus how late the
/// runtime's timers fired), a queued status is answered within the budget
/// (plus the same lateness), and the retirement still holds its port.
///
/// The turn that later completes the retirement isn't judged here. It
/// journals the release with four fsync'd persists, which on a real disk
/// under a loaded coverage build took a second between them (0.1.3 release
/// candidate 2). The slow-disk scenario below bounds that turn instead.
async fn assert_turns_end_at_the_deadline(
    running: &RunningAgent,
    lateness: &TimerLateness,
    allocator: &PortAllocator,
    host_port: u16,
    slow_work: &str,
) {
    let worst = running.meter.worst_turn().expect("no turn ran");
    let latency = running.status_latency().await;
    let late = lateness.worst();
    let bound = TURN_RUNTIME_BUDGET + DEADLINE_MARGIN + late;
    assert!(
        worst.took < bound,
        "the worst loop turn took {worst} while {slow_work}; a turn that gives up at \
         the turn's deadline ends within {bound:?} (timers fired up to {late:?} late)"
    );
    assert!(
        latency.is_some_and(|latency| latency < TURN_BUDGET + late),
        "status took {latency:?} while {slow_work} (timers fired up to {late:?} late)"
    );
    assert!(
        allocator.is_allocated(host_port).await,
        "the port was released before the slow work finished"
    );
}

/// Stop a running agent without judging its turns.
async fn stop(running: RunningAgent) {
    running.shutdown.cancel();
    let mut task = running.task;
    if tokio::time::timeout(std::time::Duration::from_secs(2), &mut task)
        .await
        .is_err()
    {
        task.abort();
    }
}

/// The 0.1.3 final tier (#418): after a graceful whole-cluster stop, the
/// first node back ran its first health tick for 1008 ms. Its startup
/// retirement asked the remembered leader, still booting, to release an
/// address, and waited the producer release's whole second for an answer.
/// The tick now waits only until the turn's deadline; the request carries
/// on in its task, and a later tick collects the leader's answer.
#[tokio::test]
async fn the_tick_waits_out_a_startup_retirement_whose_leader_answers_late() {
    let (mut agent, _grill, _root, host_port, confirmation) =
        restarted_with_a_startup_retirement().await;
    let allocator = agent.supervisor.port_allocator.clone();
    let (client, server) = crate::cluster::producer::test_delayed_fixture(
        axum::http::StatusCode::OK,
        confirmation,
        STALL,
    )
    .await;
    agent.set_producer_release_client(client);
    let running = run_restarted(agent);
    let lateness = TimerLateness::start();
    running.measure_from_here();
    tokio::time::sleep(TWO_TICKS).await;
    assert_turns_end_at_the_deadline(
        &running,
        &lateness,
        &allocator,
        host_port,
        "a startup retirement waited for a leader that answers late",
    )
    .await;
    // Retirement isn't abandoned: once the leader answers, a tick finishes it.
    wait_for_release(&allocator, host_port, RELEASE_PATIENCE).await;
    stop(running).await;
    server.abort();
}

/// The same retirement reads the runtime inventory first, which runc
/// answers from disk: on a cold boot, slowly. The tick waits only until the
/// turn's deadline, and retries on a later tick.
#[tokio::test]
async fn the_tick_waits_out_a_startup_retirement_whose_inventory_is_slow() {
    let (mut agent, grill, _root, host_port, confirmation) =
        restarted_with_a_startup_retirement().await;
    let allocator = agent.supervisor.port_allocator.clone();
    let (client, server) =
        crate::cluster::producer::test_fixture(axum::http::StatusCode::OK, confirmation).await;
    agent.set_producer_release_client(client);
    // Far past any budget: only a turn that gives up at its deadline passes.
    grill.set_inventory_delay(Some(std::time::Duration::from_secs(30)));
    let running = run_restarted(agent);
    let lateness = TimerLateness::start();
    running.measure_from_here();
    tokio::time::sleep(TWO_TICKS).await;
    assert_turns_end_at_the_deadline(
        &running,
        &lateness,
        &allocator,
        host_port,
        "a startup retirement read a slow runtime inventory",
    )
    .await;
    grill.set_inventory_delay(None);
    wait_for_release(&allocator, host_port, RELEASE_PATIENCE).await;
    stop(running).await;
    server.abort();
}

/// The four journal writes that complete a startup retirement never share a
/// tick (#422). Whether they did used to depend on the disk: writes that
/// left time before the turn's deadline let the artifact cleanup finish in
/// the same turn, and then the discovery recovery's two writes followed it,
/// so a write just under 250 ms put the turn near two runtime budgets.
/// Counting the writes per tick makes that independent of the disk.
#[tokio::test]
async fn a_startup_retirement_journals_at_most_two_writes_a_tick() {
    let writes_per_tick = startup_retirement_writes_per_tick(std::time::Duration::ZERO, None).await;
    assert_at_most_two_writes_a_tick(&writes_per_tick);
}

/// The same promise when each journal write outlasts the rest of its turn,
/// as a loaded runner's fsync can (#1394). The second write of a tick goes
/// on off the loop and the tick answers `StillRunning`; the loop's landing
/// turn takes the write back, and a later tick goes on from what the
/// journal records. Every write lands once: the retirement still journals
/// four, at most two a tick.
#[tokio::test]
async fn a_startup_retirement_whose_writes_outlast_the_turn_journals_at_most_two_writes_a_tick() {
    let writes_per_tick = startup_retirement_writes_per_tick(
        std::time::Duration::ZERO,
        Some(TURN_RUNTIME_BUDGET * 3 / 5),
    )
    .await;
    assert_at_most_two_writes_a_tick(&writes_per_tick);
}

/// The same promise when the leader answers the producer release only after
/// the first turn's deadline, as a loaded machine makes even a local leader
/// do (#761). The ticks that follow find the request still in flight and
/// return at once; the retirement finishes once a later tick collects the
/// answer, and still journals at most two writes a tick.
#[tokio::test]
async fn a_startup_retirement_whose_leader_answers_after_the_turn_journals_at_most_two_writes_a_tick()
 {
    let writes_per_tick =
        startup_retirement_writes_per_tick(TURN_RUNTIME_BUDGET + TURN_RUNTIME_BUDGET / 2, None)
            .await;
    assert_at_most_two_writes_a_tick(&writes_per_tick);
}

/// The gap a scenario leaves between the ticks it drives by hand. The loop
/// spaces its health ticks [`HEALTH_TICK_INTERVAL`] apart, and in-flight
/// work (a leader's answer, a disk cleanup) runs in the gap. Back-to-back
/// ticks would leave it none: ten of them could pass while the leader's
/// answer was still on its way (#761).
const BETWEEN_TICKS: std::time::Duration = std::time::Duration::from_millis(100);

/// How long a scenario that drives ticks by hand waits for the work to
/// finish. Far past any delay a scenario sets, so only work that never
/// finishes runs out of it.
const TICKS_PATIENCE: std::time::Duration = std::time::Duration::from_secs(20);

/// Drive a startup retirement tick by tick, with the leader answering its
/// producer release after `leader_delay` and each journal write held for
/// `persist_stall`, and count each tick's journal writes. Ticks are spaced
/// like the loop's, and counted by tick rather than by time, so a loaded
/// machine changes how many ticks it takes but not what each tick journals.
///
/// A write that outlasts its tick's deadline goes on off the loop, and the
/// ticks after it answer `StillRunning` until it lands. Nothing but the
/// loop's landing turn takes it back (#1263), so between ticks the scenario
/// takes that turn as the loop's `select!` would. Without it a write left
/// in flight stays in flight, and every later tick returns at once (#1394).
async fn startup_retirement_writes_per_tick(
    leader_delay: std::time::Duration,
    persist_stall: Option<std::time::Duration>,
) -> Vec<usize> {
    let (mut agent, _grill, _root, _host_port, confirmation) =
        restarted_with_a_startup_retirement().await;
    if let Some(stall) = persist_stall {
        agent.loop_stalls.set(LoopStall::Persist, stall);
    }
    let (client, server) = crate::cluster::producer::test_delayed_fixture(
        axum::http::StatusCode::OK,
        confirmation,
        leader_delay,
    )
    .await;
    agent.set_producer_release_client(client);
    let mut writes_per_tick = Vec::new();
    let patience = tokio::time::Instant::now() + TICKS_PATIENCE;
    while agent.startup_cleanup_pending && tokio::time::Instant::now() < patience {
        if !writes_per_tick.is_empty() {
            tokio::time::sleep(BETWEEN_TICKS).await;
        }
        if agent.discovery_write_in_flight() {
            // Landing takes back a write already counted; it starts none.
            let _ = tokio::time::timeout_at(patience, landing_turn(&mut agent)).await;
            continue;
        }
        let before = agent.loop_stalls.reached(LoopStall::Persist);
        agent.turn_deadline = Some(tokio::time::Instant::now() + TURN_RUNTIME_BUDGET);
        agent.drive_startup_retirements().await;
        agent.turn_deadline = None;
        writes_per_tick.push(agent.loop_stalls.reached(LoopStall::Persist) - before);
    }
    server.abort();
    assert!(
        !agent.startup_cleanup_pending,
        "the startup retirement never finished: {writes_per_tick:?}"
    );
    writes_per_tick
}

/// A finished startup retirement journalled its four writes, at most two in
/// any one tick.
fn assert_at_most_two_writes_a_tick(writes_per_tick: &[usize]) {
    assert_eq!(
        writes_per_tick.iter().sum::<usize>(),
        4,
        "journal writes per tick: {writes_per_tick:?}"
    );
    assert!(
        writes_per_tick.iter().all(|writes| *writes <= 2),
        "a tick journalled more than two writes: {writes_per_tick:?}"
    );
}

/// Completing a startup retirement journals it: the network reference's
/// release, then the discovery service's retirement, four fsync'd persists.
/// Persists could stay inline (#351, decision 2, dropped in 0.2.8 by
/// #1853) only while a slow disk kept every turn in budget. In one turn the
/// four came to about 663 ms at 150 ms a write, and would pass the budget at the 250 ms a write a loaded
/// coverage runner measured (#421), so the release and the service's
/// retirement now journal on different ticks (#422).
///
/// The verdict counts writes per turn instead of timing the turn. Two
/// slowed writes take 500 ms, which leaves the host's real fsyncs the other
/// half of the budget, and on a loaded hosted macOS runner they took more:
/// a turn of exactly two writes ran 1032 ms (#939), the #508 class.
#[tokio::test]
async fn a_startup_retirement_completes_within_the_budget_on_a_slow_disk() {
    let (mut agent, _grill, _root, host_port, confirmation) =
        restarted_with_a_startup_retirement().await;
    let allocator = agent.supervisor.port_allocator.clone();
    let readiness = crate::bun::readiness::ReadinessTracker::new();
    readiness.register(STARTUP_CLEANUP, true).await;
    agent.set_readiness_tracker(readiness.clone());
    let (client, server) =
        crate::cluster::producer::test_fixture(axum::http::StatusCode::OK, confirmation).await;
    agent.set_producer_release_client(client);
    let running = run_restarted(agent);
    running
        .stalls
        .set(LoopStall::Persist, std::time::Duration::from_millis(250));
    running.measure_from_here();
    wait_for_release(&allocator, host_port, RELEASE_PATIENCE).await;
    // The port goes back before the retirement's last journal writes, so
    // judge only once the whole retirement has finished.
    wait_for_startup_cleanup(&readiness, RELEASE_PATIENCE).await;
    let status = running.status_latency().await;
    let most_in_a_turn = running.stalls.most_in_a_turn(LoopStall::Persist);
    let worst = running
        .meter
        .worst_turn()
        .map_or_else(|| "none".to_string(), |turn| turn.to_string());
    stop(running).await;
    server.abort();

    assert!(
        status.is_some(),
        "status went unanswered after a startup retirement journalled to a slow disk"
    );
    assert!(
        most_in_a_turn <= 2,
        "one turn journalled {most_in_a_turn} writes to a slow disk (the worst turn \
         took {worst}); a startup retirement may journal two"
    );
}

/// A deployed `default/web` that journals discovery and turns unhealthy on
/// one failed probe.
async fn web_journalling_discovery() -> (
    TestAgent,
    tempfile::TempDir,
    InstanceId,
    crate::onion::service_id::ServiceId,
) {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    let root = tempfile::tempdir().unwrap();
    agent.set_records_dir(root.path().join("records"));
    agent.set_volumes_dir(root.path().join("volumes"));
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    grill.set_pid(std::process::id());
    grill.set_container_ip("10.0.2.5".parse().unwrap());
    grill
        .set_network_reference(original_test_network_reference())
        .await;
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    // At 10.0.2.5 the instance isn't on this host: its app answers here.
    answer_probe(&mut agent, &id).await;
    let mut health = crate::bun::health::HealthCheckConfig::from_spec(
        config_with_health().app["web"].health.as_ref().unwrap(),
        8080,
    )
    .unwrap();
    health.threshold_unhealthy = 1;
    health.threshold_healthy = 1;
    agent
        .supervisor
        .get_instance_mut(&id)
        .unwrap()
        .health_config = Some(health);
    assert!(agent.service_map.resolve(&service).unwrap().backends[0].healthy);
    (agent, root, id, service)
}

/// [`web_journalling_discovery`] with a no-op journal write left in flight
/// off the loop, as a consumer step leaves one when its write outlasts the
/// turn (#890).
async fn web_with_a_discovery_write_in_flight() -> (
    TestAgent,
    tempfile::TempDir,
    InstanceId,
    crate::onion::service_id::ServiceId,
) {
    let (mut agent, root, id, service) = web_journalling_discovery().await;
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let landing = agent
        .write_discovery_inventory(
            &service,
            |_| {},
            Some(tokio::time::Instant::now()),
            crate::bun::agent::discovery_ownership::WriteOwner::ConsumerStep,
        )
        .await
        .unwrap();
    assert!(matches!(
        landing,
        crate::bun::agent::discovery_ownership::Landing::InFlight
    ));
    // Only the write in flight is slow: it took its stall when it started.
    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    (agent, root, id, service)
}

/// The writes-per-tick scenarios count a journal write in the tick that
/// starts it. The write runs in a task, and a tick past its deadline gives
/// that task no chance to run before the tick ends; the count used to be
/// taken inside the task, so such a write landed in the gap between ticks
/// uncounted, and a finished retirement added up to three writes, not four
/// (#1625). The write is counted where it starts.
#[tokio::test]
async fn a_journal_write_started_past_the_turns_deadline_is_counted_where_it_starts() {
    let (mut agent, _root, _id, service) = web_journalling_discovery().await;
    agent
        .loop_stalls
        .set(LoopStall::Persist, OUTLASTS_THE_TURN_DEADLINE);
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    // A deadline the runtime's timer has already moved past, as it has when
    // a tick's earlier write woke the loop late: the write's timeout fires
    // as it's registered, and the tick never yields to the write's task.
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let deadline = tokio::time::Instant::now() - std::time::Duration::from_millis(10);
    let landing = agent
        .write_discovery_inventory(
            &service,
            |_| {},
            Some(deadline),
            crate::bun::agent::discovery_ownership::WriteOwner::ConsumerStep,
        )
        .await
        .unwrap();
    assert!(matches!(
        landing,
        crate::bun::agent::discovery_ownership::Landing::InFlight
    ));
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached + 1);
    agent.settle_discovery_write().await;
}

/// The 0.2.1 candidate 5 soak: a node restarted on a busy disk, a consumer
/// sync's journal write went on off the loop for 5.9 s, and the next health
/// probe that changed an instance's health published it, which waited for
/// that write inline: a 4,987 ms `deploy_op (health_probe_result)` turn
/// (#1100). The probe now leaves publication to the next one, and a health
/// change it couldn't publish doesn't restart the instance.
#[tokio::test]
async fn a_health_change_waits_for_no_discovery_write_in_flight() {
    let host = HostLateness::start();
    let (mut agent, _root, id, service) = web_with_a_discovery_write_in_flight().await;
    let created_at = agent.supervisor.get_instance(&id).unwrap().created_at;
    let probe = std::time::Instant::now();
    agent
        .handle_deploy_op(crate::bun::agent::deploy_ops::DeployOp::HealthProbeResult {
            instance_id: id.clone(),
            created_at,
            status: Ok(crate::bun::health::HealthStatus::Unhealthy),
            output: None,
        })
        .await;
    let took = probe.elapsed();
    assert!(
        took < host.turn_budget(),
        "the probe's turn took {took:?} while a journal write took {STALLED_JOURNAL_WRITE:?}"
    );
    assert!(
        agent.discovery_write_in_flight(),
        "the probe waited for the write"
    );
    assert!(
        agent.service_map.resolve(&service).unwrap().backends[0].healthy,
        "published without journalling"
    );
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.state, ContainerState::Unhealthy);
    assert_eq!(
        instance.restart_count, 0,
        "restarted before its withdrawal was published"
    );

    agent.settle_discovery_write().await;
    let created_at = agent.supervisor.get_instance(&id).unwrap().created_at;
    agent
        .complete_health_probe(
            id.clone(),
            created_at,
            Ok(crate::bun::health::HealthStatus::Unhealthy),
        )
        .await;
    assert!(
        !agent.service_map.resolve(&service).unwrap().backends[0].healthy,
        "the next probe didn't publish the withdrawal"
    );
    assert!(
        !agent
            .service_map_tx
            .borrow()
            .resolve(&service)
            .unwrap()
            .backends[0]
            .healthy,
        "readers still see a healthy backend"
    );
    agent.retire_workload("web", "default").await.unwrap();
}

/// #634: forty instances whose exec probes all hang to their timeout, on a
/// node whose consumer journal write has stalled. The probes run in their
/// own tasks, four at a time, and each result comes back as a turn of its
/// own. Every such turn ends inside the budget and journals at most two
/// writes (the #939 shape): nothing in a turn waits on a process, a slot or
/// the stalled write.
#[tokio::test]
async fn forty_hanging_exec_probes_beside_a_stalled_write_keep_every_turn_in_budget() {
    let host = HostLateness::start();
    let (mut agent, _, _, grill) = test_agent_with_grill();
    let root = tempfile::tempdir().unwrap();
    agent.set_records_dir(root.path().join("records"));
    agent.set_volumes_dir(root.path().join("volumes"));
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    grill.set_pid(std::process::id());
    grill.set_container_ip("10.0.2.5".parse().unwrap());
    grill
        .set_network_reference(original_test_network_reference())
        .await;
    let mut config = basic_config();
    config.app.get_mut("web").unwrap().replicas = crate::config::Replicas::Fixed(40);
    expect_complete(&drain_deploy(&mut agent, config).await);
    let service = crate::onion::service_id::ServiceId::new("default", "web");

    let mut health = crate::bun::health::HealthCheckConfig::from_spec(
        config_with_health().app["web"].health.as_ref().unwrap(),
        8080,
    )
    .unwrap();
    health.kind = crate::bun::health::ProbeKind::Exec {
        command: vec!["pg_isready".into()],
    };
    health.timeout = std::time::Duration::from_millis(200);
    health.threshold_unhealthy = 1;
    let ids: Vec<InstanceId> = agent
        .supervisor
        .list_instances()
        .iter()
        .map(|instance| instance.id.clone())
        .collect();
    assert_eq!(ids.len(), 40);
    // At 10.0.2.5 the instances aren't on this host: each app answers its
    // TCP check (#634) here, so all forty are ready.
    for id in &ids {
        answer_probe(&mut agent, id).await;
    }
    let now = std::time::Instant::now();
    for id in &ids {
        agent.supervisor.get_instance_mut(id).unwrap().health_config = Some(health.clone());
        agent
            .supervisor
            .register_health(id.clone(), health.clone(), now);
    }

    // A consumer step's journal write stalls and stays in flight, and every
    // later write stalls as long.
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let landing = agent
        .write_discovery_inventory(
            &service,
            |_| {},
            Some(tokio::time::Instant::now()),
            crate::bun::agent::discovery_ownership::WriteOwner::ConsumerStep,
        )
        .await
        .unwrap();
    assert!(matches!(
        landing,
        crate::bun::agent::discovery_ownership::Landing::InFlight
    ));

    grill.block_execs();
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    let tick = agent.begin_turn(LoopBranch::HealthTick, None);
    agent.run_health_checks().await;
    agent.turn_deadline = None;
    agent.loop_meter.finish(tick);
    let tick = agent.loop_meter.last_turn().unwrap();
    assert!(tick.took < host.turn_budget(), "{tick}");

    for result in 0..ids.len() {
        let op = tokio::time::timeout(LANDING_PATIENCE, agent.deploy_ops_rx.recv())
            .await
            .unwrap_or_else(|_| panic!("probe result {result} never came"))
            .expect("the deploy-op channel closed");
        let reached = agent.loop_stalls.reached(LoopStall::Persist);
        let turn = agent.begin_turn(LoopBranch::DeployOp, Some("health_probe_result"));
        agent.handle_deploy_op(op).await;
        agent.turn_deadline = None;
        agent.loop_meter.finish(turn);
        let turn = agent.loop_meter.last_turn().unwrap();
        assert!(
            turn.took < host.turn_budget(),
            "probe result {result}: {turn}"
        );
        let writes = agent.loop_stalls.reached(LoopStall::Persist) - reached;
        assert!(
            writes <= 2,
            "probe result {result} journalled {writes} writes: {turn}"
        );
    }
    let withdrawn = ids
        .iter()
        .filter(|id| agent.supervisor.get_instance(id).unwrap().state == ContainerState::Unhealthy)
        .count();
    assert_eq!(withdrawn, ids.len(), "every hung probe should fail");
    assert!(
        ids.iter()
            .all(|id| agent.supervisor.get_instance(id).unwrap().restart_count == 0),
        "a timed-out probe restarted an instance before its restart_after"
    );
    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    agent.settle_discovery_write().await;
}

/// A turn that does wait for a write in flight says so in its slow-turn
/// line, rather than reporting only its own (fast) journal write (#1100).
#[tokio::test]
async fn a_turn_that_waits_for_a_write_in_flight_names_the_wait() {
    let (mut agent, _root, _id, _service) = web_with_a_discovery_write_in_flight().await;
    let turn = agent
        .loop_meter
        .begin(LoopBranch::DeployOp, Some("health_probe_result"));
    agent.settle_discovery_write().await;
    agent.loop_meter.finish(turn);
    let waited = agent
        .loop_meter
        .last_turn()
        .unwrap()
        .part(TurnPart::InFlightWrite)
        .expect("the wait for the write in flight wasn't timed");
    assert!(
        waited >= STALLED_JOURNAL_WRITE / 2,
        "timed {waited:?} of a {STALLED_JOURNAL_WRITE:?} write"
    );
    assert!(!agent.discovery_write_in_flight());
}

/// Deliver one health probe's result in a `deploy_op` turn of its own, as
/// the loop does, and return the turn the meter saw.
async fn probe_turn(
    agent: &mut TestAgent,
    id: &InstanceId,
    status: crate::bun::health::HealthStatus,
) -> crate::bun::loop_meter::TurnRecord {
    let created_at = agent.supervisor.get_instance(id).unwrap().created_at;
    let turn = agent.begin_turn(LoopBranch::DeployOp, Some("health_probe_result"));
    agent
        .handle_deploy_op(crate::bun::agent::deploy_ops::DeployOp::HealthProbeResult {
            instance_id: id.clone(),
            created_at,
            status: Ok(status),
            output: None,
        })
        .await;
    agent.turn_deadline = None;
    agent.loop_meter.finish(turn);
    agent.loop_meter.last_turn().unwrap()
}

/// How long a scenario waits for a write in flight to land, or for a reply
/// a landing turn owes: well past any stalled write here, well inside
/// nextest's 60 s kill, so a missing landing fails with its own message.
const LANDING_PATIENCE: std::time::Duration = std::time::Duration::from_secs(30);

/// Wait for the write in flight to land, then take the loop's turn for it.
async fn landing_turn(agent: &mut BunAgent<MockGrill>) -> crate::bun::loop_meter::TurnRecord {
    assert!(
        agent.discovery_write_in_flight(),
        "no discovery write is in flight to land"
    );
    let outcome = tokio::time::timeout(
        LANDING_PATIENCE,
        BunAgent::<MockGrill>::discovery_write_done(&mut agent.discovery_ownership),
    )
    .await
    .unwrap_or_else(|_| panic!("the write in flight didn't land in {LANDING_PATIENCE:?}"));
    let turn = agent.begin_landing_turn();
    agent.land_write_in_flight(outcome).await;
    agent.consumer_syncs.end_turn();
    agent.turn_deadline = None;
    agent.loop_meter.finish(turn);
    agent.loop_meter.last_turn().unwrap()
}

/// The most landing turns [`ask_until_landed`] takes before it gives up and
/// hands back the last `StillRunning`. Each landing finishes one write, and
/// no ask here needs more than two.
const MOST_LANDINGS: usize = 8;

/// Ask in a turn of its own, as a deploy worker, a stop or a tick does,
/// until the answer isn't `StillRunning` for a write in flight. Between
/// asks, take the landing turn the loop's `select!` takes once that write
/// has landed. Returns the last answer and how many landings it took.
///
/// A scenario that asks once in a turn and expects the write it starts to
/// finish passes only while the disk keeps that write inside the turn's
/// 500 ms deadline. On a loaded runner it doesn't (#1384, #1394, #1396):
/// the ask answers `StillRunning`, as it should, and the scenario fails.
async fn ask_until_landed<A, T>(
    agent: &mut A,
    mut ask: impl AsyncFnMut(&mut A) -> Result<T, BunError>,
) -> (Result<T, BunError>, usize)
where
    A: std::ops::DerefMut<Target = BunAgent<MockGrill>>,
{
    let mut landings = 0;
    loop {
        let result = ask(agent).await;
        let waits_for_a_landing = matches!(result, Err(BunError::StillRunning { .. }))
            && agent.discovery_write_in_flight();
        if !waits_for_a_landing || landings == MOST_LANDINGS {
            return (result, landings);
        }
        landing_turn(agent).await;
        landings += 1;
    }
}

/// The 0.2.1 candidate 9 jobs final: all three VMs met the same host disk
/// stall, and a health probe that turned an instance unhealthy journalled
/// its withdrawal inline, under the #351 decision-2 allowance for fsync'd
/// writes: a 3,950 ms `deploy_op (health_probe_result)` turn whose only
/// part was its own journal write (#1255). The probe now waits for its
/// write only until the turn's runtime budget runs out, as a consumer step
/// does. The write goes on off the loop; the withdrawal, and the restart
/// it allows, follow once the write has landed.
#[tokio::test]
async fn a_health_probe_publication_leaves_its_own_slow_journal_write_in_flight() {
    let host = HostLateness::start();
    let (mut agent, _root, id, service) = web_journalling_discovery().await;
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let probe = probe_turn(&mut agent, &id, crate::bun::health::HealthStatus::Unhealthy).await;
    assert_eq!(
        agent.loop_stalls.reached(LoopStall::Persist),
        reached + 1,
        "the probe didn't journal its withdrawal: {probe}"
    );
    // The write sleeps 1.6 s and the turn's deadline is 500 ms, so a turn
    // that waited for it would find it landed.
    assert!(
        agent.discovery_write_in_flight(),
        "the probe's turn waited for its own journal write: {probe}"
    );
    assert!(probe.took < host.turn_budget(), "{probe}");
    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    assert!(
        agent.service_map.resolve(&service).unwrap().backends[0].healthy,
        "the withdrawal was installed before its journal write landed"
    );
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.state, ContainerState::Unhealthy);
    assert_eq!(
        instance.restart_count, 0,
        "restarted before its withdrawal was on disk"
    );

    // A probe meanwhile journals nothing more and restarts nothing.
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    probe_turn(&mut agent, &id, crate::bun::health::HealthStatus::Unhealthy).await;
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);
    assert_eq!(agent.supervisor.get_instance(&id).unwrap().restart_count, 0);

    // By the time the write lands it has been failing for its
    // `restart_after` (#634), so the landing restarts it.
    super::age_not_ready(&mut agent, &id);
    let landed = landing_turn(&mut agent).await;
    assert_eq!(landed.branch, LoopBranch::DeployOp, "{landed}");
    assert_eq!(landed.detail, Some("health_probe_result/landed"));
    assert!(!agent.discovery_write_in_flight());
    assert!(
        !agent.service_map.resolve(&service).unwrap().backends[0].healthy,
        "the landed write's withdrawal wasn't installed"
    );
    assert!(
        !agent
            .service_map_tx
            .borrow()
            .resolve(&service)
            .unwrap()
            .backends[0]
            .healthy,
        "readers still see a healthy backend"
    );
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().restart_count,
        1,
        "the published withdrawal didn't restart the instance"
    );
    agent.retire_workload("web", "default").await.unwrap();
}

/// A health probe's write that fails after its turn moved on fences
/// discovery like any failed write, and the withdrawal it would have
/// recorded is neither installed nor allowed to restart the instance.
#[tokio::test]
async fn a_health_probe_write_that_fails_off_the_turn_installs_nothing_and_restarts_nothing() {
    let (mut agent, _root, id, service) = web_journalling_discovery().await;
    let (DiscoveryOwnership::Ready(journal) | DiscoveryOwnership::Recovered(journal)) =
        &mut agent.discovery_ownership
    else {
        panic!("discovery ownership is not ready before the probe");
    };
    journal.fail_next_write();
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let probe = probe_turn(&mut agent, &id, crate::bun::health::HealthStatus::Unhealthy).await;
    assert!(agent.discovery_write_in_flight(), "{probe}");
    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);

    landing_turn(&mut agent).await;
    assert!(matches!(
        agent.discovery_ownership,
        DiscoveryOwnership::Uncertain
    ));
    assert!(
        agent.service_map.resolve(&service).unwrap().backends[0].healthy,
        "a withdrawal whose write failed was installed"
    );
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().restart_count,
        0,
        "restarted on a withdrawal that never reached disk"
    );
}

/// A discovery-owning agent with a Pending `web` instance whose runtime
/// holds an address, for a service the journal already owns, so the start
/// may record the hold.
async fn published_hold_fixture() -> (
    TestAgent,
    MockGrill,
    tempfile::TempDir,
    crate::grill::runc_intent::NetworkReference,
) {
    let (mut agent, grill, root, reference) = unpublished_hold_fixture().await;
    let (reply, registered) = oneshot::channel();
    agent
        .handle_deploy_op(
            crate::bun::agent::deploy_ops::DeployOp::RegisterServiceApp {
                app_name: "web".into(),
                namespace: "default".into(),
                port: 8080,
                firewall: None,
                reply,
            },
        )
        .await;
    registered.await.unwrap().unwrap();
    (agent, grill, root, reference)
}

/// Hand the loop a workload's `ApplyNetworkPreStart` in a `deploy_op` turn
/// of its own, as a deploy worker does, with the hold the runtime retained
/// for it. Returns the turn the meter saw and the loop's answer.
async fn pre_start_turn(
    agent: &mut TestAgent,
    grill: &MockGrill,
    root: &tempfile::TempDir,
    reference: &crate::grill::runc_intent::NetworkReference,
) -> (crate::bun::loop_meter::TurnRecord, Result<(), BunError>) {
    let spec = basic_config().app.remove("web").unwrap();
    let retained = grill
        .retain_network_reference(&reference.instance_id)
        .await
        .map_err(BunError::from);
    let (reply, result) = oneshot::channel();
    let turn = agent.begin_turn(LoopBranch::DeployOp, Some("apply_network_pre_start"));
    agent
        .handle_deploy_op(
            crate::bun::agent::deploy_ops::DeployOp::ApplyNetworkPreStart {
                instance_id: reference.instance_id.clone(),
                app_name: "web".into(),
                spec: Some(Box::new(spec)),
                cgroup_path: root.path().join("cgroup"),
                retained,
                egress: Box::default(),
                reply,
            },
        )
        .await;
    agent.turn_deadline = None;
    agent.loop_meter.finish(turn);
    (agent.loop_meter.last_turn().unwrap(), result.await.unwrap())
}

/// The 0.2.1 candidate 9 jobs final, run 2: a slow host disk held one
/// `deploy_op (apply_network_pre_start)` turn for 2,493 ms (#1266). A
/// workload's start journals its network reference before it may run, and
/// that write had no deadline. It now waits for its write only until the
/// turn's runtime budget runs out, as a health probe's publication does
/// (#1255). The start stays pending meanwhile, and the deploy worker's next
/// ask finds the reference recorded and goes on. The workload never starts
/// before its reference is on disk.
#[tokio::test]
async fn a_workload_start_leaves_its_slow_network_reference_write_in_flight() {
    let host = HostLateness::start();
    let (mut agent, grill, root, reference) = published_hold_fixture().await;
    let id = reference.instance_id.clone();
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (start, result) = pre_start_turn(&mut agent, &grill, &root, &reference).await;
    assert_eq!(
        agent.loop_stalls.reached(LoopStall::Persist),
        reached + 1,
        "the start didn't journal its network reference: {start}, {result:?}"
    );
    // The write sleeps 1.6 s and the turn's deadline is 500 ms, so a turn
    // that waited for it would find it landed.
    assert!(
        agent.discovery_write_in_flight(),
        "the start's turn waited for its own journal write: {start}"
    );
    assert!(start.took < host.turn_budget(), "{start}");
    assert!(
        start.part(TurnPart::JournalWrite).is_some(),
        "the turn's line doesn't name the journal write: {start}"
    );
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "a start whose reference isn't on disk yet must be asked again: {result:?}"
    );
    assert_ne!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Failed,
        "a pending start was failed"
    );
    assert!(!agent.network_references.contains_key(&id));
    assert!(
        grill.network_reference(&id).await.unwrap().is_some(),
        "a hold the journal may be recording was handed back"
    );
    // A retirement's turn meanwhile can't read the journal as not recording
    // the hold: the write in flight may be recording it. (Outside a turn,
    // where nothing else waits, it would wait the write out, #1263.)
    let turn = agent.begin_turn(LoopBranch::StopWait, None);
    let released = agent.release_network_reference(&id, None).await;
    agent.turn_deadline = None;
    agent.loop_meter.finish(turn);
    assert!(
        matches!(released, Err(BunError::StillRunning { .. })),
        "{released:?}"
    );

    // The worker asks again before the write lands: still pending, with no
    // second write and no wait.
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (again, result) = pre_start_turn(&mut agent, &grill, &root, &reference).await;
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);
    assert!(again.took < host.turn_budget(), "{again}");

    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    let landed = landing_turn(&mut agent).await;
    assert_eq!(landed.branch, LoopBranch::DeployOp, "{landed}");
    assert_eq!(landed.detail, Some("apply_network_pre_start/landed"));
    assert!(!agent.discovery_write_in_flight());
    assert_eq!(
        agent.journal_reference(&reference),
        crate::bun::agent::discovery_ownership::JournalReference::Recorded
    );

    // The next ask finds the reference on disk: the start goes on without
    // writing it again.
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (_, result) = pre_start_turn(&mut agent, &grill, &root, &reference).await;
    result.unwrap();
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);
    assert_eq!(agent.network_references.get(&id), Some(&reference));
}

/// A start's reference write that fails after its turn moved on fences
/// discovery like any failed write. The hold isn't handed back, since the
/// write may have reached disk, and the start's next ask records the
/// reference again before the workload may run.
#[tokio::test]
async fn a_workload_start_whose_reference_write_fails_off_the_turn_records_it_again() {
    let (mut agent, grill, root, reference) = published_hold_fixture().await;
    let id = reference.instance_id.clone();
    let (DiscoveryOwnership::Ready(journal) | DiscoveryOwnership::Recovered(journal)) =
        &mut agent.discovery_ownership
    else {
        panic!("discovery ownership is not ready before the start");
    };
    journal.fail_next_write();
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let (start, result) = pre_start_turn(&mut agent, &grill, &root, &reference).await;
    assert!(agent.discovery_write_in_flight(), "{start}");
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );
    // The next ask's write outlasts its turn too, so it lands as the loop
    // lands it, not inside the ask (#1396).
    agent
        .loop_stalls
        .set(LoopStall::Persist, OUTLASTS_THE_TURN_DEADLINE);

    landing_turn(&mut agent).await;
    assert!(matches!(
        agent.discovery_ownership,
        DiscoveryOwnership::Uncertain
    ));
    assert!(!agent.network_references.contains_key(&id));
    assert!(
        grill.network_reference(&id).await.unwrap().is_some(),
        "a hold whose write may have reached disk was handed back"
    );

    let (result, landings) = ask_until_landed(&mut agent, async |agent| {
        pre_start_turn(agent, &grill, &root, &reference).await.1
    })
    .await;
    result.unwrap();
    assert_eq!(
        landings, 1,
        "the reference was recorded again inside the ask"
    );
    assert_eq!(
        agent.journal_reference(&reference),
        crate::bun::agent::discovery_ownership::JournalReference::Recorded
    );
    assert_eq!(agent.network_references.get(&id), Some(&reference));
}

/// End to end: a deploy whose start meets a slow discovery journal still
/// completes. Its worker asks again while the reference write is in flight,
/// rather than failing the start (#1266).
#[tokio::test]
async fn a_deploy_completes_when_its_network_reference_write_outlasts_the_turn() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let root = tempfile::tempdir().unwrap();
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    let reference = original_test_network_reference();
    grill.set_network_reference(reference.clone()).await;
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let task = tokio::spawn(async move {
        agent.run().await;
        agent
    });
    expect_complete(&send_deploy(&tx, replicated("web", 1)).await);
    shutdown.cancel();
    let agent = task.await.unwrap();
    assert_eq!(
        agent.network_references.get(&reference.instance_id),
        Some(&reference)
    );
    assert_eq!(
        agent.journal_reference(&reference),
        crate::bun::agent::discovery_ownership::JournalReference::Recorded
    );
}

/// A restart records its recreated instance's network reference in the
/// loop's turn between Create and Start, so it meets the same slow journal.
/// A write that outlasts that turn holds the restart until it has landed;
/// it doesn't refuse the restart (#1266).
#[tokio::test]
async fn a_restart_waits_for_its_slow_network_reference_write_instead_of_refusing() {
    let (mut agent, _tx, shutdown, grill) = test_agent_with_grill();
    let root = tempfile::tempdir().unwrap();
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    let original = original_test_network_reference();
    grill.set_network_reference(original.clone()).await;
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let successor: crate::grill::runc_intent::NetworkReference =
        serde_json::from_value(serde_json::json!({
            "instance_id": "default__web-0",
            "generation": "fedcba0987654321fedcba0987654321",
            "container_index": 8
        }))
        .unwrap();
    let stalls = Arc::clone(&agent.loop_stalls);
    let task = tokio::spawn(async move {
        agent.run().await;
        agent
    });
    // Hold the successor's create. The restart only creates once the
    // predecessor has retired: its reference released and the journal's
    // record of it forgotten. Planting the successor's hold any earlier lets
    // a retirement retry find it and refuse to release the predecessor's,
    // which never happens on a real runtime (#1520). Stalling the journal
    // any earlier slows the predecessor's forget instead of the successor's
    // record.
    grill.block_creates();
    let started = calls_of(&grill, "start");
    crash(&grill);
    grill.wait_for_creates(1).await;
    grill.set_network_reference(successor.clone()).await;
    stalls.set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    grill.release_creates(1);
    wait_for_calls(&grill, "start", started, 1).await;
    stalls.set(LoopStall::Persist, std::time::Duration::ZERO);
    shutdown.cancel();
    let mut agent = task.await.unwrap();
    assert_eq!(
        agent.network_references.get(&successor.instance_id),
        Some(&successor)
    );
    // The replacement's publication may still be in flight (#1263).
    agent.settle_discovery_write().await;
    assert!(agent.journal_holds(&successor));
}

// ---- every writer's own slow write (#1263) ---------------------------------
//
// Consumer steps, health probes and workload starts already left a slow
// discovery-journal write in flight. These scenarios stall the persist under
// each of the other writers in turn. Their verdict counts work rather than
// timing the turn against the host's disk (#508, #939, #1140): a stalled
// write that is still in flight when its turn has ended is one the turn
// didn't wait for, and a write that was waited for has always landed.

/// Longer than [`STATUS_PATIENCE`], so a turn that waited for a write this
/// slow couldn't answer a status in time, whatever the host's disk does.
const STALLED_DISK: std::time::Duration = std::time::Duration::from_secs(5);

/// Begin a turn of `branch` the way the loop does, for a scenario that hands
/// the agent its work directly.
fn begin_scenario_turn(
    agent: &mut BunAgent<MockGrill>,
    branch: LoopBranch,
    detail: Option<&'static str>,
) -> crate::bun::loop_meter::Turn {
    agent.begin_turn(branch, detail)
}

/// End a turn begun with [`begin_scenario_turn`] and return what the meter saw.
fn end_scenario_turn(
    agent: &mut BunAgent<MockGrill>,
    turn: crate::bun::loop_meter::Turn,
) -> crate::bun::loop_meter::TurnRecord {
    agent.turn_deadline = None;
    agent.loop_meter.finish(turn);
    agent.loop_meter.last_turn().unwrap()
}

/// The backends the discovery journal itself records for `service`: not the
/// inventory before a write in flight.
fn journalled_backends(
    agent: &BunAgent<MockGrill>,
    service: &crate::onion::service_id::ServiceId,
) -> Option<Vec<String>> {
    let (DiscoveryOwnership::Ready(journal) | DiscoveryOwnership::Recovered(journal)) =
        &agent.discovery_ownership
    else {
        return None;
    };
    journal
        .inventory()
        .services
        .iter()
        .find(|owner| {
            owner.entry.namespace == service.namespace && owner.entry.app_name == service.name
        })
        .map(|owner| {
            owner
                .entry
                .backends
                .iter()
                .map(|backend| backend.instance_id.clone())
                .collect()
        })
}

/// The backends `service_map` routes `service` to.
fn routed_backends(
    agent: &TestAgent,
    service: &crate::onion::service_id::ServiceId,
) -> Option<Vec<String>> {
    agent.service_map.resolve(service).map(|entry| {
        entry
            .backends
            .iter()
            .map(|backend| backend.instance_id.clone())
            .collect()
    })
}

/// An agent that journals discovery, with `basic_config`'s `web` deployed.
async fn journalling_web() -> (
    TestAgent,
    mpsc::Sender<AgentCommand>,
    CancellationToken,
    MockGrill,
    tempfile::TempDir,
) {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let root = tempfile::tempdir().unwrap();
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    (agent, tx, shutdown, grill, root)
}

/// Queue a status once the running loop has reached a stalled persist, and
/// say whether it was answered within [`STATUS_PATIENCE`].
async fn status_answered_during_a_stalled_write(
    tx: &mpsc::Sender<AgentCommand>,
    stalls: &LoopStalls,
    reached_before: usize,
) -> bool {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while stalls.reached(LoopStall::Persist) == reached_before {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the work never reached a persist");
    let (response, answer) = oneshot::channel();
    tx.send(AgentCommand::Status { response }).await.unwrap();
    tokio::time::timeout(STATUS_PATIENCE, answer)
        .await
        .is_ok_and(|answer| answer.is_ok())
}

/// Hand the loop a deploy op in a turn of its own and return the turn and
/// the op's answer.
async fn deploy_op_turn<T>(
    agent: &mut TestAgent,
    detail: &'static str,
    op: impl FnOnce(oneshot::Sender<Result<T, BunError>>) -> crate::bun::agent::deploy_ops::DeployOp,
) -> (crate::bun::loop_meter::TurnRecord, Result<T, BunError>) {
    let (reply, result) = oneshot::channel();
    let turn = begin_scenario_turn(agent, LoopBranch::DeployOp, Some(detail));
    agent.handle_deploy_op(op(reply)).await;
    let record = end_scenario_turn(agent, turn);
    (record, result.await.unwrap())
}

/// Crash `web`'s only replica and hand the loop its restart's steps, one a
/// turn, until the Start step is in flight.
async fn restart_until_its_start(agent: &mut TestAgent, grill: &MockGrill, id: &InstanceId) {
    crash(grill);
    agent.check_apps().await;
    agent.begin_restart_launches().await;
    while agent.restart_step_of(id) != Some(super::restarts::RestartStep::Start) {
        let outcome = agent
            .restart_steps
            .join_next_with_id()
            .await
            .expect("the restart stopped before its start");
        agent.finish_restart_step(outcome).await;
    }
}

/// Take the next restart step's result in a turn of its own.
async fn restart_step_turn(agent: &mut TestAgent) -> crate::bun::loop_meter::TurnRecord {
    let outcome = agent
        .restart_steps
        .join_next_with_id()
        .await
        .expect("no restart step is in flight");
    let turn = begin_scenario_turn(agent, LoopBranch::RestartStep, None);
    agent.finish_restart_step(outcome).await;
    end_scenario_turn(agent, turn)
}

/// The 0.2.2 candidate 4 V02 fast tier: a 5 s host disk stall made one
/// `restart_step` turn take 5,555 ms (#1263). A restart publishes its
/// replacement's backend in the turn after Start, and that journal write
/// had no deadline. It now waits only until the turn's deadline. The
/// replacement stays `Starting` and out of `service_map` meanwhile, and a
/// step that comes back after 100 ms looks again: it publishes once the
/// journal records the backend, without writing it a second time.
#[tokio::test]
async fn a_restart_publication_leaves_its_slow_journal_write_in_flight() {
    let (mut agent, _tx, _shutdown, grill, _root) = journalling_web().await;
    let id = InstanceId("default__web-0".into());
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    // A new address, so the journal doesn't already record the backend the
    // restart publishes.
    grill.set_container_ip("10.0.2.9".parse().unwrap());
    restart_until_its_start(&mut agent, &grill, &id).await;
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let start = restart_step_turn(&mut agent).await;
    assert_eq!(
        agent.loop_stalls.reached(LoopStall::Persist),
        reached + 1,
        "the restart didn't journal its replacement: {start}"
    );
    // The write sleeps 1.6 s and the turn's deadline is 500 ms, so a turn
    // that waited for it would find it landed.
    assert!(
        agent.discovery_write_in_flight(),
        "the restart's turn waited for its own journal write: {start}"
    );
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Starting
    );
    assert_eq!(
        routed_backends(&agent, &service),
        Some(Vec::new()),
        "routed to the replacement before its journal write landed"
    );
    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);

    // Its next look, before the write lands, writes nothing and waits for
    // nothing.
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let again = restart_step_turn(&mut agent).await;
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);
    assert!(agent.discovery_write_in_flight(), "{again}");

    let landed = landing_turn(&mut agent).await;
    assert_eq!(landed.branch, LoopBranch::RestartStep, "{landed}");
    assert_eq!(landed.detail, Some("restart_step/landed"));
    assert_eq!(
        journalled_backends(&agent, &service),
        Some(vec![id.0.clone()])
    );

    // The look after it finds the backend recorded and publishes it,
    // starting: it's routed once its app answers its TCP check (#634).
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    restart_step_turn(&mut agent).await;
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::HealthWait
    );
    answer_probe(&mut agent, &id).await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Running
    );
    assert_eq!(routed_backends(&agent, &service), Some(vec![id.0.clone()]));
}

/// End to end: a restart whose publication meets a stalled disk keeps the
/// loop answering, and finishes once the write lands.
#[tokio::test]
async fn status_answers_while_a_restart_journals_to_a_stalled_disk() {
    let (agent, tx, shutdown, grill, _root) = journalling_web().await;
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let stalls = Arc::clone(&agent.loop_stalls);
    let mut agent = agent;
    let task = tokio::spawn(async move {
        agent.run().await;
        agent
    });
    stalls.set(LoopStall::Persist, STALLED_DISK);
    let reached = stalls.reached(LoopStall::Persist);
    grill.set_container_ip("10.0.2.9".parse().unwrap());
    crash(&grill);
    let answered = status_answered_during_a_stalled_write(&tx, &stalls, reached).await;
    stalls.set(LoopStall::Persist, std::time::Duration::ZERO);
    assert!(
        answered,
        "status went unanswered while a restart journalled to a stalled disk"
    );
    // The replacement has started, and stays `Starting` until its write
    // lands, so no state sweep reads it before the runtime says it runs.
    let id = InstanceId("default__web-0".into());
    grill.set_state(&id, ContainerState::Running);
    grill.set_exit_code(&id, None);
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let (response, answer) = oneshot::channel();
            tx.send(AgentCommand::Status { response }).await.unwrap();
            // At 10.0.2.9 the replacement isn't on this host, so its TCP
            // check (#634) can't pass here: running and starting is done.
            if answer.await.unwrap().iter().any(|instance| {
                instance.restart_count > 0
                    && instance.runtime_state.as_deref() == Some("health-wait")
            }) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the restart never finished");
    shutdown.cancel();
    let agent = task.await.unwrap();
    assert_eq!(
        journalled_backends(&agent, &service),
        Some(vec!["default__web-0".to_string()])
    );
    assert_eq!(
        routed_backends(&agent, &service),
        Some(vec!["default__web-0".to_string()])
    );
}

/// A discovery-journalling agent with `web` admitted and its service
/// registered, its only replica `Starting`, and what the runtime says about
/// the replica's launch.
async fn starting_web() -> (
    TestAgent,
    tempfile::TempDir,
    InstanceId,
    super::launch_evidence::LaunchEvidence,
) {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    let root = tempfile::tempdir().unwrap();
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    let spec = basic_config().app.remove("web").unwrap();
    let (_, admitted) = deploy_op_turn(&mut agent, "supervisor_deploy_app", |reply| {
        crate::bun::agent::deploy_ops::DeployOp::SupervisorDeployApp {
            app_name: "web".into(),
            namespace: "default".into(),
            spec: Box::new(spec),
            reply,
        }
    })
    .await;
    let id = admitted.unwrap()[0].clone();
    // The registration journals the service, and on a loaded runner that
    // write can outlast the turn: the worker then asks again once it lands.
    let (registered, _) = ask_until_landed(&mut agent, async |agent| {
        deploy_op_turn(agent, "register_service_app", |reply| {
            crate::bun::agent::deploy_ops::DeployOp::RegisterServiceApp {
                app_name: "web".into(),
                namespace: "default".into(),
                port: 8080,
                firewall: None,
                reply,
            }
        })
        .await
        .1
    })
    .await;
    registered.unwrap();
    agent.supervisor.get_instance_mut(&id).unwrap().state = ContainerState::Starting;
    let evidence = super::launch_evidence::LaunchEvidence::read(&grill, &id).await;
    (agent, root, id, evidence)
}

/// Hand the loop a fresh replica's `FinishFreshInstance` in a turn.
async fn finish_fresh_turn(
    agent: &mut TestAgent,
    id: &InstanceId,
    evidence: &super::launch_evidence::LaunchEvidence,
) -> (crate::bun::loop_meter::TurnRecord, Result<(), BunError>) {
    deploy_op_turn(agent, "finish_fresh_instance", |reply| {
        crate::bun::agent::deploy_ops::DeployOp::FinishFreshInstance {
            instance_id: id.clone(),
            app_name: "web".into(),
            namespace: "default".into(),
            evidence: Box::new(evidence.clone()),
            reply,
        }
    })
    .await
}

/// A deploy publishes each fresh replica's backend in the turn after its
/// start, and that journal write had no deadline (#1263). It now waits only
/// until the turn's deadline, as a workload start's reference write does
/// (#1266). Nothing about the start is recorded meanwhile: the replica
/// stays `Starting` and out of `service_map`, and the op answers
/// `StillRunning`. The deploy worker's next ask after the landing finds the
/// backend recorded and finishes the start without writing it again.
#[tokio::test]
async fn a_fresh_start_publication_leaves_its_slow_journal_write_in_flight() {
    let (mut agent, _root, id, evidence) = starting_web().await;
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (start, result) = finish_fresh_turn(&mut agent, &id, &evidence).await;
    assert_eq!(
        agent.loop_stalls.reached(LoopStall::Persist),
        reached + 1,
        "the start didn't journal its backend: {start}, {result:?}"
    );
    assert!(
        agent.discovery_write_in_flight(),
        "the start's turn waited for its own journal write: {start}"
    );
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "a start whose backend isn't on disk yet must be asked again: {result:?}"
    );
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Starting
    );
    assert_eq!(routed_backends(&agent, &service), Some(Vec::new()));

    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (again, result) = finish_fresh_turn(&mut agent, &id, &evidence).await;
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);
    assert!(agent.discovery_write_in_flight(), "{again}");

    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    let landed = landing_turn(&mut agent).await;
    assert_eq!(landed.branch, LoopBranch::DeployOp, "{landed}");
    assert_eq!(landed.detail, Some("finish_fresh_instance/landed"));

    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (_, result) = finish_fresh_turn(&mut agent, &id, &evidence).await;
    result.unwrap();
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);
    // Published starting; routed once its app answers its TCP check (#634).
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::HealthWait
    );
    answer_probe(&mut agent, &id).await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Running
    );
    assert_eq!(routed_backends(&agent, &service), Some(vec![id.0.clone()]));
    assert_eq!(
        journalled_backends(&agent, &service),
        Some(vec![id.0.clone()])
    );
}

/// A deploy registers its app's service, and publishes it, before any
/// replica starts (#1263). A slow write leaves the service unregistered in
/// `service_map` until the worker's next ask finds it journalled.
#[tokio::test]
async fn a_service_registration_leaves_its_slow_journal_write_in_flight() {
    let (mut agent, _, _, _) = test_agent_with_grill();
    let root = tempfile::tempdir().unwrap();
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let register = |reply| crate::bun::agent::deploy_ops::DeployOp::RegisterServiceApp {
        app_name: "web".into(),
        namespace: "default".into(),
        port: 8080,
        firewall: None,
        reply,
    };
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (turn, result) = deploy_op_turn(&mut agent, "register_service_app", register).await;
    assert_eq!(
        agent.loop_stalls.reached(LoopStall::Persist),
        reached + 1,
        "{turn}, {result:?}"
    );
    assert!(
        agent.discovery_write_in_flight(),
        "the registration's turn waited for its own journal write: {turn}"
    );
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );
    assert_eq!(routed_backends(&agent, &service), None);

    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    let landed = landing_turn(&mut agent).await;
    assert_eq!(
        landed.detail,
        Some("register_service_app/landed"),
        "{landed}"
    );
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (_, result) = deploy_op_turn(&mut agent, "register_service_app", register).await;
    result.unwrap();
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);
    assert_eq!(routed_backends(&agent, &service), Some(Vec::new()));
    assert_eq!(journalled_backends(&agent, &service), Some(Vec::new()));
}

/// A rolling deploy publishes each healthy replacement's backend before
/// anything old retires (#1263). A slow write leaves it unpublished until
/// the worker's next ask finds it journalled.
#[tokio::test]
async fn a_rolling_replacement_publication_leaves_its_slow_journal_write_in_flight() {
    let (mut agent, _tx, _shutdown, _grill, _root) = journalling_web().await;
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let replacement = InstanceId("default__web-1".into());
    let publish = |reply| crate::bun::agent::deploy_ops::DeployOp::PublishNewBackend {
        app_name: "web".into(),
        namespace: "default".into(),
        new_id: InstanceId("default__web-1".into()),
        host_port: Some(30_999),
        container_ip: None,
        has_port: true,
        reply,
    };
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (turn, result) = deploy_op_turn(&mut agent, "publish_new_backend", publish).await;
    assert_eq!(
        agent.loop_stalls.reached(LoopStall::Persist),
        reached + 1,
        "{turn}, {result:?}"
    );
    assert!(
        agent.discovery_write_in_flight(),
        "the publication's turn waited for its own journal write: {turn}"
    );
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );
    assert_eq!(
        routed_backends(&agent, &service),
        Some(vec!["default__web-0".to_string()])
    );

    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (_, result) = deploy_op_turn(&mut agent, "publish_new_backend", publish).await;
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);

    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    let landed = landing_turn(&mut agent).await;
    assert_eq!(
        landed.detail,
        Some("publish_new_backend/landed"),
        "{landed}"
    );
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (_, result) = deploy_op_turn(&mut agent, "publish_new_backend", publish).await;
    result.unwrap();
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);
    assert_eq!(
        routed_backends(&agent, &service),
        Some(vec!["default__web-0".to_string(), replacement.0.clone()])
    );
}

/// End to end: a deploy whose publications meet a stalled disk keeps the
/// loop answering, and completes once the writes land.
#[tokio::test]
async fn status_answers_while_a_deploy_journals_to_a_stalled_disk() {
    let (mut agent, tx, shutdown, _grill) = test_agent_with_grill();
    let root = tempfile::tempdir().unwrap();
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let stalls = Arc::clone(&agent.loop_stalls);
    let task = tokio::spawn(async move {
        agent.run().await;
        agent
    });
    stalls.set(LoopStall::Persist, STALLED_DISK);
    let reached = stalls.reached(LoopStall::Persist);
    let deploying = {
        let tx = tx.clone();
        tokio::spawn(async move { send_deploy(&tx, basic_config()).await })
    };
    let answered = status_answered_during_a_stalled_write(&tx, &stalls, reached).await;
    stalls.set(LoopStall::Persist, std::time::Duration::ZERO);
    assert!(
        answered,
        "status went unanswered while a deploy journalled to a stalled disk"
    );
    expect_complete(&deploying.await.unwrap());
    shutdown.cancel();
    let agent = task.await.unwrap();
    assert_eq!(
        journalled_backends(&agent, &service),
        Some(vec!["default__web-0".to_string()])
    );
}

/// `web` deployed with a network reference the journal records, its backend
/// withdrawn, ready for retirement to release the reference.
async fn withdrawn_web_holding_its_reference() -> (
    TestAgent,
    MockGrill,
    tempfile::TempDir,
    crate::grill::runc_intent::NetworkReference,
) {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    let root = tempfile::tempdir().unwrap();
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    let reference = original_test_network_reference();
    grill.set_network_reference(reference.clone()).await;
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    assert!(agent.journal_holds(&reference));
    agent
        .withdraw_instance_backend(&reference.instance_id)
        .await
        .unwrap();
    (agent, grill, root, reference)
}

/// `web`'s service as a re-apply leaves it (#1500): the same allocation,
/// naming only the new incarnation's replica.
fn republished_by_a_new_incarnation(agent: &mut TestAgent) {
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let successor = InstanceId("default__web-g1-0".into());
    let backend = agent.local_backend(&successor, &service, None, 30002, true);
    agent.service_map.add_backend(&service, backend).unwrap();
}

/// The release check judges an old incarnation by its own backend. A live
/// entry under the original allocation that names a new incarnation's
/// replica still proves the old one is gone.
#[tokio::test]
async fn a_release_is_judged_by_its_own_backend_not_a_new_incarnations() {
    let (mut agent, grill, _root, reference) = withdrawn_web_holding_its_reference().await;
    republished_by_a_new_incarnation(&mut agent);
    agent
        .release_network_reference(&reference.instance_id, None)
        .await
        .unwrap();
    assert_eq!(
        grill
            .network_reference(&reference.instance_id)
            .await
            .unwrap(),
        None
    );
}

/// The other side of the same check: while the live entry still names the
/// old backend, the address stays held, new replicas or not.
#[tokio::test]
async fn a_release_is_refused_while_the_live_entry_names_its_backend() {
    let (mut agent, grill, _root, reference) = withdrawn_web_holding_its_reference().await;
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    republished_by_a_new_incarnation(&mut agent);
    let old = agent.local_backend(&reference.instance_id, &service, None, 30001, true);
    agent.service_map.add_backend(&service, old).unwrap();
    let released = agent
        .release_network_reference(&reference.instance_id, None)
        .await;
    assert!(
        matches!(&released, Err(BunError::RetirementState { reason, .. })
            if reason == "original service withdrawal is unproven: the service map still lists this instance as a backend"),
        "{released:?}"
    );
    assert_eq!(
        grill
            .network_reference(&reference.instance_id)
            .await
            .unwrap(),
        Some(reference)
    );
}

/// An entry under any other allocation proves nothing about the original
/// VIP, which may still route to the address. Nothing should ever put one
/// there (`superseded_target` keeps a new allocation out until the old one
/// has retired); if something does, the address stays held.
#[tokio::test]
async fn a_release_is_refused_against_another_allocation() {
    let (mut agent, grill, _root, reference) = withdrawn_web_holding_its_reference().await;
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let mut moved = agent.service_map.resolve(&service).unwrap().clone();
    moved.vip = crate::onion::vip::VirtualIP("127.128.9.9".parse().unwrap());
    moved.app_id = u32::from(moved.vip.0);
    agent.service_map = crate::onion::service_map::ServiceMap::from_snapshot(&[moved]).unwrap();
    let released = agent
        .release_network_reference(&reference.instance_id, None)
        .await;
    assert!(
        matches!(&released, Err(BunError::RetirementState { reason, .. })
            if reason == "original service withdrawal is unproven: the service map holds the service under another VIP or port"),
        "{released:?}"
    );
    assert_eq!(
        grill
            .network_reference(&reference.instance_id)
            .await
            .unwrap(),
        Some(reference)
    );
}

/// Retiring the allocation itself asks for more than a release does: no
/// backend at all. A new incarnation's replica keeps it, since the
/// retirement would otherwise take that replica's route with it.
#[tokio::test]
async fn an_allocation_stays_while_a_new_incarnation_publishes_into_it() {
    let (mut agent, _grill, _root, reference) = withdrawn_web_holding_its_reference().await;
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    agent
        .release_network_reference(&reference.instance_id, None)
        .await
        .unwrap();
    republished_by_a_new_incarnation(&mut agent);
    let retired = agent.retire_discovery_service(&service).await;
    assert!(
        matches!(&retired, Err(BunError::BackendPublication { reason, .. })
            if reason == "original service withdrawal is unproven: the service map still lists backends"),
        "{retired:?}"
    );
}

/// Release `id`'s network reference in a turn of its own.
async fn release_turn(
    agent: &mut TestAgent,
    id: &InstanceId,
) -> (crate::bun::loop_meter::TurnRecord, Result<(), BunError>) {
    let turn = begin_scenario_turn(agent, LoopBranch::StopWait, None);
    let result = agent.release_network_reference(id, None).await;
    (end_scenario_turn(agent, turn), result)
}

/// Retiring an instance releases its network reference with two journal
/// writes, the release permission and then forgetting it, and both had no
/// deadline (#1263). Each now waits only until the turn's deadline, and the
/// retirement answers `StillRunning` until the journal says what it wrote.
#[tokio::test]
async fn a_network_reference_release_leaves_its_slow_journal_writes_in_flight() {
    let (mut agent, grill, _root, reference) = withdrawn_web_holding_its_reference().await;
    let id = reference.instance_id.clone();
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (turn, result) = release_turn(&mut agent, &id).await;
    assert_eq!(
        agent.loop_stalls.reached(LoopStall::Persist),
        reached + 1,
        "the release didn't journal its permission: {turn}, {result:?}"
    );
    assert!(
        agent.discovery_write_in_flight(),
        "the release's turn waited for its permission's journal write: {turn}"
    );
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );
    assert_eq!(calls_of(&grill, "release_network_reference"), 0);

    // Asked again before the write lands: nothing written, nothing waited for.
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (_, result) = release_turn(&mut agent, &id).await;
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);

    let landed = landing_turn(&mut agent).await;
    assert_eq!(landed.detail, Some("discovery_release/landed"), "{landed}");

    // With the permission on disk the runtime releases the address, and
    // forgetting the permission meets the stalled disk too.
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (turn, result) = release_turn(&mut agent, &id).await;
    assert_eq!(
        agent.loop_stalls.reached(LoopStall::Persist),
        reached + 1,
        "{turn}, {result:?}"
    );
    assert!(
        agent.discovery_write_in_flight(),
        "the release's turn waited for forgetting the permission: {turn}"
    );
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );
    assert!(grill.network_reference(&id).await.unwrap().is_none());
    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    landing_turn(&mut agent).await;

    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (_, result) = release_turn(&mut agent, &id).await;
    result.unwrap();
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);
    assert!(!agent.network_references.contains_key(&id));
    assert_eq!(
        agent.journal_reference(&reference),
        crate::bun::agent::discovery_ownership::JournalReference::Unrecorded
    );
}

/// Retire `service`'s allocation in a turn of its own.
async fn retire_service_turn(
    agent: &mut BunAgent<MockGrill>,
    service: &crate::onion::service_id::ServiceId,
) -> (crate::bun::loop_meter::TurnRecord, Result<(), BunError>) {
    let turn = begin_scenario_turn(agent, LoopBranch::StopWait, None);
    let result = agent.retire_discovery_service(service).await;
    (end_scenario_turn(agent, turn), result)
}

/// A completed stop retires its service's allocation with two journal
/// writes, `Withdrawn` and then removing it, and both had no deadline
/// (#1263). Each now waits only until the turn's deadline, and the stop
/// asks again until the journal no longer holds the allocation.
#[tokio::test]
async fn a_service_retirement_leaves_its_slow_journal_writes_in_flight() {
    let (mut agent, _tx, _shutdown, _grill, _root) = journalling_web().await;
    let id = InstanceId("default__web-0".into());
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    agent.withdraw_instance_backend(&id).await.unwrap();
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (turn, result) = retire_service_turn(&mut agent, &service).await;
    assert_eq!(
        agent.loop_stalls.reached(LoopStall::Persist),
        reached + 1,
        "{turn}, {result:?}"
    );
    assert!(
        agent.discovery_write_in_flight(),
        "the retirement's turn waited for its own journal write: {turn}"
    );
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );

    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (_, result) = retire_service_turn(&mut agent, &service).await;
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);
    let landed = landing_turn(&mut agent).await;
    assert_eq!(landed.detail, Some("service_retirement/landed"), "{landed}");

    // `Withdrawn` is on disk: the next ask writes only the removal.
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (turn, result) = retire_service_turn(&mut agent, &service).await;
    assert_eq!(
        agent.loop_stalls.reached(LoopStall::Persist),
        reached + 1,
        "{turn}, {result:?}"
    );
    assert!(agent.discovery_write_in_flight(), "{turn}");
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );
    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    landing_turn(&mut agent).await;

    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (_, result) = retire_service_turn(&mut agent, &service).await;
    result.unwrap();
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);
    assert_eq!(journalled_backends(&agent, &service), None);
}

/// End to end: a stop whose retirement journals to a stalled disk keeps the
/// loop answering, and is answered once its writes land.
#[tokio::test]
async fn status_answers_while_a_stop_journals_to_a_stalled_disk() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let root = tempfile::tempdir().unwrap();
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    let reference = original_test_network_reference();
    grill.set_network_reference(reference.clone()).await;
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let stalls = Arc::clone(&agent.loop_stalls);
    let task = tokio::spawn(async move {
        agent.run().await;
        agent
    });
    stalls.set(LoopStall::Persist, STALLED_DISK);
    let reached = stalls.reached(LoopStall::Persist);
    let (response, stopped) = oneshot::channel();
    tx.send(AgentCommand::Stop {
        app_name: "web".into(),
        namespace: "default".into(),
        response,
    })
    .await
    .unwrap();
    let answered = status_answered_during_a_stalled_write(&tx, &stalls, reached).await;
    stalls.set(LoopStall::Persist, std::time::Duration::ZERO);
    assert!(
        answered,
        "status went unanswered while a stop journalled to a stalled disk"
    );
    tokio::time::timeout(std::time::Duration::from_secs(20), stopped)
        .await
        .expect("the stop was never answered")
        .expect("the stop's waiter was dropped")
        .unwrap();
    shutdown.cancel();
    let agent = task.await.unwrap();
    assert_eq!(journalled_backends(&agent, &service), None);
    assert_eq!(
        agent.journal_reference(&reference),
        crate::bun::agent::discovery_ownership::JournalReference::Unrecorded
    );
}

/// The 0.2.2 candidate 4 soak line again: of that 5,555 ms `restart_step`
/// turn, 5,513 ms was the egress owners checkpoint (#1263). A restart, a
/// deploy's start and a retirement each write it on a Linux node with eBPF,
/// and each waited for it inline. It now waits only until the turn's
/// deadline, like a discovery journal write. The binding it records goes
/// into `egress_bindings` only once it has landed, so no co-tenant's map
/// rebuild sees it first; another writer meanwhile neither writes nor
/// waits; and outside a turn, where nothing else waits, the write is waited
/// out. The Linux callers turn `InFlight` into `StillRunning`.
#[tokio::test]
async fn an_egress_owners_checkpoint_leaves_its_slow_write_in_flight() {
    let (mut agent, _, _, _) = test_agent_with_grill();
    let root = tempfile::tempdir().unwrap();
    let records = root.path().join("records");
    agent.set_records_dir(records.clone());
    let id = InstanceId("default__web-0".into());
    let other = InstanceId("default__api-0".into());
    let binding = crate::bun::egress_owners::owned_test_binding(7, vec!["example.com:443".into()]);
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let turn = begin_scenario_turn(&mut agent, LoopBranch::RestartStep, None);
    let deadline = agent.turn_deadline();
    let landing = agent
        .checkpoint_egress_owner(&id, Some(binding.clone()), Some(deadline))
        .await;
    let restart = end_scenario_turn(&mut agent, turn);
    assert_eq!(
        agent.loop_stalls.reached(LoopStall::Persist),
        reached + 1,
        "the turn didn't write the checkpoint: {restart}, {landing:?}"
    );
    // The write sleeps 1.6 s and the turn's deadline is 500 ms, so a turn
    // that waited for it would find it landed.
    assert!(
        agent.egress_write_in_flight(),
        "the turn waited for its own egress owners write: {restart}"
    );
    assert!(
        matches!(
            landing,
            Ok(crate::bun::agent::discovery_ownership::Landing::InFlight)
        ),
        "{landing:?}"
    );
    assert!(
        restart.part(TurnPart::EgressWrite).is_some(),
        "the turn's line doesn't name the egress owners write: {restart}"
    );
    assert!(
        !agent.egress_bindings.contains_key(&id),
        "the binding was in memory before it was durable"
    );

    // Another writer meanwhile neither writes nor waits.
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let turn = begin_scenario_turn(&mut agent, LoopBranch::DeployOp, None);
    let deadline = agent.turn_deadline();
    let landing = agent
        .checkpoint_egress_owner(&other, Some(binding.clone()), Some(deadline))
        .await;
    let again = end_scenario_turn(&mut agent, turn);
    assert!(
        matches!(
            landing,
            Ok(crate::bun::agent::discovery_ownership::Landing::InFlight)
        ),
        "{landing:?}"
    );
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);
    assert!(agent.egress_write_in_flight(), "{again}");
    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);

    // Outside a turn the next writer waits the write out, then writes.
    let landing = agent
        .checkpoint_egress_owner(&other, Some(binding.clone()), None)
        .await;
    assert!(
        matches!(
            landing,
            Ok(crate::bun::agent::discovery_ownership::Landing::Landed)
        ),
        "{landing:?}"
    );
    assert!(!agent.egress_write_in_flight());
    assert_eq!(agent.egress_bindings.get(&id), Some(&binding));
    assert_eq!(agent.egress_bindings.get(&other), Some(&binding));
    let durable = crate::bun::egress_owners::load(&records).unwrap();
    assert_eq!(durable.get(&id), Some(&binding));
    assert_eq!(durable.get(&other), Some(&binding));
}

/// An egress owners write that fails after its turn moved on fences every
/// later egress mutation, as an inline failure does, and its binding never
/// reaches memory.
#[tokio::test]
async fn an_egress_owners_write_that_fails_off_the_turn_fences_egress() {
    let (mut agent, _, _, _) = test_agent_with_grill();
    let root = tempfile::tempdir().unwrap();
    // A records directory under a regular file can't be created.
    let blocker = root.path().join("blocker");
    std::fs::write(&blocker, b"not a directory").unwrap();
    agent.set_records_dir(blocker.join("records"));
    let id = InstanceId("default__web-0".into());
    let binding = crate::bun::egress_owners::owned_test_binding(7, vec!["example.com:443".into()]);
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let turn = begin_scenario_turn(&mut agent, LoopBranch::RestartStep, None);
    let deadline = agent.turn_deadline();
    let landing = agent
        .checkpoint_egress_owner(&id, Some(binding.clone()), Some(deadline))
        .await;
    let restart = end_scenario_turn(&mut agent, turn);
    assert!(
        matches!(
            landing,
            Ok(crate::bun::agent::discovery_ownership::Landing::InFlight)
        ),
        "{landing:?}, {restart}"
    );
    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);

    let next = agent
        .checkpoint_egress_owner(&id, Some(binding.clone()), None)
        .await;
    assert!(next.is_err(), "a write after a failed one went ahead");
    assert!(agent.egress_store_uncertain);
    assert!(!agent.egress_bindings.contains_key(&id));
}

// ---- a rollout's registration and an inline republication (#1336) ----------

/// `web` rolled out to one replacement, `web-g1-0`, on port 30999: what the
/// deploy worker hands the loop once every old instance has retired.
fn finalise_web(
    reply: oneshot::Sender<Result<(), BunError>>,
) -> crate::bun::agent::deploy_ops::DeployOp {
    let replacement = InstanceId("default__web-g1-0".into());
    crate::bun::agent::deploy_ops::DeployOp::FinaliseRollingDeploy {
        app_name: "web".into(),
        namespace: "default".into(),
        spec: Box::new(basic_config().app.remove("web").unwrap()),
        existing: vec![],
        new_ids: vec![replacement.clone()],
        new_ports: [(replacement.clone(), Some(30_999))].into_iter().collect(),
        new_ips: [(replacement, None)].into_iter().collect(),
        new_specs: Default::default(),
        now: Instant::now(),
        started_at: std::time::SystemTime::now(),
        reply,
    }
}

/// A rollout registers its replacements by registering the service afresh
/// with only their backends, and it journalled that inline, after it had
/// already put them in the supervisor and `service_map` (#1336). It now
/// journals the rolled-out service first, waiting only until the turn's
/// deadline, and installs nothing until an ask finds it recorded.
#[tokio::test]
async fn a_rolling_registration_leaves_its_slow_journal_write_in_flight() {
    let (mut agent, _tx, _shutdown, _grill, _root) = journalling_web().await;
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let replacement = InstanceId("default__web-g1-0".into());
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (turn, result) = deploy_op_turn(&mut agent, "finalise_rolling_deploy", finalise_web).await;
    assert_eq!(
        agent.loop_stalls.reached(LoopStall::Persist),
        reached + 1,
        "{turn}, {result:?}"
    );
    assert!(
        agent.discovery_write_in_flight(),
        "the registration's turn waited for its own journal write: {turn}"
    );
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );
    assert_eq!(
        routed_backends(&agent, &service),
        Some(vec!["default__web-0".to_string()])
    );
    assert!(agent.supervisor.get_instance(&replacement).is_none());

    // Before the landing, an ask writes nothing and installs nothing.
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (_, result) = deploy_op_turn(&mut agent, "finalise_rolling_deploy", finalise_web).await;
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);
    assert!(agent.supervisor.get_instance(&replacement).is_none());

    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    let landed = landing_turn(&mut agent).await;
    assert_eq!(
        landed.detail,
        Some("finalise_rolling_deploy/landed"),
        "{landed}"
    );
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (_, result) = deploy_op_turn(&mut agent, "finalise_rolling_deploy", finalise_web).await;
    result.unwrap();
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);
    assert_eq!(
        routed_backends(&agent, &service),
        Some(vec![replacement.0.clone()])
    );
    assert_eq!(
        journalled_backends(&agent, &service),
        Some(vec![replacement.0.clone()])
    );
    assert!(agent.supervisor.get_instance(&replacement).is_some());
}

/// A rolling registration whose write fails after its turn moved on fences
/// discovery and installs nothing; the next ask journals it again.
#[tokio::test]
async fn a_rolling_registration_whose_write_fails_off_the_turn_installs_nothing() {
    let (mut agent, _tx, _shutdown, _grill, _root) = journalling_web().await;
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let replacement = InstanceId("default__web-g1-0".into());
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let (DiscoveryOwnership::Ready(journal) | DiscoveryOwnership::Recovered(journal)) =
        &mut agent.discovery_ownership
    else {
        panic!("discovery ownership is not ready");
    };
    journal.fail_next_write();
    let (turn, result) = deploy_op_turn(&mut agent, "finalise_rolling_deploy", finalise_web).await;
    assert!(agent.discovery_write_in_flight(), "{turn}");
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );
    // The next ask's write outlasts its turn too, so it lands as the loop
    // lands it, not inside the ask (#1396).
    agent
        .loop_stalls
        .set(LoopStall::Persist, OUTLASTS_THE_TURN_DEADLINE);
    landing_turn(&mut agent).await;
    assert!(matches!(
        agent.discovery_ownership,
        DiscoveryOwnership::Uncertain
    ));
    assert_eq!(
        routed_backends(&agent, &service),
        Some(vec!["default__web-0".to_string()])
    );
    assert!(agent.supervisor.get_instance(&replacement).is_none());

    let (result, landings) = ask_until_landed(&mut agent, async |agent| {
        deploy_op_turn(agent, "finalise_rolling_deploy", finalise_web)
            .await
            .1
    })
    .await;
    result.unwrap();
    assert_eq!(
        landings, 1,
        "the registration was journalled again inside the ask"
    );
    assert_eq!(
        journalled_backends(&agent, &service),
        Some(vec![replacement.0.clone()])
    );
    assert_eq!(routed_backends(&agent, &service), Some(vec![replacement.0]));
}

/// End to end: a rolling deploy whose every journal write outlasts its turn
/// still completes, and routes to exactly what the journal records.
#[tokio::test]
async fn a_rolling_deploy_completes_when_its_journal_writes_outlast_the_turn() {
    let (mut agent, tx, shutdown, _grill, _root) = journalling_web().await;
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let task = tokio::spawn(async move {
        agent.run().await;
        agent
    });
    let v2 = Config::parse(&listening("[app.web]\nimage = \"myapp:v2\"\nport = 8080\n")).unwrap();
    expect_complete(&send_deploy(&tx, v2).await);
    shutdown.cancel();
    let agent = task.await.unwrap();
    let routed = routed_backends(&agent, &service).unwrap();
    assert_eq!(routed.len(), 1, "{routed:?}");
    assert_ne!(routed, vec!["default__web-0".to_string()]);
    assert_eq!(journalled_backends(&agent, &service), Some(routed));
}

/// A clustered agent holding the committed local reservation of
/// `default/remote`, journalled and withdrawn, ready to retire; and a local
/// ingress route the published view doesn't carry yet, so the retirement's
/// republication changes the view.
async fn clustered_reservation_to_retire() -> (
    BunAgent<MockGrill>,
    tempfile::TempDir,
    crate::onion::service_id::ServiceId,
) {
    let (mut agent, root, _catalog) = clustered_allocation_fixture().await;
    let mut entry = agent.service_map_tx.borrow().resolve_all()[0].clone();
    entry.backends.clear();
    agent.service_map = crate::onion::service_map::ServiceMap::from_snapshot(&[entry]).unwrap();
    let service = crate::onion::service_id::ServiceId::new("default", "remote");
    agent
        .persist_discovery_publication(&service, &agent.service_map.clone())
        .await
        .unwrap();
    let route: crate::config::app::IngressSpec =
        toml::from_str("host = \"local.test\"\ntls = \"disabled\"").unwrap();
    agent
        .ingress_configs
        .insert(("default".into(), "local".into()), route);
    (agent, root, service)
}

/// A retirement on a cluster node republishes the consumer view inline,
/// before it retires the allocation. Each of that synchronisation's steps
/// waited at its start for the previous step's write, inline in the
/// retirement's turn (#1336): one turn took every write the view needed.
/// Now the synchronisation stops at a write in flight, carries on in the
/// loop's own turns, and the retirement asks again.
#[tokio::test]
async fn a_service_retirement_leaves_its_republication_write_in_flight() {
    let (mut agent, _root, service) = clustered_reservation_to_retire().await;
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (turn, result) = retire_service_turn(&mut agent, &service).await;
    assert_eq!(
        agent.loop_stalls.reached(LoopStall::Persist),
        reached + 1,
        "the retirement's turn waited for its republication's journal writes: {turn}, {result:?}"
    );
    assert!(agent.discovery_write_in_flight(), "{turn}");
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );
    assert!(!agent.consumer_syncs.is_idle());

    // Before the landing, an ask writes nothing.
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (_, result) = retire_service_turn(&mut agent, &service).await;
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);

    // The loop lands the write and takes the rest of the synchronisation.
    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    landing_turn(&mut agent).await;
    while !agent.consumer_syncs.is_idle() {
        one_consumer_sync_turn(&mut agent).await;
    }
    // The retirement's own two journal writes, `Withdrawn` and then the
    // removal, wait only until the turn's deadline too. On a slow disk (the
    // coverage runner, twice) the ask that starts either one answers
    // `StillRunning` and a later one finds it landed, as the worker would;
    // the stall makes that the path every time, for both writes.
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let (_, result) = retire_service_turn(&mut agent, &service).await;
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );
    landing_turn(&mut agent).await;
    let (_, result) = retire_service_turn(&mut agent, &service).await;
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );
    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    landing_turn(&mut agent).await;

    // Both writes are on disk: the last ask writes nothing.
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (_, result) = retire_service_turn(&mut agent, &service).await;
    result.unwrap();
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);
    assert!(!agent.discovery_write_in_flight());
    assert_eq!(journalled_backends(&agent, &service), None);
    assert!(agent.consumer_owner().is_some_and(|owner| {
        owner.phase == crate::bun::consumer_owners::ConsumerPhase::Active
            && owner.publications.last().is_some_and(|publication| {
                publication
                    .ingress
                    .iter()
                    .any(|route| route.name == "local")
            })
    }));
}

/// Take startup discovery recovery's work in a health tick's turn.
async fn recovery_turn(
    agent: &mut BunAgent<MockGrill>,
) -> (crate::bun::loop_meter::TurnRecord, Result<(), BunError>) {
    let turn = begin_scenario_turn(agent, LoopBranch::HealthTick, None);
    let result = agent.finish_discovery_recovery().await;
    (end_scenario_turn(agent, turn), result)
}

/// Startup discovery recovery publishes adopted backends once the last
/// startup retirement has gone, on a health tick, and it waited inline for
/// any write in flight (#1336). In a turn it now answers `StillRunning`,
/// and the next tick tries again.
#[tokio::test]
async fn startup_discovery_recovery_waits_for_no_write_in_flight() {
    let (mut agent, _root, _id, _service) = web_with_a_discovery_write_in_flight().await;
    let (turn, result) = recovery_turn(&mut agent).await;
    assert!(
        agent.discovery_write_in_flight(),
        "recovery's turn waited for a write in flight: {turn}"
    );
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );
}

/// A recovered agent whose adopted `web` replica has since moved to a new
/// address, with its backend not yet published, so recovery has a backend
/// to journal.
async fn recovered_web_to_publish() -> (
    BunAgent<MockGrill>,
    tempfile::TempDir,
    InstanceId,
    crate::onion::service_id::ServiceId,
) {
    let (mut agent, grill, root, reference) = discovery_recovery_fixture().await;
    grill.set_adopt_result(&reference.instance_id, true);
    agent
        .recover_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    grill.set_container_ip("10.0.2.6".parse().unwrap());
    agent
        .service_map
        .remove_backend(&service, &reference.instance_id.0)
        .unwrap();
    (agent, root, reference.instance_id, service)
}

/// The address `service_map` routes `id` to, if it routes to `id` at all.
fn routed_address(
    agent: &BunAgent<MockGrill>,
    service: &crate::onion::service_id::ServiceId,
    id: &InstanceId,
) -> Option<std::net::Ipv4Addr> {
    agent
        .service_map
        .resolve(service)?
        .backends
        .iter()
        .find(|backend| backend.instance_id == id.0)
        .map(|backend| backend.node_ip)
}

/// Recovery's own journal write waited inline too. It now waits only until
/// the turn's deadline; the instance and `service_map` stay as they were
/// until a tick finds the backend recorded.
#[tokio::test]
async fn startup_discovery_recovery_leaves_its_slow_journal_write_in_flight() {
    let (mut agent, _root, id, service) = recovered_web_to_publish().await;
    let new_address: std::net::Ipv4Addr = "10.0.2.6".parse().unwrap();
    agent
        .loop_stalls
        .set(LoopStall::Persist, STALLED_JOURNAL_WRITE);
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (turn, result) = recovery_turn(&mut agent).await;
    assert_eq!(
        agent.loop_stalls.reached(LoopStall::Persist),
        reached + 1,
        "{turn}, {result:?}"
    );
    assert!(
        agent.discovery_write_in_flight(),
        "recovery's turn waited for its own journal write: {turn}"
    );
    assert!(
        matches!(result, Err(BunError::StillRunning { .. })),
        "{result:?}"
    );
    assert_eq!(routed_address(&agent, &service, &id), None);
    assert_ne!(
        agent.supervisor.get_instance(&id).unwrap().container_ip,
        Some(new_address)
    );

    agent
        .loop_stalls
        .set(LoopStall::Persist, std::time::Duration::ZERO);
    let landed = landing_turn(&mut agent).await;
    assert_eq!(landed.detail, Some("discovery_recovery/landed"), "{landed}");
    let reached = agent.loop_stalls.reached(LoopStall::Persist);
    let (_, result) = recovery_turn(&mut agent).await;
    result.unwrap();
    assert_eq!(agent.loop_stalls.reached(LoopStall::Persist), reached);
    assert_eq!(routed_address(&agent, &service, &id), Some(new_address));
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().container_ip,
        Some(new_address)
    );
}

// ---- an upgrade's verification commit (#1381) --------------------------------

/// A node that has just booted 0.2.0 from an upgrade off 0.1.0 and is
/// verifying it: the store holds three older binaries for the commit's
/// retention pass to prune, and the `Verifying` marker is on disk.
struct VerifyingUpgrade {
    _dir: tempfile::TempDir,
    data: std::path::PathBuf,
    binary_dir: std::path::PathBuf,
    manager: crate::upgrade::manager::UpgradeManager,
    marker: crate::upgrade::marker::UpgradeMarker,
}

fn verifying_upgrade() -> VerifyingUpgrade {
    use crate::upgrade::marker::{MarkerPhase, UpgradeMarker};
    let dir = tempfile::tempdir().unwrap();
    let binary_dir = dir.path().join("bin");
    let data = dir.path().join("data");
    std::fs::create_dir_all(&binary_dir).unwrap();
    let store = crate::upgrade::store::BinaryStore::new(binary_dir.clone(), "bun".to_string());
    let stub = crate::upgrade::signing::SignatureEnvelope {
        schema: 1,
        sha256: String::new(),
        embedded: String::new(),
        external: None,
    };
    for version in ["0.0.1", "0.0.2", "0.0.3", "0.1.0", "0.2.0"] {
        store
            .stage(&version.parse().unwrap(), version.as_bytes(), &stub)
            .unwrap();
    }
    let running: crate::upgrade::BinaryVersion = "0.2.0".parse().unwrap();
    store.activate(&running).unwrap();
    let manager = crate::upgrade::manager::UpgradeManager::new(
        &crate::config::node::UpgradeSection {
            binary_dir: Some(binary_dir.clone()),
            ..Default::default()
        },
        &data,
        &binary_dir.join("bun"),
        running.clone(),
        vec!["bun".to_string()],
    )
    .unwrap();
    let previous: crate::upgrade::BinaryVersion = "0.1.0".parse().unwrap();
    let marker = UpgradeMarker {
        schema: 1,
        upgrade_id: "upgrade-1".into(),
        previous_binary: previous.file_name("bun"),
        previous_version: previous,
        target_binary: running.file_name("bun"),
        target_version: running,
        phase: MarkerPhase::Verifying,
        boot_attempts: 1,
        pre_upgrade_instances: vec![],
        membership_at_start: crate::upgrade::marker::MembershipAtStart::HadPeers,
    };
    marker.store(&UpgradeMarker::path_in(&data)).unwrap();
    VerifyingUpgrade {
        _dir: dir,
        data,
        binary_dir,
        manager,
        marker,
    }
}

impl VerifyingUpgrade {
    fn marker_on_disk(&self) -> bool {
        use crate::upgrade::marker::UpgradeMarker;
        UpgradeMarker::load(&UpgradeMarker::path_in(&self.data))
            .unwrap()
            .is_some()
    }

    fn committed_history(&self) -> usize {
        self.manager
            .status_blocking()
            .history
            .iter()
            .filter(|entry| entry.outcome == crate::upgrade::types::UpgradeOutcome::Committed)
            .count()
    }

    fn holds_binary(&self, version: &str) -> bool {
        self.binary_dir.join(format!("bun-v{version}")).is_file()
    }

    fn verify(&self) -> (AgentCommand, oneshot::Receiver<Result<bool, BunError>>) {
        let (response, answer) = oneshot::channel();
        let command = AgentCommand::UpgradeVerify {
            marker: self.marker.clone(),
            rejoin: Ok(()),
            response,
        };
        (command, answer)
    }
}

/// Hand the agent an `UpgradeVerify` in a command turn of its own.
async fn verify_turn(
    agent: &mut BunAgent<MockGrill>,
    command: AgentCommand,
) -> crate::bun::loop_meter::TurnRecord {
    let turn = begin_scenario_turn(agent, LoopBranch::Command, Some("upgrade_verify"));
    agent.handle_command(command).await;
    end_scenario_turn(agent, turn)
}

/// Wait for the next follow-up task, then take the loop's turn for it.
async fn follow_up_turn(agent: &mut BunAgent<MockGrill>) -> crate::bun::loop_meter::TurnRecord {
    let done = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        agent.follow_ups.join_next_with_id(),
    )
    .await
    .expect("the follow-up never finished")
    .expect("no follow-up was in flight");
    let turn = begin_scenario_turn(agent, LoopBranch::FollowUp, None);
    agent.apply_follow_up(done).await;
    end_scenario_turn(agent, turn)
}

/// 0.2.3 candidate 1's V02 fast tier: just after an upgrade walk, one
/// node's `upgrade_verify` turn took 2,260 ms (#1381). The commit appended
/// the history entry, deleted old binaries and removed the marker inline.
/// The commit now waits only until the turn's deadline and lands off the
/// loop; a status queued meanwhile is answered, and the verification is
/// answered once the commit has landed.
#[tokio::test]
async fn status_answers_while_an_upgrade_verification_commits_to_a_stalled_disk() {
    let upgrade = verifying_upgrade();
    let (mut agent, tx, shutdown) = test_agent();
    agent.set_upgrade_manager(upgrade.manager.clone());
    let running = RunningAgent::start(agent, tx, shutdown);
    running.stalls.set(LoopStall::UpgradeCommit, STALL);
    running.measure_from_here();
    let (command, mut answer) = upgrade.verify();
    running.tx.send(command).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while running.stalls.reached(LoopStall::UpgradeCommit) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the verification never committed");
    let mid_commit = running.status_latency().await;
    let early = answer.try_recv();
    let answered_early = early.is_ok();
    let marker_while_committing = upgrade.marker_on_disk();
    let committed = match early {
        Ok(committed) => committed,
        Err(_) => tokio::time::timeout(std::time::Duration::from_secs(10), answer)
            .await
            .expect("the verification was never answered")
            .unwrap(),
    };
    let worst = running.meter.worst_turn();
    let budget = running.budget();
    stop(running).await;

    assert!(
        mid_commit.is_some_and(|latency| latency < budget),
        "status took {mid_commit:?} while an upgrade commit took {STALL:?}"
    );
    assert!(
        !answered_early,
        "the verification was answered before its commit landed"
    );
    assert!(
        marker_while_committing,
        "the marker went before the commit landed"
    );
    assert!(matches!(committed, Ok(true)), "{committed:?}");
    if let Some(worst) = worst {
        assert!(worst.took < budget, "the worst loop turn took {worst}");
    }
    assert!(!upgrade.marker_on_disk());
    assert_eq!(upgrade.committed_history(), 1);
}

/// The verification's turn hands the commit's file work to a blocking
/// thread and waits for it only until the turn's deadline. A commit still
/// going lands in a follow-up turn of its own, which answers the caller.
/// Until then the marker stays on disk, so the node still reports the
/// upgrade in flight.
#[tokio::test]
async fn an_upgrade_verification_leaves_its_slow_commit_in_flight() {
    let host = HostLateness::start();
    let upgrade = verifying_upgrade();
    let (mut agent, _tx, _shutdown) = test_agent();
    agent.set_upgrade_manager(upgrade.manager.clone());
    agent.loop_stalls.set(LoopStall::UpgradeCommit, STALL);
    let (command, mut answer) = upgrade.verify();
    let turn = verify_turn(&mut agent, command).await;
    assert_eq!(agent.loop_stalls.reached(LoopStall::UpgradeCommit), 1);
    assert!(
        turn.took < host.turn_budget(),
        "the verification's turn waited for its commit: {turn}"
    );
    assert!(answer.try_recv().is_err(), "answered before the commit");
    assert!(upgrade.marker_on_disk());
    assert!(upgrade.manager.upgrade_in_flight());

    let landed = follow_up_turn(&mut agent).await;
    assert!(landed.took < host.turn_budget(), "{landed}");
    assert!(matches!(answer.await.unwrap(), Ok(true)));
    assert!(!upgrade.marker_on_disk());
    assert_eq!(upgrade.committed_history(), 1);
    assert_eq!(agent.loop_stalls.reached(LoopStall::UpgradeCommit), 1);
}

/// A turn deadline no commit to a temporary directory misses, however
/// loaded the host: the "healthy disk" of the in-turn scenario.
const HEALTHY_DISK_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// With a healthy disk the commit lands inside the verification's own turn,
/// as it always did: the caller is answered there, and nothing is left for
/// a later turn.
///
/// "Healthy" means the commit finishes before the turn's deadline. The test
/// used to leave that to the host: the real fsyncs had to beat the 500 ms
/// [`TURN_RUNTIME_BUDGET`], and on a CI runner under coverage they didn't,
/// so the commit went to a follow-up turn and the answer wasn't there yet
/// (#3177). The turn here gets a deadline the commit can't miss instead,
/// as the slow-disk sibling above gets a stall the deadline can't outlast.
#[tokio::test]
async fn an_upgrade_verification_commits_within_its_turn_on_a_healthy_disk() {
    let upgrade = verifying_upgrade();
    let (mut agent, _tx, _shutdown) = test_agent();
    agent.set_upgrade_manager(upgrade.manager.clone());
    let (command, mut answer) = upgrade.verify();
    let turn = begin_scenario_turn(&mut agent, LoopBranch::Command, Some("upgrade_verify"));
    agent.turn_deadline = Some(tokio::time::Instant::now() + HEALTHY_DISK_DEADLINE);
    agent.handle_command(command).await;
    let turn = end_scenario_turn(&mut agent, turn);
    assert!(turn.took < HEALTHY_DISK_DEADLINE, "{turn}");
    assert_eq!(agent.loop_stalls.reached(LoopStall::UpgradeCommit), 1);
    assert!(
        matches!(answer.try_recv(), Ok(Ok(true))),
        "the verification wasn't answered in its own turn"
    );
    assert!(agent.follow_ups.is_empty());
    assert!(!upgrade.marker_on_disk());
    assert_eq!(upgrade.committed_history(), 1);
}

/// The commit prunes old binaries off the loop, after its history entry is
/// recorded and before the marker goes. It keeps the binary now running and
/// the one it upgraded from, and while the marker is on disk the next
/// upgrade or rollback is refused, so it never stages a binary the pruning
/// could remove.
#[tokio::test]
async fn an_upgrade_commit_prunes_old_binaries_off_the_loop_and_refuses_the_next_upgrade_meanwhile()
{
    let upgrade = verifying_upgrade();
    let (mut agent, _tx, _shutdown) = test_agent();
    agent.set_upgrade_manager(upgrade.manager.clone());
    agent.loop_stalls.set(LoopStall::UpgradeCommit, STALL);
    let (command, answer) = upgrade.verify();
    verify_turn(&mut agent, command).await;
    assert!(upgrade.holds_binary("0.0.1"), "pruned inside the turn");

    let (response, rollback) = oneshot::channel();
    let turn = begin_scenario_turn(&mut agent, LoopBranch::Command, Some("upgrade_rollback"));
    agent
        .handle_command(AgentCommand::UpgradeRollback {
            version: Some("0.0.3".parse().unwrap()),
            response,
            answer_delivered: None,
        })
        .await;
    end_scenario_turn(&mut agent, turn);
    // The rollback's preparation reports first; the commit is still stalled.
    follow_up_turn(&mut agent).await;
    let refused = rollback.await.unwrap();
    assert!(
        matches!(
            refused,
            Err(BunError::Upgrade(
                crate::upgrade::UpgradeError::AlreadyInFlight { .. }
            ))
        ),
        "{refused:?}"
    );

    follow_up_turn(&mut agent).await;
    assert!(matches!(answer.await.unwrap(), Ok(true)));
    assert!(upgrade.holds_binary("0.2.0"), "pruned the running binary");
    assert!(upgrade.holds_binary("0.1.0"), "pruned the rollback target");
    assert!(!upgrade.holds_binary("0.0.1"));
    assert!(!upgrade.marker_on_disk());
}

// ---- durable writes a turn used to wait out (#1853) -------------------------

/// Longer than a turn's whole budget, short enough to keep the scenarios
/// quick.
const SLOW_RECORD_WRITE: std::time::Duration = std::time::Duration::from_millis(1500);

/// An agent that records its instances for adoption under `root`.
fn recording_agent() -> (
    TestAgent,
    mpsc::Sender<AgentCommand>,
    CancellationToken,
    MockGrill,
    tempfile::TempDir,
) {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let root = tempfile::tempdir().unwrap();
    agent.set_records_dir(root.path().join("records"));
    grill.set_pid(std::process::id());
    (agent, tx, shutdown, grill, root)
}

fn record_on_disk(root: &tempfile::TempDir, id: &str) -> bool {
    crate::grill::records::record_path(&root.path().join("records"), id).exists()
}

/// Send a deploy to the running agent and hand back its events.
async fn deploy_through_the_loop(
    tx: &mpsc::Sender<AgentCommand>,
    config: Config,
) -> mpsc::Receiver<ApplyEvent> {
    let (events, progress) = mpsc::channel(64);
    tx.send(AgentCommand::Deploy { config, events })
        .await
        .unwrap();
    progress
}

/// Wait for a deploy's last event, which must say it completed.
async fn deploy_completes(mut progress: mpsc::Receiver<ApplyEvent>) {
    let finished = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while let Some(event) = progress.recv().await {
            match event {
                ApplyEvent::Complete { .. } => return Ok(()),
                ApplyEvent::Error { message, .. } => return Err(message),
                _ => {}
            }
        }
        Err("the deploy's events ended without a verdict".to_string())
    })
    .await
    .expect("the deploy never finished");
    assert!(finished.is_ok(), "{finished:?}");
}

/// Wait until `stall`'s await has been reached `count` times in all.
async fn reached(stalls: &LoopStalls, stall: LoopStall, count: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        while stalls.reached(stall) < count {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "{stall:?} was reached {} of {count} times",
            stalls.reached(stall)
        )
    });
}

async fn instance_statuses(
    running: &RunningAgent,
) -> Vec<crate::bun::agent::status::InstanceStatus> {
    let (response, answer) = oneshot::channel();
    running
        .tx
        .send(AgentCommand::Status { response })
        .await
        .unwrap();
    tokio::time::timeout(STATUS_PATIENCE, answer)
        .await
        .expect("status was not answered")
        .unwrap()
}

/// The 0.2.8 gate's jobs fast tier (#1853): in a graceful whole-cluster
/// stop and start, one node's `finish_fresh_instance` turn took 1,593 ms.
/// The discovery journal write was 46 ms of it, and almost all the rest was
/// the adoption record's fdatasync, which the turn awaited with no deadline.
/// The write now goes on off the loop, and the turn ends at its deadline.
#[tokio::test]
async fn status_answers_while_a_fresh_instance_writes_its_record_to_a_slow_disk() {
    let (agent, tx, shutdown, _grill, root) = recording_agent();
    let running = RunningAgent::start(agent, tx.clone(), shutdown);
    running
        .stalls
        .set(LoopStall::RecordWrite, SLOW_RECORD_WRITE);
    running.measure_from_here();
    let progress = deploy_through_the_loop(&tx, replicated("web", 1)).await;
    reached(&running.stalls, LoopStall::RecordWrite, 1).await;
    deploy_completes(progress).await;
    assert!(record_on_disk(&root, "default__web-0"));
    running
        .assert_responsive("a fresh instance's adoption record was written to a slow disk")
        .await;
}

/// The record is what a restarted Bun adopts the instance by, so nothing may
/// treat the instance as running before it is on disk. Moving the write off
/// the loop kept that order: every status a slow write lets through shows
/// a running instance only once its record exists.
#[tokio::test]
async fn no_instance_runs_before_its_record_is_on_disk() {
    let (agent, tx, shutdown, _grill, root) = recording_agent();
    let running = RunningAgent::start(agent, tx.clone(), shutdown);
    running
        .stalls
        .set(LoopStall::RecordWrite, SLOW_RECORD_WRITE);
    let mut progress = deploy_through_the_loop(&tx, replicated("web", 1)).await;
    reached(&running.stalls, LoopStall::RecordWrite, 1).await;
    let mut observed = 0;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        // Read the record after the status answered: a record is never
        // removed while its instance runs, so one that landed meanwhile was
        // already there when the instance turned running, if it had.
        let statuses = instance_statuses(&running).await;
        let recorded = record_on_disk(&root, "default__web-0");
        observed += 1;
        for status in &statuses {
            assert!(
                !status.state.eq_ignore_ascii_case("ready") || recorded,
                "{} was {} before its adoption record was on disk",
                status.id,
                status.state
            );
        }
        if statuses
            .iter()
            .any(|status| status.state.eq_ignore_ascii_case("ready"))
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "web-0 never ran");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    while progress.recv().await.is_some() {}
    stop(running).await;
    assert!(
        observed > 1,
        "no status was answered while the record write was in flight"
    );
}

/// Asking again after `StillRunning` must not repeat the steps before the
/// write: one instance, one log forwarder, however many asks it took.
#[tokio::test]
async fn a_fresh_instance_asked_again_starts_one_log_forwarder() {
    let (agent, tx, shutdown, _grill, _root) = recording_agent();
    let running = RunningAgent::start(agent, tx.clone(), shutdown);
    running
        .stalls
        .set(LoopStall::RecordWrite, SLOW_RECORD_WRITE);
    let before = running.stalls.reached(LoopStall::LogForwarder);
    let progress = deploy_through_the_loop(&tx, replicated("web", 1)).await;
    deploy_completes(progress).await;
    let forwarders = running.stalls.reached(LoopStall::LogForwarder) - before;
    stop(running).await;
    assert_eq!(
        forwarders, 1,
        "a slow record write started {forwarders} log forwarders"
    );
}

/// A restart removes its predecessor's record, then writes its
/// replacement's: two fsyncs a turn used to wait out.
#[tokio::test]
async fn status_answers_while_a_restart_rewrites_its_record_on_a_slow_disk() {
    let (mut agent, tx, shutdown, grill, root) = recording_agent();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 1)).await);
    let running = RunningAgent::start(agent, tx, shutdown);
    running
        .stalls
        .set(LoopStall::RecordWrite, SLOW_RECORD_WRITE);
    running.measure_from_here();
    let before = running.stalls.reached(LoopStall::RecordWrite);
    crash(&grill);
    // The predecessor's record removal, then the replacement's record write.
    // Each Clear the removal is asked again from kills the container again,
    // so it runs, as far as the runtime says, only once the write is under
    // way.
    reached(&running.stalls, LoopStall::RecordWrite, before + 2).await;
    let id = InstanceId("default__web-0".into());
    grill.set_state(&id, ContainerState::Running);
    grill.set_exit_code(&id, None);
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let statuses = instance_statuses(&running).await;
            if statuses.iter().any(|status| {
                status.restart_count > 0 && status.state.eq_ignore_ascii_case("ready")
            }) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the restart never finished");
    assert!(record_on_disk(&root, "default__web-0"));
    running
        .assert_responsive("a restart removed and wrote adoption records on a slow disk")
        .await;
}

/// A rolling replacement records itself while its worker still owns it.
#[tokio::test]
async fn status_answers_while_a_rolling_replacement_writes_its_record_to_a_slow_disk() {
    let (mut agent, tx, shutdown, _grill, root) = recording_agent();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 1)).await);
    let running = RunningAgent::start(agent, tx.clone(), shutdown);
    running
        .stalls
        .set(LoopStall::RecordWrite, SLOW_RECORD_WRITE);
    running.measure_from_here();
    let before = running.stalls.reached(LoopStall::RecordWrite);
    let next = Config::parse(&listening(
        "[app.web]\nimage = 'web:v2'\nport = 8080\nreplicas = 1\n",
    ))
    .unwrap();
    let progress = deploy_through_the_loop(&tx, next).await;
    reached(&running.stalls, LoopStall::RecordWrite, before + 1).await;
    deploy_completes(progress).await;
    assert!(record_on_disk(&root, "default__web-g1-0"));
    running
        .assert_responsive("a rolling replacement's adoption record was written to a slow disk")
        .await;
}

/// Bun killed while the record write is still in flight: the record never
/// landed, so the next Bun has nothing to adopt and starts cleanly.
#[tokio::test]
async fn a_crash_before_the_record_lands_leaves_nothing_to_adopt() {
    let (agent, tx, shutdown, _grill, root) = recording_agent();
    let running = RunningAgent::start(agent, tx.clone(), shutdown);
    running
        .stalls
        .set(LoopStall::RecordWrite, std::time::Duration::from_secs(60));
    let _progress = deploy_through_the_loop(&tx, replicated("web", 1)).await;
    reached(&running.stalls, LoopStall::RecordWrite, 1).await;
    running.task.abort();
    assert!(!record_on_disk(&root, "default__web-0"));

    let (mut restarted, _, _, grill) = test_agent_with_grill();
    restarted.set_records_dir(root.path().join("records"));
    grill.set_pid(std::process::id());
    assert_eq!(restarted.adopt_recorded_instances().await.unwrap(), 0);
    assert!(restarted.supervisor.list_instances().is_empty());
}

/// Bun killed once the record has landed, whether or not the loop had
/// collected the write yet: the next Bun adopts the instance.
#[tokio::test]
async fn a_crash_after_the_record_lands_adopts_the_instance() {
    let (agent, tx, shutdown, _grill, root) = recording_agent();
    let running = RunningAgent::start(agent, tx.clone(), shutdown);
    running
        .stalls
        .set(LoopStall::RecordWrite, SLOW_RECORD_WRITE);
    let _progress = deploy_through_the_loop(&tx, replicated("web", 1)).await;
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while !record_on_disk(&root, "default__web-0") {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the record never landed");
    running.task.abort();

    let (mut restarted, _, _, grill) = test_agent_with_grill();
    restarted.set_records_dir(root.path().join("records"));
    grill.set_pid(std::process::id());
    grill.set_adopt_result(&InstanceId("default__web-0".into()), true);
    assert_eq!(restarted.adopt_recorded_instances().await.unwrap(), 1);
}

/// A retirement that reached an instance whose record write was still in
/// flight used to be impossible: the write held the turn. Off the loop, the
/// write could land after retirement removed the record and leave a record
/// for an instance that no longer exists. Retirement waits for it instead.
#[tokio::test]
async fn retirement_waits_for_a_record_write_in_flight() {
    let (mut agent, _tx, _shutdown, grill, root) = recording_agent();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 1)).await);
    let id = InstanceId("default__web-0".into());
    let path = crate::grill::records::record_path(&root.path().join("records"), &id.0);
    std::fs::remove_file(&path).unwrap();
    agent
        .loop_stalls
        .set(LoopStall::RecordWrite, SLOW_RECORD_WRITE);
    let evidence = crate::bun::agent::launch_evidence::LaunchEvidence::read(&grill, &id).await;
    agent.turn_deadline = Some(tokio::time::Instant::now() + TURN_RUNTIME_BUDGET);
    let written = agent.persist_instance_record(&id, &evidence).await;
    assert!(
        matches!(written, Err(BunError::StillRunning { .. })),
        "the record write held the turn: {written:?}"
    );
    agent.turn_deadline = Some(tokio::time::Instant::now() + TURN_RUNTIME_BUDGET);
    let early = agent.retire_instance_artifacts(&id).await;
    assert!(
        matches!(early, Err(BunError::StillRunning { .. })),
        "retirement went ahead of a record write in flight: {early:?}"
    );
    // A loaded host can take longer than the stall to land the write, so
    // wait for it to land rather than a fixed time (#2801), as #1723 did for
    // `a_later_launch_writes_its_own_record`.
    let landed = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while agent.record_write_in_flight(&id) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(landed.is_ok(), "the record write never landed");
    agent.turn_deadline = None;
    agent.retire_instance_artifacts(&id).await.unwrap();
    assert!(
        !path.exists(),
        "a late record write outlived its instance's retirement"
    );
}

/// A signed identity's files are written with an fsync each. The landing
/// turn used to wait for them; now the write goes on off the loop and the
/// identity is recorded, and its waiters answered, when it lands.
#[tokio::test]
async fn a_signed_identity_is_stored_off_the_loop() {
    let host = HostLateness::start();
    let (mut agent, _tx, _shutdown, _grill) = test_agent_with_grill();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = agent.supervisor.list_instances()[0].id.clone();
    agent.supervisor.get_instance_mut(&id).unwrap().identity = None;
    let issued = write_test_identity(volumes.path(), "scratch");
    let signed = super::identity_signing::SignedIdentity::for_test(
        issued.spiffe_uri.clone(),
        issued.private_key_der.clone(),
        Ok(crate::cluster::workload_identity::SignedWorkload {
            cert_der: issued.certificate_der.clone(),
            workload_ca_cert_der: vec![1],
            root_ca_cert_der: vec![2],
            ca_bundle_der: vec![vec![1], vec![2]],
            jwt_token: Some("jwt".into()),
            api_jwt_token: Some("api-jwt".into()),
        }),
    );
    let task = agent
        .identity_signing_tasks
        .spawn(async move { signed })
        .id();
    let (waiter, answered) = oneshot::channel();
    let mut signing = super::identity_signing::IdentitySigning::for_test(id.clone());
    signing.add_waiter(waiter);
    agent.identity_signings.insert(task, signing);
    agent
        .loop_stalls
        .set(LoopStall::IdentityWrite, SLOW_RECORD_WRITE);

    let outcome = agent
        .identity_signing_tasks
        .join_next_with_id()
        .await
        .unwrap();
    agent.turn_deadline = Some(tokio::time::Instant::now() + TURN_RUNTIME_BUDGET);
    let started = std::time::Instant::now();
    agent.finish_identity_provision(outcome).await;
    let took = started.elapsed();
    assert!(
        took < host.turn_budget(),
        "storing the identity held the turn for {took:?}"
    );
    assert!(
        agent
            .supervisor
            .get_instance(&id)
            .unwrap()
            .identity
            .is_none()
    );
    // Retirement must not remove the directory the write is filling.
    let early = agent.retire_instance_artifacts(&id).await;
    assert!(
        matches!(early, Err(BunError::StillRunning { .. })),
        "retirement went ahead of an identity write in flight: {early:?}"
    );

    agent.turn_deadline = None;
    while let Some(outcome) = agent.identity_signing_tasks.join_next_with_id().await {
        agent.finish_identity_provision(outcome).await;
    }
    answered.await.expect("the waiter was dropped unanswered");
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.identity.as_ref().unwrap().jwt_token, "jwt");
}

/// Review of #1854: a restart keeps its instance's `created_at`, so keying
/// the record write by it let one launch collect another's. A restart's
/// write outlasts its turn; the instance leaves `Starting` before the
/// recheck, so nobody collects it; the next restart removes the record;
/// and its own write found the earlier one "started", collected that
/// result and wrote nothing. The instance ran with no record, and the next
/// Bun would have killed it as an unacknowledged launch. Each launch now
/// gets its own write.
async fn a_later_launch_writes_its_own_record(earlier_fails: bool) {
    let (mut agent, _tx, _shutdown, grill, root) = recording_agent();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 1)).await);
    let id = InstanceId("default__web-0".into());
    let records = root.path().join("records");

    // The earlier restart's write, left in flight past its turn.
    if earlier_fails {
        // A directory under a regular file can't be created, by root either.
        let blocker = root.path().join("not-a-directory");
        std::fs::write(&blocker, "").unwrap();
        agent.set_records_dir(blocker.join("records"));
    }
    agent
        .loop_stalls
        .set(LoopStall::RecordWrite, SLOW_RECORD_WRITE);
    let earlier = crate::bun::agent::launch_evidence::LaunchEvidence::read(&grill, &id).await;
    agent.turn_deadline = Some(tokio::time::Instant::now() + TURN_RUNTIME_BUDGET);
    let in_flight = agent.persist_instance_record(&id, &earlier).await;
    assert!(
        matches!(in_flight, Err(BunError::StillRunning { .. })),
        "{in_flight:?}"
    );
    // The instance leaves `Starting`; nothing collects the write, which
    // lands on its own. A loaded host can take longer than the stall to run
    // it, so wait for it to land rather than a fixed time (#1723).
    let landed = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while agent.record_write_in_flight(&id) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(landed.is_ok(), "the earlier launch's write never landed");
    agent.turn_deadline = None;
    agent.set_records_dir(records.clone());
    agent
        .loop_stalls
        .set(LoopStall::RecordWrite, std::time::Duration::ZERO);

    // The next restart removes the predecessor's record, then writes its own.
    agent.retire_restart_artifacts(&id).await.unwrap();
    let path = crate::grill::records::record_path(&records, &id.0);
    assert!(!path.exists());
    let later = crate::bun::agent::launch_evidence::LaunchEvidence::read(&grill, &id).await;
    let written = agent.persist_instance_record(&id, &later).await;
    assert!(
        written.is_ok(),
        "the earlier launch's result was reported against this one: {written:?}"
    );
    assert!(
        path.exists(),
        "a later launch collected an earlier launch's write and wrote nothing"
    );
}

#[tokio::test]
async fn a_restart_writes_its_own_record_after_an_earlier_write_landed_uncollected() {
    a_later_launch_writes_its_own_record(false).await;
}

#[tokio::test]
async fn an_earlier_launchs_failed_record_write_is_not_reported_against_a_later_one() {
    a_later_launch_writes_its_own_record(true).await;
}
