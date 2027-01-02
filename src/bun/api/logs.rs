//! Log routes: queries, follow streams (SSE and WebSocket), cross-node
//! reads, SQL and export.

use super::*;

/// Query parameters for the logs endpoint.
#[derive(Deserialize)]
pub(super) struct LogsQuery {
    pub(super) tail: Option<usize>,
    pub(super) follow: Option<bool>,
    pub(super) start: Option<u64>,
    pub(super) end: Option<u64>,
    pub(super) grep: Option<String>,
    /// Only this instance's lines (`default__web-0`).
    pub(super) instance: Option<String>,
    /// Only lines written to this stream: `stdout` or `stderr`.
    pub(super) stream: Option<String>,
    /// Follow only this node's instances. Set on the internal per-node
    /// streams of a cluster-wide follow, so a peer never fans out again.
    pub(super) local: Option<bool>,
    /// Prefix each followed line with `[node instance]`.
    pub(super) label: Option<bool>,
}

/// Resolve trusted execution aliases before authorising the requested path.
// The error is the HTTP response this route must return unchanged.
#[allow(clippy::result_large_err)]
pub(super) async fn resolve_log_path(
    state: &ApiState,
    app: &str,
    namespace: &str,
    instance: Option<&str>,
) -> Result<crate::bun::agent::LogExecutionSelection, Response> {
    resolve_log_path_until(
        state,
        app,
        namespace,
        instance,
        tokio::time::Instant::now() + std::time::Duration::from_secs(5),
    )
    .await
}

#[allow(clippy::result_large_err)]
async fn resolve_log_path_until(
    state: &ApiState,
    app: &str,
    namespace: &str,
    instance: Option<&str>,
    deadline: tokio::time::Instant,
) -> Result<crate::bun::agent::LogExecutionSelection, Response> {
    match tokio::time::timeout_at(
        deadline,
        resolve_log_path_inner(state, app, namespace, instance),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(agent_unavailable()),
    }
}

#[allow(clippy::result_large_err)]
async fn resolve_log_path_inner(
    state: &ApiState,
    app: &str,
    namespace: &str,
    instance: Option<&str>,
) -> Result<crate::bun::agent::LogExecutionSelection, Response> {
    if instance.is_none() && !app.starts_with("run-") {
        let arrays = crate::bun::task_array_leader::read_task_arrays(state).await;
        let mut runs = arrays.jobs().runs().filter(|(id, run)| {
            run.name == app
                && run.namespace == namespace
                && arrays
                    .get(*id)
                    .is_some_and(|record| record.state.spec.count == 1)
        });
        if let Some((id, _)) = runs.next() {
            if runs.next().is_some() {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "several runs are retained; select --instance run-ID",
                )
                    .into_response());
            }
            return Ok(crate::bun::agent::LogExecutionSelection {
                logical_name: app.into(),
                instances: vec![format!("run-{id}")],
                selected_instance: Some(format!("run-{id}")),
            });
        }
    }
    let run_selector = instance.or_else(|| app.starts_with("run-").then_some(app));
    if let Some(selector) = run_selector
        && let Some(id) = selector
            .strip_prefix("run-")
            .and_then(|id| id.parse::<u64>().ok())
    {
        let arrays = crate::bun::task_array_leader::read_task_arrays(state).await;
        if let Some(record) = arrays.get(id)
            && arrays.jobs().run(id).is_some()
            && record.namespace == namespace
            && (record.name == app || selector == app)
            && record.state.spec.count == 1
        {
            return Ok(crate::bun::agent::LogExecutionSelection {
                logical_name: record.name.clone(),
                instances: vec![format!("run-{id}")],
                selected_instance: Some(format!("run-{id}")),
            });
        }
        return Err((
            StatusCode::NOT_FOUND,
            "selected run does not belong to this workload and namespace",
        )
            .into_response());
    }
    let resolved = ask_agent_bounded(&state.cmd_tx, |response| {
        AgentCommand::ResolveExecutionLogs {
            app_name: app.into(),
            namespace: namespace.into(),
            instance: instance.map(str::to_string),
            response,
        }
    })
    .await?;
    match resolved {
        Ok(selection) => Ok(selection),
        Err(error) => Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": error.to_string()})),
        )
            .into_response()),
    }
}

/// A selected run's stream belongs to the node its chunk was granted to,
/// never an app placement with the same name.
#[allow(clippy::result_large_err)]
async fn owned_follow_node(
    state: &ApiState,
    app: &str,
    namespace: &str,
    instance: Option<&str>,
) -> Result<Option<crate::meat::NodeId>, Response> {
    if let Some(id) = instance
        .and_then(|id| id.strip_prefix("run-"))
        .and_then(|id| id.parse::<u64>().ok())
    {
        let arrays = crate::bun::task_array_leader::read_task_arrays(state).await;
        let record = arrays
            .get(id)
            .filter(|record| {
                record.name == app && record.namespace == namespace && record.state.spec.count == 1
            })
            .ok_or_else(agent_unavailable)?;
        let mut held = record.state.holders();
        let owner = record
            .state
            .accepted_grant(crate::meat::task_array::ChunkId(0))
            .and_then(|grant| grant.owner)
            .or_else(|| held.next().cloned())
            .ok_or_else(agent_unavailable)?;
        if !super::super::task_array_api::every_node(state)
            .await
            .iter()
            .any(|(node, _)| node == &owner)
        {
            return Err(agent_unavailable());
        }
        return Ok(Some(owner));
    }
    Ok(None)
}

/// Get logs for an app.
///
/// Supports `?tail=N` to return only the last N lines of each instance, and
/// `?follow=true` to stream new lines as an SSE stream.
pub(super) async fn logs_handler(
    known: Option<axum::Extension<super::KnownMembers>>,
    watch: Option<axum::Extension<crate::sesame::auth::CredentialWatch>>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Path((app, namespace)): Path<(String, String)>,
    Query(mut query): Query<LogsQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = log_metadata_preflight(auth.as_deref(), &namespace, &query) {
        return response;
    }
    let metadata_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let selection = match resolve_log_path_until(
        &state,
        &app,
        &namespace,
        query.instance.as_deref(),
        metadata_deadline,
    )
    .await
    {
        Ok(selection) => selection,
        Err(response) => return response,
    };
    let app = selection.logical_name.clone();
    query.instance = selection.selected_instance.clone();

    if let Err(resp) = crate::sesame::auth::authorize_scoped(auth.as_deref(), &app, &namespace) {
        return resp;
    }
    if let Err(resp) = enforce_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Logs,
        &app,
        &namespace,
    )
    .await
    {
        return resp;
    }
    let follow = query.follow.unwrap_or(false);
    // A followed stream's tail comes from the raw capture, which doesn't
    // keep each line's stream; refuse rather than half-filter.
    if follow && query.stream.is_some() {
        return log_query_error(crate::ketchup::types::KetchupError::QueryRejected {
            reason: "stream can't be combined with follow".to_string(),
        });
    }

    if follow {
        // A followed stream is authenticated once, here; the watch ends it
        // when its token is revoked or expires (#2399).
        let watch = watch.map(|extension| extension.0);
        let owned_node = if query.local.unwrap_or(false) {
            None
        } else {
            match owned_follow_node(&state, &app, &namespace, query.instance.as_deref()).await {
                Ok(node) => node,
                Err(response) => return response,
            }
        };
        // Ordinary apps follow placements; selected batch executions follow
        // only their proven allocation. Peer streams return with `local=true`.
        if !query.local.unwrap_or(false)
            && let Some(frames) = spawn_cluster_log_follow(
                &state,
                known.map(|extension| extension.0),
                &app,
                &namespace,
                query.tail,
                query.instance.clone(),
                owned_node,
            )
        {
            let stream = ReceiverStream::new(frames)
                .map(|frame| Ok::<_, std::convert::Infallible>(log_frame_event(frame)));
            return crate::sesame::auth::end_with_credential(
                Sse::new(stream)
                    .keep_alive(axum::response::sse::KeepAlive::default())
                    .into_response(),
                watch,
                crate::sesame::auth::credential_ended_warning(),
            );
        }
        let label = query
            .label
            .unwrap_or(false)
            .then(|| state.node_name.clone())
            .flatten();
        let lines_rx = match follow_local_logs(
            &state,
            app,
            namespace,
            query.tail,
            query.instance.clone(),
            label,
        )
        .await
        {
            Ok(lines_rx) => lines_rx,
            Err(response) => return response,
        };
        let stream = ReceiverStream::new(lines_rx)
            .map(|line| Ok::<_, std::convert::Infallible>(Event::default().data(line)));
        return crate::sesame::auth::end_with_credential(
            Sse::new(stream)
                .keep_alive(axum::response::sse::KeepAlive::default())
                .into_response(),
            watch,
            crate::sesame::auth::credential_ended_warning(),
        );
    }

    if selection.instances.is_empty() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "no local capture for this workload"})),
        )
            .into_response();
    }

    if let Some(id) = query
        .instance
        .as_deref()
        .and_then(|instance| instance.strip_prefix("run-"))
        .and_then(|id| id.parse::<u64>().ok())
    {
        let response =
            crate::bun::task_array_api::logs_handler(State(state), auth, Path((id, 0)), headers)
                .await;
        if !response.status().is_success() {
            return response;
        }
        let bytes = match axum::body::to_bytes(response.into_body(), 16384).await {
            Ok(bytes) => bytes,
            Err(_) => return agent_unavailable(),
        };
        let logs = String::from_utf8_lossy(&bytes);
        let logs = query.tail.map_or_else(
            || logs.to_string(),
            |tail| super::super::agent::tail_lines(&logs, tail),
        );
        return Json(serde_json::json!({"logs":logs})).into_response();
    }
    match ask_agent(&state.cmd_tx, |response| AgentCommand::LogCaptures {
        instances: selection.instances,
        tail: query.tail,
        response,
    })
    .await
    {
        Ok(Ok(logs)) => Json(serde_json::json!({ "logs": logs })).into_response(),
        Ok(Err(e)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
        Err(response) => response,
    }
}

/// Start following this node's instances of an app.
// `Response` is large but it IS the HTTP reply to send on failure;
// boxing it would tax every call site for a value that lives one frame.
#[allow(clippy::result_large_err)]
pub(super) async fn follow_local_logs(
    state: &ApiState,
    app: String,
    namespace: String,
    tail: Option<usize>,
    instance: Option<String>,
    label: Option<String>,
) -> Result<mpsc::Receiver<String>, Response> {
    let (lines_tx, lines_rx) = mpsc::channel::<String>(64);
    if let Some(id) = instance
        .as_deref()
        .and_then(|value| value.strip_prefix("run-"))
        .and_then(|value| value.parse::<u64>().ok())
    {
        let node = state
            .task_arrays
            .node
            .clone()
            .ok_or_else(agent_unavailable)?;
        let state = state.clone();
        tokio::spawn(async move {
            let prefix = label
                .map(|node| format!("[{node} run-{id}] "))
                .unwrap_or_default();
            loop {
                if lines_tx.is_closed() {
                    return;
                }
                if let Some((runtime, physical, binding)) = node.singleton_runtime(id) {
                    let retired = binding.retired();
                    let offsets = if let Some(tail) = tail {
                        let snapshot = tokio::select! {
                            biased;
                            () = retired.cancelled() => return,
                            snapshot = runtime.tail_snapshot(&physical) => snapshot,
                        };
                        let text = super::super::agent::tail_lines(&snapshot.text, tail);
                        for line in text.lines() {
                            if lines_tx.send(format!("{prefix}{line}")).await.is_err() {
                                return;
                            }
                        }
                        snapshot.offsets
                    } else {
                        Default::default()
                    };
                    let (captured_tx, mut captured_rx) = mpsc::channel(64);
                    let producer = tokio::spawn(async move {
                        binding
                            .follow(&runtime, &physical, captured_tx, &offsets)
                            .await;
                    });
                    while let Some(captured) = captured_rx.recv().await {
                        if lines_tx
                            .send(format!("{prefix}{}", captured.line))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    producer.abort();
                    let _ = producer.await;
                    return;
                }
                let arrays = crate::bun::task_array_leader::read_task_arrays(&state).await;
                let Some(record) = arrays.get(id) else {
                    return;
                };
                if record.state.status().is_terminal() {
                    if let Some(accepted) = record
                        .state
                        .accepted_grant(crate::meat::task_array::ChunkId(0))
                        && let Ok(bytes) = node.task_output_grant(id, 0, accepted.attempt).await
                    {
                        let text = String::from_utf8_lossy(&bytes);
                        let text = tail.map_or_else(
                            || text.to_string(),
                            |tail| super::super::agent::tail_lines(&text, tail),
                        );
                        for line in text.lines() {
                            if lines_tx.send(format!("{prefix}{line}")).await.is_err() {
                                break;
                            }
                        }
                    }
                    return;
                }
                if arrays
                    .jobs()
                    .run(id)
                    .is_some_and(|run| !run.unknown_owners.is_empty())
                {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        });
        return Ok(lines_rx);
    }
    state
        .cmd_tx
        .send(AgentCommand::FollowLogs {
            app_name: app,
            namespace,
            tail,
            instance,
            label,
            lines: lines_tx,
        })
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "agent unavailable" })),
            )
                .into_response()
        })?;
    Ok(lines_rx)
}

/// Start following an app on every node that runs it, when this node is a
/// cluster member; `None` on a standalone node, which follows itself.
///
/// The SSE and WebSocket endpoints both read the returned frames, so a
/// browser, `relish logs -f` and the TUI see the same merged stream.
pub(super) fn spawn_cluster_log_follow(
    state: &ApiState,
    known: Option<super::KnownMembers>,
    app: &str,
    namespace: &str,
    tail: Option<usize>,
    instance: Option<String>,
    owned_node: Option<crate::meat::NodeId>,
) -> Option<mpsc::Receiver<LogFrame>> {
    let (Some(council), Some(membership), Some(self_name)) =
        (&state.council, &state.membership, &state.node_name)
    else {
        return None;
    };
    let (frames_tx, frames_rx) = mpsc::channel::<LogFrame>(256);
    tokio::spawn(follow_cluster_logs(
        state.clone(),
        Arc::clone(council),
        known,
        Arc::clone(membership),
        self_name.clone(),
        app.to_string(),
        namespace.to_string(),
        tail,
        instance,
        owned_node,
        frames_tx,
    ));
    Some(frames_rx)
}

/// One followed frame as an SSE event: a warning carries `event: warning`.
pub(super) fn log_frame_event(frame: LogFrame) -> Event {
    match frame {
        LogFrame::Line(line) => Event::default().data(line),
        LogFrame::Warning(warning) => Event::default()
            .event(crate::ketchup::sse::WARNING_EVENT)
            .data(warning),
    }
}

/// How often a cluster-wide follow re-reads placements, to pick up replicas
/// scheduled onto new nodes and to notice nodes that left.
pub(super) const LOG_FOLLOW_REFRESH: std::time::Duration = std::time::Duration::from_secs(2);

/// Why one node's part of a cluster-wide follow stopped.
pub(super) struct LogSourceEnded {
    pub(super) node: String,
    /// `None` when the stream ended cleanly, say because its replica
    /// restarted; the next refresh reconnects without a warning.
    pub(super) error: Option<String>,
}

/// Merge the log streams of every node that runs an app into `events`.
///
/// Every [`LOG_FOLLOW_REFRESH`] it re-reads ordinary app placements and what
/// gossip says about each member, through [`log_query_members`]. A selected
/// batch uses its proven allocation instead of app placements. It opens a
/// stream to each selected node gossip calls alive or suspect that it isn't
/// following yet, and drops the streams of nodes gossip marks dead or left
/// (#2926). A node that goes away, or a placed node that is already down,
/// produces one [`LogFrame::Warning`] naming its gossip state, and the follow
/// carries on with the rest. A node that comes back is followed again. It
/// returns when the client disconnects.
#[allow(clippy::too_many_arguments)]
pub(super) async fn follow_cluster_logs(
    state: ApiState,
    council: Arc<crate::council::CouncilNode>,
    known: Option<super::KnownMembers>,
    membership: Arc<RwLock<Vec<NodeMembershipInfo>>>,
    self_name: String,
    app: String,
    namespace: String,
    tail: Option<usize>,
    instance: Option<String>,
    owned_node: Option<crate::meat::NodeId>,
    events: mpsc::Sender<LogFrame>,
) {
    let app_id = crate::meat::types::AppId::new(&app, &namespace);
    let mut sources: std::collections::HashMap<String, tokio::task::AbortHandle> =
        std::collections::HashMap::new();
    let mut connected_before: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Nodes already named as down, so each down spell warns once.
    let mut departed: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Suspect nodes whose failed stream was already named, so a suspect node
    // that really has gone doesn't warn on every retry.
    let mut suspect_warned: std::collections::HashSet<String> = std::collections::HashSet::new();
    // When each node's last stream ended, so a node with nothing to stream
    // yet is retried once per refresh rather than in a tight loop.
    let mut ended_at: std::collections::HashMap<String, tokio::time::Instant> =
        std::collections::HashMap::new();
    let (ended_tx, mut ended_rx) = mpsc::channel::<LogSourceEnded>(16);
    loop {
        let placed: std::collections::BTreeSet<crate::meat::NodeId> =
            if let Some(node) = &owned_node {
                std::collections::BTreeSet::from([node.clone()])
            } else {
                council
                    .desired_state()
                    .await
                    .scheduling
                    .get(&app_id)
                    .map(|placements| placements.iter().map(|p| p.node_id.clone()).collect())
                    .unwrap_or_default()
            };
        let members = log_query_members(known.as_ref(), &membership).await;
        let gossip_state = |node: &str| {
            members
                .iter()
                .find(|(member, _)| member.node_id.0 == node)
                .map(|(_, member_state)| *member_state)
        };
        // Suspect nodes are followed too: a suspect node usually still
        // answers, and cutting its stream lost its new lines (#2926).
        let followable = |node: &str| {
            matches!(
                gossip_state(node),
                Some(crate::mustard::state::NodeState::Alive)
                    | Some(crate::mustard::state::NodeState::Suspect)
            )
        };
        departed.retain(|node| !followable(node));
        suspect_warned
            .retain(|node| gossip_state(node) == Some(crate::mustard::state::NodeState::Suspect));

        // A node we followed, or should follow, that gossip marks dead or
        // left (or has never heard of) gets one warning naming that state,
        // whether its stream broke, ended cleanly (a graceful shutdown) or
        // is still hanging on a dead connection.
        let mut newly_down: Vec<(String, bool)> = connected_before
            .iter()
            .map(|node| (node.clone(), true))
            .collect();
        newly_down.extend(
            placed
                .iter()
                .filter(|node| !connected_before.contains(&node.0))
                .map(|node| (node.0.clone(), false)),
        );
        newly_down.retain(|(node, _)| {
            *node != self_name && !followable(node) && !departed.contains(node)
        });
        for (node, followed) in newly_down {
            if let Some(source) = sources.remove(&node) {
                source.abort();
            }
            let reason = match gossip_state(&node) {
                Some(member_state) => crate::ketchup::types::NodeFailureReason::MemberDown {
                    state: member_state,
                },
                None => crate::ketchup::types::NodeFailureReason::NotInMembership,
            };
            if !send_log_warning(&events, follow_down_warning(&node, &reason, followed)).await {
                return;
            }
            departed.insert(node);
        }

        for node in placed {
            let cooling = ended_at
                .get(&node.0)
                .is_some_and(|at| at.elapsed() < LOG_FOLLOW_REFRESH);
            if sources.contains_key(&node.0) || cooling {
                continue;
            }
            // Only the first connection replays the tail; a reconnect after
            // a replica restart carries on from new lines.
            let tail = if connected_before.contains(&node.0) {
                None
            } else {
                tail
            };
            let source = if node.0 == self_name {
                spawn_local_log_source(
                    &state,
                    &app,
                    &namespace,
                    tail,
                    instance.clone(),
                    &self_name,
                    events.clone(),
                    ended_tx.clone(),
                )
                .await
            } else {
                // A down node was named above; it's followed again once
                // gossip calls it alive or suspect.
                let Some((member, _)) = members
                    .iter()
                    .find(|(member, _)| member.node_id == node && followable(&node.0))
                else {
                    continue;
                };
                // A placed app's name always encodes; one that can't has no
                // logs on a peer to follow.
                let Ok(path) = crate::cluster::http::peer_path(&[
                    "v1",
                    "logs",
                    app.as_str(),
                    namespace.as_str(),
                ]) else {
                    continue;
                };
                let url = state.cluster_http.url(&member.address.to_string(), &path);
                Some(spawn_peer_log_source(
                    &state,
                    node.0.clone(),
                    url,
                    tail,
                    instance.as_deref(),
                    events.clone(),
                    ended_tx.clone(),
                ))
            };
            if let Some(source) = source {
                connected_before.insert(node.0.clone());
                sources.insert(node.0, source);
            }
        }

        tokio::select! {
            () = events.closed() => break,
            Some(ended) = ended_rx.recv() => {
                sources.remove(&ended.node);
                ended_at.insert(ended.node.clone(), tokio::time::Instant::now());
                let suspect =
                    gossip_state(&ended.node) == Some(crate::mustard::state::NodeState::Suspect);
                // A suspect node that has really gone fails every retry;
                // say so once while it stays suspect.
                if let Some(error) = ended.error
                    && (!suspect || suspect_warned.insert(ended.node.clone()))
                    && !send_log_warning(
                        &events,
                        follow_stream_warning(&ended.node, &error, suspect),
                    )
                    .await
                {
                    break;
                }
            }
            () = tokio::time::sleep(LOG_FOLLOW_REFRESH) => {}
        }
    }
    for source in sources.into_values() {
        source.abort();
    }
}

/// The warning for a node a follow can't stream from because gossip marks it
/// down: `followed` when it was streaming and has stopped.
fn follow_down_warning(
    node: &str,
    reason: &crate::ketchup::types::NodeFailureReason,
    followed: bool,
) -> String {
    if followed {
        format!("node {node}: {reason}; no longer following its logs")
    } else {
        format!("node {node}: {reason}; not following its logs")
    }
}

/// The warning for a node whose stream failed, saying whether gossip
/// suspected it.
fn follow_stream_warning(node: &str, error: &str, suspect: bool) -> String {
    if suspect {
        format!("node {node} (gossip marks it suspect): {error}")
    } else {
        format!("node {node}: {error}")
    }
}

pub(super) async fn send_log_warning(events: &mpsc::Sender<LogFrame>, warning: String) -> bool {
    events.send(LogFrame::Warning(warning)).await.is_ok()
}

/// Follow this node's own instances as one source of a cluster-wide follow.
#[allow(clippy::too_many_arguments)]
pub(super) async fn spawn_local_log_source(
    state: &ApiState,
    app: &str,
    namespace: &str,
    tail: Option<usize>,
    instance: Option<String>,
    self_name: &str,
    events: mpsc::Sender<LogFrame>,
    ended: mpsc::Sender<LogSourceEnded>,
) -> Option<tokio::task::AbortHandle> {
    let mut lines = follow_local_logs(
        state,
        app.to_string(),
        namespace.to_string(),
        tail,
        instance,
        Some(self_name.to_string()),
    )
    .await
    .ok()?;
    let node = self_name.to_string();
    Some(
        tokio::spawn(async move {
            while let Some(line) = lines.recv().await {
                if events.send(LogFrame::Line(line)).await.is_err() {
                    return;
                }
            }
            let _ = ended.send(LogSourceEnded { node, error: None }).await;
        })
        .abort_handle(),
    )
}

/// Stream one peer's labelled log lines into `events`, and report how the
/// stream ended.
pub(super) fn spawn_peer_log_source(
    state: &ApiState,
    node: String,
    url: String,
    tail: Option<usize>,
    instance: Option<&str>,
    events: mpsc::Sender<LogFrame>,
    ended: mpsc::Sender<LogSourceEnded>,
) -> tokio::task::AbortHandle {
    let mut request = state.cluster_http.client().get(url).query(&[
        ("follow", "true"),
        ("local", "true"),
        ("label", "true"),
    ]);
    if let Some(tail) = tail {
        request = request.query(&[("tail", tail)]);
    }
    if let Some(instance) = instance {
        request = request.query(&[("instance", instance)]);
    }
    if let Some(token) = &state.service_token {
        request = request.bearer_auth(token);
    }
    tokio::spawn(async move {
        let error = relay_peer_log_stream(request, &events).await.err();
        let _ = ended.send(LogSourceEnded { node, error }).await;
    })
    .abort_handle()
}

pub(super) async fn relay_peer_log_stream(
    request: reqwest::RequestBuilder,
    events: &mpsc::Sender<LogFrame>,
) -> Result<(), String> {
    let response = tokio::time::timeout(std::time::Duration::from_secs(5), request.send())
        .await
        .map_err(|_| "log stream did not start within 5s".to_string())?
        .map_err(|error| format!("log stream failed: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("log stream refused: {}", response.status()));
    }
    let mut decoder = crate::ketchup::sse::SseDecoder::default();
    let mut body = response.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|error| format!("log stream broke: {error}"))?;
        for event in decoder.push(&chunk) {
            let forwarded = match event.event.as_deref() {
                Some(crate::ketchup::sse::WARNING_EVENT) => LogFrame::Warning(event.data),
                _ => LogFrame::Line(event.data),
            };
            if events.send(forwarded).await.is_err() {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// Upgrade an authenticated request to a live log stream.
///
/// A cluster member follows every node that runs the app, exactly as the SSE
/// follow does; each text frame is one [`LogFrame`] as JSON.
pub(super) async fn ws_logs_handler(
    known: Option<axum::Extension<super::KnownMembers>>,
    watch: Option<axum::Extension<crate::sesame::auth::CredentialWatch>>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Path((app, namespace)): Path<(String, String)>,
    Query(mut query): Query<LogsQuery>,
    upgrade: WebSocketUpgrade,
) -> Response {
    query.follow = Some(true);
    if let Err(response) = log_metadata_preflight(auth.as_deref(), &namespace, &query) {
        return response;
    }
    let metadata_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let selection = match resolve_log_path_until(
        &state,
        &app,
        &namespace,
        query.instance.as_deref(),
        metadata_deadline,
    )
    .await
    {
        Ok(selection) => selection,
        Err(response) => return response,
    };
    let app = selection.logical_name.clone();
    query.instance = selection.selected_instance.clone();

    // Scope is checked *before* the upgrade: once the socket is live there
    // is no response left to refuse with.
    if let Err(resp) = crate::sesame::auth::authorize_scoped(auth.as_deref(), &app, &namespace) {
        return resp;
    }
    if let Err(resp) = enforce_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Logs,
        &app,
        &namespace,
    )
    .await
    {
        return resp;
    }
    let owned_node = if query.local.unwrap_or(false) {
        None
    } else {
        match owned_follow_node(&state, &app, &namespace, query.instance.as_deref()).await {
            Ok(node) => node,
            Err(response) => return response,
        }
    };
    let cluster_frames = if query.local.unwrap_or(false) {
        None
    } else {
        spawn_cluster_log_follow(
            &state,
            known.map(|extension| extension.0),
            &app,
            &namespace,
            query.tail,
            query.instance.clone(),
            owned_node,
        )
    };
    let frames = match cluster_frames {
        Some(frames) => frames,
        None => match follow_local_logs(
            &state,
            app,
            namespace,
            query.tail,
            query.instance.clone(),
            None,
        )
        .await
        {
            Ok(lines) => frame_local_lines(lines),
            Err(response) => return response,
        },
    };
    upgrade
        .on_upgrade(move |socket| {
            ws_logs_session(socket, frames, watch.map(|extension| extension.0))
        })
        .into_response()
}

/// Wrap a standalone node's own followed lines as [`LogFrame::Line`]s.
pub(super) fn frame_local_lines(mut lines: mpsc::Receiver<String>) -> mpsc::Receiver<LogFrame> {
    let (frames_tx, frames_rx) = mpsc::channel(64);
    tokio::spawn(async move {
        while let Some(line) = lines.recv().await {
            if frames_tx.send(LogFrame::Line(line)).await.is_err() {
                return;
            }
        }
    });
    frames_rx
}

/// The Close frame a live socket gets when the token that opened it is
/// revoked or expires: policy violation, with the reason (#2399).
pub(super) fn credential_ended_close() -> Message {
    Message::Close(Some(axum::extract::ws::CloseFrame {
        code: axum::extract::ws::close_code::POLICY,
        reason: crate::sesame::auth::CREDENTIAL_ENDED_MESSAGE.into(),
    }))
}

pub(super) async fn ws_logs_session(
    mut socket: WebSocket,
    mut frames: mpsc::Receiver<LogFrame>,
    watch: Option<crate::sesame::auth::CredentialWatch>,
) {
    // `select!` polls this future again on every turn of the loop, so it is
    // made once and pinned: a fresh one each turn would restart its timer.
    let credential_ended = crate::sesame::auth::credential_ended(watch);
    tokio::pin!(credential_ended);
    loop {
        tokio::select! {
            () = &mut credential_ended => {
                let _ = socket.send(credential_ended_close()).await;
                return;
            }
            frame = frames.recv() => {
                let Some(frame) = frame else { return };
                let Ok(json) = serde_json::to_string(&frame) else { continue };
                if socket.send(Message::Text(json.into())).await.is_err() {
                    return;
                }
            }
            message = socket.recv() => if message.is_none() { return; },
        }
    }
}

/// `GET /v1/logs/entries/{app}/{namespace}?start=S&end=E&grep=G&tail=N`
///
/// Internal structured log query endpoint. Returns `Vec<LogEntry>` as
/// JSON. Called by `fan_out_query` on each node during cross-node queries.
pub(super) async fn logs_entries_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Path((app, namespace)): Path<(String, String)>,
    Query(mut query): Query<LogsQuery>,
) -> Response {
    if let Err(response) = log_metadata_preflight(auth.as_deref(), &namespace, &query) {
        return response;
    }
    let selection =
        match resolve_log_path(&state, &app, &namespace, query.instance.as_deref()).await {
            Ok(selection) => selection,
            Err(response) => return response,
        };
    let app = selection.logical_name.clone();
    query.instance = selection.selected_instance.clone();

    if let Err(resp) = crate::sesame::auth::authorize_scoped(auth.as_deref(), &app, &namespace) {
        return resp;
    }
    if let Err(resp) = enforce_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Logs,
        &app,
        &namespace,
    )
    .await
    {
        return resp;
    }
    let Some(log_store) = &state.log_store else {
        return Json(Vec::<LogEntry>::new()).into_response();
    };

    // One statement: the read guard is dropped before the query runs
    // (#2449).
    let store = match log_store.read().await.snapshot().await {
        Ok(snapshot) => snapshot,
        Err(error) => return log_query_error(error),
    };
    let filter = match log_filter(&query) {
        Ok(filter) => filter,
        Err(e) => return log_query_error(e),
    };
    match store.query_with(&app, &namespace, &filter).await {
        Ok(entries) => Json(entries).into_response(),
        Err(e) => log_query_error(e),
    }
}

/// Reject input and namespace denials without asking the agent for aliases.
/// Logical app authorisation follows trusted resolution, because an opaque
/// execution selector may be accessible under its original submitted label.
#[allow(clippy::result_large_err)]
fn log_metadata_preflight(
    auth: Option<&crate::sesame::auth::AuthContext>,
    namespace: &str,
    query: &LogsQuery,
) -> Result<(), Response> {
    if let Some(auth) = auth
        && auth.token_name != crate::sesame::auth::SYSTEM_PRINCIPAL
        && auth
            .scoped_namespaces
            .as_ref()
            .is_some_and(|allowed| !allowed.iter().any(|value| value == namespace))
    {
        return Err(crate::sesame::auth::scope_refusal(
            "token scope does not allow this namespace",
        ));
    }
    if let Some(grep) = &query.grep {
        crate::ketchup::log_store::validate_grep(grep).map_err(log_query_error)?;
    }
    parse_stream(query.stream.as_deref()).map_err(log_query_error)?;
    if query.follow.unwrap_or(false) && query.stream.is_some() {
        return Err(log_query_error(
            crate::ketchup::types::KetchupError::QueryRejected {
                reason: "stream can't be combined with follow".into(),
            },
        ));
    }
    Ok(())
}

/// The store filter a request's query parameters ask for, or why they don't
/// make one.
fn log_filter(
    query: &LogsQuery,
) -> Result<crate::ketchup::log_store::LogFilter, crate::ketchup::types::KetchupError> {
    Ok(crate::ketchup::log_store::LogFilter {
        start: query.start,
        end: query.end,
        grep: query.grep.clone(),
        instance: query.instance.clone(),
        stream: parse_stream(query.stream.as_deref())?,
        tail: query.tail,
    })
}

/// `stdout`, `stderr` or nothing; any other value is refused.
fn parse_stream(
    stream: Option<&str>,
) -> Result<Option<crate::ketchup::types::LogStream>, crate::ketchup::types::KetchupError> {
    stream
        .map(|name| {
            crate::ketchup::types::LogStream::parse(name).ok_or_else(|| {
                crate::ketchup::types::KetchupError::QueryRejected {
                    reason: format!("stream {name:?} is neither stdout nor stderr"),
                }
            })
        })
        .transpose()
}

/// A refused query (a grep pattern that won't compile) is the caller's
/// mistake, so it's a 400 with the reason; anything else is ours.
fn log_query_error(error: crate::ketchup::types::KetchupError) -> Response {
    let status = match error {
        crate::ketchup::types::KetchupError::QueryRejected { .. } => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (
        status,
        Json(serde_json::json!({"error": error.to_string()})),
    )
        .into_response()
}

/// The members a cluster log query chooses from, with what gossip last said
/// about each: every member gossip remembers, so a suspect one is asked and
/// a dead one is named as dead (#2926). Without that table (small embedded
/// routers), the live members alone.
pub(super) async fn log_query_members(
    known: Option<&super::KnownMembers>,
    live: &RwLock<Vec<super::NodeMembershipInfo>>,
) -> Vec<(super::NodeMembershipInfo, crate::mustard::state::NodeState)> {
    match known {
        Some(known) => known.members().await,
        None => live
            .read()
            .await
            .iter()
            .map(|member| (member.clone(), crate::mustard::state::NodeState::Alive))
            .collect(),
    }
}

/// `GET /v1/logs/query/{app}/{namespace}?start=S&end=E&grep=G&tail=N`
///
/// Cross-node log query. Fans out to every live or suspect member (an app's
/// lines stay on each node it ever ran on, see
/// [`crate::ketchup::query::query_targets`]) and merges the answers in ingest
/// order.
pub(super) async fn logs_cross_node_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    known: Option<axum::Extension<super::KnownMembers>>,
    State(state): State<ApiState>,
    Path((app, namespace)): Path<(String, String)>,
    Query(mut query): Query<LogsQuery>,
) -> Response {
    if let Err(response) = log_metadata_preflight(auth.as_deref(), &namespace, &query) {
        return response;
    }
    let selection =
        match resolve_log_path(&state, &app, &namespace, query.instance.as_deref()).await {
            Ok(selection) => selection,
            Err(response) => return response,
        };
    let app = selection.logical_name.clone();
    query.instance = selection.selected_instance.clone();

    use crate::meat::types::AppId;

    if let Err(resp) = crate::sesame::auth::authorize_scoped(auth.as_deref(), &app, &namespace) {
        return resp;
    }
    if let Err(resp) = enforce_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Logs,
        &app,
        &namespace,
    )
    .await
    {
        return resp;
    }

    // A bad pattern would fail on every node and come back as an empty
    // result full of warnings; refuse it once, here.
    if let Some(grep) = &query.grep
        && let Err(error) = crate::ketchup::log_store::validate_grep(grep)
    {
        return log_query_error(error);
    }
    let stream = match parse_stream(query.stream.as_deref()) {
        Ok(stream) => stream,
        Err(error) => return log_query_error(error),
    };

    // Build a LogQuery from request params
    let log_query = LogQuery {
        app: app.clone(),
        namespace: namespace.clone(),
        start: query.start,
        end: query.end,
        grep: query.grep.clone(),
        instance: query.instance.clone(),
        stream,
        json_field: None,
        // The newest N cluster-wide are among each node's newest N, so every
        // node sends only its own tail; the merge below trims to N again.
        // Without a tail every node still sends at most its newest
        // DEFAULT_LOG_QUERY_ROWS (#2382), so ask for exactly that.
        tail: Some(crate::ketchup::log_store::query_row_limit(query.tail)),
    };

    // If we have council + membership, do cross-node fan-out
    if let (Some(council), Some(membership)) = (&state.council, &state.membership) {
        let app_id = AppId::new(&app, &namespace);

        // Where the app runs now; its history may be on any live member.
        // Read under the lock, copying out only the node ids, not the whole
        // desired state (#2453).
        let placed: Vec<String> = council
            .read_desired(|desired| {
                desired
                    .scheduling
                    .get(&app_id)
                    .map(|placements| placements.iter().map(|p| p.node_id.0.clone()).collect())
                    .unwrap_or_default()
            })
            .await;
        // Suspect members are asked too: a suspect node usually answers, and
        // leaving it out returned a stale tail with no sign of why (#2926).
        // Each node's deadline bounds what a suspect one that doesn't answer
        // costs.
        let members: Vec<crate::ketchup::query::QueryMember> =
            log_query_members(known.as_deref(), membership)
                .await
                .into_iter()
                .map(
                    |(member, member_state)| crate::ketchup::query::QueryMember {
                        node_id: member.node_id.0,
                        address: state.cluster_http.url(&member.address.to_string(), ""),
                        state: member_state,
                    },
                )
                .collect();
        let targets = crate::ketchup::query::query_targets(&placed, &members);
        // A placed node gossip marks dead or left, or doesn't list at all,
        // can't be asked; the warning names which.
        let mut warnings: Vec<LogQueryWarning> = targets
            .unreachable
            .iter()
            .cloned()
            .map(LogQueryWarning::from)
            .collect();
        let nodes = &targets.reachable;

        let node_count = nodes.len() + warnings.len();

        // Fan out to all reachable nodes
        let timeout = std::time::Duration::from_secs(10);
        match fan_out_query(
            &log_query,
            nodes,
            &state.cluster_http.client(),
            timeout,
            state.service_token.as_deref(),
        )
        .await
        {
            Ok(result) => {
                let mut entries = result.entries;
                // Each node that failed the fan-out becomes a warning that
                // keeps its cause, so the caller sees "wolf4 timed out after
                // 10s", not a silent empty or a bare "did not respond" (#282).
                warnings.extend(
                    result
                        .failures
                        .into_iter()
                        .map(|failure| targets.warning(failure)),
                );
                // Apply tail after merge (fan_out already merge-sorted)
                warnings.extend(cap_entries(&mut entries, query.tail));
                Json(LogQueryResult {
                    entries,
                    node_count,
                    warnings,
                })
                .into_response()
            }
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": e.to_string()})),
            )
                .into_response(),
        }
    } else {
        // Single-node mode: query local log store
        let Some(log_store) = &state.log_store else {
            return Json(LogQueryResult {
                entries: vec![],
                node_count: 1,
                warnings: vec![],
            })
            .into_response();
        };

        let filter = match log_filter(&query) {
            Ok(filter) => filter,
            Err(e) => return log_query_error(e),
        };
        // One statement: the read guard is dropped before the query runs
        // (#2449).
        let store = match log_store.read().await.snapshot().await {
            Ok(snapshot) => snapshot,
            Err(error) => return log_query_error(error),
        };
        match store.query_with(&app, &namespace, &filter).await {
            Ok(mut entries) => {
                let warnings = cap_entries(&mut entries, query.tail).into_iter().collect();
                Json(LogQueryResult {
                    entries,
                    node_count: 1,
                    warnings,
                })
                .into_response()
            }
            Err(e) => log_query_error(e),
        }
    }
}

/// Keep the newest lines the query's limit allows (`tail`, or the default
/// cap without one) from merged, oldest-first `entries`, and warn when the
/// answer met a limit the caller didn't choose (#2382): no tail, or one
/// above the maximum.
fn cap_entries(entries: &mut Vec<LogEntry>, tail: Option<usize>) -> Option<LogQueryWarning> {
    let limit = crate::ketchup::log_store::query_row_limit(tail);
    let reached = entries.len() >= limit;
    if entries.len() > limit {
        entries.drain(..entries.len() - limit);
    }
    let chosen = tail.is_some_and(|tail| tail <= limit);
    (reached && !chosen).then_some(LogQueryWarning::Truncated { limit })
}

/// `GET /v1/logs/sql?q=SELECT...` — query logs via DataFusion SQL.
pub(super) async fn logs_sql_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Response {
    // C3: this endpoint exposes the whole `logs` table. `LogStore::query`
    // filters by tenant; arbitrary SQL cannot be made to, so a scoped token
    // is refused rather than served another tenant's logs.
    if let Err(resp) = crate::sesame::auth::require_unscoped(auth.as_deref()) {
        return resp;
    }
    if let Err(resp) = enforce_cluster_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Logs,
    )
    .await
    {
        return resp;
    }
    let Some(log_store) = &state.log_store else {
        return Json(serde_json::json!({"error": "log store not enabled"})).into_response();
    };

    let Some(sql) = params.get("q") else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "missing 'q' query parameter"})),
        )
            .into_response();
    };

    // One statement: the read guard is dropped before the query runs
    // (#2449).
    let store = match log_store.read().await.snapshot().await {
        Ok(snapshot) => snapshot,
        Err(error) => return log_query_error(error),
    };
    // OBS5: bounded access — read-only, `logs`-table only, row- and
    // memory-capped. A rejected query is a 400, not a 500.
    match store.query_sql_json_bounded(sql).await {
        Ok(rows) => Json(rows).into_response(),
        Err(e @ crate::ketchup::types::KetchupError::QueryRejected { .. }) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": e.to_string()})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

/// `POST /v1/logs/export` request body.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LogsExportRequest {
    /// Where the Parquet files go — a path on the agent host, `file://`,
    /// `s3://` or `gs://`. Resolved agent-side, with the agent's credentials.
    pub(super) destination: String,
}

/// `POST /v1/logs/export` — export this node's Parquet log store now.
///
/// Serialises with periodic, pressure and offline exporters through the same
/// checkpoint lock. Success includes durable acknowledgement persistence.
pub(super) async fn logs_export_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Json(request): Json<LogsExportRequest>,
) -> Response {
    // Admin: this writes files wherever the destination points, using the
    // agent host's filesystem and object-store credentials. The files hold
    // every tenant's logs, so a scoped token is refused, as on the archive
    // routes.
    if let Err(resp) = authorize_log_archive(auth.as_deref()) {
        return resp;
    }
    if let Err(resp) = enforce_cluster_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Admin,
    )
    .await
    {
        return resp;
    }
    let Some(log_store) = &state.log_store else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "log store not enabled"})),
        )
            .into_response();
    };
    let data_dir = log_store.read().await.data_dir().to_path_buf();
    let mut checkpoint = crate::ketchup::export::ExportCheckpoint::default();
    let node_id = state
        .node_name
        .clone()
        .unwrap_or_else(|| "local".to_string());

    match crate::ketchup::export::export_logs(
        &data_dir,
        &request.destination,
        &node_id,
        &mut checkpoint,
    )
    .await
    {
        Ok(result) => Json(serde_json::json!({
            "files_exported": result.files_exported,
            "bytes_written": result.bytes_written,
            "node_id": node_id,
            "checkpoint_saved": true,
        }))
        .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

/// Who may read a node's whole log store through the archive routes, or
/// export it (`POST /v1/logs/export`).
///
/// The files hold every tenant's logs, and go straight back to the caller
/// or to a destination the caller names, so this is Admin-only, and a token
/// scoped to some apps or namespaces is refused: there's no filtering a
/// Parquet file.
#[allow(clippy::result_large_err)]
fn authorize_log_archive(auth: Option<&crate::sesame::auth::AuthContext>) -> Result<(), Response> {
    crate::sesame::auth::authorize(auth, crate::sesame::types::ApiRole::Admin)?;
    crate::sesame::auth::require_unscoped(auth)
}

fn log_archive_error(status: StatusCode, message: String) -> Response {
    (status, Json(serde_json::json!({"error": message}))).into_response()
}

/// `GET /v1/logs/archive` — this node's flushed log files, with each one's
/// size and SHA-256, for `relish logs-export` to copy.
pub(super) async fn logs_archive_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
) -> Response {
    if let Err(response) = authorize_log_archive(auth.as_deref()) {
        return response;
    }
    if let Err(response) = enforce_cluster_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Admin,
    )
    .await
    {
        return response;
    }
    let Some(log_store) = &state.log_store else {
        return log_archive_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "log store not enabled".to_string(),
        );
    };
    let data_dir = log_store.read().await.data_dir().to_path_buf();
    let node_id = state.node_name.as_deref().unwrap_or("local");
    match crate::ketchup::export::list_archive(&data_dir, node_id).await {
        Ok(listing) => Json(listing).into_response(),
        Err(error) => log_archive_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

/// `GET /v1/logs/archive/{name}` — stream one flushed log file.
///
/// Only a regular `.parquet` file directly in the store: not the checkpoint,
/// not a symlink, not a path that climbs out.
pub(super) async fn logs_archive_file_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Path(name): Path<String>,
) -> Response {
    if let Err(response) = authorize_log_archive(auth.as_deref()) {
        return response;
    }
    if let Err(response) = enforce_cluster_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Admin,
    )
    .await
    {
        return response;
    }
    if !crate::ketchup::export::is_archive_file_name(&name) {
        return log_archive_error(StatusCode::BAD_REQUEST, format!("not a log file: {name:?}"));
    }
    let Some(log_store) = &state.log_store else {
        return log_archive_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "log store not enabled".to_string(),
        );
    };
    let path = log_store.read().await.data_dir().join(&name);
    let opened = async {
        let metadata = tokio::fs::symlink_metadata(&path).await?;
        if !metadata.is_file() {
            return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        }
        Ok((crate::off_runtime_drop::open(&path).await?, metadata.len()))
    };
    match opened.await {
        Ok((file, size)) => (
            [
                (
                    axum::http::header::CONTENT_TYPE,
                    "application/octet-stream".to_string(),
                ),
                (axum::http::header::CONTENT_LENGTH, size.to_string()),
            ],
            axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(file)),
        )
            .into_response(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            log_archive_error(StatusCode::NOT_FOUND, format!("no log file {name}"))
        }
        Err(error) => log_archive_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}
