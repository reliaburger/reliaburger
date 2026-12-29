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

/// One cut per app, and one stream per app and volume, at a time on this
/// node: a standby that retries while its last ask still runs gets a
/// `409` instead of a second snapshot or a second `btrfs send`.
struct InFlight(String);

static IN_FLIGHT: std::sync::LazyLock<std::sync::Mutex<std::collections::BTreeSet<String>>> =
    std::sync::LazyLock::new(Default::default);

impl InFlight {
    /// Claim `key`, or `None` while another request holds it.
    // A `std::sync::Mutex` held for one set insert, never across an
    // `.await`.
    fn claim(key: String) -> Option<Self> {
        let mut held = IN_FLIGHT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // No guard is built for a refused claim: it would drop at once,
        // take the lock held here, and release the claim it lost to.
        if !held.insert(key.clone()) {
            return None;
        }
        Some(Self(key))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        IN_FLIGHT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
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
    // A moved or failed-over volume this node hasn't made live yet isn't the
    // app's: whatever is at its live path would be cut as if it were
    // (review of #3292, M2).
    if let Some(node) = state.node_name.as_deref()
        && crate::moves::serving::not_live(node, &namespace, &app)
    {
        return refuse(
            StatusCode::CONFLICT,
            format!(
                "{}'s volume isn't live on this node yet (its move or failover is still making \
                 it so); ask again shortly",
                order.app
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
    let Some(_busy) = InFlight::claim(format!("cut {} {}", order.home, order.app)) else {
        return refuse(
            StatusCode::CONFLICT,
            format!("a cut of {} is being taken already", order.app),
        );
    };
    let interval_ms = order.interval_ms;
    let taken = tokio::task::spawn_blocking(move || {
        use crate::standby::copy::{CopyError, cut_name, floor_refusal_at, parse_cut_name};
        // A standby retrying a copy gets the cut it failed to receive,
        // while it's within an interval, rather than another every time.
        let not_before = now_unix_ms().saturating_sub(interval_ms);
        if let Some(taken) =
            cuts.reusable(&namespace, &app, &volumes, generation, recorded, not_before)
        {
            let sequence = parse_cut_name(&taken.name).map_or(0, |(_, sequence)| sequence);
            let volumes = crate::standby::copy::TakenVolumes {
                ids: taken.volume_ids,
                owners: taken.volume_owners,
            };
            return Ok((taken.name, sequence, taken.taken_at_unix_ms, volumes));
        }
        if let Some(full) = floor_refusal_at(cuts.root())? {
            return Err(CopyError::Full(full));
        }
        let sequence = cuts.next_sequence(&namespace, &app, &volumes, generation, recorded)?;
        let name = cut_name(generation, sequence);
        let taken_at_unix_ms = now_unix_ms();
        let taken = cuts.take(&namespace, &app, &volumes, &name)?;
        cuts.mark_taken(&namespace, &app, &name, taken_at_unix_ms, &taken)?;
        Ok::<_, CopyError>((name, sequence, taken_at_unix_ms, taken))
    })
    .await;
    match taken {
        Ok(Ok((name, sequence, taken_at_unix_ms, volumes))) => Json(CutTaken {
            name,
            sequence,
            taken_at_unix_ms,
            epoch: order.epoch,
            volume_ids: volumes.ids,
            volume_owners: volumes.owners,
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
    // Before the first cut of a generation a failover started, the parent
    // may be the cut it activated, which this node holds as the old
    // standby, not as a cut of its own (#2114).
    let base = parent.filter(|parent| {
        order.last_cut.is_none()
            && order
                .base
                .as_ref()
                .is_some_and(|base| &base.name == *parent)
    });
    let home_cuts = crate::standby::copy::HomeCuts::new(&volumes_dir);
    // After a cancelled move, the base is one of this node's own cuts.
    let held_base = base.and_then(|base| {
        crate::standby::copy::HeldCuts::new(&volumes_dir)
            .path(namespace, app, volume, base)
            .ok()
            .filter(|held| held.is_dir())
    });
    let built = match held_base {
        Some(held) => home_cuts.send_args_against(namespace, app, volume, cut, &held),
        None => home_cuts.send_args(namespace, app, volume, cut, parent.map(String::as_str)),
    };
    let args = match built {
        Ok(args) => args,
        // The parent, as opposed to the cut: the standby sends for it whole.
        Err(error @ crate::standby::copy::CopyError::MissingParent(_)) => {
            let mut response = refuse(StatusCode::NOT_FOUND, error.to_string());
            response.headers_mut().insert(
                crate::standby::worker::MISSING_HEADER,
                axum::http::HeaderValue::from_static("parent"),
            );
            return response;
        }
        Err(error @ crate::standby::copy::CopyError::Missing(_)) => {
            return refuse(StatusCode::NOT_FOUND, error.to_string());
        }
        Err(error) => return refuse(StatusCode::BAD_REQUEST, error.to_string()),
    };
    let Some(busy) = InFlight::claim(format!("stream {} {} {volume}", order.home, order.app))
    else {
        return refuse(
            StatusCode::CONFLICT,
            format!("{volume} of {} is being sent already", order.app),
        );
    };
    match crate::standby::send::framed_send(&args) {
        // The claim lasts as long as the body: it's dropped with the stream.
        Ok(stream) => {
            axum::body::Body::from_stream(futures_util::StreamExt::map(stream, move |piece| {
                let _held = &busy;
                piece
            }))
            .into_response()
        }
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

#[cfg(test)]
mod tests {
    use super::InFlight;

    /// Review of #3268: one cut per app, and one stream per app and volume,
    /// at a time: a second ask while the first runs is refused, and the
    /// claim goes with the request.
    #[test]
    fn a_second_cut_or_stream_waits_for_the_first() {
        let first = InFlight::claim("test cut a default/db".to_string()).unwrap();
        assert!(InFlight::claim("test cut a default/db".to_string()).is_none());
        assert!(InFlight::claim("test cut a default/web".to_string()).is_some());
        drop(first);
        assert!(InFlight::claim("test cut a default/db".to_string()).is_some());
    }
}
