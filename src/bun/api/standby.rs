//! The standby copy's node-to-node endpoints (#2114).
//!
//! - `POST /v1/standby/cut`: the standby asks the home to take a cut (a
//!   read-only snapshot of each managed volume) of an app for its
//!   generation. Served by the home, to the standby the leader named.
//! - `GET /v1/standby/stream`: one volume's copy in a cut, as a framed
//!   `btrfs send` stream, against a parent when one is named. Served by the
//!   home, to the same standby.
//!
//! Neither names the app in its path: they're node-to-node, for the system
//! principal only, and never a tenant's per-app routes.
//! - `POST /v1/standby/report`: the standby tells the leader it holds a cut
//!   whole; the leader records it.
//!
//! A volume is app data, so the home serves it only to the node the
//! leader's last order names, proven by its node certificate, the rule a
//! move's source follows (#657 step 2, S2-4 and S2-5).

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::ApiState;
use crate::bun::agent::AgentCommand;
use crate::meat::types::AppId;
use crate::standby::node::StandbyOrder;
use crate::standby::worker::{CutReport, CutRequest, CutTaken};

fn refuse(status: StatusCode, error: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": error.into() }))).into_response()
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

/// The order this node serves `app`'s cuts from, after checking it may: it
/// is the app's home in the leader's last order, and over TLS the caller is
/// the order's standby. The handler has already required the system
/// principal.
// `Response` is large but it IS the HTTP reply to send on failure.
#[allow(clippy::result_large_err)]
async fn served_order(
    state: &ApiState,
    peer: Option<&crate::sesame::renewal::TlsPeerCertificate>,
    policy: Option<&crate::moves::serving::VolumeTransferPolicy>,
    namespace: &str,
    app: &str,
) -> Result<(StandbyOrder, std::path::PathBuf), Response> {
    let https = state.cluster_http.scheme() == "https";
    if peer.is_none()
        && !https
        && !crate::moves::serving::VolumeTransferPolicy::serves_unidentified(policy, https)
    {
        return Err(refuse(
            StatusCode::FORBIDDEN,
            "this node serves a standby copy only to a node certificate, and this cluster has \
             none; on a development cluster set `[security] allow_insecure_volume_transfer = \
             true` on every node",
        ));
    }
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
    let app_id = AppId::new(app, namespace);
    let Some(order) =
        crate::standby::node::order(node, &app_id).filter(|order| order.home.0 == node)
    else {
        return Err(refuse(
            StatusCode::NOT_FOUND,
            format!("this node isn't the home of a standby of {app_id} it knows of"),
        ));
    };
    super::addresses::authorise_node(state, council, peer, &order.node.0).await?;
    let volumes_dir = super::ask_agent(&state.cmd_tx, |response| AgentCommand::VolumesDir {
        response,
    })
    .await?;
    Ok((order, volumes_dir))
}

/// `POST /v1/standby/cut` — take a cut for the standby.
pub(super) async fn standby_cut_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    peer: Option<axum::Extension<crate::sesame::renewal::TlsPeerCertificate>>,
    policy: Option<axum::Extension<crate::moves::serving::VolumeTransferPolicy>>,
    State(state): State<ApiState>,
    Json(request): Json<CutRequest>,
) -> Response {
    let (namespace, app) = (request.app.namespace.clone(), request.app.name.clone());
    let credential_free =
        super::internal::credential_free_development_cluster(auth.as_deref(), &state).await;
    if !credential_free && let Err(response) = crate::sesame::auth::require_system(auth.as_deref())
    {
        return response;
    }
    let (order, volumes_dir) =
        match served_order(&state, peer.as_deref(), policy.as_deref(), &namespace, &app).await {
            Ok(served) => served,
            Err(response) => return response,
        };
    if request.generation != order.generation {
        return refuse(
            StatusCode::CONFLICT,
            format!(
                "{}'s standby is at generation {} here, not {}",
                order.app, order.generation, request.generation
            ),
        );
    }
    let cuts = crate::standby::copy::HomeCuts::new(&volumes_dir);
    let (generation, volumes) = (order.generation, order.volumes.clone());
    let recorded = order
        .last_cut
        .as_ref()
        .filter(|cut| {
            crate::standby::copy::parse_cut_name(&cut.name)
                .map(|(cut_generation, _)| cut_generation)
                == Some(generation)
        })
        .map(|cut| cut.sequence);
    let taken = tokio::task::spawn_blocking(move || {
        let sequence = cuts.next_sequence(&namespace, &app, &volumes, generation, recorded)?;
        let name = crate::standby::copy::cut_name(generation, sequence);
        let taken_at_unix_ms = now_unix_ms();
        cuts.take(&namespace, &app, &volumes, &name)?;
        Ok::<_, crate::standby::copy::CopyError>((name, sequence, taken_at_unix_ms))
    })
    .await;
    match taken {
        Ok(Ok((name, sequence, taken_at_unix_ms))) => Json(CutTaken {
            name,
            sequence,
            taken_at_unix_ms,
            epoch: order.epoch,
        })
        .into_response(),
        Ok(Err(error)) => refuse(StatusCode::CONFLICT, error.to_string()),
        Err(error) => refuse(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

/// `GET /v1/standby/stream?namespace=..&app=..&cut=..&volume=..[&parent=..]`
/// — one volume's copy in a cut, framed ([`crate::standby::frame`]). A send
/// that fails ends the body without its trailer, so the standby can't take
/// it for whole.
pub(super) async fn standby_stream_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    peer: Option<axum::Extension<crate::sesame::renewal::TlsPeerCertificate>>,
    policy: Option<axum::Extension<crate::moves::serving::VolumeTransferPolicy>>,
    State(state): State<ApiState>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let credential_free =
        super::internal::credential_free_development_cluster(auth.as_deref(), &state).await;
    if !credential_free && let Err(response) = crate::sesame::auth::require_system(auth.as_deref())
    {
        return response;
    }
    let (Some(namespace), Some(app), Some(cut), Some(volume)) = (
        params.get("namespace"),
        params.get("app"),
        params.get("cut"),
        params.get("volume"),
    ) else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "missing `namespace`, `app`, `cut` or `volume`",
        );
    };
    let parent = params.get("parent");
    let (order, volumes_dir) =
        match served_order(&state, peer.as_deref(), policy.as_deref(), namespace, app).await {
            Ok(served) => served,
            Err(response) => return response,
        };
    if !order.volumes.contains(volume) {
        return refuse(
            StatusCode::BAD_REQUEST,
            format!("{volume} isn't a managed volume of {}", order.app),
        );
    }
    if crate::standby::copy::parse_cut_name(cut).map(|(generation, _)| generation)
        != Some(order.generation)
    {
        return refuse(
            StatusCode::CONFLICT,
            format!(
                "cut {cut:?} isn't of {}'s generation {}",
                order.app, order.generation
            ),
        );
    }
    let args = match crate::standby::copy::HomeCuts::new(&volumes_dir).send_args(
        namespace,
        app,
        volume,
        cut,
        parent.map(String::as_str),
    ) {
        Ok(args) => args,
        Err(error @ crate::standby::copy::CopyError::Missing(_)) => {
            return refuse(StatusCode::NOT_FOUND, error.to_string());
        }
        Err(error) => return refuse(StatusCode::BAD_REQUEST, error.to_string()),
    };
    match crate::standby::send::framed_send(&args) {
        Ok(stream) => axum::body::Body::from_stream(stream).into_response(),
        Err(error) => refuse(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

/// `POST /v1/standby/report` — a standby holds a cut whole. The leader
/// records it, if the node is still the app's standby at that generation.
pub(super) async fn standby_report_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    peer: Option<axum::Extension<crate::sesame::renewal::TlsPeerCertificate>>,
    State(state): State<ApiState>,
    Json(report): Json<CutReport>,
) -> Response {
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
        super::addresses::authorise_node(&state, council, peer.as_deref(), &report.node).await
    {
        return response;
    }
    if !crate::bun::leadership::leads(council).await {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "standby reports go to the current leader",
        );
    }
    let change = crate::standby::StandbyChange::Cut {
        app: report.app,
        generation: report.generation,
        node: crate::meat::NodeId(report.node),
        cut: report.cut,
        at_unix_ms: now_unix_ms(),
    };
    let written = council
        .write_within(
            std::time::Duration::from_secs(3),
            crate::council::RaftRequest::Standby(Box::new(change)),
        )
        .await;
    match written {
        Ok(crate::council::CouncilResponse::Refused { reason }) => {
            refuse(StatusCode::CONFLICT, reason)
        }
        Ok(_) => Json(serde_json::json!({ "status": "recorded" })).into_response(),
        Err(error) => refuse(StatusCode::SERVICE_UNAVAILABLE, error.to_string()),
    }
}
