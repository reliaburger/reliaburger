/// Routing table for the Wrapper ingress proxy.
///
/// Maps `(host, path)` pairs to backend pools. Rebuilt from the
/// `ServiceMap` whenever apps with ingress configuration change.
///
/// Ingress configs key on `(namespace, app_name)`, not the bare app
/// name: two apps of the same name in different namespaces must route
/// independently (D3/codex-M1). Their VIPs and service-map entries are
/// already namespace-distinct, so the routing table only needs the
/// namespaced key to look each one up.
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use crate::config::app::IngressSpec;
use crate::onion::service_id::ServiceId;
use crate::onion::service_map::ServiceMap;
use crate::onion::types::ServiceEntry;

use super::types::{RateLimitConfig, RouteInfo, TlsMode};

/// A single backend server.
#[derive(Debug, Clone)]
pub struct Backend {
    /// Instance ID (e.g. "web-0").
    pub instance_id: String,
    /// Real address to proxy to.
    pub addr: SocketAddr,
    /// Whether this backend is healthy per the cluster service map (passive
    /// health from the reporting tree).
    pub healthy: bool,
    /// Whether Wrapper's own active L7 probes consider this backend reachable
    /// from *this* node. New endpoints start trusted; unchanged endpoints retain
    /// their verdict through rebuilds and are re-evaluated by the probe loop. A backend is only routable when both this
    /// and [`healthy`](Self::healthy) hold, so an instance that is healthy
    /// cluster-wide but unreachable locally is skipped.
    pub locally_healthy: bool,
    /// Whether the backend runs on this node (see [`BackendScope`]).
    pub local: bool,
}

/// Which backends a request may reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendScope {
    /// Any routable backend, on any node.
    Cluster,
    /// Only backends on this node. Once the view lease lapses, another node
    /// may already have reused a remote backend's address; only this node
    /// can reuse the address of one of its own.
    LocalOnly,
}

impl BackendScope {
    fn admits(self, backend: &Backend) -> bool {
        match self {
            BackendScope::Cluster => true,
            BackendScope::LocalOnly => backend.local,
        }
    }
}

/// A route for a specific path prefix within a host.
pub struct PathRoute {
    /// Host this route belongs to (lowercased, no port).
    pub host: String,
    /// Path prefix (e.g. "/api"). Empty string means "/".
    pub path_prefix: String,
    /// Namespace that owns this route.
    pub namespace: String,
    /// App that owns this route.
    pub app_name: String,
    /// Active backends (new requests go here).
    pub backends: Vec<Backend>,
    /// Round-robin counter.
    rr_counter: AtomicU64,
    /// Whether WebSocket upgrade is enabled.
    pub websocket: bool,
    /// Rate limiting config, if any.
    pub rate_limit: Option<RateLimitConfig>,
    /// TLS mode for this route. Anything other than [`TlsMode::Disabled`]
    /// means plain-HTTP requests get redirected to HTTPS (ING1).
    pub tls_mode: TlsMode,
    /// How long the backend may send nothing, before its response head or
    /// between two body chunks, before the proxy gives up on it (#1215).
    pub idle_timeout: Duration,
    /// Largest request body the route asks to accept, in bytes. `None`
    /// leaves it to the node's `max_request_body_bytes`, which also caps it:
    /// see [`PathRoute::body_limit`].
    pub max_request_body: Option<u64>,
}

/// The idle timeout of a route that sets none: 60 seconds, as nginx's
/// `proxy_read_timeout` and an AWS load balancer's idle timeout (#1215,
/// decided 9 Dec 2026). Long enough for an ordinary app's slow query, short
/// enough that a hung backend frees its connection within a minute.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// A route whose `max_request_body` asks for more than this node's
/// `max_request_body_bytes` allows, so the node serves it with its own cap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyLimitClamp {
    /// The app's namespace.
    pub namespace: String,
    /// The app the route belongs to.
    pub app_name: String,
    /// The route's host.
    pub host: String,
    /// The limit the route asked for, in bytes.
    pub requested: u64,
    /// The node's cap, which the route gets instead, in bytes.
    pub node_cap: u64,
}

/// The longest idle timeout a route may set. An hour is also the most an
/// ingress TLS connection lives, so a longer wait could never finish.
pub const MAX_IDLE_TIMEOUT: Duration = Duration::from_secs(3600);

/// A stable key identifying a route for per-route rate limiting.
///
/// Rate buckets key on `(host, path_prefix, client_ip)`, not the client IP
/// alone, so a client hitting `/api` can't spend the budget for `/` on the
/// same host (ING5).
#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub struct RouteKey {
    /// Host the route belongs to.
    pub host: String,
    /// Path prefix the route matches.
    pub path_prefix: String,
}

impl PathRoute {
    /// The largest request body this route accepts on a node whose
    /// `max_request_body_bytes` is `node_cap`: the route's own limit, but
    /// never more than the node allows (#1215).
    pub fn body_limit(&self, node_cap: u64) -> u64 {
        self.max_request_body
            .map_or(node_cap, |limit| limit.min(node_cap))
    }

    /// Whether a backend is routable: healthy per the service map *and* passing
    /// Wrapper's own active probes.
    fn is_routable(b: &Backend) -> bool {
        b.healthy && b.locally_healthy
    }

    /// Select the next routable backend via round-robin.
    ///
    /// Returns `None` if no routable backends are available.
    pub fn select_backend(&self) -> Option<&Backend> {
        let healthy: Vec<&Backend> = self
            .backends
            .iter()
            .filter(|b| Self::is_routable(b))
            .collect();
        if healthy.is_empty() {
            return None;
        }

        let idx = self.rr_counter.fetch_add(1, Ordering::Relaxed) as usize % healthy.len();
        Some(healthy[idx])
    }

    /// Select up to `max` distinct routable backends within `scope` for one
    /// request, in round-robin order.
    ///
    /// The first entry is the primary; the rest are failover candidates the
    /// proxy tries in order if the primary's connection fails. Returns fewer
    /// than `max` when the pool is smaller, and an empty vector when nothing is
    /// routable. Each backend appears at most once, so a failover always moves
    /// to a *different* instance rather than retrying the one that just failed.
    pub fn select_backends(&self, max: usize, scope: BackendScope) -> Vec<(String, SocketAddr)> {
        let healthy: Vec<&Backend> = self
            .backends
            .iter()
            .filter(|b| Self::is_routable(b) && scope.admits(b))
            .collect();
        if healthy.is_empty() || max == 0 {
            return Vec::new();
        }
        let start = self.rr_counter.fetch_add(1, Ordering::Relaxed) as usize;
        let n = healthy.len();
        (0..n.min(max))
            .map(|offset| {
                let b = healthy[(start + offset) % n];
                (b.instance_id.clone(), b.addr)
            })
            .collect()
    }

    /// Number of routable backends (service-map healthy and locally probed OK).
    pub fn healthy_count(&self) -> usize {
        self.backends
            .iter()
            .filter(|b| Self::is_routable(b))
            .count()
    }

    /// Whether `path` falls under this route's prefix on a segment boundary.
    ///
    /// `/api` matches `/api` and `/api/v1` but not `/apievil` (ING5). The
    /// `/` route (prefix `""` or `"/"`) matches everything.
    fn matches_path(&self, path: &str) -> bool {
        let prefix = self.path_prefix.trim_end_matches('/');
        if prefix.is_empty() {
            return true;
        }
        path == prefix || path.starts_with(&format!("{prefix}/"))
    }

    /// The rate-limit key for this route (host + path prefix).
    pub fn route_key(&self) -> RouteKey {
        RouteKey {
            host: self.host.clone(),
            path_prefix: self.path_prefix.clone(),
        }
    }
}

/// The certificate mode of every routed host, readable without the routing
/// table's lock (#2011).
///
/// The TLS resolver runs inside rustls's synchronous handshake callback, so it
/// can't `.await` the table's tokio lock, and `try_read` fails whenever a
/// writer holds or waits for it (tokio's lock is fair). The table publishes a
/// fresh snapshot here at the end of every rebuild or replacement, and the
/// resolver reads the last one, so a handshake never sees "unknown" mid-rebuild.
pub struct CertificateModes {
    // A std lock is fine: it's held only to clone or swap the `Arc`, never
    // across an `.await`, and the synchronous rustls callback can't use tokio's.
    current: std::sync::RwLock<Arc<HashMap<String, TlsMode>>>,
}

impl std::fmt::Debug for CertificateModes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CertificateModes").finish_non_exhaustive()
    }
}

impl CertificateModes {
    fn new() -> Self {
        Self {
            current: std::sync::RwLock::new(Arc::new(HashMap::new())),
        }
    }

    /// The mode that chooses `host`'s certificate in the last published
    /// table, or `None` when it had no route. See
    /// [`RoutingTable::certificate_mode`].
    pub fn get(&self, host: &str) -> Option<TlsMode> {
        // A poisoned lock means a writer panicked mid-swap of one `Arc`; the
        // value itself is intact.
        let current = Arc::clone(&self.current.read().unwrap_or_else(|p| p.into_inner()));
        current.get(&normalise_host(host)).copied()
    }

    fn publish(&self, modes: HashMap<String, TlsMode>) {
        *self.current.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(modes);
    }
}

/// Why [`RoutingTable::lookup`] found no route, which decides what the
/// client is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteMiss {
    /// The table holds every route: no app serves this host and path (404).
    NoRoute,
    /// This node hasn't had the cluster's routes yet, so the app may exist
    /// (503 with `Retry-After`, #3213).
    AwaitingClusterView,
}

/// The routing table: hostname → sorted list of path routes.
///
/// Path routes are sorted by path length descending (longest prefix
/// match). The table is behind `Arc<RwLock<RoutingTable>>` — reads
/// are fast, writes happen only on deploy/health events.
///
/// Swap a whole new table in with [`replace`](Self::replace), not `*table =
/// new`: `replace` keeps this table's [`CertificateModes`], which the TLS
/// resolver already holds, and publishes the new modes to it.
pub struct RoutingTable {
    routes: HashMap<String, Vec<PathRoute>>,
    /// Whether this is a cluster node's table that hasn't had the cluster's
    /// routes yet (#3213). Until then a miss isn't evidence that no app
    /// serves the host, only that this node hasn't heard of it.
    awaiting_cluster_view: bool,
    certificate_modes: Arc<CertificateModes>,
    /// Body-limit clamps already reported, as (namespace, app, host,
    /// requested bytes), so a rebuild doesn't report them again.
    reported_body_clamps: HashSet<(String, String, String, u64)>,
}

impl RoutingTable {
    /// Create an empty routing table that holds every route it will get: a
    /// standalone node's, or a cluster view built to [`replace`](Self::replace)
    /// another table.
    pub fn new() -> Self {
        Self {
            routes: HashMap::new(),
            awaiting_cluster_view: false,
            certificate_modes: Arc::new(CertificateModes::new()),
            reported_body_clamps: HashSet::new(),
        }
    }

    /// An empty table for a cluster node that hasn't had the cluster's
    /// routes yet: a miss answers [`RouteMiss::AwaitingClusterView`] until
    /// the first view replaces it (#3213).
    pub fn awaiting_cluster_view() -> Self {
        Self {
            awaiting_cluster_view: true,
            ..Self::new()
        }
    }

    /// Record that the cluster's first view has landed, when it brought no
    /// change to the table (an empty cluster's first catalogue).
    pub fn cluster_view_loaded(&mut self) {
        self.awaiting_cluster_view = false;
    }

    /// What a request this table has no route for should be told.
    pub fn miss(&self) -> RouteMiss {
        if self.awaiting_cluster_view {
            RouteMiss::AwaitingClusterView
        } else {
            RouteMiss::NoRoute
        }
    }

    /// The lock-free view of each host's certificate mode, kept current by
    /// [`rebuild`](Self::rebuild) and [`replace`](Self::replace).
    pub fn certificate_modes(&self) -> Arc<CertificateModes> {
        Arc::clone(&self.certificate_modes)
    }

    /// Take `other`'s routes, keeping this table's [`CertificateModes`] and
    /// publishing the new modes to it.
    ///
    /// Each route keeps its round-robin position from this table, so a quiet
    /// route doesn't restart at its first backend on every replacement.
    ///
    /// The table also takes `other`'s [`miss`](Self::miss): a cluster view
    /// built with [`new`](Self::new) ends the wait for the first one, and
    /// [`awaiting_cluster_view`](Self::awaiting_cluster_view) withdraws it.
    pub fn replace(&mut self, mut other: RoutingTable) {
        other.inherit_round_robin(self);
        self.routes = other.routes;
        self.awaiting_cluster_view = other.awaiting_cluster_view;
        self.publish_certificate_modes();
    }

    /// The routes whose `max_request_body` exceeds `node_cap` and haven't
    /// been returned before. A route that stops exceeding it is forgotten,
    /// so it's returned again if it comes back (#1215).
    pub fn take_new_body_clamps(&mut self, node_cap: u64) -> Vec<BodyLimitClamp> {
        let mut current = HashSet::new();
        let mut fresh = Vec::new();
        for (host, routes) in &self.routes {
            for route in routes {
                let Some(requested) = route.max_request_body else {
                    continue;
                };
                if requested <= node_cap {
                    continue;
                }
                let key = (
                    route.namespace.clone(),
                    route.app_name.clone(),
                    host.clone(),
                    requested,
                );
                if !self.reported_body_clamps.contains(&key) {
                    fresh.push(BodyLimitClamp {
                        namespace: route.namespace.clone(),
                        app_name: route.app_name.clone(),
                        host: host.clone(),
                        requested,
                        node_cap,
                    });
                }
                current.insert(key);
            }
        }
        self.reported_body_clamps = current;
        fresh
    }

    fn publish_certificate_modes(&self) {
        let modes = self
            .routes
            .iter()
            .map(|(host, routes)| (host.clone(), mode_for(routes)))
            .collect();
        self.certificate_modes.publish(modes);
    }

    /// Rebuild the routing table from the ServiceMap and app ingress configs.
    ///
    /// `ingress_configs` maps `(namespace, app_name)` to their
    /// `IngressSpec`. Only apps with both a ServiceMap entry and an
    /// ingress config get routes.
    ///
    /// Returns an error listing any routes whose config was invalid
    /// (unsupported TLS mode, zero/overflow rate limit). Valid routes are
    /// still installed, so one bad app can't take the whole table down, but
    /// the caller learns which apps were rejected. The invalid route is
    /// never installed, so a divide-by-zero rate or a plaintext-served TLS
    /// route can't reach the request path (ING1/ING5).
    pub fn rebuild(
        &mut self,
        service_map: &ServiceMap,
        ingress_configs: &HashMap<(String, String), IngressSpec>,
    ) -> Result<(), RoutingError> {
        let previous = RoutingTable {
            routes: std::mem::take(&mut self.routes),
            awaiting_cluster_view: self.awaiting_cluster_view,
            certificate_modes: Arc::new(CertificateModes::new()),
            reported_body_clamps: HashSet::new(),
        };
        let mut rejected = Vec::new();

        for ((namespace, app_name), ingress) in ingress_configs {
            let service_id = ServiceId::new(namespace, app_name);
            let entry = match service_map.resolve(&service_id) {
                Some(e) => e,
                None => continue,
            };

            let host = ingress.host.to_lowercase();
            let route = match build_path_route(namespace, app_name, ingress, entry, &host) {
                Ok(route) => route,
                Err(reason) => {
                    rejected.push(RejectedRoute {
                        namespace: namespace.clone(),
                        app_name: app_name.clone(),
                        reason,
                    });
                    continue;
                }
            };

            self.routes.entry(host).or_default().push(route);
        }

        self.inherit_local_health(&previous);
        self.inherit_round_robin(&previous);

        // Sort each host's routes longest-prefix first, breaking ties on the
        // path then app name so equal-length routes have a deterministic order
        // rather than depending on HashMap iteration (ING5).
        for routes in self.routes.values_mut() {
            routes.sort_by(|a, b| {
                b.path_prefix
                    .len()
                    .cmp(&a.path_prefix.len())
                    .then_with(|| a.path_prefix.cmp(&b.path_prefix))
                    .then_with(|| a.app_name.cmp(&b.app_name))
            });
        }
        self.publish_certificate_modes();

        if rejected.is_empty() {
            Ok(())
        } else {
            Err(RoutingError { rejected })
        }
    }

    /// Look up a route by host and path.
    ///
    /// Returns the first `PathRoute` whose prefix matches the request
    /// path on a segment boundary (longest prefix wins, since routes are
    /// sorted by length).
    pub fn lookup(&self, host: &str, path: &str) -> Option<&PathRoute> {
        let host_clean = normalise_host(host);
        let routes = self.routes.get(&host_clean)?;
        routes.iter().find(|r| r.matches_path(path))
    }

    /// The namespace and name of every app with a route.
    pub fn routed_apps(&self) -> std::collections::BTreeSet<(String, String)> {
        self.routes
            .values()
            .flatten()
            .map(|route| (route.namespace.clone(), route.app_name.clone()))
            .collect()
    }

    /// List all routes as summary info.
    ///
    /// `node_cap` is this node's `[ingress] max_request_body_bytes`, when it
    /// serves ingress; each route then reports the body limit it enforces.
    pub fn list_routes(&self, node_cap: Option<u64>) -> Vec<RouteInfo> {
        let mut result = Vec::new();
        for (host, routes) in &self.routes {
            for route in routes {
                result.push(RouteInfo {
                    host: host.clone(),
                    path: route.path_prefix.clone(),
                    app_name: route.app_name.clone(),
                    namespace: route.namespace.clone(),
                    healthy_backends: route.healthy_count(),
                    total_backends: route.backends.len(),
                    websocket: route.websocket,
                    body_limit: node_cap.map(|cap| route.body_limit(cap)),
                    max_request_body: route.max_request_body,
                });
            }
        }
        result
    }

    /// Number of hosts with routes.
    pub fn host_count(&self) -> usize {
        self.routes.len()
    }

    /// Whether `host` currently has any ingress route.
    ///
    /// Host is normalised the same way [`lookup`](Self::lookup) normalises it,
    /// so an SNI value matches regardless of case or trailing port. The TLS
    /// resolver uses this to mint a per-SNI certificate only for a configured
    /// ingress host — an arbitrary SNI can then neither drive CA signing nor
    /// grow the certificate cache.
    pub fn contains_host(&self, host: &str) -> bool {
        self.routes.contains_key(&normalise_host(host))
    }

    /// The TLS mode that chooses the certificate for `host`, or `None` when
    /// `host` has no route.
    ///
    /// A TLS client names a host, not a path, so every route on one host
    /// shares one certificate. When the routes on a host disagree,
    /// `explicit` beats `cluster` (the operator chose that certificate for
    /// this name on purpose), and either beats a plain-HTTP route.
    pub fn certificate_mode(&self, host: &str) -> Option<TlsMode> {
        self.routes
            .get(&normalise_host(host))
            .map(|routes| mode_for(routes))
    }

    /// Total number of routes across all hosts.
    pub fn route_count(&self) -> usize {
        self.routes.values().map(|r| r.len()).sum()
    }

    /// Distinct `(instance_id, addr)` targets across every route.
    ///
    /// The active probe loop reads this to know which backends to probe.
    /// Deduplicated by instance ID, so a backend that appears on several routes
    /// is probed once.
    pub fn backend_targets(&self) -> Vec<(String, SocketAddr)> {
        let mut seen = std::collections::HashSet::new();
        let mut targets = Vec::new();
        for routes in self.routes.values() {
            for route in routes {
                for backend in &route.backends {
                    if seen.insert(backend.instance_id.clone()) {
                        targets.push((backend.instance_id.clone(), backend.addr));
                    }
                }
            }
        }
        targets
    }

    /// Preserve active health for unchanged instance/address pairs in a new view.
    pub fn inherit_local_health(&mut self, previous: &RoutingTable) {
        let known: HashMap<_, _> = previous
            .routes
            .values()
            .flatten()
            .flat_map(|route| &route.backends)
            .map(|backend| {
                (
                    (backend.instance_id.as_str(), backend.addr),
                    backend.locally_healthy,
                )
            })
            .collect();
        for backend in self
            .routes
            .values_mut()
            .flatten()
            .flat_map(|route| &mut route.backends)
        {
            if let Some(healthy) = known.get(&(backend.instance_id.as_str(), backend.addr)) {
                backend.locally_healthy = *healthy;
            }
        }
    }

    /// Carry each route's round-robin position over from `previous`, matched
    /// by host and path prefix.
    ///
    /// The table is rebuilt on any deploy, health or catalogue change in the
    /// cluster. A route that restarted at 0 each time sent nearly every
    /// request to its first backend whenever rebuilds outpaced its requests
    /// (#2454).
    fn inherit_round_robin(&mut self, previous: &RoutingTable) {
        let positions: HashMap<RouteKey, u64> = previous
            .routes
            .values()
            .flatten()
            .map(|route| (route.route_key(), route.rr_counter.load(Ordering::Relaxed)))
            .collect();
        for route in self.routes.values_mut().flatten() {
            if let Some(position) = positions.get(&route.route_key()) {
                route.rr_counter.store(*position, Ordering::Relaxed);
            }
        }
    }

    /// Whether applying `verdicts` would change any backend's
    /// `locally_healthy`. The probe loop asks this under the read lock, so a
    /// sweep that changes nothing never takes the write lock every request
    /// waits behind.
    pub fn health_differs(&self, verdicts: &[(String, SocketAddr, bool)]) -> bool {
        let wanted = verdict_index(verdicts);
        self.routes
            .values()
            .flatten()
            .flat_map(|route| &route.backends)
            .any(|backend| {
                wanted
                    .get(&(backend.instance_id.as_str(), backend.addr))
                    .is_some_and(|healthy| *healthy != backend.locally_healthy)
            })
    }

    /// Apply a sweep's probe verdicts in one walk over the table.
    ///
    /// A verdict applies only to a backend with the same instance ID *and*
    /// address: the table may have replaced an endpoint while its old probe
    /// awaited I/O, and an old result can't judge the new address.
    pub fn set_endpoint_health_batch(&mut self, verdicts: &[(String, SocketAddr, bool)]) {
        let wanted = verdict_index(verdicts);
        for backend in self
            .routes
            .values_mut()
            .flatten()
            .flat_map(|route| &mut route.backends)
        {
            if let Some(healthy) = wanted.get(&(backend.instance_id.as_str(), backend.addr)) {
                backend.locally_healthy = *healthy;
            }
        }
    }

    /// Set the active-probe health flag for every backend with `instance_id`.
    ///
    /// The probe loop calls this when an instance flips routable state. A
    /// locally-unhealthy backend is then skipped by [`PathRoute::select_backend`]
    /// even though the service map still lists it as healthy.
    pub fn set_local_health(&mut self, instance_id: &str, locally_healthy: bool) {
        for routes in self.routes.values_mut() {
            for route in routes {
                for backend in &mut route.backends {
                    if backend.instance_id == instance_id {
                        backend.locally_healthy = locally_healthy;
                    }
                }
            }
        }
    }
}

impl Default for RoutingTable {
    fn default() -> Self {
        Self::new()
    }
}

/// Index a sweep's verdicts by `(instance_id, address)`, borrowing the IDs.
fn verdict_index(verdicts: &[(String, SocketAddr, bool)]) -> HashMap<(&str, SocketAddr), bool> {
    verdicts
        .iter()
        .map(|(instance_id, address, healthy)| ((instance_id.as_str(), *address), *healthy))
        .collect()
}

/// A route whose config the routing rebuild refused to install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedRoute {
    /// Namespace of the rejected app.
    pub namespace: String,
    /// App name of the rejected app.
    pub app_name: String,
    /// Why the route was rejected.
    pub reason: String,
}

/// One or more ingress configs were invalid during a routing rebuild.
#[derive(Debug, thiserror::Error)]
#[error("{} ingress route(s) rejected: {}", rejected.len(), summarise(rejected))]
pub struct RoutingError {
    /// The rejected routes and their reasons.
    pub rejected: Vec<RejectedRoute>,
}

fn summarise(rejected: &[RejectedRoute]) -> String {
    rejected
        .iter()
        .map(|r| format!("{}/{}: {}", r.namespace, r.app_name, r.reason))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Normalise a Host header to the lookup key: lowercase, port stripped,
/// IPv6 brackets handled.
///
/// A bare `myapp.com:8080` becomes `myapp.com`. A bracketed IPv6 literal
/// `[::1]:8080` becomes `[::1]` — splitting naively on `:` would truncate
/// it to `[` and never match (ING5).
///
/// Only a port of digits is stripped (RFC 3986's `port = *DIGIT`). Any
/// other tail stays on the host, so a Host header that isn't `host[:port]`
/// matches no route. The HTTPS redirect builds its target from the routed
/// Host, keeping the name and swapping a port for the HTTPS listener's
/// (#2471), so only a well-formed one may reach it.
pub(crate) fn normalise_host(host: &str) -> String {
    let host = host.trim().to_lowercase();
    let (name, tail) = if let Some(rest) = host.strip_prefix('[') {
        // Bracketed IPv6: keep everything up to and including the closing
        // bracket; what follows can only be a port.
        let Some(end) = rest.find(']') else {
            return host;
        };
        host.split_at(end + 2)
    } else {
        // Non-bracketed: a single trailing `:port` is a port; anything with
        // more than one colon is a bare IPv6 literal we leave as-is.
        match host.rsplit_once(':') {
            Some((left, _)) if !left.contains(':') => host.split_at(left.len()),
            _ => return host,
        }
    };
    let port_is_digits = tail.is_empty()
        || tail
            .strip_prefix(':')
            .is_some_and(|port| port.bytes().all(|b| b.is_ascii_digit()));
    if port_is_digits {
        name.to_string()
    } else {
        host
    }
}

/// Build a PathRoute from an ingress config and service entry.
///
/// Returns `Err(reason)` if the TLS mode is unsupported or the rate limit
/// is out of range, so the caller can reject the route rather than install
/// something that would serve plaintext or divide by zero.
fn build_path_route(
    namespace: &str,
    app_name: &str,
    ingress: &IngressSpec,
    entry: &ServiceEntry,
    host: &str,
) -> Result<PathRoute, String> {
    let path_prefix = ingress.path.as_deref().unwrap_or("/").to_string();

    let backends: Vec<Backend> = entry
        .backends
        .iter()
        .map(|b| Backend {
            instance_id: b.instance_id.clone(),
            addr: SocketAddr::new(b.node_ip.into(), b.host_port),
            healthy: b.healthy,
            // Trust the service map on a fresh rebuild; the active probe loop
            // re-evaluates local reachability from here.
            locally_healthy: true,
            local: b.local,
        })
        .collect();

    let tls_mode = TlsMode::parse(ingress.tls.as_deref()).map_err(|e| e.to_string())?;

    let rate_limit = build_rate_limit(ingress.rate_limit_rps, ingress.rate_limit_burst)?;
    let idle_timeout = parse_idle_timeout(ingress.idle_timeout.as_deref())?;
    let max_request_body = parse_body_limit(ingress.max_request_body.as_deref())?;

    Ok(PathRoute {
        host: host.to_string(),
        path_prefix,
        namespace: namespace.to_string(),
        app_name: app_name.to_string(),
        backends,
        rr_counter: AtomicU64::new(0),
        websocket: ingress.websocket.unwrap_or(false),
        rate_limit,
        tls_mode,
        idle_timeout,
        max_request_body,
    })
}

/// Check an ingress config the way a routing rebuild will: the TLS mode
/// parses, and the rate limit and burst are usable.
///
/// Config validation calls this so `relish apply` and `relish lint` refuse a
/// route every node would skip. Returns the reason the route is invalid.
/// The certificate mode for one host's routes: `explicit` beats `acme`,
/// `acme` beats `cluster`, and any of them beats plain HTTP.
fn mode_for(routes: &[PathRoute]) -> TlsMode {
    let modes = || routes.iter().map(|route| route.tls_mode);
    if modes().any(|mode| mode == TlsMode::Explicit) {
        TlsMode::Explicit
    } else if modes().any(|mode| mode == TlsMode::Acme) {
        TlsMode::Acme
    } else if modes().any(|mode| mode == TlsMode::Cluster) {
        TlsMode::Cluster
    } else {
        TlsMode::Disabled
    }
}

pub fn validate_ingress(ingress: &IngressSpec) -> Result<(), String> {
    let mode = TlsMode::parse(ingress.tls.as_deref()).map_err(|e| e.to_string())?;
    if mode == TlsMode::Acme {
        acme_host(ingress)?;
    }
    build_rate_limit(ingress.rate_limit_rps, ingress.rate_limit_burst)?;
    parse_idle_timeout(ingress.idle_timeout.as_deref())?;
    parse_body_limit(ingress.max_request_body.as_deref())?;
    Ok(())
}

/// The name an ACME CA would issue a `tls = "acme"` route's certificate
/// for: its host, lower case and without a port. An HTTP-01 order needs one
/// DNS name, so a wildcard, an IP address or a single label is refused.
pub fn acme_host(ingress: &IngressSpec) -> Result<String, String> {
    let host = normalise_host(&ingress.host);
    if crate::wrapper::acme::state::is_valid_host(&host)
        && host.parse::<std::net::Ipv4Addr>().is_err()
    {
        Ok(host)
    } else {
        Err(format!(
            "tls = \"acme\" needs a DNS name such as shop.example.com as its host, not {:?}: \
             an ACME CA issues HTTP-01 certificates for names only, and no wildcards",
            ingress.host
        ))
    }
}

/// The hosts of every `tls = "acme"` route in `ingresses`, as the leader
/// orders certificates for them. Routes that don't validate are skipped:
/// apply refused them, so none should be here. A host that also has a
/// `tls = "explicit"` route is served the operator's pair, which outranks
/// ACME, so no certificate is ordered for it (review L10).
pub fn acme_hosts<'a>(
    ingresses: impl IntoIterator<Item = &'a IngressSpec>,
) -> std::collections::BTreeSet<String> {
    let ingresses: Vec<&IngressSpec> = ingresses.into_iter().collect();
    let explicit: std::collections::BTreeSet<String> = ingresses
        .iter()
        .filter(|ingress| TlsMode::parse(ingress.tls.as_deref()) == Ok(TlsMode::Explicit))
        .map(|ingress| normalise_host(&ingress.host))
        .collect();
    ingresses
        .into_iter()
        .filter(|ingress| TlsMode::parse(ingress.tls.as_deref()) == Ok(TlsMode::Acme))
        .filter_map(|ingress| acme_host(ingress).ok())
        .filter(|host| !explicit.contains(host))
        .collect()
}

/// Parse a route's `idle_timeout`: a whole number of seconds, minutes or
/// hours (`"90s"`, `"10m"`, `"1h"`), above zero and at most
/// [`MAX_IDLE_TIMEOUT`]. Unset is [`DEFAULT_IDLE_TIMEOUT`].
fn parse_idle_timeout(value: Option<&str>) -> Result<Duration, String> {
    let Some(value) = value else {
        return Ok(DEFAULT_IDLE_TIMEOUT);
    };
    let timeout = crate::meat::deploy_types::parse_duration(value).ok_or_else(|| {
        format!("idle_timeout {value:?} is not a duration such as \"90s\", \"10m\" or \"1h\"")
    })?;
    if timeout.is_zero() {
        return Err("idle_timeout must be greater than zero".to_string());
    }
    if timeout > MAX_IDLE_TIMEOUT {
        return Err(format!(
            "idle_timeout {value:?} is longer than the 1h maximum"
        ));
    }
    Ok(timeout)
}

/// Parse a route's `max_request_body`: a byte count with an optional
/// binary suffix (`"512Mi"`, `"2Gi"`), above zero.
fn parse_body_limit(value: Option<&str>) -> Result<Option<u64>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    let bytes = crate::config::types::parse_byte_size(value)
        .map_err(|e| format!("max_request_body {value:?}: {e}"))?;
    if bytes == 0 {
        return Err("max_request_body must be greater than zero".to_string());
    }
    Ok(Some(bytes))
}

/// Validate and build a rate-limit config.
///
/// `rps` must be positive (a zero rate would divide by zero when computing
/// the retry-after), and the burst is derived as `rps * 2` when unset. Any
/// value that would overflow `u32` when doubled is rejected (ING5).
fn build_rate_limit(
    rps: Option<u32>,
    burst: Option<u32>,
) -> Result<Option<RateLimitConfig>, String> {
    let rps = match rps {
        None => return Ok(None),
        Some(rps) => rps,
    };
    if rps == 0 {
        return Err("rate_limit_rps must be greater than zero".to_string());
    }
    let burst = match burst {
        Some(0) => return Err("rate_limit_burst must be greater than zero".to_string()),
        Some(burst) => burst,
        None => rps
            .checked_mul(2)
            .ok_or_else(|| "rate_limit_rps too large to derive a default burst".to_string())?,
    };
    Ok(Some(RateLimitConfig { rps, burst }))
}

/// Configuration for Wrapper's active reachability probes.
///
/// A probe asks one thing: can this node reach the backend? Any HTTP answer,
/// a 5xx included, says yes. Whether the app itself is well is its own
/// health check's question, and that verdict arrives through the service map
/// as [`Backend::healthy`].
#[derive(Debug, Clone)]
pub struct HealthProbeConfig {
    /// How often to probe every backend.
    pub interval: Duration,
    /// Per-probe timeout.
    pub timeout: Duration,
    /// HTTP path to GET when probing. Its status doesn't matter.
    pub path: String,
    /// Consecutive failures before a backend is marked locally unhealthy.
    pub threshold_unhealthy: u32,
    /// Consecutive successes before a locally-unhealthy backend recovers.
    pub threshold_healthy: u32,
}

impl Default for HealthProbeConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(5),
            timeout: Duration::from_secs(2),
            path: "/".to_string(),
            // Mirror the app health-check thresholds (`bun::health`): three
            // consecutive failures mark a backend down. Recovery takes two
            // successes rather than one, so a single lucky probe doesn't flap a
            // struggling backend straight back into rotation.
            threshold_unhealthy: 3,
            threshold_healthy: 2,
        }
    }
}

/// Per-instance consecutive probe counters and the current routable verdict.
#[derive(Debug, Clone)]
struct ProbeCounters {
    consecutive_healthy: u32,
    consecutive_unhealthy: u32,
    locally_healthy: bool,
}

impl ProbeCounters {
    fn new() -> Self {
        // A backend enters the tracker trusted (the service map already vouches
        // for it); probes only ever *demote* it from here.
        Self {
            consecutive_healthy: 0,
            consecutive_unhealthy: 0,
            locally_healthy: true,
        }
    }
}

/// Tracks consecutive active-probe results per backend and decides when a
/// backend flips between locally healthy and unhealthy.
///
/// This is the pure decision half of active probing — no I/O — so the
/// threshold logic is unit-testable without a network. It mirrors the
/// hysteresis in `bun::health`: N failures to go down, M successes to come
/// back, so a single flaky probe doesn't toggle a backend in or out.
#[derive(Debug)]
pub struct ProbeTracker {
    threshold_unhealthy: u32,
    threshold_healthy: u32,
    states: HashMap<String, ProbeCounters>,
    addresses: HashMap<String, SocketAddr>,
}

impl ProbeTracker {
    /// Create a tracker with the given hysteresis thresholds.
    pub fn new(threshold_unhealthy: u32, threshold_healthy: u32) -> Self {
        Self {
            threshold_unhealthy: threshold_unhealthy.max(1),
            threshold_healthy: threshold_healthy.max(1),
            states: HashMap::new(),
            addresses: HashMap::new(),
        }
    }

    /// Record one probe result for `instance_id`.
    ///
    /// Returns `Some(true)` when the backend just recovered to locally healthy,
    /// `Some(false)` when it just went locally unhealthy, and `None` when the
    /// routable verdict is unchanged. The caller applies a returned verdict to
    /// the routing table.
    pub fn record(&mut self, instance_id: &str, success: bool) -> Option<bool> {
        let counters = self
            .states
            .entry(instance_id.to_string())
            .or_insert_with(ProbeCounters::new);

        if success {
            counters.consecutive_healthy = counters.consecutive_healthy.saturating_add(1);
            counters.consecutive_unhealthy = 0;
            if !counters.locally_healthy && counters.consecutive_healthy >= self.threshold_healthy {
                counters.locally_healthy = true;
                return Some(true);
            }
        } else {
            counters.consecutive_unhealthy = counters.consecutive_unhealthy.saturating_add(1);
            counters.consecutive_healthy = 0;
            if counters.locally_healthy
                && counters.consecutive_unhealthy >= self.threshold_unhealthy
            {
                counters.locally_healthy = false;
                return Some(false);
            }
        }
        None
    }

    /// Record a probe of `instance_id` at `address`, starting afresh when
    /// the instance has moved. Returns the current verdict and, as
    /// [`record`](Self::record) does, the flip this probe caused, if any.
    fn record_endpoint(
        &mut self,
        instance_id: &str,
        address: SocketAddr,
        success: bool,
    ) -> (bool, Option<bool>) {
        if self
            .addresses
            .insert(instance_id.to_owned(), address)
            .is_some_and(|old| old != address)
        {
            self.states.remove(instance_id);
        }
        let flipped = self.record(instance_id, success);
        let healthy = self
            .states
            .get(instance_id)
            .is_none_or(|state| state.locally_healthy);
        (healthy, flipped)
    }

    /// Drop tracker state for instances no longer present in `live`.
    ///
    /// Called each sweep so a retired instance's counters don't leak; a new
    /// instance that reuses the ID starts fresh (trusted) rather than
    /// inheriting a stale unhealthy verdict.
    fn retain_only(&mut self, live: &std::collections::HashSet<String>) {
        self.states.retain(|id, _| live.contains(id));
        self.addresses.retain(|id, _| live.contains(id));
    }
}

/// Why a probe failed to reach a backend.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ProbeFailure {
    /// No answer within the probe timeout.
    Timeout,
    /// The connection or the HTTP exchange failed.
    Request(String),
}

impl std::fmt::Display for ProbeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProbeFailure::Timeout => f.write_str("no answer within the probe timeout"),
            ProbeFailure::Request(reason) => f.write_str(reason),
        }
    }
}

/// Probe one backend once. Any HTTP response, a 5xx included, is success.
///
/// The probe checks that this node can reach the backend. A connect failure,
/// a timeout or a broken HTTP exchange fails it. A status doesn't: an app
/// with no handler at the probe path may answer 501 there while its own
/// health check passes, and counting that as a failure made the whole route
/// answer 502 (#2464).
async fn probe_backend_once(
    client: &reqwest::Client,
    addr: SocketAddr,
    path: &str,
    timeout: Duration,
) -> Result<(), ProbeFailure> {
    let url = format!("http://{addr}{path}");
    match tokio::time::timeout(timeout, client.get(&url).send()).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(ProbeFailure::Request(error.to_string())),
        Err(_) => Err(ProbeFailure::Timeout),
    }
}

/// Run Wrapper's active L7 health-probe loop until `shutdown` fires.
///
/// Every `config.interval` it probes each backend in the routing table and
/// feeds the result to a [`ProbeTracker`]. Every sweep reapplies the current
/// verdict to the same instance/address pair, including after view replacement,
/// so [`PathRoute::select_backend`] skips a backend until it recovers. This catches backends that are healthy cluster-wide
/// but unreachable from this node — a signal the passive service map can't see.
pub async fn run_health_probes(
    routing_table: Arc<RwLock<RoutingTable>>,
    config: HealthProbeConfig,
    shutdown: CancellationToken,
) {
    let client = match crate::http_client::builder()
        .timeout(config.timeout)
        .build()
    {
        Ok(c) => c,
        // Without a client we can't probe; passive service-map health still
        // governs routing, so simply stand down rather than crash the proxy.
        Err(_) => return,
    };
    let mut tracker = ProbeTracker::new(config.threshold_unhealthy, config.threshold_healthy);

    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(config.interval) => {}
        }

        let targets = routing_table.read().await.backend_targets();
        let live: std::collections::HashSet<String> =
            targets.iter().map(|(id, _)| id.clone()).collect();

        let results = tokio::select! {
            _ = shutdown.cancelled() => return,
            results = probe_all(&client, targets, &config) => results,
        };
        let verdicts: Vec<(String, SocketAddr, bool)> = results
            .into_iter()
            .map(|(instance_id, addr, outcome)| {
                let (now_healthy, flipped) =
                    tracker.record_endpoint(&instance_id, addr, outcome.is_ok());
                match (flipped, &outcome) {
                    (Some(false), Err(reason)) => crate::diag!(
                        "wrapper: {instance_id} at {addr} is unreachable from this node: {reason}"
                    ),
                    (Some(true), _) => {
                        crate::diag!(
                            "wrapper: {instance_id} at {addr} is reachable from this node again"
                        )
                    }
                    _ => {}
                }
                (instance_id, addr, now_healthy)
            })
            .collect();

        // Decide under the read lock; take the write lock, once, only when a
        // verdict changes a backend. Every request reads this lock.
        if routing_table.read().await.health_differs(&verdicts) {
            routing_table
                .write()
                .await
                .set_endpoint_health_batch(&verdicts);
        }

        tracker.retain_only(&live);
    }
}

/// Most probes one sweep has in flight at once.
///
/// A sweep over unreachable backends costs about `targets / PROBE_CONCURRENCY`
/// timeouts, rather than one timeout per backend.
const PROBE_CONCURRENCY: usize = 32;

/// Probe every target concurrently, at most [`PROBE_CONCURRENCY`] at a time,
/// and return each `(instance_id, address, outcome)` in completion order.
async fn probe_all(
    client: &reqwest::Client,
    targets: Vec<(String, SocketAddr)>,
    config: &HealthProbeConfig,
) -> Vec<(String, SocketAddr, Result<(), ProbeFailure>)> {
    use futures_util::StreamExt;

    futures_util::stream::iter(targets)
        .map(|(instance_id, addr)| async move {
            let ok = probe_backend_once(client, addr, &config.path, config.timeout).await;
            (instance_id, addr, ok)
        })
        .buffer_unordered(PROBE_CONCURRENCY)
        .collect()
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    use crate::onion::types::BackendInstance;

    fn ns_key(namespace: &str, app: &str) -> (String, String) {
        (namespace.to_string(), app.to_string())
    }

    fn setup_map_and_configs() -> (ServiceMap, HashMap<(String, String), IngressSpec>) {
        let mut map = ServiceMap::new();
        map.register_app("web", "default", 8080, None).unwrap();
        map.add_backend(
            &ServiceId::new("default", "web"),
            BackendInstance {
                instance_id: "web-0".to_string(),
                node_ip: Ipv4Addr::new(10, 0, 2, 2),
                host_port: 30001,
                healthy: true,
                local: false,
            },
        )
        .unwrap();
        map.add_backend(
            &ServiceId::new("default", "web"),
            BackendInstance {
                instance_id: "web-1".to_string(),
                node_ip: Ipv4Addr::new(10, 0, 4, 2),
                host_port: 30002,
                healthy: true,
                local: false,
            },
        )
        .unwrap();

        let mut configs = HashMap::new();
        configs.insert(
            ns_key("default", "web"),
            IngressSpec {
                host: "myapp.com".to_string(),
                path: None,
                tls: None,
                websocket: None,
                rate_limit_rps: None,
                rate_limit_burst: None,
                idle_timeout: None,
                max_request_body: None,
            },
        );

        (map, configs)
    }

    /// #3213: a node that has just joined has no routes from the cluster
    /// yet, so a miss there doesn't mean no app serves the host.
    #[test]
    fn a_cluster_node_misses_as_awaiting_until_its_first_view_lands() {
        let (map, configs) = setup_map_and_configs();
        let mut table = RoutingTable::awaiting_cluster_view();
        assert_eq!(table.miss(), RouteMiss::AwaitingClusterView);

        // A local rebuild, before the cluster's routes arrive, still knows
        // only this node's own apps.
        table.rebuild(&map, &configs).unwrap();
        assert!(table.lookup("myapp.com", "/").is_some());
        assert_eq!(table.miss(), RouteMiss::AwaitingClusterView);

        // The first cluster view replaces the table: a miss is now a real one.
        let mut view = RoutingTable::new();
        view.rebuild(&map, &configs).unwrap();
        table.replace(view);
        assert_eq!(table.miss(), RouteMiss::NoRoute);

        // Withdrawing the view puts the node back to waiting.
        table.replace(RoutingTable::awaiting_cluster_view());
        assert_eq!(table.miss(), RouteMiss::AwaitingClusterView);
    }

    /// An empty first view is still a view: the node is no longer waiting.
    #[test]
    fn an_empty_first_view_ends_the_wait() {
        let mut table = RoutingTable::awaiting_cluster_view();
        table.cluster_view_loaded();
        assert_eq!(table.miss(), RouteMiss::NoRoute);
    }

    /// A standalone node's table holds every route it will ever have.
    #[test]
    fn a_standalone_table_misses_as_no_route() {
        assert_eq!(RoutingTable::new().miss(), RouteMiss::NoRoute);
    }

    #[test]
    fn rebuild_populates_routes() {
        let (map, configs) = setup_map_and_configs();
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        assert_eq!(table.host_count(), 1);
        assert_eq!(table.route_count(), 1);
    }

    #[test]
    fn lookup_by_host_exact_match() {
        let (map, configs) = setup_map_and_configs();
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        let route = table.lookup("myapp.com", "/").unwrap();
        assert_eq!(route.app_name, "web");
        assert_eq!(route.backends.len(), 2);
    }

    #[test]
    fn lookup_unknown_host_returns_none() {
        let (map, configs) = setup_map_and_configs();
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        assert!(table.lookup("other.com", "/").is_none());
    }

    #[test]
    fn contains_host_matches_configured_routes_only() {
        let (map, configs) = setup_map_and_configs();
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        // Configured host — case-insensitive and port-insensitive, like lookup.
        assert!(table.contains_host("myapp.com"));
        assert!(table.contains_host("MYAPP.COM"));
        assert!(table.contains_host("myapp.com:8443"));
        // Anything else is not a route.
        assert!(!table.contains_host("other.com"));
        assert!(!RoutingTable::new().contains_host("myapp.com"));
    }

    #[test]
    fn lookup_host_case_insensitive() {
        let (map, configs) = setup_map_and_configs();
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        assert!(table.lookup("MYAPP.COM", "/").is_some());
        assert!(table.lookup("MyApp.Com", "/").is_some());
    }

    #[test]
    fn lookup_strips_port_from_host() {
        let (map, configs) = setup_map_and_configs();
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        assert!(table.lookup("myapp.com:8080", "/").is_some());
    }

    #[test]
    fn longest_prefix_match() {
        let mut map = ServiceMap::new();
        map.register_app("api", "default", 3000, None).unwrap();
        map.register_app("web", "default", 8080, None).unwrap();

        let mut configs = HashMap::new();
        configs.insert(
            ns_key("default", "api"),
            IngressSpec {
                host: "myapp.com".to_string(),
                path: Some("/api".to_string()),
                tls: None,
                websocket: None,
                rate_limit_rps: None,
                rate_limit_burst: None,
                idle_timeout: None,
                max_request_body: None,
            },
        );
        configs.insert(
            ns_key("default", "web"),
            IngressSpec {
                host: "myapp.com".to_string(),
                path: Some("/".to_string()),
                tls: None,
                websocket: None,
                rate_limit_rps: None,
                rate_limit_burst: None,
                idle_timeout: None,
                max_request_body: None,
            },
        );

        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        // /api/v1 should match the /api route (longer prefix)
        let route = table.lookup("myapp.com", "/api/v1").unwrap();
        assert_eq!(route.app_name, "api");

        // /index.html should match the / route
        let route = table.lookup("myapp.com", "/index.html").unwrap();
        assert_eq!(route.app_name, "web");
    }

    #[test]
    fn round_robin_selects_backends() {
        let (map, configs) = setup_map_and_configs();
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        let route = table.lookup("myapp.com", "/").unwrap();

        let b1 = route.select_backend().unwrap().instance_id.clone();
        let b2 = route.select_backend().unwrap().instance_id.clone();
        let b3 = route.select_backend().unwrap().instance_id.clone();
        let b4 = route.select_backend().unwrap().instance_id.clone();

        // Should alternate between web-0 and web-1
        assert_eq!(b1, b3);
        assert_eq!(b2, b4);
        assert_ne!(b1, b2);
    }

    #[test]
    fn round_robin_position_survives_a_rebuild() {
        let (map, configs) = setup_map_and_configs();
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        let mut picked = std::collections::HashSet::new();
        for _ in 0..4 {
            let route = table.lookup("myapp.com", "/").unwrap();
            picked.insert(route.select_backend().unwrap().instance_id.clone());
            table.rebuild(&map, &configs).unwrap();
        }
        assert_eq!(picked.len(), 2, "every rebuild restarted at one backend");
    }

    #[test]
    fn round_robin_position_survives_a_table_replacement() {
        // The agent builds a fresh table and swaps it in with `replace`.
        let (map, configs) = setup_map_and_configs();
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        let mut picked = std::collections::HashSet::new();
        for _ in 0..4 {
            let route = table.lookup("myapp.com", "/").unwrap();
            picked.insert(route.select_backend().unwrap().instance_id.clone());
            let mut fresh = RoutingTable::new();
            fresh.rebuild(&map, &configs).unwrap();
            table.replace(fresh);
        }
        assert_eq!(
            picked.len(),
            2,
            "every replacement restarted at one backend"
        );
    }

    #[test]
    fn round_robin_skips_unhealthy() {
        let mut map = ServiceMap::new();
        map.register_app("web", "default", 8080, None).unwrap();
        map.add_backend(
            &ServiceId::new("default", "web"),
            BackendInstance {
                instance_id: "web-0".to_string(),
                node_ip: Ipv4Addr::new(10, 0, 2, 2),
                host_port: 30001,
                healthy: true,
                local: false,
            },
        )
        .unwrap();
        map.add_backend(
            &ServiceId::new("default", "web"),
            BackendInstance {
                instance_id: "web-1".to_string(),
                node_ip: Ipv4Addr::new(10, 0, 4, 2),
                host_port: 30002,
                healthy: false,
                local: false,
            },
        )
        .unwrap();

        let mut configs = HashMap::new();
        configs.insert(
            ns_key("default", "web"),
            IngressSpec {
                host: "myapp.com".to_string(),
                path: None,
                tls: None,
                websocket: None,
                rate_limit_rps: None,
                rate_limit_burst: None,
                idle_timeout: None,
                max_request_body: None,
            },
        );

        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        let route = table.lookup("myapp.com", "/").unwrap();

        // Should always select web-0 (web-1 is unhealthy)
        for _ in 0..10 {
            let b = route.select_backend().unwrap();
            assert_eq!(b.instance_id, "web-0");
        }
    }

    #[test]
    fn no_healthy_backends_returns_none() {
        let mut map = ServiceMap::new();
        map.register_app("web", "default", 8080, None).unwrap();
        map.add_backend(
            &ServiceId::new("default", "web"),
            BackendInstance {
                instance_id: "web-0".to_string(),
                node_ip: Ipv4Addr::new(10, 0, 2, 2),
                host_port: 30001,
                healthy: false,
                local: false,
            },
        )
        .unwrap();

        let mut configs = HashMap::new();
        configs.insert(
            ns_key("default", "web"),
            IngressSpec {
                host: "myapp.com".to_string(),
                path: None,
                tls: None,
                websocket: None,
                rate_limit_rps: None,
                rate_limit_burst: None,
                idle_timeout: None,
                max_request_body: None,
            },
        );

        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        let route = table.lookup("myapp.com", "/").unwrap();
        assert!(route.select_backend().is_none());
    }

    #[test]
    fn list_routes_returns_all() {
        let (map, configs) = setup_map_and_configs();
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        let routes = table.list_routes(None);
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].host, "myapp.com");
        assert_eq!(routes[0].app_name, "web");
        assert_eq!(routes[0].total_backends, 2);
        assert_eq!(routes[0].healthy_backends, 2);
    }

    /// #1215: the route list shows each route's effective body limit on
    /// this node (its own limit under the node's cap) next to the limit
    /// it asked for, so a clamped route is visible without the event log.
    #[test]
    fn listed_routes_carry_the_effective_body_limit() {
        let mut map = ServiceMap::new();
        map.register_app("big", "default", 8000, None).unwrap();
        map.register_app("plain", "default", 8001, None).unwrap();
        let mut big = spec_with_path("big.example.com", "/");
        big.max_request_body = Some("256Mi".to_string());
        let configs = HashMap::from([
            (ns_key("default", "big"), big),
            (
                ns_key("default", "plain"),
                spec_with_path("plain.example.com", "/"),
            ),
        ]);
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();
        let cap = 10 * 1024 * 1024;

        let routes = table.list_routes(Some(cap));
        let route = |host: &str| routes.iter().find(|r| r.host == host).unwrap();
        assert_eq!(route("big.example.com").body_limit, Some(cap));
        assert_eq!(
            route("big.example.com").max_request_body,
            Some(256 * 1024 * 1024)
        );
        assert_eq!(route("plain.example.com").body_limit, Some(cap));
        assert_eq!(route("plain.example.com").max_request_body, None);

        // A node that serves no ingress has no limit to report.
        let routes = table.list_routes(None);
        assert!(routes.iter().all(|r| r.body_limit.is_none()));
    }

    #[test]
    fn same_name_apps_in_two_namespaces_route_independently() {
        // The D3/codex-M1 regression at the ingress layer: `api` in
        // `default` and `api` in `payments` both expose an ingress route,
        // on different hosts, and each must resolve to its own backends.
        let mut map = ServiceMap::new();
        map.register_app("api", "default", 3000, None).unwrap();
        map.register_app("api", "payments", 3000, None).unwrap();
        map.add_backend(
            &ServiceId::new("default", "api"),
            BackendInstance {
                instance_id: "api-0".to_string(),
                node_ip: Ipv4Addr::new(10, 0, 2, 2),
                host_port: 30001,
                healthy: true,
                local: false,
            },
        )
        .unwrap();
        map.add_backend(
            &ServiceId::new("payments", "api"),
            BackendInstance {
                instance_id: "api-0".to_string(),
                node_ip: Ipv4Addr::new(10, 0, 9, 9),
                host_port: 40001,
                healthy: true,
                local: false,
            },
        )
        .unwrap();

        let mut configs = HashMap::new();
        configs.insert(
            ns_key("default", "api"),
            IngressSpec {
                host: "default.example.com".to_string(),
                path: None,
                tls: None,
                websocket: None,
                rate_limit_rps: None,
                rate_limit_burst: None,
                idle_timeout: None,
                max_request_body: None,
            },
        );
        configs.insert(
            ns_key("payments", "api"),
            IngressSpec {
                host: "payments.example.com".to_string(),
                path: None,
                tls: None,
                websocket: None,
                rate_limit_rps: None,
                rate_limit_burst: None,
                idle_timeout: None,
                max_request_body: None,
            },
        );

        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        // Both routes exist and point at their own namespace's backend.
        let d = table.lookup("default.example.com", "/").unwrap();
        assert_eq!(d.namespace, "default");
        assert_eq!(d.backends[0].addr.port(), 30001);

        let p = table.lookup("payments.example.com", "/").unwrap();
        assert_eq!(p.namespace, "payments");
        assert_eq!(p.backends[0].addr.port(), 40001);
    }

    #[test]
    fn app_without_service_entry_skipped() {
        let map = ServiceMap::new(); // empty
        let mut configs = HashMap::new();
        configs.insert(
            ns_key("default", "web"),
            IngressSpec {
                host: "myapp.com".to_string(),
                path: None,
                tls: None,
                websocket: None,
                rate_limit_rps: None,
                rate_limit_burst: None,
                idle_timeout: None,
                max_request_body: None,
            },
        );

        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        assert_eq!(table.host_count(), 0);
    }

    #[test]
    fn websocket_flag_from_ingress_spec() {
        let mut map = ServiceMap::new();
        map.register_app("ws", "default", 9090, None).unwrap();

        let mut configs = HashMap::new();
        configs.insert(
            ns_key("default", "ws"),
            IngressSpec {
                host: "ws.example.com".to_string(),
                path: None,
                tls: None,
                websocket: Some(true),
                rate_limit_rps: None,
                rate_limit_burst: None,
                idle_timeout: None,
                max_request_body: None,
            },
        );

        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        let route = table.lookup("ws.example.com", "/").unwrap();
        assert!(route.websocket);
    }

    #[test]
    fn rate_limit_from_ingress_spec() {
        let mut map = ServiceMap::new();
        map.register_app("api", "default", 3000, None).unwrap();

        let mut configs = HashMap::new();
        configs.insert(
            ns_key("default", "api"),
            IngressSpec {
                host: "api.example.com".to_string(),
                path: None,
                tls: None,
                websocket: None,
                rate_limit_rps: Some(100),
                rate_limit_burst: Some(200),
                idle_timeout: None,
                max_request_body: None,
            },
        );

        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        let route = table.lookup("api.example.com", "/").unwrap();
        let rl = route.rate_limit.as_ref().unwrap();
        assert_eq!(rl.rps, 100);
        assert_eq!(rl.burst, 200);
    }

    /// #1215: a route carries its own idle timeout and body limit, and one
    /// that sets neither gets the default timeout and no limit of its own
    /// (the proxy then uses the node's).
    #[test]
    fn idle_timeout_and_body_limit_from_ingress_spec() {
        let mut map = ServiceMap::new();
        map.register_app("model", "default", 8000, None).unwrap();
        map.register_app("web", "default", 8080, None).unwrap();

        let mut model = spec_with_path("model.example.com", "/");
        model.idle_timeout = Some("10m".to_string());
        model.max_request_body = Some("512Mi".to_string());
        let configs = HashMap::from([
            (ns_key("default", "model"), model),
            (
                ns_key("default", "web"),
                spec_with_path("web.example.com", "/"),
            ),
        ]);
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        let model = table.lookup("model.example.com", "/").unwrap();
        assert_eq!(model.idle_timeout, Duration::from_secs(600));
        assert_eq!(model.max_request_body, Some(512 * 1024 * 1024));
        let web = table.lookup("web.example.com", "/").unwrap();
        assert_eq!(web.idle_timeout, DEFAULT_IDLE_TIMEOUT);
        assert_eq!(web.max_request_body, None);
    }

    /// #1215, decided 9 Dec 2026: a route that sets no idle timeout waits
    /// 60 seconds, as nginx and an AWS load balancer do.
    #[test]
    fn a_route_without_an_idle_timeout_waits_sixty_seconds() {
        let mut map = ServiceMap::new();
        map.register_app("web", "default", 8080, None).unwrap();
        let configs = HashMap::from([(
            ns_key("default", "web"),
            spec_with_path("web.example.com", "/"),
        )]);
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();
        let web = table.lookup("web.example.com", "/").unwrap();
        assert_eq!(web.idle_timeout, Duration::from_secs(60));
    }

    /// #1215, decided 9 Dec 2026: the node's `max_request_body_bytes` is a
    /// ceiling. A route's own limit applies below it, never above.
    #[test]
    fn a_route_body_limit_never_exceeds_the_node_cap() {
        let mut map = ServiceMap::new();
        map.register_app("big", "default", 8000, None).unwrap();
        map.register_app("small", "default", 8001, None).unwrap();
        map.register_app("plain", "default", 8002, None).unwrap();
        let mut big = spec_with_path("big.example.com", "/");
        big.max_request_body = Some("256Mi".to_string());
        let mut small = spec_with_path("small.example.com", "/");
        small.max_request_body = Some("2Mi".to_string());
        let configs = HashMap::from([
            (ns_key("default", "big"), big),
            (ns_key("default", "small"), small),
            (
                ns_key("default", "plain"),
                spec_with_path("plain.example.com", "/"),
            ),
        ]);
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();
        let cap = 10 * 1024 * 1024;
        let limit = |host: &str| table.lookup(host, "/").unwrap().body_limit(cap);
        assert_eq!(limit("big.example.com"), cap);
        assert_eq!(limit("small.example.com"), 2 * 1024 * 1024);
        assert_eq!(limit("plain.example.com"), cap);
    }

    /// A clamped route is reported once, however often the table is
    /// rebuilt, and again only after it stopped being clamped or asked for
    /// a different limit.
    #[test]
    fn a_clamped_route_is_reported_once_per_limit() {
        let mut map = ServiceMap::new();
        map.register_app("big", "default", 8000, None).unwrap();
        let spec = |limit: &str| {
            let mut big = spec_with_path("big.example.com", "/");
            big.max_request_body = Some(limit.to_string());
            HashMap::from([(ns_key("default", "big"), big)])
        };
        let cap = 10 * 1024 * 1024;
        let mut table = RoutingTable::new();

        table.rebuild(&map, &spec("256Mi")).unwrap();
        let first = table.take_new_body_clamps(cap);
        assert_eq!(
            first,
            vec![BodyLimitClamp {
                namespace: "default".to_string(),
                app_name: "big".to_string(),
                host: "big.example.com".to_string(),
                requested: 256 * 1024 * 1024,
                node_cap: cap,
            }]
        );
        table.rebuild(&map, &spec("256Mi")).unwrap();
        assert!(table.take_new_body_clamps(cap).is_empty());

        table.rebuild(&map, &spec("512Mi")).unwrap();
        assert_eq!(table.take_new_body_clamps(cap).len(), 1);

        table.rebuild(&map, &spec("1Mi")).unwrap();
        assert!(table.take_new_body_clamps(cap).is_empty());
        table.rebuild(&map, &spec("512Mi")).unwrap();
        assert_eq!(table.take_new_body_clamps(cap).len(), 1);
    }

    fn spec_with_path(host: &str, path: &str) -> IngressSpec {
        IngressSpec {
            host: host.to_string(),
            path: Some(path.to_string()),
            tls: None,
            websocket: None,
            rate_limit_rps: None,
            rate_limit_burst: None,
            idle_timeout: None,
            max_request_body: None,
        }
    }

    #[test]
    fn api_prefix_does_not_match_apievil() {
        // The classic prefix confusion: `/api` must not capture `/apievil`,
        // which belongs to the `/` route instead (ING5).
        let mut map = ServiceMap::new();
        map.register_app("api", "default", 3000, None).unwrap();
        map.register_app("web", "default", 8080, None).unwrap();

        let mut configs = HashMap::new();
        configs.insert(
            ns_key("default", "api"),
            spec_with_path("myapp.com", "/api"),
        );
        configs.insert(ns_key("default", "web"), spec_with_path("myapp.com", "/"));

        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        // /apievil must fall through to the / route, not the /api route.
        let route = table.lookup("myapp.com", "/apievil").unwrap();
        assert_eq!(route.app_name, "web");

        // /api and /api/v1 do match the /api route (segment boundary).
        assert_eq!(table.lookup("myapp.com", "/api").unwrap().app_name, "api");
        assert_eq!(
            table.lookup("myapp.com", "/api/v1").unwrap().app_name,
            "api"
        );
    }

    #[test]
    fn ipv6_host_with_port_routes_correctly() {
        // `[::1]:8080` must normalise to `[::1]`, not to `[` (ING5).
        let mut map = ServiceMap::new();
        map.register_app("web", "default", 8080, None).unwrap();

        let mut configs = HashMap::new();
        configs.insert(ns_key("default", "web"), spec_with_path("[::1]", "/"));

        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        assert!(table.lookup("[::1]:8080", "/").is_some());
        assert!(table.lookup("[::1]", "/").is_some());
        // A bare (unbracketed) IPv6 literal without a port is left intact.
        assert_eq!(normalise_host("[2001:db8::1]:443"), "[2001:db8::1]");
        assert_eq!(normalise_host("myapp.com:8080"), "myapp.com");
        assert_eq!(normalise_host("MyApp.Com"), "myapp.com");
    }

    #[test]
    fn a_host_whose_port_isnt_digits_matches_no_route() {
        let (map, configs) = setup_map_and_configs();
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        // None of these is `host[:port]`, so none routes as myapp.com.
        for host in [
            "myapp.com:@evil.example",
            "myapp.com:443@evil.example",
            "myapp.com:80/x",
            "myapp.com: 80",
        ] {
            assert!(table.lookup(host, "/").is_none(), "{host} routed");
            assert!(!table.contains_host(host), "{host} has a certificate");
        }
        assert_eq!(normalise_host("[::1]@evil.example"), "[::1]@evil.example");
        assert_eq!(normalise_host("[::1]:"), "[::1]");
        assert_eq!(normalise_host("myapp.com:"), "myapp.com");
        assert!(table.lookup("myapp.com:8443", "/").is_some());
    }

    #[test]
    fn zero_rate_is_rejected_at_rebuild() {
        let mut map = ServiceMap::new();
        map.register_app("api", "default", 3000, None).unwrap();

        let mut configs = HashMap::new();
        configs.insert(
            ns_key("default", "api"),
            IngressSpec {
                host: "api.example.com".to_string(),
                path: None,
                tls: None,
                websocket: None,
                rate_limit_rps: Some(0),
                rate_limit_burst: None,
                idle_timeout: None,
                max_request_body: None,
            },
        );

        let mut table = RoutingTable::new();
        let err = table.rebuild(&map, &configs).unwrap_err();
        assert_eq!(err.rejected.len(), 1);
        // The zero-rate route was not installed, so it can't divide by zero.
        assert!(table.lookup("api.example.com", "/").is_none());
    }

    #[test]
    fn overflow_burst_derivation_is_rejected() {
        let mut map = ServiceMap::new();
        map.register_app("api", "default", 3000, None).unwrap();

        let mut configs = HashMap::new();
        configs.insert(
            ns_key("default", "api"),
            IngressSpec {
                host: "api.example.com".to_string(),
                path: None,
                tls: None,
                websocket: None,
                rate_limit_rps: Some(u32::MAX),
                rate_limit_burst: None,
                idle_timeout: None,
                max_request_body: None,
            },
        );

        let mut table = RoutingTable::new();
        assert!(table.rebuild(&map, &configs).is_err());
    }

    #[test]
    fn unsupported_tls_mode_is_rejected() {
        let mut map = ServiceMap::new();
        map.register_app("web", "default", 8080, None).unwrap();

        let mut configs = HashMap::new();
        configs.insert(
            ns_key("default", "web"),
            IngressSpec {
                host: "myapp.com".to_string(),
                path: None,
                tls: Some("letsencrypt".to_string()),
                websocket: None,
                rate_limit_rps: None,
                rate_limit_burst: None,
                idle_timeout: None,
                max_request_body: None,
            },
        );

        let mut table = RoutingTable::new();
        // An unknown mode is rejected rather than served in plaintext (ING1).
        assert!(table.rebuild(&map, &configs).is_err());
        assert!(table.lookup("myapp.com", "/").is_none());
    }

    #[test]
    fn cluster_tls_mode_marks_the_route() {
        let mut map = ServiceMap::new();
        map.register_app("web", "default", 8080, None).unwrap();

        let mut configs = HashMap::new();
        configs.insert(
            ns_key("default", "web"),
            IngressSpec {
                host: "myapp.com".to_string(),
                path: None,
                tls: Some("cluster".to_string()),
                websocket: None,
                rate_limit_rps: None,
                rate_limit_burst: None,
                idle_timeout: None,
                max_request_body: None,
            },
        );

        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();
        let route = table.lookup("myapp.com", "/").unwrap();
        assert_eq!(route.tls_mode, TlsMode::Cluster);
        assert!(route.tls_mode.requires_tls());
    }

    /// #2011: SNI names a host, so one host's routes share a certificate.
    /// An `explicit` route on the host wins over `cluster`, and either wins
    /// over a plain-HTTP route.
    #[test]
    fn certificate_mode_is_chosen_per_host() {
        let mut map = ServiceMap::new();
        let mut configs = HashMap::new();
        for (app, host, path, tls) in [
            ("plain", "plain.com", "/", None),
            ("cluster-root", "mixed.com", "/", Some("cluster")),
            ("explicit-api", "mixed.com", "/api", Some("explicit")),
            ("cluster-only", "cluster.com", "/", Some("cluster")),
            ("cluster-api", "partly.com", "/api", Some("cluster")),
            ("plain-root", "partly.com", "/", None),
            ("acme-root", "public.com", "/", Some("acme")),
            ("cluster-admin", "public.com", "/admin", Some("cluster")),
            ("acme-api", "both.com", "/api", Some("acme")),
            ("explicit-root", "both.com", "/", Some("explicit")),
        ] {
            map.register_app(app, "default", 8080, None).unwrap();
            configs.insert(
                ns_key("default", app),
                IngressSpec {
                    tls: tls.map(str::to_string),
                    ..spec_with_path(host, path)
                },
            );
        }
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        assert_eq!(table.certificate_mode("plain.com"), Some(TlsMode::Disabled));
        assert_eq!(table.certificate_mode("mixed.com"), Some(TlsMode::Explicit));
        assert_eq!(
            table.certificate_mode("Cluster.COM:443"),
            Some(TlsMode::Cluster)
        );
        assert_eq!(table.certificate_mode("partly.com"), Some(TlsMode::Cluster));
        // A publicly trusted certificate also serves clients that trust the
        // cluster root, so `acme` beats `cluster`; the operator's pair still
        // beats both (#1667).
        assert_eq!(table.certificate_mode("public.com"), Some(TlsMode::Acme));
        assert_eq!(table.certificate_mode("both.com"), Some(TlsMode::Explicit));
        assert_eq!(table.certificate_mode("unknown.com"), None);
    }

    /// Review L10: a host whose `explicit` route outranks its `acme` one is
    /// never ordered for.
    #[test]
    fn acme_hosts_leave_out_hosts_an_explicit_route_outranks() {
        let specs: Vec<IngressSpec> = [
            ("public.com", "/", "acme"),
            ("both.com", "/api", "acme"),
            ("Both.com", "/", "explicit"),
            ("cluster.com", "/", "cluster"),
        ]
        .into_iter()
        .map(|(host, path, tls)| IngressSpec {
            tls: Some(tls.to_string()),
            ..spec_with_path(host, path)
        })
        .collect();
        assert_eq!(
            acme_hosts(specs.iter()).into_iter().collect::<Vec<_>>(),
            ["public.com"]
        );
    }

    /// The TLS resolver keeps the handle it took at bind time, so a rebuild
    /// and a wholesale `replace` must both publish to that same handle.
    #[test]
    fn certificate_modes_follow_rebuilds_and_replacements() {
        let mut map = ServiceMap::new();
        map.register_app("web", "default", 8080, None).unwrap();
        let spec = |tls: &str| {
            HashMap::from([(
                ns_key("default", "web"),
                IngressSpec {
                    tls: Some(tls.to_string()),
                    ..spec_with_path("web.com", "/")
                },
            )])
        };
        let mut table = RoutingTable::new();
        let modes = table.certificate_modes();
        assert_eq!(modes.get("web.com"), None);

        table.rebuild(&map, &spec("cluster")).unwrap();
        assert_eq!(modes.get("Web.COM:443"), Some(TlsMode::Cluster));

        let mut candidate = RoutingTable::new();
        candidate.rebuild(&map, &spec("explicit")).unwrap();
        table.replace(candidate);
        assert_eq!(modes.get("web.com"), Some(TlsMode::Explicit));

        table.replace(RoutingTable::new());
        assert_eq!(modes.get("web.com"), None);
    }

    #[test]
    fn equal_length_routes_sort_deterministically() {
        // Two same-length prefixes on one host must resolve in a stable
        // order across rebuilds, not depend on HashMap iteration (ING5).
        let mut map = ServiceMap::new();
        map.register_app("aaa", "default", 3000, None).unwrap();
        map.register_app("bbb", "default", 3001, None).unwrap();

        let mut configs = HashMap::new();
        configs.insert(ns_key("default", "aaa"), spec_with_path("h.com", "/xyz"));
        configs.insert(ns_key("default", "bbb"), spec_with_path("h.com", "/abc"));

        // Rebuild several times; the /abc and /xyz routes must keep the same
        // relative order every time.
        for _ in 0..10 {
            let mut table = RoutingTable::new();
            table.rebuild(&map, &configs).unwrap();
            assert_eq!(table.lookup("h.com", "/abc/x").unwrap().app_name, "bbb");
            assert_eq!(table.lookup("h.com", "/xyz/x").unwrap().app_name, "aaa");
        }
    }

    #[test]
    fn locally_unhealthy_backend_is_skipped_by_selection() {
        // A backend that is healthy per the service map but has failed
        // Wrapper's active probes must not be selected: the router honours the
        // local verdict on top of the passive one.
        let (map, configs) = setup_map_and_configs();
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();

        // Both backends start routable.
        assert_eq!(table.lookup("myapp.com", "/").unwrap().healthy_count(), 2);

        // Probes mark web-1 locally unhealthy.
        table.set_local_health("web-1", false);

        let route = table.lookup("myapp.com", "/").unwrap();
        assert_eq!(route.healthy_count(), 1);
        for _ in 0..10 {
            assert_eq!(route.select_backend().unwrap().instance_id, "web-0");
        }

        // A recovery flips it back.
        table.set_local_health("web-1", true);
        assert_eq!(table.lookup("myapp.com", "/").unwrap().healthy_count(), 2);
    }

    #[test]
    fn select_backends_returns_distinct_failover_candidates() {
        let (map, configs) = setup_map_and_configs();
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();
        let route = table.lookup("myapp.com", "/").unwrap();

        // Two healthy backends, so a request gets a primary plus one distinct
        // failover candidate — never the same instance twice.
        let picks = route.select_backends(3, BackendScope::Cluster);
        assert_eq!(picks.len(), 2);
        assert_ne!(picks[0].0, picks[1].0);

        // Zero max yields nothing.
        assert!(route.select_backends(0, BackendScope::Cluster).is_empty());
    }

    #[test]
    fn a_local_only_selection_never_picks_a_remote_backend() {
        let (mut map, configs) = setup_map_and_configs();
        let web = ServiceId::new("default", "web");
        let mut entry = map.resolve(&web).unwrap().clone();
        entry.backends[1].local = true;
        map = ServiceMap::from_snapshot(&[entry]).unwrap();
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();
        let route = table.lookup("myapp.com", "/").unwrap();
        let local = route.backends[1].instance_id.clone();

        for _ in 0..10 {
            let picks = route.select_backends(3, BackendScope::LocalOnly);
            assert_eq!(picks.len(), 1);
            assert_eq!(picks[0].0, local);
        }
        // A local backend that fails its probes leaves nothing to route to.
        table.set_local_health(&local, false);
        let route = table.lookup("myapp.com", "/").unwrap();
        assert!(route.select_backends(3, BackendScope::LocalOnly).is_empty());
        assert_eq!(route.select_backends(3, BackendScope::Cluster).len(), 1);
    }

    #[test]
    fn probe_tracker_marks_unhealthy_after_three_failures() {
        // Mirrors bun::health: the third consecutive failure flips the verdict,
        // and not before.
        let mut tracker = ProbeTracker::new(3, 2);
        assert_eq!(tracker.record("web-0", false), None);
        assert_eq!(tracker.record("web-0", false), None);
        assert_eq!(tracker.record("web-0", false), Some(false));
    }

    #[test]
    fn probe_tracker_recovers_after_two_successes() {
        let mut tracker = ProbeTracker::new(3, 2);
        // Drive it unhealthy first.
        tracker.record("web-0", false);
        tracker.record("web-0", false);
        assert_eq!(tracker.record("web-0", false), Some(false));

        // One success is not enough to recover; the second flips it back.
        assert_eq!(tracker.record("web-0", true), None);
        assert_eq!(tracker.record("web-0", true), Some(true));
    }

    #[test]
    fn probe_tracker_resets_streak_on_alternating_results() {
        // A single success in the middle of a failure streak resets the count,
        // so alternating results never trip the threshold.
        let mut tracker = ProbeTracker::new(3, 2);
        assert_eq!(tracker.record("web-0", false), None);
        assert_eq!(tracker.record("web-0", false), None);
        assert_eq!(tracker.record("web-0", true), None); // resets unhealthy streak
        assert_eq!(tracker.record("web-0", false), None);
        assert_eq!(tracker.record("web-0", false), None);
        assert_eq!(tracker.record("web-0", false), Some(false));
    }
    #[test]
    fn rebuilding_routes_preserves_failed_health_for_unchanged_endpoints() {
        let (map, configs) = setup_map_and_configs();
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();
        table.set_local_health("web-1", false);
        table.rebuild(&map, &configs).unwrap();
        assert_eq!(table.lookup("myapp.com", "/").unwrap().healthy_count(), 1);
    }

    /// A backend whose reachability a test switches: while `reachable` is
    /// false it accepts each connection and closes it unanswered, which fails
    /// a probe; while true it answers 200. `requests` counts connections.
    async fn switchable_backend(
        reachable: Arc<std::sync::atomic::AtomicBool>,
        requests: Arc<std::sync::atomic::AtomicUsize>,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                requests.fetch_add(1, Ordering::SeqCst);
                if !reachable.load(Ordering::SeqCst) {
                    continue;
                }
                let mut head = [0u8; 1024];
                let _ = socket.read(&mut head).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                    .await;
            }
        });
        (port, task)
    }

    #[tokio::test]
    async fn continued_failed_probes_exclude_a_backend_after_table_replacement_and_allow_recovery()
    {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let reachable = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(AtomicUsize::new(0));
        let (port, backend) = switchable_backend(reachable.clone(), requests.clone()).await;
        let mut map = ServiceMap::new();
        map.register_app("web", "default", 80, None).unwrap();
        map.add_backend(
            &ServiceId::new("default", "web"),
            BackendInstance {
                instance_id: "web-0".into(),
                node_ip: Ipv4Addr::LOCALHOST,
                host_port: port,
                healthy: true,
                local: true,
            },
        )
        .unwrap();
        let configs = HashMap::from([(ns_key("default", "web"), spec_with_path("web.test", "/"))]);
        let mut initial = RoutingTable::new();
        initial.rebuild(&map, &configs).unwrap();
        let table = Arc::new(RwLock::new(initial));
        let shutdown = CancellationToken::new();
        let probes = tokio::spawn(run_health_probes(
            table.clone(),
            HealthProbeConfig {
                interval: Duration::from_millis(5),
                timeout: Duration::from_millis(100),
                threshold_unhealthy: 1,
                threshold_healthy: 2,
                ..Default::default()
            },
            shutdown.clone(),
        ));
        tokio::time::timeout(Duration::from_secs(2), async {
            while table
                .read()
                .await
                .lookup("web.test", "/")
                .unwrap()
                .healthy_count()
                != 0
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let mut replacement = RoutingTable::new();
        replacement.rebuild(&map, &configs).unwrap();
        table.write().await.replace(replacement);
        let count = requests.load(Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(2), async {
            while requests.load(Ordering::SeqCst) < count + 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            table
                .read()
                .await
                .lookup("web.test", "/")
                .unwrap()
                .healthy_count(),
            0
        );
        reachable.store(true, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(2), async {
            while table
                .read()
                .await
                .lookup("web.test", "/")
                .unwrap()
                .healthy_count()
                != 1
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        shutdown.cancel();
        probes.await.unwrap();
        backend.abort();
    }

    /// A backend that answers every HTTP request with `status`.
    async fn backend_answering(
        status: axum::http::StatusCode,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new().fallback(move || async move { status });
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (port, task)
    }

    /// A table with one route, `web.test`, over `web-0` on `127.0.0.1:port`.
    fn one_backend_table(port: u16) -> RoutingTable {
        let mut map = ServiceMap::new();
        map.register_app("web", "default", 80, None).unwrap();
        map.add_backend(
            &ServiceId::new("default", "web"),
            BackendInstance {
                instance_id: "web-0".into(),
                node_ip: Ipv4Addr::LOCALHOST,
                host_port: port,
                healthy: true,
                local: true,
            },
        )
        .unwrap();
        let configs = HashMap::from([(ns_key("default", "web"), spec_with_path("web.test", "/"))]);
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();
        table
    }

    /// Run the probe loop over `table` for `duration`, then return the
    /// route's routable backend count.
    async fn routable_after_probing(table: RoutingTable, duration: Duration) -> usize {
        let table = Arc::new(RwLock::new(table));
        let shutdown = CancellationToken::new();
        let probes = tokio::spawn(run_health_probes(
            table.clone(),
            HealthProbeConfig {
                interval: Duration::from_millis(20),
                timeout: Duration::from_millis(200),
                ..Default::default()
            },
            shutdown.clone(),
        ));
        tokio::time::sleep(duration).await;
        shutdown.cancel();
        probes.await.unwrap();
        table
            .read()
            .await
            .lookup("web.test", "/")
            .unwrap()
            .healthy_count()
    }

    #[tokio::test]
    async fn a_backend_that_answers_5xx_at_the_probe_path_stays_routable() {
        // An app with no handler at `/` may answer 500, 501 or 503 there
        // while its own health check passes. It's reachable, so it stays.
        let (port, server) = backend_answering(axum::http::StatusCode::SERVICE_UNAVAILABLE).await;
        let routable =
            routable_after_probing(one_backend_table(port), Duration::from_millis(300)).await;
        server.abort();
        assert_eq!(routable, 1);
    }

    /// Three refused probes take it out. The test waits for that, not a
    /// fixed 300 ms in which a busy host might not fit three (#2955).
    #[tokio::test]
    async fn a_backend_that_refuses_connections_is_taken_out_of_rotation() {
        // Port 1 refuses at once: a port from `bind(0)`, once dropped, can be
        // handed to another process that answers (#1844, #3030).
        let port = crate::refused_address::refused_address().port();
        let table = Arc::new(RwLock::new(one_backend_table(port)));
        let shutdown = CancellationToken::new();
        let probes = tokio::spawn(run_health_probes(
            table.clone(),
            HealthProbeConfig {
                interval: Duration::from_millis(20),
                timeout: Duration::from_millis(200),
                ..Default::default()
            },
            shutdown.clone(),
        ));
        let taken_out = tokio::time::timeout(Duration::from_secs(10), async {
            while table
                .read()
                .await
                .lookup("web.test", "/")
                .unwrap()
                .healthy_count()
                != 0
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        shutdown.cancel();
        probes.await.unwrap();
        assert!(taken_out.is_ok(), "a refusing backend stayed routable");
    }

    /// A listener that accepts connections and never answers them, so every
    /// probe sent to it waits for its whole timeout.
    async fn silent_backend() -> (u16, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        (port, task)
    }

    #[tokio::test]
    async fn a_sweep_over_unresponsive_backends_takes_one_timeout_not_one_per_backend() {
        let mut map = ServiceMap::new();
        map.register_app("web", "default", 80, None).unwrap();
        let mut servers = Vec::new();
        for i in 0..8 {
            let (port, server) = silent_backend().await;
            servers.push(server);
            map.add_backend(
                &ServiceId::new("default", "web"),
                BackendInstance {
                    instance_id: format!("web-{i}"),
                    node_ip: Ipv4Addr::LOCALHOST,
                    host_port: port,
                    healthy: true,
                    local: true,
                },
            )
            .unwrap();
        }
        let configs = HashMap::from([(ns_key("default", "web"), spec_with_path("web.test", "/"))]);
        let mut initial = RoutingTable::new();
        initial.rebuild(&map, &configs).unwrap();
        let table = Arc::new(RwLock::new(initial));
        let shutdown = CancellationToken::new();
        let probes = tokio::spawn(run_health_probes(
            table.clone(),
            HealthProbeConfig {
                interval: Duration::from_millis(10),
                timeout: Duration::from_millis(200),
                threshold_unhealthy: 1,
                ..Default::default()
            },
            shutdown.clone(),
        ));
        let started = tokio::time::Instant::now();
        // One probe at a time took 8 x 200 ms = 1.6 s for this sweep, and
        // can't take less, so 1.5 s still tells the two apart. It leaves a
        // busy host seven times the 200 ms one sweep takes, where 800 ms
        // left four (#2955).
        let all_out = tokio::time::timeout(Duration::from_millis(1500), async {
            while table
                .read()
                .await
                .lookup("web.test", "/")
                .unwrap()
                .healthy_count()
                != 0
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        shutdown.cancel();
        probes.await.unwrap();
        for server in servers {
            server.abort();
        }
        assert!(
            all_out.is_ok(),
            "eight silent backends still routable after {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_batch_of_verdicts_updates_only_matching_endpoints() {
        let (map, configs) = setup_map_and_configs();
        let mut table = RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();
        let web_0: SocketAddr = "10.0.2.2:30001".parse().unwrap();
        let web_1: SocketAddr = "10.0.4.2:30002".parse().unwrap();
        let moved: SocketAddr = "10.0.9.9:30001".parse().unwrap();

        // web-0's verdict names an address it no longer has, so it's stale.
        let verdicts = vec![
            ("web-0".to_string(), moved, false),
            ("web-1".to_string(), web_1, false),
        ];
        assert!(table.health_differs(&verdicts));
        table.set_endpoint_health_batch(&verdicts);
        let route = table.lookup("myapp.com", "/").unwrap();
        assert!(route.backends[0].locally_healthy);
        assert!(!route.backends[1].locally_healthy);

        // Applying the same verdicts again changes nothing, so the probe loop
        // needs no write lock for them.
        assert!(!table.health_differs(&verdicts));
        assert!(table.health_differs(&[("web-0".to_string(), web_0, false)]));
    }

    #[tokio::test]
    async fn a_probe_of_an_old_address_cannot_mark_its_replacement_unhealthy() {
        let old_entered = Arc::new(tokio::sync::Notify::new());
        let old_release = Arc::new(tokio::sync::Notify::new());
        let new_entered = Arc::new(tokio::sync::Notify::new());
        let new_release = Arc::new(tokio::sync::Notify::new());
        let old = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let new = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let old_port = old.local_addr().unwrap().port();
        let new_port = new.local_addr().unwrap().port();
        let gated = |entered: Arc<tokio::sync::Notify>,
                     release: Arc<tokio::sync::Notify>,
                     status: axum::http::StatusCode| {
            axum::Router::new().route(
                "/",
                axum::routing::get(move || {
                    let entered = entered.clone();
                    let release = release.clone();
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        status
                    }
                }),
            )
        };
        let new_app = gated(
            new_entered.clone(),
            new_release.clone(),
            axum::http::StatusCode::OK,
        );
        // The old endpoint fails its probe for real: it holds the connection
        // until released, then closes it without an answer.
        let (entered, release) = (old_entered.clone(), old_release.clone());
        let old_server = tokio::spawn(async move {
            while let Ok((socket, _)) = old.accept().await {
                entered.notify_one();
                release.notified().await;
                drop(socket);
            }
        });
        let new_server = tokio::spawn(async move { axum::serve(new, new_app).await.unwrap() });
        let mut map = ServiceMap::new();
        map.register_app("web", "default", 80, None).unwrap();
        map.add_backend(
            &ServiceId::new("default", "web"),
            BackendInstance {
                instance_id: "web-0".into(),
                node_ip: Ipv4Addr::LOCALHOST,
                host_port: old_port,
                healthy: true,
                local: true,
            },
        )
        .unwrap();
        let configs = HashMap::from([(ns_key("default", "web"), spec_with_path("web.test", "/"))]);
        let mut initial = RoutingTable::new();
        initial.rebuild(&map, &configs).unwrap();
        let table = Arc::new(RwLock::new(initial));
        let shutdown = CancellationToken::new();
        let probes = tokio::spawn(run_health_probes(
            table.clone(),
            HealthProbeConfig {
                interval: Duration::from_millis(5),
                timeout: Duration::from_secs(3),
                threshold_unhealthy: 1,
                threshold_healthy: 1,
                ..Default::default()
            },
            shutdown.clone(),
        ));
        tokio::time::timeout(Duration::from_secs(2), old_entered.notified())
            .await
            .unwrap();
        map.add_backend(
            &ServiceId::new("default", "web"),
            BackendInstance {
                instance_id: "web-0".into(),
                node_ip: Ipv4Addr::LOCALHOST,
                host_port: new_port,
                healthy: true,
                local: true,
            },
        )
        .unwrap();
        table.write().await.rebuild(&map, &configs).unwrap();
        old_release.notify_one();
        // Entering the next probe acknowledges that the old result has been applied.
        tokio::time::timeout(Duration::from_secs(2), new_entered.notified())
            .await
            .unwrap();
        assert_eq!(
            table
                .read()
                .await
                .lookup("web.test", "/")
                .unwrap()
                .healthy_count(),
            1
        );
        new_release.notify_one();
        shutdown.cancel();
        probes.await.unwrap();
        old_server.abort();
        new_server.abort();
    }
}
