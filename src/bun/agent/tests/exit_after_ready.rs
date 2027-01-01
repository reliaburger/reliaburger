//! A replacement that exits after its health check passed, before its
//! rollout has finished (#3451): nothing supervises it until then, so the
//! rollout notices, retires no further old instance and rolls back.

use super::commands::ApplyEvent;
use super::*;
use std::time::Duration;

fn old(ordinal: u32) -> InstanceId {
    InstanceId(format!("default__web-{ordinal}"))
}

fn new(ordinal: u32) -> InstanceId {
    crate::grill::InstanceIdentity::canary("default", "web", 1, ordinal).instance_id()
}

/// Version `version` of an app that's ready as soon as it runs.
fn web(version: u32, replicas: u32, deploy: &str) -> Config {
    Config::parse(&format!(
        "[app.web]\nimage = 'web:v{version}'\nreplicas = {replicas}\n\
         [app.web.deploy]\nhealth_timeout = '20s'\n{deploy}\n"
    ))
    .unwrap()
}

/// A running agent on the mock runtime, with version 1 ready on it.
struct Node {
    tx: mpsc::Sender<AgentCommand>,
    grill: MockGrill,
    drains: crate::wrapper::draining::SharedDrains,
    service_maps: watch::Receiver<crate::onion::service_map::ServiceMap>,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl Node {
    async fn serving(first: Config) -> Self {
        let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
        let drains = agent.drains_handle();
        let service_maps = agent.service_map_watch();
        let task = tokio::spawn(async move { agent.run().await });
        expect_complete(&send_deploy(&tx, first).await);
        await_ready(&tx).await;
        Self {
            tx,
            grill,
            drains,
            service_maps,
            shutdown,
            task,
        }
    }

    /// Make `id`'s process exit with 7, `after` the runtime's been asked to
    /// `call` `on`.
    fn exits_after(&self, id: InstanceId, call: &'static str, on: InstanceId, after: Duration) {
        let grill = self.grill.clone();
        tokio::spawn(async move {
            while !grill
                .calls()
                .iter()
                .any(|(name, whom)| name == call && *whom == on)
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::sleep(after).await;
            grill.set_exit_code(&id, Some(7));
            grill.set_state(&id, ContainerState::Stopped);
        });
    }

    fn stopped(&self, id: &InstanceId) -> bool {
        self.grill
            .calls()
            .iter()
            .any(|(name, whom)| name == "stop" && whom == id)
    }

    /// Deploy `next` and return its errors and how long it took.
    async fn deploy(&self, next: Config) -> (Vec<String>, Duration) {
        let started = std::time::Instant::now();
        let events = tokio::time::timeout(Duration::from_secs(60), send_deploy(&self.tx, next))
            .await
            .expect("the deploy never ended");
        (errors(&events), started.elapsed())
    }

    async fn instances(&self) -> Vec<String> {
        let (response, statuses) = oneshot::channel();
        self.tx
            .send(AgentCommand::Status { response })
            .await
            .unwrap();
        let statuses = statuses.await.unwrap();
        statuses.into_iter().map(|one| one.id).collect()
    }

    /// Wait until `id` has been started `times` times.
    async fn await_starts(&self, id: &InstanceId, times: usize) {
        let starts = || {
            let calls = self.grill.calls();
            let of_id = calls
                .iter()
                .filter(|(name, whom)| name == "start" && whom == id);
            of_id.count()
        };
        tokio::time::timeout(Duration::from_secs(20), async {
            while starts() < times {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("nothing started it");
    }

    /// The old version is back at `replicas`, all ready, and nothing of the
    /// new one is left.
    async fn assert_back(&self, replicas: usize, case: &str) {
        await_ready(&self.tx).await;
        let ids = self.instances().await;
        assert_eq!(ids.len(), replicas, "{case}: {ids:?}");
        assert!(!ids.iter().any(|id| id.contains("-g1-")), "{case}: {ids:?}");
    }

    async fn end(self) {
        self.shutdown.cancel();
        self.task.await.unwrap();
    }
}

fn errors(events: &[ApplyEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            ApplyEvent::Error { message, .. } => Some(message.clone()),
            _ => None,
        })
        .collect()
}

fn assert_exit_rolled_back(errors: &[String], id: &InstanceId, case: &str) {
    assert!(
        errors
            .first()
            .is_some_and(|why| why.contains(&format!("{id} exited with code 7"))),
        "{case}: {errors:?}"
    );
    assert!(
        errors.last().is_some_and(|why| why.contains("rolled back")),
        "{case}: {errors:?}"
    );
}

/// The issue's case: the first replacement dies while the second is still
/// starting. The rollout doesn't wait for the second, and doesn't retire the
/// old instance that still serves. The one it had retired comes back.
async fn an_exit_while_a_later_replacement_starts_rolls_back(strategy: &str) {
    let node = Node::serving(web(1, 2, "")).await;
    node.grill.set_state(&new(1), ContainerState::Pending);
    node.exits_after(new(0), "start", new(1), Duration::from_millis(300));

    let (errors, took) = node
        .deploy(web(2, 2, &format!("strategy = '{strategy}'")))
        .await;

    assert_exit_rolled_back(&errors, &new(0), strategy);
    assert!(took < Duration::from_secs(10), "{strategy}: {took:?}");
    assert!(!node.stopped(&old(1)), "{strategy}: it retired another");
    node.assert_back(2, strategy).await;
    node.end().await;
}

#[tokio::test]
async fn an_exit_while_a_later_replacement_starts_rolls_back_when_rolling() {
    an_exit_while_a_later_replacement_starts_rolls_back("rolling").await;
}

#[tokio::test]
async fn an_exit_while_a_later_replacement_starts_rolls_back_when_blue_green() {
    an_exit_while_a_later_replacement_starts_rolls_back("blue-green").await;
}

/// With both replacements up first, the first dies while the first old
/// instance stops. The second old instance keeps serving.
#[tokio::test]
async fn an_exit_before_the_next_retirement_keeps_the_next_old_instance() {
    let node = Node::serving(web(1, 2, "")).await;
    node.grill.set_call_delay(
        crate::grill::mock::MockCall::Stop,
        Some(Duration::from_millis(400)),
    );
    node.exits_after(new(0), "stop", old(0), Duration::ZERO);

    let (errors, _) = node.deploy(web(2, 2, "max_surge = 2")).await;

    assert_exit_rolled_back(&errors, &new(0), "surge 2");
    assert!(!node.stopped(&old(1)), "it retired another");
    node.assert_back(2, "surge 2").await;
    node.end().await;
}

/// Every replacement dies a moment after it's ready: one exit costs at most
/// one old instance, and the app ends at its full count on the old version.
#[tokio::test]
async fn when_every_replacement_exits_the_old_version_keeps_its_count() {
    let node = Node::serving(web(1, 3, "")).await;
    node.grill.set_call_delay(
        crate::grill::mock::MockCall::Stop,
        Some(Duration::from_millis(200)),
    );
    for ordinal in 0..3 {
        node.exits_after(
            new(ordinal),
            "start",
            new(ordinal),
            Duration::from_millis(150),
        );
    }

    let (errors, _) = node.deploy(web(2, 3, "")).await;

    assert_exit_rolled_back(&errors, &new(0), "every one exits");
    let retired = (0..3)
        .filter(|ordinal| node.stopped(&old(*ordinal)))
        .count();
    assert!(retired <= 1, "{retired} old instances went for one exit");
    node.assert_back(3, "every one exits").await;
    node.end().await;
}

/// The known limit: one replica, and its replacement dies while the old
/// instance drains. That retirement finishes, then the old version starts
/// again and is routed to, and the deploy is reported as failed.
async fn an_exit_during_the_last_drain_brings_the_old_version_back(strategy: &str) {
    let serving = |version: u32| {
        Config::parse(&listening(&format!(
            "[app.web]\nimage = 'web:v{version}'\nport = 8080\n\
             [app.web.deploy]\nstrategy = '{strategy}'\nhealth_timeout = '20s'\n"
        )))
        .unwrap()
    };
    let node = Node::serving(serving(1)).await;
    // A client holds the old instance's drain open.
    let client = old(0).0;
    node.drains
        .start_drain(&crate::wrapper::draining::DrainCommand {
            app_name: "web".to_string(),
            instance_id: client.clone(),
            timeout: Duration::from_secs(30),
        })
        .await;
    node.drains.increment_connections(&client).await;
    let (grill, drains) = (node.grill.clone(), node.drains.clone());
    let mut maps = node.service_maps.clone();
    let only_new = move |map: &crate::onion::service_map::ServiceMap| {
        map.resolve_by_name("web").is_some_and(|entry| {
            entry.backends.len() == 1 && entry.backends[0].instance_id == new(0).0
        })
    };
    let dying = tokio::spawn(async move {
        maps.wait_for(only_new).await.unwrap();
        grill.set_exit_code(&new(0), Some(7));
        grill.set_state(&new(0), ContainerState::Stopped);
        tokio::time::sleep(Duration::from_millis(300)).await;
        drains.decrement_connections(&client).await;
    });

    let (errors, _) = node.deploy(serving(2)).await;

    dying.await.unwrap();
    assert_exit_rolled_back(&errors, &new(0), strategy);
    node.assert_back(1, strategy).await;
    let map = node.service_maps.borrow().clone();
    let routed = &map.resolve_by_name("web").unwrap().backends;
    assert_eq!(routed.len(), 1, "{strategy}: {routed:?}");
    assert!(
        routed[0].healthy && !routed[0].instance_id.contains("-g1-"),
        "{strategy}: {routed:?}"
    );
    node.end().await;
}

#[tokio::test]
async fn an_exit_during_the_last_drain_brings_the_old_version_back_when_rolling() {
    an_exit_during_the_last_drain_brings_the_old_version_back("rolling").await;
}

#[tokio::test]
async fn an_exit_during_the_last_drain_brings_the_old_version_back_when_blue_green() {
    an_exit_during_the_last_drain_brings_the_old_version_back("blue-green").await;
}

/// A runtime that can't say whether a replacement still runs hasn't said
/// that it exited.
#[tokio::test]
async fn an_unanswered_runtime_isnt_an_exit() {
    let node = Node::serving(web(1, 2, "")).await;
    node.grill.set_state(&new(1), ContainerState::Pending);
    let grill = node.grill.clone();
    tokio::spawn(async move {
        while !grill
            .calls()
            .iter()
            .any(|(name, id)| name == "start" && *id == new(1))
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        grill.set_state_unavailable_times(&new(0), 3);
        tokio::time::sleep(Duration::from_millis(1200)).await;
        grill.set_state(&new(1), ContainerState::Running);
    });
    let (errors, _) = node.deploy(web(2, 2, "")).await;
    assert_eq!(errors, Vec::<String>::new());
    node.end().await;
}

/// What blue-green costs when green dies as soon as it has taken over: blue
/// is out of routing and drains to its timeout, and only then starts again.
#[tokio::test]
async fn blue_green_serves_nothing_until_blue_has_drained_and_started_again() {
    let serving = |version: u32| {
        Config::parse(&listening(&format!(
            "[app.web]\nimage = 'web:v{version}'\nreplicas = 2\nport = 8080\n\
             [app.web.deploy]\nstrategy = 'blue-green'\nhealth_timeout = '20s'\n\
             drain_timeout = '3s'\n"
        )))
        .unwrap()
    };
    let node = Node::serving(serving(1)).await;
    // Requests to blue that end only when their drain's deadline asks.
    for ordinal in 0..2 {
        let held = old(ordinal).0;
        let asked = node
            .drains
            .capture_requests(std::slice::from_ref(&held), false)
            .await
            .unwrap();
        let drains = node.drains.clone();
        tokio::spawn(async move {
            asked[0].cancelled().await;
            drains.decrement_connections(&held).await;
        });
    }
    let grill = node.grill.clone();
    let mut maps = node.service_maps.clone();
    let outage = tokio::spawn(async move {
        let only_green = |map: &crate::onion::service_map::ServiceMap| {
            map.resolve_by_name("web").is_some_and(|entry| {
                let mut backends = entry.backends.iter();
                entry.backends.len() == 2 && backends.all(|one| one.instance_id.contains("-g1-"))
            })
        };
        maps.wait_for(only_green).await.unwrap();
        let died = tokio::time::Instant::now();
        for ordinal in 0..2 {
            grill.set_exit_code(&new(ordinal), Some(7));
            grill.set_state(&new(ordinal), ContainerState::Stopped);
        }
        let restarted = InstanceId("default__web-g2-0".into());
        while !started(&grill, &restarted) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        died.elapsed()
    });

    let (errors, _) = node.deploy(serving(2)).await;

    let outage = outage.await.unwrap();
    assert_exit_rolled_back(&errors, &new(0), "blue-green");
    assert!(outage > Duration::from_secs(2), "{outage:?}");
    assert!(outage < Duration::from_secs(8), "{outage:?}");
    node.assert_back(2, "blue-green").await;
    node.end().await;
}

/// Cancelled once it's already rolling back from the exit, when the old
/// instance can't come back any more, the rollout keeps the dead replacement
/// as one cancelled before the exit does, so the app isn't left short.
#[tokio::test]
async fn cancelling_the_rollback_keeps_the_dead_replacement() {
    let node = Node::serving(web(1, 2, "")).await;
    node.grill.set_state(&new(1), ContainerState::Pending);
    let back = InstanceId("default__web-g2-0".into());
    let other = InstanceId("default__web-g2-1".into());
    node.grill.set_state(&back, ContainerState::Pending);
    node.grill.set_state(&other, ContainerState::Pending);
    let (events, mut stream) = mpsc::channel(64);
    node.tx
        .send(AgentCommand::Deploy {
            config: web(2, 2, ""),
            events,
        })
        .await
        .unwrap();
    let Some(ApplyEvent::Accepted { operation_id }) = stream.recv().await else {
        panic!("not accepted");
    };
    node.await_starts(&new(1), 1).await;
    node.grill.set_exit_code(&new(0), Some(7));
    node.grill.set_state(&new(0), ContainerState::Stopped);
    node.await_starts(&back, 1).await;

    let (response, cancelled) = oneshot::channel();
    node.tx
        .send(AgentCommand::CancelDeploy {
            operation_id: operation_id.into(),
            response,
        })
        .await
        .unwrap();
    cancelled.await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(60), async {
        while stream.recv().await.is_some() {}
    })
    .await
    .expect("the cancelled deploy never ended");

    node.await_starts(&new(0), 2).await;
    let mut left = node.instances().await;
    left.sort();
    assert_eq!(left, [old(1).0, new(0).0]);
    node.end().await;
}

/// A cancelled rollout whose replacement has died still cleans up after
/// itself and ends at its full count.
#[tokio::test]
async fn a_cancelled_rollout_with_a_dead_replacement_still_cleans_up() {
    let node = Node::serving(web(1, 2, "")).await;
    node.grill.set_state(&new(1), ContainerState::Pending);
    let (events, mut stream) = mpsc::channel(64);
    node.tx
        .send(AgentCommand::Deploy {
            config: web(2, 2, ""),
            events,
        })
        .await
        .unwrap();
    let Some(ApplyEvent::Accepted { operation_id }) = stream.recv().await else {
        panic!("not accepted");
    };
    node.await_starts(&new(1), 1).await;
    node.grill.set_exit_code(&new(0), Some(7));
    node.grill.set_state(&new(0), ContainerState::Stopped);
    let (response, cancelled) = oneshot::channel();
    node.tx
        .send(AgentCommand::CancelDeploy {
            operation_id: operation_id.into(),
            response,
        })
        .await
        .unwrap();
    cancelled.await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(60), async {
        while stream.recv().await.is_some() {}
    })
    .await
    .expect("the cancelled deploy never ended");
    // Cancelled partway, it keeps what it has started: one old instance, and
    // the replacement for the other, which is supervised again and restarts.
    node.await_starts(&new(0), 2).await;
    let mut left = node.instances().await;
    left.sort();
    assert_eq!(left, [old(1).0, new(0).0]);
    node.end().await;
}

/// Without `auto_rollback` the rollout halts where it is. The one that
/// exited is supervised again, like any replacement a halt leaves running.
#[tokio::test]
async fn without_auto_rollback_an_exit_halts_the_rollout() {
    let node = Node::serving(web(1, 2, "")).await;
    node.grill.set_state(&new(1), ContainerState::Pending);
    node.exits_after(new(0), "start", new(1), Duration::from_millis(300));
    let (errors, _) = node.deploy(web(2, 2, "auto_rollback = false")).await;
    assert!(errors[0].contains("exited with code 7"), "{errors:?}");
    assert!(errors[1].contains("deploy halted"), "{errors:?}");
    assert!(!node.stopped(&old(1)), "it retired another");
    node.await_starts(&new(0), 2).await;
    node.end().await;
}

/// An init container is over by the time its app runs, and a sidecar has its
/// own restarts (#1315). Neither's exit is the replacement's.
#[tokio::test]
async fn an_init_container_or_a_sidecar_that_ends_isnt_an_exit() {
    let beside = |version: u32| {
        Config::parse(&format!(
            "[app.web]\nimage = 'web:v{version}'\nreplicas = 2\n\
             [[app.web.init]]\ncommand = ['migrate']\n\
             [[app.web.sidecar]]\nname = 'logs'\ncommand = ['/bin/ship-logs']\n\
             [app.web.deploy]\nhealth_timeout = '20s'\n"
        ))
        .unwrap()
    };
    let node = Node::serving(web(1, 2, "")).await;
    for ordinal in 0..2 {
        let init = InstanceId(format!("{}__init-0", new(ordinal).0));
        node.grill.set_exit_code(&init, Some(0));
        node.grill.set_state(&init, ContainerState::Stopped);
    }
    node.grill.set_state(&new(1), ContainerState::Pending);
    let sidecar = InstanceId(format!("{}__sidecar-logs", new(0).0));
    let grill = node.grill.clone();
    let asked = sidecar.clone();
    let passing = tokio::spawn(async move {
        while !started(&grill, &new(1)) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        grill.set_exit_code(&asked, Some(0));
        grill.set_state(&asked, ContainerState::Stopped);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        grill.set_state(&new(1), ContainerState::Running);
    });

    let (errors, _) = node.deploy(beside(2)).await;

    passing.await.unwrap();
    assert!(started(&node.grill, &sidecar), "it had no sidecar");
    assert_eq!(errors, Vec::<String>::new());
    node.end().await;
}

/// A runtime slower than the rollout's patience says nothing in time, and
/// that isn't an exit either.
#[tokio::test(start_paused = true)]
async fn a_slow_runtime_isnt_an_exit_and_holds_nothing_up() {
    let grill = MockGrill::new();
    grill.set_call_delay(
        crate::grill::mock::MockCall::State,
        Some(Duration::from_secs(600)),
    );
    let passed = [new(0), new(1)];
    let asked = tokio::time::Instant::now();
    let exited = super::super::health_checks::exited_since_ready(&grill, &passed).await;
    assert_eq!(exited, None);
    assert!(
        asked.elapsed() < Duration::from_secs(3),
        "{:?}",
        asked.elapsed()
    );
}

fn started(grill: &MockGrill, id: &InstanceId) -> bool {
    grill
        .calls()
        .iter()
        .any(|(name, whom)| name == "start" && whom == id)
}
