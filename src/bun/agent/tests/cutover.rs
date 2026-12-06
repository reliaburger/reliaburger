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
    let cut_over = worker.cut_over("web", "default", &green, &blue, std::time::Duration::ZERO);
    tokio::pin!(cut_over);
    let outcomes = loop {
        tokio::select! {
            outcomes = &mut cut_over => break outcomes,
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

    let cut_over = worker.cut_over("web", "default", &green, &blue, std::time::Duration::ZERO);
    tokio::pin!(cut_over);
    let outcomes = loop {
        tokio::select! {
            outcomes = &mut cut_over => break outcomes,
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
