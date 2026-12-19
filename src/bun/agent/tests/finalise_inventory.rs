//! A rollout's finalisation on a node whose runtime inventory is slow
//! (#2710).
//!
//! The 0.4.0 integration soak rolled a blue-green app back on a node that
//! had just rebooted. Every finalise turn spent its budget before it read
//! the runtime inventory, so the read timed out, the old instance's
//! retirement was refused, and the whole rollout failed. The orchestrator
//! retried it, and each retry started another green fleet over the retained
//! one. A timed-out read now defers the old instance's retirement, as an
//! unanswered leader does, and the rollout completes.

use super::*;

/// A clustered agent running `web` (one replica, a host port) whose runtime
/// inventory lists the instance's launch, and whose leader confirms every
/// release at once.
struct SlowInventory {
    agent: BunAgent<MockGrill>,
    grill: MockGrill,
    allocator: PortAllocator,
    old: InstanceId,
    old_port: u16,
    leader: tokio::task::JoinHandle<()>,
    _root: tempfile::TempDir,
}

async fn slow_inventory_agent() -> SlowInventory {
    let grill = MockGrill::new();
    grill.set_pid(std::process::id());
    let allocator = PortAllocator::new(30000, 30010);
    let (_, receiver) = mpsc::channel(8);
    let mut agent = BunAgent::new(
        grill.clone(),
        allocator.clone(),
        receiver,
        CancellationToken::new(),
    );
    let root = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(root.path().join("volumes"));
    agent.set_records_dir(root.path().join("records"));
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let old = InstanceId("default__web-0".into());
    let original = agent.supervisor.get_instance(&old).unwrap();
    let old_port = original.host_port.unwrap();
    let execution = crate::grill::RuntimeExecution {
        instance_id: old.clone(),
        generation: crate::grill::RuntimeGeneration::process("original"),
    };
    grill
        .set_launch_inventory(vec![crate::grill::RuntimeLaunch {
            instance_id: old.clone(),
            generation: execution.generation.clone(),
            spec: original.oci_spec.clone().unwrap(),
            network_reference: None,
        }])
        .await;
    let (mut clustered, _, _) = test_cluster_fault_agent().await;
    agent.cluster = clustered.cluster.take();
    let confirmation = serde_json::json!({"node_id": "test", "execution": execution}).to_string();
    let (client, leader) =
        crate::cluster::producer::test_fixture(axum::http::StatusCode::OK, confirmation).await;
    agent.set_producer_release_client(client);
    SlowInventory {
        agent,
        grill,
        allocator,
        old,
        old_port,
        leader,
        _root: root,
    }
}

/// Longer than the loop's inventory patience
/// ([`LOOP_RUNTIME_INVENTORY_TIMEOUT`]), so a read on the loop times out,
/// but well inside the deploy worker's own, so the worker's reads answer.
const SLOW_INVENTORY: std::time::Duration = std::time::Duration::from_millis(1500);

fn replacement(strategy: &str) -> Config {
    Config::parse(&listening(&format!(
        "[app.web]\nimage = 'web:v2'\nport = 8080\n[app.web.deploy]\nstrategy = '{strategy}'\n"
    )))
    .unwrap()
}

fn creates(grill: &MockGrill) -> usize {
    grill
        .calls()
        .iter()
        .filter(|(call, _)| call == "create")
        .count()
}

/// The instances the agent owns for `web`, and how many containers the
/// runtime was asked to create since `before` creates.
fn owned_and_created(fixture: &SlowInventory, before: usize) -> (Vec<InstanceId>, usize) {
    let owned = fixture
        .agent
        .supervisor
        .list_instances()
        .iter()
        .filter(|instance| instance.app_name == "web")
        .map(|instance| instance.id.clone())
        .collect();
    (owned, creates(&fixture.grill) - before)
}

#[tokio::test]
async fn a_rollout_completes_when_the_runtime_inventory_answers_late() {
    for strategy in ["rolling", "blue-green"] {
        let mut fixture = slow_inventory_agent().await;
        let before = creates(&fixture.grill);
        fixture.grill.set_inventory_delay(Some(SLOW_INVENTORY));

        let events = drain_deploy(&mut fixture.agent, replacement(strategy)).await;
        expect_complete(&events);

        // The old instance stopped and left routing, but its address is kept
        // until the inventory proves which launch held it.
        let old = fixture.old.clone();
        assert!(
            fixture.agent.deferred_retirements.contains(&old),
            "{strategy}: the old instance's retirement wasn't deferred"
        );
        assert_eq!(
            fixture.agent.supervisor.get_instance(&old).unwrap().state,
            ContainerState::Stopped,
            "{strategy}"
        );
        assert!(
            fixture.allocator.is_allocated(fixture.old_port).await,
            "{strategy}: released before the inventory answered"
        );

        // A second tick that times out again changes nothing.
        fixture.agent.drive_deferred_retirements().await;
        assert!(fixture.agent.deferred_retirements.contains(&old));

        // The inventory answers; the next tick releases the old instance.
        fixture.grill.set_inventory_delay(None);
        fixture.agent.drive_deferred_retirements().await;
        assert!(fixture.agent.deferred_retirements.is_empty(), "{strategy}");
        assert!(!fixture.allocator.is_allocated(fixture.old_port).await);

        // One replacement, started once, is all that runs.
        let (owned, created) = owned_and_created(&fixture, before);
        assert_eq!(created, 1, "{strategy}: replacements started: {created}");
        assert_eq!(owned.len(), 1, "{strategy}: {owned:?}");
        assert_ne!(owned[0], old, "{strategy}");
        assert_eq!(
            fixture
                .agent
                .supervisor
                .get_instance(&owned[0])
                .unwrap()
                .state,
            ContainerState::Running,
            "{strategy}"
        );
        fixture.leader.abort();
    }
}

#[tokio::test]
async fn a_rollout_completes_and_keeps_owning_the_old_instance_while_the_inventory_never_answers() {
    for strategy in ["rolling", "blue-green"] {
        let mut fixture = slow_inventory_agent().await;
        let before = creates(&fixture.grill);
        fixture.grill.set_inventory_delay(Some(SLOW_INVENTORY));

        // Bounded: the rollout doesn't wait for the inventory at all.
        let events = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            drain_deploy(&mut fixture.agent, replacement(strategy)),
        )
        .await
        .unwrap_or_else(|_| panic!("{strategy}: the rollout waited on the inventory"));
        expect_complete(&events);
        for _ in 0..2 {
            fixture.agent.drive_deferred_retirements().await;
        }

        // Nothing the runtime holds is unowned: the replacement runs, and
        // the old instance stays owned, stopped and withdrawn, keeping its
        // address until a read proves which launch held it.
        let old = fixture.old.clone();
        let (owned, created) = owned_and_created(&fixture, before);
        assert_eq!(created, 1, "{strategy}: replacements started: {created}");
        assert_eq!(owned.len(), 2, "{strategy}: {owned:?}");
        assert!(owned.contains(&old), "{strategy}");
        assert!(fixture.agent.deferred_retirements.contains(&old));
        assert_eq!(
            fixture.agent.supervisor.get_instance(&old).unwrap().state,
            ContainerState::Stopped,
            "{strategy}"
        );
        assert!(fixture.allocator.is_allocated(fixture.old_port).await);

        // A later rollout doesn't count the old instance as one to replace.
        let (reply, existing) = oneshot::channel();
        fixture
            .agent
            .handle_deploy_op(DeployOp::ListExistingOwned {
                app_name: "web".into(),
                namespace: "default".into(),
                reply,
            })
            .await;
        let existing = existing.await.unwrap();
        assert!(!existing.contains(&old), "{strategy}: {existing:?}");
        assert_eq!(existing.len(), 1, "{strategy}: {existing:?}");
        fixture.leader.abort();
    }
}

#[tokio::test]
async fn a_rollout_with_a_prompt_inventory_retires_the_old_instance_at_once() {
    for strategy in ["rolling", "blue-green"] {
        let mut fixture = slow_inventory_agent().await;
        let before = creates(&fixture.grill);

        expect_complete(&drain_deploy(&mut fixture.agent, replacement(strategy)).await);

        let old = fixture.old.clone();
        assert!(fixture.agent.deferred_retirements.is_empty(), "{strategy}");
        assert!(fixture.agent.supervisor.get_instance(&old).is_none());
        assert!(!fixture.allocator.is_allocated(fixture.old_port).await);
        let (owned, created) = owned_and_created(&fixture, before);
        assert_eq!(created, 1, "{strategy}");
        assert_eq!(owned.len(), 1, "{strategy}: {owned:?}");
        fixture.leader.abort();
    }
}

/// The read itself: a timeout is a pending release, not a refusal, so every
/// caller that waits for the leader waits for the inventory too.
#[tokio::test]
async fn a_timed_out_inventory_read_leaves_the_release_pending() {
    let mut fixture = slow_inventory_agent().await;
    fixture.grill.set_inventory_delay(Some(SLOW_INVENTORY));
    let old = fixture.old.clone();
    let outcome = fixture.agent.confirm_producer_release(&old).await;
    assert!(
        matches!(outcome, Err(BunError::ProducerReleasePending { ref instance_id, .. }) if *instance_id == old),
        "{outcome:?}"
    );
    fixture.leader.abort();
}
