//! Brioche web UI routes: login and session, the dashboard, detail pages
//! and htmx fragments.

use super::*;

/// Render the dashboard login page.
pub(super) async fn login_handler() -> Response {
    axum::response::Html(crate::brioche::login::render_login(None)).into_response()
}

/// Form body for the login/session exchange.
#[derive(Deserialize)]
pub(super) struct SessionForm {
    pub(super) token: String,
}

/// Exchange an API token for a read-only session cookie.
///
/// The browser posts a token once; on success it receives an `HttpOnly`,
/// `SameSite=Strict` cookie and is redirected to the dashboard. The session
/// is read-only regardless of the token's role.
pub(super) async fn ui_session_handler(
    State(auth): State<crate::sesame::auth::AuthState>,
    tls: Option<axum::Extension<crate::sesame::connection::TlsTransport>>,
    axum::Form(form): axum::Form<SessionForm>,
) -> Response {
    // Accept the internal service token or any valid user token. The session
    // inherits the presented token's scope (C3), so a tenant-scoped token
    // cannot widen to cluster-wide reads by exchanging itself for a cookie. It
    // also records which exact token it came from and that token's expiry
    // (B11), so the auth middleware can end it when the token is revoked or
    // lapses.
    let identity = if auth
        .service_token
        .as_deref()
        .is_some_and(|s| crate::sesame::auth::tokens_equal(&form.token, s))
    {
        // The operator presented the real service token; the session is
        // unconfined (but still read-only), matching the service principal.
        Some((
            crate::sesame::session::SessionIdentity {
                token_name: crate::sesame::auth::SYSTEM_PRINCIPAL.to_string(),
                principal_id: crate::sesame::auth::SYSTEM_PRINCIPAL.to_string(),
                scope: crate::sesame::types::TokenScope::default(),
            },
            None,
        ))
    } else {
        // Verify through the same path as a bearer (B12): a malformed token
        // is refused by a string check before any hashing, and a well-shaped
        // one costs a single SHA-256 (#912), so junk logins on this
        // unauthenticated route can't pin the CPU or memory.
        let tokens = auth.tokens.read().await;
        crate::sesame::auth::authenticate(&form.token, &tokens)
            .ok()
            .map(|ctx| {
                // A session opened with a rotated-out secret lives no longer
                // than that secret's grace period.
                let expires_at = crate::sesame::auth::find_credential(&ctx.principal_id, &tokens)
                    .and_then(|credential| credential.valid_until);
                (
                    crate::sesame::session::SessionIdentity {
                        token_name: ctx.token_name,
                        principal_id: ctx.principal_id,
                        scope: crate::sesame::types::TokenScope {
                            apps: ctx.scoped_apps,
                            namespaces: ctx.scoped_namespaces,
                        },
                    },
                    expires_at,
                )
            })
    };

    let Some((identity, expires_at)) = identity else {
        return (
            StatusCode::UNAUTHORIZED,
            axum::response::Html(crate::brioche::login::render_login(Some(
                "invalid or expired token",
            ))),
        )
            .into_response();
    };

    let session = auth.sessions.create(identity, expires_at).await;
    // The cookie lives no longer than the session, which lives no longer
    // than the token.
    let cookie = format!(
        "{}={}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}{}",
        crate::sesame::session::SESSION_COOKIE,
        session.id,
        session.lifetime.as_secs(),
        secure_attribute(tls.is_some()),
    );
    (
        [(axum::http::header::SET_COOKIE, cookie)],
        axum::response::Redirect::to("/"),
    )
        .into_response()
}

/// The cookie's `Secure` attribute when the API serves TLS, so a browser
/// never sends the session over plain HTTP. A plaintext development API
/// can't set it: the browser would then never send the cookie back at all.
fn secure_attribute(over_tls: bool) -> &'static str {
    if over_tls { "; Secure" } else { "" }
}

/// Clear the current session (logout).
pub(super) async fn ui_logout_handler(
    State(auth): State<crate::sesame::auth::AuthState>,
    tls: Option<axum::Extension<crate::sesame::connection::TlsTransport>>,
    headers: HeaderMap,
) -> Response {
    if let Some(id) = headers
        .get("cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(crate::sesame::session::session_id_from_cookie_header)
    {
        auth.sessions.remove(id).await;
    }
    let cleared = format!(
        "{}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0{}",
        crate::sesame::session::SESSION_COOKIE,
        secure_attribute(tls.is_some()),
    );
    (
        [(axum::http::header::SET_COOKIE, cleared)],
        axum::response::Redirect::to("/ui/login"),
    )
        .into_response()
}

/// Build dashboard app rows from instance statuses.
///
/// Each row's state is [`crate::bun::summary::app_state`]'s word, the
/// rollup the summary, `relish apps` and `relish status` use, so an app
/// can't read `degraded` in one place and something else here. The
/// statuses come from every node or the call fails, so no node is
/// unanswered; findings are `wtf`'s, which Brioche doesn't run. Replicas
/// placed on an `unreachable` node may still run, so they make a short app
/// `unknown` and are listed with their last-known node (#2835).
pub(super) fn statuses_to_dashboard_apps(
    statuses: &[InstanceStatus],
    desired: &[crate::bun::diagnostics::DesiredAppEvidence],
    unreachable: &std::collections::BTreeMap<String, Option<u64>>,
) -> Vec<DashboardApp> {
    let mut running: std::collections::BTreeMap<(&str, &str), usize> =
        std::collections::BTreeMap::new();
    for instance in statuses.iter().filter(|instance| instance.is_ready()) {
        *running
            .entry((instance.namespace.as_str(), instance.app_name.as_str()))
            .or_default() += 1;
    }
    let mut rows: Vec<DashboardApp> = desired
        .iter()
        .map(|app| {
            let instances_running = running
                .get(&(app.namespace.as_str(), app.app.as_str()))
                .copied()
                .unwrap_or(0);
            let unseen = crate::bun::summary::unseen_replicas(&app.placements, unreachable);
            let state = crate::bun::summary::app_state(
                app.desired_replicas,
                u32::try_from(instances_running).unwrap_or(u32::MAX),
                unseen.iter().map(|replicas| replicas.replicas).sum(),
                false,
                false,
            );
            DashboardApp {
                name: app.app.clone(),
                namespace: app.namespace.clone(),
                instances_running,
                instances_desired: app.desired_replicas as usize,
                state: state.word().to_string(),
                unseen,
            }
        })
        .collect();
    rows.sort_by(|left, right| (&left.namespace, &left.name).cmp(&(&right.namespace, &right.name)));
    rows
}

/// The dashboard's app rows, as `auth` may see them: a token scoped to
/// some apps or namespaces gets only those rows, as `/v1/status` does.
/// The statuses and desired apps come back unfiltered (peers answer this
/// node's service token), so the caller's scope is applied here.
pub(super) async fn gather_dashboard_apps(
    state: &ApiState,
    directory: Option<&LeaderDirectory>,
    known: Option<&KnownMembers>,
    auth: Option<&crate::sesame::auth::AuthContext>,
) -> Result<Vec<DashboardApp>, String> {
    let (statuses, mut desired, unreachable) = tokio::try_join!(
        cluster_statuses(state),
        gather_desired_apps(state, DesiredAppsSource::Caller(directory)),
        async { Ok::<_, String>(unreachable_members(state, known).await) },
    )?;
    let visible = |app: &str, namespace: &str| {
        crate::sesame::auth::authorize_scoped(auth, app, namespace).is_ok()
    };
    desired.retain(|app| visible(&app.app, &app.namespace));
    let statuses: Vec<_> = statuses
        .into_iter()
        .map(|row| row.instance)
        .filter(|instance| visible(&instance.app_name, &instance.namespace))
        .collect();
    Ok(statuses_to_dashboard_apps(
        &statuses,
        &desired,
        &unreachable,
    ))
}

/// The members gossip calls suspect or dead, each with since when it has
/// been unreachable, read now from the member list `/v1/cluster/nodes`
/// serves. Empty when the members can't be listed: the dashboard then
/// reads a replica it can't see as missing, as it did before (#2835).
pub(super) async fn unreachable_members(
    state: &ApiState,
    known: Option<&KnownMembers>,
) -> std::collections::BTreeMap<String, Option<u64>> {
    // A standalone node has no peers to lose.
    if state.membership.is_none() {
        return std::collections::BTreeMap::new();
    }
    super::summary::cluster_members(state, known)
        .await
        .map(|members| crate::bun::summary::unreachable_nodes(&members))
        .unwrap_or_default()
}

/// Build the dashboard data from current agent state: the cluster
/// summary, as `auth` may see it, and the lists below it. A node that
/// doesn't answer leaves the app list out with the reason, rather than
/// failing the page: the summary above it says how much the cluster saw.
pub(super) async fn gather_dashboard_data(
    state: &ApiState,
    auth: Option<&crate::sesame::auth::AuthContext>,
    sources: super::summary::SummarySources<'_>,
) -> DashboardData {
    let (summary, apps, alerts, nodes) = tokio::join!(
        super::summary::gather_cluster_summary(state, auth, sources),
        gather_dashboard_apps(state, sources.directory, sources.known, auth),
        firing_dashboard_alerts(state, auth),
        gather_dashboard_nodes(state, auth),
    );
    let (apps, apps_error) = match apps {
        Ok(apps) => (apps, None),
        Err(error) => (Vec::new(), Some(error)),
    };
    DashboardData {
        cluster_name: String::new(),
        summary: Some(summary),
        apps_error,
        apps,
        nodes,
        alerts,
    }
}

/// Build the dashboard node rows from the live gossip membership (AUTH7).
///
/// The membership table only holds nodes gossip currently considers alive, so
/// every row here is a live member. When the council is up we also count each
/// node's assigned apps from the desired state, giving the same per-node app
/// totals the placements endpoint serves, counting only the apps `auth`'s
/// scope covers. No membership table (standalone) yields an empty list, and
/// the caller falls back to a single-node view.
pub(super) async fn gather_dashboard_nodes(
    state: &ApiState,
    auth: Option<&crate::sesame::auth::AuthContext>,
) -> Vec<crate::brioche::dashboard::DashboardNode> {
    let Some(membership) = &state.membership else {
        return vec![];
    };
    let members = membership.read().await;

    // App counts per node, when we can see the desired state.
    let mut app_counts: std::collections::HashMap<crate::meat::NodeId, usize> =
        std::collections::HashMap::new();
    if let Some(council) = &state.council {
        let desired = council.desired_state().await;
        let visible = desired.scheduling.iter().filter(|(app, _)| {
            crate::sesame::auth::authorize_scoped(auth, &app.name, &app.namespace).is_ok()
        });
        for (_, placements) in visible {
            for placement in placements {
                *app_counts.entry(placement.node_id.clone()).or_insert(0) += 1;
            }
        }
    }

    members
        .iter()
        .map(|member| crate::brioche::dashboard::DashboardNode {
            name: member.node_id.0.clone(),
            state: "alive".to_string(),
            app_count: app_counts.get(&member.node_id).copied().unwrap_or(0),
        })
        .collect()
}

/// Return an HTML response.
/// Forbid framing on every HTML page the API serves (#1682).
///
/// The Proposals page carries approve buttons, and a page on the same site
/// (an app behind this node's ingress, another port on the host) could
/// frame it invisibly and steer a click. `X-Frame-Options` is the old
/// browsers' spelling, `frame-ancestors` the current one; both say never.
/// A layer over the whole router rather than a line per page, so a new
/// page can't forget.
pub(super) async fn forbid_framing(mut response: Response) -> Response {
    let html = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/html"));
    if html {
        let headers = response.headers_mut();
        headers.insert(
            axum::http::header::X_FRAME_OPTIONS,
            axum::http::HeaderValue::from_static("DENY"),
        );
        headers.insert(
            axum::http::header::CONTENT_SECURITY_POLICY,
            axum::http::HeaderValue::from_static("frame-ancestors 'none'"),
        );
    }
    response
}

pub(super) fn html_response(html: String) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    (StatusCode::OK, headers, html).into_response()
}

/// `GET /` — serve the Brioche cluster overview dashboard.
///
/// The alert panel follows `/v1/alerts`: a principal whose `[permission]`
/// spec doesn't grant `metrics` across the cluster sees the page without it.
pub(super) async fn dashboard_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    known: Option<axum::Extension<KnownMembers>>,
    gossip: Option<axum::Extension<crate::mustard::stats::GossipStats>>,
    identity: Option<axum::Extension<crate::sesame::credentials::LiveNodeIdentity>>,
    State(state): State<ApiState>,
) -> Response {
    let sources = super::summary::SummarySources {
        known: known.as_deref(),
        directory: directory.as_deref(),
        gossip: gossip.as_deref(),
        identity: identity.as_deref(),
    };
    let mut data = gather_dashboard_data(&state, auth.as_deref(), sources).await;
    if enforce_cluster_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Metrics,
    )
    .await
    .is_err()
    {
        data.alerts.clear();
    }
    html_response(render_dashboard(&data))
}

/// Names of the metrics an app's instances reported in the last five
/// minutes, for choosing its page's charts. Empty if the query fails or
/// takes more than three seconds: the page renders without those charts
/// rather than waiting on a slow node.
pub(super) async fn scraped_metric_names(
    state: &ApiState,
    app: &str,
    namespace: &str,
) -> Vec<String> {
    let start = crate::mayo::types::Sample::now(0.0)
        .timestamp
        .saturating_sub(300);
    let query = app_metric_rows(state, app, namespace, None, start, i64::MAX as u64, Some(1));
    let Ok(Ok(result)) = tokio::time::timeout(std::time::Duration::from_secs(3), query).await
    else {
        return Vec::new();
    };
    let names: std::collections::BTreeSet<String> =
        result.data.into_iter().map(|row| row.metric_name).collect();
    names.into_iter().collect()
}

/// Why an app with `ready` replicas ready isn't fully running, as the app's
/// page says it: its quota, or the node that holds its volume.
fn why_not_running(
    evidence: &crate::bun::diagnostics::DesiredAppEvidence,
    ready: usize,
) -> Option<String> {
    if let Some(quota) = &evidence.blocked {
        return Some(format!("Not placed, blocked: {quota}"));
    }
    let short = ready < usize::try_from(evidence.desired_replicas).unwrap_or(usize::MAX);
    let waits = evidence.volume_home_problem.explain(short)?;
    Some(format!("This app {waits}"))
}

/// `GET /ui/app/{app}/{namespace}` — app detail page.
pub(super) async fn app_detail_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    known: Option<axum::Extension<KnownMembers>>,
    Path((app, namespace)): Path<(String, String)>,
) -> Response {
    if let Err(resp) = crate::sesame::auth::authorize_scoped(auth.as_deref(), &app, &namespace) {
        return resp;
    }
    let (rows, desired, unreachable) = match tokio::try_join!(
        cluster_statuses(&state),
        gather_desired_apps(&state, DesiredAppsSource::Caller(directory.as_deref())),
        async { Ok::<_, String>(unreachable_members(&state, known.as_deref()).await) },
    ) {
        Ok(result) => result,
        Err(error) => return unavailable_response(error),
    };
    let instances: Vec<InstanceStatus> = rows
        .into_iter()
        .map(|row| row.instance)
        .filter(|instance| instance.app_name == app && instance.namespace == namespace)
        .collect();
    let summary = statuses_to_dashboard_apps(&instances, &desired, &unreachable)
        .into_iter()
        .find(|row| row.name == app && row.namespace == namespace);
    let (overall_state, desired_instances, unseen) = summary
        .map(|row| (row.state, row.instances_desired, row.unseen))
        .unwrap_or_else(|| ("unknown".to_string(), 0, Vec::new()));
    let blocked = desired
        .iter()
        .find(|evidence| evidence.app == app && evidence.namespace == namespace)
        .and_then(|evidence| {
            let ready = instances.iter().filter(|instance| instance.is_ready());
            why_not_running(evidence, ready.count())
        });

    let env = if let Some(council) = &state.council {
        let desired = council.desired_state().await;
        desired
            .apps
            .iter()
            .find(|(id, _)| id.name == app && id.namespace == namespace)
            .map(|(_, spec)| safe_env(&spec.env, state.static_capabilities.spec_redaction))
            .unwrap_or_default()
    } else {
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let (response, receiver) = oneshot::channel();
            state
                .cmd_tx
                .send(AgentCommand::AppConfig {
                    app_name: app.clone(),
                    namespace: namespace.clone(),
                    response,
                })
                .await
                .map_err(|_| "agent unavailable")?;
            receiver
                .await
                .map_err(|_| "agent did not return app configuration")
        })
        .await;
        match result {
            Ok(Ok(Some(spec))) => safe_env(&spec.env, state.static_capabilities.spec_redaction),
            Ok(Ok(None)) => Vec::new(),
            Ok(Err(error)) => return unavailable_response(error.to_string()),
            Err(_) => return unavailable_response("app configuration query timed out".to_string()),
        }
    };

    let deploy_history = cluster_deploy_history(&state, &app, &namespace, false).await;

    // Each chart polls the app's metric endpoint, which refuses a principal
    // without `metrics` on this app; leave them out rather than draw errors.
    let charts = match enforce_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Metrics,
        &app,
        &namespace,
    )
    .await
    {
        Ok(()) => crate::brioche::app_detail::app_charts(
            &app,
            &namespace,
            &scraped_metric_names(&state, &app, &namespace).await,
        ),
        Err(_) => Vec::new(),
    };

    let data = AppDetailData {
        app_name: app,
        namespace,
        state: overall_state,
        blocked,
        unseen,
        desired_instances,
        instances,
        env,
        deploy_history: deploy_history.history,
        history_warnings: deploy_history.warnings,
        charts,
    };

    html_response(render_app_detail(&data))
}

/// `GET /ui/node/{name}` — node detail page.
///
/// Any node's page lists that node's workloads: this node answers from its
/// own status, another member is asked for its status directly, and a
/// member that doesn't answer is named on the page rather than shown empty.
/// A scoped caller sees only the workloads its scope covers: the peer
/// answers this node's service token, so the trimming happens here.
pub(super) async fn node_detail_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Path(name): Path<String>,
) -> Response {
    let is_self = local_node_name(&state) == name;
    let member = match &state.membership {
        Some(m) => m
            .read()
            .await
            .iter()
            .find(|info| info.node_id.0 == name)
            .cloned(),
        None => None,
    };
    let node_state = if is_self || member.is_some() {
        "alive"
    } else {
        "unknown"
    }
    .to_string();
    let (statuses, warning) = match (is_self, &member) {
        (true, _) => (gather_statuses(&state).await, None),
        (false, Some(member)) => {
            match fetch_from_peer::<Vec<InstanceStatus>>(
                &state,
                member,
                "/v1/status",
                CLUSTER_STATUS_TIMEOUT,
            )
            .await
            {
                Ok(statuses) => (statuses, None),
                Err(error) => (Vec::new(), Some(format!("did not answer: {error}"))),
            }
        }
        (false, None) => (Vec::new(), None),
    };
    let statuses: Vec<InstanceStatus> = statuses
        .into_iter()
        .filter(|status| {
            crate::sesame::auth::authorize_scoped(
                auth.as_deref(),
                &status.app_name,
                &status.namespace,
            )
            .is_ok()
        })
        .collect();
    // The charts read this node's metrics store, so drawing them on another
    // node's page would label this node's CPU and memory as that node's.
    let charts = if is_self { node_charts() } else { Vec::new() };

    let data = NodeDetailData {
        name,
        state: node_state,
        app_count: statuses.len(),
        apps: statuses,
        warning,
        charts,
    };

    html_response(render_node_detail(&data))
}

/// CPU and memory charts for this node's own page.
pub(super) fn node_charts() -> Vec<ChartConfig> {
    vec![
        ChartConfig {
            endpoint: "/v1/metrics?name=node_cpu_usage_percent".to_string(),
            title: "CPU Usage".to_string(),
            unit: crate::brioche::units::ChartUnit::Percent,
            refresh_secs: 10,
            range_secs: 3600,
        },
        ChartConfig {
            endpoint: "/v1/metrics?name=node_memory_used_bytes".to_string(),
            title: "Memory Usage".to_string(),
            unit: crate::brioche::units::ChartUnit::Bytes,
            refresh_secs: 10,
            range_secs: 3600,
        },
    ]
}

/// `GET /ui/gitops` — Lettuce GitOps status page: current sync phase,
/// coordinator, last applied commit, and recent sync history (E). A
/// session or token scoped to some apps or namespaces sees the phase, the
/// coordinator and the failure count, as `GET /v1/gitops` answers it.
pub(super) async fn gitops_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
) -> Response {
    let mut sync = match &state.council {
        Some(council) => council
            .desired_state()
            .await
            .gitops_sync_state
            .unwrap_or_default(),
        None => crate::lettuce::types::SyncState::default(),
    };
    if crate::sesame::auth::require_unscoped(auth.as_deref()).is_err() {
        super::gitops::scope_sync_state(&mut sync);
        return html_response(crate::brioche::gitops::render_gitops_for_scoped(&sync));
    }
    html_response(crate::brioche::gitops::render_gitops(&sync))
}

/// `GET /ui/fragment/apps` — apps table HTML fragment for HTMX swap.
pub(super) async fn fragment_apps_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    known: Option<axum::Extension<KnownMembers>>,
    State(state): State<ApiState>,
) -> Response {
    match gather_dashboard_apps(
        &state,
        directory.as_deref(),
        known.as_deref(),
        auth.as_deref(),
    )
    .await
    {
        Ok(apps) => html_response(fragments::render_apps_table_fragment(&apps)),
        Err(error) => unavailable_response(error),
    }
}

/// `GET /ui/fragment/summary` — the cluster summary's lines, for HTMX swap.
pub(super) async fn fragment_summary_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    known: Option<axum::Extension<KnownMembers>>,
    gossip: Option<axum::Extension<crate::mustard::stats::GossipStats>>,
    identity: Option<axum::Extension<crate::sesame::credentials::LiveNodeIdentity>>,
    State(state): State<ApiState>,
) -> Response {
    let sources = super::summary::SummarySources {
        known: known.as_deref(),
        directory: directory.as_deref(),
        gossip: gossip.as_deref(),
        identity: identity.as_deref(),
    };
    let summary = super::summary::gather_cluster_summary(&state, auth.as_deref(), sources).await;
    html_response(crate::brioche::dashboard::render_summary_fragment(Some(
        &summary,
    )))
}

/// `GET /ui/fragment/nodes` — nodes table HTML fragment for HTMX swap.
pub(super) async fn fragment_nodes_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
) -> Response {
    // AUTH7: reflect the real gossip membership, not a hardcoded empty list.
    let nodes = gather_dashboard_nodes(&state, auth.as_deref()).await;
    html_response(fragments::render_nodes_table_fragment(&nodes))
}

/// `GET /ui/fragment/alerts` — alerts table HTML fragment for HTMX swap.
pub(super) async fn fragment_alerts_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
) -> Response {
    if let Err(resp) = enforce_cluster_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Metrics,
    )
    .await
    {
        return resp;
    }
    let alerts = firing_dashboard_alerts(&state, auth.as_deref()).await;
    html_response(fragments::render_alerts_table_fragment(&alerts))
}

/// The firing alerts `auth` may see ([`alert_visible`]), shaped for the
/// dashboard's alert table.
pub(super) async fn firing_dashboard_alerts(
    state: &ApiState,
    auth: Option<&crate::sesame::auth::AuthContext>,
) -> Vec<crate::brioche::dashboard::DashboardAlert> {
    let Some(evaluator) = &state.alerts else {
        return Vec::new();
    };
    evaluator
        .read()
        .await
        .firing_alerts()
        .iter()
        .filter(|alert| alert_visible(auth, &alert.labels))
        .map(|a| crate::brioche::dashboard::DashboardAlert {
            labels: a.labels.clone(),
            name: a.rule_name.clone(),
            severity: format!("{:?}", a.severity),
            description: a.description.clone(),
        })
        .collect()
}

/// Whether `auth` may see an alert on the series `labels` names. Per-app
/// series carry `app = "<namespace>/<app>"` (a `namespace` label beside a
/// bare `app` names it too), and a scoped caller sees an alert only on an
/// app its scope covers. An alert on a series that names no app, such as a
/// node's CPU, belongs to no tenant, so only an unscoped caller sees it.
pub(super) fn alert_visible(
    auth: Option<&crate::sesame::auth::AuthContext>,
    labels: &std::collections::BTreeMap<String, String>,
) -> bool {
    if crate::sesame::auth::require_unscoped(auth).is_ok() {
        return true;
    }
    let Some(app) = labels.get("app") else {
        return false;
    };
    let (namespace, name) = match app.split_once('/') {
        Some((namespace, name)) => (namespace, name),
        None => match labels.get("namespace") {
            Some(namespace) => (namespace.as_str(), app.as_str()),
            None => return false,
        },
    };
    crate::sesame::auth::authorize_scoped(auth, name, namespace).is_ok()
}

/// `GET /ui/fragment/app/{app}/{namespace}/instances` — instance table fragment.
pub(super) async fn fragment_instances_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Path((app, namespace)): Path<(String, String)>,
) -> Response {
    if let Err(resp) = crate::sesame::auth::authorize_scoped(auth.as_deref(), &app, &namespace) {
        return resp;
    }
    let statuses = match cluster_statuses(&state).await {
        Ok(rows) => rows.into_iter().map(|row| row.instance).collect::<Vec<_>>(),
        Err(error) => return unavailable_response(error),
    };
    let instances: Vec<InstanceStatus> = statuses
        .into_iter()
        .filter(|s| s.app_name == app && s.namespace == namespace)
        .collect();
    html_response(fragments::render_instance_table_fragment(&instances))
}

/// `GET /ui/app/{app}/{namespace}/env` — safe environment variables (JSON).
///
/// Encrypted values are replaced with `"[encrypted]"`. The raw
/// ciphertext never reaches the browser.
pub(super) async fn app_env_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Path((app, namespace)): Path<(String, String)>,
) -> Response {
    if let Err(resp) = crate::sesame::auth::authorize_scoped(auth.as_deref(), &app, &namespace) {
        return resp;
    }
    match ask_agent(&state.cmd_tx, |response| AgentCommand::AppConfig {
        app_name: app,
        namespace,
        response,
    })
    .await
    {
        Ok(Some(spec)) => Json(safe_env(
            &spec.env,
            state.static_capabilities.spec_redaction,
        ))
        .into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "app not found"})),
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "agent unavailable"})),
        )
            .into_response(),
    }
}

/// A summary table refreshes independently of the app/instance tables.
pub(super) async fn fragment_batches_handler(
    State(state): State<ApiState>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
) -> Response {
    let rows = crate::bun::task_array_api::summaries(&state, auth.as_deref()).await;
    html_response(crate::brioche::dashboard::render_batches(&rows))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #3485: the app's page gives every reason in the words `relish apps`
    /// has, and its own quota first.
    #[test]
    fn the_app_page_says_what_an_app_waits_for() {
        use crate::cluster::home_problem::{HomeProblem, HomeProblemCode, VolumeHomeProblem};
        let mut evidence: crate::bun::diagnostics::DesiredAppEvidence =
            serde_json::from_value(serde_json::json!({
                "app": "db", "namespace": "prod", "desired_replicas": 1,
                "scheduled_replicas": 0, "volume_home_problem": { "status": "none" },
            }))
            .unwrap();
        assert_eq!(why_not_running(&evidence, 0), None);
        evidence.volume_home_problem = VolumeHomeProblem::Unknown;
        let doubt = why_not_running(&evidence, 0).unwrap();
        assert!(doubt.starts_with("This app may wait for"), "{doubt}");
        assert_eq!(why_not_running(&evidence, 1), None);
        for code in [
            HomeProblemCode::Away,
            HomeProblemCode::LabelsUnheard,
            HomeProblemCode::LabelsDiffer,
            HomeProblemCode::Unreported,
            HomeProblemCode::NotReady,
            HomeProblemCode::Cordoned,
            HomeProblemCode::NoRoom,
            HomeProblemCode::Other("disk_failing".to_string()),
        ] {
            let problem = HomeProblem::new(0, "node-2", code);
            let words = problem.describe();
            evidence.volume_home_problem = VolumeHomeProblem::Problem(problem);
            assert_eq!(
                why_not_running(&evidence, 0),
                Some(format!("This app {words}"))
            );
        }
    }
    use tower::ServiceExt;

    /// Log in once and return the `Set-Cookie` header the browser receives.
    async fn login_cookie(app: Router, plaintext: &str, over_tls: bool) -> String {
        let mut request = axum::http::Request::post("/ui/session")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(format!("token={plaintext}")))
            .unwrap();
        if over_tls {
            request
                .extensions_mut()
                .insert(crate::sesame::connection::TlsTransport);
        }
        let response = app.oneshot(request).await.unwrap();
        response
            .headers()
            .get("set-cookie")
            .expect("login sets a cookie")
            .to_str()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn session_cookie_is_secure_over_tls() {
        let created = crate::sesame::token::create_token(
            "viewer",
            crate::sesame::types::ApiRole::ReadOnly,
            crate::sesame::types::TokenScope::default(),
            None,
        )
        .unwrap();
        let store = crate::sesame::auth::new_token_store();
        store.write().await.push(created.token);
        let (cmd_tx, _cmd_rx) = mpsc::channel(4);
        let app = router(
            cmd_tx,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(store),
            None,
            None,
            None,
            None,
            0,
            None,
        );
        let secure = login_cookie(app.clone(), &created.plaintext, true).await;
        assert!(secure.contains("; Secure"), "{secure}");
        assert!(secure.contains("HttpOnly"), "{secure}");
        // A plaintext development API can't mark it Secure, or the browser
        // would never send it back.
        let plain = login_cookie(app, &created.plaintext, false).await;
        assert!(!plain.contains("Secure"), "{plain}");
    }
}
