//! Cold moves (#657): the operator's commands, the listing, and the nodes'
//! reports to the leader.
//!
//! A request is admitted by the council, against desired state, so the API
//! only resolves which replica the operator means. Reports are the nodes'
//! own, under their service identity, and live in the leader's memory.

use super::*;

use crate::moves::node::NodeReports;
use crate::moves::{MoveCause, MoveChange, MoveCommand, MoveId, MoveListing, MoveRecord, Replica};

fn refuse(status: StatusCode, error: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": error.into() }))).into_response()
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

/// Which replica a move command means: the one named, or the app's only one.
fn resolve_replica(
    desired: &crate::council::types::DesiredState,
    command: &MoveCommand,
) -> Result<(Replica, crate::meat::NodeId), String> {
    let app = crate::meat::types::AppId::new(&command.app, &command.namespace);
    let placements = desired
        .scheduling
        .get(&app)
        .filter(|placements| !placements.is_empty())
        .ok_or_else(|| format!("app {app} has no replica placed anywhere"))?;
    let placement = match command.replica {
        Some(ordinal) => placements
            .iter()
            .find(|placement| placement.ordinal == ordinal)
            .ok_or_else(|| format!("app {app} has no replica {ordinal}"))?,
        None if placements.len() == 1 => &placements[0],
        None => {
            let mut replicas: Vec<String> = placements
                .iter()
                .map(|placement| format!("{} on {}", placement.ordinal, placement.node_id))
                .collect();
            replicas.sort();
            return Err(format!(
                "app {app} has {} replicas ({}); name one with --replica",
                placements.len(),
                replicas.join(", ")
            ));
        }
    };
    Ok((
        Replica {
            app,
            ordinal: placement.ordinal,
        },
        placement.node_id.clone(),
    ))
}

/// Whether gossip knows `node` as a live member. A node with no membership
/// view (a test harness) admits any name; the council still refuses a
/// retired one.
async fn is_member(state: &ApiState, node: &crate::meat::NodeId) -> bool {
    let Some(membership) = &state.membership else {
        return true;
    };
    membership
        .read()
        .await
        .iter()
        .any(|member| &member.node_id == node)
}

/// `POST /v1/moves` — move one replica to another node (admin only).
pub(super) async fn move_request_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    policy: Option<axum::Extension<crate::moves::serving::VolumeTransferPolicy>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(response) = authorize_cluster_admin(&state, auth.as_deref()).await {
        return response;
    }
    let command: MoveCommand = match serde_json::from_str(&body) {
        Ok(command) => command,
        Err(error) => return refuse(StatusCode::BAD_REQUEST, format!("invalid move: {error}")),
    };
    let Some(council) = &state.council else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "moves need a cluster; this node is standalone",
        );
    };
    if let Some(forwarded) = super::upgrade::forward_upgrade_to_leader(
        &state,
        council,
        directory.as_deref(),
        "/v1/moves",
        &headers,
        &body,
    )
    .await
    {
        return forwarded;
    }
    let resolved = council
        .read_desired(|desired| resolve_replica(desired, &command))
        .await;
    let (replica, source) = match resolved {
        Ok(resolved) => resolved,
        Err(reason) => return refuse(StatusCode::CONFLICT, reason),
    };
    let target = crate::meat::NodeId(command.to.clone());
    if !is_member(&state, &target).await {
        return refuse(
            StatusCode::CONFLICT,
            format!("node {target} isn't a member of this cluster"),
        );
    }
    let requested_by = auth
        .as_deref()
        .map_or_else(|| "operator".to_string(), |auth| auth.token_name.clone());
    let change = MoveChange::Request {
        replica: replica.clone(),
        source,
        target,
        mode: command.mode,
        requested_by,
        cause: MoveCause::Operator,
        // The leader's own view: a cluster with node certificates, or this
        // node's development opt-in (#657 step 2 review, S2-4).
        transport: crate::moves::serving::VolumeTransferPolicy::transport(
            policy.as_deref(),
            state.cluster_http.scheme() == "https",
        ),
        at_unix_ms: now_unix_ms(),
    };
    match council
        .write(crate::council::RaftRequest::Move(Box::new(change)))
        .await
    {
        Ok(crate::council::CouncilResponse::Refused { reason }) => {
            refuse(StatusCode::CONFLICT, reason)
        }
        Ok(_) => {
            let record = council
                .read_desired(|desired| desired.moves.live_for(&replica).cloned())
                .await;
            match record {
                Some(record) => Json(record).into_response(),
                None => refuse(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "the move was committed but isn't in flight any more; see `relish move status`",
                ),
            }
        }
        Err(error) => refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("could not record the move: {error}"),
        ),
    }
}

/// `GET /v1/moves` — every move in flight and the last ones that ended,
/// newest first.
pub(super) async fn moves_handler(State(state): State<ApiState>) -> Response {
    let Some(council) = &state.council else {
        return Json(MoveListing { moves: Vec::new() }).into_response();
    };
    let mut moves: Vec<MoveRecord> = council
        .read_desired(|desired| desired.moves.records.values().cloned().collect())
        .await;
    moves.reverse();
    Json(MoveListing { moves }).into_response()
}

/// `POST /v1/moves/{id}/cancel` — cancel a move before activation (admin
/// only). After activation the target's copy is the current one, and the
/// council refuses.
pub(super) async fn move_cancel_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authorize_cluster_admin(&state, auth.as_deref()).await {
        return response;
    }
    let id: MoveId = match id.parse() {
        Ok(id) => id,
        Err(reason) => return refuse(StatusCode::BAD_REQUEST, reason),
    };
    let Some(council) = &state.council else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "moves need a cluster; this node is standalone",
        );
    };
    let path = format!("/v1/moves/{id}/cancel");
    if let Some(forwarded) = super::upgrade::forward_upgrade_to_leader(
        &state,
        council,
        directory.as_deref(),
        &path,
        &headers,
        "",
    )
    .await
    {
        return forwarded;
    }
    let by = auth
        .as_deref()
        .map_or_else(|| "an operator".to_string(), |auth| auth.token_name.clone());
    let change = MoveChange::Cancel {
        id,
        reason: format!("cancelled by {by}"),
        at_unix_ms: now_unix_ms(),
    };
    match council
        .write(crate::council::RaftRequest::Move(Box::new(change)))
        .await
    {
        Ok(crate::council::CouncilResponse::Refused { reason }) => {
            refuse(StatusCode::CONFLICT, reason)
        }
        Ok(_) => Json(serde_json::json!({ "status": "cancelled", "id": id })).into_response(),
        Err(error) => refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("could not cancel the move: {error}"),
        ),
    }
}

/// `POST /v1/moves/{id}/resolve` — release a move's hold on its replica
/// after activation (admin only): a move that needs recovery, or one stuck
/// waiting on its target. The replica stays where it's placed, and ordinary
/// scheduling takes it from there.
pub(super) async fn move_resolve_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authorize_cluster_admin(&state, auth.as_deref()).await {
        return response;
    }
    let id: MoveId = match id.parse() {
        Ok(id) => id,
        Err(reason) => return refuse(StatusCode::BAD_REQUEST, reason),
    };
    let Some(council) = &state.council else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "moves need a cluster; this node is standalone",
        );
    };
    let path = format!("/v1/moves/{id}/resolve");
    if let Some(forwarded) = super::upgrade::forward_upgrade_to_leader(
        &state,
        council,
        directory.as_deref(),
        &path,
        &headers,
        "",
    )
    .await
    {
        return forwarded;
    }
    let by = auth
        .as_deref()
        .map_or_else(|| "an operator".to_string(), |auth| auth.token_name.clone());
    let change = MoveChange::Resolve {
        id,
        reason: format!("resolved by {by}"),
        at_unix_ms: now_unix_ms(),
    };
    match council
        .write(crate::council::RaftRequest::Move(Box::new(change)))
        .await
    {
        Ok(crate::council::CouncilResponse::Refused { reason }) => {
            refuse(StatusCode::CONFLICT, reason)
        }
        Ok(_) => Json(serde_json::json!({ "status": "released", "id": id })).into_response(),
        Err(error) => refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("could not resolve the move: {error}"),
        ),
    }
}

/// `POST /v1/moves/report` — a node tells the leader what it has done
/// about its moves. A node speaks only for itself.
pub(super) async fn move_report_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    peer: Option<axum::Extension<crate::sesame::renewal::TlsPeerCertificate>>,
    State(state): State<ApiState>,
    Json(posted): Json<NodeReports>,
) -> Response {
    // A credential-free development cluster has no service token to send;
    // its nodes report unauthenticated, as rollout failures do, and the
    // leader's plan still takes a report only from the move's own source or
    // target.
    let credential_free =
        super::internal::credential_free_development_cluster(auth.as_deref(), &state).await;
    if !credential_free && let Err(response) = crate::sesame::auth::require_system(auth.as_deref())
    {
        return response;
    }
    let Some(council) = &state.council else {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "not running in cluster mode",
        );
    };
    if let Err(response) =
        super::addresses::authorise_node(&state, council, peer.as_deref(), &posted.node).await
    {
        return response;
    }
    if posted
        .reports
        .iter()
        .any(|report| report.node().0 != posted.node)
    {
        return refuse(
            StatusCode::FORBIDDEN,
            "a move report must name the node that sends it",
        );
    }
    if !crate::bun::leadership::leads(council).await {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "move reports go to the current leader",
        );
    }
    // Keep only what a move that holds a replica can use, from the node its
    // kind must come from; anything else is refused, not stored.
    let records: Vec<MoveRecord> = council
        .read_desired(|desired| {
            desired
                .moves
                .records
                .values()
                .filter(|record| desired.moves.holds(&record.replica))
                .cloned()
                .collect()
        })
        .await;
    // A report about a move that has just ended, or from a node that isn't
    // the move's source (`Fenced`) or target (the rest), is dropped on its
    // own; the rest of the batch still counts.
    let total = posted.reports.len();
    let useful: Vec<_> = posted
        .reports
        .into_iter()
        .filter(|report| {
            records.iter().any(|record| {
                record.id == report.id() && crate::bun::moves::report_fits(report, record)
            })
        })
        .collect();
    let kept = useful.len();
    let mut reports = council.move_reports().lock().await;
    reports.extend(useful);
    crate::bun::moves::prune_reports(&mut reports, &records);
    Json(serde_json::json!({
        "status": "accepted",
        "kept": kept,
        "dropped": total - kept,
    }))
    .into_response()
}

/// What a target asks a source for, beyond the move.
#[derive(Debug, Clone)]
struct ChunkQuery {
    /// The volume's mount path in the app's spec.
    volume: String,
    /// The file's path inside the volume.
    path: String,
    /// Where to start.
    offset: u64,
    /// How many bytes at most.
    len: u64,
}

impl ChunkQuery {
    /// Read the query string's fields, after the caller is authorised.
    fn from_params(params: &std::collections::HashMap<String, String>) -> Result<Self, String> {
        let field = |name: &str| {
            params
                .get(name)
                .cloned()
                .ok_or_else(|| format!("missing `{name}`"))
        };
        let number = |name: &str| {
            field(name)?
                .parse::<u64>()
                .map_err(|_| format!("`{name}` isn't a number"))
        };
        Ok(Self {
            volume: field("volume")?,
            path: field("path")?,
            offset: number("offset")?,
            len: number("len")?,
        })
    }
}

/// The move a source serves its frozen volumes for, after checking it may:
/// the move carries volumes, this node is its source, the source has
/// fenced and stopped the replica (the move is past `SourceFenced` and not
/// yet activated), and over TLS the caller is the move's target. The
/// handler has already required the system principal.
// `Response` is large but it IS the HTTP reply to send on failure.
#[allow(clippy::result_large_err)]
async fn served_move(
    state: &ApiState,
    peer: Option<&crate::sesame::renewal::TlsPeerCertificate>,
    policy: Option<&crate::moves::serving::VolumeTransferPolicy>,
    id: &str,
) -> Result<(crate::moves::node::MoveOrder, std::path::PathBuf), Response> {
    // A volume is app data: it goes only to a peer that proves it is the
    // target, unless this node opted in for development (S2-4).
    let https = state.cluster_http.scheme() == "https";
    if peer.is_none()
        && !https
        && !crate::moves::serving::VolumeTransferPolicy::serves_unidentified(policy, https)
    {
        return Err(refuse(
            StatusCode::FORBIDDEN,
            "this node serves a moved volume only to a node certificate, and this cluster has \
             none; on a development cluster set `[security] allow_insecure_volume_transfer = \
             true` on every node",
        ));
    }
    let id: MoveId = id
        .parse()
        .map_err(|reason: String| refuse(StatusCode::BAD_REQUEST, reason))?;
    let Some(council) = &state.council else {
        return Err(refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "not running in cluster mode",
        ));
    };
    let Some(node) = state.node_name.as_deref() else {
        return Err(refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "this node has no name",
        ));
    };
    // The move as the leader last handed it to this node, its source; not
    // this node's own copy of the council's state, which a node outside the
    // council may not hold (#657 step 2 review, S2-5).
    let Some(order) = crate::moves::serving::outgoing(node, id) else {
        return Err(refuse(
            StatusCode::NOT_FOUND,
            format!("this node isn't the source of a move {id} it knows of"),
        ));
    };
    if order.volumes.is_empty()
        || !matches!(
            order.phase,
            crate::moves::MovePhase::SourceFenced | crate::moves::MovePhase::StateReady
        )
    {
        return Err(refuse(
            StatusCode::CONFLICT,
            format!(
                "move {id} is {}; its volumes aren't being carried now",
                order.phase
            ),
        ));
    }
    let Some(target) = order.peer.clone() else {
        return Err(refuse(
            StatusCode::CONFLICT,
            format!("move {id} names no target"),
        ));
    };
    super::addresses::authorise_node(state, council, peer, &target.0).await?;
    let volumes_dir = super::ask_agent(&state.cmd_tx, |response| AgentCommand::VolumesDir {
        response,
    })
    .await?;
    Ok((order, volumes_dir))
}

/// How long one `GET /v1/moves/{id}/volumes` waits for the hashing before
/// it answers "not yet". Short, so no request is held open for the minutes
/// a large volume takes to hash, and a target notices within it that its
/// move was cancelled; a volume hashed sooner is answered at once.
pub(crate) const MANIFEST_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// `GET /v1/moves/{id}/volumes` — the source's manifests of the replica's
/// managed volumes, its frozen cut, for the move's target (#657).
///
/// The first ask starts the hashing, as a job that belongs to the move
/// ([`crate::moves::serving::manifest_job`]). An ask the job doesn't answer
/// within [`MANIFEST_WAIT`] gets `202 Accepted` with the counts so far, and
/// the target asks again (#3138).
pub(super) async fn move_volumes_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    peer: Option<axum::Extension<crate::sesame::renewal::TlsPeerCertificate>>,
    policy: Option<axum::Extension<crate::moves::serving::VolumeTransferPolicy>>,
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Response {
    let credential_free =
        super::internal::credential_free_development_cluster(auth.as_deref(), &state).await;
    if !credential_free && let Err(response) = crate::sesame::auth::require_system(auth.as_deref())
    {
        return response;
    }
    let (order, volumes_dir) =
        match served_move(&state, peer.as_deref(), policy.as_deref(), &id).await {
            Ok(served) => served,
            Err(response) => return response,
        };
    let node = state.node_name.clone().unwrap_or_default();
    let id = order.id;
    let job = crate::moves::serving::manifest_job(&node, id, move |progress| {
        tokio::task::spawn_blocking(move || build_manifests(&volumes_dir, &order, &progress))
    });
    let Some(job) = job else {
        return refuse(
            StatusCode::NOT_FOUND,
            format!("this node isn't the source of a move {id} it knows of"),
        );
    };
    manifests_or_progress(job, MANIFEST_WAIT).await
}

/// The job's manifests if it ends within `wait`; otherwise `202 Accepted`
/// and how far the hashing is.
async fn manifests_or_progress(
    job: crate::moves::serving::ManifestJob,
    wait: std::time::Duration,
) -> Response {
    match tokio::time::timeout(wait, job.clone().built()).await {
        Ok(Ok(manifests)) => Json(manifests.as_ref()).into_response(),
        Ok(Err(reason)) => refuse(StatusCode::CONFLICT, reason),
        Err(_) => {
            let (bytes, entries, _) = job.progress().counts();
            (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({ "hashing": { "bytes": bytes, "entries": entries } })),
            )
                .into_response()
        }
    }
}

/// Build the manifest of every volume `order` carries, counting into
/// `progress`. Blocking I/O: hashes every byte.
fn build_manifests(
    volumes_dir: &std::path::Path,
    order: &crate::moves::node::MoveOrder,
    progress: &crate::moves::serving::HashProgress,
) -> Result<Vec<crate::moves::volume::VolumeManifest>, String> {
    order
        .volumes
        .iter()
        .map(|volume| {
            let live = crate::grill::volume::managed_host_path(
                volumes_dir,
                &order.replica.app.namespace,
                &order.replica.app.name,
                std::path::Path::new(volume),
            )
            .map_err(|error| error.to_string())?;
            // The record says what made the volume, and its size, which
            // the target makes its copy with (#657 step 3); a loop
            // volume must be mounted, or the walk would read the empty
            // mountpoint beneath it.
            let Some((backend, size_bytes)) =
                // One passing I/O error mustn't fail the source's answer
                // (#657 step 3 review re-check), as `vet` reads it.
                crate::cluster::move_guard::once_more_on_error(|| {
                    crate::grill::volume::recorded_volume(&live)
                })
                .map_err(|e| e.to_string())?
            else {
                return Err(format!(
                    "volume {volume} has no provisioning record, so this node can't tell \
                     what made it"
                ));
            };
            crate::grill::volume::VolumeManager::new(volumes_dir.to_path_buf())
                .prepare_move_source(&live)
                .map_err(|error| error.to_string())?;
            crate::moves::volume::build_manifest_watched(
                &live,
                order.id,
                order.epoch,
                volume,
                &mut |hashed| progress.count(hashed),
            )
            .map(|manifest| {
                manifest.shaped(
                    size_bytes,
                    backend == crate::grill::btrfs::VolumeBackend::LoopMount,
                )
            })
            .map_err(|error| error.to_string())
        })
        .collect()
}

/// `GET /v1/moves/{id}/volumes/chunk` — one chunk of one file of the
/// source's frozen copy, for the move's target (#657).
pub(super) async fn move_volume_chunk_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    peer: Option<axum::Extension<crate::sesame::renewal::TlsPeerCertificate>>,
    policy: Option<axum::Extension<crate::moves::serving::VolumeTransferPolicy>>,
    State(state): State<ApiState>,
    Path(id): Path<String>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let credential_free =
        super::internal::credential_free_development_cluster(auth.as_deref(), &state).await;
    if !credential_free && let Err(response) = crate::sesame::auth::require_system(auth.as_deref())
    {
        return response;
    }
    let query = match ChunkQuery::from_params(&params) {
        Ok(query) => query,
        Err(reason) => return refuse(StatusCode::BAD_REQUEST, reason),
    };
    let (record, volumes_dir) =
        match served_move(&state, peer.as_deref(), policy.as_deref(), &id).await {
            Ok(served) => served,
            Err(response) => return response,
        };
    if !record.volumes.contains(&query.volume) {
        return refuse(
            StatusCode::BAD_REQUEST,
            format!("{} isn't a volume move {} carries", query.volume, record.id),
        );
    }
    let read = tokio::task::spawn_blocking(move || {
        let live = crate::grill::volume::managed_host_path(
            &volumes_dir,
            &record.replica.app.namespace,
            &record.replica.app.name,
            std::path::Path::new(&query.volume),
        )
        .map_err(|error| std::io::Error::other(error.to_string()))?;
        crate::moves::volume::read_chunk(&live, &query.path, query.offset, query.len)
    })
    .await;
    match read {
        Ok(Ok(bytes)) => (
            [(axum::http::header::CONTENT_TYPE, "application/octet-stream")],
            bytes,
        )
            .into_response(),
        Ok(Err(error)) => refuse(StatusCode::BAD_REQUEST, error.to_string()),
        Err(error) => refuse(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}
