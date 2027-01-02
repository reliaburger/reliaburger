use std::net::SocketAddr;
/// HTTP(S) reverse proxy for the Wrapper ingress.
///
/// Accepts incoming HTTP requests, looks up the routing table by
/// Host header and path, applies per-client rate limits, selects a
/// backend, and forwards the request. Returns 404 for unknown hosts (503
/// while a cluster node waits for its first routes), 429 when
/// rate-limited, 502 for no healthy backends, 503 if the connection limit
/// is reached.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{Request, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, RwLock, Semaphore};
use tokio_util::sync::CancellationToken;

use super::app_metrics::Intercepted;
use super::rate_limit::{RateLimitResult, ShardedRateLimiter};
use super::routing::{BackendScope, RouteMiss, RoutingTable};
use super::types::{WrapperConfig, WrapperError};
use crate::sesame::connection::ConnectionTimeouts;

/// Shared state for the proxy handlers.
pub struct ProxyState {
    pub routing_table: Arc<RwLock<RoutingTable>>,
    /// Bounds concurrent in-flight connections. A permit is held for the
    /// whole lifetime of a request — including a WebSocket splice, which is
    /// released only when the splice ends, not at the 101 (ING2).
    pub connection_limit: Arc<Semaphore>,
    pub client: super::upstream::UpstreamClient,
    /// A client that never pools, for the one retry after a pooled
    /// connection turned out to be closed. It always dials a fresh socket, so
    /// the retry can't land on another stale connection from the same pool.
    pub fresh_client: super::upstream::UpstreamClient,
    /// Per-route, per-client-IP token buckets, sharded to avoid a single
    /// global lock (ING5: keyed on the route, not the IP alone).
    pub rate_limiter: ShardedRateLimiter,
    /// Largest request body the proxy will forward before rejecting with 413.
    pub max_request_body_bytes: usize,
    /// The bytes every request body being buffered may hold between them,
    /// counted in KiB. A request that would take the total past it is
    /// answered 503 before its body is read (#2381).
    pub request_body_budget: Arc<Semaphore>,
    /// Slots for reading and dropping request bodies the proxy won't
    /// forward, [`MAX_UNREAD_BODY_DRAINS`] of them (#2961).
    pub unread_body_drains: Arc<Semaphore>,
    /// Shared drain tracker. When Bun retires an old backend it starts a
    /// drain here; the proxy bumps that instance's in-flight count around
    /// each forwarded request so Bun waits for it to reach zero before
    /// killing the container (DEP5).
    pub drains: Option<super::draining::SharedDrains>,
    /// On a cluster node, how long it may keep routing with its last view of
    /// the cluster. A lapsed lease routes only to this node's own backends:
    /// the remote addresses in that view may already belong to something else.
    pub view_lease: Option<Arc<crate::onion::lease::ViewLease>>,
    /// Rate-limits the line logged when a route has no routable backend.
    pub empty_pool_log: tokio::sync::Mutex<EmptyPoolLog>,
    /// On a cluster node, the ACME state its replica has applied: the
    /// HTTP-01 challenges the plain listener answers (#1667).
    pub acme: Option<tokio::sync::watch::Receiver<Arc<super::acme::AcmeState>>>,
}

/// What `Retry-After` tells a client turned away while this node waits for
/// the cluster's routes (#3213): a view lands within a placement poll.
pub const ROUTES_PENDING_RETRY_AFTER_SECS: u64 = 1;

/// The shortest gap between two empty-pool lines for one route.
const EMPTY_POOL_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

/// Most routes the empty-pool log remembers; past it, routes whose last line
/// is older than the interval are forgotten.
const EMPTY_POOL_LOG_ROUTES: usize = 1024;

/// When each route last logged that it answered 502 with no routable
/// backend, and how many it answered since.
///
/// Without it a node's ingress turned clients away with no trace in its own
/// journal (#1855). A pool can stay empty for a while under load, so each
/// route logs at most once per [`EMPTY_POOL_LOG_INTERVAL`].
#[derive(Debug, Default)]
pub struct EmptyPoolLog {
    routes: std::collections::HashMap<super::routing::RouteKey, (std::time::Instant, u64)>,
}

impl EmptyPoolLog {
    /// Count a 502 for `route`. Returns the line to log, or `None` while
    /// the route's last line is too recent.
    fn record(
        &mut self,
        now: std::time::Instant,
        route: &super::routing::RouteKey,
    ) -> Option<String> {
        if let Some((last, unreported)) = self.routes.get_mut(route) {
            if now.duration_since(*last) < EMPTY_POOL_LOG_INTERVAL {
                *unreported += 1;
                return None;
            }
            let line = format!(
                "wrapper: answered 502 for {}{}: no routable backend ({} more since the last line)",
                route.host, route.path_prefix, unreported
            );
            *last = now;
            *unreported = 0;
            return Some(line);
        }
        if self.routes.len() >= EMPTY_POOL_LOG_ROUTES {
            self.routes
                .retain(|_, (last, _)| now.duration_since(*last) < EMPTY_POOL_LOG_INTERVAL);
        }
        self.routes.insert(route.clone(), (now, 0));
        Some(format!(
            "wrapper: answered 502 for {}{}: no routable backend",
            route.host, route.path_prefix
        ))
    }
}

/// Largest number of backends the proxy will try for one request: the primary
/// plus up to two failover candidates. Bounded so a single request can't fan
/// out across an entire unhealthy pool, and only ever advances on a pure
/// connection failure (never on a 5xx, which may have had side effects).
const MAX_UPSTREAM_ATTEMPTS: usize = 3;

/// How long an idle upstream connection may sit in the pool before Wrapper
/// closes it. Kept under the keep-alive timeouts backends commonly use
/// (nginx 60 s, Go's `net/http` 90 s, and reqwest's own 90 s default), so
/// Wrapper usually retires an idle connection before the backend does.
const UPSTREAM_POOL_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(50);

/// What the listener a request arrived on knows about it.
///
/// Each listener inserts one as a request extension. The handler reads
/// `over_tls` to decide whether a TLS-requiring route needs a redirect, and
/// to set `X-Forwarded-Proto` to the proxy's real view (ING5).
#[derive(Clone, Copy)]
struct Listener {
    /// Whether the request arrived over the HTTPS listener.
    over_tls: bool,
    /// How long the request body may go without a new byte (#2381).
    request_body_idle: std::time::Duration,
    /// The port the listener is bound to, for `X-Forwarded-Port`.
    port: u16,
    /// The port the HTTPS listener is bound to, for the redirect a TLS
    /// route answers on plain HTTP (#2471).
    https_port: u16,
}

/// What the proxy itself saw of a client's request. The forwarding headers
/// report it to the backend, which can trust them because the proxy drops
/// any the client sent (ING5, #2404).
#[derive(Debug, Clone)]
pub struct ClientView {
    /// The client's address as the socket reports it.
    pub address: SocketAddr,
    /// Whether the client came over HTTPS.
    pub over_tls: bool,
    /// The host the client asked for, exactly as it sent it (port and all):
    /// the backend gets it as `Host` and `X-Forwarded-Host`.
    pub host: String,
    /// The port of the listener the request arrived on.
    pub port: u16,
}

/// The host a request names, as the client sent it: its `Host` header, or
/// the URI's authority when it sent none (an HTTP/2 `:authority`).
fn sent_host(req: &Request<Body>) -> String {
    req.headers()
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
        .or_else(|| req.uri().authority().map(|authority| authority.to_string()))
        .unwrap_or_default()
}

/// The answer to a request the routing table has no route for: 404 when the
/// table holds every route, and 503 with `Retry-After` while a cluster node
/// still waits for its first view, when the app may exist (#3213).
fn route_miss_response(miss: RouteMiss) -> Response {
    match miss {
        RouteMiss::NoRoute => StatusCode::NOT_FOUND.into_response(),
        RouteMiss::AwaitingClusterView => Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .header(
                axum::http::header::RETRY_AFTER,
                ROUTES_PENDING_RETRY_AFTER_SECS,
            )
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::SERVICE_UNAVAILABLE.into_response()),
    }
}

/// One KiB, the unit [`ProxyState::request_body_budget`] counts in.
const BUDGET_UNIT: usize = 1024;

/// The number of budget units `bytes` takes, rounded up.
fn budget_units(bytes: usize) -> usize {
    bytes.div_ceil(BUDGET_UNIT)
}

/// Decrements a draining backend's in-flight count when the request ends.
///
/// This is Rust's RAII pattern: hold the guard for the request's lifetime
/// and `Drop` releases the count on every exit path, including early
/// returns and errors. `Drop` can't be `async`, so it spawns a tiny task
/// to do the (async) decrement — the count is released promptly regardless.
struct DrainGuard {
    drains: super::draining::SharedDrains,
    instance_ids: Vec<String>,
    /// Whether this request is a WebSocket splice. WebSocket splices bump a
    /// separate counter so the drain waits for the live splice, not just the
    /// 101 handshake (ING4).
    websocket: bool,
}

impl Drop for DrainGuard {
    fn drop(&mut self) {
        let drains = self.drains.clone();
        let instance_ids = std::mem::take(&mut self.instance_ids);
        let websocket = self.websocket;
        tokio::spawn(async move {
            for instance_id in instance_ids {
                if websocket {
                    drains.decrement_websocket(&instance_id).await;
                }
                drains.decrement_connections(&instance_id).await;
            }
        });
    }
}

/// A proxy whose listeners are bound but not yet serving.
///
/// Binding and serving are split so callers learn the real addresses
/// before traffic flows — tests bind port 0 and read the assigned
/// port from `http_addr`.
pub struct BoundProxy {
    /// Address the HTTP listener is bound to.
    pub http_addr: SocketAddr,
    /// Address the HTTPS listener is bound to.
    pub https_addr: SocketAddr,
    http_listener: TcpListener,
    https_listener: TcpListener,
    /// The same ports on `[::]`, IPv6 only, when the host has IPv6: a
    /// failover address may be IPv6 (#2109). Backends stay IPv4.
    http_listener_v6: Option<TcpListener>,
    https_listener_v6: Option<TcpListener>,
    tls_acceptor: tokio_rustls::TlsAcceptor,
    file_cert_resolver: Option<Arc<super::tls::FileCertResolver>>,
    /// The ACME certificates the listener serves and the state they follow.
    acme_certificates: Option<(Arc<super::acme::AcmeCertificates>, super::acme::IngressAcme)>,
    /// Bounds concurrent TLS handshakes so a slow-handshake flood can't
    /// pile up tasks (ING2).
    handshake_limit: Arc<Semaphore>,
    /// Handshakes in progress per client address, so one host can't hold
    /// every handshake slot (#2383).
    handshake_sources: HandshakeSources,
    handshake_timeout: std::time::Duration,
    /// Bounds the connections both listeners hold open (#2383).
    open_connections: Arc<Semaphore>,
    connection_timeouts: ConnectionTimeouts,
    state: Arc<ProxyState>,
    /// `max_connections`: the permits `state.connection_limit` started with.
    request_capacity: usize,
    /// Ends kept-alive connections during a failover address's handover
    /// (#2109).
    drain: crate::sesame::connection::ConnectionDrain,
    shutdown: CancellationToken,
}

/// Bind the Wrapper HTTP and HTTPS listeners.
///
/// TLS serves the certificate and key from `config.tls_cert_path` /
/// `config.tls_key_path` when both are set, and a self-signed certificate
/// generated at startup otherwise. With no Ingress CA, a `tls = "cluster"`
/// host gets the self-signed certificate; see [`bind_proxy_with_tls`].
pub async fn bind_proxy(
    config: WrapperConfig,
    routing_table: Arc<RwLock<RoutingTable>>,
    shutdown: CancellationToken,
) -> Result<BoundProxy, WrapperError> {
    bind_proxy_with_drains(config, routing_table, None, shutdown).await
}

/// Bind the listeners with a shared drain tracker (DEP5).
///
/// Bun passes the same `SharedDrains` it holds so the proxy can report
/// in-flight requests to draining backends. Otherwise identical to
/// [`bind_proxy`].
pub async fn bind_proxy_with_drains(
    config: WrapperConfig,
    routing_table: Arc<RwLock<RoutingTable>>,
    drains: Option<super::draining::SharedDrains>,
    shutdown: CancellationToken,
) -> Result<BoundProxy, WrapperError> {
    bind_proxy_with_tls(config, routing_table, drains, None, None, shutdown).await
}

/// Bind the listeners, choosing each TLS host's certificate by its route's
/// `tls` mode (M8, #2011).
///
/// `cert_resolver` is the cluster Ingress CA resolver: with it, `tls =
/// "cluster"` hosts are served a leaf issued for the requested host, so a
/// client trusting the cluster root trusts the ingress. `tls = "explicit"`
/// hosts are served the operator pair from `config.tls_cert_path` /
/// `config.tls_key_path`. A host whose mode names a certificate this node
/// lacks gets the self-signed `localhost` cert, never the other mode's.
pub async fn bind_proxy_with_tls(
    config: WrapperConfig,
    routing_table: Arc<RwLock<RoutingTable>>,
    drains: Option<super::draining::SharedDrains>,
    cert_resolver: Option<Arc<dyn rustls::server::ResolvesServerCert>>,
    view_lease: Option<Arc<crate::onion::lease::ViewLease>>,
    shutdown: CancellationToken,
) -> Result<BoundProxy, WrapperError> {
    bind_proxy_with_acme(
        config,
        routing_table,
        drains,
        cert_resolver,
        None,
        view_lease,
        shutdown,
    )
    .await
}

/// [`bind_proxy_with_tls`], plus the cluster's ACME state (#1667).
///
/// With `acme`, the plain-HTTP listener answers
/// `/.well-known/acme-challenge/<token>` for a token the leader put in
/// council state, under the host it was issued for, and nothing else; and a
/// `tls = "acme"` host is served the certificate council state holds for it,
/// or the Ingress CA's leaf until there is one.
pub async fn bind_proxy_with_acme(
    config: WrapperConfig,
    routing_table: Arc<RwLock<RoutingTable>>,
    drains: Option<super::draining::SharedDrains>,
    cert_resolver: Option<Arc<dyn rustls::server::ResolvesServerCert>>,
    acme: Option<super::acme::IngressAcme>,
    view_lease: Option<Arc<crate::onion::lease::ViewLease>>,
    shutdown: CancellationToken,
) -> Result<BoundProxy, WrapperError> {
    // No read timeout on either client: each route's idle timeout bounds
    // the wait for a response head and the gap between body chunks, so a
    // model route can wait minutes where an ordinary app gives up after 30
    // seconds (#1215).
    let client = super::upstream::client(32, UPSTREAM_POOL_IDLE_TIMEOUT);
    let fresh_client = super::upstream::client(0, UPSTREAM_POOL_IDLE_TIMEOUT);

    let state = Arc::new(ProxyState {
        routing_table,
        connection_limit: Arc::new(Semaphore::new(config.max_connections)),
        client,
        fresh_client,
        rate_limiter: ShardedRateLimiter::new(),
        max_request_body_bytes: config.max_request_body_bytes,
        request_body_budget: Arc::new(Semaphore::new(
            budget_units(config.request_body_budget_bytes).min(Semaphore::MAX_PERMITS),
        )),
        unread_body_drains: Arc::new(Semaphore::new(MAX_UNREAD_BODY_DRAINS)),
        drains,
        view_lease,
        empty_pool_log: Default::default(),
        acme: acme.as_ref().map(|acme| acme.updates.clone()),
    });

    let http_listener = bind(config.http_port).await?;
    let http_addr = local_addr(&http_listener)?;

    // The route's `tls` mode picks the certificate per SNI host (#2011): the
    // operator pair for `explicit`, an Ingress CA leaf for `cluster`.
    let file_cert_resolver = match (&config.tls_cert_path, &config.tls_key_path) {
        (Some(cert), Some(key)) => Some(Arc::new(
            super::tls::FileCertResolver::load(cert, key)
                .await
                .map_err(|e| WrapperError::ProxyFailed(format!("failed to load TLS files: {e}")))?,
        )),
        _ => None,
    };
    let (self_signed_cert, self_signed_key) = super::tls::generate_self_signed_cert()
        .map_err(|e| WrapperError::ProxyFailed(format!("failed to self-sign: {e}")))?;
    let certificate_modes = state.routing_table.read().await.certificate_modes();
    let resolver = super::tls::RouteCertResolver::new(
        certificate_modes,
        file_cert_resolver.clone(),
        cert_resolver,
        vec![self_signed_cert],
        self_signed_key,
    )
    .map_err(|e| WrapperError::ProxyFailed(format!("failed to build TLS resolver: {e}")))?;
    let acme_certificates =
        acme.map(|acme| (Arc::new(super::acme::AcmeCertificates::default()), acme));
    let resolver = match &acme_certificates {
        Some((certificates, _)) => resolver.with_acme(Arc::clone(certificates)),
        None => resolver,
    };
    let tls_config = super::tls::build_tls_config_with_resolver(Arc::new(resolver))
        .map_err(|e| WrapperError::ProxyFailed(format!("failed to build TLS config: {e}")))?;
    let tls_acceptor = tokio_rustls::TlsAcceptor::from(tls_config);

    let https_listener = bind(config.https_port).await?;
    let https_addr = local_addr(&https_listener)?;

    Ok(BoundProxy {
        http_addr,
        https_addr,
        http_listener_v6: bind_v6(http_addr.port()),
        https_listener_v6: bind_v6(https_addr.port()),
        http_listener,
        https_listener,
        tls_acceptor,
        file_cert_resolver,
        acme_certificates,
        handshake_limit: Arc::new(Semaphore::new(config.max_tls_handshakes)),
        handshake_sources: HandshakeSources::new(config.max_tls_handshakes_per_source),
        handshake_timeout: config.tls_handshake_timeout,
        open_connections: Arc::new(Semaphore::new(
            config.max_open_connections.min(Semaphore::MAX_PERMITS),
        )),
        connection_timeouts: ConnectionTimeouts::PRODUCTION,
        request_capacity: state.connection_limit.available_permits(),
        drain: crate::sesame::connection::ConnectionDrain::new(),
        state,
        shutdown,
    })
}

async fn bind(port: u16) -> Result<TcpListener, WrapperError> {
    let addr: SocketAddr = ([0, 0, 0, 0], port).into();
    TcpListener::bind(addr)
        .await
        .map_err(|e| WrapperError::BindFailed {
            addr,
            reason: e.to_string(),
        })
}

/// Bind `[::]:port` for IPv6 only, beside the IPv4 listener on the same
/// port. `IPV6_V6ONLY` keeps IPv4 clients on the IPv4 listener, so their
/// addresses stay plain IPv4 for `X-Forwarded-For` and the per-source
/// limits. A host without IPv6 just has no second listener.
fn bind_v6(port: u16) -> Option<TcpListener> {
    let bound = (|| -> std::io::Result<TcpListener> {
        let socket = socket2::Socket::new(
            socket2::Domain::IPV6,
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )?;
        socket.set_only_v6(true)?;
        socket.set_reuse_address(true)?;
        socket.set_nonblocking(true)?;
        let address: SocketAddr = (std::net::Ipv6Addr::UNSPECIFIED, port).into();
        socket.bind(&address.into())?;
        socket.listen(1024)?;
        TcpListener::from_std(socket.into())
    })();
    match bound {
        Ok(listener) => Some(listener),
        Err(error) => {
            crate::diag!("wrapper: no IPv6 listener on port {port}: {error}");
            None
        }
    }
}

fn local_addr(listener: &TcpListener) -> Result<SocketAddr, WrapperError> {
    listener
        .local_addr()
        .map_err(|e| WrapperError::ProxyFailed(format!("no local address: {e}")))
}

impl BoundProxy {
    /// Replace the idle, stall and keepalive deadlines applied to accepted
    /// connections. Tests shrink them to milliseconds; production keeps
    /// [`ConnectionTimeouts::PRODUCTION`]. The TLS handshake deadline stays
    /// `WrapperConfig::tls_handshake_timeout`.
    pub fn with_connection_timeouts(mut self, timeouts: ConnectionTimeouts) -> Self {
        self.connection_timeouts = timeouts;
        self
    }

    /// How many requests the proxy is serving at the moment it's asked: the
    /// failover address handover waits for these before it gives the
    /// address up (#2109).
    pub fn in_flight(&self) -> Arc<dyn Fn() -> usize + Send + Sync> {
        let limit = Arc::clone(&self.state.connection_limit);
        let capacity = self.request_capacity;
        Arc::new(move || capacity.saturating_sub(limit.available_permits()))
    }

    /// The switch that ends this proxy's kept-alive connections, so clients
    /// reconnect while a failover address is handed over (#2109).
    pub fn connection_drain(&self) -> crate::sesame::connection::ConnectionDrain {
        self.drain.clone()
    }

    /// Serve both listeners until the shutdown token fires.
    pub async fn serve(self) -> Result<(), WrapperError> {
        // The two listeners share one handler but tag requests with the
        // scheme they arrived on, so a TLS route on the plain listener
        // redirects and `X-Forwarded-Proto` reflects reality (ING1/ING5).
        let request_body_idle = self.connection_timeouts.request_body_idle;
        let http_router = axum::Router::new()
            .fallback(proxy_handler)
            .layer(axum::Extension(Listener {
                over_tls: false,
                request_body_idle,
                port: self.http_addr.port(),
                https_port: self.https_addr.port(),
            }))
            .with_state(Arc::clone(&self.state));

        let https_router = axum::Router::new()
            .fallback(proxy_handler)
            .layer(axum::Extension(Listener {
                over_tls: true,
                request_body_idle,
                port: self.https_addr.port(),
                https_port: self.https_addr.port(),
            }))
            .with_state(Arc::clone(&self.state));

        let plain_connections = Arc::clone(&self.open_connections);
        let http_router_v6 = http_router.clone();
        let drain = self.drain.clone();
        let http = async {
            crate::sesame::connection::serve_router_plain_draining(
                self.http_listener,
                http_router,
                self.connection_timeouts,
                plain_connections,
                &drain,
                self.shutdown.clone(),
            )
            .await;
            Ok::<(), WrapperError>(())
        };
        let plain_connections_v6 = Arc::clone(&self.open_connections);
        let http_v6 = async {
            if let Some(listener) = self.http_listener_v6 {
                crate::sesame::connection::serve_router_plain_draining(
                    listener,
                    http_router_v6,
                    self.connection_timeouts,
                    plain_connections_v6,
                    &drain,
                    self.shutdown.clone(),
                )
                .await;
            }
            Ok::<(), WrapperError>(())
        };
        let https_v6 = {
            let listener = self.https_listener_v6;
            let acceptor = self.tls_acceptor.clone();
            let router = https_router.clone();
            let admission = TlsAdmission {
                open_connections: Arc::clone(&self.open_connections),
                handshake_limit: Arc::clone(&self.handshake_limit),
                handshake_sources: self.handshake_sources.clone(),
            };
            let timeouts = ConnectionTimeouts {
                tls_handshake: self.handshake_timeout,
                ..self.connection_timeouts
            };
            let shutdown = self.shutdown.clone();
            let drain = self.drain.clone();
            async move {
                match listener {
                    Some(listener) => {
                        serve_tls(
                            listener, acceptor, router, admission, timeouts, &drain, shutdown,
                        )
                        .await
                    }
                    None => Ok(()),
                }
            }
        };

        let https = serve_tls(
            self.https_listener,
            self.tls_acceptor,
            https_router,
            TlsAdmission {
                open_connections: self.open_connections,
                handshake_limit: self.handshake_limit,
                handshake_sources: self.handshake_sources,
            },
            ConnectionTimeouts {
                tls_handshake: self.handshake_timeout,
                ..self.connection_timeouts
            },
            &self.drain,
            self.shutdown.clone(),
        );

        let reload = async {
            match self.file_cert_resolver {
                Some(resolver) => resolver.run(self.shutdown.clone()).await,
                None => self.shutdown.cancelled().await,
            }
            Ok::<(), WrapperError>(())
        };
        let acme = async {
            match self.acme_certificates {
                Some((certificates, acme)) => {
                    certificates.follow(acme, self.shutdown.clone()).await
                }
                None => self.shutdown.cancelled().await,
            }
            Ok::<(), WrapperError>(())
        };
        tokio::try_join!(http, https, http_v6, https_v6, reload, acme)?;
        Ok(())
    }
}

/// TLS handshakes in progress, counted per client address (#2383).
///
/// A plain `std::sync::Mutex`, not tokio's: it is taken only in the accept
/// loop and in [`SourceSlot`]'s `Drop`, both synchronous, and held for one
/// map update. `Drop` can't `.await`, so a tokio mutex would need a spawned
/// task per handshake just to count down.
#[derive(Clone)]
struct HandshakeSources {
    in_progress: Arc<std::sync::Mutex<std::collections::HashMap<std::net::IpAddr, usize>>>,
    per_source: usize,
}

impl HandshakeSources {
    fn new(per_source: usize) -> Self {
        Self {
            in_progress: Arc::default(),
            per_source,
        }
    }

    /// Take a handshake slot for `source`, or `None` when it already holds
    /// its share.
    fn try_take(&self, source: std::net::IpAddr) -> Option<SourceSlot> {
        let mut in_progress = self.in_progress.lock().ok()?;
        let count = in_progress.entry(source).or_insert(0);
        if *count >= self.per_source {
            return None;
        }
        *count += 1;
        Some(SourceSlot {
            sources: self.clone(),
            source,
        })
    }
}

/// One client's handshake slot, handed back when the handshake ends.
struct SourceSlot {
    sources: HandshakeSources,
    source: std::net::IpAddr,
}

impl Drop for SourceSlot {
    fn drop(&mut self) {
        let Ok(mut in_progress) = self.sources.in_progress.lock() else {
            return;
        };
        if let Some(count) = in_progress.get_mut(&self.source) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                in_progress.remove(&self.source);
            }
        }
    }
}

/// The limits the TLS accept loop applies before it spends work on a
/// connection.
struct TlsAdmission {
    /// Open connections, shared with the plain listener.
    open_connections: Arc<Semaphore>,
    /// Handshakes in progress from every client.
    handshake_limit: Arc<Semaphore>,
    /// Handshakes in progress per client address.
    handshake_sources: HandshakeSources,
}

/// Accept TLS connections and serve them through the router.
///
/// Three protections keep a slow or malicious handshaker from exhausting the
/// process (ING2, #2383): a cap on open connections, a semaphore bounding how
/// many handshakes run at once with a share per client address, and a
/// deadline on each handshake, so a peer that opens a socket and then stalls
/// is dropped rather than holding a task forever.
async fn serve_tls(
    listener: TcpListener,
    acceptor: tokio_rustls::TlsAcceptor,
    router: axum::Router,
    admission: TlsAdmission,
    timeouts: ConnectionTimeouts,
    drain: &crate::sesame::connection::ConnectionDrain,
    shutdown: CancellationToken,
) -> Result<(), WrapperError> {
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return Ok(()),
            accepted = listener.accept() => {
                let (tcp, remote) = match accepted {
                    Ok(pair) => pair,
                    // Accept errors must not kill the ingress: back off when
                    // the process is out of descriptors, and keep accepting.
                    Err(error) => {
                        crate::sesame::connection::pause_after_accept_error(&error, &shutdown).await;
                        continue;
                    }
                };

                // Take every permit before spending any work on this
                // connection. If one is missing we're at a cap, so drop the
                // connection rather than queueing tasks.
                let Ok(connection_permit) = Arc::clone(&admission.open_connections).try_acquire_owned() else {
                    continue;
                };
                let Some(source_slot) = admission.handshake_sources.try_take(remote.ip()) else {
                    continue;
                };
                let Ok(handshake_permit) = Arc::clone(&admission.handshake_limit).try_acquire_owned() else {
                    continue;
                };

                let _ = crate::sesame::connection::configure_accepted_socket(&tcp, &timeouts);
                let router = router
                    .clone()
                    .layer(axum::Extension(axum::extract::ConnectInfo(remote)));
                let acceptor = acceptor.clone();
                let connection_shutdown = shutdown.clone();
                let drain = tcp.local_addr().ok().map(|local| drain.watch(local.ip()));
                tokio::spawn(async move {
                    let _connection_permit = connection_permit;
                    // Hold the handshake slots only until the handshake
                    // resolves; the request itself is bounded separately.
                    let handshake = tokio::time::timeout(
                        timeouts.tls_handshake,
                        acceptor.accept(tcp),
                    ).await;
                    drop(handshake_permit);
                    drop(source_slot);
                    let tls_stream = match handshake {
                        Ok(Ok(stream)) => stream,
                        // handshake failed or timed out; drop the connection
                        _ => return,
                    };
                    use crate::sesame::connection::{
                        LifetimeLimitedIo, MAX_TLS_CONNECTION_LIFETIME,
                        serve_http_connection_with_drain,
                    };
                    let tls_stream = LifetimeLimitedIo::new(tls_stream, MAX_TLS_CONNECTION_LIFETIME);
                    serve_http_connection_with_drain(
                        tls_stream,
                        router,
                        timeouts,
                        Some(MAX_TLS_CONNECTION_LIFETIME),
                        drain,
                        connection_shutdown,
                    )
                    .await;
                });
            }
        }
    }
}

/// The main proxy handler. Routes every incoming request.
async fn proxy_handler(
    State(state): State<Arc<ProxyState>>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    axum::Extension(listener): axum::Extension<Listener>,
    req: Request<Body>,
) -> Response {
    // Count the request and mark it in flight. Mayo reads these process-global
    // counters to emit `ingress_requests_total`; Wrapper only produces them.
    // `counted` takes the request out of flight even when hyper drops this
    // future before it answers (#2044).
    let metrics = super::metrics::global_ingress_metrics();
    super::metrics::counted(metrics, async move {
        // Counts the request against its app, once the route is known.
        let mut tally = super::app_metrics::global_app_metrics().tally();
        // Hold a connection permit for the whole request. `try_acquire_owned`
        // returns immediately when full, so a flood gets 503 instead of
        // queueing. The permit is released on every return path; for a
        // WebSocket it is moved into the splice task so it outlives the 101.
        let Ok(permit) = Arc::clone(&state.connection_limit).try_acquire_owned() else {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
        let response = do_proxy(&state, remote, listener, req, permit, &mut tally).await;
        tally.answered(response.status());
        response
    })
    .await
}

/// Generate a fresh request identifier.
///
/// A 128-bit random value, hex-encoded — unique enough to correlate a request
/// across the proxy hop without pulling in a UUID dependency. Only used when
/// the client didn't already supply an `X-Request-ID`.
pub(super) fn generate_request_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// The host a request is for, as the routing table matches it.
///
/// HTTP/1.1 names the host in the `Host` header, with the URI's authority
/// as the fallback. HTTP/2 names it in the `:authority` pseudo-header, which
/// hyper puts in the request URI, and a client usually sends no `Host`
/// header at all. RFC 9113 §8.3.1 makes `:authority` win there, and calls a
/// request whose `Host` disagrees with it malformed: that one is refused
/// with 400 rather than routed by either.
///
/// One exception: an authority that is an IP literal names no host, so a
/// `Host` header beside it decides. That's `curl -k https://<node-ip>/ -H
/// 'Host: app.example'`, the usual way to test an ingress before DNS points
/// at it. An empty string matches no route.
pub(crate) fn request_host(req: &Request<Body>) -> Result<String, StatusCode> {
    let header = req
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok());
    let authority = req.uri().authority();
    if req.version() == axum::http::Version::HTTP_2
        && let Some(authority) = authority
    {
        let Some(host) = header else {
            return Ok(authority.host().to_string());
        };
        if is_ip_literal(authority.host()) {
            return Ok(host.to_string());
        }
        let default_port = if req.uri().scheme_str() == Some("http") {
            80
        } else {
            443
        };
        if !same_authority(host, authority, default_port) {
            return Err(StatusCode::BAD_REQUEST);
        }
        return Ok(authority.host().to_string());
    }
    if let Some(host) = header {
        return Ok(host.to_string());
    }
    Ok(authority
        .map(|authority| authority.host().to_string())
        .unwrap_or_default())
}

/// Whether a URI host is an IPv4 or IPv6 literal (IPv6 comes bracketed).
fn is_ip_literal(host: &str) -> bool {
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
        .is_ok()
}

/// Whether a `Host` header names the same host and port as `authority`.
/// Hosts compare case-insensitively, and a side that gives no port means
/// the scheme's `default_port`. A `Host` that doesn't parse agrees with
/// nothing.
fn same_authority(host: &str, authority: &axum::http::uri::Authority, default_port: u16) -> bool {
    let Ok(header) = host.parse::<axum::http::uri::Authority>() else {
        return false;
    };
    header.host().eq_ignore_ascii_case(authority.host())
        && header.port_u16().unwrap_or(default_port) == authority.port_u16().unwrap_or(default_port)
}

/// The backends picked for one request and the drain ownership it holds on
/// them.
struct Capture {
    /// The primary backend first, then failover candidates.
    candidates: Vec<(String, SocketAddr)>,
    /// Releases the captured drain counts when the request ends.
    guard: Option<DrainGuard>,
    /// One termination token per captured backend.
    terminate: Vec<CancellationToken>,
}

/// Pick up to `max` backends from `route` and capture the primary's drain
/// count.
///
/// The caller holds the routing read lock. Withdrawal takes the write lock
/// before starting a drain, so it cannot miss a handler that has already
/// copied its primary. Failover candidates are captured only when a request
/// tries them ([`capture_failover`]), so a drain on one it never uses
/// neither waits for it nor cancels it (#2469). `None` means the primary's
/// drain deadline has passed, which the caller answers with 503.
async fn capture_backends(
    state: &ProxyState,
    route: &super::routing::PathRoute,
    max: usize,
    scope: BackendScope,
    websocket: bool,
) -> Option<Capture> {
    let candidates = route.select_backends(max, scope);
    let Some(drains) = &state.drains else {
        return Some(Capture {
            candidates,
            guard: None,
            terminate: Vec::new(),
        });
    };
    let instance_ids: Vec<_> = candidates
        .iter()
        .take(1)
        .map(|(id, _)| id.clone())
        .collect();
    let terminate = drains.capture_requests(&instance_ids, websocket).await?;
    Some(Capture {
        candidates,
        guard: Some(DrainGuard {
            drains: drains.clone(),
            instance_ids,
            websocket,
        }),
        terminate,
    })
}

/// Capture a failover candidate's drain count as a request moves on to it.
///
/// This happens outside the routing lock, so the candidate may have been
/// withdrawn since it was picked. That is safe: a stopped container refuses
/// the connection and the request moves on, and a capture on an instance
/// with no drain is forgotten again when the guard drops. `None` means its
/// drain deadline has passed: skip it.
async fn capture_failover(
    drains: &super::draining::SharedDrains,
    instance_id: &str,
) -> Option<(DrainGuard, Vec<CancellationToken>)> {
    let instance_ids = vec![instance_id.to_string()];
    let terminate = drains.capture_requests(&instance_ids, false).await?;
    Some((
        DrainGuard {
            drains: drains.clone(),
            instance_ids,
            websocket: false,
        },
        terminate,
    ))
}

/// The answer when a route has no backend to try. An empty list means
/// nothing is routable, so 502, unless only the lapsed lease is holding
/// remote backends back: that's temporary, so 503.
async fn no_backend(
    state: &ProxyState,
    scope: BackendScope,
    route_key: &super::routing::RouteKey,
) -> Response {
    if scope == BackendScope::LocalOnly {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let line = state
        .empty_pool_log
        .lock()
        .await
        .record(std::time::Instant::now(), route_key);
    if let Some(line) = line {
        crate::diag!("{line}");
    }
    StatusCode::BAD_GATEWAY.into_response()
}

/// The most of a request body the proxy holds before it starts streaming
/// the rest (#1215). A body that ends within it is forwarded whole, so a
/// failover or a retry can send it again, and a slow upload captures no
/// backend while it arrives (#2381). A longer one streams.
const REQUEST_BODY_BUFFER_BYTES: usize = 1024 * 1024;

/// A request body as the proxy forwards it.
enum RequestBody {
    /// The whole body, held in memory, with the share of the body budget it
    /// uses.
    Whole {
        bytes: axum::body::Bytes,
        /// Returned to [`ProxyState::request_body_budget`] when dropped.
        _budget: OwnedSemaphorePermit,
    },
    /// The first part of a body too long to hold, followed by the rest as
    /// it arrives.
    Streaming(StreamingBody),
}

/// What went wrong with a request body, as the client should hear it.
///
/// The proxy notices a streamed body's problem inside the upstream request,
/// where all it can do is fail that request. It records the reason here, so
/// the client gets 413 or 408 instead of a 502.
#[derive(Default)]
struct BodyProgress {
    /// Set once, by the first problem.
    refusal: std::sync::OnceLock<StatusCode>,
    /// Woken on every chunk sent upstream, so the wait for the response
    /// head counts a long upload as activity, not idleness.
    activity: tokio::sync::Notify,
}

/// A request body too long to hold, on its way upstream.
struct StreamingBody {
    /// What arrived before the proxy gave up buffering. Sent first.
    prefix: Option<axum::body::Bytes>,
    /// The rest of the body, until the stream ends or fails.
    rest: Option<axum::body::BodyDataStream>,
    /// Bytes read from the client so far, the prefix included.
    received: u64,
    /// The route's body limit.
    limit: u64,
    /// How long the client may send nothing.
    idle: std::time::Duration,
    progress: Arc<BodyProgress>,
    /// [`ProxyState::unread_body_drains`], for the rest of a body the
    /// upstream request didn't take.
    unread_drains: Arc<Semaphore>,
    /// The prefix's share of the body budget, returned when the body ends.
    _budget: OwnedSemaphorePermit,
}

impl Drop for StreamingBody {
    /// The upstream request can end with the client still sending: the
    /// backend answered early, or the proxy gave up on it. Read and drop
    /// the rest, so the client hears the answer instead of a reset (#2961).
    fn drop(&mut self) {
        if let Some(rest) = self.rest.take() {
            discard_unread_body(rest, self.idle, &self.unread_drains);
        }
    }
}

impl StreamingBody {
    /// The body as a stream of chunks. A chunk past the limit, a client
    /// that goes quiet for the body deadline, or a broken client body fails
    /// the stream, which fails the upstream request, and records why. The
    /// rest of a body past the limit is read and dropped, so the client
    /// reads its 413 (#2961).
    fn into_stream(
        self,
    ) -> impl futures_util::Stream<Item = Result<axum::body::Bytes, std::io::Error>> + Send {
        use futures_util::StreamExt;
        futures_util::stream::unfold(self, |mut body| async move {
            if let Some(prefix) = body.prefix.take() {
                body.progress.activity.notify_one();
                return Some((Ok(prefix), body));
            }
            let rest = body.rest.as_mut()?;
            let refusal = match tokio::time::timeout(body.idle, rest.next()).await {
                Ok(None) => {
                    // Finished: nothing left for `Drop` to discard.
                    drop(body.rest.take());
                    return None;
                }
                Ok(Some(Ok(chunk))) => {
                    body.received = body.received.saturating_add(chunk.len() as u64);
                    if body.received <= body.limit {
                        body.progress.activity.notify_one();
                        return Some((Ok(chunk), body));
                    }
                    StatusCode::PAYLOAD_TOO_LARGE
                }
                Ok(Some(Err(_))) => StatusCode::BAD_REQUEST,
                Err(_) => StatusCode::REQUEST_TIMEOUT,
            };
            let _ = body.progress.refusal.set(refusal);
            if let Some(rest) = body.rest.take()
                && refusal == StatusCode::PAYLOAD_TOO_LARGE
            {
                discard_unread_body(rest, body.idle, &body.unread_drains);
            }
            let error = std::io::Error::other(format!("request body refused: {refusal}"));
            Some((Err(error), body))
        })
    }
}

/// Read a request body, within three limits (#2381, #1215).
///
/// A body over `max_bytes` is answered 413, whether its `Content-Length`
/// says so up front or it grows past the cap. A body that sends nothing for
/// `idle` is answered 408, so a client can't hold a buffer and a request
/// permit open by going quiet. And every body being buffered shares
/// `budget`: a request whose body won't fit in what's left is answered 503
/// before any of it is read, so many clients together can't pin unbounded
/// memory either.
///
/// Only the first [`REQUEST_BODY_BUFFER_BYTES`] are held. A body that ends
/// within them comes back whole; a longer one comes back as a
/// [`StreamingBody`], which applies the same limits to the rest as it flows.
///
/// A body refused with 413 or 503 is one the client is still sending, so
/// the refusal hands back what is left of it, for the caller to discard
/// after answering (#2961).
async fn read_request_body(
    body: Body,
    declared_length: Option<u64>,
    max_bytes: u64,
    idle: std::time::Duration,
    budget: &Arc<Semaphore>,
    unread_drains: &Arc<Semaphore>,
) -> Result<RequestBody, BodyRefusal> {
    let mut stream = body.into_data_stream();
    match buffer_request_body(&mut stream, declared_length, max_bytes, idle, budget).await {
        Ok(Buffered::Whole { bytes, permit }) => Ok(RequestBody::Whole {
            bytes,
            _budget: permit,
        }),
        Ok(Buffered::Partial { buffer, permit }) => Ok(RequestBody::Streaming(StreamingBody {
            received: buffer.len() as u64,
            prefix: Some(axum::body::Bytes::from(buffer)),
            rest: Some(stream),
            limit: max_bytes,
            idle,
            progress: Arc::default(),
            unread_drains: Arc::clone(unread_drains),
            _budget: permit,
        })),
        Err(status) => {
            let unsent = matches!(
                status,
                StatusCode::PAYLOAD_TOO_LARGE | StatusCode::SERVICE_UNAVAILABLE
            );
            Err(BodyRefusal {
                status,
                unread: unsent.then_some(stream),
            })
        }
    }
}

/// A request body the proxy won't forward.
struct BodyRefusal {
    /// What the client is told.
    status: StatusCode,
    /// The rest of a body the client is still sending, when it is worth
    /// reading and dropping so the client hears the refusal.
    unread: Option<axum::body::BodyDataStream>,
}

/// How much of a request body [`buffer_request_body`] read.
enum Buffered {
    /// All of it.
    Whole {
        bytes: axum::body::Bytes,
        permit: OwnedSemaphorePermit,
    },
    /// The first [`REQUEST_BODY_BUFFER_BYTES`] or a little more; the rest is
    /// still in the stream.
    Partial {
        buffer: Vec<u8>,
        permit: OwnedSemaphorePermit,
    },
}

/// Hold the start of a request body, within the limits
/// [`read_request_body`] describes.
async fn buffer_request_body(
    stream: &mut axum::body::BodyDataStream,
    declared_length: Option<u64>,
    max_bytes: u64,
    idle: std::time::Duration,
    budget: &Arc<Semaphore>,
) -> Result<Buffered, StatusCode> {
    use futures_util::StreamExt;

    if declared_length.is_some_and(|length| length > max_bytes) {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let take = |units: usize| -> Result<OwnedSemaphorePermit, StatusCode> {
        let units = u32::try_from(units).map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
        Arc::clone(budget)
            .try_acquire_many_owned(units)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
    };
    // Reserve what the client declared, up to what will be buffered, before
    // reading a byte of it. A body with no length (chunked) reserves as it
    // grows.
    let reserved = declared_length
        .map(|length| usize::try_from(length).unwrap_or(usize::MAX))
        .unwrap_or(0)
        .min(REQUEST_BODY_BUFFER_BYTES);
    let mut held_units = budget_units(reserved);
    let mut permit = take(held_units)?;
    let mut buffer = Vec::new();
    while buffer.len() <= REQUEST_BODY_BUFFER_BYTES {
        let chunk = match tokio::time::timeout(idle, stream.next()).await {
            Err(_) => return Err(StatusCode::REQUEST_TIMEOUT),
            Ok(None) => {
                return Ok(Buffered::Whole {
                    bytes: axum::body::Bytes::from(buffer),
                    permit,
                });
            }
            Ok(Some(Err(_))) => return Err(StatusCode::BAD_REQUEST),
            Ok(Some(Ok(chunk))) => chunk,
        };
        if (buffer.len() + chunk.len()) as u64 > max_bytes {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        buffer.extend_from_slice(&chunk);
        let needed_units = budget_units(buffer.len());
        if needed_units > held_units {
            permit.merge(take(needed_units - held_units)?);
            held_units = needed_units;
        }
    }
    Ok(Buffered::Partial { buffer, permit })
}

/// How long the proxy goes on reading a request body it won't forward,
/// after it has answered (#2961).
const UNREAD_BODY_LINGER: std::time::Duration = std::time::Duration::from_secs(30);

/// The most of a request body it won't forward that the proxy reads and
/// drops. Enough for an honest client that overshot a limit by a few MiB;
/// a longer body is reset, as it was before #2961.
const UNREAD_BODY_LINGER_BYTES: u64 = 8 * 1024 * 1024;

/// How many unread bodies a node reads and drops at once. A drain outlives
/// its request, so neither the request permits nor the body budget count
/// it, and a client opening many connections that each declare a huge
/// body could otherwise leave a drain, and an open socket, behind on every
/// one. Past the cap the body is dropped and the client reset, as before
/// #2961; 64 covers honest overshoots on a busy node.
const MAX_UNREAD_BODY_DRAINS: usize = 64;

/// Read and drop what is left of a request body the proxy won't forward,
/// in the background, for at most [`UNREAD_BODY_LINGER`] and
/// [`UNREAD_BODY_LINGER_BYTES`], and no longer than `idle` between chunks.
/// Each drain holds one of `slots` until it ends; with none free, the body
/// is dropped at once. True if a drain started.
///
/// Closing a connection with request bytes still unread makes the kernel
/// reset it, and a client still writing its body then sees the reset
/// instead of the answer the proxy has already sent: a 413, a 503, or a
/// backend's early answer (#2961). Reading on keeps the connection open
/// until the client has finished sending, as nginx's lingering close does.
/// The task ends with the connection, or at the bounds, so it needs no
/// shutdown signal of its own.
fn discard_unread_body(
    mut rest: axum::body::BodyDataStream,
    idle: std::time::Duration,
    slots: &Arc<Semaphore>,
) -> bool {
    // A body dropped while the runtime shuts down has no client left to
    // read an answer, and `tokio::spawn` would panic without a runtime.
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return false;
    };
    let Ok(slot) = Arc::clone(slots).try_acquire_owned() else {
        return false;
    };
    runtime.spawn(async move {
        use futures_util::StreamExt;
        // Held until the drain ends, however it ends.
        let _slot = slot;
        let drain = async {
            let mut discarded: u64 = 0;
            while discarded < UNREAD_BODY_LINGER_BYTES {
                match tokio::time::timeout(idle, rest.next()).await {
                    Ok(Some(Ok(chunk))) => {
                        discarded = discarded.saturating_add(chunk.len() as u64);
                    }
                    _ => return,
                }
            }
        };
        let _ = tokio::time::timeout(UNREAD_BODY_LINGER, drain).await;
    });
    true
}

/// The upstream sent nothing for the route's idle timeout.
struct UpstreamIdle;

/// Send `request` and wait for the response head, for as long as there is
/// activity: the clock restarts at every request-body chunk `activity`
/// announces, and runs out after `idle` without one (#1215).
async fn send_within_idle(
    client: &super::upstream::UpstreamClient,
    request: Request<Body>,
    idle: std::time::Duration,
    activity: Option<&tokio::sync::Notify>,
) -> Result<Result<Response<hyper::body::Incoming>, super::upstream::UpstreamError>, UpstreamIdle> {
    let send = client.request(request);
    tokio::pin!(send);
    loop {
        let progressed = async {
            match activity {
                Some(activity) => activity.notified().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            result = &mut send => return Ok(result),
            _ = progressed => continue,
            _ = tokio::time::sleep(idle) => return Err(UpstreamIdle),
        }
    }
}

/// The key authorisation for an HTTP-01 challenge request, when council
/// state holds that token for that host. Copied out of the borrow at once,
/// so no watch borrow is held across anything else.
fn acme_challenge_answer(state: &ProxyState, host: &str, path: &str) -> Option<String> {
    if !path.starts_with(super::acme::state::CHALLENGE_PATH_PREFIX) {
        return None;
    }
    let acme = state.acme.as_ref()?;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    acme.borrow()
        .challenge_answer(host, path, now)
        .map(str::to_string)
}

/// Route and proxy a single request.
async fn do_proxy(
    state: &ProxyState,
    remote: SocketAddr,
    listener: Listener,
    req: Request<Body>,
    permit: OwnedSemaphorePermit,
    tally: &mut super::app_metrics::AppTally<'_>,
) -> Response {
    let over_tls = listener.over_tls;
    // Check for WebSocket upgrade before anything else
    let is_ws = super::websocket::is_websocket_upgrade(&req);

    let host = match request_host(&req) {
        Ok(host) => host,
        Err(status) => return status.into_response(),
    };

    let path = req.uri().path().to_string();
    let view = ClientView {
        address: remote,
        over_tls,
        host: sent_host(&req),
        port: listener.port,
    };

    // Once the view lease lapses, other nodes may have reused any remote
    // address in the table; only this node's own backends stay routable.
    let scope = if state
        .view_lease
        .as_ref()
        .is_some_and(|lease| !lease.is_valid())
    {
        BackendScope::LocalOnly
    } else {
        BackendScope::Cluster
    };

    // An ACME HTTP-01 challenge the leader committed is answered here, on
    // the plain listener only, before routing: the host's route is TLS and
    // would redirect it, and the CA doesn't follow a redirect to a
    // certificate it hasn't issued yet (#1667).
    if !over_tls && let Some(answer) = acme_challenge_answer(state, &host, &path) {
        return Response::builder()
            .status(StatusCode::OK)
            .header(axum::http::header::CONTENT_TYPE, "application/octet-stream")
            .body(Body::from(answer))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    // Everything that can refuse the request without its body: an unknown
    // host, a TLS route over plain HTTP, the rate limit. A WebSocket sends
    // no body, so it picks and captures its one backend here, under the
    // read lock. A plain request captures its backend only once its body
    // has arrived, so a slow upload holds no drain open (#2381).
    let (
        route_allows_ws,
        tls_required,
        route_key,
        rate_limit,
        ws_capture,
        idle_timeout,
        body_limit,
    ) = {
        let table = state.routing_table.read().await;
        let route = match table.lookup(&host, &path) {
            Some(r) => r,
            None => return route_miss_response(table.miss()),
        };
        tally.begin(&route.namespace, &route.app_name);
        let ws_capture = if is_ws {
            match capture_backends(state, route, 1, scope, true).await {
                Some(capture) => Some(capture),
                None => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        } else {
            None
        };
        (
            route.websocket,
            route.tls_mode.requires_tls(),
            route.route_key(),
            route.rate_limit.clone(),
            ws_capture,
            route.idle_timeout,
            route.body_limit(state.max_request_body_bytes as u64),
        )
    };

    // A TLS route reached over plain HTTP is redirected to HTTPS rather than
    // served in the clear (ING1). ACME is not implemented, so there is no
    // plaintext challenge-path exception in the v1 contract.
    if tls_required && !over_tls {
        tally.intercept(Intercepted::HttpsRedirect);
        return redirect_to_https_port(&view.host, listener.https_port, req.uri());
    }

    // Rate limit before touching the backend: a limited client gets
    // 429 even when the backend pool is empty or unhealthy. The key is
    // (route, client IP) so budgets don't leak across routes (ING5).
    if let Some(config) = rate_limit {
        let result = state
            .rate_limiter
            .check(&route_key, remote.ip(), &config)
            .await;
        if let RateLimitResult::Denied { retry_after_secs } = result {
            tally.intercept(Intercepted::RateLimit);
            return Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header("retry-after", retry_after_secs.to_string())
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::TOO_MANY_REQUESTS.into_response());
        }
    }

    // WebSocket upgrade: check if route allows it
    if is_ws && !route_allows_ws {
        return StatusCode::BAD_REQUEST.into_response();
    }

    // WebSocket: delegate to the upgrade handler (no body buffering). The
    // connection permit and drain guard move into the splice task so they're
    // released when the WebSocket actually closes, not at the 101 (ING2/ING4).
    // WebSocket has no failover: it is a stateful splice to one backend.
    if let Some(capture) = ws_capture {
        let Some((_id, backend)) = capture.candidates.first() else {
            return no_backend(state, scope, &route_key).await;
        };
        let boxed_guard: Option<Box<dyn std::any::Any + Send>> = capture
            .guard
            .map(|g| Box::new(g) as Box<dyn std::any::Any + Send>);
        return super::websocket::handle_websocket_upgrade(
            req,
            *backend,
            &view,
            permit,
            boxed_guard,
            capture.terminate,
        )
        .await;
    }

    // Buffer the first MiB of the body. A body that ends within it can be
    // replayed against a failover backend on a pure connection failure; a
    // longer one streams (#1215). The route's limit answers 413 (ING3), the
    // idle deadline 408, and the shared budget 503 (#2381).
    let (parts, body) = req.into_parts();
    let declared_length = parts
        .headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let request_body = match read_request_body(
        body,
        declared_length,
        body_limit,
        listener.request_body_idle,
        &state.request_body_budget,
        &state.unread_body_drains,
    )
    .await
    {
        Ok(request_body) => request_body,
        Err(BodyRefusal { status, unread }) => {
            // A client waiting for `100 Continue` hasn't sent its body, and
            // reading would ask it to (#2961).
            let expects_continue = parts
                .headers
                .get(axum::http::header::EXPECT)
                .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"100-continue"));
            if let Some(unread) = unread
                && !expects_continue
            {
                discard_unread_body(
                    unread,
                    listener.request_body_idle,
                    &state.unread_body_drains,
                );
            }
            return status.into_response();
        }
    };
    // Held until the proxy answers: it carries the whole body's budget share.
    let (upstream_body, progress, _whole_body) = match request_body {
        RequestBody::Whole { bytes, _budget } => (UpstreamBody::Whole(bytes), None, Some(_budget)),
        RequestBody::Streaming(streaming) => {
            let progress = Arc::clone(&streaming.progress);
            (
                UpstreamBody::Streaming(Arc::new(tokio::sync::Mutex::new(Some(streaming)))),
                Some(progress),
                None,
            )
        }
    };
    let activity = progress.as_ref().map(|progress| &progress.activity);
    // The status a refused streamed body earns, in place of a 502.
    let refusal = || {
        progress
            .as_ref()
            .and_then(|progress| progress.refusal.get().copied())
    };

    // Now pick and capture the backends, under the read lock again: the
    // table may have changed while the body arrived.
    let Capture {
        candidates,
        guard: mut drain_guard,
        mut terminate,
    } = {
        let table = state.routing_table.read().await;
        let Some(route) = table.lookup(&host, &path) else {
            return route_miss_response(table.miss());
        };
        match capture_backends(state, route, MAX_UPSTREAM_ATTEMPTS, scope, false).await {
            Some(capture) => capture,
            None => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    };
    if candidates.is_empty() {
        return no_backend(state, scope, &route_key).await;
    }

    // Preserve a client-supplied request id, or mint one. A backend and its
    // logs can then correlate the request across the proxy hop.
    let request_id = parts
        .headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(generate_request_id);

    // Collect the end-to-end request headers once so each attempt replays them.
    // Skip `host` (set from `view` with the forwarding headers), the hop-by-hop set (RFC 7230
    // §6.1) plus anything the client named in its own `Connection` header, the
    // client's own `X-Forwarded-*` and `X-Real-IP` (we set those from our own
    // view so a backend can't be lied to), and `X-Request-ID` (set explicitly
    // to the preserved-or-minted value).
    let conn_tokens = connection_tokens(&parts.headers);
    let mut forward_headers: Vec<(axum::http::HeaderName, axum::http::HeaderValue)> = Vec::new();
    for (name, value) in &parts.headers {
        let n = name.as_str();
        if name == "host"
            || is_hop_by_hop(n)
            || conn_tokens.contains(n)
            || is_forwarded_header(n)
            || n.eq_ignore_ascii_case("x-real-ip")
            || n.eq_ignore_ascii_case("x-request-id")
            || name == axum::http::header::CONTENT_LENGTH
        {
            continue;
        }
        if name == axum::http::header::COOKIE {
            let kept = value.to_str().ok().and_then(without_session_cookie);
            if let Some(Ok(kept)) = kept.map(|kept| axum::http::HeaderValue::from_str(&kept)) {
                forward_headers.push((name.clone(), kept));
            }
            continue;
        }
        forward_headers.push((name.clone(), value.clone()));
    }
    let content_length = match &upstream_body {
        // The buffered body is the truth about its length, whatever framing
        // the client used.
        UpstreamBody::Whole(bytes) => (!bytes.is_empty()
            || parts
                .headers
                .contains_key(axum::http::header::CONTENT_LENGTH))
        .then_some(bytes.len() as u64),
        // A streamed body keeps the client's framing: its length if it sent
        // one (hyper has held the client to it), chunked if not.
        UpstreamBody::Streaming(_) => declared_length,
    };
    let upstream = UpstreamRequest {
        method: &parts.method,
        forward_headers: &forward_headers,
        view: &view,
        request_id: &request_id,
        body: &upstream_body,
        content_length,
    };

    tally.start_waiting();

    // Try the primary, then failover candidates — but only re-send on a *pure
    // connection failure*. A backend that answered (even with a 5xx) may have
    // side effects, so its request is never replayed against another instance;
    // a connection that never opened is always safe to retry (§ retry).
    for (idx, (cand_id, cand_addr)) in candidates.iter().enumerate() {
        // The primary was captured under the routing lock. A failover
        // candidate is captured as the request moves on to it, which also
        // releases the one before (#2469).
        if idx > 0
            && let Some(drains) = &state.drains
        {
            let Some((guard, tokens)) = capture_failover(drains, cand_id).await else {
                continue;
            };
            drain_guard = Some(guard);
            terminate = tokens;
        }
        let upstream_uri = match build_upstream_uri(cand_addr, &parts.uri) {
            Some(u) => u,
            None => continue,
        };

        let (upstream_req, body_sent) = upstream.build(&upstream_uri);
        let Some(upstream_req) = upstream_req else {
            continue;
        };
        let (upstream_req, mut exchange) = super::upstream::watch(upstream_req);
        let sent = tokio::select! {
            biased;
            _ = super::draining::wait_for_termination(&terminate) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            result = send_within_idle(&state.client, upstream_req, idle_timeout, activity) => result,
        };
        let Ok(mut sent) = sent else {
            return StatusCode::GATEWAY_TIMEOUT.into_response();
        };
        // A pooled keep-alive connection the backend had already closed fails
        // before any response arrives. Send it once more on a fresh
        // connection, but only when the backend can't have acted on it: the
        // method is idempotent, or the body never left the proxy (#322). A
        // streamed body can go again only if it never left (#1215).
        if let Err(e) = &sent
            && is_closed_connection(e)
            && upstream.body.can_resend(&parts.method, &body_sent)
        {
            let (retry_req, _) = upstream.build(&upstream_uri);
            let Some(retry_req) = retry_req else {
                break;
            };
            let (retry_req, retry_exchange) = super::upstream::watch(retry_req);
            exchange = retry_exchange;
            let retried = tokio::select! {
                biased;
                _ = super::draining::wait_for_termination(&terminate) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                result = send_within_idle(&state.fresh_client, retry_req, idle_timeout, activity) => result,
            };
            let Ok(retried) = retried else {
                return StatusCode::GATEWAY_TIMEOUT.into_response();
            };
            sent = retried;
        }
        match sent {
            Ok(resp) => {
                exchange.answered(&resp);
                let mut response = Response::builder().status(resp.status());

                // Copy end-to-end response headers only. Drop hop-by-hop headers
                // and the upstream framing headers (`Content-Length` /
                // `Transfer-Encoding`): the response body streams below, so hyper
                // re-frames it and copying the upstream length would mismatch.
                let conn_tokens = connection_tokens(resp.headers());
                for (name, value) in resp.headers() {
                    let n = name.as_str();
                    if is_hop_by_hop(n)
                        || n.eq_ignore_ascii_case("content-length")
                        || conn_tokens.contains(n)
                    {
                        continue;
                    }
                    response = response.header(name, value);
                }

                // Stream the backend's body instead of buffering it whole, so
                // SSE, gRPC and large downloads flow with backpressure and don't
                // pin the whole response in memory (ING3).
                //
                // The response owns its permit; a bounded upstream pump owns
                // the drain guard and observes cancellation even when the
                // client stops polling its body (ING2/DEP5/§5.5). Only this
                // backend's drain holds or cancels the stream (T1.7): it is
                // the only one captured.
                let stream = guarded_body_stream(
                    Body::new(resp.into_body()).into_data_stream(),
                    idle_timeout,
                    permit,
                    drain_guard,
                    terminate,
                    tally.app(),
                );
                return response
                    .body(Body::from_stream(stream))
                    .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response());
            }
            Err(e) => {
                // A streamed body the proxy refused part-way fails the
                // request; the client hears why, not a 502.
                if let Some(status) = refusal() {
                    return status.into_response();
                }
                // Retry only on a pure connection failure with a candidate
                // left, and a body still in hand. Anything else (timeout,
                // mid-body error) returns 502 unretried.
                if e.is_connect()
                    && idx + 1 < candidates.len()
                    && upstream.body.can_fail_over(&body_sent)
                {
                    continue;
                }
                break;
            }
        }
    }

    // Every attempt failed (or the failure wasn't safe to retry). Nothing
    // streams, so release the guards immediately.
    drop(drain_guard);
    drop(permit);
    StatusCode::BAD_GATEWAY.into_response()
}

/// Everything needed to send one client request upstream, so each attempt
/// (failover or retry) builds an identical copy.
struct UpstreamRequest<'a> {
    method: &'a axum::http::Method,
    forward_headers: &'a [(axum::http::HeaderName, axum::http::HeaderValue)],
    view: &'a ClientView,
    request_id: &'a str,
    body: &'a UpstreamBody,
    /// `Content-Length` to send, if any.
    content_length: Option<u64>,
}

/// A request body, as each upstream attempt sends it.
enum UpstreamBody {
    /// Held whole: every attempt sends its own copy.
    Whole(axum::body::Bytes),
    /// Streaming: the first attempt that starts reading it takes it, and no
    /// later attempt can send it again.
    Streaming(Arc<tokio::sync::Mutex<Option<StreamingBody>>>),
}

impl UpstreamBody {
    /// Whether a request that may have reached a closed pooled connection
    /// can go again: the backend can't have acted on it, and the proxy
    /// still has the body.
    fn can_resend(&self, method: &axum::http::Method, body_sent: &AtomicBool) -> bool {
        let sent = body_sent.load(Ordering::SeqCst);
        match self {
            UpstreamBody::Whole(bytes) => method.is_idempotent() || (!bytes.is_empty() && !sent),
            UpstreamBody::Streaming(_) => !sent,
        }
    }

    /// Whether a request whose connection never opened can go to another
    /// backend: always for a whole body, and for a streamed one only if it
    /// was never read.
    fn can_fail_over(&self, body_sent: &AtomicBool) -> bool {
        match self {
            UpstreamBody::Whole(_) => true,
            UpstreamBody::Streaming(_) => !body_sent.load(Ordering::SeqCst),
        }
    }
}

impl UpstreamRequest<'_> {
    /// Build one attempt against `uri`. The returned flag turns true once
    /// the HTTP client starts reading the body, which is the proxy's only
    /// evidence of whether the body may have reached the backend.
    fn build(&self, uri: &Uri) -> (Option<Request<Body>>, Arc<AtomicBool>) {
        let mut request = Request::builder()
            .method(self.method.clone())
            .uri(uri.clone());
        for (name, value) in self.forward_headers {
            request = request.header(name, value);
        }
        // The host the client asked for, not the backend's address: an
        // explicit `Host` stops the HTTP client deriving one from the URL
        // (#2404).
        if !self.view.host.is_empty() {
            request = request.header(axum::http::header::HOST, &self.view.host);
        }
        // The proxy's own view of the connection (ING5), plus X-Real-IP and
        // the request id. A client cannot influence these: we stripped any
        // it sent.
        for (name, value) in forwarded_headers(self.view) {
            request = request.header(name, value);
        }
        request = request.header("x-real-ip", self.view.address.ip().to_string());
        request = request.header("x-request-id", self.request_id);
        if let Some(length) = self.content_length {
            request = request.header(axum::http::header::CONTENT_LENGTH, length);
        }
        let body_sent = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&body_sent);
        // The header names and values were valid on the way in, so building
        // fails only on a URI the caller has already parsed.
        match self.body {
            UpstreamBody::Whole(bytes) if !bytes.is_empty() => {
                let body = bytes.clone();
                // `stream::once` runs the async block on the first poll, so the
                // flag records the moment the client begins writing the body.
                let stream = futures_util::stream::once(async move {
                    flag.store(true, Ordering::SeqCst);
                    Ok::<_, std::io::Error>(body)
                });
                (request.body(Body::from_stream(stream)).ok(), body_sent)
            }
            UpstreamBody::Whole(_) => (request.body(Body::empty()).ok(), body_sent),
            UpstreamBody::Streaming(slot) => {
                use futures_util::StreamExt;
                let slot = Arc::clone(slot);
                // The first poll takes the body out of the shared slot, so
                // only one attempt ever reads it; the flag says it's gone.
                let stream = futures_util::stream::once(async move {
                    flag.store(true, Ordering::SeqCst);
                    slot.lock().await.take()
                })
                .filter_map(std::future::ready)
                .flat_map(StreamingBody::into_stream);
                (request.body(Body::from_stream(stream)).ok(), body_sent)
            }
        }
    }
}

/// Whether an upstream error means the connection closed before the backend
/// sent a response head: EOF or a reset on a socket the pool handed out.
/// Connect failures and timeouts are handled elsewhere and don't count.
fn is_closed_connection(error: &super::upstream::UpstreamError) -> bool {
    if error.is_connect() {
        return false;
    }
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if let Some(hyper_error) = cause.downcast_ref::<hyper::Error>()
            && hyper_error.is_incomplete_message()
        {
            return true;
        }
        if let Some(io_error) = cause.downcast_ref::<std::io::Error>()
            && matches!(
                io_error.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof
            )
        {
            return true;
        }
        source = cause.source();
    }
    false
}

/// Wrap a byte stream so it owns the connection permit and drain guard.
///
/// The response holds the connection permit; its bounded upstream pump holds
/// the backend guard until completion, cancellation or response-body drop.
fn guarded_body_stream<S>(
    mut inner: S,
    idle: std::time::Duration,
    permit: OwnedSemaphorePermit,
    drain_guard: Option<DrainGuard>,
    terminate: Vec<CancellationToken>,
    app: Option<Arc<super::app_metrics::AppCounters>>,
) -> impl futures_util::Stream<Item = Result<axum::body::Bytes, std::io::Error>>
where
    S: futures_util::Stream<Item = Result<axum::body::Bytes, axum::Error>> + Unpin + Send + 'static,
{
    // A bounded pump can observe cancellation even when a slow client stops
    // polling its response body. Buffered bytes carry no backend reference.
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    // Once per response: a failed chunk doesn't end the loop, so a drain or
    // an idle timeout can find the same response again.
    let mut app = app;
    let mut cut_off = move || {
        if let Some(app) = app.take() {
            app.record_cut_off();
        }
    };
    let task = tokio::spawn(async move {
        use futures_util::StreamExt;
        let _guard = drain_guard;
        loop {
            let chunk = tokio::select! {
                biased;
                _ = super::draining::wait_for_termination(&terminate) => {
                    cut_off();
                    return Err(std::io::Error::new(std::io::ErrorKind::ConnectionAborted, "ingress drain cancelled the upstream response"));
                },
                _ = tx.closed() => break,
                chunk = tokio::time::timeout(idle, inner.next()) => chunk,
            };
            // A backend that sends nothing for the route's idle timeout is
            // cut off, and the client sees the stream fail (#1215).
            let Ok(chunk) = chunk else {
                cut_off();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "the upstream response went idle",
                ));
            };
            let Some(chunk) = chunk else {
                break;
            };
            if chunk.is_err() {
                cut_off();
            }
            tokio::select! {
                biased;
                _ = super::draining::wait_for_termination(&terminate) => {
                    cut_off();
                    return Err(std::io::Error::new(std::io::ErrorKind::ConnectionAborted, "ingress drain cancelled the upstream response"));
                },
                result = tx.send(chunk) => if result.is_err() { break; },
            }
        }
        Ok(())
    });
    let task = tokio_util::task::AbortOnDropHandle::new(task);
    futures_util::stream::unfold(Some((rx, permit, task)), |state| async move {
        let (mut rx, permit, mut task) = state?;
        if let Some(chunk) = rx.recv().await {
            return Some((
                chunk.map_err(std::io::Error::other),
                Some((rx, permit, task)),
            ));
        }
        // A closed queue only proves the pump ended. Preserve its result so
        // cancellation or a task failure cannot turn truncation into clean EOF.
        match (&mut task).await {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some((Err(error), None)),
            Err(error) => Some((Err(std::io::Error::other(error)), None)),
        }
    })
}

/// Build a 308 redirect from a plain-HTTP request to the same URL on HTTPS.
///
/// 308 (Permanent Redirect) preserves the method and body, unlike 301/302
/// which some clients rewrite to GET.
///
/// `host` is the `Host` the client sent. A port in it names the plain-HTTP
/// listener, so the redirect swaps it for `https_port` (left out when that
/// is 443). A `Host` with no port redirects with no port: behind a port
/// mapping, the client's 80 and 443 aren't the ports Bun binds (#2471).
pub(crate) fn redirect_to_https_port(host: &str, https_port: u16, uri: &Uri) -> Response {
    let authority = match split_port(host) {
        (name, Some(_)) if https_port != 443 => format!("{name}:{https_port}"),
        (name, _) => name.to_string(),
    };
    let location = format!("https://{authority}{}", origin_form(uri));
    Response::builder()
        .status(StatusCode::PERMANENT_REDIRECT)
        .header("location", location)
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::PERMANENT_REDIRECT.into_response())
}

/// [`redirect_to_https_port`] for an HTTPS listener on the default port 443.
/// The fuzz harness checks the redirect never leaves the routed host.
#[cfg(any(test, feature = "fuzzing"))]
pub(crate) fn redirect_to_https(host: &str, uri: &Uri) -> Response {
    redirect_to_https_port(host, 443, uri)
}

/// Split a `Host` value into its name and its port, if it names one.
///
/// A bracketed IPv6 literal keeps its brackets (`[::1]:8080` gives `[::1]`
/// and `8080`); a bare one has no port. Only a tail of digits is a port, the
/// same rule the routing lookup uses, so a host that routed here splits the
/// way the lookup read it.
fn split_port(host: &str) -> (&str, Option<&str>) {
    let digits = |port: &str| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
    if host.starts_with('[') {
        return match host.find(']') {
            Some(end) => match host[end + 1..].strip_prefix(':') {
                Some(port) if digits(port) => (&host[..=end], Some(port)),
                _ => (host, None),
            },
            None => (host, None),
        };
    }
    match host.rsplit_once(':') {
        Some((name, port)) if !name.contains(':') && digits(port) => (name, Some(port)),
        _ => (host, None),
    }
}

/// Whether a header name is one of the forwarding headers the proxy owns and
/// therefore must strip from client input (ING5).
pub(super) fn is_forwarded_header(name: &str) -> bool {
    [
        "x-forwarded-for",
        "x-forwarded-proto",
        "x-forwarded-host",
        "x-forwarded-port",
        "forwarded",
    ]
    .iter()
    .any(|owned| name.eq_ignore_ascii_case(owned))
}

/// A client's `Cookie` header without the dashboard's session cookie, or
/// `None` when nothing else is left in it.
///
/// A browser sends cookies by host, not by port, so a request to an app
/// served on the same host as a node's API carries the node's dashboard
/// session too. That cookie is the node's, not the app's: the proxy never
/// hands it to a backend.
pub(crate) fn without_session_cookie(value: &str) -> Option<String> {
    let kept: Vec<&str> = value
        .split(';')
        .map(str::trim)
        .filter(|pair| !pair.is_empty())
        .filter(|pair| {
            pair.split_once('=').map_or(*pair, |(name, _)| name.trim())
                != crate::sesame::session::SESSION_COOKIE
        })
        .collect();
    (!kept.is_empty()).then(|| kept.join("; "))
}

/// The `X-Forwarded-*` headers the proxy sets from its own view of the
/// connection. A client cannot influence these — we already stripped any it
/// sent — so a backend can trust them (ING5, #2404).
pub(super) fn forwarded_headers(view: &ClientView) -> Vec<(&'static str, String)> {
    let mut headers = vec![
        ("x-forwarded-for", view.address.ip().to_string()),
        (
            "x-forwarded-proto",
            if view.over_tls { "https" } else { "http" }.to_string(),
        ),
        ("x-forwarded-port", view.port.to_string()),
    ];
    if !view.host.is_empty() {
        headers.push(("x-forwarded-host", view.host.clone()));
    }
    headers
}

/// Hop-by-hop headers that apply to a single transport leg and must not be
/// forwarded through a proxy (RFC 7230 §6.1). Compared case-insensitively.
const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Whether a header name is hop-by-hop (case-insensitive).
pub(super) fn is_hop_by_hop(name: &str) -> bool {
    HOP_BY_HOP.iter().any(|h| name.eq_ignore_ascii_case(h))
}

/// The set of header names listed in a message's `Connection` header. Those
/// are themselves hop-by-hop for this leg and must also be dropped.
pub(super) fn connection_tokens(
    headers: &axum::http::HeaderMap,
) -> std::collections::HashSet<String> {
    let mut set = std::collections::HashSet::new();
    for value in headers.get_all(axum::http::header::CONNECTION) {
        if let Ok(v) = value.to_str() {
            for token in v.split(',') {
                let token = token.trim();
                if !token.is_empty() {
                    set.insert(token.to_ascii_lowercase());
                }
            }
        }
    }
    set
}

/// The request target's path and query, ready to follow an authority in a
/// URL: always starting with `/`.
///
/// A target without a path, such as the asterisk-form `*` of
/// `OPTIONS * HTTP/1.1`, becomes `/`. Written straight after an authority,
/// `*` would run on into the host or port.
fn origin_form(uri: &Uri) -> String {
    let path = uri.path();
    if !path.starts_with('/') {
        return "/".to_string();
    }
    match uri.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_string(),
    }
}

/// Build the upstream URI from the backend address and request URI.
pub(crate) fn build_upstream_uri(backend: &std::net::SocketAddr, request_uri: &Uri) -> Option<Uri> {
    format!("http://{backend}{}", origin_form(request_uri))
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #3213: a node that has just started, with none of the cluster's routes
    /// yet, answers an unknown host 503 with `Retry-After`, never 404: the
    /// app may well exist. Once its first view lands, a miss is a real 404.
    #[tokio::test]
    async fn an_unknown_host_answers_503_until_the_first_cluster_view_lands() {
        let routing_table = Arc::new(RwLock::new(RoutingTable::awaiting_cluster_view()));
        let shutdown = CancellationToken::new();
        let bound = bind_proxy(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                ..WrapperConfig::default()
            },
            Arc::clone(&routing_table),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let http_port = bound.http_addr.port();
        tokio::spawn(async move {
            bound.serve().await.ok();
        });
        let get = || async {
            reqwest::Client::new()
                .get(format!("http://127.0.0.1:{http_port}/"))
                .header("host", "web.test")
                .send()
                .await
                .unwrap()
        };

        let waiting = get().await;
        assert_eq!(waiting.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            waiting
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok()),
            Some(ROUTES_PENDING_RETRY_AFTER_SECS.to_string().as_str())
        );

        routing_table.write().await.replace(RoutingTable::new());
        assert_eq!(get().await.status(), reqwest::StatusCode::NOT_FOUND);
        shutdown.cancel();
    }

    /// #2109: a failover address may be IPv6, so the listeners answer on
    /// `[::]` as well as `0.0.0.0`, on the same ports.
    #[tokio::test]
    async fn the_listeners_answer_over_ipv6_on_the_same_ports() {
        if std::net::TcpListener::bind("[::1]:0").is_err() {
            eprintln!("skipping: this host has no IPv6 loopback");
            return;
        }
        let shutdown = CancellationToken::new();
        let bound = bind_proxy(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                ..WrapperConfig::default()
            },
            Arc::new(RwLock::new(RoutingTable::new())),
            shutdown.clone(),
        )
        .await
        .unwrap();
        assert!(bound.http_addr.is_ipv4());
        let (http_port, https_port) = (bound.http_addr.port(), bound.https_addr.port());
        tokio::spawn(async move {
            bound.serve().await.ok();
        });
        let answer = reqwest::Client::new()
            .get(format!("http://[::1]:{http_port}/"))
            .header("host", "nobody.test")
            .send()
            .await
            .unwrap();
        assert!(answer.status().is_client_error(), "{}", answer.status());
        tokio::net::TcpStream::connect(("::1", https_port))
            .await
            .unwrap();
        shutdown.cancel();
    }

    /// #2109: the handover's drain reaches the ingress listeners: a client's
    /// kept-alive connection closes, so its next request opens a new one,
    /// which reaches the address's next holder.
    #[tokio::test]
    async fn draining_closes_the_ingress_kept_alive_connections() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let shutdown = CancellationToken::new();
        let bound = bind_proxy(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                ..WrapperConfig::default()
            },
            Arc::new(RwLock::new(RoutingTable::new())),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let drain = bound.connection_drain();
        let http_port = bound.http_addr.port();
        tokio::spawn(async move {
            bound.serve().await.ok();
        });
        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", http_port))
            .await
            .unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nhost: nobody.test\r\n\r\n")
            .await
            .unwrap();
        let mut answer = vec![0u8; 4096];
        let read = client.read(&mut answer).await.unwrap();
        assert!(read > 0);
        let mut byte = [0u8; 1];
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(200),
                client.read(&mut byte)
            )
            .await
            .is_err(),
            "closed before draining started"
        );
        drain.start("127.0.0.1".parse().unwrap());
        let mut rest = Vec::new();
        let closed = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.read_to_end(&mut rest),
        )
        .await
        .expect("still open while draining");
        assert!(closed.is_ok());
        shutdown.cancel();
    }

    #[test]
    fn build_upstream_uri_with_path() {
        let addr: std::net::SocketAddr = "10.0.2.2:30001".parse().unwrap();
        let req_uri: Uri = "/api/v1/users?page=2".parse().unwrap();
        let upstream = build_upstream_uri(&addr, &req_uri).unwrap();
        assert_eq!(
            upstream.to_string(),
            "http://10.0.2.2:30001/api/v1/users?page=2"
        );
    }

    #[test]
    fn build_upstream_uri_root_path() {
        let addr: std::net::SocketAddr = "10.0.2.2:30001".parse().unwrap();
        let req_uri: Uri = "/".parse().unwrap();
        let upstream = build_upstream_uri(&addr, &req_uri).unwrap();
        assert_eq!(upstream.to_string(), "http://10.0.2.2:30001/");
    }

    #[test]
    fn build_upstream_uri_sends_an_asterisk_form_target_to_the_root() {
        let addr: std::net::SocketAddr = "10.0.2.2:30001".parse().unwrap();
        let req_uri: Uri = "*".parse().unwrap();
        let upstream = build_upstream_uri(&addr, &req_uri).unwrap();
        assert_eq!(upstream.to_string(), "http://10.0.2.2:30001/");
    }

    #[test]
    fn the_dashboard_session_cookie_is_taken_out_and_the_rest_kept() {
        assert_eq!(
            without_session_cookie("theme=dark; rb_session=abc; lang=en").as_deref(),
            Some("theme=dark; lang=en")
        );
        assert_eq!(without_session_cookie("rb_session=abc"), None);
        assert_eq!(without_session_cookie(" rb_session = abc ;"), None);
        assert_eq!(
            without_session_cookie("rb_session_other=1").as_deref(),
            Some("rb_session_other=1")
        );
    }

    #[test]
    fn hop_by_hop_headers_recognised_case_insensitively() {
        assert!(is_hop_by_hop("connection"));
        assert!(is_hop_by_hop("Transfer-Encoding"));
        assert!(is_hop_by_hop("UPGRADE"));
        assert!(!is_hop_by_hop("content-type"));
        assert!(!is_hop_by_hop("x-forwarded-for"));
    }

    #[test]
    fn connection_tokens_are_collected_lowercased() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONNECTION,
            "keep-alive, X-Custom".parse().unwrap(),
        );
        let tokens = connection_tokens(&headers);
        assert!(tokens.contains("keep-alive"));
        assert!(tokens.contains("x-custom"));
        assert!(!tokens.contains("content-type"));
    }

    #[test]
    fn forwarded_headers_reflect_the_proxy_view() {
        let mut view = ClientView {
            address: "203.0.113.7:54321".parse().unwrap(),
            over_tls: true,
            host: "app.example:8443".to_string(),
            port: 8443,
        };
        let headers = forwarded_headers(&view);
        assert!(headers.contains(&("x-forwarded-for", "203.0.113.7".to_string())));
        assert!(headers.contains(&("x-forwarded-proto", "https".to_string())));
        assert!(headers.contains(&("x-forwarded-host", "app.example:8443".to_string())));
        assert!(headers.contains(&("x-forwarded-port", "8443".to_string())));

        view.over_tls = false;
        let plain = forwarded_headers(&view);
        assert!(plain.contains(&("x-forwarded-proto", "http".to_string())));
    }

    #[test]
    fn client_forwarded_headers_are_recognised_for_stripping() {
        assert!(is_forwarded_header("X-Forwarded-For"));
        assert!(is_forwarded_header("x-forwarded-proto"));
        assert!(is_forwarded_header("Forwarded"));
        assert!(is_forwarded_header("X-Forwarded-Host"));
        assert!(is_forwarded_header("x-forwarded-port"));
        assert!(!is_forwarded_header("x-real-ip"));
        assert!(!is_forwarded_header("content-type"));
    }

    fn http2_request(uri: &str, host: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder()
            .version(axum::http::Version::HTTP_2)
            .uri(uri);
        if let Some(host) = host {
            builder = builder.header(axum::http::header::HOST, host);
        }
        builder.body(Body::empty()).unwrap()
    }

    #[test]
    fn an_http2_ip_authority_routes_by_the_host_header() {
        for uri in [
            "https://10.0.0.7/",
            "https://10.0.0.7:8443/",
            "https://[fd00::7]/",
            "https://[fd00::7]:8443/",
        ] {
            let request = http2_request(uri, Some("app.example"));
            assert_eq!(request_host(&request), Ok("app.example".into()), "{uri}");
        }
        // With no Host header, the IP literal is all there is.
        let request = http2_request("https://10.0.0.7:8443/", None);
        assert_eq!(request_host(&request), Ok("10.0.0.7".into()));
    }

    #[test]
    fn an_http2_hostname_authority_wins_and_a_disagreeing_host_is_refused() {
        let request = http2_request("https://app.example/", None);
        assert_eq!(request_host(&request), Ok("app.example".into()));
        let request = http2_request("https://app.example:8443/", Some("APP.example:8443"));
        assert_eq!(request_host(&request), Ok("app.example".into()));
        let request = http2_request("https://app.example/", Some("other.example"));
        assert_eq!(request_host(&request), Err(StatusCode::BAD_REQUEST));
    }

    #[test]
    fn an_http2_host_and_authority_agree_when_a_missing_port_is_the_default() {
        let agrees = |uri: &str, host: &str| request_host(&http2_request(uri, Some(host))).is_ok();
        assert!(agrees("https://a.test:443/", "a.test"));
        assert!(agrees("https://a.test/", "a.test:443"));
        assert!(agrees("http://a.test:80/", "a.test"));
        assert!(!agrees("https://a.test:8443/", "a.test:9443"));
        assert!(!agrees("https://a.test:8443/", "a.test"));
        assert!(!agrees("http://a.test/", "a.test:443"));
    }

    #[test]
    fn redirect_to_https_preserves_path() {
        let uri: Uri = "/dashboard?tab=1".parse().unwrap();
        let resp = redirect_to_https_port("myapp.com", 443, &uri);
        assert_eq!(resp.status(), StatusCode::PERMANENT_REDIRECT);
        let location = resp.headers().get("location").unwrap().to_str().unwrap();
        assert_eq!(location, "https://myapp.com/dashboard?tab=1");
    }

    fn redirect_location(host: &str, https_port: u16, uri: &str) -> String {
        let resp = redirect_to_https_port(host, https_port, &uri.parse().unwrap());
        assert_eq!(resp.status(), StatusCode::PERMANENT_REDIRECT);
        resp.headers()["location"].to_str().unwrap().to_string()
    }

    /// #2471: a `Host` that names the plain-HTTP port is sent to the HTTPS
    /// port, not back to the plain one, where the TLS handshake would fail.
    #[test]
    fn redirect_to_https_replaces_the_plain_port_with_the_https_port() {
        assert_eq!(
            redirect_location("app.example:8080", 8443, "/login?next=1"),
            "https://app.example:8443/login?next=1"
        );
    }

    #[test]
    fn redirect_to_https_omits_the_default_https_port() {
        assert_eq!(
            redirect_location("app.example:80", 443, "/"),
            "https://app.example/"
        );
    }

    #[test]
    fn redirect_to_https_keeps_a_bracketed_ipv6_host() {
        assert_eq!(
            redirect_location("[2001:db8::1]:8080", 8443, "/"),
            "https://[2001:db8::1]:8443/"
        );
    }

    /// A `Host` with no port redirects with no port: behind a port mapping
    /// the client's 443 isn't the port Bun binds.
    #[test]
    fn redirect_to_https_adds_no_port_to_a_host_that_named_none() {
        assert_eq!(
            redirect_location("app.example", 8443, "/"),
            "https://app.example/"
        );
    }

    /// `OPTIONS * HTTP/1.1` carries the asterisk-form request target, which
    /// has no path to repeat: the redirect goes to the host's root, so the
    /// `*` can't run on into the redirect's host.
    #[test]
    fn redirect_to_https_sends_an_asterisk_form_target_to_the_root() {
        let uri: Uri = "*".parse().unwrap();
        let resp = redirect_to_https_port("tls.example", 443, &uri);
        let location = resp.headers().get("location").unwrap().to_str().unwrap();
        assert_eq!(location, "https://tls.example/");
    }

    /// Z6.7: once a cluster node's view lease lapses, the leader may discharge
    /// it and let other nodes reuse the remote addresses its routes still
    /// name. Wrapper keeps serving from this node's own backends, whose
    /// addresses only this node can reuse, and refuses a route with none.
    #[tokio::test]
    async fn a_lapsed_view_lease_serves_only_local_backends() {
        use crate::onion::types::BackendInstance;
        use std::net::Ipv4Addr;

        // Each backend answers one request per connection and says so. It
        // reads the request head before answering, so closing never resets a
        // request still in flight, and `Connection: close` stops the proxy
        // pooling a socket the backend is about to drop. Without it the proxy
        // could reuse that socket for the next request before it noticed the
        // close, and the request came back as a 502 (#285).
        async fn answering(body: &'static str) -> u16 {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                while let Ok((mut sock, _)) = listener.accept().await {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(response.as_bytes()).await;
                }
            });
            port
        }
        let (here, there) = (answering("local").await, answering("remote").await);
        let backend = |instance_id: &str, host_port, local| BackendInstance {
            instance_id: instance_id.to_string(),
            node_ip: Ipv4Addr::LOCALHOST,
            host_port,
            healthy: true,
            local,
        };
        let mut service_map = crate::onion::service_map::ServiceMap::new();
        let mut ingress = std::collections::HashMap::new();
        for (app, backends) in [
            (
                "web",
                vec![
                    backend("default__web-0", here, true),
                    backend("node-2:10.0.0.2:30001", there, false),
                ],
            ),
            ("api", vec![backend("node-2:10.0.0.2:30002", there, false)]),
        ] {
            service_map.register_app(app, "default", 80, None).unwrap();
            for backend in backends {
                service_map
                    .add_backend(
                        &crate::onion::service_id::ServiceId::new("default", app),
                        backend,
                    )
                    .unwrap();
            }
            ingress.insert(
                ("default".to_string(), app.to_string()),
                crate::config::app::IngressSpec {
                    host: format!("{app}.test"),
                    path: None,
                    tls: None,
                    websocket: None,
                    rate_limit_rps: None,
                    rate_limit_burst: None,
                    idle_timeout: None,
                    max_request_body: None,
                },
            );
        }
        let mut table = RoutingTable::new();
        table.rebuild(&service_map, &ingress).unwrap();
        let lease = Arc::new(crate::onion::lease::ViewLease::default());
        lease.enforce();
        lease.renew(crate::onion::lease::boot_clock_ns());
        let shutdown = CancellationToken::new();
        let bound = bind_proxy_with_tls(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                ..WrapperConfig::default()
            },
            Arc::new(RwLock::new(table)),
            None,
            None,
            Some(lease.clone()),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let url = format!("http://127.0.0.1:{}/", bound.http_addr.port());
        tokio::spawn(async move {
            bound.serve().await.ok();
        });
        let client = reqwest::Client::new();
        let get = |host: &'static str| {
            let request = client.get(&url).header("host", host);
            async move {
                let response = request.send().await.unwrap();
                (response.status(), response.text().await.unwrap())
            }
        };
        let mut answers = std::collections::BTreeSet::new();
        for _ in 0..4 {
            answers.insert(get("web.test").await.1);
        }
        assert_eq!(answers.len(), 2, "a current lease spreads across nodes");
        assert_eq!(get("api.test").await.0, StatusCode::OK);

        lease.expire();
        for _ in 0..4 {
            assert_eq!(get("web.test").await, (StatusCode::OK, "local".to_string()));
        }
        assert_eq!(get("api.test").await.0, StatusCode::SERVICE_UNAVAILABLE);

        lease.renew(crate::onion::lease::boot_clock_ns());
        assert_eq!(get("api.test").await.0, StatusCode::OK);
        shutdown.cancel();
    }

    /// ING5: a client that supplies its own `X-Forwarded-For`/`-Proto` has
    /// them replaced with the proxy's view, so a backend can't be lied to.
    /// A backend echoes the headers it received; the proxy must show the real
    /// client IP and the scheme it terminated, not the client's claims. The
    /// dashboard's session cookie, which a browser sends to every port on
    /// the host, is taken out too.
    #[tokio::test]
    async fn proxy_replaces_client_forwarded_headers() {
        use crate::onion::types::BackendInstance;
        use std::net::Ipv4Addr;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Backend echoes the request headers it saw back in the body.
        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = backend.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let body = head.clone();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let mut service_map = crate::onion::service_map::ServiceMap::new();
        service_map
            .register_app("web", "default", 80, None)
            .unwrap();
        service_map
            .add_backend(
                &crate::onion::service_id::ServiceId::new("default", "web"),
                BackendInstance {
                    instance_id: "default__web-0".to_string(),
                    node_ip: Ipv4Addr::LOCALHOST,
                    host_port: backend_port,
                    healthy: true,
                    local: false,
                },
            )
            .unwrap();
        let mut ingress = std::collections::HashMap::new();
        ingress.insert(
            ("default".to_string(), "web".to_string()),
            crate::config::app::IngressSpec {
                host: "web.test".to_string(),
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
        table.rebuild(&service_map, &ingress).unwrap();
        let routing_table = Arc::new(RwLock::new(table));

        let shutdown = CancellationToken::new();
        let bound = bind_proxy(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                ..WrapperConfig::default()
            },
            routing_table,
            shutdown.clone(),
        )
        .await
        .unwrap();
        let http_port = bound.http_addr.port();
        tokio::spawn(async move {
            bound.serve().await.ok();
        });

        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{http_port}/");
        let resp = client
            .get(&url)
            .header("host", "web.test")
            .header("x-forwarded-for", "1.2.3.4")
            .header("x-forwarded-proto", "https")
            .header("cookie", "rb_session=nodesecret0; theme=dark")
            .send()
            .await
            .unwrap();
        let echoed = resp.text().await.unwrap().to_lowercase();

        // The node's dashboard session never reaches an app; its own
        // cookies do.
        assert!(!echoed.contains("nodesecret0"), "{echoed}");
        assert!(echoed.contains("cookie: theme=dark"), "{echoed}");

        // The client's lie is gone; the proxy's real view is present.
        assert!(
            !echoed.contains("1.2.3.4"),
            "client-supplied x-forwarded-for leaked to the backend: {echoed}"
        );
        assert!(
            echoed.contains("x-forwarded-for: 127.0.0.1"),
            "proxy did not set x-forwarded-for to the real client: {echoed}"
        );
        assert!(
            echoed.contains("x-forwarded-proto: http"),
            "proxy did not set x-forwarded-proto to the terminated scheme: {echoed}"
        );

        shutdown.cancel();
    }

    /// #2404: the backend sees the `Host` the client asked for, not its own
    /// address, and the forwarding headers name that host and the listener's
    /// port. A client's own `X-Forwarded-Host` and `X-Forwarded-Port` never
    /// reach it: an app that builds links from them would otherwise send
    /// users wherever the client said.
    #[tokio::test]
    async fn backend_receives_the_clients_host_and_never_its_forwarded_host() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = backend.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                    head.len(),
                    head
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let shutdown = CancellationToken::new();
        let bound = bind_proxy(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                ..WrapperConfig::default()
            },
            web_test_table(&[("default__web-0", backend_port)]),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let http_port = bound.http_addr.port();
        tokio::spawn(async move {
            bound.serve().await.ok();
        });

        let echoed = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{http_port}/"))
            .header("host", "web.test")
            .header("x-forwarded-host", "evil.example")
            .header("x-forwarded-port", "1")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .to_lowercase();

        assert!(echoed.contains("\r\nhost: web.test\r\n"), "{echoed}");
        assert!(!echoed.contains("evil.example"), "{echoed}");
        assert!(
            echoed.contains("x-forwarded-host: web.test\r\n"),
            "{echoed}"
        );
        assert!(
            echoed.contains(&format!("x-forwarded-port: {http_port}\r\n")),
            "{echoed}"
        );
        assert_eq!(echoed.matches("x-forwarded-port:").count(), 1, "{echoed}");

        shutdown.cancel();
    }

    /// Every forwarded request carries `X-Real-IP` (the real client IP) and an
    /// `X-Request-ID`. A client-supplied request id is preserved; otherwise the
    /// proxy mints one. A client-supplied `X-Real-IP` is replaced, not trusted.
    #[tokio::test]
    async fn proxy_sets_real_ip_and_request_id() {
        use crate::onion::types::BackendInstance;
        use std::net::Ipv4Addr;

        // Backend echoes the request head back in the body so the test can
        // inspect the headers the proxy forwarded.
        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();
        let echo = axum::Router::new().route(
            "/",
            axum::routing::get(|headers: axum::http::HeaderMap| async move {
                headers
                    .iter()
                    .map(|(name, value)| format!("{name}: {}\r\n", value.to_str().unwrap()))
                    .collect::<String>()
            }),
        );
        let backend_task = tokio::spawn(async move { axum::serve(backend, echo).await.unwrap() });

        let mut service_map = crate::onion::service_map::ServiceMap::new();
        service_map
            .register_app("web", "default", 80, None)
            .unwrap();
        service_map
            .add_backend(
                &crate::onion::service_id::ServiceId::new("default", "web"),
                BackendInstance {
                    instance_id: "default__web-0".to_string(),
                    node_ip: Ipv4Addr::LOCALHOST,
                    host_port: backend_port,
                    healthy: true,
                    local: false,
                },
            )
            .unwrap();
        let mut ingress = std::collections::HashMap::new();
        ingress.insert(
            ("default".to_string(), "web".to_string()),
            crate::config::app::IngressSpec {
                host: "web.test".to_string(),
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
        table.rebuild(&service_map, &ingress).unwrap();
        let routing_table = Arc::new(RwLock::new(table));

        let shutdown = CancellationToken::new();
        let bound = bind_proxy(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                ..WrapperConfig::default()
            },
            routing_table,
            shutdown.clone(),
        )
        .await
        .unwrap();
        let http_port = bound.http_addr.port();
        let proxy_task = tokio::spawn(async move {
            bound.serve().await.unwrap();
        });

        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{http_port}/");

        // No client request id, and a spoofed X-Real-IP the proxy must replace.
        let echoed = client
            .get(&url)
            .header("host", "web.test")
            .header("x-real-ip", "9.9.9.9")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .to_lowercase();
        assert!(
            echoed.contains("x-real-ip: 127.0.0.1"),
            "proxy did not set x-real-ip to the real client: {echoed}"
        );
        assert!(
            !echoed.contains("9.9.9.9"),
            "client-supplied x-real-ip leaked to the backend: {echoed}"
        );
        assert!(
            echoed.contains("x-request-id:"),
            "proxy did not add an x-request-id: {echoed}"
        );
        // Exactly one x-real-ip line — the client's was replaced, not appended.
        assert_eq!(echoed.matches("x-real-ip:").count(), 1);

        // A client-supplied request id is preserved verbatim.
        let echoed = client
            .get(&url)
            .header("host", "web.test")
            .header("x-request-id", "client-supplied-id-123")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .to_lowercase();
        assert!(
            echoed.contains("x-request-id: client-supplied-id-123"),
            "proxy did not preserve the client's request id: {echoed}"
        );
        assert_eq!(echoed.matches("x-request-id:").count(), 1);

        shutdown.cancel();
        proxy_task.await.unwrap();
        backend_task.abort();
        let _ = backend_task.await;
    }

    /// §5.5: a new request routed to a backend whose drain has expired gets a
    /// 503 — the proxy refuses to pile fresh load onto a container about to be
    /// killed. (Within the drain window it would still be served; here the
    /// deadline has already passed.)
    #[tokio::test]
    async fn new_request_to_terminating_backend_gets_503() {
        use crate::onion::types::BackendInstance;
        use crate::wrapper::draining::{DrainCommand, DrainTracker, SharedDrains};
        use std::net::Ipv4Addr;
        use std::time::Duration;

        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();

        let mut service_map = crate::onion::service_map::ServiceMap::new();
        service_map
            .register_app("web", "default", 80, None)
            .unwrap();
        service_map
            .add_backend(
                &crate::onion::service_id::ServiceId::new("default", "web"),
                BackendInstance {
                    instance_id: "default__web-0".to_string(),
                    node_ip: Ipv4Addr::LOCALHOST,
                    host_port: backend_port,
                    healthy: true,
                    local: false,
                },
            )
            .unwrap();
        let mut ingress = std::collections::HashMap::new();
        ingress.insert(
            ("default".to_string(), "web".to_string()),
            crate::config::app::IngressSpec {
                host: "web.test".to_string(),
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
        table.rebuild(&service_map, &ingress).unwrap();
        let routing_table = Arc::new(RwLock::new(table));

        let drains = SharedDrains::new(DrainTracker::new(tokio::sync::mpsc::channel(8).0));
        let shutdown = CancellationToken::new();
        let bound = bind_proxy_with_drains(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                ..WrapperConfig::default()
            },
            routing_table,
            Some(drains.clone()),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let http_port = bound.http_addr.port();
        tokio::spawn(async move {
            bound.serve().await.ok();
        });

        // Start a drain with a zero timeout, so the backend is immediately past
        // its deadline (terminating) without the sweep having removed it yet.
        drains
            .start_drain(&DrainCommand {
                app_name: "web".to_string(),
                instance_id: "default__web-0".to_string(),
                timeout: Duration::from_millis(0),
            })
            .await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(drains.is_terminating("default__web-0").await);

        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{http_port}/");
        let resp = client
            .get(&url)
            .header("host", "web.test")
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status().as_u16(),
            503,
            "a new request to a terminating backend should be refused with 503"
        );

        shutdown.cancel();
    }

    /// § retry: a pure connection failure to the primary backend is retried
    /// against a healthy failover backend, so the client still gets a 200.
    #[tokio::test]
    async fn connection_failure_retries_another_backend() {
        use crate::onion::types::BackendInstance;
        use std::net::Ipv4Addr;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // A dead port that refuses connects: port 1. One bound and dropped
        // can be handed to another process that answers (#1844, #3030).
        let dead_port = crate::refused_address::refused_address().port();

        // A live backend that answers 200.
        let live = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_port = live.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = live.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                        .await;
                });
            }
        });

        let mut service_map = crate::onion::service_map::ServiceMap::new();
        service_map
            .register_app("web", "default", 80, None)
            .unwrap();
        // The dead backend is registered first, so it is candidate[0] (the
        // round-robin cursor starts at 0); the live one is the failover.
        service_map
            .add_backend(
                &crate::onion::service_id::ServiceId::new("default", "web"),
                BackendInstance {
                    instance_id: "default__web-dead".to_string(),
                    node_ip: Ipv4Addr::LOCALHOST,
                    host_port: dead_port,
                    healthy: true,
                    local: false,
                },
            )
            .unwrap();
        service_map
            .add_backend(
                &crate::onion::service_id::ServiceId::new("default", "web"),
                BackendInstance {
                    instance_id: "default__web-live".to_string(),
                    node_ip: Ipv4Addr::LOCALHOST,
                    host_port: live_port,
                    healthy: true,
                    local: false,
                },
            )
            .unwrap();
        let mut ingress = std::collections::HashMap::new();
        ingress.insert(
            ("default".to_string(), "web".to_string()),
            crate::config::app::IngressSpec {
                host: "web.test".to_string(),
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
        table.rebuild(&service_map, &ingress).unwrap();
        let routing_table = Arc::new(RwLock::new(table));

        let shutdown = CancellationToken::new();
        let bound = bind_proxy(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                ..WrapperConfig::default()
            },
            routing_table,
            shutdown.clone(),
        )
        .await
        .unwrap();
        let http_port = bound.http_addr.port();
        tokio::spawn(async move {
            bound.serve().await.ok();
        });

        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{http_port}/");
        // The first candidate refuses the connection; the proxy fails over to
        // the live backend and returns its 200.
        let resp = client
            .get(&url)
            .header("host", "web.test")
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status().as_u16(),
            200,
            "connection failure to the primary was not retried against the failover backend"
        );
        assert_eq!(resp.text().await.unwrap(), "ok");

        shutdown.cancel();
    }

    /// ING1: a route marked `tls = "cluster"` is not served over plain HTTP.
    /// A plain request to it gets a 308 redirect to HTTPS, not the backend's
    /// response.
    #[tokio::test]
    async fn tls_route_redirects_plain_http_to_https() {
        use crate::onion::types::BackendInstance;
        use std::net::Ipv4Addr;

        // Backend that should never be reached over plain HTTP for a TLS route.
        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();

        let mut service_map = crate::onion::service_map::ServiceMap::new();
        service_map
            .register_app("web", "default", 80, None)
            .unwrap();
        service_map
            .add_backend(
                &crate::onion::service_id::ServiceId::new("default", "web"),
                BackendInstance {
                    instance_id: "default__web-0".to_string(),
                    node_ip: Ipv4Addr::LOCALHOST,
                    host_port: backend_port,
                    healthy: true,
                    local: false,
                },
            )
            .unwrap();
        let mut ingress = std::collections::HashMap::new();
        ingress.insert(
            ("default".to_string(), "web".to_string()),
            crate::config::app::IngressSpec {
                host: "secure.test".to_string(),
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
        table.rebuild(&service_map, &ingress).unwrap();
        let routing_table = Arc::new(RwLock::new(table));

        let shutdown = CancellationToken::new();
        let bound = bind_proxy(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                ..WrapperConfig::default()
            },
            routing_table,
            shutdown.clone(),
        )
        .await
        .unwrap();
        let http_port = bound.http_addr.port();
        let https_port = bound.https_addr.port();
        tokio::spawn(async move {
            bound.serve().await.ok();
        });

        // Don't follow redirects: assert we get the 308, not the backend.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let url = format!("http://127.0.0.1:{http_port}/panel");
        let resp = client
            .get(&url)
            .header("host", "secure.test")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 308);
        let location = resp.headers().get("location").unwrap().to_str().unwrap();
        assert_eq!(location, "https://secure.test/panel");

        // A `Host` naming the plain port is sent to the HTTPS port (#2471).
        let resp = client
            .get(&url)
            .header("host", format!("secure.test:{http_port}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 308);
        let location = resp.headers().get("location").unwrap().to_str().unwrap();
        assert_eq!(location, format!("https://secure.test:{https_port}/panel"));

        // A challenge path with no token in council state is not a plaintext
        // escape hatch: it follows the same fail-closed redirect (#1667).
        let url =
            format!("http://127.0.0.1:{http_port}/.well-known/acme-challenge/not-a-responder");
        let resp = client
            .get(&url)
            .header("host", "secure.test")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 308);
        let location = resp.headers().get("location").unwrap().to_str().unwrap();
        assert_eq!(
            location,
            "https://secure.test/.well-known/acme-challenge/not-a-responder"
        );

        shutdown.cancel();
    }

    /// #1667: the plain listener answers an HTTP-01 challenge the leader
    /// committed, for its own host only, and the TLS listener never does.
    #[tokio::test]
    async fn the_plain_listener_answers_only_committed_acme_challenges() {
        use crate::wrapper::acme::state::{AcmeChallenge, CHALLENGE_PATH_PREFIX};
        use crate::wrapper::acme::{AcmeChange, AcmeSettings, AcmeState};

        const TOKEN: &str = "evaGxfADs6pSRb2LAv9IZf17Dt3juxGJ-PCt92wr-oA";
        let mut service_map = crate::onion::service_map::ServiceMap::new();
        service_map
            .register_app("web", "default", 80, None)
            .unwrap();
        let mut ingress = std::collections::HashMap::new();
        ingress.insert(
            ("default".to_string(), "web".to_string()),
            crate::config::app::IngressSpec {
                host: "shop.example.com".to_string(),
                path: None,
                tls: Some("acme".to_string()),
                websocket: None,
                rate_limit_rps: None,
                rate_limit_burst: None,
                idle_timeout: None,
                max_request_body: None,
            },
        );
        let mut table = RoutingTable::new();
        table.rebuild(&service_map, &ingress).unwrap();

        let mut acme = AcmeState::default();
        for change in [
            AcmeChange::Settings {
                settings: AcmeSettings {
                    directory: "https://127.0.0.1:14000/dir".to_string(),
                    contact: "ops@example.com".to_string(),
                    directory_roots_pem: None,
                },
                seed: true,
            },
            AcmeChange::AddChallenge {
                token: TOKEN.to_string(),
                challenge: AcmeChallenge {
                    host: "shop.example.com".to_string(),
                    key_authorization: format!("{TOKEN}.thumbprint"),
                    expires_at_unix: i64::MAX,
                },
            },
        ] {
            acme.apply(&change).unwrap();
        }
        let (acme_tx, acme_rx) = tokio::sync::watch::channel(Arc::new(AcmeState::default()));

        let shutdown = CancellationToken::new();
        let bound = bind_proxy_with_acme(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                ..WrapperConfig::default()
            },
            Arc::new(RwLock::new(table)),
            None,
            None,
            Some(crate::wrapper::acme::IngressAcme {
                updates: acme_rx,
                wrapping_key: None,
            }),
            None,
            shutdown.clone(),
        )
        .await
        .unwrap();
        let http_port = bound.http_addr.port();
        let https_port = bound.https_addr.port();
        tokio::spawn(async move {
            bound.serve().await.ok();
        });
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let challenge = format!("http://127.0.0.1:{http_port}{CHALLENGE_PATH_PREFIX}{TOKEN}");
        let get = |url: String, host: &'static str| {
            let client = client.clone();
            async move {
                let response = client.get(url).header("host", host).send().await.unwrap();
                (response.status().as_u16(), response.text().await.unwrap())
            }
        };

        // Not yet applied on this node: the TLS route redirects as always.
        assert_eq!(get(challenge.clone(), "shop.example.com").await.0, 308);

        acme_tx.send_replace(Arc::new(acme));
        let (status, body) = get(challenge.clone(), "shop.example.com").await;
        assert_eq!(status, 200);
        assert_eq!(body, format!("{TOKEN}.thumbprint"));
        assert_eq!(get(challenge.clone(), "shop.example.com:80").await.0, 200);

        // Another host, or an unknown token, gets normal routing.
        assert_eq!(get(challenge.clone(), "other.example.com").await.0, 404);
        let unknown = format!(
            "http://127.0.0.1:{http_port}{CHALLENGE_PATH_PREFIX}unknown-token-unknown-token"
        );
        assert_eq!(get(unknown, "shop.example.com").await.0, 308);

        // The TLS listener never answers a challenge.
        let tls_client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .resolve(
                "shop.example.com",
                SocketAddr::from(([127, 0, 0, 1], https_port)),
            )
            .build()
            .unwrap();
        let response = tls_client
            .get(format!(
                "https://shop.example.com:{https_port}{CHALLENGE_PATH_PREFIX}{TOKEN}"
            ))
            .send()
            .await
            .unwrap();
        assert_ne!(response.status().as_u16(), 200);

        shutdown.cancel();
    }

    /// ING3: a request body over the configured cap is rejected with 413
    /// rather than buffered.
    #[tokio::test]
    async fn oversized_request_body_is_rejected() {
        use crate::onion::types::BackendInstance;
        use std::net::Ipv4Addr;

        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();

        let mut service_map = crate::onion::service_map::ServiceMap::new();
        service_map
            .register_app("web", "default", 80, None)
            .unwrap();
        service_map
            .add_backend(
                &crate::onion::service_id::ServiceId::new("default", "web"),
                BackendInstance {
                    instance_id: "default__web-0".to_string(),
                    node_ip: Ipv4Addr::LOCALHOST,
                    host_port: backend_port,
                    healthy: true,
                    local: false,
                },
            )
            .unwrap();
        let mut ingress = std::collections::HashMap::new();
        ingress.insert(
            ("default".to_string(), "web".to_string()),
            crate::config::app::IngressSpec {
                host: "web.test".to_string(),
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
        table.rebuild(&service_map, &ingress).unwrap();
        let routing_table = Arc::new(RwLock::new(table));

        let shutdown = CancellationToken::new();
        let bound = bind_proxy(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                max_request_body_bytes: 1024,
                ..WrapperConfig::default()
            },
            routing_table,
            shutdown.clone(),
        )
        .await
        .unwrap();
        let http_port = bound.http_addr.port();
        tokio::spawn(async move {
            bound.serve().await.ok();
        });

        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{http_port}/");
        let big_body = vec![b'x'; 4096];
        let resp = client
            .post(&url)
            .header("host", "web.test")
            .body(big_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 413);

        shutdown.cancel();
    }

    /// A routing table for `web.test` over the given `(instance id, port)`
    /// loopback backends.
    fn web_test_table(backends: &[(&str, u16)]) -> Arc<RwLock<RoutingTable>> {
        use crate::onion::types::BackendInstance;
        let mut service_map = crate::onion::service_map::ServiceMap::new();
        service_map
            .register_app("web", "default", 80, None)
            .unwrap();
        for (id, port) in backends {
            service_map
                .add_backend(
                    &crate::onion::service_id::ServiceId::new("default", "web"),
                    BackendInstance {
                        instance_id: id.to_string(),
                        node_ip: std::net::Ipv4Addr::LOCALHOST,
                        host_port: *port,
                        healthy: true,
                        local: false,
                    },
                )
                .unwrap();
        }
        let mut ingress = std::collections::HashMap::new();
        ingress.insert(
            ("default".to_string(), "web".to_string()),
            crate::config::app::IngressSpec {
                host: "web.test".to_string(),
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
        table.rebuild(&service_map, &ingress).unwrap();
        Arc::new(RwLock::new(table))
    }

    /// Start a raw HTTP/1.1 upload that declares `declared` bytes, sends
    /// `sent` of them and then goes quiet.
    async fn stalled_upload(http_port: u16, declared: usize, sent: usize) -> tokio::net::TcpStream {
        use tokio::io::AsyncWriteExt;
        let mut sock = tokio::net::TcpStream::connect(("127.0.0.1", http_port))
            .await
            .unwrap();
        let head =
            format!("POST / HTTP/1.1\r\nHost: web.test\r\nContent-Length: {declared}\r\n\r\n");
        sock.write_all(head.as_bytes()).await.unwrap();
        sock.write_all(&vec![b'x'; sent]).await.unwrap();
        sock
    }

    /// Sweep `drains` until a drain finishes, for up to `bound`, and return
    /// what finished. A drain's release runs on a spawned task, so it can
    /// take a few sweeps, and a busy host more: a fixed count of 10 ms sweeps
    /// failed a correct drain when that task ran late (#2955).
    async fn completions_within(
        drains: &crate::wrapper::draining::SharedDrains,
        bound: std::time::Duration,
    ) -> Vec<String> {
        let started = tokio::time::Instant::now();
        loop {
            let completed = drains.check_completions().await;
            if !completed.is_empty() || started.elapsed() >= bound {
                return completed;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Poll until `condition` holds, for up to five seconds.
    async fn eventually(mut condition: impl FnMut() -> bool) -> bool {
        for _ in 0..250 {
            if condition() {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        condition()
    }

    /// A body that stays open until its sender is dropped.
    fn open_body() -> (
        tokio::sync::mpsc::Sender<Result<axum::body::Bytes, std::io::Error>>,
        axum::body::BodyDataStream,
    ) {
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let stream = tokio_stream::wrappers::ReceiverStream::new(receiver);
        (sender, Body::from_stream(stream).into_data_stream())
    }

    /// #2961: drains of unread bodies outlive their requests, so they count
    /// against a node-wide cap of their own. Past it, the body is dropped
    /// (and the client reset) instead, and every drain gives its slot back
    /// when it ends.
    #[tokio::test]
    async fn unread_body_drains_stop_at_the_cap_and_give_their_slots_back() {
        let drains = Arc::new(Semaphore::new(2));
        let idle = std::time::Duration::from_secs(30);
        let mut senders = Vec::new();
        let mut started = Vec::new();
        for _ in 0..3 {
            let (sender, body) = open_body();
            senders.push(sender);
            started.push(discard_unread_body(body, idle, &drains));
        }
        assert_eq!(started, [true, true, false]);
        assert_eq!(drains.available_permits(), 0);
        drop(senders);
        assert!(eventually(|| drains.available_permits() == 2).await);
    }

    /// #2381: a body that stops arriving is answered 408 once it has been
    /// quiet for the body deadline, and its request permit comes back.
    /// Before, nothing timed the body out and the request sat forever.
    #[tokio::test]
    async fn a_request_body_that_stops_arriving_is_timed_out() {
        use std::time::Duration;
        use tokio::io::AsyncReadExt;

        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();
        let shutdown = CancellationToken::new();
        let bound = bind_proxy(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                ..WrapperConfig::default()
            },
            web_test_table(&[("default__web-0", backend_port)]),
            shutdown.clone(),
        )
        .await
        .unwrap()
        .with_connection_timeouts(ConnectionTimeouts {
            request_body_idle: Duration::from_millis(300),
            ..ConnectionTimeouts::PRODUCTION
        });
        let http_port = bound.http_addr.port();
        let state = Arc::clone(&bound.state);
        let starting = state.connection_limit.available_permits();
        tokio::spawn(async move {
            bound.serve().await.ok();
        });

        let mut sock = stalled_upload(http_port, 100, 3).await;
        let mut buf = [0u8; 256];
        let n = tokio::time::timeout(Duration::from_secs(5), sock.read(&mut buf))
            .await
            .expect("a stalled request body was never timed out")
            .unwrap_or(0);
        let answer = String::from_utf8_lossy(&buf[..n]);
        assert!(
            n == 0 || answer.starts_with("HTTP/1.1 408"),
            "unexpected answer to a stalled body: {answer}"
        );
        assert!(
            eventually(|| state.connection_limit.available_permits() == starting).await,
            "the stalled request kept its permit"
        );

        shutdown.cancel();
    }

    /// #2381: bodies being buffered share one byte budget. Two stalled
    /// uploads that hold all of it leave a third answered 503 at once,
    /// instead of every client pinning its own full-size buffer.
    #[tokio::test]
    async fn buffered_request_bytes_are_bounded_across_requests() {
        use std::time::Duration;
        use tokio::io::AsyncReadExt;

        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();
        let shutdown = CancellationToken::new();
        let bound = bind_proxy(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                max_request_body_bytes: 1024,
                request_body_budget_bytes: 2048,
                ..WrapperConfig::default()
            },
            web_test_table(&[("default__web-0", backend_port)]),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let http_port = bound.http_addr.port();
        let state = Arc::clone(&bound.state);
        tokio::spawn(async move {
            bound.serve().await.ok();
        });

        let _first = stalled_upload(http_port, 1024, 1000).await;
        let _second = stalled_upload(http_port, 1024, 1000).await;
        assert!(
            eventually(|| state.request_body_budget.available_permits() == 0).await,
            "two stalled uploads never took the whole budget"
        );

        let mut third = stalled_upload(http_port, 1024, 1000).await;
        let mut buf = [0u8; 256];
        let n = tokio::time::timeout(Duration::from_secs(2), third.read(&mut buf))
            .await
            .expect("an upload past the budget was not refused at once")
            .unwrap();
        let answer = String::from_utf8_lossy(&buf[..n]);
        assert!(answer.starts_with("HTTP/1.1 503"), "{answer}");

        shutdown.cancel();
    }

    /// #2381: a slow upload holds no drain count. The backend is captured
    /// only once the body is in hand, so retiring it mid-upload completes
    /// the drain at once instead of waiting out its deadline.
    #[tokio::test]
    async fn a_stalled_upload_holds_no_drain_open() {
        use crate::wrapper::draining::{DrainCommand, DrainTracker, SharedDrains};
        use std::time::Duration;

        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();
        let drains = SharedDrains::new(DrainTracker::new(tokio::sync::mpsc::channel(8).0));
        let shutdown = CancellationToken::new();
        let bound = bind_proxy_with_drains(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                ..WrapperConfig::default()
            },
            web_test_table(&[("default__web-0", backend_port)]),
            Some(drains.clone()),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let http_port = bound.http_addr.port();
        let state = Arc::clone(&bound.state);
        let budget = state.request_body_budget.available_permits();
        tokio::spawn(async move {
            bound.serve().await.ok();
        });

        let _upload = stalled_upload(http_port, 100, 3).await;
        // The handler has reserved budget for the body, so it is reading it.
        assert!(
            eventually(|| state.request_body_budget.available_permits() < budget).await,
            "the upload never reached the body read"
        );
        drains
            .start_drain(&DrainCommand {
                app_name: "web".to_string(),
                instance_id: "default__web-0".to_string(),
                timeout: Duration::from_secs(30),
            })
            .await;
        // Held open, the drain would last its 30 s deadline (#2955).
        let completed = completions_within(&drains, Duration::from_secs(10)).await;
        assert_eq!(
            completed,
            vec!["default__web-0".to_string()],
            "a stalled upload held the backend's drain open"
        );

        shutdown.cancel();
    }

    #[tokio::test]
    async fn cancelling_a_partial_response_is_an_error_to_the_client() {
        use crate::wrapper::draining::{DrainCommand, DrainTracker, SharedDrains};
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = backend.local_addr().unwrap().port();
        let backend_task = tokio::spawn(async move {
            let (mut socket, _) = backend.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                socket.read_exact(&mut byte).await.unwrap();
                request.push(byte[0]);
                assert!(
                    request.len() < 8192,
                    "test request headers exceed the fixture limit"
                );
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial")
                .await
                .unwrap();
            // Keep the unfinished response alive until the proxy disconnects.
            let _ = socket.read(&mut request).await;
        });
        let id = "default__web-0";
        let mut services = crate::onion::service_map::ServiceMap::new();
        let service = crate::onion::service_id::ServiceId::new("default", "web");
        services.register(&service, 80, None).unwrap();
        services
            .add_backend(
                &service,
                crate::onion::types::BackendInstance {
                    instance_id: id.into(),
                    node_ip: std::net::Ipv4Addr::LOCALHOST,
                    host_port: port,
                    healthy: true,
                    local: false,
                },
            )
            .unwrap();
        let ingress = std::collections::HashMap::from([(
            ("default".into(), "web".into()),
            crate::config::app::IngressSpec {
                host: "web.test".into(),
                path: None,
                tls: None,
                websocket: None,
                rate_limit_rps: None,
                rate_limit_burst: None,
                idle_timeout: None,
                max_request_body: None,
            },
        )]);
        let mut table = RoutingTable::new();
        table.rebuild(&services, &ingress).unwrap();
        let drains = SharedDrains::new(DrainTracker::new(tokio::sync::mpsc::channel(8).0));
        let shutdown = CancellationToken::new();
        let bound = bind_proxy_with_drains(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                ..WrapperConfig::default()
            },
            Arc::new(RwLock::new(table)),
            Some(drains.clone()),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let address = bound.http_addr;
        let proxy_task = tokio::spawn(bound.serve());
        let mut response = reqwest::Client::new()
            .get(format!("http://{address}/"))
            .header("host", "web.test")
            .send()
            .await
            .unwrap();
        assert_eq!(response.chunk().await.unwrap().unwrap(), "partial");
        drains
            .start_drain(&DrainCommand {
                app_name: "web".into(),
                instance_id: id.into(),
                timeout: Duration::ZERO,
            })
            .await;
        tokio::time::timeout(Duration::from_secs(2), drains.wait_drained(id))
            .await
            .unwrap();
        let remaining = tokio::time::timeout(Duration::from_secs(2), response.bytes())
            .await
            .unwrap();
        shutdown.cancel();
        proxy_task.await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(2), backend_task)
            .await
            .unwrap()
            .unwrap();
        assert!(
            remaining.is_err(),
            "cancelled partial response was acknowledged as successful EOF: {remaining:?}"
        );
    }

    /// ING3: a large response streams through rather than being buffered
    /// whole. A backend sends more than the request cap; the proxy still
    /// delivers all of it, proving the response path isn't bounded by (or
    /// buffered to) that cap.
    #[tokio::test]
    async fn large_response_streams_through() {
        use crate::onion::types::BackendInstance;
        use std::net::Ipv4Addr;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let payload_len = 5 * 1024 * 1024; // 5 MiB, well over the 1 KiB request cap
        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = backend.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let header = format!("HTTP/1.1 200 OK\r\nContent-Length: {payload_len}\r\n\r\n");
                let _ = sock.write_all(header.as_bytes()).await;
                let chunk = vec![b'z'; 64 * 1024];
                let mut sent = 0;
                while sent < payload_len {
                    let take = (payload_len - sent).min(chunk.len());
                    if sock.write_all(&chunk[..take]).await.is_err() {
                        break;
                    }
                    sent += take;
                }
            }
        });

        let mut service_map = crate::onion::service_map::ServiceMap::new();
        service_map
            .register_app("web", "default", 80, None)
            .unwrap();
        service_map
            .add_backend(
                &crate::onion::service_id::ServiceId::new("default", "web"),
                BackendInstance {
                    instance_id: "default__web-0".to_string(),
                    node_ip: Ipv4Addr::LOCALHOST,
                    host_port: backend_port,
                    healthy: true,
                    local: false,
                },
            )
            .unwrap();
        let mut ingress = std::collections::HashMap::new();
        ingress.insert(
            ("default".to_string(), "web".to_string()),
            crate::config::app::IngressSpec {
                host: "web.test".to_string(),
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
        table.rebuild(&service_map, &ingress).unwrap();
        let routing_table = Arc::new(RwLock::new(table));

        let shutdown = CancellationToken::new();
        let bound = bind_proxy(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                max_request_body_bytes: 1024, // small request cap; response is unbounded
                ..WrapperConfig::default()
            },
            routing_table,
            shutdown.clone(),
        )
        .await
        .unwrap();
        let http_port = bound.http_addr.port();
        tokio::spawn(async move {
            bound.serve().await.ok();
        });

        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{http_port}/");
        let resp = client
            .get(&url)
            .header("host", "web.test")
            .send()
            .await
            .unwrap();
        let bytes = resp.bytes().await.unwrap();
        assert_eq!(
            bytes.len(),
            payload_len,
            "streamed response was truncated or capped by the request limit"
        );

        shutdown.cancel();
    }

    /// ING2: stalled TLS handshakes are bounded and reclaimed on the deadline.
    ///
    /// Two silent connections fill both handshake slots without sending a
    /// ClientHello. While they hold them, a real rustls client is refused,
    /// which proves the bound. Once the deadline passes the server closes the
    /// silent sockets, and the same client then completes a real handshake and
    /// gets an HTTP response, which proves the slots were reclaimed. Without
    /// the bound the first real request succeeds; without the deadline the
    /// silent sockets never close and the slots stay full.
    #[tokio::test]
    async fn stalled_tls_handshakes_are_bounded_and_reclaimed() {
        use std::time::Duration;
        use tokio::io::AsyncReadExt;

        // Long enough that the refused request below lands well inside it,
        // even on a loaded runner: at 2 s, a busy host's request came after
        // the deadline had reclaimed the slots (#2955).
        const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(5);

        let routing_table = Arc::new(RwLock::new(RoutingTable::new()));
        let shutdown = CancellationToken::new();
        let bound = bind_proxy(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                max_tls_handshakes: 2,
                tls_handshake_timeout: HANDSHAKE_DEADLINE,
                ..WrapperConfig::default()
            },
            routing_table,
            shutdown.clone(),
        )
        .await
        .unwrap();
        let https_port = bound.https_addr.port();
        tokio::spawn(async move {
            bound.serve().await.ok();
        });

        // The proxy serves a self-signed `localhost` certificate. The client
        // is built before the stalled sockets start the deadline's clock:
        // building a rustls client is slow under coverage (#2955).
        let client = crate::http_client::builder()
            .danger_accept_invalid_certs(true)
            .pool_max_idle_per_host(0)
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let url = format!("https://127.0.0.1:{https_port}/");

        // The listener accepts in arrival order, so these two take both slots
        // before the real client below connects.
        let mut stalled = Vec::new();
        for _ in 0..2 {
            stalled.push(
                tokio::net::TcpStream::connect(("127.0.0.1", https_port))
                    .await
                    .unwrap(),
            );
        }

        let refused = client.get(&url).header("host", "web.test").send().await;
        assert!(
            refused.is_err(),
            "a real handshake succeeded while both slots were held: the bound is missing"
        );
        // The refusal must come from the full slots, not from the deadline
        // having already reclaimed them.
        for sock in &stalled {
            let mut probe = [0u8; 1];
            assert!(
                matches!(sock.try_read(&mut probe), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
                "a stalled handshake was already closed when the real one was refused"
            );
        }

        // Past the deadline the server drops each silent socket: the read
        // ends with EOF or a reset rather than hanging.
        for mut sock in stalled {
            let mut buf = [0u8; 16];
            let closed = tokio::time::timeout(HANDSHAKE_DEADLINE * 5, sock.read(&mut buf)).await;
            assert!(
                matches!(closed, Ok(Ok(0)) | Ok(Err(_))),
                "a stalled handshake was never reclaimed: {closed:?}"
            );
        }

        // The reclaimed slots now admit a real handshake and request. An
        // empty routing table answers 404, which proves HTTP flowed over TLS.
        let response = client
            .get(&url)
            .header("host", "web.test")
            .send()
            .await
            .expect("a real handshake after the deadline must succeed");
        assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);

        shutdown.cancel();
    }

    /// #2383: one client can hold only its share of the TLS handshake slots.
    /// Past the share, its next silent socket is dropped at once instead of
    /// taking another slot for the whole handshake deadline, so the slots
    /// left over still serve everyone else.
    #[tokio::test]
    async fn one_source_cannot_hold_every_handshake_slot() {
        use std::time::Duration;
        use tokio::io::AsyncReadExt;

        let routing_table = Arc::new(RwLock::new(RoutingTable::new()));
        let shutdown = CancellationToken::new();
        let bound = bind_proxy(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                max_tls_handshakes: 4,
                max_tls_handshakes_per_source: 2,
                tls_handshake_timeout: Duration::from_secs(30),
                ..WrapperConfig::default()
            },
            routing_table,
            shutdown.clone(),
        )
        .await
        .unwrap();
        let https_port = bound.https_addr.port();
        tokio::spawn(async move {
            bound.serve().await.ok();
        });

        let mut silent = Vec::new();
        for _ in 0..4 {
            silent.push(
                tokio::net::TcpStream::connect(("127.0.0.1", https_port))
                    .await
                    .unwrap(),
            );
        }
        // The first two hold this source's share. The other two are dropped
        // at once, long before the 30 s handshake deadline.
        for mut sock in silent.drain(2..) {
            let mut buf = [0u8; 16];
            let closed = tokio::time::timeout(Duration::from_secs(5), sock.read(&mut buf)).await;
            assert!(
                matches!(closed, Ok(Ok(0)) | Ok(Err(_))),
                "a source past its share kept another handshake slot: {closed:?}"
            );
        }

        // Another source still gets a slot. macOS has no 127.0.0.2 unless
        // someone adds it, so this half runs where the address exists.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        if socket.bind("127.0.0.2:0".parse().unwrap()).is_err() {
            eprintln!("skipping the second-source handshake: 127.0.0.2 is not configured");
            shutdown.cancel();
            return;
        }
        drop(socket);
        let client = crate::http_client::builder()
            .danger_accept_invalid_certs(true)
            .local_address(std::net::IpAddr::from([127, 0, 0, 2]))
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        // An empty routing table answers 404, which proves the handshake
        // completed and HTTP flowed over it.
        let response = client
            .get(format!("https://127.0.0.1:{https_port}/"))
            .header("host", "web.test")
            .send()
            .await
            .expect("a second source was refused while the first held only its share");
        assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
        drop(silent);
        shutdown.cancel();
    }

    /// ING2: a WebSocket holds its connection permit through the live splice,
    /// not until the 101. With `max_connections = 1`, while one WebSocket is
    /// spliced a second request must be refused with 503; once the WebSocket
    /// closes the permit frees and a new request succeeds.
    #[tokio::test]
    async fn websocket_holds_permit_through_the_splice() {
        assert_websocket_retains_ownership(WebSocketEnd::ClientCloses).await;
    }

    #[tokio::test]
    async fn drain_deadline_closes_a_websocket_before_releasing_ownership() {
        assert_websocket_retains_ownership(WebSocketEnd::DrainDeadline).await;
    }

    /// #2712: a withdrawn remote backend's WebSocket is closed with 1001 at
    /// once, long before its 30 s consumer drain would end it.
    #[tokio::test]
    async fn closing_a_draining_backends_websockets_sends_close_1001_at_once() {
        assert_websocket_retains_ownership(WebSocketEnd::ClosedEarly).await;
    }

    /// How a test WebSocket through the proxy ends.
    #[derive(Clone, Copy, PartialEq)]
    enum WebSocketEnd {
        /// The client hangs up.
        ClientCloses,
        /// The backend's drain deadline passes.
        DrainDeadline,
        /// The backend drains for 30 s, but its WebSockets are closed now.
        ClosedEarly,
    }

    async fn assert_websocket_retains_ownership(end: WebSocketEnd) {
        use crate::onion::types::BackendInstance;
        use std::net::Ipv4Addr;
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // A backend that completes the WS handshake then holds the socket open,
        // echoing nothing, until the client goes away.
        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = backend.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    // Read the upgrade request head.
                    let _ = sock.read(&mut buf).await;
                    // Reply with a 101 so the proxy splices the connection.
                    let resp = "HTTP/1.1 101 Switching Protocols\r\n\
                        Upgrade: websocket\r\nConnection: Upgrade\r\n\
                        Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    // Hold the socket open until the client closes.
                    let _ = sock.read(&mut buf).await;
                });
            }
        });

        let mut service_map = crate::onion::service_map::ServiceMap::new();
        service_map.register_app("ws", "default", 80, None).unwrap();
        service_map
            .add_backend(
                &crate::onion::service_id::ServiceId::new("default", "ws"),
                BackendInstance {
                    instance_id: "default__ws-0".to_string(),
                    node_ip: Ipv4Addr::LOCALHOST,
                    host_port: backend_port,
                    healthy: true,
                    local: false,
                },
            )
            .unwrap();
        let mut ingress = std::collections::HashMap::new();
        ingress.insert(
            ("default".to_string(), "ws".to_string()),
            crate::config::app::IngressSpec {
                host: "ws.test".to_string(),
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
        table.rebuild(&service_map, &ingress).unwrap();
        let routing_table = Arc::new(RwLock::new(table));

        let shutdown = CancellationToken::new();
        let drains = super::super::draining::SharedDrains::new(
            super::super::draining::DrainTracker::new(tokio::sync::mpsc::channel(8).0),
        );
        let bound = bind_proxy_with_drains(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                max_connections: 1, // exactly one permit
                ..WrapperConfig::default()
            },
            routing_table,
            Some(drains.clone()),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let http_port = bound.http_addr.port();
        tokio::spawn(async move {
            bound.serve().await.ok();
        });

        // Open a raw WebSocket upgrade and keep the connection open.
        let mut ws = tokio::net::TcpStream::connect(("127.0.0.1", http_port))
            .await
            .unwrap();
        let upgrade = "GET /socket HTTP/1.1\r\nHost: ws.test\r\n\
            Upgrade: websocket\r\nConnection: Upgrade\r\n\
            Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
            Sec-WebSocket-Version: 13\r\n\r\n";
        ws.write_all(upgrade.as_bytes()).await.unwrap();
        let mut buf = [0u8; 1024];
        let n = ws.read(&mut buf).await.unwrap();
        let head = String::from_utf8_lossy(&buf[..n]);
        assert!(head.contains("101"), "proxy did not relay the 101: {head}");

        // The permit is still held by the live splice, so a second request is
        // refused with 503. If the permit had been released at the 101 this
        // would succeed.
        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{http_port}/other");
        let refused = client.get(&url).header("host", "ws.test").send().await;
        // The single permit is taken, so the plain request is 503.
        let status = refused.map(|r| r.status().as_u16());
        assert_eq!(
            status.ok(),
            Some(503),
            "second request was not refused while a WebSocket held the permit"
        );

        if end != WebSocketEnd::ClientCloses {
            let timeout = match end {
                WebSocketEnd::ClosedEarly => Duration::from_secs(30),
                _ => Duration::ZERO,
            };
            drains
                .start_drain(&super::super::draining::DrainCommand {
                    app_name: "ws".into(),
                    instance_id: "default__ws-0".into(),
                    timeout,
                })
                .await;
            if end == WebSocketEnd::ClosedEarly {
                drains
                    .close_websockets(&["default__ws-0".to_string()])
                    .await;
            }
            assert!(drains.check_completions().await.is_empty());
            tokio::time::timeout(Duration::from_secs(2), drains.wait_drained("default__ws-0"))
                .await
                .expect("WebSocket did not release its captured backend after cancellation");
            // F08: the client hears why before the connection goes: a Close
            // frame with 1001 Going Away, then end of stream.
            let mut received = Vec::new();
            tokio::time::timeout(Duration::from_secs(2), ws.read_to_end(&mut received))
                .await
                .expect("WebSocket stayed open after drain completion")
                .ok();
            assert_eq!(
                received,
                super::super::websocket::build_close_frame(1001),
                "the client got no Close 1001 before the connection closed"
            );
        }

        // Close the WebSocket; the permit frees and a new request succeeds
        // (404 because /other has no backend body, but not 503).
        drop(ws);
        // A hang guard: the permit frees or never does (#2955).
        let mut ok = None;
        let freed_by = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < freed_by {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if let Ok(resp) = client.get(&url).header("host", "ws.test").send().await {
                let code = resp.status().as_u16();
                if code != 503 {
                    ok = Some(code);
                    break;
                }
            }
        }
        assert!(
            ok.is_some(),
            "permit never freed after the WebSocket closed (still 503)"
        );

        shutdown.cancel();
    }

    #[tokio::test]
    async fn stalled_response_consumer_does_not_prevent_drain_cancellation() {
        use super::super::draining::{DrainCommand, DrainTracker, SharedDrains};
        use std::time::Duration;
        let drains = SharedDrains::new(DrainTracker::new(tokio::sync::mpsc::channel(8).0));
        let ids = vec!["stream-0".to_owned()];
        let tokens = drains.capture_requests(&ids, false).await.unwrap();
        let guard = DrainGuard {
            drains: drains.clone(),
            instance_ids: ids,
            websocket: false,
        };
        let permit = Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap();
        let polled = Arc::new(tokio::sync::Notify::new());
        let notify = polled.clone();
        let inner = futures_util::stream::repeat_with(move || {
            notify.notify_one();
            Ok::<_, axum::Error>(axum::body::Bytes::from_static(b"chunk"))
        });
        let body = guarded_body_stream(
            inner,
            crate::wrapper::routing::DEFAULT_IDLE_TIMEOUT,
            permit,
            Some(guard),
            tokens,
            None,
        );
        tokio::time::timeout(Duration::from_secs(2), polled.notified())
            .await
            .unwrap();
        drains
            .start_drain(&DrainCommand {
                app_name: "stream".into(),
                instance_id: "stream-0".into(),
                timeout: Duration::ZERO,
            })
            .await;
        assert!(drains.check_completions().await.is_empty());
        tokio::time::timeout(Duration::from_secs(2), drains.wait_drained("stream-0"))
            .await
            .expect("an unpolled response body prevented backend cleanup");
        drop(body);
    }

    /// A failed chunk doesn't end the pump, so the drain that comes next finds
    /// the same broken response.
    #[tokio::test]
    async fn a_broken_response_that_is_then_drained_is_cut_off_once() {
        use super::super::app_metrics::{AppIngressMetrics, CUT_OFF_METRIC};
        use futures_util::StreamExt;
        let metrics = AppIngressMetrics::new();
        let mut tally = metrics.tally();
        tally.begin("default", "web");
        let permit = Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap();
        let broken = futures_util::stream::iter([Err(axum::Error::new("reset"))])
            .chain(futures_util::stream::pending());
        let drain = CancellationToken::new();
        let mut body = Box::pin(guarded_body_stream(
            broken,
            crate::wrapper::routing::DEFAULT_IDLE_TIMEOUT,
            permit,
            None,
            vec![drain.clone()],
            tally.app(),
        ));
        assert!(body.next().await.unwrap().is_err());
        drain.cancel();
        assert!(body.next().await.unwrap().is_err());
        let samples = metrics.samples(
            "n1",
            &std::collections::BTreeSet::new(),
            std::time::Instant::now(),
        );
        let cut_off = samples
            .iter()
            .find(|sample| sample.key.name.as_str() == CUT_OFF_METRIC)
            .unwrap();
        assert_eq!(cut_off.value, 1.0);
    }

    /// T1.7: a stream served by A must not be owned by B, the unused failover
    /// candidate. Draining B during a rolling deploy used to cancel A's
    /// healthy stream at B's deadline, and B's drain could not finish early
    /// because the stream still counted against it.
    #[tokio::test]
    async fn draining_an_unused_failover_candidate_leaves_the_stream_alone() {
        use crate::onion::types::BackendInstance;
        use crate::wrapper::draining::{DrainCommand, DrainTracker, SharedDrains};
        use std::net::Ipv4Addr;
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Two identical streaming backends: each sends headers and a first
        // chunk, reports that it is serving, then waits to finish the body.
        let (serving_tx, mut serving_rx) = tokio::sync::mpsc::channel::<String>(2);
        let finish = Arc::new(tokio::sync::Notify::new());
        let mut service_map = crate::onion::service_map::ServiceMap::new();
        service_map
            .register_app("web", "default", 80, None)
            .unwrap();
        for id in ["default__web-a", "default__web-b"] {
            let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = backend.local_addr().unwrap().port();
            let serving = serving_tx.clone();
            let finish = Arc::clone(&finish);
            tokio::spawn(async move {
                if let Ok((mut sock, _)) = backend.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nfirst")
                        .await;
                    let _ = serving.send(id.to_string()).await;
                    finish.notified().await;
                    let _ = sock.write_all(b"-last").await;
                }
            });
            service_map
                .add_backend(
                    &crate::onion::service_id::ServiceId::new("default", "web"),
                    BackendInstance {
                        instance_id: id.to_string(),
                        node_ip: Ipv4Addr::LOCALHOST,
                        host_port: port,
                        healthy: true,
                        local: false,
                    },
                )
                .unwrap();
        }
        let mut ingress = std::collections::HashMap::new();
        ingress.insert(
            ("default".to_string(), "web".to_string()),
            crate::config::app::IngressSpec {
                host: "web.test".to_string(),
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
        table.rebuild(&service_map, &ingress).unwrap();
        let routing_table = Arc::new(RwLock::new(table));

        let drains = SharedDrains::new(DrainTracker::new(tokio::sync::mpsc::channel(8).0));
        let shutdown = CancellationToken::new();
        let bound = bind_proxy_with_drains(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                ..WrapperConfig::default()
            },
            routing_table,
            Some(drains.clone()),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let http_port = bound.http_addr.port();
        tokio::spawn(async move {
            bound.serve().await.ok();
        });

        let response = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{http_port}/"))
            .header("host", "web.test")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let serving = tokio::time::timeout(Duration::from_secs(2), serving_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let unused = if serving == "default__web-a" {
            "default__web-b"
        } else {
            "default__web-a"
        };

        // Retire the candidate the stream never used, with a short deadline.
        // The deadline is what a drain that waited on the other backend
        // would finish at; the sweep stops a second short of it, which
        // leaves a busy host room to run the release task (#2955).
        let deadline = Duration::from_secs(3);
        let drain_started = tokio::time::Instant::now();
        drains
            .start_drain(&DrainCommand {
                app_name: "web".to_string(),
                instance_id: unused.to_string(),
                timeout: deadline,
            })
            .await;
        // Its drain has nothing in flight, so it finishes within a few sweeps
        // (the release runs on a spawned task), well before its deadline.
        let completed = completions_within(&drains, deadline - Duration::from_secs(1)).await;
        assert_eq!(
            completed,
            vec![unused.to_string()],
            "an unused failover candidate's drain waited on another backend's stream"
        );

        // Past that deadline, the healthy stream still completes in full.
        tokio::time::sleep_until(drain_started + deadline + Duration::from_millis(100)).await;
        assert!(drains.check_completions().await.is_empty());
        finish.notify_waiters();
        let body = tokio::time::timeout(Duration::from_secs(2), response.bytes())
            .await
            .unwrap()
            .expect("the unused candidate's drain aborted a healthy stream");
        assert_eq!(&body[..], b"first-last");

        shutdown.cancel();
    }

    /// #2469: while a request waits for its backend's response head, a
    /// drain on a failover candidate it never tried must neither wait for it
    /// nor cancel it. Before, every candidate was captured up front, so the
    /// unused one's drain couldn't finish and its deadline answered the
    /// healthy request with 503.
    #[tokio::test]
    async fn draining_an_unused_failover_candidate_leaves_a_request_awaiting_headers_alone() {
        use crate::wrapper::draining::{DrainCommand, DrainTracker, SharedDrains};
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Each backend reads the request, says it is serving, and writes
        // nothing at all until the test lets it finish.
        let (serving_tx, mut serving_rx) = tokio::sync::mpsc::channel::<String>(2);
        let finish = Arc::new(tokio::sync::Notify::new());
        let mut backends = Vec::new();
        for id in ["default__web-a", "default__web-b"] {
            let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            backends.push((id, backend.local_addr().unwrap().port()));
            let serving = serving_tx.clone();
            let finish = Arc::clone(&finish);
            tokio::spawn(async move {
                if let Ok((mut sock, _)) = backend.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let notified = finish.notified();
                    let _ = serving.send(id.to_string()).await;
                    notified.await;
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndone")
                        .await;
                }
            });
        }

        let drains = SharedDrains::new(DrainTracker::new(tokio::sync::mpsc::channel(8).0));
        let shutdown = CancellationToken::new();
        let bound = bind_proxy_with_drains(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                ..WrapperConfig::default()
            },
            web_test_table(&backends),
            Some(drains.clone()),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let http_port = bound.http_addr.port();
        tokio::spawn(async move {
            bound.serve().await.ok();
        });

        let request = tokio::spawn(
            reqwest::Client::new()
                .get(format!("http://127.0.0.1:{http_port}/"))
                .header("host", "web.test")
                .send(),
        );
        let serving = tokio::time::timeout(Duration::from_secs(2), serving_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let unused = if serving == "default__web-a" {
            "default__web-b"
        } else {
            "default__web-a"
        };

        // The deadline is what a drain that waited on the other backend
        // would finish at; the sweep stops a second short of it, which
        // leaves a busy host room to run the release task (#2955).
        let deadline = Duration::from_secs(3);
        let drain_started = tokio::time::Instant::now();
        drains
            .start_drain(&DrainCommand {
                app_name: "web".to_string(),
                instance_id: unused.to_string(),
                timeout: deadline,
            })
            .await;
        let completed = completions_within(&drains, deadline - Duration::from_secs(1)).await;
        assert_eq!(
            completed,
            vec![unused.to_string()],
            "an unused failover candidate's drain waited on a request to another backend"
        );

        tokio::time::sleep_until(drain_started + deadline + Duration::from_millis(100)).await;
        drains.check_completions().await;
        finish.notify_waiters();
        let response = tokio::time::timeout(Duration::from_secs(5), request)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(&response.bytes().await.unwrap()[..], b"done");

        shutdown.cancel();
    }

    /// DEP5: the live proxy counts a request to a draining backend against
    /// the shared drain tracker, so `check_completions` does not finish the
    /// drain until the in-flight request returns. A slow backend keeps the
    /// request open long enough to observe the tracker holding the count.
    #[tokio::test]
    async fn live_proxy_holds_drain_open_while_a_request_is_in_flight() {
        assert_captured_request_holds_drain(false, false).await;
    }

    #[tokio::test]
    async fn live_proxy_tracks_a_captured_failover_backend() {
        assert_captured_request_holds_drain(true, false).await;
    }

    #[tokio::test]
    async fn deadline_cancels_a_request_waiting_for_upstream_headers() {
        assert_captured_request_holds_drain(false, true).await;
    }

    async fn assert_captured_request_holds_drain(failover: bool, cancel: bool) {
        use crate::onion::types::BackendInstance;
        use crate::wrapper::draining::{DrainCommand, DrainTracker, SharedDrains};
        use std::net::Ipv4Addr;
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // A gated backend: it signals after receiving the request, then waits
        // for the test to release it. This proves the in-flight state without
        // relying on a guessed wall-clock delay.
        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();
        let request_started = std::sync::Arc::new(tokio::sync::Notify::new());
        let release_backend = std::sync::Arc::new(tokio::sync::Notify::new());
        let backend_started = std::sync::Arc::clone(&request_started);
        let backend_release = std::sync::Arc::clone(&release_backend);
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = backend.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                backend_started.notify_one();
                backend_release.notified().await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
            }
        });

        // Routing table with one backend, reached over loopback.
        let mut service_map = crate::onion::service_map::ServiceMap::new();
        service_map
            .register_app("web", "default", 80, None)
            .unwrap();
        if failover {
            service_map
                .add_backend(
                    &crate::onion::service_id::ServiceId::new("default", "web"),
                    BackendInstance {
                        instance_id: "unavailable-primary".into(),
                        node_ip: Ipv4Addr::LOCALHOST,
                        host_port: 0,
                        healthy: true,
                        local: false,
                    },
                )
                .unwrap();
        }
        service_map
            .add_backend(
                &crate::onion::service_id::ServiceId::new("default", "web"),
                BackendInstance {
                    instance_id: "default__web-0".to_string(),
                    node_ip: Ipv4Addr::LOCALHOST,
                    host_port: backend_port,
                    healthy: true,
                    local: false,
                },
            )
            .unwrap();
        let mut ingress = std::collections::HashMap::new();
        ingress.insert(
            ("default".to_string(), "web".to_string()),
            crate::config::app::IngressSpec {
                host: "web.test".to_string(),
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
        table.rebuild(&service_map, &ingress).unwrap();
        let routing_table = Arc::new(RwLock::new(table));

        let drains = SharedDrains::new(DrainTracker::new(tokio::sync::mpsc::channel(8).0));
        let shutdown = CancellationToken::new();
        let bound = bind_proxy_with_drains(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                ..WrapperConfig::default()
            },
            routing_table,
            Some(drains.clone()),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let http_port = bound.http_addr.port();
        tokio::spawn(async move {
            bound.serve().await.ok();
        });

        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{http_port}/");
        let req =
            tokio::spawn(async move { client.get(&url).header("host", "web.test").send().await });

        tokio::time::timeout(Duration::from_secs(2), request_started.notified())
            .await
            .expect("request did not reach the gated backend");
        // The request already owns its captured backend before retirement.
        drains
            .start_drain(&DrainCommand {
                app_name: "web".to_string(),
                instance_id: "default__web-0".to_string(),
                timeout: if cancel {
                    Duration::ZERO
                } else {
                    Duration::from_secs(30)
                },
            })
            .await;

        assert!(
            drains.check_completions().await.is_empty(),
            "drain completed while a request was still in flight"
        );
        assert!(
            drains.is_draining("default__web-0").await,
            "backend stopped draining while a request was in flight"
        );

        // Once the request returns, the drain completes on the next sweep.
        if !cancel {
            release_backend.notify_one();
        }
        let response = tokio::time::timeout(Duration::from_secs(2), req)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            response.status(),
            if cancel {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::OK
            }
        );
        drop(response);
        release_backend.notify_one();
        // Poll: the proxy's decrement runs on a spawned task after the guard
        // drops, so give it a moment.
        // A hang guard: the drain completes or never does (#2955).
        let completed = completions_within(&drains, Duration::from_secs(10)).await;
        assert_eq!(
            completed,
            vec!["default__web-0".to_string()],
            "drain never completed after the request finished"
        );

        shutdown.cancel();
    }

    /// A backend that answers the first request on each connection with
    /// keep-alive, then drops the connection as soon as the next request
    /// arrives on it. That's the race a real backend with a shorter idle
    /// timeout than ours loses: it gives up on the socket just as the proxy
    /// reuses it. Returns the port and a log of the request lines it read.
    async fn backend_that_drops_reused_connections() -> (u16, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn read_head(sock: &mut tokio::net::TcpStream) -> Option<String> {
            let mut head = Vec::new();
            let mut buf = [0u8; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match sock.read(&mut buf).await {
                    Ok(0) | Err(_) => return None,
                    Ok(n) => head.extend_from_slice(&buf[..n]),
                }
            }
            let head = String::from_utf8_lossy(&head).to_string();
            head.lines().next().map(str::to_string)
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let log = Arc::clone(&log);
                tokio::spawn(async move {
                    let Some(line) = read_head(&mut sock).await else {
                        return;
                    };
                    log.lock().unwrap().push(line);
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                        .await;
                    // The connection is now idle in the proxy's pool. The
                    // next request on it is read and then dropped unanswered.
                    if let Some(line) = read_head(&mut sock).await {
                        log.lock().unwrap().push(line);
                    }
                });
            }
        });
        (port, seen)
    }

    /// Serve one route, `web.test`, backed by a single backend on `port`.
    async fn proxy_for_one_backend(port: u16) -> (String, CancellationToken) {
        proxy_for_one_backend_using(port, false).await
    }

    async fn proxy_for_one_backend_using(port: u16, fresh: bool) -> (String, CancellationToken) {
        proxy_for_one_backend_idle(port, fresh, None).await
    }

    /// As [`proxy_for_one_backend_using`], with the route's `idle_timeout`.
    async fn proxy_for_one_backend_idle(
        port: u16,
        fresh: bool,
        idle_timeout: Option<&str>,
    ) -> (String, CancellationToken) {
        let ingress = crate::config::app::IngressSpec {
            idle_timeout: idle_timeout.map(str::to_string),
            ..plain_ingress()
        };
        proxy_for_app("web", port, fresh, ingress).await
    }

    /// `web.test` over plain HTTP, with every option at its default.
    fn plain_ingress() -> crate::config::app::IngressSpec {
        crate::config::app::IngressSpec {
            host: "web.test".to_string(),
            path: None,
            tls: None,
            websocket: None,
            rate_limit_rps: None,
            rate_limit_burst: None,
            idle_timeout: None,
            max_request_body: None,
        }
    }

    /// Serve `default/<app>` at `ingress`, backed by a single backend on
    /// `port`.
    async fn proxy_for_app(
        app: &str,
        port: u16,
        fresh: bool,
        ingress_spec: crate::config::app::IngressSpec,
    ) -> (String, CancellationToken) {
        use crate::onion::types::BackendInstance;

        let mut service_map = crate::onion::service_map::ServiceMap::new();
        service_map.register_app(app, "default", 80, None).unwrap();
        service_map
            .add_backend(
                &crate::onion::service_id::ServiceId::new("default", app),
                BackendInstance {
                    instance_id: format!("default__{app}-0"),
                    node_ip: std::net::Ipv4Addr::LOCALHOST,
                    host_port: port,
                    healthy: true,
                    local: false,
                },
            )
            .unwrap();
        let mut ingress = std::collections::HashMap::new();
        ingress.insert(("default".to_string(), app.to_string()), ingress_spec);
        let mut table = RoutingTable::new();
        table.rebuild(&service_map, &ingress).unwrap();
        let shutdown = CancellationToken::new();
        let mut bound = bind_proxy(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                ..WrapperConfig::default()
            },
            Arc::new(RwLock::new(table)),
            shutdown.clone(),
        )
        .await
        .unwrap();
        if fresh {
            let state = Arc::get_mut(&mut bound.state).unwrap();
            state.client = state.fresh_client.clone();
        }
        let url = format!("http://127.0.0.1:{}/", bound.http_addr.port());
        tokio::spawn(async move {
            bound.serve().await.ok();
        });
        (url, shutdown)
    }

    /// `default/<app>`'s counter `name`, from the process-wide metrics. Each
    /// test that reads them has an app name of its own, since tests in one
    /// process share them.
    fn app_count(app: &str, name: &str) -> f64 {
        let app = format!("default/{app}");
        super::super::app_metrics::global_app_metrics()
            .samples(
                "n1",
                &std::collections::BTreeSet::new(),
                std::time::Instant::now(),
            )
            .iter()
            .find(|sample| sample.key.name.as_str() == name && sample.key.labels["app"] == app)
            .map_or(0.0, |sample| sample.value)
    }

    async fn get(url: &str, host: &str) -> StatusCode {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
            .get(url)
            .header("Host", host)
            .send()
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn a_502_from_the_ingress_counts_against_the_app() {
        use super::super::app_metrics::{ERRORS_METRIC, REQUESTS_METRIC};
        let port = crate::refused_address::refused_address().port();
        let (url, shutdown) = proxy_for_app("counts-502", port, false, plain_ingress()).await;
        assert_eq!(get(&url, "web.test").await, StatusCode::BAD_GATEWAY);
        // An unknown host is nobody's request.
        assert_eq!(get(&url, "other.test").await, StatusCode::NOT_FOUND);
        assert_eq!(app_count("counts-502", REQUESTS_METRIC), 1.0);
        assert_eq!(app_count("counts-502", ERRORS_METRIC), 1.0);
        shutdown.cancel();
    }

    #[tokio::test]
    async fn a_redirect_to_https_isnt_one_of_the_apps_requests() {
        use super::super::app_metrics::{INTERCEPTED_METRIC, REQUESTS_METRIC};
        let port = crate::refused_address::refused_address().port();
        let ingress = crate::config::app::IngressSpec {
            tls: Some("cluster".to_string()),
            ..plain_ingress()
        };
        let (url, shutdown) = proxy_for_app("counts-redirect", port, false, ingress).await;
        assert_eq!(get(&url, "web.test").await, StatusCode::PERMANENT_REDIRECT);
        assert_eq!(app_count("counts-redirect", INTERCEPTED_METRIC), 1.0);
        assert_eq!(app_count("counts-redirect", REQUESTS_METRIC), 0.0);
        shutdown.cancel();
    }

    /// A client that stops waiting for a slow app is counted, and not as an
    /// answer. The backend accepts the connection and never replies.
    #[tokio::test]
    async fn a_client_that_gives_up_on_a_slow_app_is_abandoned() {
        use super::super::app_metrics::{ABANDONED_METRIC, REQUESTS_METRIC};
        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = backend.local_addr().unwrap().port();
        let (url, shutdown) = proxy_for_app("counts-abandoned", port, false, plain_ingress()).await;
        let request = tokio::spawn(async move { get(&url, "web.test").await });
        // The request has reached the app, so the client is waiting for it.
        let (_held, _) = backend.accept().await.unwrap();
        request.abort();
        // A hang guard: the proxy notices the closed connection or never does.
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while app_count("counts-abandoned", ABANDONED_METRIC) < 1.0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the abandoned request was never counted");
        assert_eq!(app_count("counts-abandoned", REQUESTS_METRIC), 0.0);
        shutdown.cancel();
    }

    /// The client saw a 200, so the request counts as one; the broken body
    /// is counted beside it.
    #[tokio::test]
    async fn a_response_that_breaks_after_its_head_is_cut_off() {
        use super::super::app_metrics::{CUT_OFF_METRIC, ERRORS_METRIC, REQUESTS_METRIC};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = backend.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut socket, _) = backend.accept().await.unwrap();
            let mut head = [0u8; 4096];
            let _ = socket.read(&mut head).await;
            // Promises ten bytes and sends two.
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nok")
                .await;
        });
        let (url, shutdown) = proxy_for_app("counts-cut-off", port, false, plain_ingress()).await;
        let response = reqwest::Client::new()
            .get(&url)
            .header("Host", "web.test")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.bytes().await.is_err());
        assert_eq!(app_count("counts-cut-off", REQUESTS_METRIC), 1.0);
        assert_eq!(app_count("counts-cut-off", ERRORS_METRIC), 0.0);
        assert_eq!(app_count("counts-cut-off", CUT_OFF_METRIC), 1.0);
        shutdown.cancel();
    }

    /// #322: a backend that closes a pooled keep-alive connection just as the
    /// proxy reuses it has not answered, and a GET is safe to send again. The
    /// proxy retries once on a fresh connection instead of answering 502.
    #[tokio::test]
    async fn idempotent_request_on_a_closed_pooled_connection_is_retried() {
        let (port, seen) = backend_that_drops_reused_connections().await;
        let (url, shutdown) = proxy_for_one_backend(port).await;
        let client = reqwest::Client::new();

        for attempt in 0..3 {
            let response = client
                .get(format!("{url}item/{attempt}"))
                .header("host", "web.test")
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "request {attempt} on a closed pooled connection was not retried"
            );
            assert_eq!(response.text().await.unwrap(), "ok");
        }
        // A later request reached the backend twice: once on the dropped
        // pooled connection, once on the fresh one.
        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen.iter().filter(|l| l.contains("/item/1 ")).count(),
            2,
            "{seen:?}"
        );
        shutdown.cancel();
    }

    /// #322: a POST whose body the proxy already sent may have been acted on,
    /// so a closed pooled connection is not a licence to send it again. The
    /// client gets 502 and the backend saw the POST exactly once.
    #[tokio::test]
    async fn streamed_post_on_a_closed_pooled_connection_is_not_replayed() {
        let (port, seen) = backend_that_drops_reused_connections().await;
        let (url, shutdown) = proxy_for_one_backend(port).await;
        let client = reqwest::Client::new();

        let warm = client
            .get(format!("{url}warm"))
            .header("host", "web.test")
            .send()
            .await
            .unwrap();
        assert_eq!(warm.status(), StatusCode::OK);
        assert_eq!(warm.text().await.unwrap(), "ok");

        let response = client
            .post(format!("{url}orders"))
            .header("host", "web.test")
            .body("charge the card")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen.iter()
                .filter(|l| l.starts_with("POST /orders"))
                .count(),
            1,
            "the POST was replayed: {seen:?}"
        );
        shutdown.cancel();
    }
    #[tokio::test]
    async fn backend_redirects_reach_the_client_without_following_either_upstream_client() {
        use crate::onion::{service_id::ServiceId, types::BackendInstance};
        use std::net::Ipv4Addr;
        use std::sync::atomic::AtomicUsize;

        let landing_requests = Arc::new(AtomicUsize::new(0));
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();
        let counted = landing_requests.clone();
        let app = axum::Router::new()
            .route("/{code}", axum::routing::any(move |axum::extract::Path(code): axum::extract::Path<u16>, uri: Uri| async move {
                let location = if uri.query() == Some("absolute") {
                    format!("http://127.0.0.1:{backend_port}/landing")
                } else {
                    "/landing".to_owned()
                };
                Response::builder().status(code).header("location", location)
                    .header("set-cookie", "login=nonce; Path=/")
                    .body(Body::from("redirect body")).unwrap()
            }))
            .route("/landing", axum::routing::any(move || {
                let counted = counted.clone();
                async move { counted.fetch_add(1, Ordering::SeqCst); "followed" }
            }));
        let backend_task = tokio::spawn(async move { axum::serve(backend, app).await.unwrap() });
        let mut map = crate::onion::service_map::ServiceMap::new();
        map.register_app("web", "default", 80, None).unwrap();
        map.add_backend(
            &ServiceId::new("default", "web"),
            BackendInstance {
                instance_id: "default__web-0".into(),
                node_ip: Ipv4Addr::LOCALHOST,
                host_port: backend_port,
                healthy: true,
                local: true,
            },
        )
        .unwrap();
        let routes = std::collections::HashMap::from([(
            ("default".into(), "web".into()),
            crate::config::app::IngressSpec {
                host: "web.test".into(),
                path: None,
                tls: None,
                websocket: None,
                rate_limit_rps: None,
                rate_limit_burst: None,
                idle_timeout: None,
                max_request_body: None,
            },
        )]);
        let mut table = RoutingTable::new();
        table.rebuild(&map, &routes).unwrap();
        let table = Arc::new(RwLock::new(table));
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        for fresh in [false, true] {
            let shutdown = CancellationToken::new();
            let mut bound = bind_proxy(
                WrapperConfig {
                    http_port: 0,
                    https_port: 0,
                    ..Default::default()
                },
                table.clone(),
                shutdown.clone(),
            )
            .await
            .unwrap();
            if fresh {
                let state = Arc::get_mut(&mut bound.state).unwrap();
                state.client = state.fresh_client.clone();
            }
            let port = bound.http_addr.port();
            let proxy_task = tokio::spawn(bound.serve());
            for code in [301, 302, 303, 307, 308] {
                for absolute in [false, true] {
                    let url = format!(
                        "http://127.0.0.1:{port}/{code}{}",
                        if absolute { "?absolute" } else { "" }
                    );
                    let response = client
                        .post(url)
                        .header("host", "web.test")
                        .body("original POST")
                        .send()
                        .await
                        .unwrap();
                    assert_eq!(
                        response.status().as_u16(),
                        code,
                        "fresh={fresh}, absolute={absolute}"
                    );
                    let expected = if absolute {
                        format!("http://127.0.0.1:{backend_port}/landing")
                    } else {
                        "/landing".into()
                    };
                    assert_eq!(response.headers()["location"], expected);
                    assert_eq!(response.headers()["set-cookie"], "login=nonce; Path=/");
                    assert_eq!(response.text().await.unwrap(), "redirect body");
                }
            }
            shutdown.cancel();
            proxy_task.await.unwrap().unwrap();
        }
        assert_eq!(landing_requests.load(Ordering::SeqCst), 0);
        backend_task.abort();
    }
    /// A response that keeps sending outlives thirty seconds and many times
    /// its route's 5 s idle timeout: the clock is per gap, not per response.
    async fn assert_active_response_outlives_thirty_seconds(fresh: bool) {
        use std::time::Duration;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(|| async {
                let stream = futures_util::stream::unfold(0, |sent| async move {
                    if sent == 34 {
                        return None;
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    Some((Ok::<_, std::io::Error>("data: alive\n\n"), sent + 1))
                });
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(stream))
                    .unwrap()
            }),
        );
        let backend = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (url, shutdown) = proxy_for_one_backend_idle(port, fresh, Some("5s")).await;
        let response = reqwest::Client::new()
            .get(url)
            .header("host", "web.test")
            .send()
            .await
            .unwrap();
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        // A hang guard over 34 s of real one-second beats, inside nextest's
        // 60 s kill: 40 s left a busy host's timer overshoot 6 s (#2955).
        let body = tokio::time::timeout(Duration::from_secs(55), response.text())
            .await
            .unwrap()
            .expect("healthy stream was aborted");
        assert_eq!(body, "data: alive\n\n".repeat(34));
        shutdown.cancel();
        backend.abort();
    }

    #[tokio::test]
    async fn active_response_outlives_thirty_seconds_on_the_pooled_client() {
        assert_active_response_outlives_thirty_seconds(false).await;
    }

    #[tokio::test]
    async fn active_response_outlives_thirty_seconds_on_the_fresh_client() {
        assert_active_response_outlives_thirty_seconds(true).await;
    }

    /// A backend that goes silent, before its head or mid-body, is given up
    /// on after its route's idle timeout.
    async fn assert_upstream_inactivity_is_bounded(fresh: bool) {
        use futures_util::StreamExt;
        use std::time::Duration;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new()
            .route(
                "/headers",
                axum::routing::get(|| async { std::future::pending::<&'static str>().await }),
            )
            .route(
                "/body",
                axum::routing::get(|| async {
                    let stream = futures_util::stream::once(async {
                        Ok::<_, std::io::Error>("first chunk")
                    })
                    .chain(futures_util::stream::pending());
                    Body::from_stream(stream)
                }),
            );
        let backend = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (url, shutdown) = proxy_for_one_backend_idle(port, fresh, Some("5s")).await;
        let client = reqwest::Client::new();
        let headers = async {
            let response = client
                .get(format!("{url}headers"))
                .header("host", "web.test")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        };
        let body = async {
            let mut response = client
                .get(format!("{url}body"))
                .header("host", "web.test")
                .send()
                .await
                .unwrap();
            assert_eq!(response.chunk().await.unwrap().unwrap(), "first chunk");
            assert!(
                response.chunk().await.is_err(),
                "stalled stream never timed out"
            );
        };
        // The route's 5 s idle timeout, with room for a loaded machine.
        tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(headers, body);
        })
        .await
        .expect("upstream timeout was lost");
        shutdown.cancel();
        backend.abort();
    }
    #[tokio::test]
    async fn pooled_upstream_waits_for_headers_and_stalled_body_reads_remain_bounded() {
        assert_upstream_inactivity_is_bounded(false).await;
    }

    #[tokio::test]
    async fn fresh_upstream_waits_for_headers_and_stalled_body_reads_remain_bounded() {
        assert_upstream_inactivity_is_bounded(true).await;
    }

    /// A 502 for an empty pool used to leave no trace on the node that
    /// answered it: #1855 could only be explained from another node's
    /// journal. Each route logs its first one, then at most one line per
    /// interval, counting the ones in between.
    #[test]
    fn an_empty_pool_is_logged_at_most_once_per_interval_per_route() {
        use super::super::routing::RouteKey;
        let route = |host: &str| RouteKey {
            host: host.into(),
            path_prefix: "/".into(),
        };
        let mut log = EmptyPoolLog::default();
        let start = std::time::Instant::now();

        let first = log.record(start, &route("web.example")).unwrap();
        assert!(first.contains("web.example"), "{first}");
        assert!(first.contains("502"), "{first}");
        assert_eq!(log.record(start, &route("web.example")), None);
        assert_eq!(
            log.record(start + EMPTY_POOL_LOG_INTERVAL / 2, &route("web.example")),
            None
        );
        // Another route has its own budget.
        assert!(log.record(start, &route("api.example")).is_some());

        let later = log
            .record(start + EMPTY_POOL_LOG_INTERVAL, &route("web.example"))
            .unwrap();
        assert!(later.contains("2 more since"), "{later}");
    }
}
