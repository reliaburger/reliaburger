//! Status routes: apps, instance status (local and cluster-wide), top,
//! jobs and the event stream.

use super::*;

/// List all instances.
/// `GET /v1/apps` — the currently deployed resources in the CLI plan's
/// identifier format, for `relish apply --dry-run` diffing.
///
/// Cluster mode answers from the council's desired state (authoritative and
/// cluster-wide: complete app, namespace and permission specifications),
/// merged with legacy agent resources and durable common job definitions.
/// Standalone uses its local agent plus the same persisted job definitions.
pub(super) async fn current_apps_handler(
    State(state): State<ApiState>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
) -> Response {
    use crate::bun::agent::CurrentResourceStatus;
    use crate::config::fingerprint::{app_fingerprint_in, app_resource_key, spec_fingerprint};
    let mut resources = std::collections::BTreeMap::<String, CurrentResourceStatus>::new();
    let local = match ask_agent(&state.cmd_tx, |response| AgentCommand::CurrentResources {
        response,
    })
    .await
    {
        Ok(local) => local,
        Err(_) => return agent_unavailable(),
    };
    for entry in local {
        resources.insert(entry.resource.clone(), entry);
    }
    if let Some(council) = &state.council {
        let desired = council.desired_state().await;
        for (app_id, effective) in &desired.apps {
            let resource = app_resource_key(&app_id.name, &app_id.namespace);
            // A plan compares the file with what it declared, not with the
            // fields policy defaults filled in beside it (#1118).
            let spec = desired.declared_apps.get(app_id).unwrap_or(effective);
            resources.insert(
                resource.clone(),
                CurrentResourceStatus {
                    resource,
                    image: spec.image.clone(),
                    fingerprint: app_fingerprint_in(spec, &app_id.namespace),
                    // The owner lives on the effective spec: a policy
                    // default can't fill it in, but a claim sets it there.
                    owner: effective.owner.clone(),
                },
            );
        }
        for (name, spec) in &desired.namespaces {
            let resource = format!("namespace.{name}");
            resources.insert(
                resource.clone(),
                CurrentResourceStatus {
                    resource,
                    image: None,
                    fingerprint: spec_fingerprint(spec),
                    owner: None,
                },
            );
        }
        for (name, spec) in &desired.permissions {
            let resource = format!("permission.{name}");
            resources.insert(
                resource.clone(),
                CurrentResourceStatus {
                    resource,
                    image: None,
                    fingerprint: spec_fingerprint(spec),
                    owner: None,
                },
            );
        }
        for (name, spec) in &desired.policies {
            let resource = format!("policy.{name}");
            resources.insert(
                resource.clone(),
                CurrentResourceStatus {
                    resource,
                    image: None,
                    fingerprint: spec_fingerprint(spec),
                    owner: None,
                },
            );
        }
    }
    let common = crate::bun::task_array_leader::read_task_arrays(&state).await;
    for (key, definition) in common.jobs().definitions() {
        let Some((namespace, name)) = key.split_once('/') else {
            continue;
        };
        let spec = deployed_job_spec(&common, namespace, name, &definition.definition);
        let resource = crate::config::fingerprint::job_resource_key(name, namespace);
        resources.insert(
            resource.clone(),
            CurrentResourceStatus {
                resource,
                image: spec.image.clone(),
                fingerprint: crate::config::fingerprint::job_fingerprint(&spec),
                owner: None,
            },
        );
    }
    let rows: Vec<_> = resources
        .into_values()
        .filter(|row| current_resource_visible(&row.resource, auth.as_deref()))
        .collect();
    Json(rows).into_response()
}

/// The spec a job definition was deployed from, for `relish plan` to
/// compare with the file: the newest deployment whose job admits to exactly
/// `definition`, declared image included (#1322). A definition no
/// deployment matches (one submitted through the job API) is read back from
/// its template and schedule.
fn deployed_job_spec(
    common: &crate::meat::task_array_store::TaskArrays,
    namespace: &str,
    name: &str,
    definition: &crate::meat::job::JobDefinition,
) -> crate::config::job::JobSpec {
    let deployed = common
        .deployments()
        .filter_map(|(_, deployment)| {
            let original = deployment.config.job.get(name)?;
            let mut admitted = crate::meat::job::JobDefinition::from_spec(original.clone());
            admitted.declared_image = deployment.declared_images.get(name).cloned();
            (original.namespace.as_deref().unwrap_or("default") == namespace
                && admitted == *definition)
                .then_some((deployment.submitted_at_epoch_secs, original))
        })
        .max_by_key(|(submitted, _)| *submitted);
    if let Some((_, original)) = deployed {
        return original.clone();
    }
    let mut spec = definition.template.clone();
    spec.schedule = definition
        .cron
        .as_ref()
        .map(|policy| policy.expression.clone());
    spec
}

#[cfg(test)]
mod deployed_job_tests {
    use super::deployed_job_spec;
    use crate::meat::task_array_store::{TaskArrayWrite, TaskArrays};

    /// #1322: a job deployed with a bound image still reads back as the
    /// deployment's spec, its declared image kept beside the definition.
    #[test]
    fn a_bound_job_reads_back_as_the_spec_it_was_deployed_from() {
        let digest = format!("sha256:{}", "e".repeat(64));
        let mut config = crate::config::Config::parse(&format!(
            "[job.tick]\nimage = 'test:v1@{digest}'\ncommand = ['true']\nschedule = '* * * * *'\nmax_attempts = 2\n"
        ))
        .unwrap();
        config.job.get_mut("tick").unwrap().namespace = Some("default".into());
        let mut arrays = TaskArrays::default();
        let mut next = 0;
        let mut ids = move || {
            next += 1;
            next
        };
        let operation_id = "f".repeat(32);
        for write in [
            TaskArrayWrite::DeployBegin {
                operation_id: operation_id.clone(),
                config: Box::new(config.clone()),
                declared_images: [("tick".to_string(), "test:v1".to_string())].into(),
                now_epoch_secs: 60,
            },
            TaskArrayWrite::DeployCommitted {
                operation_id,
                now_epoch_secs: 61,
            },
        ] {
            arrays.apply(&write, &mut ids).unwrap();
        }
        let record = arrays.jobs().definition("default", "tick").unwrap();
        assert_eq!(record.definition.declared_image.as_deref(), Some("test:v1"));
        assert_eq!(
            deployed_job_spec(&arrays, "default", "tick", &record.definition),
            config.job["tick"]
        );
    }
}

/// The preview endpoint must retain the caller's resource scope as status does.
fn current_resource_visible(
    resource: &str,
    auth: Option<&crate::sesame::auth::AuthContext>,
) -> bool {
    let Some((kind, label)) = resource.split_once('.') else {
        return false;
    };
    match kind {
        "app" | "job" => {
            let (namespace, name) = label.split_once('/').unwrap_or(("default", label));
            crate::sesame::auth::authorize_scoped(auth, name, namespace).is_ok()
        }
        "namespace" => auth
            .and_then(|context| context.scoped_namespaces.as_ref())
            .is_none_or(|namespaces| namespaces.iter().any(|namespace| namespace == label)),
        "permission" => auth.is_none_or(|context| {
            (context.scoped_namespaces.is_none() && context.scoped_apps.is_none())
                || context.token_name == label
        }),
        _ => false,
    }
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct StatusQuery {
    #[serde(default)]
    pub(super) cluster: bool,
}

pub(super) async fn status_handler(
    State(state): State<ApiState>,
    Query(query): Query<StatusQuery>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
) -> Response {
    let auth = auth.as_deref();
    let visible = |app: &str, namespace: &str| {
        crate::sesame::auth::authorize_scoped(auth, app, namespace).is_ok()
    };
    if !query.cluster {
        return match local_statuses(&state).await {
            Ok(mut statuses) => {
                statuses.retain(|status| visible(&status.app_name, &status.namespace));
                Json(statuses).into_response()
            }
            Err(error) => unavailable_response(error),
        };
    }
    // Peers answer the fan-out under this node's service token, which sees
    // everything, so the caller's scope has to be applied here.
    match cluster_statuses(&state).await {
        Ok(mut statuses) => {
            statuses
                .retain(|status| visible(&status.instance.app_name, &status.instance.namespace));
            Json(statuses).into_response()
        }
        Err(error) => unavailable_response(error),
    }
}

pub(super) async fn cluster_statuses(
    state: &ApiState,
) -> Result<Vec<crate::bun::agent::ClusterInstanceStatus>, String> {
    let (statuses, failures) = collect_cluster_statuses(state, CLUSTER_STATUS_TIMEOUT).await?;
    match failures.into_iter().next() {
        Some(failure) => Err(format!("status incomplete: {failure}")),
        None => Ok(statuses),
    }
}

/// Every node's workload statuses, plus one message per peer that didn't
/// answer. Only this node's own status failing is an error: callers decide
/// whether a partial cluster view is good enough.
pub(super) async fn collect_cluster_statuses(
    state: &ApiState,
    peer_timeout: std::time::Duration,
) -> Result<(Vec<crate::bun::agent::ClusterInstanceStatus>, Vec<String>), String> {
    let local_name = local_node_name(state);
    let local = local_statuses(state).await?;
    let (peers, failures) =
        fan_out_to_peers::<Vec<InstanceStatus>>(state, "/v1/status", peer_timeout).await;
    let mut statuses: Vec<_> = std::iter::once((local_name, local))
        .chain(peers)
        .flat_map(|(node, instances)| {
            instances
                .into_iter()
                .map(move |instance| crate::bun::agent::ClusterInstanceStatus {
                    node: node.clone(),
                    instance,
                })
        })
        .collect();
    statuses.sort_by(|left, right| {
        (&left.node, &left.instance.namespace, &left.instance.id).cmp(&(
            &right.node,
            &right.instance.namespace,
            &right.instance.id,
        ))
    });
    Ok((statuses, failures))
}

/// `GET /v1/top[?cluster=true]`: workloads with their latest CPU and memory.
///
/// Without `cluster` a node answers for itself. With it, the node merges its
/// own rows with every peer's; a peer that doesn't answer becomes a warning
/// rather than failing the whole view, so `relish top` still works while a
/// node is down.
pub(super) async fn top_handler(
    State(state): State<ApiState>,
    Query(query): Query<StatusQuery>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
) -> Response {
    let auth = auth.as_deref();
    // CPU and memory are metrics, so a `[permission]` spec must grant
    // `metrics` on a row's app for the caller to see it (B18).
    let permissions = permission_map(&state).await;
    let visible = |row: &crate::bun::top::TopRow| {
        let (app, namespace) = (&row.instance.app_name, &row.instance.namespace);
        crate::sesame::auth::authorize_scoped(auth, app, namespace).is_ok()
            && crate::sesame::auth::authorize_permission(
                auth,
                crate::config::PermissionAction::Metrics,
                app,
                namespace,
                &permissions,
            )
            .is_ok()
    };
    let mut rows = match local_top_rows(&state).await {
        Ok(rows) => rows,
        Err(error) => return unavailable_response(error),
    };
    if !query.cluster {
        rows.retain(visible);
        return Json(rows).into_response();
    }
    let (peers, warnings) =
        fan_out_to_peers::<Vec<crate::bun::top::TopRow>>(&state, "/v1/top", CLUSTER_STATUS_TIMEOUT)
            .await;
    rows.extend(peers.into_iter().flat_map(|(_, peer_rows)| peer_rows));
    // Peers answered with the node's service token, which sees everything,
    // so the caller's scope applies here.
    rows.retain(visible);
    rows.sort_by(|left, right| {
        (&left.node, &left.instance.namespace, &left.instance.id).cmp(&(
            &right.node,
            &right.instance.namespace,
            &right.instance.id,
        ))
    });
    Json(crate::bun::top::ClusterTop { rows, warnings }).into_response()
}

/// Each instance's latency, keyed by namespace, app and instance id.
type LocalLatency =
    std::collections::HashMap<(String, String, String), crate::bun::top::TopLatency>;

/// The CPU and memory samples since `since` in this node's metrics store,
/// newest per instance, the throttled percent over the newest interval of
/// its CPU period counters, and each instance's request rate and latency
/// (#2849). Both queries run on one snapshot. The store's read guard is
/// held only to copy that snapshot, in one statement, not through the
/// queries (#2530): `relish top` used to hold it through its query, and the
/// collector's write and every read queued behind that write waited for
/// it. Missing samples give empty maps.
pub(super) async fn local_top_samples(
    mayo: &tokio::sync::RwLock<crate::mayo::store::MayoStore>,
    since: u64,
) -> (
    std::collections::HashMap<(String, u32), crate::bun::top::Usage>,
    LocalLatency,
) {
    use crate::bun::top::{CPU_METRIC, MEMORY_METRIC, PERIODS_METRIC, THROTTLED_PERIODS_METRIC};
    let Ok(snapshot) = mayo.read().await.snapshot_since(since).await else {
        return Default::default();
    };
    let usage = snapshot
        .query_names_since(
            &[
                CPU_METRIC,
                MEMORY_METRIC,
                PERIODS_METRIC,
                THROTTLED_PERIODS_METRIC,
            ],
            since,
        )
        .await
        .map(|samples| crate::bun::top::latest_usage(&samples))
        .unwrap_or_default();
    let latency = super::node_info::stored_latency_rows(&snapshot, since)
        .await
        .map(|rows| crate::bun::top::latest_latency(&rows))
        .unwrap_or_default();
    (usage, latency)
}

/// This node's workloads joined to their latest samples in its own store.
pub(super) async fn local_top_rows(
    state: &ApiState,
) -> Result<Vec<crate::bun::top::TopRow>, String> {
    let statuses = local_statuses(state).await?;
    let (usage, latency) = match &state.mayo {
        Some(mayo) => {
            let window = crate::bun::top::usage_window_secs(
                state.static_capabilities.app_scrape_interval_secs,
            );
            let since = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                .saturating_sub(window);
            // Missing samples leave the columns empty; they don't hide the
            // workloads themselves.
            local_top_samples(mayo, since).await
        }
        None => Default::default(),
    };
    let node = local_node_name(state);
    let mut rows = crate::bun::top::node_rows(&node, statuses, &usage);
    // #2849: request rate beside latency, for apps with a latency histogram.
    crate::bun::top::add_latency(&mut rows, &latency);
    // Array tasks run outside the supervisor, so they have no instance
    // status; the executor's telemetry says what runs here and what it uses.
    if let Some(executor) = &state.task_arrays.node {
        let telemetry = executor.telemetry();
        let running = telemetry
            .usage_targets()
            .into_iter()
            .map(|(labels, (running, _))| (labels, running))
            .collect();
        crate::bun::top::add_job_rows(&node, &mut rows, running, &telemetry.usage());
    }
    Ok(rows)
}

/// Singleton runs retain the ordinary status view without expanding indexed jobs.
pub(super) async fn common_local_statuses(state: &ApiState) -> Vec<InstanceStatus> {
    use crate::grill::Grill;
    use crate::meat::task_array::ChunkId;
    let Some(node) = &state.task_arrays.node else {
        return Vec::new();
    };
    let arrays = crate::bun::task_array_leader::read_task_arrays(state).await;
    let local = crate::meat::NodeId::new(local_node_name(state));
    let mut rows = Vec::new();
    let mut observations = futures_util::stream::FuturesUnordered::new();
    for (id, run) in arrays.jobs().runs() {
        let Some(record) = arrays.get(id).filter(|record| record.state.spec.count == 1) else {
            continue;
        };
        let owned = record.state.held_by(&local).is_some()
            || record
                .state
                .accepted_grant(ChunkId(0))
                .and_then(|grant| grant.owner)
                .is_some_and(|owner| owner == local);
        if state.council.is_some() && !owned {
            continue;
        }
        let summary = record.state.summary();
        let mut row = InstanceStatus {
            id: format!("run-{id}"),
            app_name: run.name.clone(),
            namespace: run.namespace.clone(),
            state: common_job_state(summary.status, !run.unknown_owners.is_empty()).into(),
            restart_count: u32::try_from(summary.retried).unwrap_or(u32::MAX),
            host_port: None,
            exit_code: (summary.succeeded == 1).then_some(0),
            pid: None,
            runtime_unknown: !run.unknown_owners.is_empty(),
            status_age_ms: None,
            age_seconds: None,
            image: None,
            data_on_node: false,
            sidecars: Vec::new(),
            reason: None,
            health: None,
            runtime_state: None,
        };
        if let Some((runtime, physical, binding)) = node.singleton_runtime(id) {
            let index = rows.len();
            row.runtime_unknown = true;
            observations.push(async move {
                let retired = binding.retired();
                let result = tokio::select! {
                    biased;
                    () = retired.cancelled() => Err(crate::grill::GrillError::StateUnavailable { instance: physical.clone(), reason: "original job runtime generation retired".into() }),
                    result = async {
                        let status = runtime.state(&physical).await?;
                        let pid = runtime.pid(&physical).await?;
                        Ok::<_, crate::grill::GrillError>((status, pid))
                    } => result,
                };
                drop(binding);
                (index, result)
            });
        } else if !summary.status.is_terminal() && !row.runtime_unknown {
            row.state = "pending".into();
        }
        for view in state.task_arrays.node_views(id).await {
            row.restart_count = row
                .restart_count
                .max(u32::try_from(view.counters.retried).unwrap_or(u32::MAX));
        }
        rows.push(row);
    }
    // One deadline for the bounded inventory, rather than two seconds per run.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while let Ok(Some((index, result))) =
        tokio::time::timeout_at(deadline, observations.next()).await
    {
        if let Ok((status, pid)) = result {
            let row = &mut rows[index];
            row.pid = pid;
            row.runtime_unknown = row.state == "unknown";
            if !row.runtime_unknown {
                row.state = match status {
                    crate::grill::ContainerState::Running => "running",
                    _ => "pending",
                }
                .into();
            }
        }
    }
    rows
}

fn common_job_state(
    status: crate::meat::task_array_state::TaskArrayStatus,
    unknown: bool,
) -> &'static str {
    use crate::meat::task_array_state::TaskArrayStatus;
    if unknown && !status.is_terminal() {
        return "unknown";
    }
    match status {
        TaskArrayStatus::Succeeded => "stopped",
        TaskArrayStatus::Failed | TaskArrayStatus::CompletedWithFailures => "failed",
        TaskArrayStatus::Cancelled => "cancelled",
        TaskArrayStatus::Stopping => "stopping",
        TaskArrayStatus::Running => "running",
    }
}

/// List all run-to-completion workload instances.
///
/// `?cluster=true` merges every live member's jobs, each tagged with its
/// node, and names any member that didn't answer. Either way the rows are
/// trimmed to the caller's token scope.
#[derive(Debug, Default, Deserialize)]
pub(super) struct JobsQuery {
    #[serde(default)]
    cluster: bool,
    #[serde(default)]
    local: bool,
}

pub(super) async fn jobs_handler(
    State(state): State<ApiState>,
    Query(query): Query<JobsQuery>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
) -> Response {
    let auth = auth.as_deref();
    let visible = |job: &crate::bun::agent::JobStatus| {
        crate::sesame::auth::authorize_scoped(auth, &job.name, &job.namespace).is_ok()
    };
    let mut common = Vec::new();
    if !query.local {
        let arrays = crate::bun::task_array_leader::read_task_arrays(&state).await;
        let now = crate::meat::batch_ids::epoch_now_secs();
        for (id, run) in arrays.jobs().runs() {
            let Some(record) = arrays.get(id) else {
                continue;
            };
            let summary = record.state.summary();
            let live_retries = state
                .task_arrays
                .node_views(id)
                .await
                .iter()
                .map(|view| view.counters.retried)
                .sum::<u64>();
            common.push(crate::bun::agent::JobStatus {
                name: run.name.clone(),
                namespace: run.namespace.clone(),
                instance_id: format!("run-{id}"),
                image: record.template.image.clone().unwrap_or_else(|| {
                    record
                        .template
                        .exec
                        .as_ref()
                        .map_or("script".into(), |path| path.display().to_string())
                }),
                state: common_job_state(summary.status, !run.unknown_owners.is_empty()).into(),
                restart_count: u32::try_from(summary.retried.max(live_retries)).unwrap_or(u32::MAX),
                age_seconds: now.saturating_sub(record.state.submitted_at_epoch_secs),
            });
        }
        for (key, record) in arrays
            .jobs()
            .definitions()
            .filter(|(_, record)| record.definition.cron.is_some())
        {
            let Some((namespace, name)) = key.split_once('/') else {
                continue;
            };
            common.push(crate::bun::agent::JobStatus {
                name: name.into(),
                namespace: namespace.into(),
                instance_id: format!("definition-{key}"),
                image: record
                    .definition
                    .template
                    .image
                    .clone()
                    .unwrap_or_else(|| "scheduled process".into()),
                state: "scheduled".into(),
                restart_count: 0,
                age_seconds: 0,
            });
        }
        common.retain(visible);
    }
    // Every job runs through the common lifecycle, so the cluster's run and
    // definition records are the whole answer: no node keeps jobs of its own.
    if !query.cluster {
        return Json(common).into_response();
    }
    let mut jobs = crate::bun::cluster_view::merge_jobs(vec![("cluster".into(), common)]);
    jobs.retain(|job| visible(&job.row));
    let warnings = Vec::new();
    Json(crate::bun::cluster_view::ClusterJobs { jobs, warnings }).into_response()
}

#[derive(Deserialize)]
pub(super) struct EventsQuery {
    pub(super) limit: Option<usize>,
    pub(super) app: Option<String>,
    pub(super) severity: Option<crate::bun::events::EventSeverity>,
    /// Answer from this node's store only. Set on the fan-out's own requests
    /// so a peer never fans out again.
    #[serde(default)]
    pub(super) local: bool,
    /// Stream this node's new events over SSE instead of listing. The feed a
    /// cluster-wide live stream reads from each member; always this node's
    /// own events.
    #[serde(default)]
    pub(super) follow: bool,
}

/// The request a peer gets for its share of `/v1/events`: the same filters,
/// answered from its own store.
//
// A plain function rather than inline in the handler because the URL
// serializer holds a non-`Send` reference; kept out of the async body it
// can't make the handler's future un-`Send`.
pub(super) fn peer_events_path(query: &EventsQuery, limit: usize) -> String {
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    params.append_pair("limit", &limit.to_string());
    params.append_pair("local", "true");
    if let Some(app) = &query.app {
        params.append_pair("app", app);
    }
    if let Some(severity) = query.severity
        && let Ok(serde_json::Value::String(severity)) = serde_json::to_value(severity)
    {
        params.append_pair("severity", &severity);
    }
    format!("/v1/events?{}", params.finish())
}

/// Return the newest events across the cluster, oldest first, or with
/// `follow=true` stream them live over SSE.
///
/// Each node keeps its own bounded store, so the node asked merges its own
/// with every live member's and names any member that didn't answer. A
/// live stream does the same: this node's new events and every member's,
/// unless `local=true` asks for this node's alone (the feed the merge
/// itself reads from each member).
///
/// A token scoped to some apps or namespaces sees only the events about
/// them (#1125): that's the stream a controller reads. An event that names
/// no namespace, a token being created say, is for unscoped tokens only.
pub(super) async fn events_handler(
    watch: Option<axum::Extension<crate::sesame::auth::CredentialWatch>>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Query(query): Query<EventsQuery>,
) -> Response {
    let auth = auth.map(|extension| extension.0);
    if query.follow {
        let (events_tx, events_rx) = mpsc::channel(256);
        let Some(relay) = spawn_local_event_relay(&state, events_tx.clone()).await else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if !query.local {
            tokio::spawn(relay_peer_events(state.clone(), events_tx));
        }
        let app = query.app.clone();
        let severity = query.severity;
        let stream = ReceiverStream::new(events_rx).filter_map(move |event| {
            let shown = event_visible(auth.as_ref(), &event)
                && app
                    .as_deref()
                    .is_none_or(|app| event.app.as_deref() == Some(app))
                && severity.is_none_or(|level| event.severity >= level);
            async move {
                if !shown {
                    return None;
                }
                let json = serde_json::to_string(&event).ok()?;
                Some(Ok::<_, std::convert::Infallible>(
                    Event::default().data(json),
                ))
            }
        });
        // The relays end when the client goes: their sender's receiver is
        // dropped with the response stream.
        drop(relay);
        // Authenticated once, at the start; the watch ends the stream when
        // its token is revoked or expires (#2399).
        return crate::sesame::auth::end_with_credential(
            Sse::new(stream)
                .keep_alive(axum::response::sse::KeepAlive::new().interval(EVENT_KEEP_ALIVE))
                .into_response(),
            watch.map(|extension| extension.0),
            crate::sesame::auth::credential_ended_warning(),
        );
    }
    let limit = query.limit.unwrap_or(100);
    Json(cluster_recent_events(&state, &query, limit, auth.as_ref()).await).into_response()
}

/// Whether `auth` is limited to some apps or namespaces. The bootstrap
/// window and the service principal aren't.
fn is_scoped(auth: Option<&crate::sesame::auth::AuthContext>) -> bool {
    auth.is_some_and(|context| {
        context.token_name != crate::sesame::auth::SYSTEM_PRINCIPAL
            && (context.scoped_apps.is_some() || context.scoped_namespaces.is_some())
    })
}

/// Whether `auth` may see `event` (#1125). A scoped token sees an event
/// about an app its scope allows, or about a namespace its scope names
/// when it isn't limited to some apps, and nothing else.
pub(super) fn event_visible(
    auth: Option<&crate::sesame::auth::AuthContext>,
    event: &crate::bun::events::ClusterEvent,
) -> bool {
    if !is_scoped(auth) {
        return true;
    }
    let Some(namespace) = event.namespace.as_deref() else {
        return false;
    };
    match event.app.as_deref() {
        Some(app) => crate::sesame::auth::authorize_scoped(auth, app, namespace).is_ok(),
        None => auth.is_some_and(|context| {
            context.scoped_apps.is_none()
                && context
                    .scoped_namespaces
                    .as_ref()
                    .is_some_and(|namespaces| namespaces.iter().any(|name| name == namespace))
        }),
    }
}

/// The newest `limit` events matching `query` that `auth` may see, from
/// this node and, unless the query is `local`, every live member, oldest
/// first.
///
/// A scoped caller's events are a slice of everyone's (#1125), so each
/// store is read whole and each node's answer is trimmed to that slice
/// before the merge takes the newest `limit` (#1322). Trimming after the
/// merge would let a busy namespace on one node push another node's older
/// events for this caller out of the window.
async fn cluster_recent_events(
    state: &ApiState,
    query: &EventsQuery,
    limit: usize,
    auth: Option<&crate::sesame::auth::AuthContext>,
) -> crate::bun::cluster_view::ClusterEvents {
    let read = if is_scoped(auth) {
        crate::bun::events::EVENT_BUFFER_CAP
    } else {
        limit
    };
    let local = match &state.events {
        Some(events) => events
            .read()
            .await
            .recent(read, query.app.as_deref(), query.severity),
        None => Vec::new(),
    };
    let mut answers = vec![(local_node_name(state), local)];
    let mut warnings = Vec::new();
    if !query.local {
        let path = peer_events_path(query, read);
        let (peers, failures) = fan_out_to_peers::<crate::bun::cluster_view::ClusterEvents>(
            state,
            &path,
            CLUSTER_STATUS_TIMEOUT,
        )
        .await;
        answers.extend(peers.into_iter().map(|(node, view)| (node, view.events)));
        warnings = failures;
    }
    for (_, events) in &mut answers {
        events.retain(|event| event_visible(auth, event));
    }
    crate::bun::cluster_view::ClusterEvents {
        events: crate::bun::cluster_view::merge_events(answers, limit),
        warnings,
    }
}

/// Copy this node's new events into `events`, each tagged with this node's
/// name as its recorder (and as its node, when it names none), until
/// `events` closes. `None` when the node keeps no events.
/// Subscribes before it returns, so nothing recorded afterwards is missed.
async fn spawn_local_event_relay(
    state: &ApiState,
    events: mpsc::Sender<crate::bun::events::ClusterEvent>,
) -> Option<tokio::task::AbortHandle> {
    let mut receiver = state.events.as_ref()?.read().await.subscribe();
    let node = local_node_name(state);
    Some(
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = events.closed() => return,
                    event = receiver.recv() => match event {
                        Ok(mut event) => {
                            event.node.get_or_insert_with(|| node.clone());
                            event.recorder = Some(node.clone());
                            if events.send(event).await.is_err() {
                                return;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                    },
                }
            }
        })
        .abort_handle(),
    )
}

/// Relay every other live member's new events into `events` until it
/// closes. Every [`super::logs::LOG_FOLLOW_REFRESH`] it re-reads the
/// membership, opens a feed to each member it isn't reading yet, and drops
/// the feeds of members that left; a feed that ends is reopened on the next
/// pass.
async fn relay_peer_events(
    state: ApiState,
    events: mpsc::Sender<crate::bun::events::ClusterEvent>,
) {
    let Some(membership) = state.membership.clone() else {
        return;
    };
    let self_name = local_node_name(&state);
    let mut feeds: std::collections::HashMap<String, tokio::task::AbortHandle> =
        std::collections::HashMap::new();
    loop {
        let members = membership.read().await.clone();
        feeds.retain(|node, feed| {
            let alive = members.iter().any(|member| &member.node_id.0 == node);
            if !alive {
                feed.abort();
            }
            alive && !feed.is_finished()
        });
        for member in members {
            let node = member.node_id.0.clone();
            if node == self_name || feeds.contains_key(&node) {
                continue;
            }
            let url = state.cluster_http.url(
                &member.address.to_string(),
                "/v1/events?follow=true&local=true",
            );
            let mut request = state.cluster_http.client().get(url);
            if let Some(token) = &state.service_token {
                request = request.bearer_auth(token);
            }
            let events = events.clone();
            let name = node.clone();
            let feed = tokio::spawn(async move {
                let _ = relay_one_peer_feed(request, &name, &events, EVENT_FEED_IDLE).await;
            });
            feeds.insert(node, feed.abort_handle());
        }
        tokio::select! {
            () = events.closed() => break,
            () = tokio::time::sleep(super::logs::LOG_FOLLOW_REFRESH) => {}
        }
    }
    for feed in feeds.into_values() {
        feed.abort();
    }
}

/// How often a followed event stream carries a keep-alive comment when it has
/// no event to send. The manual promises it to controllers, so a client can
/// tell a quiet stream from a dead one (#3220).
const EVENT_KEEP_ALIVE: std::time::Duration = std::time::Duration::from_secs(15);

/// How long a member's event feed may stay silent, keep-alives included,
/// before it counts as dead: three keep-alives missed.
const EVENT_FEED_IDLE: std::time::Duration =
    std::time::Duration::from_secs(3 * EVENT_KEEP_ALIVE.as_secs());

/// Read one member's SSE feed of new events into `events`, each with
/// `node` as its recorder, and as its node when the member named none.
///
/// The feed ends with an error once nothing, not even a keep-alive, has
/// arrived for `idle`. A member that died without closing the connection
/// (a power cut, a frozen VM) never ends it otherwise: TCP only notices a
/// dead peer when it sends, and a reader never does. [`relay_peer_events`]
/// opens a finished feed again on its next pass (#3220).
async fn relay_one_peer_feed(
    request: reqwest::RequestBuilder,
    node: &str,
    events: &mpsc::Sender<crate::bun::events::ClusterEvent>,
    idle: std::time::Duration,
) -> Result<(), String> {
    let response = tokio::time::timeout(std::time::Duration::from_secs(5), request.send())
        .await
        .map_err(|_| format!("node {node}: event feed did not start within 5s"))?
        .map_err(|error| format!("node {node}: event feed failed: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "node {node}: event feed refused: {}",
            response.status()
        ));
    }
    let mut decoder = crate::ketchup::sse::SseDecoder::default();
    let mut body = response.bytes_stream();
    loop {
        let Ok(next) = tokio::time::timeout(idle, body.next()).await else {
            return Err(format!(
                "node {node}: event feed silent for {}s",
                idle.as_secs_f64()
            ));
        };
        let Some(chunk) = next else {
            return Ok(());
        };
        let chunk = chunk.map_err(|error| format!("node {node}: event feed broke: {error}"))?;
        for frame in decoder.push(&chunk) {
            let Ok(mut event) =
                serde_json::from_str::<crate::bun::events::ClusterEvent>(&frame.data)
            else {
                continue;
            };
            event.node.get_or_insert_with(|| node.to_string());
            event.recorder = Some(node.to_string());
            if events.send(event).await.is_err() {
                return Ok(());
            }
        }
    }
}

/// Upgrade an authenticated request to the live event stream.
pub(super) async fn ws_events_handler(
    watch: Option<axum::Extension<crate::sesame::auth::CredentialWatch>>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    upgrade: WebSocketUpgrade,
) -> Response {
    // The same events as `/v1/events`, live: they span every namespace, so a
    // scoped token is refused before the upgrade, as it is there (C3).
    if let Err(resp) = crate::sesame::auth::require_unscoped(auth.as_deref()) {
        return resp;
    }
    upgrade
        .on_upgrade(move |socket| {
            ws_events_session(socket, state, watch.map(|extension| extension.0))
        })
        .into_response()
}

/// How many recent events a live stream opens with.
const LIVE_EVENTS_BACKLOG: usize = 50;

/// The live event stream: the cluster's recent events, oldest first, then
/// every member's new ones as they happen, each tagged with its node.
///
/// This node's feed subscribes before the backlog is read, so an event that
/// lands in between arrives in both; it's dropped from the live half by
/// [`live_event_identity`]. A member's events are relayed from its own
/// `follow=true&local=true` feed, so a peer never fans out again.
pub(super) async fn ws_events_session(
    mut socket: WebSocket,
    state: ApiState,
    watch: Option<crate::sesame::auth::CredentialWatch>,
) {
    let (events_tx, mut events_rx) = mpsc::channel::<crate::bun::events::ClusterEvent>(256);
    let Some(local_feed) = spawn_local_event_relay(&state, events_tx.clone()).await else {
        return;
    };
    let backlog_query = EventsQuery {
        limit: Some(LIVE_EVENTS_BACKLOG),
        app: None,
        severity: None,
        local: false,
        follow: false,
    };
    // The socket refuses scoped tokens before the upgrade, so nothing is
    // trimmed.
    let backlog = cluster_recent_events(&state, &backlog_query, LIVE_EVENTS_BACKLOG, None)
        .await
        .events;
    let sent: std::collections::HashSet<_> = backlog.iter().map(live_event_identity).collect();
    let peers = tokio::spawn(relay_peer_events(state.clone(), events_tx));
    let send = |event: &crate::bun::events::ClusterEvent| {
        serde_json::to_string(event)
            .ok()
            .map(|json| Message::Text(json.into()))
    };
    let credential_ended = crate::sesame::auth::credential_ended(watch);
    tokio::pin!(credential_ended);
    'session: {
        for event in &backlog {
            if let Some(message) = send(event)
                && socket.send(message).await.is_err()
            {
                break 'session;
            }
        }
        loop {
            tokio::select! {
                event = events_rx.recv() => {
                    let Some(event) = event else { break 'session };
                    if sent.contains(&live_event_identity(&event)) {
                        continue;
                    }
                    if let Some(message) = send(&event)
                        && socket.send(message).await.is_err()
                    {
                        break 'session;
                    }
                }
                message = socket.recv() => if message.is_none() { break 'session; },
                () = &mut credential_ended => {
                    let _ = socket.send(super::logs::credential_ended_close()).await;
                    break 'session;
                }
            }
        }
    }
    local_feed.abort();
    peers.abort();
}

/// What tells one streamed event from another: the node that recorded it,
/// its sequence there and its time. Sequences are per process, so the
/// recorder, not the node the event is about, owns them (#3170); and a
/// member that restarts reuses them, so the timestamp keeps its new events
/// from passing as the backlog's.
pub(super) fn live_event_identity(
    event: &crate::bun::events::ClusterEvent,
) -> (Option<String>, u64, u64) {
    (event.recorder.clone(), event.sequence, event.timestamp)
}

/// Status for a specific app.
pub(super) async fn status_app_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Path((app, namespace)): Path<(String, String)>,
) -> Response {
    let selection = match super::logs::resolve_log_path(&state, &app, &namespace, None).await {
        Ok(selection) => selection,
        Err(response) => return response,
    };
    let app = selection.logical_name;

    if let Err(resp) = crate::sesame::auth::authorize_scoped(auth.as_deref(), &app, &namespace) {
        return resp;
    }
    match local_statuses(&state).await.map_err(unavailable_response) {
        Ok(statuses) => {
            let filtered: Vec<&InstanceStatus> = statuses
                .iter()
                .filter(|s| {
                    s.app_name == app
                        && s.namespace == namespace
                        && selection
                            .selected_instance
                            .as_ref()
                            .is_none_or(|id| &s.id == id)
                })
                .collect();
            if filtered.is_empty() {
                (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({ "error": format!("app {app} not found in {namespace}") })),
                )
                    .into_response()
            } else {
                Json(serde_json::json!(filtered)).into_response()
            }
        }
        Err(response) => response,
    }
}

#[cfg(test)]
mod event_feed_tests {
    use std::time::Duration;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::sync::mpsc;

    use super::relay_one_peer_feed;

    /// A peer that answers a feed's request with its headers and then never
    /// sends another byte, as a node that died without closing its
    /// connections does (#3220). Returns its address.
    async fn silent_peer() -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                      transfer-encoding: chunked\r\n\r\n",
                )
                .await
                .unwrap();
            // Hold the connection open, silent, for longer than any test.
            tokio::time::sleep(Duration::from_secs(600)).await;
            drop(socket);
        });
        address
    }

    /// #3220: a member's feed only reopens once it ends, and a member that
    /// died without closing the connection never ended it, so the stream
    /// went deaf to that member for good. A feed silent past its bound ends,
    /// keep-alives included, so the next refresh opens it again.
    #[tokio::test]
    async fn a_peer_feed_that_falls_silent_ends_so_it_can_be_reopened() {
        let address = silent_peer().await;
        let request = crate::http_client::builder()
            .build()
            .unwrap()
            .get(format!("http://{address}/v1/events"));
        let (events, _receiver) = mpsc::channel(4);
        let ended = tokio::time::timeout(
            Duration::from_secs(10),
            relay_one_peer_feed(request, "peer", &events, Duration::from_millis(300)),
        )
        .await
        .expect("a silent feed must end once it's been silent past its bound");
        let error = ended.expect_err("a silent feed ends with an error naming it");
        assert!(
            error.contains("node peer") && error.contains("silent"),
            "{error}"
        );
    }

    /// A feed that carries only keep-alive comments is alive: each one
    /// resets the bound, and none is an event.
    #[tokio::test]
    async fn keep_alive_comments_keep_a_peer_feed_open() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n")
                .await
                .unwrap();
            for _ in 0..10 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if socket.write_all(b":\n\n").await.is_err() {
                    return;
                }
            }
        });
        let request = crate::http_client::builder()
            .build()
            .unwrap()
            .get(format!("http://{address}/v1/events"));
        let (events, mut receiver) = mpsc::channel(4);
        let ended = tokio::time::timeout(
            Duration::from_secs(10),
            relay_one_peer_feed(request, "peer", &events, Duration::from_millis(300)),
        )
        .await
        .expect("the feed ends when the peer closes it");
        // Ten comments 100 ms apart outlast the 300 ms bound only if each
        // one resets it; the peer then closes the feed, which is no error.
        assert_eq!(ended, Ok(()));
        assert!(receiver.try_recv().is_err(), "a comment isn't an event");
    }
}
