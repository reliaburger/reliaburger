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
