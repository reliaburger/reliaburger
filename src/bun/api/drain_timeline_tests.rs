//! A drain through the real routes, read back as `relish timeline` shows it
//! (#659).
//!
//! The requests go through the router and its audit layer into a council.
//! Between them the test does what the leader's scheduling loop does every
//! tick, with the loop's own functions: it records what changed in the
//! cordon record and the drains, plans a pass over three nodes, commits it
//! and records its decisions. Then it reads `/v1/events` and merges it as
//! `relish timeline` does.

use axum::body::Body;
use http_body_util::BodyExt;
use tower::ServiceExt;

use super::tests::{named_user_token, seeded_council, setup_with_auth_leases_events_and_council};
use super::*;
use crate::bun::cluster_view::ClusterEvents;
use crate::bun::events::EventStore;
use crate::cluster::drain_events::DrainObserver;
use crate::cluster::orchestrate::{
    PassMembers, cordon_changes_since, plan_pass, record_cordon_events, record_drain_changes,
    record_pass_events,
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

/// The leader's memory between ticks, and the ring it records into.
struct Leader {
    council: Arc<crate::council::CouncilNode>,
    events: Arc<RwLock<EventStore>>,
    cordons: Option<crate::cluster::cordon::Cordons>,
    drains: DrainObserver,
}

impl Leader {
    /// One tick of the leader's loop, as far as the timeline goes, at
    /// `seconds_from_now` on its clock: the cordon record, the drains, then
    /// a scheduling pass over three nodes that report every placed replica
    /// as serving.
    async fn tick(&mut self, seconds_from_now: u64) {
        let desired = self.council.desired_state().await;
        let changes = cordon_changes_since(&mut self.cordons, &desired.cordons);
        record_cordon_events(&changes, Some(&self.events)).await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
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
        record_drain_changes(
            &mut self.drains,
            &desired,
            &idle,
            now + seconds_from_now,
            Some(&self.events),
        )
        .await;

        let desired = self.grant_drain_steps(desired).await;

        let mut cache = ClusterStateCache::new();
        for name in NODES {
            cache.set_node(SchedulerNodeState {
                node_id: NodeId::new(name),
                allocatable: Resources::new(4_000, 8 << 30, 0),
                allocated: Resources::default(),
                labels: Default::default(),
                ready: true,
                cordoned: false,
                capabilities: NodeCapabilities::container_runtime(),
                app_replicas: Default::default(),
                uptime_secs: 86_400,
                cached_images: Default::default(),
            });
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
            leadership_epoch: None,
            receive_deadlines: Default::default(),
            reports: Default::default(),
            stale_nodes: Default::default(),
            stale_since: Default::default(),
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

/// A drain with one app that moves and one that blocks it: it times out,
/// is forced, drains and is uncordoned. The timeline tells the whole story:
/// who asked for what (the audited requests), what the scheduler decided,
/// and what became of the drain.
#[tokio::test]
async fn a_drain_through_the_api_reads_back_as_a_timeline() {
    let (admin, alice) = named_user_token("alice", ApiRole::Admin);
    let council = seeded_council("drain-timeline").await;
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
    call(
        &app,
        "POST",
        "/v1/nodes/node-2/drain",
        &alice,
        r#"{"timeout_secs": 600}"#,
    )
    .await;
    // web's replacement is placed, then serves, and the old replica stops.
    // db can't move.
    leader.tick(1).await;
    leader.tick(20).await;
    leader.tick(40).await;
    // Ten minutes pass.
    leader.tick(601).await;
    // alice forces it, and the leader's next pass drops db's placement.
    call(
        &app,
        "POST",
        "/v1/nodes/node-2/drain",
        &alice,
        r#"{"timeout_secs": 3600, "force": true}"#,
    )
    .await;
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
    };
    let data = timeline::timeline(inputs, &scope).data;
    assert_eq!(data.entries.len(), count);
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

    shutdown.cancel();
    council.shutdown().await.unwrap();
}
