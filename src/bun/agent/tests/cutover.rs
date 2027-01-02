//! #2714: a blue-green switch must not withdraw blue from the cluster's
//! routing before green is in it.
//!
//! Other nodes route by the leader's endpoint catalogue. Green reaches it
//! only through this node's next state report and the leader's next
//! reconcile tick, while asking the leader to retire blue takes blue out of
//! it in the same Raft entry. A cut-over that began retiring blue the
//! moment green was published locally left the service with no backend in
//! every other node's view for one report interval or more: the soak's
//! ingress probe through another node saw 2 to 9 s of 502s at every switch.
//!
//! #2748: a rolling update has the same gap when it retires the last old
//! instance on its node, so it waits for the same answer first.

use super::super::deploy_ops::{REPLACEMENT_ROUTING_PATIENCE, REPLACEMENT_ROUTING_RETRY};
use super::*;
use crate::onion::catalog::{CatalogBackend, EndpointCatalog};
use crate::onion::service_id::ServiceId;

const GREEN_PORT: u16 = 30050;

fn green_id() -> InstanceId {
    crate::grill::InstanceIdentity::canary("default", "web", 1, 0).instance_id()
}

fn blue_id() -> InstanceId {
    InstanceId("default__web-0".into())
}

/// A committed catalogue for `default/web` with these backends.
fn web_catalogue(backends: Vec<CatalogBackend>) -> EndpointCatalog {
    EndpointCatalog::rebuild([(ServiceId::new("default", "web"), 8080, backends)]).unwrap()
}

fn backend(node: &str, host_port: u16, healthy: bool) -> CatalogBackend {
    CatalogBackend {
        execution: None,
        node_id: node.into(),
        node_ip: "192.168.1.3".parse().unwrap(),
        host_port,
        healthy,
    }
}

/// The blue backend the catalogue held before the switch, on this node.
fn blue_backend() -> CatalogBackend {
    backend("test", 30001, true)
}

async fn routed(agent: &BunAgent<MockGrill>) -> bool {
    agent.committed_view_routes("default", "web", &[(green_id(), GREEN_PORT)])
}

/// The check the deploy worker asks before it retires blue: the committed
/// catalogue this node last received must name green, on this node, at its
/// host port, healthy. Green that is missing, unhealthy, on another node or
/// another execution doesn't count.
#[tokio::test]
async fn green_counts_as_routed_only_once_the_committed_catalogue_names_it_healthy() {
    let (mut agent, _root, _, ingress) = super::loop_harness::recovered_consumer().await;

    // Blue alone: green was published locally but hasn't been reported.
    agent
        .synchronise_consumer(
            1,
            web_catalogue(vec![blue_backend()]),
            ingress.clone(),
            vec![],
        )
        .await
        .unwrap();
    assert!(!routed(&agent).await, "green is not in the catalogue yet");

    // Reported, but not healthy yet.
    agent
        .synchronise_consumer(
            2,
            web_catalogue(vec![blue_backend(), backend("test", GREEN_PORT, false)]),
            ingress.clone(),
            vec![],
        )
        .await
        .unwrap();
    assert!(!routed(&agent).await, "an unhealthy green routes nothing");

    // The same port on another node is somebody else's backend.
    agent
        .synchronise_consumer(
            3,
            web_catalogue(vec![
                blue_backend(),
                backend("other-node", GREEN_PORT, true),
            ]),
            ingress.clone(),
            vec![],
        )
        .await
        .unwrap();
    assert!(!routed(&agent).await, "another node's backend isn't green");

    // The same port, but a different execution: a stale entry.
    let mut stale = backend("test", GREEN_PORT, true);
    stale.execution = Some(crate::grill::RuntimeExecution {
        instance_id: InstanceId("default__web-g0-0".into()),
        generation: crate::grill::RuntimeGeneration::process("old"),
    });
    agent
        .synchronise_consumer(
            4,
            web_catalogue(vec![blue_backend(), stale]),
            ingress.clone(),
            vec![],
        )
        .await
        .unwrap();
    assert!(!routed(&agent).await, "another execution isn't green");

    // Green healthy beside blue: every node that drops blue now has green.
    let mut green = backend("test", GREEN_PORT, true);
    green.execution = Some(crate::grill::RuntimeExecution {
        instance_id: green_id(),
        generation: crate::grill::RuntimeGeneration::process("green"),
    });
    agent
        .synchronise_consumer(
            5,
            web_catalogue(vec![blue_backend(), green]),
            ingress.clone(),
            vec![],
        )
        .await
        .unwrap();
    assert!(routed(&agent).await, "green is committed and healthy");
}

/// A standalone node has no cluster catalogue: its own routing table, which
/// the publication already changed, is all that routes.
#[tokio::test]
async fn without_a_cluster_catalogue_green_is_routed_once_published() {
    let (agent, _, _) = test_agent();
    assert!(routed(&agent).await);
}

/// A replacement set with nothing to route (a portless app) has nothing to
/// wait for.
#[tokio::test]
async fn no_replacements_are_trivially_routed() {
    let (agent, _root, _, _) = super::loop_harness::recovered_consumer().await;
    assert!(agent.committed_view_routes("default", "web", &[]));
}

fn worker_with(
    agent: &BunAgent<MockGrill>,
    grill: MockGrill,
    tx: mpsc::Sender<DeployOp>,
) -> DeployWorker<MockGrill> {
    DeployWorker {
        grill,
        ops: DeployOps { tx },
        drains: agent.drains.clone(),
        operation: None,
        stop_confirmation_timeout: agent.stop_confirmation_timeout,
        init_wait: agent.init_wait,
        egress: agent.egress_resolver(),
        secrets: agent.secret_providers.clone(),
        budget: agent.execution_budget(),
        perimeter: agent.published_ports.clone(),
    }
}

/// The cut-over asks whether green is routed until it is, and only then
/// begins retiring blue. Before the fix, `BeginRetire` (and the leader's
/// fence that follows it) came straight after the local publication.
#[tokio::test(start_paused = true)]
async fn the_cut_over_begins_retiring_blue_only_once_green_is_routed() {
    let (agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let (ops_tx, mut ops_rx) = mpsc::channel(64);
    let worker = worker_with(&agent, grill, ops_tx);
    let green = [(green_id(), GREEN_PORT)];
    let blue = [blue_id()];

    let mut asked = 0u32;
    let mut order: Vec<&'static str> = Vec::new();
    let cut_over = worker.cut_over(
        "web",
        "default",
        &green,
        &[],
        &blue,
        std::time::Duration::ZERO,
    );
    tokio::pin!(cut_over);
    let outcomes = loop {
        tokio::select! {
            outcomes = &mut cut_over => break outcomes.unwrap(),
            Some(op) = ops_rx.recv() => {
                order.push(op.name());
                match op {
                    // Three views without green, then one with it.
                    DeployOp::ReplacementsRouted { reply, .. } => {
                        asked += 1;
                        let _ = reply.send(asked > 3);
                    }
                    DeployOp::BeginRetire { reply, .. } => {
                        let _ = reply.send(Ok(super::super::retirement::BegunRetirement {
                            restart: None,
                            stop: None,
                            sidecars: Vec::new(),
                        }));
                    }
                    DeployOp::AwaitRemoteWithdrawal { reply, .. } => {
                        let _ = reply.send(Ok(()));
                    }
                    other => panic!("unexpected op {}", other.name()),
                }
            }
        }
    };

    assert!(outcomes.iter().all(Result::is_ok), "{outcomes:?}");
    assert_eq!(asked, 4, "asked until green was routed: {order:?}");
    let first_retire = order
        .iter()
        .position(|name| *name == "begin_retire")
        .expect("blue was retired");
    let last_ask = order
        .iter()
        .rposition(|name| *name == "replacements_routed")
        .unwrap();
    assert!(
        last_ask < first_retire,
        "blue began retiring before green was routed: {order:?}"
    );
}

/// The wait is bounded. A leader that never commits green (lost quorum, a
/// node that can't report) costs the cut-over at most the patience, and
/// blue then retires as before rather than outliving the deploy.
#[tokio::test(start_paused = true)]
async fn the_wait_for_green_to_be_routed_gives_up_at_its_patience() {
    let (agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let (ops_tx, mut ops_rx) = mpsc::channel(64);
    let worker = worker_with(&agent, grill, ops_tx);
    let green = [(green_id(), GREEN_PORT)];
    let blue = [blue_id()];
    let started = tokio::time::Instant::now();
    let mut retiring_after = None;

    let cut_over = worker.cut_over(
        "web",
        "default",
        &green,
        &[],
        &blue,
        std::time::Duration::ZERO,
    );
    tokio::pin!(cut_over);
    let outcomes = loop {
        tokio::select! {
            outcomes = &mut cut_over => break outcomes.unwrap(),
            Some(op) = ops_rx.recv() => match op {
                DeployOp::ReplacementsRouted { reply, .. } => {
                    let _ = reply.send(false);
                }
                DeployOp::BeginRetire { reply, .. } => {
                    retiring_after.get_or_insert(started.elapsed());
                    let _ = reply.send(Ok(super::super::retirement::BegunRetirement {
                        restart: None,
                        stop: None,
                        sidecars: Vec::new(),
                    }));
                }
                DeployOp::AwaitRemoteWithdrawal { reply, .. } => {
                    let _ = reply.send(Ok(()));
                }
                other => panic!("unexpected op {}", other.name()),
            },
        }
    };

    assert!(outcomes.iter().all(Result::is_ok), "{outcomes:?}");
    let waited = retiring_after.expect("blue retired after the patience");
    assert!(
        waited + REPLACEMENT_ROUTING_RETRY >= REPLACEMENT_ROUTING_PATIENCE,
        "gave up before its patience: {waited:?}"
    );
    assert!(
        waited <= REPLACEMENT_ROUTING_PATIENCE,
        "waited past its patience: {waited:?}"
    );
}

/// #3451: green exits while blue waits for it to be routed, which can take
/// the whole patience. The wait ends at once and blue isn't touched.
#[tokio::test(start_paused = true)]
async fn the_wait_for_green_to_be_routed_ends_when_green_exits() {
    let (agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let (ops_tx, mut ops_rx) = mpsc::channel(64);
    let worker = worker_with(&agent, grill.clone(), ops_tx);
    let green = [(green_id(), GREEN_PORT)];
    let started = tokio::time::Instant::now();

    let blue = [blue_id()];
    let passed = [green_id()];
    let cut_over = worker.cut_over(
        "web",
        "default",
        &green,
        &passed,
        &blue,
        std::time::Duration::ZERO,
    );
    tokio::pin!(cut_over);
    let outcome = loop {
        tokio::select! {
            outcome = &mut cut_over => break outcome,
            Some(op) = ops_rx.recv() => match op {
                DeployOp::ReplacementsRouted { reply, .. } => {
                    grill.set_exit_code(&green_id(), Some(7));
                    grill.set_state(&green_id(), ContainerState::Stopped);
                    let _ = reply.send(false);
                }
                other => panic!("unexpected op {}", other.name()),
            },
        }
    };

    let why = outcome.unwrap_err();
    assert!(why.contains("exited with code 7"), "{why}");
    assert!(started.elapsed() < REPLACEMENT_ROUTING_PATIENCE / 2);
}

/// #2714, the second half: the catalogue counts a backend healthy only when
/// its node reports the instance `Running`, and a published replacement
/// reports `Running` only while it's `Starting` or `HealthWait` (#1353).
/// Rolling moves its replacement to `Starting` before it starts; blue-green
/// never did, so green stayed `Preparing`, every report called it unknown,
/// and no catalogue named it healthy until the switch had finished. The
/// cluster test saw both fleets unhealthy on the other nodes for about
/// four seconds. Mid-drain, with green published and blue still serving,
/// green must be `Starting`.
#[tokio::test]
async fn a_published_green_instance_is_starting_while_blue_drains() {
    let (agent, tx, shutdown, _grill) = test_agent_with_grill();
    let drains = agent.drains_handle();
    let mut service_maps = agent.service_map_watch();
    let mut agent = agent;
    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    fn bg_config() -> Config {
        Config::parse(&listening(
            r#"
                [app.web]
                image = "myapp:v1"
                port = 8080

                [app.web.deploy]
                strategy = "blue-green"
                health_timeout = "1s"
            "#,
        ))
        .unwrap()
    }

    expect_complete(&send_deploy(&tx, bg_config()).await);
    // Hold blue's drain open, so the switch pauses with green published.
    drains
        .start_drain(&crate::wrapper::draining::DrainCommand {
            app_name: "web".to_string(),
            instance_id: blue_id().0,
            timeout: std::time::Duration::from_secs(30),
        })
        .await;
    drains.increment_connections(&blue_id().0).await;
    let redeploy_tx = tx.clone();
    let redeploy = tokio::spawn(async move { send_deploy(&redeploy_tx, bg_config()).await });

    let green = green_id();
    // Hang guards: green's publish and the switch either happen or never do
    // (#2955).
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let published = service_maps
                .borrow_and_update()
                .resolve_by_name("web")
                .is_some_and(|entry| entry.backends.iter().any(|b| b.instance_id == green.0));
            if published {
                return;
            }
            service_maps.changed().await.unwrap();
        }
    })
    .await
    .expect("green was never published");

    let (response, result) = oneshot::channel();
    tx.send(AgentCommand::Status { response }).await.unwrap();
    let instances = result.await.unwrap();
    let state_of = |id: &InstanceId| {
        instances
            .iter()
            .find(|instance| instance.id == id.0)
            .map(|instance| instance.state.clone())
    };
    assert_eq!(
        state_of(&green).as_deref(),
        Some("starting"),
        "{instances:#?}"
    );

    drains.decrement_connections(&blue_id().0).await;
    let events = tokio::time::timeout(std::time::Duration::from_secs(30), redeploy)
        .await
        .expect("the switch finished")
        .unwrap();
    expect_complete(&events);
    shutdown.cancel();
    agent_handle.await.unwrap();
}

/// The leader's endpoint catalogue for `default/web` as the other nodes see
/// it, with the two roads in and out of it modelled (#2748).
///
/// A replacement gets in only through a state report, and a report lands
/// only while the deploy waits for one: every second `ReplacementsRouted`
/// ask, here. An old instance gets out at once, because its retirement asks
/// the leader to release it (`AwaitRemoteWithdrawal`, straight after
/// `BeginRetire`) and the leader's fence drops it in the same Raft entry.
/// That's the worst case for a rollout faster than the report interval,
/// which the in-process cluster can't show: it runs without durable
/// discovery and never fences.
#[derive(Debug, Default)]
struct FencingCatalogue {
    /// Instances the catalogue names healthy.
    healthy: std::collections::BTreeSet<String>,
    /// Replacements published on this node and not yet reported.
    published: std::collections::BTreeSet<String>,
    asks: u32,
    /// Old instances whose fence left the catalogue with no healthy backend.
    emptied_by: Vec<String>,
}

impl FencingCatalogue {
    fn serving(old: impl IntoIterator<Item = String>) -> Self {
        Self {
            healthy: old.into_iter().collect(),
            ..Self::default()
        }
    }

    fn routes(&mut self, replacements: &[(InstanceId, u16)]) -> bool {
        self.asks += 1;
        if self.asks.is_multiple_of(2) {
            self.healthy.append(&mut self.published);
        }
        replacements
            .iter()
            .all(|(id, _)| self.healthy.contains(&id.0))
    }

    fn fence(&mut self, old_id: &InstanceId) {
        if self.healthy.remove(&old_id.0) && self.healthy.is_empty() {
            self.emptied_by.push(old_id.0.clone());
        }
    }
}

/// Redeploy `config` as a rolling update on an agent that already runs the
/// previous one, with the agent answering every deploy op except the
/// catalogue's, which `catalogue` answers and changes.
async fn roll_against(
    agent: &mut BunAgent<MockGrill>,
    grill: MockGrill,
    config: Config,
    catalogue: &mut FencingCatalogue,
) -> Vec<ApplyEvent> {
    let (ops_tx, mut ops_rx) = mpsc::channel(64);
    let worker = worker_with(agent, grill, ops_tx);
    let (events_tx, mut events_rx) = mpsc::channel(256);
    let mut task = tokio::spawn(async move { worker.run_deploy(config, events_tx).await });
    loop {
        tokio::select! {
            Some(op) = ops_rx.recv() => match op {
                DeployOp::ReplacementsRouted { replacements, reply, .. } => {
                    let _ = reply.send(catalogue.routes(&replacements));
                }
                op => {
                    match &op {
                        DeployOp::PublishNewBackend { new_id, .. } => {
                            catalogue.published.insert(new_id.0.clone());
                        }
                        DeployOp::AwaitRemoteWithdrawal { old_id, .. } => {
                            catalogue.fence(old_id);
                        }
                        _ => {}
                    }
                    agent.handle_deploy_op(op).await;
                }
            },
            Some(outcome) = agent.identity_signing_tasks.join_next_with_id(),
                if !agent.identity_signing_tasks.is_empty() => {
                agent.finish_identity_provision(outcome).await;
            }
            result = &mut task => {
                result.unwrap();
                while let Ok(op) = ops_rx.try_recv() {
                    agent.handle_deploy_op(op).await;
                }
                break;
            }
        }
    }
    let mut events = Vec::new();
    while let Some(event) = events_rx.recv().await {
        events.push(event);
    }
    events
}

fn rolling_config(image: &str, replicas: u32) -> Config {
    Config::parse(&listening(&format!(
        "[app.web]\nimage = '{image}'\nport = 8080\nreplicas = {replicas}\n"
    )))
    .unwrap()
}

/// #2748: the one-replica rolling form of #2714. The replacement is
/// published and healthy on this node, then the only old instance retires.
/// Retiring it fences it out of the catalogue at once, while the
/// replacement gets in only with this node's next report, so without a
/// wait the other nodes' views held no healthy backend until that report
/// landed. The rollout must ask until the catalogue routes to the
/// replacement before it begins retiring the old instance.
#[tokio::test]
async fn a_one_replica_rollout_retires_the_old_instance_only_once_its_replacement_is_routed() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, rolling_config("web:v1", 1)).await);
    let mut catalogue = FencingCatalogue::serving([blue_id().0]);

    let events = roll_against(
        &mut agent,
        grill,
        rolling_config("web:v2", 1),
        &mut catalogue,
    )
    .await;

    expect_complete(&events);
    assert!(
        catalogue.emptied_by.is_empty(),
        "the catalogue lost its last healthy backend when {:?} retired: {catalogue:?}",
        catalogue.emptied_by
    );
    assert!(
        catalogue.healthy.contains(&green_id().0),
        "the replacement serves: {catalogue:?}"
    );
}

/// Two replicas on one node, as the soak pins them: the first old instance
/// retires while the second still serves, but the second is the last one
/// this node has, so it waits for both replacements to be routed.
#[tokio::test]
async fn a_rollout_pinned_to_one_node_keeps_a_routed_backend_as_its_last_old_instance_retires() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, rolling_config("web:v1", 2)).await);
    let mut catalogue =
        FencingCatalogue::serving(["default__web-0".into(), "default__web-1".into()]);

    let events = roll_against(
        &mut agent,
        grill,
        rolling_config("web:v2", 2),
        &mut catalogue,
    )
    .await;

    expect_complete(&events);
    assert!(
        catalogue.emptied_by.is_empty(),
        "the catalogue lost its last healthy backend when {:?} retired: {catalogue:?}",
        catalogue.emptied_by
    );
    assert_eq!(catalogue.healthy.len(), 2, "{catalogue:?}");
}
