//! Request bodies refuse a key they don't know (#3434).
//!
//! serde skips an unknown key unless told otherwise, so a misspelt `force`
//! used to be dropped without a word. Each case below posts the body
//! `relish` sends, which must still be read, and then the same body with one
//! key too many, which must be refused by name.

use super::tests::setup_with_role;
use super::*;
use axum::body::Body;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

/// One request body: where it goes, what `relish` (or a node) sends, and
/// the path inside it of the object that gets the surplus key.
struct Case {
    path: &'static str,
    body: Value,
    /// JSON pointer to the object to add the key to; `""` is the body.
    nested: &'static str,
}

fn case(path: &'static str, body: Value) -> Case {
    Case {
        path,
        body,
        nested: "",
    }
}

fn nested(path: &'static str, body: Value, pointer: &'static str) -> Case {
    Case {
        path,
        body,
        nested: pointer,
    }
}

async fn post(app: &Router, token: &str, path: &str, body: &Value) -> (StatusCode, String) {
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::post(path)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// Post each case's body as it is, then with a `surplus` key.
async fn check(tag: &str, cases: Vec<Case>) {
    let (app, shutdown, token) = setup_with_role(tag, crate::sesame::types::ApiRole::Admin).await;
    let mut failures = Vec::new();
    for Case { path, body, nested } in cases {
        let (status, answer) = post(&app, &token, path, &body).await;
        // The body may be refused for what it asks (no such node, no such
        // app), but never for its shape.
        if ["unknown field", "missing field", "invalid type"]
            .iter()
            .any(|complaint| answer.contains(complaint))
        {
            failures.push(format!(
                "{path}: the body relish sends was not read: {status} {answer}"
            ));
        }
        let mut surplus = body.clone();
        surplus
            .pointer_mut(nested)
            .and_then(Value::as_object_mut)
            .unwrap_or_else(|| panic!("{path}: no object at {nested:?}"))
            .insert("surplus".to_string(), json!(true));
        let (status, answer) = post(&app, &token, path, &surplus).await;
        let refused =
            status == StatusCode::BAD_REQUEST || status == StatusCode::UNPROCESSABLE_ENTITY;
        if !refused || !answer.contains("unknown field `surplus`") {
            failures.push(format!(
                "{path} at {nested:?}: a surplus key was not refused by name: {status} {answer}"
            ));
        }
    }
    shutdown.cancel();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn token_and_join_token_bodies_refuse_a_surplus_key() {
    check(
        "strict-tokens",
        vec![
            // `relish token create`, every key it sends.
            case(
                "/v1/token/create",
                json!({
                    "name": "ci", "role": "deployer", "apps": null,
                    "namespaces": ["team-a"], "ttl_days": 1, "ttl_seconds": null,
                    "agent": false, "faults": false, "no_expiry": false,
                    "inherit_permissions": false,
                }),
            ),
            case(
                "/v1/token/rotate",
                json!({ "name": "ci", "grace_hours": null }),
            ),
            case("/v1/token/revoke", json!({ "name": "ci" })),
            case(
                "/v1/join-token/create",
                json!({ "ttl_seconds": 600, "node_id": "node-9", "seed": false }),
            ),
            case("/v1/join-token/revoke", json!({ "node_id": "node-9" })),
        ],
    )
    .await;
}

#[tokio::test]
async fn drain_move_failover_snapshot_and_exec_bodies_refuse_a_surplus_key() {
    let drain = serde_json::to_value(DrainRequest {
        timeout_secs: Some(60),
        force: true,
        move_volumes: true,
    })
    .unwrap();
    let move_command = serde_json::to_value(crate::moves::MoveCommand {
        app: "db".into(),
        namespace: "default".into(),
        replica: Some(0),
        to: "node-2".into(),
        mode: crate::moves::MoveMode::Cold,
    })
    .unwrap();
    let restore = serde_json::to_value(crate::moves::RestoreCommand {
        app: "db".into(),
        namespace: "default".into(),
        from: "s3://bucket/archive".into(),
        archives: vec![crate::moves::RestoreChoice {
            volume: "/data".into(),
            manifest: "manifest.json".into(),
        }],
        to: Some("node-2".into()),
        node_is_off: Some("node-1".into()),
    })
    .unwrap();
    let failover = serde_json::to_value(crate::standby::failover::FailoverCommand {
        app: "db".into(),
        namespace: "default".into(),
        to: Some("node-2".into()),
        yes: true,
    })
    .unwrap();
    check(
        "strict-workloads",
        vec![
            case("/v1/nodes/node-1/drain", drain),
            case("/v1/moves", move_command),
            case("/v1/moves/restore", restore.clone()),
            nested("/v1/moves/restore", restore, "/archives/0"),
            case("/v1/volumes/failover", failover),
            case(
                "/v1/exec/web/default",
                json!({ "command": ["true"], "instance": "web-0", "timeout_seconds": 5 }),
            ),
            case(
                "/v1/snapshots/default/db",
                json!({ "volume": "/data", "name": "nightly" }),
            ),
            case(
                "/v1/snapshots/default/db/restore",
                json!({ "name": "nightly", "volume": "/data" }),
            ),
        ],
    )
    .await;
}

#[tokio::test]
async fn upgrade_and_os_rollout_bodies_refuse_a_surplus_key() {
    let directive = serde_json::to_value(crate::upgrade::types::UpgradeDirective {
        upgrade_id: "strict-body".into(),
        target_version: "9.9.9".parse().unwrap(),
        binary_sha256: "00".repeat(32),
        embedded_signature: "c2ln".into(),
        external_signature: None,
        source: crate::upgrade::types::BinarySource::LocalFile {
            path: "/nonexistent/bun".into(),
        },
        network_provenance: false,
        allow_downgrade: false,
    })
    .unwrap();
    let nodes = json!([{ "node_id": "node-1", "address": "127.0.0.1:9", "role": "Leader" }]);
    let start = json!({
        "target_version": "9.9.9",
        "binaries": [{
            "platform": "linux-x86_64", "sha256": "00".repeat(32),
            "embedded_signature": "c2ln", "external_signature": "c2ln",
        }],
        "parallel": 1,
        "registry_address": "127.0.0.1:9",
        "nodes": nodes,
        "allow_downgrade": false,
    });
    let rollback = json!({ "target_version": "0.0.1", "nodes": nodes });
    check(
        "strict-upgrades",
        vec![
            case("/v1/upgrade/apply", directive.clone()),
            nested("/v1/upgrade/apply", directive, "/source/LocalFile"),
            case("/v1/upgrade/rollback", json!({ "version": "0.0.1" })),
            case("/v1/upgrade/start", start.clone()),
            nested("/v1/upgrade/start", start, "/nodes/0"),
            case("/v1/upgrade/cluster-rollback", rollback.clone()),
            nested("/v1/upgrade/cluster-rollback", rollback, "/nodes/0"),
            case(
                "/v1/os/rollout/start",
                json!({
                    "version": "9.9.9",
                    "channel_url": "https://example.invalid/channel",
                    "allow_downgrade": false,
                }),
            ),
            case("/v1/os/rollout/resume", json!({ "skip_drain": "node-2" })),
            case(
                "/v1/os/stage",
                serde_json::to_value(crate::os::rollout::OsDirective {
                    rollout_id: "strict-body".into(),
                    version: "9.9.9".into(),
                    channel_url: "https://example.invalid/channel".into(),
                })
                .unwrap(),
            ),
        ],
    )
    .await;
}

#[tokio::test]
async fn address_perimeter_export_and_batch_bodies_refuse_a_surplus_key() {
    let job: crate::config::job::JobSpec = toml::from_str("image = \"busybox:1\"\n").unwrap();
    let batch = json!({ "jobs": [{ "name": "nightly", "spec": job }] });
    let array = serde_json::to_value(crate::bun::task_array_api::TaskArraySubmitRequest {
        name: "sweep".into(),
        namespace: Some("default".into()),
        template: job,
        spec: crate::meat::task_array::TaskArraySpec::with_count(2),
    })
    .unwrap();
    let address_move = serde_json::to_value(crate::address::types::MoveCommand {
        name: "front-door".parse().unwrap(),
        to: Some("node-2".into()),
    })
    .unwrap();
    check(
        "strict-others",
        vec![
            case("/v1/addresses/move", address_move),
            case(
                "/v1/perimeter/admit",
                json!({ "address": "192.0.2.7", "minutes": 5 }),
            ),
            case(
                "/v1/logs/export",
                json!({ "destination": "s3://bucket/logs" }),
            ),
            case("/v1/batch", batch.clone()),
            nested("/v1/batch", batch, "/jobs/0"),
            case("/v1/batch/array", array),
        ],
    )
    .await;
}
