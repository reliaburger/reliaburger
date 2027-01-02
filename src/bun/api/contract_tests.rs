//! The controller contract's JSON, pinned (#1125).
//!
//! A controller is an API client written by someone else, against the
//! shapes documented in `docs/manual/15_writing-a-controller.md`. Each
//! snapshot here is one of those shapes. When a test fails, the wire
//! format has changed: update the manual's field tables in the same
//! change, then accept the new snapshot.

use crate::bun::agent::{ApplyEvent, ClusterInstanceStatus, InstanceStatus};
use crate::bun::cluster_view::ClusterEvents;
use crate::bun::diagnostics::DesiredAppEvidence;
use crate::bun::events::{ClusterEvent, EventKind, EventSeverity};
use crate::council::owner::OwnerError;
use crate::meat::AppId;

/// `POST /v1/apply` streams these, one per SSE `data:` line.
#[test]
fn apply_events() {
    let events = vec![
        ApplyEvent::Progress {
            message: "app 'db' in namespace 'pg' is owned by 'pg-failover'; skipped, so this \
                      apply doesn't fight it"
                .into(),
        },
        ApplyEvent::Progress {
            message: "app db-a: committed to the cluster".into(),
        },
        ApplyEvent::Complete {
            created: 1,
            instances: vec![],
        },
        ApplyEvent::Error {
            message: "app db-a: refused by the cluster: app pg/db-a is owned by \"other\"".into(),
            status: None,
        },
        ApplyEvent::Error {
            message: "burger:v1 isn't in this cluster's registry (Pickle); build it with \
                      `relish build <file>` or push it, or name the registry that has it"
                .into(),
            status: Some(404),
        },
    ];
    insta::assert_json_snapshot!(events);
}

/// A refusal from the owner rules: the 403 or 409 body.
#[test]
fn owner_refusal_body() {
    let errors = [
        OwnerError::NotTheCaller {
            app: AppId::new("db", "pg"),
            owner: "pg-failover".into(),
            caller: "alice".into(),
        },
        OwnerError::Claimed {
            app: AppId::new("db", "pg"),
            current: "pg-failover".into(),
            declared: "other".into(),
        },
        OwnerError::NotOwner {
            app: AppId::new("db", "pg"),
            owner: "pg-failover".into(),
            verb: "delete",
        },
        OwnerError::NotOwned {
            app: AppId::new("db", "pg"),
        },
    ];
    let bodies: Vec<serde_json::Value> = errors
        .iter()
        .map(|error| {
            serde_json::json!({
                "status": error.status(),
                "body": { "error": error.to_string() },
            })
        })
        .collect();
    insta::assert_json_snapshot!(bodies);
}

/// `GET /v1/diagnostics/apps`: one row per app the token can see.
#[test]
fn desired_apps() {
    use crate::cluster::home_problem::{HomeProblem, HomeProblemCode, VolumeHomeProblem};

    let settled = DesiredAppEvidence {
        drain_waiting: Vec::new(),
        force_stopped_on: Vec::new(),
        moving_copies: Vec::new(),
        app: "db-a".into(),
        namespace: "pg".into(),
        desired_replicas: 1,
        scheduled_replicas: 1,
        placements: [("node-2".to_string(), 1)].into(),
        service_port: Some(5432),
        volume_held_on: Vec::new(),
        blocked: None,
        volume_home_problem: VolumeHomeProblem::None,
        unschedulable: None,
        volume_homes: Vec::new(),
        managed_volumes: Vec::new(),
        stopped: false,
        rollout_failed: None,
        rollout_waiting_on: Vec::new(),
        owner: Some("db-failover".into()),
        cpu_autoscale: None,
        standby: None,
        last_rehearsal: None,
    };
    // #3485: the same app waiting for the node that holds its volume.
    let waiting = DesiredAppEvidence {
        scheduled_replicas: 0,
        placements: Default::default(),
        volume_home_problem: VolumeHomeProblem::Problem(HomeProblem::new(
            0,
            "node-2",
            HomeProblemCode::Cordoned,
        )),
        volume_homes: vec!["node-2".into()],
        ..settled.clone()
    };
    let rows = [settled, waiting];
    insta::assert_json_snapshot!(rows);
}

/// `GET /v1/apps/{app}/{namespace}/spec`: one app's spec, its secrets left
/// out (#1322).
#[test]
fn app_spec() {
    let config = crate::config::Config::parse(
        "[app.db-a]\nimage = 'postgres:17'\nnamespace = 'pg'\nowner = 'db-failover'\n\
         replicas = 1\nport = 5432\nmemory = '512Mi'\n\
         [app.db-a.env]\nPGPASSWORD = 'hunter2'\nPOOL_SIZE = '5'\nVAULT = 'PROVIDER[vault:kv/pg]'\n",
    )
    .unwrap();
    let declared = config.app["db-a"].clone();
    let mut effective = declared.clone();
    effective.image = Some(format!("postgres:17@sha256:{}", "a".repeat(64)));
    let id = AppId::new("db-a", "pg");
    let mut desired = crate::council::types::DesiredState::default();
    desired.apps.insert(id.clone(), effective);
    desired.declared_apps.insert(id.clone(), declared);
    let view = crate::bun::spec_read::app_spec_view(
        &desired,
        &id,
        crate::bun::spec_read::SpecRedaction::Secrets,
    )
    .unwrap();
    insta::assert_json_snapshot!(view);
}

/// `GET /v1/status?cluster=true`: one row per instance the token can see.
#[test]
fn cluster_instance_status() {
    let rows = vec![ClusterInstanceStatus {
        node: "node-2".into(),
        instance: InstanceStatus {
            id: "db-a-0".into(),
            app_name: "db-a".into(),
            namespace: "pg".into(),
            state: "ready".into(),
            restart_count: 0,
            host_port: Some(31_002),
            exit_code: None,
            pid: Some(4242),
            runtime_unknown: false,
            status_age_ms: Some(120),
            age_seconds: None,
            image: None,
            data_on_node: false,
            sidecars: Vec::new(),
            reason: None,
            health: None,
            runtime_state: None,
        },
    }];
    insta::assert_json_snapshot!(rows);
}

/// `GET /v1/events`, and each `data:` line of `?follow=true`.
#[test]
fn events() {
    let view = ClusterEvents {
        events: vec![ClusterEvent {
            sequence: 41,
            timestamp: 1_792_000_000,
            kind: EventKind::Health,
            severity: EventSeverity::Warning,
            app: Some("db-a".into()),
            namespace: Some("pg".into()),
            node: Some("node-2".into()),
            recorder: None,
            action: None,
            principal: None,
            source_address: None,
            details: Default::default(),
            message: "db-a-0 failed its health check".into(),
        }],
        warnings: vec!["node-3: did not answer within 2s".into()],
    };
    insta::assert_json_snapshot!(view);
}

/// The `kind` and `severity` values an event can carry.
#[test]
fn event_kinds_and_severities() {
    let kinds = [
        EventKind::Deploy,
        EventKind::Restart,
        EventKind::Health,
        EventKind::Stop,
        EventKind::JobCompleted,
        EventKind::JobFailed,
        EventKind::JobSkipped,
        EventKind::JobCancelled,
        EventKind::JobUnknown,
        EventKind::Alert,
        EventKind::Fault,
        EventKind::Token,
        EventKind::Secret,
        EventKind::Identity,
        EventKind::Operation,
        EventKind::Refusal,
        EventKind::Placement,
        EventKind::Autoscale,
        EventKind::Cordon,
        EventKind::OrphanedWorkload,
        EventKind::Drain,
        EventKind::Move,
        EventKind::Rehearsal,
    ];
    let severities = [
        EventSeverity::Info,
        EventSeverity::Warning,
        EventSeverity::Critical,
    ];
    insta::assert_json_snapshot!(serde_json::json!({
        "kinds": kinds,
        "severities": severities,
    }));
}
