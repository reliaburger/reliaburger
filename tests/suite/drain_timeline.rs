//! The leader's scheduling loop records a drain's life in its events ring,
//! where `relish timeline` reads it (#659).
//!
//! `src/bun/api/drain_timeline_tests.rs` checks the words, through the real
//! routes. This checks the wiring: the loop `bun` runs, on a real council,
//! with nothing calling the recording functions but the loop itself.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{RwLock, watch};
use tokio_util::sync::CancellationToken;

use reliaburger::bun::events::{ClusterEvent, EventKind, EventStore};
use reliaburger::cluster::cordon::CordonReason;
use reliaburger::cluster::orchestrate::{LeaderSchedulerSettings, spawn_leader_scheduler};
use reliaburger::council::log_store::MemLogStore;
use reliaburger::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
use reliaburger::council::node::CouncilNode;
use reliaburger::council::state_machine::CouncilStateMachine;
use reliaburger::council::types::{CouncilConfig, CouncilNodeInfo, CouncilResponse, RaftRequest};

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Write `request` and check the council took it.
async fn write(council: &CouncilNode, request: RaftRequest) {
    let response = council.write(request).await.unwrap();
    assert!(
        !matches!(response, CouncilResponse::Refused { .. }),
        "{response:?}"
    );
}

/// Wait up to `within` until the ring holds an event `wanted` accepts, and
/// return the ring then; `None` when it never does.
async fn event_within(
    events: &RwLock<EventStore>,
    within: Duration,
    wanted: impl Fn(&ClusterEvent) -> bool,
) -> Option<Vec<ClusterEvent>> {
    tokio::time::timeout(within, async {
        loop {
            let recorded = events.read().await.recent(1_000, None, None);
            if recorded.iter().any(&wanted) {
                return recorded;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .ok()
}

fn change_of(event: &ClusterEvent) -> Option<&str> {
    (event.kind == EventKind::Drain)
        .then(|| event.details.get("change").map(String::as_str))
        .flatten()
}

#[tokio::test]
async fn the_leaders_loop_records_a_drain_starting_and_the_node_drained() {
    let router = InMemoryRaftRouter::new();
    let council = Arc::new(
        CouncilNode::new(
            1,
            CouncilConfig {
                heartbeat_interval_ms: 50,
                election_timeout_min_ms: 200,
                election_timeout_max_ms: 400,
                snapshot_threshold: 100,
                max_in_snapshot_log_to_keep: 50,
            },
            InMemoryRaftNetworkFactory::new(1, router.clone()),
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap(),
    );
    router.register(1, &council).await;
    let voter = CouncilNodeInfo::new("127.0.0.1:9461".parse().unwrap(), "node-1".to_string());
    council
        .initialize(BTreeMap::from([(1, voter)]))
        .await
        .unwrap();
    let mut metrics = council.metrics();
    tokio::time::timeout(Duration::from_secs(60), async {
        while metrics.borrow().current_leader != Some(1) {
            metrics.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    let events = Arc::new(RwLock::new(EventStore::new()));
    let shutdown = CancellationToken::new();
    // No members and no reports: the loop plans nothing, and a drained
    // node that isn't a live member runs nothing.
    let (_members, membership_rx) = watch::channel(Vec::new());
    let (_reports, reports_rx) =
        watch::channel(reliaburger::reporting::aggregator::AggregatedState {
            leadership_epoch: Some(council.current_term()),
            ..Default::default()
        });
    let _admission = spawn_leader_scheduler(
        council.clone(),
        membership_rx,
        reports_rx,
        LeaderSchedulerSettings {
            dns_required: false,
            reconstruction: Default::default(),
            stale_node_grace: Duration::from_secs(300),
            report_interval: Duration::from_secs(5),
            // Never filled: node-9 isn't a member, so it runs nothing.
            drain_view: Default::default(),
            volume_transport: reliaburger::moves::VolumeTransport::InsecureOptIn,
        },
        None,
        Some(Arc::clone(&events)),
        shutdown.clone(),
    );

    // A new leader's first look only remembers what it finds, so a drain
    // written before that look would never be announced. Cordon a node: if
    // the loop had already looked, it records the cordon within a tick or
    // two. If it hadn't, it found the cordon there and said nothing, and
    // then clearing it is a change it must record.
    let is_cordon = |event: &ClusterEvent| event.kind == EventKind::Cordon;
    write(
        &council,
        RaftRequest::Cordon {
            node_id: "probe".to_string(),
            reason: CordonReason::Operator,
            set_by: "warm-up".to_string(),
            set_at_unix_ms: 1,
        },
    )
    .await;
    if event_within(&events, Duration::from_secs(6), is_cordon)
        .await
        .is_none()
    {
        write(
            &council,
            RaftRequest::Uncordon {
                node_id: "probe".to_string(),
                reason: CordonReason::Operator,
            },
        )
        .await;
        // The bound only catches a loop that never looks (#2955).
        event_within(&events, Duration::from_secs(60), is_cordon)
            .await
            .expect("the leader's loop never recorded a cordon change");
    }

    write(
        &council,
        RaftRequest::DrainStart {
            node_id: "node-9".to_string(),
            set_by: "alice".to_string(),
            started_at_unix_secs: unix_now_secs(),
            timeout_secs: 600,
            force: false,
            move_volumes: false,
        },
    )
    .await;
    let recorded = event_within(&events, Duration::from_secs(60), |event| {
        change_of(event) == Some("drained")
    })
    .await;
    shutdown.cancel();
    council.shutdown().await.unwrap();

    let recorded = recorded.expect("the leader's loop never recorded the node drained");
    let drain: Vec<&ClusterEvent> = recorded
        .iter()
        .filter(|event| event.kind == EventKind::Drain)
        .collect();
    let changes: Vec<Option<&str>> = drain.iter().map(|event| change_of(event)).collect();
    assert_eq!(changes, [Some("started"), Some("drained")], "{drain:?}");
    assert_eq!(drain[0].node.as_deref(), Some("node-9"));
    assert_eq!(drain[0].message, "drain of node-9 started: nothing to move");
    assert_eq!(drain[0].details["set_by"], "alice");
    assert!(
        drain[1].message.starts_with("node-9 is drained after "),
        "{}",
        drain[1].message
    );
    // The drain's cordon mark is in the same ring, from the loop's other
    // observer.
    assert!(
        recorded.iter().any(|event| event.kind == EventKind::Cordon
            && event.node.as_deref() == Some("node-9")
            && event.details.get("reason").map(String::as_str) == Some("drain")),
        "{recorded:?}"
    );
}
