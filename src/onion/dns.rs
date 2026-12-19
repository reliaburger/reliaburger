/// Userspace DNS responder for `.internal` service names.
///
/// A lightweight UDP/TCP server that Bun binds before reporting node
/// readiness. Runc containers use the node-side veth gateway as their
/// nameserver; on Linux, Bun uses `IP_FREEBIND` so it can bind that precise
/// address before the first veth creates it.
/// When a query arrives for `*.internal`, we answer from the service map;
/// everything else is forwarded to the upstream resolvers, in order.
///
/// The responder is authoritative for `.internal`: names that don't
/// resolve get NXDOMAIN locally and are never forwarded, so internal
/// service names cannot leak to a public resolver.
///
/// This replaces the originally planned in-kernel eBPF DNS
/// interception, which turned out to be infeasible: the cgroup
/// sendmsg4/recvmsg4 hooks can modify socket addresses but can't
/// read or synthesise DNS packet payloads.
use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use hickory_proto::op::{Message, MessageType, OpCode, ResponseCode};
use hickory_proto::rr::{DNSClass, RData, Record, rdata::A};
use hickory_proto::serialize::binary::{BinDecodable, BinDecoder};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{Mutex, Semaphore, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::service_id::ServiceId;
use super::service_map::ServiceMap;
use super::vip::VirtualIP;

/// Which services the Smoker is currently forcing NXDOMAIN for.
///
/// This is the userspace equivalent of the retired in-kernel DNS fault
/// map. The Smoker's `DnsNxdomain` fault used to write a `fault_dns_map`
/// entry into an eBPF object that was never loaded, so the fault did
/// nothing. DNS resolution lives entirely in this responder now, so the
/// fault lives here too: the agent publishes the set of faulted service
/// names (with their expiry) on a `watch` channel, and `answer_internal`
/// returns NXDOMAIN for any name that matches while the fault is live.
///
/// Faults retain the authorised namespace and service identity. Overlapping
/// owners keep the name faulted until the latest expiry; clearing one owner
/// republishes the union of the remaining owners.
#[derive(Debug, Clone, Default)]
pub struct DnsFaultState {
    /// Service identity → monotonic expiry. Zero represents an indefinite owner.
    faulted: HashMap<ServiceId, u64>,
}

impl DnsFaultState {
    /// Build the union of active owners for each namespace-qualified service.
    pub fn from_faults(faults: impl IntoIterator<Item = (ServiceId, u64)>) -> Self {
        let mut result = Self::default();
        for (service, expires) in faults {
            result
                .faulted
                .entry(service)
                .and_modify(|current| {
                    *current = if *current == 0 || expires == 0 {
                        0
                    } else {
                        (*current).max(expires)
                    };
                })
                .or_insert(expires);
        }
        result
    }

    /// Whether this exact service has at least one unexpired DNS fault owner.
    pub fn is_faulted(&self, service: &ServiceId, now_ns: u64) -> bool {
        self.faulted
            .get(service)
            .is_some_and(|expires| *expires == 0 || now_ns < *expires)
    }
}

/// Practical EDNS0 UDP payload limit (RFC 6891 recommendation).
const MAX_PACKET: usize = 1232;

/// Upstream replies can be larger than what we advertise; oversized
/// relays get the TC bit so clients retry through our TCP listener.
const UPSTREAM_BUFFER: usize = 4096;

/// Maximum concurrent upstream forwards. Bounds the number of spawned
/// forwarding tasks so a query flood cannot exhaust memory.
const MAX_INFLIGHT_FORWARDS: usize = 64;

/// Maximum clients allowed to hold a DNS-over-TCP task at once.
const MAX_INFLIGHT_TCP: usize = 64;

/// The most forward slots (UDP) or TCP tasks one source address may hold:
/// a quarter of the node's. Without it one container resolving names that
/// never answer holds every slot, and every other workload on the node
/// gets SERVFAIL for external names (#2384).
const MAX_SHARE_PER_SOURCE: usize = 16;

/// How long an upstream that didn't answer is tried after the others.
/// A dead first nameserver would otherwise add its whole timeout to every
/// external lookup on the node (#2384).
const UPSTREAM_FAILURE_MEMORY: Duration = Duration::from_secs(10);

/// The longest a positive answer stays in the cache, whatever its TTL.
/// Short, so a changed record reaches workloads quickly.
const CACHE_MAX_TTL_SECS: u32 = 30;

/// The most answers the cache holds. A full cache stores nothing new
/// until entries expire.
const CACHE_CAPACITY: usize = 1024;

/// A client that never finishes its length-prefixed query must release its
/// TCP slot promptly instead of pinning one forever.
const TCP_QUERY_TIMEOUT: Duration = Duration::from_secs(5);

/// DNS RCODEs we produce.
const RCODE_SERVFAIL: u8 = 2;
const RCODE_NXDOMAIN: u8 = 3;
const RCODE_NOTIMP: u8 = 4;
const RCODE_REFUSED: u8 = 5;

/// QTYPEs we care about.
const QTYPE_A: u16 = 1;
const QTYPE_AAAA: u16 = 28;

/// Live DNS capability published by a node.
///
/// `ready` only becomes true after both UDP and TCP sockets have bound.
/// `workload_reachable` additionally means the selected runtime can install
/// and reach the advertised resolver address; a host-side socket alone isn't
/// enough.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsCapability {
    /// The operator enabled the `.internal` resolver on this node.
    pub enabled: bool,
    /// Both DNS transports bound before Bun entered its ready state.
    pub ready: bool,
    /// The workload resolver path supports DNS over IPv4.
    pub ipv4: bool,
    /// The workload resolver path supports DNS over IPv6.
    pub ipv6: bool,
    /// The selected runtime can reach the address installed in workloads.
    pub workload_reachable: bool,
}

impl DnsCapability {
    /// Whether this node can safely host a workload in a DNS-enabled cluster.
    pub fn can_resolve_internal(self) -> bool {
        self.enabled && self.ready && self.workload_reachable && (self.ipv4 || self.ipv6)
    }
}

/// Namespace identities published by the local runtime for isolated source IPs.
/// Shared or ambiguous addresses must not borrow another workload's namespace.
#[derive(Debug, Clone, Default)]
pub struct DnsSourceNamespaces {
    bindings: BTreeMap<IpAddr, Option<String>>,
}

impl DnsSourceNamespaces {
    /// Build a snapshot, refusing conflicting namespaces for the same address.
    pub fn from_bindings(bindings: impl IntoIterator<Item = (IpAddr, String)>) -> Self {
        let mut result = Self::default();
        for (ip, namespace) in bindings {
            result
                .bindings
                .entry(ip)
                .and_modify(|current| {
                    if current.as_deref() != Some(namespace.as_str()) {
                        *current = None;
                    }
                })
                .or_insert_with(|| (!namespace.is_empty()).then_some(namespace));
        }
        result
    }

    /// Return the uniquely identified namespace, or no identity for this source.
    pub fn namespace(&self, source: IpAddr) -> Option<&str> {
        self.bindings.get(&source)?.as_deref()
    }
}

/// Configuration for the DNS responder.
#[derive(Debug, Clone)]
pub struct DnsConfig {
    /// Address to listen on (e.g. `0.0.0.0:53` for runc workloads).
    pub listen_addr: SocketAddr,
    /// Upstream DNS servers for non-`.internal` queries, tried in order
    /// until one answers. Empty means external names always SERVFAIL.
    pub upstreams: Vec<SocketAddr>,
    /// How long to wait for each upstream's reply before trying the next,
    /// then SERVFAIL.
    pub upstream_timeout: Duration,
    /// Runtime-owned source addresses and their workload namespaces.
    /// Short names are refused when the source is absent or ambiguous.
    pub source_namespaces: watch::Receiver<DnsSourceNamespaces>,
    /// Which source addresses may query the `.internal` zone.
    pub source_acl: SourceAcl,
}

impl Default for DnsConfig {
    fn default() -> Self {
        Self {
            listen_addr: SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 53),
            upstreams: Vec::new(),
            upstream_timeout: Duration::from_secs(2),
            source_namespaces: watch::channel(DnsSourceNamespaces::default()).1,
            source_acl: SourceAcl::default(),
        }
    }
}

/// DNS sockets bound during Bun startup.
///
/// Keeping binding separate from serving closes the readiness race: callers
/// can fail startup before they publish a capability or create a workload.
pub struct BoundDnsResponder {
    config: Arc<DnsConfig>,
    udp: Arc<UdpSocket>,
    tcp: TcpListener,
}

impl BoundDnsResponder {
    /// Bind both UDP and TCP on the configured address.
    pub async fn bind(mut config: DnsConfig) -> Result<Self, std::io::Error> {
        let requested = config.listen_addr;
        for attempt in 0..16 {
            let udp = Arc::new(UdpSocket::bind(requested).await?);
            // UDP's ephemeral allocator does not reserve the same TCP port.
            // Retry only automatic selection; explicit port conflicts remain
            // startup errors. Each failed attempt drops its UDP reservation.
            config.listen_addr = udp.local_addr()?;
            let tcp = match TcpListener::bind(config.listen_addr).await {
                Ok(tcp) => tcp,
                Err(error)
                    if requested.port() == 0
                        && error.kind() == std::io::ErrorKind::AddrInUse
                        && attempt < 15 =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            return Ok(Self {
                config: Arc::new(config),
                udp,
                tcp,
            });
        }
        Err(std::io::Error::other(
            "could not allocate a shared DNS port",
        ))
    }

    /// Bind an IPv4 address that the kernel will add after startup.
    ///
    /// Rootful runc creates its gateway address with the first workload veth,
    /// but readiness must be established before any workload exists. Linux's
    /// `IP_FREEBIND` provides exactly that ordering without binding wildcard
    /// port 53 (which commonly conflicts with the host resolver).
    #[cfg(target_os = "linux")]
    pub fn bind_freebind(config: DnsConfig) -> Result<Self, std::io::Error> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        fn socket(config: &DnsConfig, socket_type: libc::c_int) -> std::io::Result<OwnedFd> {
            let IpAddr::V4(ip) = config.listen_addr.ip() else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "IP_FREEBIND DNS requires an IPv4 listen address",
                ));
            };
            // SAFETY: `socket` receives valid AF_INET/type/protocol constants.
            // On success the returned descriptor is immediately owned by
            // `OwnedFd`, so every later error closes it exactly once.
            let raw = unsafe {
                libc::socket(
                    libc::AF_INET,
                    socket_type | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                    0,
                )
            };
            if raw < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `raw` is a fresh successful socket descriptor and
            // ownership has not been transferred anywhere else.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            let enabled: libc::c_int = 1;
            // SAFETY: the descriptor is live, and the pointer/length describe
            // one initialised `c_int`, as IP_FREEBIND requires.
            let result = unsafe {
                libc::setsockopt(
                    fd.as_raw_fd(),
                    libc::IPPROTO_IP,
                    libc::IP_FREEBIND,
                    std::ptr::from_ref(&enabled).cast(),
                    std::mem::size_of_val(&enabled) as libc::socklen_t,
                )
            };
            if result < 0 {
                return Err(std::io::Error::last_os_error());
            }

            let address = libc::sockaddr_in {
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: config.listen_addr.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from_ne_bytes(ip.octets()),
                },
                sin_zero: [0; 8],
            };
            // SAFETY: `address` is a fully initialised IPv4 sockaddr and its
            // pointer remains valid for the duration of this call.
            let result = unsafe {
                libc::bind(
                    fd.as_raw_fd(),
                    std::ptr::from_ref(&address).cast(),
                    std::mem::size_of_val(&address) as libc::socklen_t,
                )
            };
            if result < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(fd)
        }

        let udp = std::net::UdpSocket::from(socket(&config, libc::SOCK_DGRAM)?);
        let tcp = std::net::TcpListener::from(socket(&config, libc::SOCK_STREAM)?);
        // SAFETY: `tcp` is a bound stream socket and backlog is a valid
        // non-negative listen queue length.
        if unsafe { libc::listen(tcp.as_raw_fd(), 128) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self {
            config: Arc::new(config),
            udp: Arc::new(UdpSocket::from_std(udp)?),
            tcp: TcpListener::from_std(tcp)?,
        })
    }

    /// Return the address on which the UDP responder is listening.
    pub fn local_addr(&self) -> Result<SocketAddr, std::io::Error> {
        self.udp.local_addr()
    }

    /// Serve the already-bound sockets until shutdown.
    pub async fn run(
        self,
        service_map: watch::Receiver<ServiceMap>,
        dns_faults: watch::Receiver<DnsFaultState>,
        shutdown: CancellationToken,
    ) {
        let forwarder = Arc::new(Forwarder::new(&self.config));
        let udp = serve_udp(
            Arc::clone(&self.config),
            self.udp,
            service_map.clone(),
            dns_faults.clone(),
            Arc::clone(&forwarder),
            shutdown.clone(),
        );
        let tcp = serve_tcp(
            self.config,
            self.tcp,
            service_map,
            dns_faults,
            forwarder,
            shutdown,
        );
        // Both loops normally finish only on shutdown. If either returns or
        // panics first, this combined future also ends, and Bun's outer task
        // monitor withdraws readiness by shutting the node down.
        tokio::select! {
            _ = udp => {}
            _ = tcp => {}
        }
    }
}

/// Which client addresses may resolve `.internal` service names.
///
/// The `.internal` zone exposes the cluster's internal topology, so only
/// container-reachable clients should see it: loopback (the node's own
/// resolver path) and the private ranges containers get addresses from
/// (RFC 1918 plus the CGNAT block Lima/runc bridges use). A query from a
/// public address is refused with REFUSED, never answered and never
/// forwarded — internal names must not leak to, or be probed by, the
/// outside world.
#[derive(Debug, Clone)]
pub struct SourceAcl {
    /// When true, only loopback and private-range sources are served
    /// internal answers. When false, every source is served (used only
    /// in tests that drive the parser directly).
    pub restrict_to_private: bool,
}

impl Default for SourceAcl {
    fn default() -> Self {
        Self {
            restrict_to_private: true,
        }
    }
}

impl SourceAcl {
    /// Whether `src` may resolve internal names under this ACL.
    pub fn allows(&self, src: IpAddr) -> bool {
        if !self.restrict_to_private {
            return true;
        }
        match src {
            IpAddr::V4(v4) => {
                v4.is_loopback()
                    || v4.is_private()
                    // 100.64.0.0/10 — CGNAT, used by Lima/runc bridges.
                    || (v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1]))
                    // VIP range itself, so a container reusing its resolver works.
                    || VirtualIP::is_in_vip_range(v4)
            }
            // IPv6 loopback only; the networking model is IPv4 today.
            IpAddr::V6(v6) => v6.is_loopback(),
        }
    }
}

/// Run a standalone DNS responder until its cancellation token is triggered.
///
/// This convenience entry point serves standalone users and the DNS/eBPF
/// integration tests. Bun uses [`BoundDnsResponder`] directly so socket
/// binding can participate in its startup readiness checks.
///
/// Reads the service map from a watch channel — the agent publishes a
/// snapshot whenever the map changes, so lookups here never contend
/// with the agent's event loop.
///
/// Returns an error only if the listen socket cannot be bound; once
/// serving, per-packet errors are logged and skipped, never fatal.
pub async fn run_dns_responder(
    config: DnsConfig,
    service_map: watch::Receiver<ServiceMap>,
    dns_faults: watch::Receiver<DnsFaultState>,
    shutdown: CancellationToken,
) -> Result<(), std::io::Error> {
    BoundDnsResponder::bind(config)
        .await?
        .run(service_map, dns_faults, shutdown)
        .await;
    Ok(())
}

/// Bind on the configured address and report the bound address.
///
/// Split from [`run_dns_responder`] so tests can bind port 0 and learn
/// the assigned port before sending queries.
pub async fn bind_dns_responder(
    config: &DnsConfig,
) -> Result<(Arc<UdpSocket>, SocketAddr), std::io::Error> {
    let socket = Arc::new(UdpSocket::bind(config.listen_addr).await?);
    let addr = socket.local_addr()?;
    Ok((socket, addr))
}

/// Serve DNS on an already-bound UDP socket until shutdown.
pub async fn serve(
    config: Arc<DnsConfig>,
    socket: Arc<UdpSocket>,
    service_map: watch::Receiver<ServiceMap>,
    dns_faults: watch::Receiver<DnsFaultState>,
    shutdown: CancellationToken,
) {
    let forwarder = Arc::new(Forwarder::new(&config));
    serve_udp(config, socket, service_map, dns_faults, forwarder, shutdown).await;
}

/// The UDP loop, sharing its upstream health and cache with the TCP one.
async fn serve_udp(
    config: Arc<DnsConfig>,
    socket: Arc<UdpSocket>,
    service_map: watch::Receiver<ServiceMap>,
    dns_faults: watch::Receiver<DnsFaultState>,
    forwarder: Arc<Forwarder>,
    shutdown: CancellationToken,
) {
    let forwards = Arc::new(Semaphore::new(MAX_INFLIGHT_FORWARDS));
    let shares = Arc::new(SourceShares::default());
    let mut buf = [0u8; MAX_PACKET];

    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            result = socket.recv_from(&mut buf) => {
                let (len, src) = match result {
                    Ok(pair) => pair,
                    // A single bad datagram (ICMP-induced error, truncated
                    // read) must never kill the resolver for every container
                    // on the node.
                    Err(e) => {
                        crate::diag!("onion-dns: recv error (ignored): {e}");
                        continue;
                    }
                };
                let query = buf[..len].to_vec();

                let Some((name, qtype)) = parse_query(&query) else {
                    // Malformed packets are dropped, not forwarded: we
                    // won't relay bytes we can't parse to the upstream.
                    continue;
                };

                // Bun binds only the runc gateway in production, but the
                // responder also supports explicit/wildcard test listeners.
                // Never let one become an open recursive resolver: public
                // sources are refused for internal and external names.
                if !config.source_acl.allows(src.ip()) {
                    let response = build_status_response(&query, RCODE_REFUSED);
                    let _ = socket.send_to(&response, src).await;
                    continue;
                }

                if let Some(stripped) = name.strip_suffix(".internal") {
                    let response = answer_internal(
                        &config,
                        &service_map,
                        &dns_faults,
                        &query,
                        stripped,
                        qtype,
                        src.ip(),
                    );
                    let _ = socket.send_to(&response, src).await;
                    continue;
                }

                if let Some(response) = forwarder.cached(&query).await {
                    let _ = socket.send_to(&response, src).await;
                    continue;
                }

                // Public name: forward on a task of its own so one slow
                // upstream exchange never delays other queries. The source's
                // share is taken first, so a source past it never touches
                // the node-wide slots.
                let Some(share) = shares.try_take(src.ip()) else {
                    let _ = socket.send_to(&build_status_response(&query, RCODE_SERVFAIL), src).await;
                    continue;
                };
                let Ok(permit) = Arc::clone(&forwards).try_acquire_owned() else {
                    let _ = socket.send_to(&build_status_response(&query, RCODE_SERVFAIL), src).await;
                    continue;
                };
                let socket = Arc::clone(&socket);
                let forwarder = Arc::clone(&forwarder);
                tokio::spawn(async move {
                    let _held = (permit, share);
                    let response = forwarder
                        .forward_udp(&query)
                        .await
                        .unwrap_or_else(|| build_status_response(&query, RCODE_SERVFAIL));
                    let _ = socket.send_to(&response, src).await;
                });
            }
        }
    }
}

/// Serve DNS over TCP until shutdown.
///
/// TCP exists for answers larger than a UDP datagram: a client that gets a
/// truncated (TC-bit) UDP reply retries the whole query over TCP. Each DNS
/// message is length-prefixed with a 2-byte big-endian length. Internal names
/// stay authoritative and local; external questions relay over upstream TCP.
async fn serve_tcp(
    config: Arc<DnsConfig>,
    listener: TcpListener,
    service_map: watch::Receiver<ServiceMap>,
    dns_faults: watch::Receiver<DnsFaultState>,
    forwarder: Arc<Forwarder>,
    shutdown: CancellationToken,
) {
    let clients = Arc::new(Semaphore::new(MAX_INFLIGHT_TCP));
    let shares = Arc::new(SourceShares::default());
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(pair) => pair,
                    // Out of descriptors, the connection stays queued and
                    // an immediate retry fails the same way (#2383).
                    Err(error) => {
                        crate::sesame::connection::pause_after_accept_error(&error, &shutdown)
                            .await;
                        continue;
                    }
                };
                let Some(share) = shares.try_take(peer.ip()) else {
                    continue;
                };
                let Ok(permit) = Arc::clone(&clients).try_acquire_owned() else {
                    continue;
                };
                let config = Arc::clone(&config);
                let service_map = service_map.clone();
                let dns_faults = dns_faults.clone();
                let forwarder = Arc::clone(&forwarder);
                let shutdown = shutdown.clone();
                tokio::spawn(async move {
                    let _held = (permit, share);
                    tokio::select! {
                        _ = shutdown.cancelled() => {}
                        _ = tokio::time::timeout(
                            TCP_QUERY_TIMEOUT,
                            answer_tcp_query(stream, peer, config, service_map, dns_faults, forwarder),
                        ) => {}
                    }
                });
            }
        }
    }
}

/// Read and answer one bounded DNS-over-TCP query.
async fn answer_tcp_query(
    mut stream: tokio::net::TcpStream,
    peer: SocketAddr,
    config: Arc<DnsConfig>,
    service_map: watch::Receiver<ServiceMap>,
    dns_faults: watch::Receiver<DnsFaultState>,
    forwarder: Arc<Forwarder>,
) {
    let mut len_buf = [0u8; 2];
    if stream.read_exact(&mut len_buf).await.is_err() {
        return;
    }
    let qlen = u16::from_be_bytes(len_buf) as usize;
    if qlen == 0 || qlen > UPSTREAM_BUFFER {
        return;
    }
    let mut query = vec![0u8; qlen];
    if stream.read_exact(&mut query).await.is_err() {
        return;
    }
    let Some((name, qtype)) = parse_query(&query) else {
        return;
    };
    let response = if !config.source_acl.allows(peer.ip()) {
        build_status_response(&query, RCODE_REFUSED)
    } else {
        match name.strip_suffix(".internal") {
            Some(stripped) => answer_internal(
                &config,
                &service_map,
                &dns_faults,
                &query,
                stripped,
                qtype,
                peer.ip(),
            ),
            None => match forwarder.cached(&query).await {
                Some(cached) => cached,
                None => forwarder
                    .forward_tcp(&query)
                    .await
                    .unwrap_or_else(|| build_status_response(&query, RCODE_SERVFAIL)),
            },
        }
    };
    let mut framed = Vec::with_capacity(response.len() + 2);
    framed.extend_from_slice(&(response.len() as u16).to_be_bytes());
    framed.extend_from_slice(&response);
    let _ = stream.write_all(&framed).await;
}

/// Answer a query for a name under `.internal`.
///
/// Enforces the source ACL first: a client outside the container-reachable
/// ranges gets REFUSED, so the internal topology never leaks. The name is
/// then resolved namespace-aware: `<app>.<namespace>` targets that exact
/// service, while a bare `<app>` requires the runtime-owned source namespace.
///
/// Authoritative: resolves A queries from the service map, returns an
/// empty NOERROR for AAAA on known names (we only have IPv4 VIPs),
/// NOTIMP for other query types, and NXDOMAIN for unknown names.
/// Never forwarded — internal names must not leak upstream.
///
/// A Smoker `DnsNxdomain` fault against the queried app forces NXDOMAIN
/// even for a name that would otherwise resolve. That's the whole point
/// of the fault — make an operator prove their service tolerates its
/// dependency's name going dark — so it's checked before the service map.
#[allow(clippy::too_many_arguments)]
fn answer_internal(
    config: &DnsConfig,
    service_map: &watch::Receiver<ServiceMap>,
    dns_faults: &watch::Receiver<DnsFaultState>,
    query: &[u8],
    stripped: &str,
    qtype: u16,
    src: IpAddr,
) -> Vec<u8> {
    if !config.source_acl.allows(src) {
        return build_status_response(query, RCODE_REFUSED);
    }

    // Copied out in one statement, so this borrow ends before the fault and
    // service-map borrows below: never two watch borrows at once (#2045).
    let namespace = config
        .source_namespaces
        .borrow()
        .namespace(src)
        .map(str::to_owned);
    let Some(service_id) = service_id_for(stripped, namespace.as_deref()) else {
        // A name with more labels than `<app>.<namespace>` can't exist, and
        // saying so lets a resolver walking its search list try the next
        // suffix (`redis.default` → `redis.default.<ns>.internal` first).
        // A short name from an unidentified source stays REFUSED.
        let rcode = if stripped.contains('.') {
            RCODE_NXDOMAIN
        } else {
            RCODE_REFUSED
        };
        return build_status_response(query, rcode);
    };

    // Retain the namespace chosen above when checking fault ownership.
    let now_ns = crate::smoker::types::monotonic_now_ns();
    if dns_faults.borrow().is_faulted(&service_id, now_ns) {
        return build_status_response(query, RCODE_NXDOMAIN);
    }

    let vip = service_map.borrow().resolve(&service_id).map(|e| e.vip);
    match (vip, qtype) {
        (Some(vip), QTYPE_A) => build_a_response(query, vip),
        // The name exists but only as IPv4: empty NOERROR tells the
        // client "no AAAA records" without denying the name.
        (Some(_), QTYPE_AAAA) => build_status_response(query, 0),
        (Some(_), _) => build_status_response(query, RCODE_NOTIMP),
        (None, _) => build_status_response(query, RCODE_NXDOMAIN),
    }
}

/// The `/etc/resolv.conf` a container in `namespace` gets.
///
/// The search list makes Kubernetes-style names work: `redis` tries
/// `redis.<namespace>.internal` and then `redis.internal`, and
/// `redis.default` tries `redis.default.<namespace>.internal` (NXDOMAIN)
/// and then `redis.default.internal`. `ndots:2` sends names with fewer than
/// two dots through the list first, so those short forms never leak to the
/// upstream resolver; `api.example.com` still goes straight out. Kubernetes
/// uses `ndots:5`, which costs every external lookup several misses.
pub fn container_resolv_conf(nameserver: Ipv4Addr, namespace: Option<&str>) -> String {
    let search = match namespace {
        Some(namespace) => format!("{namespace}.internal internal"),
        None => "internal".to_string(),
    };
    format!("nameserver {nameserver}\nsearch {search}\noptions ndots:2\n")
}

/// Resolve qualified names directly and short names only with a source identity.
fn service_id_for(stripped: &str, namespace: Option<&str>) -> Option<ServiceId> {
    match stripped.split_once('.') {
        Some((app, namespace))
            if !app.is_empty() && !namespace.is_empty() && !namespace.contains('.') =>
        {
            Some(ServiceId::new(namespace, app))
        }
        Some(_) => None,
        None if !stripped.is_empty() => {
            namespace.map(|namespace| ServiceId::new(namespace, stripped))
        }
        None => None,
    }
}

/// How many forward slots or TCP tasks each source address holds.
///
/// A [`SourceShare`] gives its slot back when it's dropped, whichever way
/// the task holding it ends.
#[derive(Debug, Default)]
struct SourceShares {
    // A std mutex, not tokio's: `SourceShare::drop` is synchronous and
    // can't await. The lock is held only to change one counter.
    held: std::sync::Mutex<HashMap<IpAddr, usize>>,
}

impl SourceShares {
    /// Take one of `source`'s slots, or `None` when it already holds its
    /// share.
    fn try_take(self: &Arc<Self>, source: IpAddr) -> Option<SourceShare> {
        let mut held = self
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = held.entry(source).or_default();
        if *count >= MAX_SHARE_PER_SOURCE {
            return None;
        }
        *count += 1;
        Some(SourceShare {
            shares: Arc::clone(self),
            source,
        })
    }
}

/// One slot of a source's share, given back on drop.
#[derive(Debug)]
struct SourceShare {
    shares: Arc<SourceShares>,
    source: IpAddr,
}

impl Drop for SourceShare {
    fn drop(&mut self) {
        let mut held = self
            .shares
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(count) = held.get_mut(&self.source) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                held.remove(&self.source);
            }
        }
    }
}

/// Forwards external questions upstream, remembering which upstreams
/// recently failed and keeping recent positive answers.
///
/// One `Forwarder` serves both the UDP and the TCP loop, so a dead
/// upstream learned over one transport is skipped on the other.
#[derive(Debug)]
struct Forwarder {
    upstreams: Vec<SocketAddr>,
    timeout: Duration,
    /// The reference point for `failed_at`.
    started: Instant,
    /// Per upstream, when it last failed to answer, as milliseconds after
    /// `started` plus one; 0 means it answered last time. Atomics, so
    /// concurrent forwards read and update them without a lock.
    failed_at: Vec<AtomicU64>,
    cache: Mutex<AnswerCache>,
}

impl Forwarder {
    fn new(config: &DnsConfig) -> Self {
        Self {
            upstreams: config.upstreams.clone(),
            timeout: config.upstream_timeout,
            started: Instant::now(),
            failed_at: config.upstreams.iter().map(|_| AtomicU64::new(0)).collect(),
            cache: Mutex::new(AnswerCache::default()),
        }
    }

    /// The upstreams to try, in configured order, except that one which
    /// failed in the last [`UPSTREAM_FAILURE_MEMORY`] goes after the rest.
    /// A failed upstream is still tried: it may be the only one left.
    fn upstream_order(&self) -> Vec<usize> {
        let now = self.elapsed_ms();
        let memory = UPSTREAM_FAILURE_MEMORY.as_millis() as u64;
        let recently_failed = |index: &usize| {
            let failed_at = self.failed_at[*index].load(Ordering::Relaxed);
            failed_at != 0 && now.saturating_sub(failed_at - 1) < memory
        };
        let (failed, healthy): (Vec<usize>, Vec<usize>) =
            (0..self.upstreams.len()).partition(recently_failed);
        healthy.into_iter().chain(failed).collect()
    }

    fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn record(&self, index: usize, answered: bool) {
        let value = if answered { 0 } else { self.elapsed_ms() + 1 };
        self.failed_at[index].store(value, Ordering::Relaxed);
    }

    /// A cached answer to `query`, carrying its transaction ID and question.
    async fn cached(&self, query: &[u8]) -> Option<Vec<u8>> {
        self.cache.lock().await.answer(query)
    }

    /// Forward over UDP and return the first reply. `None` means no
    /// upstream answered in time.
    async fn forward_udp(&self, query: &[u8]) -> Option<Vec<u8>> {
        for index in self.upstream_order() {
            let reply = forward_upstream(query, self.upstreams[index], self.timeout).await;
            self.record(index, reply.is_some());
            if let Some(reply) = reply {
                self.cache.lock().await.store(query, &reply);
                return Some(reply);
            }
        }
        None
    }

    /// Forward over TCP and return the first reply. TCP answers aren't
    /// cached: they may be too large for a UDP client.
    async fn forward_tcp(&self, query: &[u8]) -> Option<Vec<u8>> {
        for index in self.upstream_order() {
            let reply = forward_upstream_tcp(query, self.upstreams[index], self.timeout).await;
            self.record(index, reply.is_some());
            if reply.is_some() {
                return reply;
            }
        }
        None
    }
}

/// What a cached answer was asked: the lowercased name, the type, and
/// whether the client sent EDNS (with its DNSSEC-OK bit). A client without
/// EDNS must never get an answer sized for one with it.
type CacheKey = (String, u16, Option<bool>);

/// A small cache of positive external answers.
///
/// Only a complete NOERROR answer with at least one record and a non-zero
/// TTL is kept, for its smallest TTL capped at [`CACHE_MAX_TTL_SECS`].
/// Negative answers (NXDOMAIN, empty NOERROR) and failures always go
/// upstream again.
#[derive(Debug, Default)]
struct AnswerCache {
    entries: HashMap<CacheKey, CachedAnswer>,
}

#[derive(Debug)]
struct CachedAnswer {
    message: Message,
    stored: Instant,
    expires: Instant,
}

fn cache_key(query: &Message) -> Option<CacheKey> {
    let question = query.queries.first()?;
    Some((
        question.name.to_ascii().to_ascii_lowercase(),
        question.query_type.into(),
        query.edns.as_ref().map(|edns| edns.flags().dnssec_ok),
    ))
}

impl AnswerCache {
    fn answer(&mut self, query: &[u8]) -> Option<Vec<u8>> {
        let query = decode_query(query)?;
        let key = cache_key(&query)?;
        let now = Instant::now();
        let entry = self.entries.get(&key)?;
        if now >= entry.expires {
            self.entries.remove(&key);
            return None;
        }
        let aged = now.duration_since(entry.stored).as_secs() as u32;
        let mut message = entry.message.clone();
        message.metadata.id = query.metadata.id;
        message.metadata.recursion_desired = query.metadata.recursion_desired;
        // The client's own spelling: a resolver that randomises the case of
        // its question checks the echo.
        message.queries = query.queries;
        for record in message
            .answers
            .iter_mut()
            .chain(message.authorities.iter_mut())
            .chain(message.additionals.iter_mut())
        {
            record.ttl = record.ttl.saturating_sub(aged);
        }
        message.to_vec().ok()
    }

    fn store(&mut self, query: &[u8], reply: &[u8]) {
        if reply.len() > MAX_PACKET {
            return;
        }
        let (Some(query), Ok(mut message)) = (decode_query(query), Message::from_vec(reply)) else {
            return;
        };
        let Some(key) = cache_key(&query) else {
            return;
        };
        if message.metadata.response_code != ResponseCode::NoError
            || message.metadata.truncation
            || message.answers.is_empty()
            || message.signature.is_some()
        {
            return;
        }
        let ttl = message
            .answers
            .iter()
            .chain(message.authorities.iter())
            .chain(message.additionals.iter())
            .map(|record| record.ttl)
            .min()
            .unwrap_or(0)
            .min(CACHE_MAX_TTL_SECS);
        if ttl == 0 {
            return;
        }
        let now = Instant::now();
        if self.entries.len() >= CACHE_CAPACITY {
            self.entries.retain(|_, entry| entry.expires > now);
            if self.entries.len() >= CACHE_CAPACITY {
                return;
            }
        }
        for record in message
            .answers
            .iter_mut()
            .chain(message.authorities.iter_mut())
            .chain(message.additionals.iter_mut())
        {
            record.ttl = record.ttl.min(ttl);
        }
        self.entries.insert(
            key,
            CachedAnswer {
                message,
                stored: now,
                expires: now + Duration::from_secs(u64::from(ttl)),
            },
        );
    }
}

/// Forward a query to one upstream resolver and return its reply.
///
/// Uses a fresh connected socket per query, so replies from any other
/// address are rejected by the kernel, and validates that the reply's
/// transaction ID matches the query (anti-spoofing). `None` means
/// timeout or error — the caller sends SERVFAIL.
async fn forward_upstream(
    query: &[u8],
    upstream: SocketAddr,
    timeout: Duration,
) -> Option<Vec<u8>> {
    // Bind the same address family as the upstream (O11). A hardcoded
    // `0.0.0.0:0` cannot reach an IPv6 resolver at all, so every non-
    // `.internal` query SERVFAILed on a v6-only network — a failure mode
    // that looks like "DNS is broken" rather than "your upstream is v6".
    let bind: SocketAddr = if upstream.is_ipv6() {
        "[::]:0".parse().ok()?
    } else {
        "0.0.0.0:0".parse().ok()?
    };
    let socket = UdpSocket::bind(bind).await.ok()?;
    socket.connect(upstream).await.ok()?;
    socket.send(query).await.ok()?;

    let mut reply_buf = [0u8; UPSTREAM_BUFFER];
    let deadline = tokio::time::Instant::now() + timeout;

    // Loop: a reply with the wrong transaction ID is a spoof attempt
    // or a stale packet; keep waiting for the real one until deadline.
    loop {
        let remaining = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .filter(|d| !d.is_zero())?;
        let n = tokio::time::timeout(remaining, socket.recv(&mut reply_buf))
            .await
            .ok()?
            .ok()?;
        if n >= 2 && reply_buf[..2] == query[..2] {
            let mut reply = reply_buf[..n].to_vec();
            // A reply that fills our whole buffer was probably cut off
            // mid-packet; set TC so the client retries over TCP.
            if n == UPSTREAM_BUFFER && reply.len() > 2 {
                reply[2] |= 0x02;
            }
            return Some(reply);
        }
    }
}

/// Relay one validated external question over a deadline-bounded TCP exchange.
async fn forward_upstream_tcp(
    query: &[u8],
    upstream: SocketAddr,
    timeout: Duration,
) -> Option<Vec<u8>> {
    let expected = decode_query(query)?;
    tokio::time::timeout(timeout, async {
        let mut stream = tokio::net::TcpStream::connect(upstream).await.ok()?;
        stream
            .write_all(&(query.len() as u16).to_be_bytes())
            .await
            .ok()?;
        stream.write_all(query).await.ok()?;
        loop {
            let length = stream.read_u16().await.ok()? as usize;
            if length < 12 {
                return None;
            }
            // TCP DNS has a 16-bit frame length. Don't apply the UDP buffer
            // cap: recovering a larger answer is why the client chose TCP.
            let mut reply = vec![0; length];
            stream.read_exact(&mut reply).await.ok()?;
            let mut decoder = BinDecoder::new(&reply);
            let response = Message::read(&mut decoder).ok()?;
            if decoder.is_empty()
                && response.metadata.message_type == MessageType::Response
                && response.metadata.op_code == expected.metadata.op_code
                && response.metadata.id == expected.metadata.id
                && response.queries == expected.queries
            {
                return Some(reply);
            }
        }
    })
    .await
    .ok()?
}

/// Parse the query name and QTYPE from a DNS packet.
///
/// Returns the name as a lowercase dotted string, or `None` if the
/// packet is malformed.
/// Decode the complete packet before admitting its one Internet-class question.
/// The codec owns name lengths, compression and record boundaries; Onion owns
/// which operations and service-name representations it supports.
pub(crate) fn decode_query(packet: &[u8]) -> Option<Message> {
    if packet.len() < 12 || packet[3] & 0x40 != 0 {
        return None;
    }
    let mut decoder = BinDecoder::new(packet);
    let message = Message::read(&mut decoder).ok()?;
    if !decoder.is_empty()
        || message.metadata.message_type != MessageType::Query
        || message.metadata.op_code != OpCode::Query
        || message.metadata.response_code != ResponseCode::NoError
        || message.metadata.truncation
        || message.queries.len() != 1
        || !message.answers.is_empty()
        || !message.authorities.is_empty()
        || !message.additionals.is_empty()
        || message.signature.is_some()
        || message
            .edns
            .as_ref()
            .is_some_and(|edns| edns.version() != 0)
    {
        return None;
    }
    let question = &message.queries[0];
    if question.query_class != DNSClass::IN
        || question.name.is_root()
        // A literal dot is part of one DNS label, never a namespace separator.
        || question.name.iter().any(|label| label.contains(&b'.'))
    {
        return None;
    }
    Some(message)
}

pub(crate) fn parse_query(packet: &[u8]) -> Option<(String, u16)> {
    let message = decode_query(packet)?;
    let question = &message.queries[0];
    Some((
        question
            .name
            .to_ascii()
            .trim_end_matches('.')
            .to_ascii_lowercase(),
        question.query_type.into(),
    ))
}

/// Encode a bounded answer with a validated question and optional EDNS0.
fn build_response(query: &[u8], rcode: u8, vip: Option<VirtualIP>) -> Vec<u8> {
    let Some(query) = decode_query(query) else {
        return Vec::new();
    };
    let mut response = Message::response(query.metadata.id, OpCode::Query);
    response.metadata.authoritative = true;
    response.metadata.recursion_desired = query.metadata.recursion_desired;
    response.metadata.response_code = ResponseCode::from(0, rcode);
    if let Some(vip) = vip {
        response.add_answer(Record::from_rdata(
            query.queries[0].name.clone(),
            0,
            RData::A(A(vip.0)),
        ));
    }
    response.queries = query.queries;
    if query.edns.is_some() {
        let mut edns = hickory_proto::op::Edns::new();
        edns.set_max_payload(MAX_PACKET as u16);
        response.set_edns(edns);
    }
    response.to_vec().unwrap_or_else(|error| {
        crate::diag!("onion-dns: cannot encode response: {error}");
        Vec::new()
    })
}

/// Build an authoritative, zero-TTL IPv4 answer.
pub(crate) fn build_a_response(query: &[u8], vip: VirtualIP) -> Vec<u8> {
    build_response(query, 0, Some(vip))
}

/// Build an authoritative answerless response with the given RCODE.
pub(crate) fn build_status_response(query: &[u8], rcode: u8) -> Vec<u8> {
    build_response(query, rcode, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn build_dns_query_typed(name: &str, qtype: u16) -> Vec<u8> {
        let mut packet = Vec::new();

        // Header: ID=0x1234, flags=standard query
        packet.extend_from_slice(&[0x12, 0x34]); // ID
        packet.extend_from_slice(&[0x01, 0x00]); // flags: RD=1
        packet.extend_from_slice(&[0x00, 0x01]); // QDCOUNT=1
        packet.extend_from_slice(&[0x00, 0x00]); // ANCOUNT=0
        packet.extend_from_slice(&[0x00, 0x00]); // NSCOUNT=0
        packet.extend_from_slice(&[0x00, 0x00]); // ARCOUNT=0

        // Question: encode name as DNS labels
        for label in name.split('.') {
            packet.push(label.len() as u8);
            packet.extend_from_slice(label.as_bytes());
        }
        packet.push(0x00); // end of name

        packet.extend_from_slice(&qtype.to_be_bytes());
        packet.extend_from_slice(&[0x00, 0x01]); // IN

        packet
    }

    fn build_dns_query(name: &str) -> Vec<u8> {
        build_dns_query_typed(name, QTYPE_A)
    }

    #[test]
    fn parse_simple_name() {
        let query = build_dns_query("redis.internal");
        let (name, qtype) = parse_query(&query).unwrap();
        assert_eq!(name, "redis.internal");
        assert_eq!(qtype, QTYPE_A);
    }

    #[test]
    fn parse_name_case_insensitive() {
        let query = build_dns_query("Redis.INTERNAL");
        let (name, _) = parse_query(&query).unwrap();
        assert_eq!(name, "redis.internal");
    }

    #[test]
    fn parse_aaaa_qtype() {
        let query = build_dns_query_typed("redis.internal", QTYPE_AAAA);
        let (_, qtype) = parse_query(&query).unwrap();
        assert_eq!(qtype, QTYPE_AAAA);
    }

    #[test]
    fn parse_non_internal_name() {
        let query = build_dns_query("api.stripe.com");
        let (name, _) = parse_query(&query).unwrap();
        assert_eq!(name, "api.stripe.com");
    }

    #[test]
    fn parse_malformed_returns_none() {
        let packet = vec![0u8; 5]; // too short
        assert!(parse_query(&packet).is_none());
    }

    #[test]
    fn parse_query_without_qtype_returns_none() {
        let mut query = build_dns_query("redis.internal");
        query.truncate(query.len() - 4); // drop QTYPE + QCLASS
        assert!(parse_query(&query).is_none());
    }

    #[test]
    fn build_response_has_correct_id() {
        let query = build_dns_query("redis.internal");
        let vip = VirtualIP(Ipv4Addr::new(127, 128, 0, 3));
        let response = build_a_response(&query, vip);

        assert_eq!(response[0], 0x12);
        assert_eq!(response[1], 0x34);
    }

    #[test]
    fn build_response_has_answer() {
        let query = build_dns_query("redis.internal");
        let vip = VirtualIP(Ipv4Addr::new(127, 128, 0, 3));
        let response = build_a_response(&query, vip);

        // ANCOUNT should be 1
        assert_eq!(response[6], 0x00);
        assert_eq!(response[7], 0x01);

        // Response should end with the VIP bytes
        let len = response.len();
        assert_eq!(&response[len - 4..], &[127, 128, 0, 3]);
    }

    #[test]
    fn build_response_is_authoritative() {
        let query = build_dns_query("redis.internal");
        let vip = VirtualIP(Ipv4Addr::new(127, 128, 0, 3));
        let response = build_a_response(&query, vip);

        // Flags byte: QR=1, AA=1
        assert_eq!(response[2] & 0x84, 0x84);
    }

    #[test]
    fn status_response_carries_rcode_and_no_answers() {
        let query = build_dns_query("ghost.internal");
        let response = build_status_response(&query, RCODE_NXDOMAIN);

        assert_eq!(&response[..2], &[0x12, 0x34]); // ID copied
        assert_eq!(response[3] & 0x0F, RCODE_NXDOMAIN);
        assert_eq!(&response[6..8], &[0x00, 0x00]); // ANCOUNT=0
    }

    #[test]
    fn internal_suffix_detection() {
        let query = build_dns_query("redis.internal");
        let (name, _) = parse_query(&query).unwrap();
        assert!(name.ends_with(".internal"));
        assert_eq!(name.strip_suffix(".internal"), Some("redis"));
    }

    #[test]
    fn non_internal_not_intercepted() {
        let query = build_dns_query("google.com");
        let (name, _) = parse_query(&query).unwrap();
        assert!(!name.ends_with(".internal"));
    }

    /// A test config that serves every source (the ACL is exercised
    /// separately), resolving bare names in `default`.
    fn test_config() -> DnsConfig {
        DnsConfig {
            source_namespaces: watch::channel(DnsSourceNamespaces::from_bindings([(
                LOOPBACK,
                "default".into(),
            )]))
            .1,
            source_acl: SourceAcl {
                restrict_to_private: false,
            },
            ..DnsConfig::default()
        }
    }

    const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    /// A receiver carrying no active DNS faults (the normal case).
    fn no_dns_faults() -> watch::Receiver<DnsFaultState> {
        watch::channel(DnsFaultState::default()).1
    }

    #[test]
    fn service_id_for_qualified_name() {
        let id = service_id_for("api.payments", None).unwrap();
        assert_eq!(id.namespace, "payments");
        assert_eq!(id.name, "api");
    }

    #[test]
    fn service_id_for_bare_name_uses_source_namespace() {
        let id = service_id_for("api", Some("team-b")).unwrap();
        assert_eq!(id.namespace, "team-b");
        assert_eq!(id.name, "api");
    }

    #[test]
    fn answer_internal_resolves_qualified_name_to_vip() {
        let mut map = ServiceMap::new();
        map.register_app("redis", "default", 6379, None).unwrap();
        let vip = map
            .resolve(&ServiceId::new("default", "redis"))
            .unwrap()
            .vip;
        let (_tx, rx) = watch::channel(map);

        let query = build_dns_query("redis.default.internal");
        let response = answer_internal(
            &test_config(),
            &rx,
            &no_dns_faults(),
            &query,
            "redis.default",
            QTYPE_A,
            LOOPBACK,
        );
        let len = response.len();
        assert_eq!(&response[len - 4..], &vip.0.octets());
    }

    #[test]
    fn short_names_keep_two_simultaneous_callers_in_their_own_namespaces() {
        let mut map = ServiceMap::new();
        let red = map.register_app("redis", "red", 6379, None).unwrap();
        let blue = map.register_app("redis", "blue", 6379, None).unwrap();
        let (_map_tx, map_rx) = watch::channel(map);
        let mut config = test_config();
        config.source_namespaces = watch::channel(DnsSourceNamespaces::from_bindings([
            ("10.3.0.2".parse().unwrap(), "red".into()),
            ("10.3.0.3".parse().unwrap(), "blue".into()),
        ]))
        .1;
        let query = build_dns_query("redis.internal");
        for (source, vip) in [("10.3.0.2", red), ("10.3.0.3", blue)] {
            let response = answer_internal(
                &config,
                &map_rx,
                &no_dns_faults(),
                &query,
                "redis",
                QTYPE_A,
                source.parse().unwrap(),
            );
            assert_eq!(response[3] & 0xf, 0);
            assert_eq!(&response[response.len() - 4..], &vip.0.octets());
        }
    }

    #[test]
    fn container_resolv_conf_searches_its_namespace_then_the_cluster() {
        let nameserver = Ipv4Addr::new(10, 0, 0, 1);
        assert_eq!(
            container_resolv_conf(nameserver, Some("payments")),
            "nameserver 10.0.0.1\nsearch payments.internal internal\noptions ndots:2\n"
        );
        assert_eq!(
            container_resolv_conf(nameserver, None),
            "nameserver 10.0.0.1\nsearch internal\noptions ndots:2\n"
        );
    }

    /// Z1.2: a resolver walking the container's search list asks for
    /// `redis.default.<ns>.internal` before `redis.default.internal`. That
    /// name can't exist, and only NXDOMAIN makes glibc and musl move on to
    /// the next suffix; REFUSED stops the search.
    #[test]
    fn names_with_too_many_labels_are_nxdomain_so_search_lists_continue() {
        let mut map = ServiceMap::new();
        map.register_app("redis", "default", 6379, None).unwrap();
        let (_tx, rx) = watch::channel(map);
        let mut config = test_config();
        config.source_namespaces = watch::channel(DnsSourceNamespaces::from_bindings([(
            "10.3.0.2".parse().unwrap(),
            "default".into(),
        )]))
        .1;
        let query = build_dns_query("redis.default.default.internal");
        let response = answer_internal(
            &config,
            &rx,
            &no_dns_faults(),
            &query,
            "redis.default.default",
            QTYPE_A,
            "10.3.0.2".parse().unwrap(),
        );
        assert_eq!(response[3] & 0x0f, RCODE_NXDOMAIN);
    }

    #[test]
    fn unknown_source_cannot_resolve_a_short_name_in_the_nodes_namespace() {
        let mut map = ServiceMap::new();
        map.register_app("redis", "default", 6379, None).unwrap();
        let (_tx, rx) = watch::channel(map);
        let query = build_dns_query("redis.internal");
        let response = answer_internal(
            &DnsConfig::default(),
            &rx,
            &no_dns_faults(),
            &query,
            "redis",
            QTYPE_A,
            "10.3.0.12".parse().unwrap(),
        );
        assert_eq!(response[3] & 0x0f, RCODE_REFUSED);
    }

    #[test]
    fn answer_internal_bare_name_resolves_in_identified_namespace() {
        let mut map = ServiceMap::new();
        map.register_app("redis", "default", 6379, None).unwrap();
        let vip = map
            .resolve(&ServiceId::new("default", "redis"))
            .unwrap()
            .vip;
        let (_tx, rx) = watch::channel(map);

        let query = build_dns_query("redis.internal");
        let response = answer_internal(
            &test_config(),
            &rx,
            &no_dns_faults(),
            &query,
            "redis",
            QTYPE_A,
            LOOPBACK,
        );
        let len = response.len();
        assert_eq!(&response[len - 4..], &vip.0.octets());
    }

    #[test]
    fn answer_internal_qualified_names_resolve_each_namespace_independently() {
        // The D3/codex-M1 regression, at the DNS layer: `api` exists in two
        // namespaces and each qualified query resolves to its own VIP.
        let mut map = ServiceMap::new();
        map.register_app("api", "default", 3000, None).unwrap();
        map.register_app("api", "payments", 3000, None).unwrap();
        let default_vip = map.resolve(&ServiceId::new("default", "api")).unwrap().vip;
        let payments_vip = map.resolve(&ServiceId::new("payments", "api")).unwrap().vip;
        assert_ne!(default_vip, payments_vip);
        let (_tx, rx) = watch::channel(map);

        let faults = no_dns_faults();
        let q1 = build_dns_query("api.default.internal");
        let r1 = answer_internal(
            &test_config(),
            &rx,
            &faults,
            &q1,
            "api.default",
            QTYPE_A,
            LOOPBACK,
        );
        assert_eq!(&r1[r1.len() - 4..], &default_vip.0.octets());

        let q2 = build_dns_query("api.payments.internal");
        let r2 = answer_internal(
            &test_config(),
            &rx,
            &faults,
            &q2,
            "api.payments",
            QTYPE_A,
            LOOPBACK,
        );
        assert_eq!(&r2[r2.len() - 4..], &payments_vip.0.octets());
    }

    #[test]
    fn answer_internal_refuses_non_container_source() {
        let mut map = ServiceMap::new();
        map.register_app("redis", "default", 6379, None).unwrap();
        let (_tx, rx) = watch::channel(map);

        // A public source address must be REFUSED, never answered — even for
        // a name that exists.
        let public = IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8));
        let config = DnsConfig::default(); // restrict_to_private = true
        let query = build_dns_query("redis.internal");
        let response = answer_internal(
            &config,
            &rx,
            &no_dns_faults(),
            &query,
            "redis",
            QTYPE_A,
            public,
        );
        assert_eq!(response[3] & 0x0F, RCODE_REFUSED);
    }

    #[test]
    fn source_acl_allows_private_and_loopback_rejects_public() {
        let acl = SourceAcl::default();
        assert!(acl.allows(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(acl.allows(IpAddr::V4(Ipv4Addr::new(10, 0, 2, 2))));
        assert!(acl.allows(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5))));
        assert!(acl.allows(IpAddr::V4(Ipv4Addr::new(100, 88, 0, 1)))); // CGNAT
        assert!(!acl.allows(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(!acl.allows(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
    }

    #[test]
    fn answer_internal_unknown_name_is_nxdomain() {
        let (_tx, rx) = watch::channel(ServiceMap::new());
        let query = build_dns_query("ghost.internal");
        let response = answer_internal(
            &test_config(),
            &rx,
            &no_dns_faults(),
            &query,
            "ghost",
            QTYPE_A,
            LOOPBACK,
        );
        assert_eq!(response[3] & 0x0F, RCODE_NXDOMAIN);
    }

    #[test]
    fn answer_internal_aaaa_on_known_name_is_empty_noerror() {
        let mut map = ServiceMap::new();
        map.register_app("redis", "default", 6379, None).unwrap();
        let (_tx, rx) = watch::channel(map);

        let query = build_dns_query_typed("redis.internal", QTYPE_AAAA);
        let response = answer_internal(
            &test_config(),
            &rx,
            &no_dns_faults(),
            &query,
            "redis",
            QTYPE_AAAA,
            LOOPBACK,
        );
        assert_eq!(response[3] & 0x0F, 0, "expected NOERROR");
        assert_eq!(&response[6..8], &[0x00, 0x00], "expected no answers");
    }

    #[test]
    fn answer_internal_unsupported_qtype_is_notimp() {
        let mut map = ServiceMap::new();
        map.register_app("redis", "default", 6379, None).unwrap();
        let (_tx, rx) = watch::channel(map);

        let query = build_dns_query_typed("redis.internal", 15); // MX
        let response = answer_internal(
            &test_config(),
            &rx,
            &no_dns_faults(),
            &query,
            "redis",
            15,
            LOOPBACK,
        );
        assert_eq!(response[3] & 0x0F, RCODE_NOTIMP);
    }

    #[test]
    fn overlapping_dns_owners_keep_the_latest_expiry_independent_of_order() {
        let service = ServiceId::new("red", "redis");
        for expiries in [[10, 20], [20, 10]] {
            let state =
                DnsFaultState::from_faults(expiries.map(|expiry| (service.clone(), expiry)));
            assert!(state.is_faulted(&service, 15));
            assert!(!state.is_faulted(&service, 20));
            assert!(!state.is_faulted(&ServiceId::new("blue", "redis"), 15));
        }
        let state = DnsFaultState::from_faults([(service.clone(), 0), (service.clone(), 20)]);
        assert!(state.is_faulted(&service, u64::MAX));
    }

    #[test]
    fn dns_nxdomain_fault_forces_nxdomain_for_the_targeted_service() {
        // Two services that both normally resolve; the fault targets only
        // `redis`. `redis` must go NXDOMAIN while `api` still resolves.
        let mut map = ServiceMap::new();
        map.register_app("redis", "default", 6379, None).unwrap();
        map.register_app("api", "default", 3000, None).unwrap();
        let api_vip = map.resolve(&ServiceId::new("default", "api")).unwrap().vip;
        let (_map_tx, map_rx) = watch::channel(map);

        // No expiry (0) — the fault is live until cleared.
        let (_fault_tx, fault_rx) = watch::channel(DnsFaultState::from_faults([(
            ServiceId::new("default", "redis"),
            0,
        )]));

        let redis_query = build_dns_query("redis.internal");
        let redis_resp = answer_internal(
            &test_config(),
            &map_rx,
            &fault_rx,
            &redis_query,
            "redis",
            QTYPE_A,
            LOOPBACK,
        );
        assert_eq!(
            redis_resp[3] & 0x0F,
            RCODE_NXDOMAIN,
            "faulted service must return NXDOMAIN even though it resolves to a VIP"
        );

        let api_query = build_dns_query("api.internal");
        let api_resp = answer_internal(
            &test_config(),
            &map_rx,
            &fault_rx,
            &api_query,
            "api",
            QTYPE_A,
            LOOPBACK,
        );
        assert_eq!(
            &api_resp[api_resp.len() - 4..],
            &api_vip.0.octets(),
            "a service the fault doesn't target must still resolve"
        );
    }

    #[test]
    fn dns_nxdomain_fault_is_reversed_on_clear_and_expiry() {
        let mut map = ServiceMap::new();
        map.register_app("redis", "default", 6379, None).unwrap();
        let vip = map
            .resolve(&ServiceId::new("default", "redis"))
            .unwrap()
            .vip;
        let (_map_tx, map_rx) = watch::channel(map);

        let query = build_dns_query("redis.internal");
        let resolves = |fault_rx: &watch::Receiver<DnsFaultState>| {
            let resp = answer_internal(
                &test_config(),
                &map_rx,
                fault_rx,
                &query,
                "redis",
                QTYPE_A,
                LOOPBACK,
            );
            resp[resp.len() - 4..] == vip.0.octets()
        };

        // Clear: the agent publishes an empty state, and the service resolves
        // again immediately.
        let (fault_tx, fault_rx) = watch::channel(DnsFaultState::from_faults([(
            ServiceId::new("default", "redis"),
            0,
        )]));
        assert!(!resolves(&fault_rx), "fault active — should not resolve");
        fault_tx.send(DnsFaultState::default()).unwrap();
        assert!(
            resolves(&fault_rx),
            "after clear the service resolves again"
        );

        // Expiry: an entry whose deadline has already passed is ignored even
        // if a publish is missed. `1` ns is comfortably in the past for the
        // monotonic clock (which reads seconds-since-boot).
        let (_expired_tx, expired_rx) = watch::channel(DnsFaultState::from_faults([(
            ServiceId::new("default", "redis"),
            1,
        )]));
        assert!(
            resolves(&expired_rx),
            "an expired fault must not keep the name dark"
        );
    }

    /// O11: the forward socket was hardcoded to `0.0.0.0:0`, so an IPv6
    /// upstream was unreachable and every non-`.internal` query SERVFAILed.
    /// Stand up a real v6 upstream and prove the forward gets there.
    #[tokio::test]
    async fn upstream_forwarding_reaches_an_ipv6_resolver() {
        let upstream = match UdpSocket::bind("[::1]:0").await {
            Ok(socket) => socket,
            // Some sandboxes have no IPv6 loopback; the fix is still
            // exercised by the v4 path below.
            Err(_) => return,
        };
        let upstream_addr = upstream.local_addr().unwrap();

        // Echo the query back with the same transaction id, which is all
        // `forward_upstream` checks before returning it.
        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            if let Ok((len, from)) = upstream.recv_from(&mut buf).await {
                let _ = upstream.send_to(&buf[..len], from).await;
            }
        });

        let query = vec![0xAB, 0xCD, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        let reply = forward_upstream(&query, upstream_addr, Duration::from_secs(2)).await;
        assert_eq!(
            reply.as_deref(),
            Some(query.as_slice()),
            "an IPv6 upstream was unreachable"
        );
    }

    #[tokio::test]
    async fn upstream_forwarding_still_reaches_an_ipv4_resolver() {
        let upstream = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            if let Ok((len, from)) = upstream.recv_from(&mut buf).await {
                let _ = upstream.send_to(&buf[..len], from).await;
            }
        });

        let query = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        let reply = forward_upstream(&query, upstream_addr, Duration::from_secs(2)).await;
        assert_eq!(reply.as_deref(), Some(query.as_slice()));
    }
    async fn tcp_lookup(address: SocketAddr, query: &[u8]) -> Vec<u8> {
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        stream
            .write_all(&(query.len() as u16).to_be_bytes())
            .await
            .unwrap();
        stream.write_all(query).await.unwrap();
        let length = stream.read_u16().await.unwrap() as usize;
        let mut response = vec![0; length];
        stream.read_exact(&mut response).await.unwrap();
        response
    }

    #[tokio::test]
    async fn external_tcp_dns_relays_direct_queries_and_truncated_udp_retries() {
        // The TCP port's UDP twin can already be some parallel test's
        // socket, so draw pairs until one has both halves free.
        let mut pair = None;
        for _ in 0..64 {
            let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
            if let Ok(udp) = UdpSocket::bind(tcp.local_addr().unwrap()).await {
                pair = Some((tcp, udp));
                break;
            }
        }
        let (upstream, udp) = pair.expect("no free TCP and UDP port pair in 64 tries");
        let address = upstream.local_addr().unwrap();
        let query = build_dns_query("example.com");
        let mut expected = Message::from_vec(&build_a_response(
            &query,
            VirtualIP(Ipv4Addr::new(1, 2, 3, 4)),
        ))
        .unwrap();
        expected.answers = vec![expected.answers[0].clone(); 400];
        let expected = expected.to_vec().unwrap();
        assert!(expected.len() > UPSTREAM_BUFFER);
        let sent = expected.clone();
        let udp_task = tokio::spawn(async move {
            let mut packet = [0; MAX_PACKET];
            let (length, client) = udp.recv_from(&mut packet).await.unwrap();
            let mut response = build_status_response(&packet[..length], 0);
            response[2] |= 0x02;
            udp.send_to(&response, client).await.unwrap();
        });
        let upstream_task = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = upstream.accept().await.unwrap();
                let length = stream.read_u16().await.unwrap() as usize;
                let mut query = vec![0; length];
                stream.read_exact(&mut query).await.unwrap();
                let mut wrong_id = sent.clone();
                wrong_id[0] ^= 1;
                let wrong_question = build_a_response(
                    &build_dns_query("different.com"),
                    VirtualIP(Ipv4Addr::LOCALHOST),
                );
                for response in [&wrong_id, &wrong_question, &sent] {
                    stream
                        .write_all(&(response.len() as u16).to_be_bytes())
                        .await
                        .unwrap();
                    stream.write_all(response).await.unwrap();
                }
            }
        });
        let bound = BoundDnsResponder::bind(DnsConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            upstreams: vec![address],
            ..test_config()
        })
        .await
        .unwrap();
        let address = bound.config.listen_addr;
        let (_map_tx, map_rx) = watch::channel(ServiceMap::new());
        let shutdown = CancellationToken::new();
        let responder = tokio::spawn(bound.run(map_rx, no_dns_faults(), shutdown.clone()));
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.send_to(&query, address).await.unwrap();
        let mut response = [0; MAX_PACKET];
        let length = client.recv(&mut response).await.unwrap();
        assert_ne!(response[2] & 0x02, 0);
        assert_eq!(response[3] & 15, 0);
        assert!(length >= 12);
        for _ in 0..2 {
            let response = tcp_lookup(address, &query).await;
            assert_eq!(response[3] & 15, 0);
            assert_eq!(response.len(), expected.len());
            assert_eq!(response, expected);
        }
        shutdown.cancel();
        responder.await.unwrap();
        udp_task.await.unwrap();
        upstream_task.await.unwrap();
    }

    #[tokio::test]
    async fn external_tcp_dns_times_out_with_servfail_and_internal_names_stay_local() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_address = upstream.local_addr().unwrap();
        let mut map = ServiceMap::new();
        map.register_app("redis", "default", 6379, None).unwrap();
        let bound = BoundDnsResponder::bind(DnsConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            upstreams: vec![upstream_address],
            upstream_timeout: Duration::from_millis(30),
            ..test_config()
        })
        .await
        .unwrap();
        let address = bound.config.listen_addr;
        let (_map_tx, map_rx) = watch::channel(map);
        let shutdown = CancellationToken::new();
        let responder = tokio::spawn(bound.run(map_rx, no_dns_faults(), shutdown.clone()));
        assert_eq!(
            tcp_lookup(address, &build_dns_query("redis.default.internal")).await[3] & 15,
            0
        );
        assert_eq!(
            tcp_lookup(address, &build_dns_query("missing.default.internal")).await[3] & 15,
            RCODE_NXDOMAIN
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(30), upstream.accept())
                .await
                .is_err()
        );
        // Hang guards: the 30 ms upstream timeout is what's under test, and
        // its connection is already in the listener's backlog. 300 ms and
        // 30 ms failed a busy host (#2955).
        let response = tokio::time::timeout(
            Duration::from_secs(5),
            tcp_lookup(address, &build_dns_query("example.com")),
        )
        .await
        .unwrap();
        assert_eq!(response[3] & 15, RCODE_SERVFAIL);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), upstream.accept())
                .await
                .is_ok(),
            "external name never reached upstream"
        );
        shutdown.cancel();
        responder.await.unwrap();
    }
}
