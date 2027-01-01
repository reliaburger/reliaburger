//! Cold moves (#657): the operator's commands, the listing, and the nodes'
//! reports to the leader.
//!
//! A request is admitted by the council, against desired state, so the API
//! only resolves which replica the operator means. Reports are the nodes'
//! own, under their service identity, and live in the leader's memory.

use super::node_info::{DESIRED_APPS_FORWARDED_HEADER, LeaderRead, read_from_leader};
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
    capacity: Option<axum::Extension<crate::cluster::capacity::CapacityAdmission>>,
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
    // Only the leader's scheduler sees the target's labels, capabilities
    // and capacity, so it judges the fit (#3099). A node with no scheduler
    // (a test harness) skips the check; the move's deadlines still cover a
    // target that can't start the replica.
    if let Some(capacity) = capacity {
        use crate::cluster::capacity::MoveFitError;
        match capacity.move_fit(&replica.app, &target).await {
            Ok(()) => {}
            Err(error @ MoveFitError::Unavailable(_)) => {
                return refuse(StatusCode::SERVICE_UNAVAILABLE, error.to_string());
            }
            Err(error) => return refuse(StatusCode::CONFLICT, error.to_string()),
        }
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
        council_id: format!("{:032x}", rand::random::<u128>()),
        restore: None,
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

/// `POST /v1/volumes/failover` — fail a standby-protected app over onto its
/// standby now, on the operator's word that its home is off (admin only,
/// #2114). It skips gossip's two minutes, never the writer lease's wait
/// (counted from the home's last grant or this leader's takeover); it's
/// refused while gossip sees the home alive or suspect, unless the standby
/// is alive and says it can fence the app, and needs `yes`.
pub(super) async fn volumes_failover_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    known: Option<axum::Extension<super::KnownMembers>>,
    timings: Option<axum::Extension<crate::moves::writer_lease::FailoverTimings>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    use crate::mustard::state::NodeState;
    if let Err(response) = authorize_cluster_admin(&state, auth.as_deref()).await {
        return response;
    }
    let command: crate::standby::failover::FailoverCommand = match serde_json::from_str(&body) {
        Ok(command) => command,
        Err(error) => {
            return refuse(
                StatusCode::BAD_REQUEST,
                format!("invalid failover: {error}"),
            );
        }
    };
    if !command.yes {
        return refuse(
            StatusCode::BAD_REQUEST,
            "a failover by hand doesn't wait for gossip's two minutes: confirm with --yes that \
             the home is powered off, not paused or cut off",
        );
    }
    let Some(council) = &state.council else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "failover needs a cluster; this node is standalone",
        );
    };
    if let Some(forwarded) = super::upgrade::forward_upgrade_to_leader(
        &state,
        council,
        directory.as_deref(),
        "/v1/volumes/failover",
        &headers,
        &body,
    )
    .await
    {
        return forwarded;
    }
    let app = crate::meat::types::AppId::new(&command.app, &command.namespace);
    let to = command.to.clone().map(crate::meat::NodeId);
    let planned = council
        .read_desired(|desired| crate::standby::failover::manual(desired, &app, to.as_ref()))
        .await;
    let mut change = match planned {
        Ok(change) => change,
        Err(refusal) => return refuse(StatusCode::CONFLICT, refusal.to_string()),
    };
    // The operator's word skips gossip's wait, never the lease's: the home
    // must be gone in gossip's own roster, and the standby there.
    let Some(known) = known else {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "this node has no gossip roster to check the home against; ask again in a few \
             seconds",
        );
    };
    match known.state_of(&change.from).await {
        Some(NodeState::Dead | NodeState::Left) => {}
        Some(other) => {
            let word = match other {
                NodeState::Alive => "alive",
                _ => "suspect",
            };
            return refuse(
                StatusCode::CONFLICT,
                format!(
                    "gossip sees {} {word}: a failover now could leave the app running on two \
                     nodes. Power it off and wait for gossip to call it dead, or move the app \
                     with `relish move`",
                    change.from
                ),
            );
        }
        // Gossip forgets a dead member a minute after declaring it dead, so
        // a leader started since has never heard of it: it's gone, as far as
        // gossip can say, and the lease's wait below, counted from this
        // leader's takeover, is what keeps a home it can't see from writing
        // beside the standby (re-check of #3292).
        None => {
            let retired = council
                .read_desired(|desired| {
                    desired
                        .security_state
                        .crl
                        .retired_nodes
                        .contains_key(&change.from.0)
                })
                .await;
            if retired {
                return refuse(
                    StatusCode::CONFLICT,
                    format!(
                        "{} is retired, so its volume was released with it; there's nothing \
                         to fail over from",
                        change.from
                    ),
                );
            }
        }
    }
    if known.state_of(&change.to).await != Some(NodeState::Alive) {
        return refuse(
            StatusCode::CONFLICT,
            format!(
                "the standby {} isn't alive in gossip, so nothing could start the app there",
                change.to
            ),
        );
    }
    // Never onto a node that says it can't stop the app if its owner dies
    // (#3284).
    let fencing = super::node_info::fencing_now(&state);
    let target = crate::standby::failover::TargetFencing::of(&fencing, &change.to);
    if let Some(reason) = target.reason(&change.to) {
        let why = if reason.waits_for_report() {
            // A leader that has just taken over hears each node afresh
            // (#3363).
            format!(
                "{} hasn't reported to this leader yet whether it can stop the app if its \
                 workload owner dies, as its writer lease needs; a new leader hears every \
                 node within seconds, so try again shortly",
                change.to
            )
        } else {
            format!("{reason}, so the app can't run there under its writer lease")
        };
        return refuse(StatusCode::CONFLICT, why);
    }
    change.requested_by = auth
        .as_deref()
        .map_or_else(|| "operator".to_string(), |auth| auth.token_name.clone());
    change.at_unix_ms = now_unix_ms();
    let replica = change.replica();
    let timings = timings.map(|timings| timings.0).unwrap_or_default();
    let bound = timings.lease.saturating_add(timings.margin);
    match crate::bun::failover::commit(council, change, bound).await {
        Ok(crate::moves::writer_lease::FailoverOutcome::Applied) => {
            let record = council
                .read_desired(|desired| desired.moves.latest_for(&replica).cloned())
                .await;
            match record {
                Some(record) => Json(record).into_response(),
                None => refuse(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "the failover was committed but has no record; see `relish move status`",
                ),
            }
        }
        Ok(_) => refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "the failover was proposed but its outcome isn't known yet: it may still commit, \
             even after a leader change. `relish move status` lists it once it has; don't ask \
             again until it says",
        ),
        Err(reason) => refuse(StatusCode::CONFLICT, reason),
    }
}

/// What the council says about an app a restore names (#2115), read from
/// desired state alone.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RestoreSubject {
    /// The replica the restore hands its volumes to.
    replica: Replica,
    /// Where its volumes live now: its placement, or with none the node it
    /// last ran on; `None` for an app that never ran on this cluster.
    home: Option<crate::meat::NodeId>,
    /// Whether it's placed somewhere (and not stopped).
    placed: bool,
    /// Whether it's stopped.
    stopped: bool,
    /// The archives, each with the size the spec gives its volume now.
    archives: Vec<crate::moves::RestoreArchive>,
    /// Whether the app has a standby, so its target must be able to
    /// enforce its writer lease (#2114).
    standby: bool,
}

/// Read what a restore needs of its app. The council admits the request;
/// this only finds the replica and its home, and refuses an app it can't
/// read.
fn restore_subject(
    desired: &crate::council::types::DesiredState,
    command: &crate::moves::RestoreCommand,
) -> Result<RestoreSubject, String> {
    let app = crate::meat::types::AppId::new(&command.app, &command.namespace);
    let spec = desired
        .apps
        .get(&app)
        .ok_or_else(|| format!("app {app} doesn't exist; apply it first, stopped if you like"))?;
    let placement = desired
        .scheduling
        .get(&app)
        .and_then(|placements| placements.first())
        .cloned();
    let stopped = desired.stopped_apps.contains(&app);
    let home = placement
        .as_ref()
        .map(|placement| placement.node_id.clone())
        .or_else(|| {
            crate::cluster::orchestrate::volume_homes(desired, &app, spec)
                .into_iter()
                .next()
        });
    let size_of = |volume: &str| {
        spec.volumes
            .iter()
            .find(|declared| {
                declared.source.is_none() && declared.path == std::path::Path::new(volume)
            })
            .and_then(|declared| declared.size.as_deref())
            .and_then(|size| crate::grill::volume::parse_volume_size(size).ok())
    };
    let archives = command
        .archives
        .iter()
        .map(|choice| crate::moves::RestoreArchive {
            volume: choice.volume.clone(),
            manifest: choice.manifest.clone(),
            size_bytes: size_of(&choice.volume),
        })
        .collect();
    let placed = placement.is_some();
    Ok(RestoreSubject {
        replica: Replica {
            app,
            ordinal: placement.map_or(0, |placement| placement.ordinal),
        },
        home,
        placed: !stopped && placed,
        stopped,
        archives,
        standby: spec.standby.is_some(),
    })
}

/// Why a restore can't go ahead on what gossip says of the app's home and
/// the operator's statement about it, if it can't (#3265 review). Gossip
/// can't tell a dead home from a cut-off one that still runs the app and
/// takes writes, so going on without the home's fence needs the operator's
/// word that the home is powered off (`--node-is-off`), naming the home; a
/// home gossip still sees isn't off, and a running app on a live home must
/// be stopped first.
fn restore_statement_problem(
    app: &crate::meat::types::AppId,
    home: Option<&crate::meat::NodeId>,
    home_seen: bool,
    placed: bool,
    node_is_off: Option<&str>,
) -> Option<String> {
    let flag = crate::moves::restore::node_is_off_flag();
    if let Some(named) = node_is_off {
        let Some(home) = home else {
            return Some(format!(
                "{flag} names {named}, but app {app} has no home in this cluster"
            ));
        };
        if home.0 != named {
            return Some(format!(
                "{flag} names {named}, but app {app}'s home is {home}"
            ));
        }
        if home_seen {
            return Some(format!(
                "{named} is a live member of the cluster, so it isn't powered off"
            ));
        }
        return None;
    }
    let home = home?;
    if !home_seen {
        return Some(format!(
            "app {app}'s home {home} can't be seen by gossip, but a node cut off from the \
             cluster may still run the app and take writes; if {home} is powered off, say so \
             with {flag} {home}"
        ));
    }
    placed.then(|| {
        format!(
            "app {app} runs on {home}, which is alive; stop it first (`relish stop {} -n {}`), \
             so nothing writes to the volume the restore replaces",
            app.name, app.namespace
        )
    })
}

/// The nodes a restore could go to when the operator names none, best
/// first: live members, not cordoned or retired, with the fewest
/// placements, then by name.
fn restore_candidates(
    desired: &crate::council::types::DesiredState,
    members: &[crate::meat::NodeId],
) -> Vec<crate::meat::NodeId> {
    let placements_on = |node: &crate::meat::NodeId| {
        desired
            .scheduling
            .values()
            .flatten()
            .filter(|placement| &placement.node_id == node)
            .count()
    };
    let mut candidates: Vec<_> = members
        .iter()
        .filter(|node| {
            !desired.cordons.is_cordoned(&node.0)
                && !desired
                    .security_state
                    .crl
                    .retired_nodes
                    .contains_key(&node.0)
        })
        .cloned()
        .collect();
    candidates.sort_by(|a, b| placements_on(a).cmp(&placements_on(b)).then(a.cmp(b)));
    candidates.dedup();
    candidates
}

/// `POST /v1/moves/restore` — restore an app's volumes from archives in an
/// object store onto a node, as a cold move whose source is the archive
/// (admin only, #2115). Refused while the app runs on a live node: stop it
/// first.
pub(super) async fn restore_request_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    capacity: Option<axum::Extension<crate::cluster::capacity::CapacityAdmission>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(response) = authorize_cluster_admin(&state, auth.as_deref()).await {
        return response;
    }
    let command: crate::moves::RestoreCommand = match serde_json::from_str(&body) {
        Ok(command) => command,
        Err(error) => {
            return refuse(StatusCode::BAD_REQUEST, format!("invalid restore: {error}"));
        }
    };
    // Checked before anything is stored, or forwarded: the council's
    // moves are readable by any token.
    let source = crate::moves::RestoreSource {
        from: command.from.clone(),
        archives: command
            .archives
            .iter()
            .map(|choice| crate::moves::RestoreArchive {
                volume: choice.volume.clone(),
                manifest: choice.manifest.clone(),
                size_bytes: None,
            })
            .collect(),
        failure: None,
        home_off: command.node_is_off.clone(),
        app_stopped: false,
        writer_lease_until_unix_ms: None,
    };
    if let Err(reason) = crate::moves::restore::check_source(&source) {
        return refuse(
            StatusCode::BAD_REQUEST,
            format!("invalid restore: {reason}"),
        );
    }
    let Some(council) = &state.council else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "restores need a cluster; this node is standalone",
        );
    };
    if let Some(forwarded) = super::upgrade::forward_upgrade_to_leader(
        &state,
        council,
        directory.as_deref(),
        "/v1/moves/restore",
        &headers,
        &body,
    )
    .await
    {
        return forwarded;
    }
    let subject = match council
        .read_desired(|desired| restore_subject(desired, &command))
        .await
    {
        Ok(subject) => subject,
        Err(reason) => return refuse(StatusCode::CONFLICT, reason),
    };
    let home_seen = match &subject.home {
        Some(home) => is_member(&state, home).await,
        None => true,
    };
    if let Some(problem) = restore_statement_problem(
        &subject.replica.app,
        subject.home.as_ref(),
        home_seen,
        subject.placed,
        command.node_is_off.as_deref(),
    ) {
        return refuse(StatusCode::CONFLICT, problem);
    }
    // Only the scheduler's fit check knows whether a target can enforce
    // a standby app's writer lease (`NoWriterLease`), so without it such a
    // restore is refused, never let through unchecked (#2114).
    if capacity.is_none() && subject.standby {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "app {} has a standby, so its restore's target{} must be able to enforce its \
                 writer lease, and this node can't ask the scheduler which nodes can; ask again \
                 in a few seconds",
                subject.replica.app,
                command
                    .to
                    .as_deref()
                    .map_or_else(String::new, |to| format!(" {to}"))
            ),
        );
    }
    let fits = async |target: &crate::meat::NodeId| match &capacity {
        Some(capacity) => capacity.move_fit(&subject.replica.app, target).await,
        None => Ok(()),
    };
    let target = match &command.to {
        Some(to) => {
            let target = crate::meat::NodeId(to.clone());
            if !is_member(&state, &target).await {
                return refuse(
                    StatusCode::CONFLICT,
                    format!("node {target} isn't a live member of this cluster"),
                );
            }
            if let Err(error) = fits(&target).await {
                return refuse(StatusCode::CONFLICT, error.to_string());
            }
            target
        }
        None => {
            let members: Vec<crate::meat::NodeId> = match &state.membership {
                Some(membership) => membership
                    .read()
                    .await
                    .iter()
                    .map(|member| member.node_id.clone())
                    .collect(),
                None => Vec::new(),
            };
            let candidates = council
                .read_desired(|desired| restore_candidates(desired, &members))
                .await;
            let mut chosen = None;
            let mut unfit = Vec::new();
            for candidate in candidates {
                match fits(&candidate).await {
                    Ok(()) => {
                        chosen = Some(candidate);
                        break;
                    }
                    Err(error) => unfit.push(error.to_string()),
                }
            }
            match chosen {
                Some(target) => target,
                None => {
                    return refuse(
                        StatusCode::CONFLICT,
                        format!(
                            "no node can take app {}: {}; name one with --to",
                            subject.replica.app,
                            if unfit.is_empty() {
                                "no live member is uncordoned".to_string()
                            } else {
                                unfit.join("; ")
                            }
                        ),
                    );
                }
            }
        }
    };
    let requested_by = auth
        .as_deref()
        .map_or_else(|| "operator".to_string(), |auth| auth.token_name.clone());
    let change = MoveChange::Request {
        replica: subject.replica.clone(),
        // An app that never ran here has no home: the restore's source is
        // its target, as for a restore in place.
        source: subject.home.clone().unwrap_or_else(|| target.clone()),
        target,
        mode: crate::moves::MoveMode::Restore,
        requested_by,
        cause: MoveCause::Operator,
        // Unread for a restore: its admission takes no node transport,
        // since nothing is pulled from a node.
        transport: crate::moves::VolumeTransport::NodeCertificates,
        at_unix_ms: now_unix_ms(),
        council_id: format!("{:032x}", rand::random::<u128>()),
        restore: Some(Box::new(crate::moves::RestoreSource {
            from: command.from.clone(),
            archives: subject.archives,
            failure: None,
            home_off: command.node_is_off.clone(),
            app_stopped: subject.stopped,
            writer_lease_until_unix_ms: None,
        })),
    };
    if let Some(off) = &command.node_is_off {
        crate::bun::audit::annotate(crate::bun::audit::AuditNote {
            app: Some(command.app.clone()),
            namespace: Some(command.namespace.clone()),
            details: std::collections::BTreeMap::from([("node_is_off".to_string(), off.clone())]),
        });
    }
    match council
        .write(crate::council::RaftRequest::Move(Box::new(change)))
        .await
    {
        Ok(crate::council::CouncilResponse::Refused { reason }) => {
            refuse(StatusCode::CONFLICT, reason)
        }
        Ok(_) => {
            let record = council
                .read_desired(|desired| desired.moves.live_for(&subject.replica).cloned())
                .await;
            match record {
                Some(record) => Json(record).into_response(),
                None => refuse(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "the restore was committed but isn't in flight any more; see `relish move status`",
                ),
            }
        }
        Err(error) => refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("could not record the restore: {error}"),
        ),
    }
}

/// `GET /v1/moves` — every move in flight and the last ones that ended,
/// newest first. A caller scoped to some apps or namespaces reads the moves
/// of the apps in its scope ([`scope_moves`]).
///
/// The leader answers from the council's state, and any other node forwards
/// the read to it, as `/v1/diagnostics/apps` does (#3367). A node outside
/// the council has an empty state machine, and a follower's can lag, so
/// either would leave out the failover that says an archive is stale. When
/// no leader can answer it's a 503: the moves are unknown, not none. A node
/// with no council has none.
pub(super) async fn moves_handler(
    State(state): State<ApiState>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    headers: HeaderMap,
) -> Response {
    let Some(council) = &state.council else {
        return Json(MoveListing { moves: Vec::new() }).into_response();
    };
    let moves = if confirmed_lease_leader(council).await {
        let mut moves: Vec<MoveRecord> = council
            .read_desired(|desired| desired.moves.records.values().cloned().collect())
            .await;
        moves.reverse();
        moves
    } else if headers.contains_key(DESIRED_APPS_FORWARDED_HEADER)
        || headers.contains_key(LEADER_FORWARDED_HEADER)
    {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "this node was named the leader but isn't; retry once the election settles",
        );
    } else {
        let read = read_from_leader::<MoveListing>(
            &state,
            council,
            directory.as_deref(),
            "/v1/moves",
            LeaderRead {
                read: "moves",
                what: "the moves",
            },
        )
        .await;
        match read {
            Ok(listing) => listing.moves,
            Err(error) => return refuse(StatusCode::SERVICE_UNAVAILABLE, error),
        }
    };
    // The forwarded read carries the node's own token, so the leader answers
    // it whole: this node filters for the caller (#3461).
    Json(MoveListing {
        moves: scope_moves(moves, auth.as_deref()),
    })
    .into_response()
}

/// Trim `moves` to what `auth` may see.
///
/// An unscoped caller, the bootstrap window and the service principal see
/// every record whole. A scoped caller sees the moves of the apps its scope
/// allows, with what `GET /v1/status` and `GET /v1/fault` show it about its
/// own apps: the nodes, the volumes' mount paths and who asked. A restore's
/// source is left out: the object store and the archive keys are the
/// cluster's backup store, and the home an operator stated is off is a fact
/// about a node. So is a restore's `reason`, free text that can quote
/// either. The record still says `mode: restore`.
fn scope_moves(
    mut moves: Vec<MoveRecord>,
    auth: Option<&crate::sesame::auth::AuthContext>,
) -> Vec<MoveRecord> {
    if crate::sesame::auth::require_unscoped(auth).is_ok() {
        return moves;
    }
    moves.retain(|record| {
        let app = &record.replica.app;
        crate::sesame::auth::authorize_scoped(auth, &app.name, &app.namespace).is_ok()
    });
    for record in &mut moves {
        if record.mode == crate::moves::MoveMode::Restore {
            record.restore = None;
            record.reason = None;
        }
    }
    moves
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
    crate::bun::moves::take_reports(&mut reports, useful);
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
            let counts = job.progress().counts();
            (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({
                    "hashing": { "bytes": counts.bytes, "entries": counts.entries }
                })),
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
            let Some((backend, size_bytes, owner)) =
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
                    owner,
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

/// `POST /v1/moves/writer-leases/renew` — a node renews the writer leases
/// on the standby-protected replicas the council places on it (#2114), once
/// every ten seconds. Answered only after a leadership proof that started
/// after the renewal arrived, so a leader cut off in a minority keeps no
/// home alive; and only for the replicas the council places on that node,
/// at their epochs, and never to a node that has had an answer from a
/// council a newer recovery started (#3294). Not a Raft write: the grant
/// is recorded in the leader's memory, for its failover decision.
pub(super) async fn writer_lease_renew_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    peer: Option<axum::Extension<crate::sesame::renewal::TlsPeerCertificate>>,
    State(state): State<ApiState>,
    Json(request): Json<crate::moves::writer_lease::WriterRenewRequest>,
) -> Response {
    // A credential-free development cluster has no service token to send.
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
        super::addresses::authorise_node(&state, council, peer.as_deref(), &request.node_id).await
    {
        return response;
    }
    if request.replicas.len() > MAX_WRITER_RENEWALS {
        return refuse(
            StatusCode::BAD_REQUEST,
            format!("a renewal names at most {MAX_WRITER_RENEWALS} replicas"),
        );
    }
    if !crate::bun::leadership::leads(council).await {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "writer leases are granted by a leader that can prove it leads",
        );
    }
    let node = crate::meat::NodeId(request.node_id.clone());
    // A recovered council holds every grant for a lease and its margin
    // (#3285). Read before the lock: a live council only clears it.
    // Its recovery epoch too (#3294): a running council's never changes.
    let (recovered, recovery_epoch) = council
        .read_desired(|desired| (desired.recovered_council, desired.recovery_epoch))
        .await;
    let epochs = crate::moves::writer_lease::RecoveryEpochs {
        leader: recovery_epoch,
        node_seen: request.recovery_epoch,
    };
    // The placement is read under the contacts lock, after the proof, so
    // a failover can't commit between the read and the grant (#2114).
    let renewed = crate::moves::writer_lease::renew_locked(
        council.writer_contacts(),
        council.current_term(),
        &node,
        &request.replicas,
        recovered.as_ref(),
        epochs,
        || {
            council.read_desired(|desired| {
                request
                    .replicas
                    .iter()
                    .map(|grant| {
                        crate::moves::writer_lease::placement_view(desired, &grant.replica)
                    })
                    .collect::<Vec<_>>()
            })
        },
    )
    .await;
    if let Some(recovery_epoch) = renewed.hold_served {
        // Served: record it, so the next leader doesn't hold again. Off
        // the answer's path, and once per term; a failed write is asked
        // for again, and one that's lost only means the next leader holds
        // once more.
        let council = std::sync::Arc::clone(council);
        tokio::spawn(async move {
            let request = crate::council::RaftRequest::RecoveryGrantHoldServed { recovery_epoch };
            if let Err(error) = council.write(request).await {
                crate::diag!("writer lease: recording the served recovery hold failed: {error}");
                council.writer_contacts().lock().await.hold_write_failed();
            }
        });
    }
    Json(renewed.answer).into_response()
}

/// The most replicas one renewal may name: a node runs one replica of each
/// standby-protected app, so this is far above any real node.
const MAX_WRITER_RENEWALS: usize = 4096;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use tower::ServiceExt;

    use crate::cluster::capacity::{MoveFitError, SchedulerRequest, admission_channel};
    use crate::council::CouncilNode;
    use crate::council::types::{CouncilResponse, RaftRequest};
    use crate::meat::types::{AppId, NodeId, Placement, Resources, SchedulingDecision};

    async fn leader_council() -> Arc<CouncilNode> {
        use crate::council::log_store::MemLogStore;
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
        use crate::council::state_machine::CouncilStateMachine;
        use crate::council::types::{CouncilConfig, CouncilNodeInfo};

        let raft_router = InMemoryRaftRouter::new();
        let network = InMemoryRaftNetworkFactory::new(1, raft_router.clone());
        let node = CouncilNode::new(
            1,
            CouncilConfig::default(),
            network,
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap();
        raft_router.register(1, &node).await;
        let members = BTreeMap::from([(
            1,
            CouncilNodeInfo {
                addr: "127.0.0.1:9445".parse().unwrap(),
                name: "node-a".into(),
            },
        )]);
        node.initialize(members).await.unwrap();
        crate::council::wait_until_leading(&node).await;
        Arc::new(node)
    }

    async fn post(router: &axum::Router, path: &str, body: &str) -> (u16, String) {
        let request = axum::http::Request::post(path)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// #3099: the API asks the leader's scheduler whether the target fits,
    /// and passes its refusal on before anything reaches the council. A
    /// scheduler that can't judge yet refuses too, with 503.
    #[tokio::test]
    async fn a_move_to_a_target_the_scheduler_says_cant_fit_is_refused() {
        let council = leader_council().await;
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let (admission, mut questions) = admission_channel();
        let router = super::super::router(
            tx,
            None,
            None,
            None,
            None,
            None,
            Some(Arc::clone(&council)),
            None,
            None,
            None,
            None,
            None,
            0,
            None,
        )
        .layer(axum::Extension(admission));
        let (status, body) = post(
            &router,
            "/v1/apply",
            "[app.web]\nimage = 'web:v1'\nreplicas = 1\n",
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let web = AppId::new("web", "default");
        let expected_log_id = council.desired_state().await.last_applied_log;
        let placed = council
            .write(RaftRequest::SchedulingDecisions {
                expected_log_id,
                decisions: vec![SchedulingDecision {
                    app_id: web.clone(),
                    placements: vec![Placement {
                        node_id: NodeId::new("node-a"),
                        resources: Resources::new(100, 0, 0),
                        ordinal: 0,
                    }],
                }],
            })
            .await
            .unwrap();
        assert!(!matches!(placed, CouncilResponse::Refused { .. }));

        let scheduler = tokio::spawn(async move {
            let mut asked = Vec::new();
            for answer in 0..2 {
                let Some(SchedulerRequest::MoveFit(request)) = questions.recv().await else {
                    panic!("expected a move fit question");
                };
                asked.push((request.app_id.clone(), request.target.clone()));
                let reply = if answer == 0 {
                    Err(MoveFitError::Unfit {
                        app: request.app_id,
                        target: request.target,
                        reason: Box::new(crate::meat::filter::NodeRefusal::MissingLabel(
                            "zone=east".into(),
                        )),
                    })
                } else {
                    Err(MoveFitError::Unavailable("still learning".into()))
                };
                let _ = request.response.send(reply);
            }
            asked
        });
        let command = r#"{"app":"web","namespace":"default","to":"node-b"}"#;
        let (status, body) = post(&router, "/v1/moves", command).await;
        assert_eq!(status, 409, "{body}");
        assert!(
            body.contains("lacks the required label zone=east"),
            "{body}"
        );
        let (status, body) = post(&router, "/v1/moves", command).await;
        assert_eq!(status, 503, "{body}");
        assert_eq!(
            scheduler.await.unwrap(),
            vec![(web.clone(), NodeId::new("node-b")); 2]
        );
        assert!(
            council.desired_state().await.moves.records.is_empty(),
            "nothing reached the council"
        );
    }

    /// #2115: `POST /v1/moves/restore` refuses while the app runs on a
    /// live home, and once it's stopped records a restore whose archives
    /// carry the size the spec gives each volume now. With no target named
    /// and no live member to choose, it says so.
    #[tokio::test]
    async fn a_restore_is_refused_while_the_app_runs_and_recorded_once_it_is_stopped() {
        let council = leader_council().await;
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let router = super::super::router(
            tx,
            None,
            None,
            None,
            None,
            None,
            Some(Arc::clone(&council)),
            None,
            None,
            None,
            None,
            None,
            0,
            None,
        );
        let (status, body) = post(
            &router,
            "/v1/apply",
            "[app.db]\nimage = 'db:v1'\n[[app.db.volumes]]\npath = '/data'\nsize = '1Gi'\n",
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let db = AppId::new("db", "default");
        let expected_log_id = council.desired_state().await.last_applied_log;
        council
            .write(RaftRequest::SchedulingDecisions {
                expected_log_id,
                decisions: vec![SchedulingDecision {
                    app_id: db.clone(),
                    placements: vec![Placement {
                        node_id: NodeId::new("node-a"),
                        resources: Resources::new(100, 0, 0),
                        ordinal: 0,
                    }],
                }],
            })
            .await
            .unwrap();
        let command = r#"{"app":"db","namespace":"default","from":"file:///backups",
            "archives":[{"volume":"/data","manifest":"default/db/node-a/data/manifests/1-x.json"}],
            "to":"node-b"}"#;
        let (status, body) = post(&router, "/v1/moves/restore", command).await;
        assert_eq!(status, 409, "{body}");
        assert!(body.contains("which is alive; stop it first"), "{body}");

        council
            .write(RaftRequest::AppStop { app_id: db.clone() })
            .await
            .unwrap();
        let (status, body) = post(&router, "/v1/moves/restore", command).await;
        assert_eq!(status, 200, "{body}");
        let record: crate::moves::MoveRecord = serde_json::from_str(&body).unwrap();
        assert_eq!(record.mode, crate::moves::MoveMode::Restore);
        assert_eq!(record.source, NodeId::new("node-a"), "the old home");
        assert_eq!(record.target, NodeId::new("node-b"));
        let restore = record.restore.unwrap();
        assert_eq!(restore.archives[0].size_bytes, Some(1 << 30));

        let (status, body) = post(
            &router,
            "/v1/moves/restore",
            r#"{"app":"db","namespace":"default","from":"file:///b","archives":[]}"#,
        )
        .await;
        assert_eq!(status, 400, "{body}");
        assert!(body.contains("1 to 32 archives"), "{body}");
        for from in [
            "s3://AKIA:secret@backups/rb",
            "s3://backups/rb?X-Amz-Signature=deadbeef",
            "http://backups/rb",
        ] {
            let command = format!(
                r#"{{"app":"db","namespace":"default","from":"{from}",
                "archives":[{{"volume":"/data","manifest":"m.json"}}]}}"#
            );
            let (status, body) = post(&router, "/v1/moves/restore", &command).await;
            assert_eq!(status, 400, "{from}: {body}");
        }
        let records = council.desired_state().await.moves.records.len();
        assert_eq!(records, 1, "nothing invalid reached the council");
    }

    /// A restore of an app with a standby needs a target that can enforce
    /// its writer lease, which only the scheduler's fit check knows. A
    /// handler with no capacity admission can't ask, so it refuses by name
    /// rather than skip the check.
    #[tokio::test]
    async fn a_standby_apps_restore_is_refused_without_the_fit_check() {
        let council = leader_council().await;
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let router = super::super::router(
            tx,
            None,
            None,
            None,
            None,
            None,
            Some(Arc::clone(&council)),
            None,
            None,
            None,
            None,
            None,
            0,
            None,
        );
        let db = AppId::new("db", "default");
        let spec: Box<crate::config::app::AppSpec> = Box::new(
            toml::from_str(
                "image = 'db:v1'\n[[volumes]]\npath = '/data'\n[standby]\nmax_loss = '5m'\n",
            )
            .unwrap(),
        );
        council
            .write(RaftRequest::AppSpec {
                app_id: db.clone(),
                spec,
            })
            .await
            .unwrap();
        council
            .write(RaftRequest::AppStop { app_id: db.clone() })
            .await
            .unwrap();
        let command = r#"{"app":"db","namespace":"default","from":"file:///backups",
            "archives":[{"volume":"/data","manifest":"default/db/node-a/data/manifests/1-x.json"}],
            "to":"node-b"}"#;
        let (status, body) = post(&router, "/v1/moves/restore", command).await;
        assert_eq!(status, 503, "{body}");
        assert!(body.contains("app default/db has a standby"), "{body}");
        assert!(body.contains("node-b"), "{body}");
        assert!(council.desired_state().await.moves.records.is_empty());
    }

    /// #3265 review: whenever gossip can't see the app's home, a restore
    /// needs `--node-is-off` naming that home; one naming another node, or
    /// a home gossip still sees, is refused; a running app on a live home
    /// must be stopped first.
    #[test]
    fn a_restore_needs_the_operators_word_whenever_gossip_cant_see_the_home() {
        let app = AppId::new("db", "default");
        let home = NodeId::new("node-a");
        let problem = |seen, placed, off: Option<&str>| {
            super::restore_statement_problem(&app, Some(&home), seen, placed, off)
        };
        for placed in [true, false] {
            let refused = problem(false, placed, None).unwrap();
            assert!(refused.contains("--node-is-off node-a"), "{refused}");
            assert_eq!(problem(false, placed, Some("node-a")), None);
            let wrong = problem(false, placed, Some("node-c")).unwrap();
            assert!(wrong.contains("names node-c, but"), "{wrong}");
            let alive = problem(true, placed, Some("node-a")).unwrap();
            assert!(alive.contains("isn't powered off"), "{alive}");
        }
        let running = problem(true, true, None).unwrap();
        assert!(running.contains("stop it first"), "{running}");
        assert_eq!(
            problem(true, false, None),
            None,
            "a stopped app on a live home"
        );
        assert_eq!(
            super::restore_statement_problem(&app, None, true, false, None),
            None,
            "an app that never ran here"
        );
    }

    /// #3329: the source's manifest carries the container user its record
    /// says the volume was last handed to, so the target's first start
    /// keeps the files' owners. Taken from the record, never from the root
    /// directory's owner: an image whose entrypoint gives the root to a
    /// service user (Postgres's 999) would otherwise plan a `Rehome`.
    #[test]
    fn a_sources_manifest_carries_the_recorded_container_user() {
        use crate::grill::volume::{VolumeManager, VolumeOwner, hand_to_container_user};
        use crate::moves::node::MoveOrder;
        use crate::moves::{MoveId, MovePhase, Replica};
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        let manager = VolumeManager::new(dir.path());
        let live = manager
            .create_managed_volume("default", "db", std::path::Path::new("/data"), None)
            .unwrap();
        std::fs::write(live.join("rows"), b"1").unwrap();
        let order = MoveOrder {
            id: MoveId(4),
            replica: Replica {
                app: AppId::new("db", "default"),
                ordinal: 0,
            },
            epoch: 2,
            phase: MovePhase::Prepared,
            volumes: vec!["/data".into()],
            peer: Some(NodeId::new("node-b")),
            sized: false,
            restore: None,
            failover_cut: None,
        };
        let progress = crate::moves::serving::HashProgress::default();
        let unowned = super::build_manifests(dir.path(), &order, &progress).unwrap();
        assert_eq!(unowned[0].owner, None, "never handed over");

        // Without root the only user to hand to is ourselves.
        let metadata = std::fs::metadata(&live).unwrap();
        let me = VolumeOwner {
            uid: metadata.uid(),
            gid: metadata.gid(),
        };
        hand_to_container_user(dir.path(), &live, me).unwrap();
        let owned = super::build_manifests(dir.path(), &order, &progress).unwrap();
        assert_eq!(owned[0].owner, Some(me));
        owned[0].validate(order.id, order.epoch).unwrap();
    }
}
