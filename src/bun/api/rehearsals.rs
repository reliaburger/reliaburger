//! Recovery rehearsals (#632): start one, finish one, list them.
//!
//! `relish snapshot rehearse` drives a rehearsal; these routes are where
//! the council admits and records it. Starting one checks that the caller
//! may deploy the app, builds its scratch copy from the council's spec,
//! creates the test lease that owns the copy, and records the rehearsal as
//! running, so the council accepts the copy's `restore_from` under that
//! lease and nowhere else. Finishing one records how it went; the council
//! decides from its own leases whether the copy is gone.

use super::*;

use crate::rehearsal::{
    Egress, Outcome, RehearsalFinish, RehearsalListing, RehearsalStart, RehearsalStarted,
};

fn refuse(status: StatusCode, error: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": error.into() }))).into_response()
}

fn now_unix_ms() -> u64 {
    crate::testkit::lease::now_unix_millis()
}

/// The longest lease a rehearsal asks for: an hour, as `relish test`'s.
const MAX_REHEARSAL_LEASE_SECONDS: u64 = 3_600;

/// `POST /v1/rehearsals` — start a rehearsal: create the test lease for
/// its scratch copy and record it running. Answers the record, the lease
/// and the copy's spec, which the caller applies under the lease.
pub(super) async fn rehearsal_start_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    // A rehearsal starts a copy of the app, which is deploying it.
    if let Err(response) =
        crate::sesame::auth::authorize(auth.as_deref(), crate::sesame::types::ApiRole::Deployer)
    {
        return response;
    }
    let start: RehearsalStart = match serde_json::from_str(&body) {
        Ok(start) => start,
        Err(error) => {
            return refuse(
                StatusCode::BAD_REQUEST,
                format!("invalid rehearsal: {error}"),
            );
        }
    };
    if let Err(response) =
        crate::sesame::auth::authorize_scoped(auth.as_deref(), &start.app, &start.namespace)
    {
        return response;
    }
    if let Err(response) = enforce_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Deploy,
        &start.app,
        &start.namespace,
    )
    .await
    {
        return response;
    }
    let Some(council) = &state.council else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "rehearsals need a cluster; this node is standalone",
        );
    };
    if let Some(forwarded) = super::upgrade::forward_upgrade_to_leader(
        &state,
        council,
        directory.as_deref(),
        "/v1/rehearsals",
        &headers,
        &body,
    )
    .await
    {
        return forwarded;
    }
    let Some(auth) = auth.as_deref() else {
        return refuse(StatusCode::UNAUTHORIZED, "authentication required");
    };
    if start.ttl_seconds == 0 || start.ttl_seconds > MAX_REHEARSAL_LEASE_SECONDS {
        return refuse(
            StatusCode::BAD_REQUEST,
            format!("ttl_seconds must be between 1 and {MAX_REHEARSAL_LEASE_SECONDS}"),
        );
    }
    let app_id = crate::meat::types::AppId::new(&start.app, &start.namespace);
    let Some(spec) = council
        .read_desired(|desired| desired.apps.get(&app_id).cloned())
        .await
    else {
        return refuse(StatusCode::NOT_FOUND, format!("app {app_id} doesn't exist"));
    };
    let mut random = [0u8; 16];
    if ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut random).is_err() {
        return refuse(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to generate lease id",
        );
    }
    let lease_id = hex::encode(random);
    let scratch_namespace = format!("rbtest-{}", &lease_id[..12]);
    let restore_from = crate::config::app::RestoreFrom {
        from: start.from.clone(),
        namespace: start.namespace.clone(),
        app: start.app.clone(),
        archives: start
            .archives
            .iter()
            .map(|archive| crate::config::app::RestoreFromArchive {
                volume: archive.volume.clone(),
                manifest: archive.manifest.clone(),
            })
            .collect(),
    };
    if let Err(reason) = crate::rehearsal::check_restore_from(&restore_from) {
        return refuse(StatusCode::BAD_REQUEST, reason);
    }
    let egress = if start.allow_egress {
        Egress::AsTheApp
    } else {
        Egress::Denied
    };
    let (copy, untested) = match crate::rehearsal::scratch_copy(
        &app_id,
        &spec,
        &scratch_namespace,
        restore_from,
        egress,
    ) {
        Ok(copy) => copy,
        Err(refusal) => return refuse(StatusCode::CONFLICT, refusal.to_string()),
    };
    let now = now_unix_ms();
    let lease_expires_at_unix_ms = now.saturating_add(start.ttl_seconds.saturating_mul(1_000));
    let record = crate::rehearsal::RehearsalRecord {
        id: start.id.clone(),
        namespace: start.namespace.clone(),
        app: start.app.clone(),
        lease_id: lease_id.clone(),
        scratch_namespace: scratch_namespace.clone(),
        node: None,
        requested_by: auth.token_name.clone(),
        owner_id: auth.principal_id.clone(),
        lease_expires_at_unix_ms,
        copy_digest: crate::rehearsal::copy_digest(&copy),
        started_at_unix_ms: now,
        finished_at_unix_ms: None,
        from: start.from.clone(),
        archives: start.archives.clone(),
        validation: start.validation.clone(),
        outcome: Outcome::Running,
        timings: Default::default(),
        cleanup: crate::rehearsal::Cleanup::Pending,
        untested,
    };
    // Check the record before a lease exists for it.
    if let Some(reason) = record.refusal() {
        return refuse(StatusCode::BAD_REQUEST, reason);
    }
    let lease = match crate::testkit::lease::TestLease::new_scoped(
        lease_id,
        auth.principal_id.clone(),
        auth.token_name.clone(),
        scratch_namespace,
        now,
        lease_expires_at_unix_ms,
        crate::testkit::lease::LeaseScope::Applications,
    ) {
        Ok(lease) => lease,
        Err(error) => return super::test_leases::lease_error_response(error),
    };
    if let Err(response) = super::test_leases::write_lease_request(
        council,
        crate::council::RaftRequest::TestLeaseCreate(lease.clone()),
    )
    .await
    {
        return response;
    }
    // The council writes the copy itself, under the lease, so it runs as
    // built: the record holds its digest, and the council admits no other
    // spec for it (#632 review).
    let copy_app = crate::meat::types::AppId::new(&start.app, &record.scratch_namespace);
    for (step, request) in [
        crate::council::RaftRequest::Rehearsal(Box::new(record.clone())),
        crate::council::RaftRequest::TestLeaseAppSpec {
            lease_id: lease.lease_id.clone(),
            observed_at_unix_ms: now_unix_ms(),
            app_id: copy_app.clone(),
            spec: Box::new(copy.clone()),
        },
    ]
    .into_iter()
    .enumerate()
    {
        let refusal = match council.write(request).await {
            Ok(crate::council::CouncilResponse::Refused { reason }) => {
                (StatusCode::CONFLICT, reason)
            }
            Ok(_) => continue,
            Err(error) => (
                StatusCode::SERVICE_UNAVAILABLE,
                format!("could not start the rehearsal: {error}"),
            ),
        };
        // Whatever the lease owns goes with it; its expiry ends it if this
        // cleanup can't.
        let _ = crate::testkit::lease::cleanup_cluster_lease(
            council,
            &lease.lease_id,
            Some(auth.principal_id.as_str()),
        )
        .await;
        if step > 0 {
            // The rehearsal was recorded: end it, so it doesn't read as
            // running until its lease would have expired.
            let lease_gone = !council
                .read_desired(|desired| desired.test_leases.contains_key(&lease.lease_id))
                .await;
            let ended = crate::rehearsal::finished_record(
                &record,
                crate::rehearsal::RehearsalFinish {
                    app: record.app.clone(),
                    namespace: record.namespace.clone(),
                    node: None,
                    outcome: Outcome::Failed {
                        code: crate::rehearsal::codes::START_FAILED.to_string(),
                        reason: format!("the council couldn't write the copy: {}", refusal.1),
                    },
                    timings: Default::default(),
                    cleanup_note: None,
                },
                now_unix_ms(),
                lease_gone,
            );
            let _ = council
                .write(crate::council::RaftRequest::Rehearsal(Box::new(ended)))
                .await;
        }
        return refuse(refusal.0, refusal.1);
    }
    record_caller_action(
        &state,
        Some(auth),
        CallerAction {
            kind: crate::bun::events::EventKind::Rehearsal,
            severity: crate::bun::events::EventSeverity::Info,
            action: "rehearsal.started",
            app: Some(start.app.clone()),
            namespace: Some(start.namespace.clone()),
            node: None,
            details: std::collections::BTreeMap::from([
                ("rehearsal".to_string(), record.id.clone()),
                ("lease_id".to_string(), lease.lease_id.clone()),
                (
                    "scratch_namespace".to_string(),
                    record.scratch_namespace.clone(),
                ),
                ("from".to_string(), record.from.clone()),
            ]),
            message: format!(
                "rehearsal {} of {app_id} started: its archives in {} restore into a scratch \
                 copy in {}",
                record.id, record.from, record.scratch_namespace
            ),
        },
    )
    .await;
    Json(RehearsalStarted {
        copy_name: start.app.clone(),
        record,
        lease,
    })
    .into_response()
}

/// `POST /v1/rehearsals/{id}/finish` — record how a rehearsal ended. The
/// council says whether its scratch copy is gone: the lease is, or isn't.
pub(super) async fn rehearsal_finish_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(response) =
        crate::sesame::auth::authorize(auth.as_deref(), crate::sesame::types::ApiRole::Deployer)
    {
        return response;
    }
    let finish: RehearsalFinish = match serde_json::from_str(&body) {
        Ok(finish) => finish,
        Err(error) => {
            return refuse(StatusCode::BAD_REQUEST, format!("invalid finish: {error}"));
        }
    };
    if let Err(response) =
        crate::sesame::auth::authorize_scoped(auth.as_deref(), &finish.app, &finish.namespace)
    {
        return response;
    }
    if let Err(response) = enforce_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Deploy,
        &finish.app,
        &finish.namespace,
    )
    .await
    {
        return response;
    }
    let Some(council) = &state.council else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "rehearsals need a cluster; this node is standalone",
        );
    };
    let path = match crate::cluster::http::peer_path(&["v1", "rehearsals", id.as_str(), "finish"]) {
        Ok(path) => path,
        Err(error) => return refuse(StatusCode::BAD_REQUEST, error.to_string()),
    };
    if let Some(forwarded) = super::upgrade::forward_upgrade_to_leader(
        &state,
        council,
        directory.as_deref(),
        &path,
        &headers,
        &body,
    )
    .await
    {
        return forwarded;
    }
    let app_id = crate::meat::types::AppId::new(&finish.app, &finish.namespace);
    let (running, lease_gone) = council
        .read_desired(|desired| {
            let running = desired.rehearsals.get(&app_id, &id).cloned();
            let lease_gone = running
                .as_ref()
                .is_some_and(|record| !desired.test_leases.contains_key(&record.lease_id));
            (running, lease_gone)
        })
        .await;
    let Some(running) = running else {
        return refuse(
            StatusCode::NOT_FOUND,
            format!("no rehearsal {id} of {app_id}"),
        );
    };
    let caller = auth.as_deref().map(|auth| auth.principal_id.as_str());
    let admin = auth
        .as_deref()
        .is_some_and(|auth| auth.role == crate::sesame::types::ApiRole::Admin);
    if caller != Some(running.owner_id.as_str()) && !admin {
        return refuse(
            StatusCode::FORBIDDEN,
            format!(
                "rehearsal {id} was started by {}; only that token or an admin ends it",
                running.requested_by
            ),
        );
    }
    let record = crate::rehearsal::finished_record(&running, finish, now_unix_ms(), lease_gone);
    match council
        .write(crate::council::RaftRequest::Rehearsal(Box::new(
            record.clone(),
        )))
        .await
    {
        Ok(crate::council::CouncilResponse::Refused { reason }) => {
            return refuse(StatusCode::CONFLICT, reason);
        }
        Ok(_) => {}
        Err(error) => {
            return refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("could not record the rehearsal: {error}"),
            );
        }
    }
    let (severity, words, code) = match &record.outcome {
        Outcome::Passed => (
            crate::bun::events::EventSeverity::Info,
            "passed".to_string(),
            None,
        ),
        Outcome::Failed { code, reason } => (
            crate::bun::events::EventSeverity::Warning,
            format!("failed ({code}): {reason}"),
            Some(code.clone()),
        ),
        Outcome::Running => (
            crate::bun::events::EventSeverity::Info,
            "is running".to_string(),
            None,
        ),
    };
    let mut details = std::collections::BTreeMap::from([
        ("rehearsal".to_string(), record.id.clone()),
        (
            "cleanup".to_string(),
            match &record.cleanup {
                crate::rehearsal::Cleanup::Confirmed => "confirmed",
                crate::rehearsal::Cleanup::Pending => "pending",
                crate::rehearsal::Cleanup::Unconfirmed { .. } => "unconfirmed",
            }
            .to_string(),
        ),
    ]);
    if let Some(code) = code {
        details.insert("failure".to_string(), code);
    }
    if let Some(point) = record.recovery_point_unix_ms() {
        details.insert("recovery_point_unix_ms".to_string(), point.to_string());
    }
    record_caller_action(
        &state,
        auth.as_deref(),
        CallerAction {
            kind: crate::bun::events::EventKind::Rehearsal,
            severity,
            action: "rehearsal.finished",
            app: Some(record.app.clone()),
            namespace: Some(record.namespace.clone()),
            node: record.node.clone(),
            details,
            message: crate::rehearsal::clip(&format!(
                "rehearsal {} of {app_id} {words}",
                record.id
            )),
        },
    )
    .await;
    Json(record).into_response()
}

/// `GET /v1/rehearsals` — every kept rehearsal the caller may read, newest
/// first, each as a reader should see it (one whose runner stopped reads as
/// abandoned once its lease is gone).
pub(super) async fn rehearsals_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
) -> Response {
    let Some(council) = &state.council else {
        return Json(RehearsalListing {
            rehearsals: Vec::new(),
        })
        .into_response();
    };
    let now = now_unix_ms();
    let mut rehearsals: Vec<_> = council
        .read_desired(|desired| {
            desired
                .rehearsals
                .by_app
                .values()
                .flatten()
                .map(|record| record.as_seen(&desired.test_leases, now))
                .collect()
        })
        .await;
    rehearsals.retain(|record| {
        crate::sesame::auth::authorize_scoped(auth.as_deref(), &record.app, &record.namespace)
            .is_ok()
    });
    rehearsals.sort_by_key(|record| std::cmp::Reverse(record.started_at_unix_ms));
    Json(RehearsalListing { rehearsals }).into_response()
}
