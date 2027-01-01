//! A drain through the real routes, read back as `relish timeline` shows it
//! (#659).
//!
//! The requests go through the router and its audit layer into a council.
//! Between them the test does what the leader's scheduling loop does every
//! tick, with the loop's own functions: it records what changed in the
//! cordon record and the drains, plans a pass over three nodes, commits it
//! and records its decisions. Then it reads `/v1/events` and merges it as
//! `relish timeline` does.
//!
//! The second test drains with `--move-volumes`. Its tick also records the
//! moves and requests the drain's cold moves, as the loop does, and the test
//! stands in for the two nodes of the move: it puts their reports where
//! `POST /v1/moves/report` puts them and runs the leader's move round.

use axum::body::Body;
use http_body_util::BodyExt;
use tower::ServiceExt;

use super::tests::{named_user_token, seeded_council, setup_with_auth_leases_events_and_council};
use super::*;
use crate::bun::cluster_view::ClusterEvents;
use crate::bun::events::EventStore;
use crate::cluster::drain_events::DrainObserver;
use crate::cluster::move_events::MoveObserver;
use crate::cluster::orchestrate::{
    PassMembers, cordon_changes_since, plan_pass, record_cordon_events, record_drain_changes,
    record_move_changes, record_move_decisions, record_pass_events,
};
use crate::council::RaftRequest;
use crate::meat::cluster_state::{ClusterStateCache, NodeCapabilities, SchedulerNodeState};
use crate::meat::types::Resources;
use crate::meat::{AppId, NodeId};
use crate::relish::agent::timeline;
use crate::sesame::types::ApiRole;

async fn call(app: &Router, method: &str, uri: &str, bearer: &str, body: &str) -> String {
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .header("authorization", format!("Bearer {bearer}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    assert_eq!(status, StatusCode::OK, "{method} {uri}: {text}");
    text
}

const NODES: [&str; 3] = ["node-1", "node-2", "node-3"];

/// A node as the scheduler sees it before anything is placed on it.
fn idle_node(name: &str) -> SchedulerNodeState {
    SchedulerNodeState {
        node_id: NodeId::new(name),
        allocatable: Resources::new(4_000, 8 << 30, 0),
        allocated: Resources::default(),
        labels: std::collections::BTreeMap::new().into(),
        ready: true,
        cordoned: false,
        capabilities: NodeCapabilities::container_runtime(),
        app_replicas: Default::default(),
        uptime_secs: 86_400,
        cached_images: Default::default(),
    }
}

/// The leader's memory between ticks, and the ring it records into.
struct Leader {
    council: Arc<crate::council::CouncilNode>,
    events: Arc<RwLock<EventStore>>,
    cordons: Option<crate::cluster::cordon::Cordons>,
    drains: DrainObserver,
    moves: MoveObserver,
    /// What the ticks count from: the start the drain handler stamped on
    /// the newest drain's record, once there is one.
    epoch: Option<u64>,
}

/// The real clock's time, in whole seconds.
fn wall_clock_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

impl Leader {
    /// One tick of the leader's loop, as far as the timeline goes, at
    /// `seconds_from_start` on its clock: the cordon record, the moves, the
    /// drains, the cold moves a drain asks for, then a scheduling pass over
    /// three nodes that report every placed replica as serving.
    ///
    /// The clock counts from the start the handler stamped on the drain's
    /// record, so the handler's real clock is the only one: `tick(620)` is
    /// 620 seconds into the drain, to the second. Reading the real clock
    /// here too made that 621 whenever a second began between the request
    /// and the tick (#3204). Before any drain it counts from the real clock.
    async fn tick(&mut self, seconds_from_start: u64) {
        let desired = self.council.desired_state().await;
        let changes = cordon_changes_since(&mut self.cordons, &desired.cordons);
        record_cordon_events(&changes, Some(&self.events)).await;
        let newest = desired
            .drains
            .values()
            .map(|drain| drain.started_at_unix_secs);
        self.epoch = newest.max().or(self.epoch);
        let now = self.epoch.unwrap_or_else(wall_clock_secs) + seconds_from_start;
        // Every draining node reports that it runs nothing, replicas or job
        // chunks, so what's left is what the council still places on it.
        let idle = desired
            .drains
            .keys()
            .chain(self.drains.remembered().map(|(node, _)| node))
            .map(|node| {
                let activity = crate::cluster::drain::NodeActivity::default();
                (node.clone(), Some(activity))
            })
            .collect();
        record_move_changes(&mut self.moves, &desired.moves, now, Some(&self.events)).await;
        record_drain_changes(&mut self.drains, &desired, &idle, now, Some(&self.events)).await;

        let desired = self.grant_drain_steps(desired).await;
        let desired = self.request_cold_moves(desired, now).await;

        let mut cache = ClusterStateCache::new();
        for name in NODES {
            cache.set_node(idle_node(name));
        }
        for (app, placements) in &desired.scheduling {
            for placement in placements {
                cache.record_serving_instance(&placement.node_id, app, placement.ordinal);
            }
        }
        crate::meat::filter::apply_cordons(&mut cache, &desired.cordons);
        let members = PassMembers {
            alive: NODES.map(NodeId::new).into_iter().collect(),
            ..PassMembers::default()
        };
        let plan = plan_pass(
            &mut cache,
            &desired,
            &members,
            &mut crate::meat::quota::QuotaLedger::default(),
            false,
        );
        if plan.decisions.is_empty() {
            return;
        }
        self.council
            .write(RaftRequest::SchedulingDecisions {
                expected_log_id: desired.last_applied_log,
                decisions: plan.decisions,
            })
            .await
            .unwrap();
        record_pass_events(plan.provenance, plan.drain_moves, Some(&self.events)).await;
    }

    /// What the loop does before its pass for a drain that moves volumes
    /// (#657): request each cold move the drain needs, and record what it
    /// decided about them (#659). Answers the state to plan the pass from.
    async fn request_cold_moves(
        &mut self,
        desired: crate::council::types::DesiredState,
        now: u64,
    ) -> crate::council::types::DesiredState {
        let mut cache = ClusterStateCache::new();
        for name in NODES {
            cache.set_node(idle_node(name));
        }
        crate::meat::filter::apply_cordons(&mut cache, &desired.cordons);
        let alive = NODES.map(NodeId::new).into_iter().collect();
        let plan = crate::cluster::drain::cold_move_plan(
            &desired,
            &cache,
            &alive,
            crate::moves::VolumeTransport::InsecureOptIn,
            false,
            now * 1000,
        );
        let waiting = plan.waiting;
        let chosen = plan.choices;
        for change in plan.requests {
            self.council
                .write(RaftRequest::Move(Box::new(change)))
                .await
                .unwrap();
        }
        let desired = if chosen.is_empty() {
            desired
        } else {
            self.council.desired_state().await
        };
        record_move_decisions(
            &mut self.moves,
            &chosen,
            &waiting,
            &desired.moves,
            now,
            Some(&self.events),
        )
        .await;
        desired
    }

    /// What the loop does before its pass since #3098: commit the tick's
    /// rollout advances, which carry each drain's replica steps. A pass
    /// stops only a leaving replica that holds one, so without this no
    /// replica would ever move. Every node reports every placed replica as
    /// healthy, as the pass's cache has them. Answers the state to plan
    /// the pass from.
    async fn grant_drain_steps(
        &self,
        desired: crate::council::types::DesiredState,
    ) -> crate::council::types::DesiredState {
        use crate::reporting::types::{
            AppResourceUsage, ReportHealthStatus, ResourceUsage, RunningApp, StateReport,
        };
        let now = tokio::time::Instant::now();
        let mut reports = crate::reporting::aggregator::AggregatedState {
            news: 0,
            received_at: Default::default(),
            leadership_epoch: None,
            receive_deadlines: Default::default(),
            reports: Default::default(),
            stale_nodes: Default::default(),
            stale_since: Default::default(),
            capability_overdue_since: Default::default(),
            capabilities: Default::default(),
            readiness: Default::default(),
        };
        for name in NODES {
            let node = NodeId::new(name);
            let running_apps = desired
                .scheduling
                .iter()
                .flat_map(|(app, placements)| {
                    placements
                        .iter()
                        .filter(|placement| placement.node_id == node)
                        .map(move |placement| RunningApp {
                            execution: None,
                            app_name: app.name.clone(),
                            namespace: app.namespace.clone(),
                            instance_id: placement.ordinal,
                            image: "x:1".to_string(),
                            port: None,
                            health_status: ReportHealthStatus::Healthy,
                            uptime: std::time::Duration::from_secs(1),
                            resource_usage: AppResourceUsage::default(),
                        })
                })
                .collect();
            reports.reports.insert(
                node.clone(),
                StateReport {
                    has_buildah: false,
                    node_id: node.clone(),
                    timestamp: std::time::SystemTime::now(),
                    running_apps,
                    cached_specs: Vec::new(),
                    rollouts: Vec::new(),
                    resource_usage: ResourceUsage {
                        cpu_used_millicores: 0,
                        memory_used_mb: 0,
                        disk_used_mb: 0,
                        gpu_used: 0,
                        gpu_total: 0,
                        allocated_ports: Vec::new(),
                        cpu_total_millicores: 4_000,
                        memory_total_mb: 8_192,
                    },
                    event_log: Vec::new(),
                    job_reservations: Default::default(),
                    capacity_refusals: Vec::new(),
                },
            );
            reports
                .receive_deadlines
                .insert(node, now + std::time::Duration::from_secs(60));
        }
        let advances = crate::cluster::rollout::rollout_advances(
            &desired,
            &reports,
            now,
            1,
            &mut Default::default(),
        );
        if advances.is_empty() {
            return desired;
        }
        self.council
            .write(RaftRequest::RolloutsAdvanced { advances })
            .await
            .unwrap();
        self.council.desired_state().await
    }
}

/// `POST /v1/nodes/node-2/drain` with `body`. With `then_a_second_passes`,
/// it then waits until the real clock shows a later second than the one the
/// handler stamped on the drain's record. Whatever reads the real clock
/// after that, the leader's tick or the handler of the next request, reads
/// a later second than the record's, on every run (#3204).
async fn drain_node_2(
    app: &Router,
    council: &crate::council::CouncilNode,
    bearer: &str,
    body: &str,
    then_a_second_passes: bool,
) {
    call(app, "POST", "/v1/nodes/node-2/drain", bearer, body).await;
    if !then_a_second_passes {
        return;
    }
    let started = council
        .read_desired(|desired| desired.drains["node-2"].started_at_unix_secs)
        .await;
    while wall_clock_secs() <= started {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// A drain with one app that moves and one that blocks it: it times out,
/// is forced, drains and is uncordoned. The timeline tells the whole story:
/// who asked for what (the audited requests), what the scheduler decided,
/// and what became of the drain.
#[tokio::test]
async fn a_drain_through_the_api_reads_back_as_a_timeline() {
    let data = forced_drain_timeline("drain-timeline", false).await;
    let table = timeline::render_table(&data);
    // The forced request started the drain again in a later second, and the
    // node was cordoned by the drain throughout: one cordon line (#3206).
    let cordoned = table.matches("cordoned by a drain").count();
    assert_eq!(cordoned, 1, "{table}");
    insta::assert_snapshot!(timeline::render_table(&data));

    // The decisions among them name their rule, newest first, and each has
    // an `explain` to ask.
    let rules: Vec<&str> = data
        .entries
        .iter()
        .filter_map(|entry| entry.rule.as_deref())
        .collect();
    assert_eq!(
        rules,
        [
            "placement.volume_home",
            "placement.drain_forced",
            "placement.drain_moved",
            "placement.scored",
            "placement.drain_blocked",
        ]
    );
    for rule in rules {
        assert!(crate::bun::decisions::rule(rule).is_some(), "{rule}");
    }
}

/// The same story when a second of the real clock begins between the forced
/// request and the leader's next tick: the timeline reads the same, to the
/// second. The handler stamps the drain's start from the real clock, and
/// when the ticks read the real clock too, in whole seconds like the
/// handler, the node was "drained after 10m21s" on such a run (#3204).
#[tokio::test]
async fn the_drain_timeline_reads_the_same_when_a_second_begins_after_the_forced_request() {
    let data = forced_drain_timeline("drain-timeline-second", true).await;
    insta::assert_snapshot!(
        "a_drain_through_the_api_reads_back_as_a_timeline",
        timeline::render_table(&data)
    );
}

/// The story of [`a_drain_through_the_api_reads_back_as_a_timeline`], as
/// `relish timeline` merges it. `a_second_after_forcing` is
/// [`drain_node_2`]'s `then_a_second_passes` for the forced request.
async fn forced_drain_timeline(tag: &str, a_second_after_forcing: bool) -> timeline::TimelineData {
    let (admin, alice) = named_user_token("alice", ApiRole::Admin);
    let council = seeded_council(tag).await;
    let events = Arc::new(RwLock::new(EventStore::new()));
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![admin],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        Some(Arc::clone(&events)),
        Some(council.clone()),
    )
    .await;
    let mut leader = Leader {
        council: council.clone(),
        events: Arc::clone(&events),
        cordons: None,
        drains: DrainObserver::default(),
        moves: MoveObserver::default(),
        epoch: None,
    };
    // Only node-2 takes work while the apps are placed, so both land on it.
    for node in ["node-1", "node-3"] {
        call(
            &app,
            "POST",
            &format!("/v1/nodes/{node}/cordon"),
            &alice,
            "",
        )
        .await;
    }
    for (name, spec) in [
        ("web", "image = \"web:1\"\n"),
        ("db", "image = \"db:1\"\n[[volumes]]\npath = \"/data\"\n"),
    ] {
        council
            .write(RaftRequest::AppSpec {
                app_id: AppId::new(name, "default"),
                spec: Box::new(toml::from_str(spec).unwrap()),
            })
            .await
            .unwrap();
    }
    leader.tick(0).await;
    for node in ["node-1", "node-3"] {
        call(
            &app,
            "POST",
            &format!("/v1/nodes/{node}/uncordon"),
            &alice,
            "",
        )
        .await;
    }
    leader.tick(0).await;
    // The story starts here.
    let before = events.read().await.recent(1_000, None, None).len();

    // alice drains node-2 with ten minutes to do it.
    // The forced request below starts the drain again. Two requests ten
    // minutes apart never share a second, so these two mustn't either: a
    // second passes after this one on every run. A drain started again in
    // a later second used to set its cordon again, a second "cordoned by a
    // drain" line in the timeline (#3206); now its mark keeps its time.
    let request = r#"{"timeout_secs": 600}"#;
    drain_node_2(&app, &council, &alice, request, true).await;
    // web's replacement is placed, then serves, and the old replica stops.
    // db can't move.
    leader.tick(1).await;
    leader.tick(20).await;
    leader.tick(40).await;
    // Ten minutes pass.
    leader.tick(601).await;
    // alice forces it, and the leader's next pass drops db's placement.
    let request = r#"{"timeout_secs": 3600, "force": true}"#;
    drain_node_2(&app, &council, &alice, request, a_second_after_forcing).await;
    leader.tick(610).await;
    leader.tick(620).await;
    // The maintenance is done.
    call(&app, "POST", "/v1/nodes/node-2/uncordon", &alice, "").await;
    leader.tick(900).await;

    let body = call(&app, "GET", "/v1/events?limit=1000", &alice, "").await;
    let mut view: ClusterEvents = serde_json::from_str(&body).unwrap();
    // One node's ring: the sequence is the order things happened in. The
    // audit layer stamps its records with the real clock and the ticks
    // above with a later one, so give each event a time ten seconds after
    // the one before: the snapshot then reads the same on every run.
    view.events.sort_by_key(|event| event.sequence);
    view.events.drain(..before);
    const START: u64 = 1_800_000_000;
    for (index, event) in view.events.iter_mut().enumerate() {
        event.timestamp = START + 10 * index as u64;
    }
    let count = view.events.len();
    let scope = timeline::Scope {
        window: timeline::Window {
            since: START,
            until: START + 3_600,
        },
        app: None,
        namespace: None,
        limit: 100,
    };
    let inputs = timeline::Inputs {
        events: Ok(view),
        audit: Ok(crate::bun::audit::AuditListing {
            records: Vec::new(),
            warnings: Vec::new(),
        }),
        deploys: None,
        os_rollouts: None,
    };
    let data = timeline::timeline(inputs, &scope).data;
    assert_eq!(data.entries.len(), count);

    shutdown.cancel();
    council.shutdown().await.unwrap();
    data
}

/// `message` with the duration after its first ` after ` replaced by `took`:
/// `move m1 completed after 0s: …` becomes `move m1 completed after 42s: …`.
fn with_duration(message: &str, took: &str) -> String {
    let Some((before, rest)) = message.split_once(" after ") else {
        return message.to_string();
    };
    let Some((_, after)) = rest.split_once(':') else {
        return message.to_string();
    };
    format!("{before} after {took}:{after}")
}

/// What the move's nodes would post to `POST /v1/moves/report`, put where
/// the handler puts it, then one round of the leader's move loop.
async fn report_and_round(
    council: &crate::council::CouncilNode,
    clocks: &mut crate::bun::moves::Watch,
    reports: Vec<crate::moves::node::MoveReport>,
) {
    council.move_reports().lock().await.extend(reports);
    let not_dead = NODES.map(NodeId::new);
    crate::bun::moves::leader_round(council, &not_dead, clocks).await;
}

/// `relish drain --move-volumes` of a node with a stateless app and a
/// volume app: the leader chooses where the volume app's replica goes and
/// requests its move in the drain's name, the move activates and completes,
/// and only then is the node drained. The timeline tells it in that order,
/// and the app's own timeline finds its move.
#[tokio::test]
async fn a_drain_that_moves_volumes_reads_back_as_a_timeline() {
    use crate::moves::node::MoveReport;
    use crate::moves::{MoveId, MovePhase};

    let (admin, alice) = named_user_token("alice", ApiRole::Admin);
    let council = seeded_council("drain-move-timeline").await;
    let events = Arc::new(RwLock::new(EventStore::new()));
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![admin],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        Some(Arc::clone(&events)),
        Some(council.clone()),
    )
    .await;
    let mut leader = Leader {
        council: council.clone(),
        events: Arc::clone(&events),
        cordons: None,
        drains: DrainObserver::default(),
        moves: MoveObserver::default(),
        epoch: None,
    };
    // Only node-2 takes work while the apps are placed, so both land on it.
    for node in ["node-1", "node-3"] {
        call(
            &app,
            "POST",
            &format!("/v1/nodes/{node}/cordon"),
            &alice,
            "",
        )
        .await;
    }
    for (name, spec) in [
        ("web", "image = \"web:1\"\n"),
        ("db", "image = \"db:1\"\n[[volumes]]\npath = \"/data\"\n"),
    ] {
        council
            .write(RaftRequest::AppSpec {
                app_id: AppId::new(name, "default"),
                spec: Box::new(toml::from_str(spec).unwrap()),
            })
            .await
            .unwrap();
    }
    leader.tick(0).await;
    for node in ["node-1", "node-3"] {
        call(
            &app,
            "POST",
            &format!("/v1/nodes/{node}/uncordon"),
            &alice,
            "",
        )
        .await;
    }
    leader.tick(0).await;
    // The story starts here.
    let before = events.read().await.recent(1_000, None, None).len();

    // alice drains node-2 and lets the drain move volume apps cold.
    call(
        &app,
        "POST",
        "/v1/nodes/node-2/drain",
        &alice,
        r#"{"timeout_secs": 600, "move_volumes": true}"#,
    )
    .await;
    // The drain starts; the leader picks db's target and requests the move;
    // web's replacement is placed.
    leader.tick(1).await;
    let db = crate::moves::Replica {
        app: AppId::new("db", "default"),
        ordinal: 0,
    };
    let requested = council
        .read_desired(|desired| desired.moves.latest_for(&db).cloned())
        .await
        .expect("the leader requested db's move");
    assert_eq!(requested.requested_by, "drain node-2");
    assert_eq!(
        requested.cause,
        crate::moves::MoveCause::Drain {
            node: "node-2".into()
        }
    );
    assert_eq!(requested.source, NodeId::new("node-2"));
    let (id, epoch, target) = (requested.id, requested.epoch, requested.target.clone());
    assert_eq!(id, MoveId(1));
    // The move is seen requested; web's old replica stops.
    leader.tick(5).await;
    leader.tick(10).await;

    // The target gets ready, the source fences and stops the replica, the
    // target holds the volume's copy: the council activates the move.
    let mut clocks = crate::bun::moves::Watch::default();
    let prepared = MoveReport::Prepared {
        id,
        node: target.clone(),
    };
    let fenced = MoveReport::Fenced {
        id,
        epoch,
        node: NodeId::new("node-2"),
    };
    let imported = MoveReport::Imported {
        id,
        epoch,
        node: target.clone(),
    };
    report_and_round(&council, &mut clocks, vec![prepared, fenced, imported]).await;
    for _ in 0..3 {
        report_and_round(&council, &mut clocks, Vec::new()).await;
    }
    let phase = council
        .read_desired(|desired| desired.moves.records[&id].phase)
        .await;
    assert_eq!(phase, MovePhase::ActivationAuthorised);
    // While it's activated and not completed, the node isn't drained.
    leader.tick(20).await;
    let body = call(&app, "GET", "/v1/nodes/node-2/drain", &alice, "").await;
    let status: crate::cluster::drain::DrainStatus = serde_json::from_str(&body).unwrap();
    assert_eq!(status.moving_cold.len(), 1, "{status:?}");
    assert_eq!(
        status.moving_cold[0].phase,
        Some(MovePhase::ActivationAuthorised)
    );

    // The target starts the replica, and it turns healthy.
    let started = MoveReport::Started {
        id,
        epoch: epoch + 1,
        node: target.clone(),
    };
    let healthy = MoveReport::Healthy {
        id,
        node: target.clone(),
    };
    report_and_round(&council, &mut clocks, vec![started, healthy]).await;
    for _ in 0..2 {
        report_and_round(&council, &mut clocks, Vec::new()).await;
    }
    let phase = council
        .read_desired(|desired| desired.moves.records[&id].phase)
        .await;
    assert_eq!(phase, MovePhase::Completed);
    // The move completed and the node is drained, seen in one tick.
    leader.tick(42).await;
    // The maintenance is done.
    call(&app, "POST", "/v1/nodes/node-2/uncordon", &alice, "").await;
    leader.tick(900).await;

    let body = call(&app, "GET", "/v1/events?limit=1000", &alice, "").await;
    let mut view: ClusterEvents = serde_json::from_str(&body).unwrap();
    view.events.sort_by_key(|event| event.sequence);
    view.events.drain(..before);
    const START: u64 = 1_800_000_000;
    for (index, event) in view.events.iter_mut().enumerate() {
        event.timestamp = START + 10 * index as u64;
        // How long the move took is measured on the real clock, by the
        // move round, here a few milliseconds: the snapshot wants one
        // answer on every run. The drain's 42 seconds are the tick's.
        if event.kind == crate::bun::events::EventKind::Move
            && event.details.contains_key("duration_secs")
        {
            event.message = with_duration(&event.message, "42s");
        }
    }
    let count = view.events.len();
    let window = timeline::Window {
        since: START,
        until: START + 3_600,
    };
    let inputs = |view: &ClusterEvents| timeline::Inputs {
        events: Ok(view.clone()),
        audit: Ok(crate::bun::audit::AuditListing {
            records: Vec::new(),
            warnings: Vec::new(),
        }),
        deploys: None,
        os_rollouts: None,
    };
    let scope = timeline::Scope {
        window,
        app: None,
        namespace: None,
        limit: 100,
    };
    let data = timeline::timeline(inputs(&view), &scope).data;
    assert_eq!(data.entries.len(), count);
    insta::assert_snapshot!(timeline::render_table(&data));

    // The move's own life, oldest first, each keyed by the move's id.
    let moves: Vec<&crate::bun::events::ClusterEvent> = view
        .events
        .iter()
        .filter(|event| event.kind == crate::bun::events::EventKind::Move)
        .collect();
    let changes: Vec<&str> = moves
        .iter()
        .map(|event| event.details["change"].as_str())
        .collect();
    assert_eq!(changes, ["requested", "activated", "completed"]);
    assert!(moves.iter().all(|event| event.details["move"] == "m1"));
    assert!(moves.iter().all(|event| event.details["drain"] == "node-2"));
    // The drain is drained only after the move completed.
    let position = |wanted: &dyn Fn(&crate::bun::events::ClusterEvent) -> bool| {
        view.events.iter().position(wanted).expect("in the ring")
    };
    let completed =
        position(&|event| event.details.get("change").map(String::as_str) == Some("completed"));
    let drained =
        position(&|event| event.details.get("change").map(String::as_str) == Some("drained"));
    assert!(completed < drained, "{:#?}", view.events);

    // The leader's choice of a target is a decision with a rule.
    let rules: Vec<&str> = data
        .entries
        .iter()
        .filter_map(|entry| entry.rule.as_deref())
        .collect();
    assert!(rules.contains(&"placement.move_target"), "{rules:?}");
    for rule in rules {
        assert!(crate::bun::decisions::rule(rule).is_some(), "{rule}");
    }

    // `relish timeline --app db` finds the move, the leader's choice and
    // the drain; web's doesn't find the move.
    let scoped = |name: &'static str| {
        let scope = timeline::Scope {
            window,
            app: Some(name),
            namespace: None,
            limit: 100,
        };
        let mut scoped = view.clone();
        scoped.events.retain(|event| {
            crate::bun::audit::touched_app(event.app.as_deref(), &event.details, name)
        });
        timeline::timeline(inputs(&scoped), &scope).data
    };
    let of_db = timeline::render_table(&scoped("db"));
    for wanted in [
        "move m1 requested by the drain of node-2",
        "move m1 activated",
        "move m1 completed",
        "placement.move_target",
        "drain of node-2 started",
        "is drained after",
    ] {
        assert!(of_db.contains(wanted), "{wanted}:\n{of_db}");
    }
    let of_web = timeline::render_table(&scoped("web"));
    assert!(!of_web.contains("move m1"), "{of_web}");
    assert!(of_web.contains("placement.drain_moved"), "{of_web}");

    shutdown.cancel();
    council.shutdown().await.unwrap();
}
