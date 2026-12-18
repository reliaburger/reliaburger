//! Integration tests for the hardened Onion DNS responder (Stage 4 W3,
//! L9 + M8). Each test runs a real responder on an ephemeral UDP port
//! and speaks wire-format DNS to it.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use reliaburger::onion::dns::{
    BoundDnsResponder, DnsCapability, DnsConfig, DnsFaultState, DnsSourceNamespaces,
    bind_dns_responder, serve,
};
use reliaburger::onion::service_id::ServiceId;
use reliaburger::onion::service_map::ServiceMap;
use reliaburger::onion::vip::VirtualIP;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const QTYPE_A: u16 = 1;
const QTYPE_AAAA: u16 = 28;

/// A running responder plus the handles the tests poke at.
struct DnsHarness {
    addr: std::net::SocketAddr,
    map_tx: watch::Sender<ServiceMap>,
    fault_tx: watch::Sender<DnsFaultState>,
    shutdown: CancellationToken,
}

impl DnsHarness {
    /// Start a responder forwarding to `upstream` (use an unroutable
    /// TEST-NET address when the test never expects forwarding).
    async fn start(upstream: std::net::SocketAddr, map: ServiceMap) -> Self {
        Self::start_with_upstreams(vec![upstream], map).await
    }

    /// Start a responder that tries `upstreams` in order.
    async fn start_with_upstreams(upstreams: Vec<std::net::SocketAddr>, map: ServiceMap) -> Self {
        Self::serve_config(
            DnsConfig {
                listen_addr: "127.0.0.1:0".parse().unwrap(),
                upstreams,
                ..DnsConfig::default()
            },
            map,
        )
        .await
    }

    /// Start a responder that tries `upstreams` in order and gives each
    /// `upstream_timeout` to answer.
    async fn start_with_upstream_timeout(
        upstreams: Vec<std::net::SocketAddr>,
        upstream_timeout: Duration,
    ) -> Self {
        Self::serve_config_with_timeout(
            DnsConfig {
                listen_addr: "127.0.0.1:0".parse().unwrap(),
                upstreams,
                ..DnsConfig::default()
            },
            ServiceMap::new(),
            upstream_timeout,
        )
        .await
    }

    /// Serve `config` with a short upstream timeout and loopback clients
    /// bound to the default namespace.
    async fn serve_config(config: DnsConfig, map: ServiceMap) -> Self {
        Self::serve_config_with_timeout(config, map, Duration::from_millis(400)).await
    }

    /// Serve `config` with `upstream_timeout` and loopback clients bound to
    /// the default namespace.
    async fn serve_config_with_timeout(
        mut config: DnsConfig,
        map: ServiceMap,
        upstream_timeout: Duration,
    ) -> Self {
        let (map_tx, map_rx) = watch::channel(map);
        let (fault_tx, fault_rx) = watch::channel(DnsFaultState::default());
        let shutdown = CancellationToken::new();

        config.upstream_timeout = upstream_timeout;
        config.source_namespaces = watch::channel(DnsSourceNamespaces::from_bindings([(
            "127.0.0.1".parse().unwrap(),
            "default".into(),
        )]))
        .1;
        let (socket, addr) = bind_dns_responder(&config).await.unwrap();

        let serve_shutdown = shutdown.clone();
        tokio::spawn(async move {
            serve(Arc::new(config), socket, map_rx, fault_rx, serve_shutdown).await;
        });

        Self {
            addr,
            map_tx,
            fault_tx,
            shutdown,
        }
    }

    /// Send `packet` and wait for the answer. The bound is a hang guard: a
    /// loopback answer takes milliseconds, but a busy host can stretch that
    /// (#2955).
    async fn query(&self, packet: &[u8]) -> Option<Vec<u8>> {
        self.query_within(packet, Duration::from_secs(10)).await
    }

    /// Send `packet` and wait up to `wait` for the answer.
    async fn query_within(&self, packet: &[u8], wait: Duration) -> Option<Vec<u8>> {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket.send_to(packet, self.addr).await.unwrap();
        let mut buf = [0u8; 1500];
        match tokio::time::timeout(wait, socket.recv_from(&mut buf)).await {
            Ok(Ok((n, _))) => Some(buf[..n].to_vec()),
            _ => None,
        }
    }
}

impl Drop for DnsHarness {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

fn unroutable_upstream() -> std::net::SocketAddr {
    // TEST-NET-1 (RFC 5737): guaranteed not to answer.
    "192.0.2.1:53".parse().unwrap()
}

fn build_query(name: &str, qtype: u16) -> Vec<u8> {
    build_query_with_id(name, qtype, [0x12, 0x34])
}

fn build_query_with_id(name: &str, qtype: u16, id: [u8; 2]) -> Vec<u8> {
    let mut packet = Vec::new();
    packet.extend_from_slice(&id);
    packet.extend_from_slice(&[0x01, 0x00]); // RD=1
    packet.extend_from_slice(&[0x00, 0x01]); // QDCOUNT=1
    packet.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    for label in name.split('.') {
        packet.push(label.len() as u8);
        packet.extend_from_slice(label.as_bytes());
    }
    packet.push(0x00);
    packet.extend_from_slice(&qtype.to_be_bytes());
    packet.extend_from_slice(&[0x00, 0x01]); // IN
    packet
}

fn rcode(response: &[u8]) -> u8 {
    response[3] & 0x0F
}

fn map_with(app: &str) -> ServiceMap {
    let mut map = ServiceMap::new();
    map.register_app(app, "default", 8080, None).unwrap();
    map
}

#[tokio::test]
async fn resolves_registered_app_to_vip() {
    let harness = DnsHarness::start(unroutable_upstream(), map_with("redis")).await;

    let response = harness
        .query(&build_query("redis.internal", QTYPE_A))
        .await
        .expect("no response");

    assert_eq!(rcode(&response), 0);
    assert_eq!(&response[6..8], &[0x00, 0x01], "expected one answer");
    let vip = VirtualIP::from_service_id(&ServiceId::new("default", "redis"));
    let len = response.len();
    assert_eq!(&response[len - 4..], &vip.0.octets());
}

#[tokio::test]
async fn dns_nxdomain_fault_forces_nxdomain_over_the_wire_then_reverses_on_clear() {
    // End-to-end over a real UDP socket: a service that resolves goes
    // NXDOMAIN while the Smoker publishes a DnsNxdomain fault for it, and
    // resolves again the moment the fault is cleared (empty publish).
    let harness = DnsHarness::start(unroutable_upstream(), map_with("redis")).await;

    // Baseline: resolves.
    let before = harness
        .query(&build_query("redis.internal", QTYPE_A))
        .await
        .expect("no response");
    assert_eq!(rcode(&before), 0, "service should resolve before the fault");

    // Publish the fault (no expiry) and expect NXDOMAIN.
    harness
        .fault_tx
        .send(DnsFaultState::from_faults([(
            ServiceId::new("default", "redis"),
            0,
        )]))
        .unwrap();
    let during = harness
        .query(&build_query("redis.internal", QTYPE_A))
        .await
        .expect("no response");
    assert_eq!(rcode(&during), 3, "faulted service must return NXDOMAIN");

    // Clear the fault and expect resolution again.
    harness.fault_tx.send(DnsFaultState::default()).unwrap();
    let after = harness
        .query(&build_query("redis.internal", QTYPE_A))
        .await
        .expect("no response");
    assert_eq!(rcode(&after), 0, "service resolves again after clear");
}

#[tokio::test]
async fn unmatched_internal_returns_nxdomain_and_never_hits_upstream() {
    // Real socket standing in for the upstream: it must stay silent
    // AND receive nothing.
    let fake_upstream = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let upstream_addr = fake_upstream.local_addr().unwrap();

    let harness = DnsHarness::start(upstream_addr, ServiceMap::new()).await;

    let response = harness
        .query(&build_query("ghost.internal", QTYPE_A))
        .await
        .expect("no response");
    assert_eq!(rcode(&response), 3, "expected NXDOMAIN");

    // The internal name must not leak to the upstream resolver.
    let mut buf = [0u8; 512];
    let leaked = tokio::time::timeout(
        Duration::from_millis(300),
        fake_upstream.recv_from(&mut buf),
    )
    .await;
    assert!(leaked.is_err(), ".internal query leaked to upstream");
}

#[tokio::test]
async fn aaaa_query_returns_empty_noerror_for_known_name() {
    let harness = DnsHarness::start(unroutable_upstream(), map_with("redis")).await;

    let response = harness
        .query(&build_query("redis.internal", QTYPE_AAAA))
        .await
        .expect("no response");

    assert_eq!(rcode(&response), 0, "expected NOERROR");
    assert_eq!(&response[6..8], &[0x00, 0x00], "expected zero answers");
}

#[tokio::test]
async fn malformed_packet_does_not_kill_the_loop() {
    let harness = DnsHarness::start(unroutable_upstream(), map_with("redis")).await;

    // Garbage first: must be dropped without an answer or a crash.
    let garbage = vec![0xFF; 5];
    // No answer is the verdict here, and a busy host only makes one later.
    assert!(
        harness
            .query_within(&garbage, Duration::from_secs(2))
            .await
            .is_none()
    );

    // A valid query afterwards still gets answered.
    let response = harness
        .query(&build_query("redis.internal", QTYPE_A))
        .await
        .expect("responder died after malformed packet");
    assert_eq!(rcode(&response), 0);
}

#[tokio::test]
async fn forwarded_query_relays_valid_upstream_reply() {
    let fake_upstream = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let upstream_addr = fake_upstream.local_addr().unwrap();

    // Fake upstream: echo a minimal response with the SAME transaction
    // ID as whatever query arrives.
    let responder = Arc::clone(&fake_upstream);
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        if let Ok((n, src)) = responder.recv_from(&mut buf).await {
            let mut reply = buf[..n].to_vec();
            reply[2] = 0x80; // QR=1
            let _ = responder.send_to(&reply, src).await;
        }
    });

    let harness = DnsHarness::start(upstream_addr, ServiceMap::new()).await;
    let response = harness
        .query(&build_query("example.com", QTYPE_A))
        .await
        .expect("no relayed response");

    assert_eq!(&response[..2], &[0x12, 0x34], "transaction ID preserved");
    assert_eq!(response[2] & 0x80, 0x80, "QR bit set");
}

/// A fake resolver on loopback that answers every query with its own
/// transaction ID and QR set. Returns its address.
async fn echoing_upstream() -> std::net::SocketAddr {
    let upstream = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = upstream.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        while let Ok((n, src)) = upstream.recv_from(&mut buf).await {
            let mut reply = buf[..n].to_vec();
            reply[2] = 0x80; // QR=1
            let _ = upstream.send_to(&reply, src).await;
        }
    });
    addr
}

/// #700: with no `[dns] upstream`, external names go to the host's own
/// resolvers, read from its resolver file, not to 8.8.8.8.
#[tokio::test]
async fn external_lookup_uses_the_configured_resolver_file() {
    let upstream = echoing_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let resolv_conf = dir.path().join("resolv.conf");
    std::fs::write(
        &resolv_conf,
        format!("search corp.example\nnameserver {}\n", upstream.ip()),
    )
    .unwrap();
    let section = reliaburger::config::node::DnsSection {
        enabled: true,
        listen: "127.0.0.1:0".into(),
        ..Default::default()
    };
    assert_eq!(
        section.upstream, None,
        "the default must be the host's resolvers"
    );
    // resolv.conf names addresses only; the fake resolver can't bind port 53
    // unprivileged, so the test tells the reader which port they answer on.
    let config = section
        .to_dns_config_from(&resolv_conf, upstream.port())
        .unwrap();
    assert_eq!(config.upstreams, vec![upstream]);

    let harness = DnsHarness::serve_config(config, ServiceMap::new()).await;
    let response = harness
        .query(&build_query("example.com", QTYPE_A))
        .await
        .expect("no relayed response from the host resolver");
    assert_eq!(&response[..2], &[0x12, 0x34]);
    assert_eq!(response[2] & 0x80, 0x80, "QR bit set");
    assert_eq!(rcode(&response), 0);
}

/// A host with several nameservers: one that never answers must not fail
/// lookups the next one would answer.
#[tokio::test]
async fn external_lookup_falls_through_to_the_next_resolver() {
    let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let live = echoing_upstream().await;
    let harness = DnsHarness::start_with_upstreams(
        vec![silent.local_addr().unwrap(), live],
        ServiceMap::new(),
    )
    .await;
    let response = harness
        .query(&build_query("example.com", QTYPE_A))
        .await
        .expect("the second resolver should have answered");
    assert_eq!(rcode(&response), 0);
    drop(silent);
}

/// #2384: a resolver that timed out is tried last for a while, so a dead
/// first nameserver doesn't add its whole timeout to every external lookup.
#[tokio::test]
async fn a_dead_upstream_is_skipped_on_the_next_lookup() {
    let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let live = echoing_upstream().await;
    let harness = DnsHarness::start_with_upstreams(
        vec![silent.local_addr().unwrap(), live],
        ServiceMap::new(),
    )
    .await;
    let first = harness
        .query(&build_query("example.com", QTYPE_A))
        .await
        .expect("the second resolver should have answered");
    assert_eq!(rcode(&first), 0);
    // The silent resolver got the first query. Read it off, so the check
    // below sees only what the second lookup sent.
    let mut buf = [0u8; 1500];
    let mut asked_first = 0;
    while silent.try_recv_from(&mut buf).is_ok() {
        asked_first += 1;
    }
    assert!(
        asked_first > 0,
        "the first lookup never asked the dead resolver"
    );

    // Whether the dead resolver was asked again is what counts, not how
    // long the answer took, which a busy host stretches (#2955). Had it been
    // asked first, its datagram would have arrived before the live answer.
    let second = harness
        .query(&build_query("example.org", QTYPE_A))
        .await
        .expect("the live resolver should have answered");
    assert_eq!(rcode(&second), 0);
    assert!(
        silent.try_recv_from(&mut buf).is_err(),
        "the dead resolver was asked again"
    );
    drop(silent);
}

/// Send `count` distinct external queries from `client` without waiting
/// for answers.
async fn send_distinct_queries(client: &UdpSocket, to: std::net::SocketAddr, count: u16) {
    for index in 0..count {
        let query = build_query_with_id(
            &format!("name{index}.example.com"),
            QTYPE_A,
            index.to_be_bytes(),
        );
        client.send_to(&query, to).await.unwrap();
    }
}

/// The first answer `client` receives within `wait`, if any.
async fn first_answer(client: &UdpSocket, wait: Duration) -> Option<Vec<u8>> {
    let mut buf = [0u8; 1500];
    match tokio::time::timeout(wait, client.recv_from(&mut buf)).await {
        Ok(Ok((n, _))) => Some(buf[..n].to_vec()),
        _ => None,
    }
}

/// #2384: one container can hold at most a quarter of the node's forward
/// slots. Past its share it gets SERVFAIL at once, and the rest stay free
/// for everyone else.
#[tokio::test]
async fn one_source_gets_servfail_past_its_share_of_forward_slots() {
    let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    // The forwarded queries' own SERVFAILs come only after the upstream
    // timeout, far past the wait below, so the first answer can only be the
    // immediate refusal, however slowly a busy host sends it (#2955).
    let harness = DnsHarness::start_with_upstream_timeout(
        vec![silent.local_addr().unwrap()],
        Duration::from_secs(60),
    )
    .await;
    let noisy = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    send_distinct_queries(&noisy, harness.addr, 17).await;

    let answer = first_answer(&noisy, Duration::from_secs(20))
        .await
        .expect("the query past this source's share should fail at once");
    assert_eq!(rcode(&answer), 2, "SERVFAIL");
    assert_eq!(&answer[..2], &16u16.to_be_bytes(), "the seventeenth query");
    drop(silent);
}

/// #2384: a second source still gets its query forwarded while another
/// source is at its share. It needs a second loopback address, which Linux
/// has and macOS doesn't by default.
#[tokio::test]
async fn one_source_cannot_hold_every_forward_slot() {
    let Ok(quiet) = UdpSocket::bind("127.0.0.2:0").await else {
        eprintln!("skipping: this host has no 127.0.0.2");
        return;
    };
    let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let harness =
        DnsHarness::start_with_upstreams(vec![silent.local_addr().unwrap()], ServiceMap::new())
            .await;
    let noisy = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    send_distinct_queries(&noisy, harness.addr, 64).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    quiet
        .send_to(&build_query("other.example.com", QTYPE_A), harness.addr)
        .await
        .unwrap();
    let answer = first_answer(&quiet, Duration::from_millis(100)).await;
    assert!(
        answer.is_none(),
        "another source's query should be forwarded and wait, got {answer:?}"
    );
    drop(silent);
}

/// A fake resolver that answers every A query with one record (TTL
/// `ttl`) and counts the queries it receives.
async fn answering_upstream(ttl: u32) -> (std::net::SocketAddr, Arc<AtomicUsize>) {
    let upstream = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = upstream.local_addr().unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&asked);
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        while let Ok((n, src)) = upstream.recv_from(&mut buf).await {
            counter.fetch_add(1, Ordering::SeqCst);
            let mut reply = buf[..n].to_vec();
            reply[2] = 0x81; // QR=1, RD=1
            reply[3] = 0x80; // RA=1, NOERROR
            reply[7] = 1; // ANCOUNT=1
            reply.extend_from_slice(&[0xC0, 0x0C, 0x00, 0x01, 0x00, 0x01]);
            reply.extend_from_slice(&ttl.to_be_bytes());
            reply.extend_from_slice(&[0x00, 0x04, 192, 0, 2, 10]);
            let _ = upstream.send_to(&reply, src).await;
        }
    });
    (addr, asked)
}

/// #2384: a positive answer is kept for its TTL (at most 30 s), so the
/// same lookup again doesn't leave the node. The cached copy carries the
/// new query's transaction ID.
#[tokio::test]
async fn a_positive_answer_is_served_from_the_cache() {
    let (upstream, asked) = answering_upstream(300).await;
    let harness = DnsHarness::start(upstream, ServiceMap::new()).await;
    let first = harness
        .query(&build_query_with_id("cached.example.com", QTYPE_A, [0, 1]))
        .await
        .expect("an answer");
    let second = harness
        .query(&build_query_with_id("CACHED.example.com", QTYPE_A, [0, 2]))
        .await
        .expect("a cached answer");

    assert_eq!(
        asked.load(Ordering::SeqCst),
        1,
        "the second came from cache"
    );
    assert_eq!(&first[..2], &[0, 1]);
    assert_eq!(&second[..2], &[0, 2], "the cached answer takes the new id");
    assert_eq!(rcode(&second), 0);
    assert_eq!(second[7], 1, "the answer record is kept");
    let ttl = u32::from_be_bytes(
        second[second.len() - 10..second.len() - 6]
            .try_into()
            .unwrap(),
    );
    assert!(ttl <= 30, "the TTL is capped at the cache's ceiling: {ttl}");
    let question = b"\x06CACHED\x07example\x03com\x00";
    assert!(
        second
            .windows(question.len())
            .any(|window| window == question),
        "the question echoes the client's own spelling"
    );
}

/// #2384: an answer with a zero TTL isn't cached.
#[tokio::test]
async fn a_zero_ttl_answer_is_not_cached() {
    let (upstream, asked) = answering_upstream(0).await;
    let harness = DnsHarness::start(upstream, ServiceMap::new()).await;
    for _ in 0..2 {
        harness
            .query(&build_query("fresh.example.com", QTYPE_A))
            .await
            .expect("an answer");
    }
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn upstream_reply_with_wrong_id_yields_servfail() {
    let fake_upstream = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let upstream_addr = fake_upstream.local_addr().unwrap();

    // Fake upstream replies with a WRONG transaction ID — a spoof.
    let responder = Arc::clone(&fake_upstream);
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        if let Ok((n, src)) = responder.recv_from(&mut buf).await {
            let mut reply = buf[..n].to_vec();
            reply[0] = 0xDE;
            reply[1] = 0xAD;
            reply[2] = 0x80;
            let _ = responder.send_to(&reply, src).await;
        }
    });

    let harness = DnsHarness::start(upstream_addr, ServiceMap::new()).await;
    let response = harness
        .query(&build_query("example.com", QTYPE_A))
        .await
        .expect("expected SERVFAIL, got silence");

    assert_eq!(&response[..2], &[0x12, 0x34], "reply must match OUR id");
    assert_eq!(rcode(&response), 2, "spoofed reply must yield SERVFAIL");
}

#[tokio::test]
async fn run_dns_responder_fails_closed_when_it_cannot_bind() {
    // Occupy a UDP port, then point the responder at it. `run_dns_responder`
    // must return an error rather than swallowing the bind failure, so the
    // caller (bun startup) fails the deploy closed instead of running without
    // a resolver.
    let occupier = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let taken = occupier.local_addr().unwrap();

    let config = DnsConfig {
        listen_addr: taken,
        upstreams: vec![unroutable_upstream()],
        upstream_timeout: Duration::from_millis(400),
        source_namespaces: watch::channel(DnsSourceNamespaces::from_bindings([(
            "127.0.0.1".parse().unwrap(),
            "default".into(),
        )]))
        .1,
        ..DnsConfig::default()
    };
    let (_tx, rx) = watch::channel(ServiceMap::new());
    let (_fault_tx, fault_rx) = watch::channel(DnsFaultState::default());
    let shutdown = CancellationToken::new();

    let result = reliaburger::onion::dns::run_dns_responder(config, rx, fault_rx, shutdown).await;
    assert!(
        result.is_err(),
        "responder must fail closed when the listen address is unavailable"
    );
}

#[tokio::test]
async fn startup_binding_requires_both_udp_and_tcp() {
    // Leave UDP free but occupy TCP. A UDP-only startup would look healthy
    // until a resolver retried a truncated answer over TCP.
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let taken = tcp.local_addr().unwrap();
    let config = DnsConfig {
        listen_addr: taken,
        source_namespaces: watch::channel(DnsSourceNamespaces::from_bindings([(
            "127.0.0.1".parse().unwrap(),
            "default".into(),
        )]))
        .1,
        ..DnsConfig::default()
    };

    let result = BoundDnsResponder::bind(config).await;
    assert!(result.is_err(), "TCP bind conflict must fail readiness");
}

#[tokio::test]
async fn automatic_dns_ports_reserve_both_transports_until_drop() {
    let mut responders = Vec::new();
    for _ in 0..64 {
        let responder = BoundDnsResponder::bind(DnsConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            ..DnsConfig::default()
        })
        .await
        .unwrap();
        let address = responder.local_addr().unwrap();
        assert!(tokio::net::UdpSocket::bind(address).await.is_err());
        assert!(tokio::net::TcpListener::bind(address).await.is_err());
        responders.push(responder);
    }
    drop(responders);
    // Dropping a successful pair releases both transport reservations. On a
    // leased port: an automatic one, once released, can be another
    // process's before the rebind below (#3030).
    let address: std::net::SocketAddr =
        ([127, 0, 0, 1], crate::bun_process::reserve_port_block(1)).into();
    let responder = BoundDnsResponder::bind(DnsConfig {
        listen_addr: address,
        ..DnsConfig::default()
    })
    .await
    .unwrap();
    assert!(tokio::net::UdpSocket::bind(address).await.is_err());
    drop(responder);
    let udp = tokio::net::UdpSocket::bind(address).await.unwrap();
    let tcp = tokio::net::TcpListener::bind(address).await.unwrap();
    drop((udp, tcp));
}

#[tokio::test]
async fn bound_responder_answers_internal_query_over_tcp_on_the_same_port() {
    let (map_tx, map_rx) = watch::channel(map_with("redis"));
    let (_fault_tx, fault_rx) = watch::channel(DnsFaultState::default());
    let shutdown = CancellationToken::new();
    let responder = BoundDnsResponder::bind(DnsConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        upstreams: vec![unroutable_upstream()],
        source_namespaces: watch::channel(DnsSourceNamespaces::from_bindings([(
            "127.0.0.1".parse().unwrap(),
            "default".into(),
        )]))
        .1,
        ..DnsConfig::default()
    })
    .await
    .unwrap();
    let addr = responder.local_addr().unwrap();
    let task_shutdown = shutdown.clone();
    let task = tokio::spawn(responder.run(map_rx, fault_rx, task_shutdown));

    let query = build_query("redis.internal", QTYPE_A);
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(&(query.len() as u16).to_be_bytes())
        .await
        .unwrap();
    stream.write_all(&query).await.unwrap();
    let response_len = stream.read_u16().await.unwrap() as usize;
    let mut response = vec![0; response_len];
    stream.read_exact(&mut response).await.unwrap();

    assert_eq!(rcode(&response), 0);
    assert_eq!(&response[6..8], &[0x00, 0x01]);
    let vip = map_tx
        .borrow()
        .resolve(&ServiceId::new("default", "redis"))
        .unwrap()
        .vip;
    assert_eq!(&response[response.len() - 4..], &vip.0.octets());

    shutdown.cancel();
    task.await.unwrap();
}

#[test]
fn dns_capability_requires_binding_family_and_workload_reachability() {
    let mut capability = DnsCapability {
        enabled: true,
        ready: true,
        ipv4: true,
        ipv6: false,
        workload_reachable: true,
    };
    assert!(capability.can_resolve_internal());

    capability.ready = false;
    assert!(!capability.can_resolve_internal());
    capability.ready = true;
    capability.workload_reachable = false;
    assert!(!capability.can_resolve_internal());
    capability.workload_reachable = true;
    capability.ipv4 = false;
    assert!(!capability.can_resolve_internal());
}

#[tokio::test]
async fn resolves_namespace_qualified_name_over_udp() {
    // The end-to-end namespaced path: two `api` services in different
    // namespaces, each qualified query resolving to its own VIP.
    let mut map = ServiceMap::new();
    map.register_app("api", "default", 3000, None).unwrap();
    map.register_app("api", "payments", 3000, None).unwrap();
    let default_vip = VirtualIP::from_service_id(&ServiceId::new("default", "api"));
    let payments_vip = VirtualIP::from_service_id(&ServiceId::new("payments", "api"));

    let harness = DnsHarness::start(unroutable_upstream(), map).await;

    let r1 = harness
        .query(&build_query("api.default.internal", QTYPE_A))
        .await
        .expect("no response");
    assert_eq!(rcode(&r1), 0);
    assert_eq!(&r1[r1.len() - 4..], &default_vip.0.octets());

    let r2 = harness
        .query(&build_query("api.payments.internal", QTYPE_A))
        .await
        .expect("no response");
    assert_eq!(rcode(&r2), 0);
    assert_eq!(&r2[r2.len() - 4..], &payments_vip.0.octets());
}

#[tokio::test]
async fn service_map_updates_are_visible_without_restart() {
    let harness = DnsHarness::start(unroutable_upstream(), ServiceMap::new()).await;

    // Unknown at first…
    let response = harness
        .query(&build_query("late.internal", QTYPE_A))
        .await
        .expect("no response");
    assert_eq!(rcode(&response), 3);

    // …then the agent publishes a new snapshot (as it does on deploy).
    let mut map = ServiceMap::new();
    map.register_app("late", "default", 9000, None).unwrap();
    let vip = map.resolve(&ServiceId::new("default", "late")).unwrap().vip;
    harness.map_tx.send(map).unwrap();

    let response = harness
        .query(&build_query("late.internal", QTYPE_A))
        .await
        .expect("no response");
    assert_eq!(rcode(&response), 0);
    let len = response.len();
    assert_eq!(&response[len - 4..], &vip.0.octets());

    // Silence the unused-field lint path: address is used implicitly.
    let _ = harness.addr;
}

#[tokio::test]
async fn udp_and_tcp_short_names_follow_live_source_identity() {
    let mut map = ServiceMap::new();
    let red = map.register_app("api", "red", 80, None).unwrap();
    let blue = map.register_app("api", "blue", 80, None).unwrap();
    let (_map_tx, map_rx) = watch::channel(map);
    let (_fault_tx, fault_rx) = watch::channel(DnsFaultState::default());
    let (sources_tx, source_namespaces) = watch::channel(DnsSourceNamespaces::default());
    let shutdown = CancellationToken::new();
    let responder = BoundDnsResponder::bind(DnsConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        source_namespaces,
        ..DnsConfig::default()
    })
    .await
    .unwrap();
    let addr = responder.local_addr().unwrap();
    let task = tokio::spawn(responder.run(map_rx, fault_rx, shutdown.clone()));
    for (bindings, expected) in [
        (vec![], None),
        (
            vec![("127.0.0.1".parse().unwrap(), "red".into())],
            Some(red),
        ),
        (
            vec![("127.0.0.1".parse().unwrap(), "blue".into())],
            Some(blue),
        ),
        (
            vec![
                ("127.0.0.1".parse().unwrap(), "red".into()),
                ("127.0.0.1".parse().unwrap(), "blue".into()),
            ],
            None,
        ),
        (vec![], None),
    ] {
        sources_tx.send_replace(DnsSourceNamespaces::from_bindings(bindings));
        for tcp in [false, true] {
            let query = build_query("api.internal", QTYPE_A);
            // Hang guards on loopback answers, which take milliseconds
            // (#2955).
            let response = tokio::time::timeout(Duration::from_secs(10), async {
                if tcp {
                    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
                    stream.write_u16(query.len() as u16).await.unwrap();
                    stream.write_all(&query).await.unwrap();
                    let len = stream.read_u16().await.unwrap();
                    let mut response = vec![0; len as usize];
                    stream.read_exact(&mut response).await.unwrap();
                    response
                } else {
                    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                    socket.send_to(&query, addr).await.unwrap();
                    let mut response = vec![0; 1500];
                    let (len, _) = socket.recv_from(&mut response).await.unwrap();
                    response.truncate(len);
                    response
                }
            })
            .await
            .unwrap();
            if let Some(vip) = expected {
                assert_eq!(rcode(&response), 0);
                assert_eq!(&response[response.len() - 4..], &vip.0.octets());
            } else {
                assert_eq!(rcode(&response), 5);
            }
        }
    }
    // A host with no workload identity must still be able to ask an explicit name.
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    socket
        .send_to(&build_query("api.red.internal", QTYPE_A), addr)
        .await
        .unwrap();
    let mut response = [0; 1500];
    // A hang guard on a loopback answer (#2955).
    let (len, _) = tokio::time::timeout(Duration::from_secs(10), socket.recv_from(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&response[len - 4..len], &red.0.octets());
    shutdown.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn malformed_questions_cannot_receive_an_internal_answer() {
    let valid = build_query_with_id("redis.internal", QTYPE_A, [0x56, 0x78]);
    let base = build_query_with_id("redis.internal", QTYPE_A, [0x12, 0x34]);
    let mut corpus = Vec::new();
    for end in 0..base.len() {
        corpus.push(("truncated packet", base[..end].to_vec()));
    }
    let mut trailing = base.clone();
    trailing.push(0);
    corpus.push(("unclaimed trailing data", trailing));
    let mut looped = base[..12].to_vec();
    looped.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1]);
    corpus.push(("compression loop", looped));
    let mut missing_opt = base.clone();
    missing_opt[11] = 1;
    corpus.push(("missing additional record", missing_opt));
    let mut truncated = base.clone();
    truncated.pop();
    corpus.push(("truncated class", truncated));
    for (name, offset, value) in [
        ("response instead of query", 2, 0x81),
        ("unsupported opcode", 2, 0x09),
        ("two questions", 5, 2),
        ("no question", 5, 0),
        ("claimed answer", 7, 1),
    ] {
        let mut query = base.clone();
        query[offset] = value;
        corpus.push((name, query));
    }
    let mut wrong_class = base.clone();
    *wrong_class.last_mut().unwrap() = 3;
    corpus.push(("non-IN class", wrong_class));
    let mut single_label = base[..12].to_vec();
    single_label.push(14);
    single_label.extend_from_slice(b"redis.internal");
    single_label.extend_from_slice(&[0, 0, 1, 0, 1]);
    corpus.push(("literal dot inside label", single_label));
    let long_name = format!("{}.internal", vec!["a".repeat(63); 4].join("."));
    corpus.push(("overlong name", build_query(&long_name, QTYPE_A)));

    for (name, invalid) in corpus {
        let harness = DnsHarness::start(unroutable_upstream(), map_with("redis")).await;
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket.send_to(&invalid, harness.addr).await.unwrap();
        socket.send_to(&valid, harness.addr).await.unwrap();
        let mut bytes = [0; 1500];
        let (length, _) =
            // A hang guard on a loopback answer (#2955).
            tokio::time::timeout(Duration::from_secs(10), socket.recv_from(&mut bytes))
                .await
                .unwrap()
                .unwrap();
        assert!(length >= 12);
        assert_eq!(&bytes[..2], &valid[..2], "answered {name}");
        assert_eq!(&bytes[6..8], &[0, 1], "valid query after {name} failed");
    }
}

#[tokio::test]
async fn edns_question_preserves_the_service_answer_and_negotiates_payload_size() {
    let harness = DnsHarness::start(unroutable_upstream(), map_with("redis")).await;
    let mut query = build_query("ReDiS.internal", QTYPE_A);
    query[11] = 1;
    query.extend_from_slice(&[0, 0, 41, 4, 208, 0, 0, 0, 0, 0, 0]);
    let response = harness.query(&query).await.unwrap();
    assert_eq!(&response[..2], &query[..2]);
    assert_eq!(&response[4..12], &[0, 1, 0, 1, 0, 0, 0, 1]);
    assert_eq!(rcode(&response), 0);
    let vip = VirtualIP::from_service_id(&ServiceId::new("default", "redis"));
    assert_eq!(
        &response[response.len() - 15..response.len() - 11],
        &vip.0.octets()
    );
    assert_eq!(
        &response[response.len() - 11..],
        &[0, 0, 41, 4, 208, 0, 0, 0, 0, 0, 0]
    );
}

#[tokio::test]
async fn tcp_refuses_a_truncated_question_and_keeps_the_listener_available() {
    let (_map_tx, map_rx) = watch::channel(map_with("redis"));
    let (_fault_tx, fault_rx) = watch::channel(DnsFaultState::default());
    let shutdown = CancellationToken::new();
    let responder = BoundDnsResponder::bind(DnsConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        ..DnsConfig::default()
    })
    .await
    .unwrap();
    let address = responder.local_addr().unwrap();
    let task = tokio::spawn(responder.run(map_rx, fault_rx, shutdown.clone()));
    for malformed in [true, false] {
        let mut query = build_query("redis.default.internal", QTYPE_A);
        if malformed {
            query.pop();
        }
        let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
        socket
            .write_all(&(query.len() as u16).to_be_bytes())
            .await
            .unwrap();
        socket.write_all(&query).await.unwrap();
        let mut response = Vec::new();
        // A hang guard on a loopback answer (#2955).
        tokio::time::timeout(Duration::from_secs(10), socket.read_to_end(&mut response))
            .await
            .unwrap()
            .unwrap();
        if malformed {
            assert!(response.is_empty(), "malformed query received a response");
        } else {
            assert!(response.len() > 14);
            assert_eq!(&response[8..10], &[0, 1]);
        }
    }
    shutdown.cancel();
    task.await.unwrap();
}
