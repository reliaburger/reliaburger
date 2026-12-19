//! Integration tests for the Wrapper ingress listener (Stage 4 W2, L7).
//!
//! These drive the binary path: a real `BunAgent`, the HTTP API, and
//! the bound proxy listeners, with requests flowing end-to-end from an
//! HTTP client through the proxy to a live backend.

use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use reliaburger::bun::agent::{AgentCommand, BunAgent};
use reliaburger::bun::api;
use reliaburger::bun::testapp::{TestApp, TestAppMode};
use reliaburger::config::Config;
use reliaburger::grill::port::PortAllocator;
use reliaburger::grill::process::ProcessGrill;
use reliaburger::relish::client::BunClient;
use reliaburger::wrapper::proxy::bind_proxy;
use reliaburger::wrapper::types::WrapperConfig;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::task_harness;
use task_harness::TestTasks;

/// A port every connection to is refused, like `refused_address()` in the
/// library (#1844): below every ephemeral range, so no test is given it.
const REFUSED_PORT: u16 = 1;

/// Agent + API + bound ingress listeners, all on ephemeral ports.
struct IngressHarness {
    client: BunClient,
    http_addr: SocketAddr,
    https_addr: SocketAddr,
    #[allow(dead_code)]
    cmd_tx: mpsc::Sender<AgentCommand>,
    _tasks: TestTasks,
}

impl IngressHarness {
    /// A host app's backend is the `port` it listens on (#2601), so the
    /// fixtures' stand-in listeners are reached whatever the allocator's
    /// range; nothing here is published on an allocated port.
    async fn start() -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(256);
        let shutdown = CancellationToken::new();

        let grill = ProcessGrill::new();
        // A stand-in listener already holds each app's port.
        let port_allocator = PortAllocator::new(42000, 43000).without_host_probe();
        let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, shutdown.clone());
        let volumes = tempfile::tempdir().unwrap();
        agent.set_volumes_dir(volumes.path().to_path_buf());
        // The process runtime runs host workloads only (#914): fixture apps are
        // `script` apps through `/bin/sh`.
        agent.set_process_config(
            reliaburger::config::process_workloads::ProcessWorkloadsConfig {
                allowed_binaries: vec!["/bin/sh".into()],
                mount_isolation: false,
            },
        );

        // The proxy shares the routing table the agent rebuilds on deploys.
        let routing_table = agent.routing_table_handle();
        let agent_task = tokio::spawn(async move {
            agent.run().await;
            drop(agent);
            drop(volumes);
        });

        // Bind ingress on port 0 so the OS assigns free ports.
        let wrapper_config = WrapperConfig {
            http_port: 0,
            https_port: 0,
            ..WrapperConfig::default()
        };
        let bound = bind_proxy(wrapper_config, routing_table, shutdown.clone())
            .await
            .unwrap();
        let http_addr = bound.http_addr;
        let https_addr = bound.https_addr;
        let proxy_task = tokio::spawn(async move {
            bound.serve().await.ok();
        });

        // API server for deploys.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = api::router(
            cmd_tx.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            9117,
            None,
        );
        let server_shutdown = shutdown.clone();
        let server_task = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    server_shutdown.cancelled().await;
                })
                .await
                .ok();
        });

        let client = BunClient::new(&format!("http://127.0.0.1:{port}"));
        for _ in 0..20 {
            if client.health().await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        Self {
            client,
            http_addr,
            https_addr,
            cmd_tx,
            _tasks: TestTasks::new(shutdown, vec![agent_task, proxy_task, server_task]),
        }
    }

    fn http_url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.http_addr.port())
    }

    fn https_url(&self, path: &str) -> String {
        format!("https://127.0.0.1:{}{path}", self.https_addr.port())
    }
}

/// Poll the proxy until a request for `host` returns `expected`, or fail.
///
/// The routing table rebuilds asynchronously after a deploy, so the
/// first requests may 404 while the route is still being registered.
/// The deadline only bounds a broken build: a healthy one returns as soon
/// as the route answers. The old 40 × 20 ms budget ran out on a loaded
/// macOS runner before the backend's first health check had passed.
async fn wait_for_status(
    http_client: &reqwest::Client,
    url: &str,
    host: &str,
    expected: u16,
) -> reqwest::Response {
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_secs(20);
    // Every answer the proxy gave, counted, plus the last body: a 404 means
    // the route never went in, a 2xx means something answered for the
    // backend, a 503 points at drains or the lease (#2156).
    let mut seen = std::collections::BTreeMap::<String, u32>::new();
    let mut last_body = String::new();
    while tokio::time::Instant::now() < deadline {
        match http_client.get(url).header("host", host).send().await {
            Ok(response) if response.status().as_u16() == expected => return response,
            Ok(response) => {
                *seen
                    .entry(format!("status {}", response.status()))
                    .or_default() += 1;
                let body = response.text().await.unwrap_or_default();
                last_body = body.chars().take(200).collect();
            }
            Err(error) => *seen.entry(format!("error {error}")).or_default() += 1,
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "proxy never returned {expected} for host {host} at {url} in {:?}; \
         saw {seen:?}; last body {last_body:?}",
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_routes_request_to_healthy_backend() {
    let test_app = TestApp::start(TestAppMode::Healthy).await.unwrap();
    let harness = IngressHarness::start().await;

    let config = Config::parse(&format!(
        r#"
        [app.web]
        script = "exec sleep 86400"
        port = {}

        [app.web.ingress]
        host = "web.test"
    "#,
        test_app.port()
    ))
    .unwrap();
    harness.client.apply(&config).await.unwrap();

    let http_client = reqwest::Client::new();
    let response =
        wait_for_status(&http_client, &harness.http_url("/healthz"), "web.test", 200).await;
    assert_eq!(response.status().as_u16(), 200);

    test_app.shutdown();
}

/// #2601: a host app (`exec` or `script`) runs on the node itself and
/// listens on its own `port`; nothing maps a port from Bun's allocator onto
/// it. The ingress must forward to that port. The allocator's range here
/// (42000-43000) doesn't hold the app's port, so a backend published on an
/// allocated port would answer 502 and the app's own reply never arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_reaches_a_host_app_on_the_port_it_listens_on() {
    // Leased, not from `bind(0)`: a port the test released can be another
    // process's `127.0.0.1` listener by the time the app binds (#3030).
    let port = crate::bun_process::reserve_port_block(1);
    let harness = IngressHarness::start().await;

    let config = Config::parse(&format!(
        r#"
        [app.web]
        script = "exec {testapp} --mode healthy --port {port}"
        port = {port}
        env = {{ GREETING = "served-by-the-host-app" }}

        [app.web.ingress]
        host = "web.test"
    "#,
        testapp = env!("CARGO_BIN_EXE_testapp"),
    ))
    .unwrap();
    harness.client.apply(&config).await.unwrap();

    let http_client = reqwest::Client::new();
    let response = wait_for_status(
        &http_client,
        &harness.http_url("/env/GREETING"),
        "web.test",
        200,
    )
    .await;
    assert_eq!(response.text().await.unwrap(), "served-by-the-host-app");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_returns_404_for_unknown_host() {
    let harness = IngressHarness::start().await;

    let http_client = reqwest::Client::new();
    let response = http_client
        .get(harness.http_url("/"))
        .header("host", "nobody.test")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_returns_502_when_backend_unreachable() {
    // A host app's backend is its own `port` (#2601). An ephemeral port
    // could be a parallel test's listener, which answered for the "dead"
    // backend (#2156). Port 1 is below every ephemeral range and refuses at
    // once (#1844).
    let harness = IngressHarness::start().await;

    // The route exists, the forward fails.
    let config = Config::parse(&format!(
        r#"
        [app.dead]
        script = "exec sleep 86400"
        port = {REFUSED_PORT}

        [app.dead.ingress]
        host = "dead.test"
    "#
    ))
    .unwrap();
    harness.client.apply(&config).await.unwrap();

    let http_client = reqwest::Client::new();
    let response = wait_for_status(&http_client, &harness.http_url("/"), "dead.test", 502).await;
    assert_eq!(response.status().as_u16(), 502);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_rate_limit_returns_429_with_retry_after() {
    let test_app = TestApp::start(TestAppMode::Healthy).await.unwrap();
    let harness = IngressHarness::start().await;

    let config = Config::parse(&format!(
        r#"
        [app.api]
        script = "exec sleep 86400"
        port = {}

        [app.api.ingress]
        host = "api.test"
        rate_limit_rps = 1
        rate_limit_burst = 1
    "#,
        test_app.port()
    ))
    .unwrap();
    harness.client.apply(&config).await.unwrap();

    let http_client = reqwest::Client::new();
    // First request drains the single-token bucket.
    wait_for_status(&http_client, &harness.http_url("/healthz"), "api.test", 200).await;

    // An immediate burst must hit the limiter.
    let mut saw_429 = false;
    for _ in 0..5 {
        let response = http_client
            .get(harness.http_url("/healthz"))
            .header("host", "api.test")
            .send()
            .await
            .unwrap();
        if response.status().as_u16() == 429 {
            assert!(
                response.headers().contains_key("retry-after"),
                "429 must carry a Retry-After header"
            );
            saw_429 = true;
            break;
        }
    }
    assert!(saw_429, "burst of requests never hit the rate limit");

    test_app.shutdown();
}

/// Read a full HTTP head (`\r\n\r\n`) plus any trailing bytes from a stream.
/// Wait until every instance of `app` is ready.
async fn wait_ready(client: &BunClient, app: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let ready = client.status().await.is_ok_and(|instances| {
            let mine: Vec<_> = instances.iter().filter(|i| i.app_name == app).collect();
            !mine.is_empty() && mine.iter().all(|instance| instance.is_ready())
        });
        if ready {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{app} never became ready: {:?}",
            client.status().await
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn read_head(stream: &mut TcpStream) -> (String, Vec<u8>) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        let n = stream.read(&mut tmp).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).into_owned();
            return (head, buf[pos + 4..].to_vec());
        }
    }
    (String::from_utf8_lossy(&buf).into_owned(), Vec::new())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_reframes_chunked_backend_response() {
    // A raw backend that answers every request with a chunked body. Before
    // the header-hygiene fix, the proxy copied `Transfer-Encoding: chunked`
    // onto the re-bodied (buffered) response, corrupting client framing.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let _ = read_head(&mut sock).await;
            let resp =
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let harness = IngressHarness::start().await;
    let config = Config::parse(&format!(
        r#"
        [app.chunk]
        script = "exec sleep 86400"
        port = {port}

        [app.chunk.ingress]
        host = "chunk.test"
    "#
    ))
    .unwrap();
    harness.client.apply(&config).await.unwrap();

    let http_client = reqwest::Client::new();
    let response = wait_for_status(&http_client, &harness.http_url("/"), "chunk.test", 200).await;
    // The client must receive a clean, correctly-framed body.
    let body = response.text().await.unwrap();
    assert_eq!(body, "hello", "chunked backend response was mis-framed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_proxies_websocket_handshake_and_bytes() {
    // A raw WebSocket backend: completes the handshake with its own
    // Sec-WebSocket-Accept, then echoes bytes.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let (head, _) = read_head(&mut sock).await;
            if !head.to_lowercase().contains("upgrade: websocket") {
                continue;
            }
            let resp = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n";
            let _ = sock.write_all(resp.as_bytes()).await;
            // Echo one frameful of bytes back.
            let mut buf = [0u8; 64];
            if let Ok(n) = sock.read(&mut buf).await
                && n > 0
            {
                let _ = sock.write_all(&buf[..n]).await;
            }
        }
    });

    let harness = IngressHarness::start().await;
    let config = Config::parse(&format!(
        r#"
        [app.ws]
        script = "exec sleep 86400"
        port = {port}

        [app.ws.ingress]
        host = "ws.test"
        websocket = true
    "#
    ))
    .unwrap();
    harness.client.apply(&config).await.unwrap();

    // Wait until the app is ready, its port having accepted its implicit
    // TCP check (#634), and then until the route is live (a non-WS GET
    // stops returning 404).
    wait_ready(&harness.client, "ws").await;
    let http_client = reqwest::Client::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let status = http_client
            .get(harness.http_url("/"))
            .header("host", "ws.test")
            .send()
            .await
            .map(|r| r.status().as_u16())
            .unwrap_or(0);
        if status != 404 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the ws.test route never went live"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Raw client handshake through the proxy.
    let mut client = TcpStream::connect(harness.http_addr).await.unwrap();
    let req = "GET /socket HTTP/1.1\r\nHost: ws.test\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n".to_string();
    client.write_all(req.as_bytes()).await.unwrap();

    let (head, _) = read_head(&mut client).await;
    assert!(
        head.contains("101"),
        "expected 101 Switching Protocols, got: {head}"
    );
    assert!(
        head.to_lowercase().contains("sec-websocket-accept"),
        "proxy dropped Sec-WebSocket-Accept from the handshake: {head}"
    );

    // Bytes must flow end-to-end through the spliced connection.
    client.write_all(b"ping").await.unwrap();
    let mut echo = [0u8; 4];
    client.read_exact(&mut echo).await.unwrap();
    assert_eq!(&echo, b"ping", "WebSocket bytes were not proxied back");
}

/// #2470: a backend that refuses a WebSocket upgrade on purpose (here 401
/// for a missing token) has its answer relayed: status, headers and body.
/// Before, every answer but 101 became 502, so a client retried a gateway
/// fault instead of sending its user to log in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_relays_a_refused_websocket_upgrade() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let (head, _) = read_head(&mut sock).await;
            if !head.to_lowercase().contains("upgrade: websocket") {
                continue;
            }
            let resp = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer\r\nContent-Length: 6\r\n\r\ndenied";
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let harness = IngressHarness::start().await;
    let config = Config::parse(&format!(
        r#"
        [app.ws]
        script = "exec sleep 86400"
        port = {port}

        [app.ws.ingress]
        host = "ws.test"
        websocket = true
    "#
    ))
    .unwrap();
    harness.client.apply(&config).await.unwrap();

    // Wait until the app is ready, its port having accepted its implicit
    // TCP check (#634), and then until the route is live (a non-WS GET
    // stops returning 404).
    wait_ready(&harness.client, "ws").await;
    let http_client = reqwest::Client::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let status = http_client
            .get(harness.http_url("/"))
            .header("host", "ws.test")
            .send()
            .await
            .map(|r| r.status().as_u16())
            .unwrap_or(0);
        if status != 404 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the ws.test route never went live"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let mut client = TcpStream::connect(harness.http_addr).await.unwrap();
    let req = "GET / HTTP/1.1\r\nHost: ws.test\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n";
    client.write_all(req.as_bytes()).await.unwrap();

    let (head, mut body) = read_head(&mut client).await;
    assert!(head.starts_with("HTTP/1.1 401"), "{head}");
    assert!(
        head.to_lowercase().contains("www-authenticate: bearer"),
        "{head}"
    );
    while body.len() < 6 {
        let mut more = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(5), client.read(&mut more))
            .await
            .expect("the refusal's body never arrived")
            .unwrap();
        if n == 0 {
            break;
        }
        body.extend_from_slice(&more[..n]);
    }
    assert_eq!(&body[..], b"denied");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_serves_https_with_self_signed_cert() {
    let test_app = TestApp::start(TestAppMode::Healthy).await.unwrap();
    let harness = IngressHarness::start().await;

    let config = Config::parse(&format!(
        r#"
        [app.secure]
        script = "exec sleep 86400"
        port = {}

        [app.secure.ingress]
        host = "secure.test"
    "#,
        test_app.port()
    ))
    .unwrap();
    harness.client.apply(&config).await.unwrap();

    // Self-signed cert: the client must opt out of verification.
    let http_client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .build()
        .unwrap();
    let response = wait_for_status(
        &http_client,
        &harness.https_url("/healthz"),
        "secure.test",
        200,
    )
    .await;
    assert_eq!(response.status().as_u16(), 200);

    test_app.shutdown();
}

/// HTTP/2 carries the host in the `:authority` pseudo-header, not in a
/// `Host` header. Browsers and curl negotiate h2 by ALPN on the HTTPS
/// listener, so the proxy must route on the authority when no `Host`
/// header is present.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_routes_http2_requests_by_authority() {
    let test_app = TestApp::start(TestAppMode::Healthy).await.unwrap();
    let harness = IngressHarness::start().await;

    let config = Config::parse(&format!(
        r#"
        [app.secure]
        script = "exec sleep 86400"
        port = {}

        [app.secure.ingress]
        host = "secure.test"
    "#,
        test_app.port()
    ))
    .unwrap();
    harness.client.apply(&config).await.unwrap();

    // The host goes in the URL, never in a header: over HTTP/2 the client
    // sends it only as `:authority`. Resolve the name to the local listener.
    let http_client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .http2_prior_knowledge()
        .resolve(
            "secure.test",
            SocketAddr::from(([127, 0, 0, 1], harness.https_addr.port())),
        )
        .build()
        .unwrap();
    let url = format!("https://secure.test:{}/healthz", harness.https_addr.port());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut last = None;
    while tokio::time::Instant::now() < deadline {
        match http_client.get(&url).send().await {
            Ok(response) if response.status().as_u16() == 200 => {
                assert_eq!(response.version(), reqwest::Version::HTTP_2);
                test_app.shutdown();
                return;
            }
            Ok(response) => {
                last = Some(format!("{:?} {}", response.version(), response.status()));
            }
            Err(error) => last = Some(error.to_string()),
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("an HTTP/2 request for secure.test never reached the route; last saw {last:?}");
}

/// Deploy `secure.test` behind a healthy test app and wait until the plain
/// listener routes it.
async fn harness_with_secure_route() -> (TestApp, IngressHarness) {
    let test_app = TestApp::start(TestAppMode::Healthy).await.unwrap();
    let harness = IngressHarness::start().await;
    let config = Config::parse(&format!(
        r#"
        [app.secure]
        script = "exec sleep 86400"
        port = {}

        [app.secure.ingress]
        host = "secure.test"
    "#,
        test_app.port()
    ))
    .unwrap();
    harness.client.apply(&config).await.unwrap();
    wait_for_status(
        &reqwest::Client::new(),
        &harness.http_url("/healthz"),
        "secure.test",
        200,
    )
    .await;
    (test_app, harness)
}

/// RFC 9113 §8.3.1: over HTTP/2 the `:authority` names the target, and a
/// request whose `Host` header disagrees with it is malformed. Letting
/// `Host` win would route by a header the client's TLS session never named.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_refuses_http2_requests_whose_host_disagrees_with_the_authority() {
    let (test_app, harness) = harness_with_secure_route().await;
    let http_client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .http2_prior_knowledge()
        .resolve(
            "secure.test",
            SocketAddr::from(([127, 0, 0, 1], harness.https_addr.port())),
        )
        .build()
        .unwrap();
    let url = format!("https://secure.test:{}/healthz", harness.https_addr.port());

    let response = http_client
        .get(&url)
        .header("host", "other.test")
        .send()
        .await
        .unwrap();
    assert_eq!(response.version(), reqwest::Version::HTTP_2);
    assert_eq!(response.status().as_u16(), 400);

    // A Host header that agrees with the authority is fine.
    let agreeing = format!("secure.test:{}", harness.https_addr.port());
    let response = http_client
        .get(&url)
        .header("host", agreeing)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);

    test_app.shutdown();
}

/// `curl -k https://<node-ip>/ -H 'Host: app.example'` is how people test an
/// ingress before DNS points at it, and curl and reqwest speak HTTP/2 to do
/// it. An IP literal names no host, so over HTTP/2 a `Host` header next to
/// one still routes. (The listener is IPv4 only; the IPv6 and portless
/// forms are unit tests of `request_host` in `src/wrapper/proxy.rs`.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_routes_http2_requests_by_host_when_the_authority_is_an_ip() {
    let (test_app, harness) = harness_with_secure_route().await;
    let http_client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .http2_prior_knowledge()
        .build()
        .unwrap();
    let response = http_client
        .get(harness.https_url("/healthz"))
        .header("host", "secure.test")
        .send()
        .await
        .unwrap();
    assert_eq!(response.version(), reqwest::Version::HTTP_2);
    assert_eq!(response.status().as_u16(), 200);

    test_app.shutdown();
}

/// HTTP/1.1 keeps routing by the `Host` header, even when an absolute-form
/// request target names another host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_routes_http1_requests_by_host_when_the_target_disagrees() {
    let (test_app, harness) = harness_with_secure_route().await;
    let mut stream = TcpStream::connect(("127.0.0.1", harness.http_addr.port()))
        .await
        .unwrap();
    stream
        .write_all(
            b"GET http://other.test/healthz HTTP/1.1\r\nHost: secure.test\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    let (head, _) = read_head(&mut stream).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");

    test_app.shutdown();
}
