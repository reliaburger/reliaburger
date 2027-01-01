//! Who owns an instance while its restart runs off the loop (#351, stage 2).
//!
//! A restart's kill, create and start run in tasks, so other work can now
//! interleave with them. These tests pin the rules that keep that safe: one
//! restart per instance at a time, a stop or retirement wins over a restart
//! in flight (and waits for the step already running before it signals the
//! runtime), and a state read from before a restart never touches the
//! replacement.

use super::commands::AgentCommand;
use super::loop_harness::{calls_of, crash, replicated};
use super::*;
use crate::bun::loop_meter::LoopBranch;
use crate::grill::mock::MockCall;

const WEB_0: &str = "default__web-0";

/// Runtime calls on `id` from `from` onwards, by operation name.
fn calls_on(grill: &MockGrill, id: &InstanceId, from: usize) -> Vec<String> {
    grill.calls()[from..]
        .iter()
        .filter(|(_, instance)| instance == id)
        .map(|(operation, _)| operation.clone())
        .collect()
}

/// Deploy one `web` replica, run the loop, crash the replica, and wait until
/// its restart is blocked inside `create`.
async fn restart_blocked_in_create() -> (
    mpsc::Sender<AgentCommand>,
    CancellationToken,
    MockGrill,
    tokio::task::JoinHandle<()>,
) {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 1)).await);
    grill.block_creates();
    let task = tokio::spawn(async move { agent.run().await });
    crash(&grill);
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        grill.wait_for_creates(1),
    )
    .await
    .expect("the crashed replica's restart never reached create");
    (tx, shutdown, grill, task)
}

/// Send a stop-like command and return its pending answer.
async fn send(
    tx: &mpsc::Sender<AgentCommand>,
    command: impl FnOnce(oneshot::Sender<Result<(), BunError>>) -> AgentCommand,
) -> oneshot::Receiver<Result<(), BunError>> {
    let (response, answer) = oneshot::channel();
    tx.send(command(response)).await.unwrap();
    answer
}

/// The core ordering rule: while the restart's create runs, a stop must not
/// signal the runtime (it could miss the container being created), and once
/// the create finishes the restart must not go on to start it.
async fn assert_stop_wins_over_restart(
    command: impl FnOnce(oneshot::Sender<Result<(), BunError>>) -> AgentCommand,
) {
    let (tx, shutdown, grill, task) = restart_blocked_in_create().await;
    let id = InstanceId(WEB_0.into());
    let before_stop = grill.calls().len();
    let mut answer = send(&tx, command).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        calls_on(&grill, &id, before_stop)
            .iter()
            .all(|operation| operation != "stop" && operation != "kill"),
        "the stop signalled the runtime while the restart was still creating"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(1), &mut answer)
            .await
            .is_err(),
        "the stop finished while the restart's create still held the runtime"
    );

    let released = grill.calls().len();
    grill.release_creates(1);
    tokio::time::timeout(std::time::Duration::from_secs(10), answer)
        .await
        .expect("the stop never finished after the create was released")
        .unwrap()
        .unwrap();
    let after = calls_on(&grill, &id, released);
    assert!(
        !after.iter().any(|operation| operation == "start"),
        "the restart started its replacement after the stop: {after:?}"
    );
    assert!(
        after
            .iter()
            .any(|operation| operation == "stop" || operation == "kill"),
        "the stop never signalled the created container: {after:?}"
    );
    stop_agent_task(shutdown, task).await;
}

#[tokio::test]
async fn a_stop_waits_for_a_restart_in_flight_and_then_wins() {
    assert_stop_wins_over_restart(|response| AgentCommand::Stop {
        app_name: "web".into(),
        namespace: "default".into(),
        response,
    })
    .await;
}

#[tokio::test]
async fn a_retirement_waits_for_a_restart_in_flight_and_then_wins() {
    assert_stop_wins_over_restart(|response| AgentCommand::Retire {
        app_name: "web".into(),
        namespace: "default".into(),
        response,
    })
    .await;
}

/// Ticks keep coming while a restart's kill is slow. None of them may start
/// a second restart of the same instance.
///
/// The kill is held at a barrier, and the stop confirmation outlasts any
/// wait here, so the test waits for ticks to happen, not for time to pass
/// (#2801): a retry after a confirmation timeout would be legitimate, and a
/// loaded host used to reach the old 2 s one before its second tick.
#[tokio::test]
async fn a_slow_restart_is_never_started_twice() {
    let (mut agent, _tx, shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 1)).await);
    agent.set_stop_confirmation_timeout(std::time::Duration::from_secs(300));
    let meter = agent.loop_meter();
    grill.block_kills();
    let kills_before = calls_of(&grill, "kill");
    let task = tokio::spawn(async move { agent.run().await });
    crash(&grill);
    tokio::time::timeout(std::time::Duration::from_secs(30), grill.wait_for_kills(1))
        .await
        .expect("the crashed replica's restart never reached its kill");
    let ticks = meter.finished_turns(LoopBranch::HealthTick);
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while meter.finished_turns(LoopBranch::HealthTick) < ticks + 2 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("no health tick ran while the kill was held");
    assert_eq!(
        calls_of(&grill, "kill") - kills_before,
        1,
        "a tick started another restart while the first was still killing"
    );
    grill.release_kills(1);
    stop_agent_task(shutdown, task).await;
}

/// A retirement takes the instance back from its restart: the restart's
/// late create result is dropped, and nothing more of it runs.
#[tokio::test]
async fn a_retired_restart_drops_its_late_result() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 1)).await);
    let id = InstanceId(WEB_0.into());
    crash(&grill);
    agent.check_apps().await;
    grill.block_creates();
    agent.begin_restart_launches().await;
    // The Clear step: let it finish and start the create.
    let clear = agent.restart_steps.join_next_with_id().await.unwrap();
    agent.finish_restart_step(clear).await;
    grill.wait_for_creates(1).await;

    let taken = agent
        .begin_instance_retirement(&id)
        .await
        .unwrap()
        .restart
        .expect("the retirement didn't take the instance from its restart");
    let settling =
        tokio::spawn(async move { taken.settle(std::time::Duration::from_secs(5)).await });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        !settling.is_finished(),
        "settling didn't wait for the create in flight"
    );
    grill.release_creates(1);
    settling.await.unwrap().unwrap();

    let before = grill.calls().len();
    agent.settle_restart_steps().await;
    assert!(agent.restarts.is_empty());
    assert!(
        calls_on(&grill, &id, before).is_empty(),
        "the cancelled restart kept going"
    );
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Stopping
    );
}

/// A sweep reads an instance's state, the instance restarts before the
/// result lands, and the result says "exited". It describes the old
/// container, so the replacement must be left alone.
#[tokio::test]
async fn a_state_read_from_before_a_restart_leaves_the_replacement_alone() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 1)).await);
    let id = InstanceId(WEB_0.into());
    let reads = agent.plan_state_reads(|_| true);
    assert_eq!(reads.len(), 1);
    crash(&grill);
    let sweep =
        state_sweep::sweep_states(grill.clone(), reads, state_sweep::UnfinishedReads::new()).await;
    assert!(matches!(
        sweep.observations[0].1,
        state_sweep::Observed::Exited(_)
    ));

    // Meanwhile the instance went through a restart and is Running again.
    let instance = agent.supervisor.get_instance_mut(&id).unwrap();
    instance.restart_count += 1;
    let restarts_before = instance.restart_count;
    agent.apply_state_sweep(Ok(sweep)).await;

    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.state, ContainerState::Running);
    assert_eq!(instance.restart_count, restarts_before);
    assert!(!instance.retry_pending);
}

/// The sweep reads in parallel, under one deadline: ten slow reads take
/// about two batches, not ten reads one after another, and a read that
/// hangs past the deadline comes back unknown instead of holding the sweep.
/// The clock is paused, so the bounds measure the sweep's waits, not the
/// host's load (#2801).
#[tokio::test(start_paused = true)]
async fn a_state_sweep_reads_in_parallel_under_one_deadline() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 10)).await);
    let reads = agent.plan_state_reads(|_| true);
    assert_eq!(reads.len(), 10);

    grill.set_call_delay(MockCall::State, Some(std::time::Duration::from_millis(200)));
    let started = tokio::time::Instant::now();
    let sweep = state_sweep::sweep_states(
        grill.clone(),
        reads.clone(),
        state_sweep::UnfinishedReads::new(),
    )
    .await;
    assert!(started.elapsed() < std::time::Duration::from_millis(900));
    assert!(
        sweep
            .observations
            .iter()
            .all(|(_, observed)| *observed == state_sweep::Observed::Alive)
    );

    grill.set_call_delay(MockCall::State, Some(std::time::Duration::from_secs(30)));
    let started = tokio::time::Instant::now();
    let sweep =
        state_sweep::sweep_states(grill.clone(), reads, state_sweep::UnfinishedReads::new()).await;
    assert!(started.elapsed() < state_sweep::STATE_SWEEP_DEADLINE * 2);
    assert!(
        sweep
            .observations
            .iter()
            .all(|(_, observed)| *observed == state_sweep::Observed::Unknown)
    );
}

/// Past its deadline a sweep starts no more reads (#2457). It used to
/// spawn every read still queued, each timing out at once, so a slow node
/// got one runtime call per instance in one burst.
#[tokio::test]
async fn a_state_sweep_starts_no_more_than_its_limit_after_the_deadline() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 40)).await);
    let reads = agent.plan_state_reads(|_| true);
    assert_eq!(reads.len(), 40);
    grill.set_call_delay(MockCall::State, Some(std::time::Duration::from_secs(30)));
    let before = grill.calls().len();

    let sweep =
        state_sweep::sweep_states(grill.clone(), reads, state_sweep::UnfinishedReads::new()).await;
    // Let any read spawned at the deadline reach the runtime.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let started = grill.calls()[before..]
        .iter()
        .filter(|(operation, _)| operation == "state")
        .count();
    sweep.unfinished.abort_all();
    assert!(
        started <= state_sweep::STATE_READ_CONCURRENCY,
        "{started} reads started"
    );
}

/// When reads are slow, the instances one sweep had no time for go first in
/// the next, so the tail of a long plan isn't starved sweep after sweep.
#[tokio::test]
async fn every_instance_is_read_within_a_few_slow_sweeps() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 40)).await);
    let reads = agent.plan_state_reads(|_| true);
    grill.set_call_delay(MockCall::State, Some(std::time::Duration::from_millis(400)));

    let mut seen = std::collections::HashSet::new();
    let mut unfinished = state_sweep::UnfinishedReads::new();
    for _ in 0..5 {
        let sweep = state_sweep::sweep_states(grill.clone(), reads.clone(), unfinished).await;
        for (read, observed) in &sweep.observations {
            if *observed == state_sweep::Observed::Alive {
                seen.insert(read.id.clone());
            }
        }
        unfinished = sweep.unfinished;
    }
    unfinished.abort_all();
    assert_eq!(
        seen.len(),
        40,
        "only {} instances were ever read",
        seen.len()
    );
}

/// A read that outlasts the sweep's deadline isn't abandoned and asked
/// again (#2085). On runc an abandoned read kept running and held the
/// instance's lifecycle lock, so each later sweep's read queued behind it
/// and missed its own deadline too: a crash on a runtime answering in more
/// than a second was never seen. The next sweep collects the same read.
#[tokio::test]
async fn a_state_read_slower_than_the_sweep_deadline_is_collected_by_the_next_sweep() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("web", 1)).await);
    let id = InstanceId(WEB_0.into());
    crash(&grill);
    grill.set_call_delay(
        MockCall::State,
        Some(state_sweep::STATE_SWEEP_DEADLINE * 3 / 2),
    );
    let before = grill.calls().len();

    // The exit is seen within three sweeps; after it, there's nothing
    // left to read until the restart runs.
    for _ in 0..3 {
        agent.begin_state_sweep();
        let Some(sweep) = agent.state_sweeps.join_next().await else {
            break;
        };
        agent.apply_state_sweep(sweep).await;
    }

    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().restart_count,
        1,
        "the crash behind a slow runtime was never seen"
    );
    let reads = calls_on(&grill, &id, before)
        .iter()
        .filter(|call| *call == "state")
        .count();
    assert_eq!(reads, 1, "each sweep asked again instead of collecting");
}

/// The rule each recorded event names, in order.
fn recorded_rules(events: &crate::bun::events::EventStore) -> Vec<String> {
    events
        .recent(100, None, None)
        .iter()
        .filter_map(|event| crate::bun::decisions::rule_of(&event.details).map(String::from))
        .collect()
}

/// A health-checked app whose process exits before its first healthy
/// probe is restarted at once, and the restart is recorded. The state
/// sweep used to read only Running instances, so the exit went unseen: the
/// instance sat in HealthWait for 60 refused probes, then went Failed with
/// no restart and no event.
#[tokio::test]
async fn an_exit_before_the_first_healthy_probe_restarts_and_is_recorded() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let events = Arc::new(tokio::sync::RwLock::new(
        crate::bun::events::EventStore::new(),
    ));
    agent.set_event_store(Arc::clone(&events));
    let (deploy_events, _receiver) = mpsc::channel(64);
    agent.deploy(config_with_health(), &deploy_events).await;
    let id = InstanceId(WEB_0.into());
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::HealthWait
    );

    crash(&grill);
    agent.check_apps().await;
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.restart_count, 1, "the exit went unseen");
    assert_eq!(
        recorded_rules(&*events.read().await),
        vec!["restart.process_exited".to_string()]
    );

    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::HealthWait,
        "the replacement waits for its own first healthy probe"
    );
    agent.stop_app("web", "default").await.unwrap();
}

/// A process that stays up but never passes its startup probe (a wrong
/// path or port) is stopped when the startup grace runs out, then marked
/// Failed, not restarted, and the decision is recorded. It used to be
/// marked Failed with its process still running, which a snapshot restore
/// takes as stopped.
#[tokio::test]
async fn a_never_healthy_instance_is_stopped_before_it_is_failed() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let events = Arc::new(tokio::sync::RwLock::new(
        crate::bun::events::EventStore::new(),
    ));
    agent.set_event_store(Arc::clone(&events));
    let (deploy_events, _receiver) = mpsc::channel(64);
    agent.deploy(config_with_health(), &deploy_events).await;
    let id = InstanceId(WEB_0.into());
    let created_at = agent.supervisor.get_instance(&id).unwrap().created_at;

    for _ in 0..3 {
        agent
            .complete_health_probe(
                id.clone(),
                created_at,
                Ok(crate::bun::health::HealthStatus::ConnectionRefused),
            )
            .await;
    }
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::HealthWait,
        "failures inside the startup window change nothing"
    );
    super::age_startup_window(&mut agent, &id);
    agent
        .complete_health_probe(
            id.clone(),
            created_at,
            Ok(crate::bun::health::HealthStatus::ConnectionRefused),
        )
        .await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Stopping
    );
    assert_eq!(
        recorded_rules(&*events.read().await),
        vec!["restart.never_healthy".to_string()]
    );

    let before = grill.calls().len();
    agent.drive_pending_restarts_to_completion().await;
    assert!(
        calls_on(&grill, &id, before).contains(&"kill".to_string()),
        "the never-healthy process was left running"
    );
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.state, ContainerState::Failed);
    assert_eq!(
        instance.restart_count, 0,
        "a never-healthy instance restarted"
    );
    assert!(!instance.retry_pending);

    // Later ticks leave it alone.
    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Failed
    );
    assert_eq!(recorded_rules(&*events.read().await).len(), 1);
}

/// #2756: a replica whose workload identity the leader couldn't sign (the
/// leader was restarting in an upgrade walk) runs an app that waits for its
/// certificate before it serves its health check. When the startup grace
/// runs out it is stopped and restarted under its restart policy, not
/// marked Failed: the identity, not the probe, is what's missing. It used
/// to go Failed with 0 restarts, and nothing revisited it, so its app ran
/// one replica short for good.
#[tokio::test]
async fn a_replica_never_healthy_without_its_identity_is_restarted_not_failed() {
    // The leader hangs up on every CSR.
    let mut agent = super::follower_agent(false).await;
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    let grill = agent.supervisor.grill().clone();
    let events = Arc::new(tokio::sync::RwLock::new(
        crate::bun::events::EventStore::new(),
    ));
    agent.set_event_store(Arc::clone(&events));
    expect_complete(&drain_deploy(&mut agent, super::config_with_health()).await);
    while let Some(outcome) = agent.identity_signing_tasks.join_next_with_id().await {
        agent.finish_identity_provision(outcome).await;
    }
    let id = InstanceId(WEB_0.into());
    let created_at = agent.supervisor.get_instance(&id).unwrap().created_at;
    assert!(
        agent
            .supervisor
            .get_instance(&id)
            .unwrap()
            .identity
            .is_none()
    );

    for _ in 0..3 {
        agent
            .complete_health_probe(
                id.clone(),
                created_at,
                Ok(crate::bun::health::HealthStatus::ConnectionRefused),
            )
            .await;
    }
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::HealthWait,
        "failures inside the startup window change nothing"
    );
    super::age_startup_window(&mut agent, &id);
    agent
        .complete_health_probe(
            id.clone(),
            created_at,
            Ok(crate::bun::health::HealthStatus::ConnectionRefused),
        )
        .await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Stopping
    );

    let before = grill.calls().len();
    agent.drive_pending_restarts_to_completion().await;
    assert!(
        calls_on(&grill, &id, before).contains(&"kill".to_string()),
        "the never-healthy process was left running"
    );
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_ne!(
        instance.state,
        ContainerState::Failed,
        "a replica without its identity was given up"
    );
    assert_eq!(instance.restart_count, 1, "the replica wasn't restarted");
    assert_eq!(
        recorded_rules(&*events.read().await),
        vec!["restart.identity_missing".to_string()]
    );
    // The probe evidence tells a signer outage from a wrong probe.
    let recorded = events.read().await.recent(1, None, None);
    let details = &recorded[0].details;
    assert_eq!(details["consecutive_failures"], "4");
    assert!(details["probe"].contains("/healthz"), "{details:?}");
    assert!(details.contains_key("interval_seconds"), "{details:?}");
    assert_eq!(details["attempt"], "1");
    assert_eq!(
        instance.state,
        ContainerState::HealthWait,
        "the restarted replica waits for its own first healthy probe"
    );

    // The leader is back. In the rehearsal only a Bun restart cleared the
    // Failed replica; here the same agent recovers it: the retry tick asks
    // for the identity while the replica waits, the leader signs, and the
    // app's first healthy probe makes it Running.
    agent.identity_retry_ticks = IDENTITY_RETRY_TICKS - 1;
    agent.check_identity_rotation(None);
    assert_eq!(
        agent.identity_signings.len(),
        1,
        "the restarted replica's identity wasn't retried"
    );
    agent.abandon_identity_signings();
    land_signed_identity(&mut agent, volumes.path(), &id).await;
    assert!(
        agent
            .supervisor
            .get_instance(&id)
            .unwrap()
            .identity
            .is_some()
    );

    let created_at = agent.supervisor.get_instance(&id).unwrap().created_at;
    for _ in 0..10 {
        if agent.supervisor.get_instance(&id).unwrap().state != ContainerState::HealthWait {
            break;
        }
        agent
            .complete_health_probe(
                id.clone(),
                created_at,
                Ok(crate::bun::health::HealthStatus::Healthy),
            )
            .await;
    }
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Running,
        "the replica didn't recover without a Bun restart"
    );
}

/// A replica that had its identity and still never passed its startup
/// probe is failed as before: its probe, not the signer, is at fault.
#[tokio::test]
async fn a_replica_never_healthy_with_its_identity_is_still_failed() {
    let mut agent = super::follower_agent(false).await;
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    expect_complete(&drain_deploy(&mut agent, super::config_with_health()).await);
    while let Some(outcome) = agent.identity_signing_tasks.join_next_with_id().await {
        agent.finish_identity_provision(outcome).await;
    }
    let id = InstanceId(WEB_0.into());
    let identity = super::write_test_identity(volumes.path(), &id.0);
    agent.supervisor.get_instance_mut(&id).unwrap().identity = Some(identity);
    let created_at = agent.supervisor.get_instance(&id).unwrap().created_at;

    super::age_startup_window(&mut agent, &id);
    while agent.supervisor.get_instance(&id).unwrap().state == ContainerState::HealthWait {
        agent
            .complete_health_probe(
                id.clone(),
                created_at,
                Ok(crate::bun::health::HealthStatus::ConnectionRefused),
            )
            .await;
    }
    agent.drive_pending_restarts_to_completion().await;
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.state, ContainerState::Failed);
    assert_eq!(instance.restart_count, 0);
}

/// Have the leader's signature for `id`'s identity land, as a signing task
/// that finished, and write it to the instance's mount.
async fn land_signed_identity(
    agent: &mut BunAgent<MockGrill>,
    volumes: &std::path::Path,
    id: &InstanceId,
) {
    let issued = super::write_test_identity(volumes, "scratch");
    let result = super::identity_signing::SignedIdentity::for_test(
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
        .spawn(async move { result })
        .id();
    agent.identity_signings.insert(
        task,
        super::identity_signing::IdentitySigning::for_test(id.clone()),
    );
    while let Some(outcome) = agent.identity_signing_tasks.join_next_with_id().await {
        agent.finish_identity_provision(outcome).await;
    }
}

/// Feed `count` probe results of `status` to `id`.
async fn probe(
    agent: &mut BunAgent<MockGrill>,
    id: &InstanceId,
    status: crate::bun::health::HealthStatus,
    count: u32,
) {
    let created_at = agent.supervisor.get_instance(id).unwrap().created_at;
    for _ in 0..count {
        agent
            .complete_health_probe(id.clone(), created_at, Ok(status))
            .await;
    }
}

/// #2756 review: the identity lands just before the startup grace runs
/// out (the leader came back late), and the app needs a few more seconds
/// to open its health port, so the next probes are still refused. The
/// instance has its identity by then, so it used to count those probes
/// against the old grace and go Failed, the end state #2756 was about. An
/// identity that first lands on an instance still waiting for its first
/// healthy probe gives it a fresh grace.
#[tokio::test]
async fn an_identity_landing_late_in_the_grace_gives_a_fresh_grace() {
    use crate::bun::health::HealthStatus;
    let mut agent = super::follower_agent(false).await;
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    expect_complete(&drain_deploy(&mut agent, super::config_with_health()).await);
    while let Some(outcome) = agent.identity_signing_tasks.join_next_with_id().await {
        agent.finish_identity_provision(outcome).await;
    }
    let id = InstanceId(WEB_0.into());
    probe(&mut agent, &id, HealthStatus::ConnectionRefused, 3).await;
    // The leader comes back as the startup window runs out.
    super::age_startup_window(&mut agent, &id);
    land_signed_identity(&mut agent, volumes.path(), &id).await;
    assert!(
        agent
            .supervisor
            .get_instance(&id)
            .unwrap()
            .identity
            .is_some()
    );

    // The app is still opening its port.
    probe(&mut agent, &id, HealthStatus::ConnectionRefused, 3).await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::HealthWait,
        "a late identity's first refused probes used up the old grace"
    );

    probe(&mut agent, &id, HealthStatus::Healthy, 3).await;
    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Running,
        "the replica whose identity landed late was given up"
    );
}
