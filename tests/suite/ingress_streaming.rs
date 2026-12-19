//! Streaming inference traffic through Wrapper (#1215).
//!
//! A model endpoint can think for a minute before its first token, pause
//! between tokens, take a request body far larger than the ingress buffers,
//! and be abandoned by its client half-way through a generation. Each test
//! here drives one of those through a real proxy on loopback.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::response::Response;
use futures_util::StreamExt;
use reliaburger::config::app::IngressSpec;
use reliaburger::onion::{service_id::ServiceId, service_map::ServiceMap, types::BackendInstance};
use reliaburger::wrapper::{proxy::bind_proxy, routing::RoutingTable, types::WrapperConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

/// Ingress settings for `web.test` with the two #1215 knobs.
fn ingress(idle_timeout: Option<&str>, max_request_body: Option<&str>) -> IngressSpec {
    IngressSpec {
        host: "web.test".into(),
        path: None,
        tls: None,
        websocket: None,
        rate_limit_rps: None,
        rate_limit_burst: None,
        idle_timeout: idle_timeout.map(str::to_string),
        max_request_body: max_request_body.map(str::to_string),
    }
}

/// Serve `web.test` from one loopback backend on `port`, and return the
/// proxy's base URL.
async fn proxy(port: u16, spec: IngressSpec, config: WrapperConfig) -> (String, CancellationToken) {
    let mut services = ServiceMap::new();
    services.register_app("web", "default", port, None).unwrap();
    services
        .add_backend(
            &ServiceId::new("default", "web"),
            BackendInstance {
                instance_id: "default__web-0".into(),
                node_ip: std::net::Ipv4Addr::LOCALHOST,
                host_port: port,
                healthy: true,
                local: false,
            },
        )
        .unwrap();
    let mut routes = RoutingTable::new();
    routes
        .rebuild(
            &services,
            &std::collections::HashMap::from([(("default".into(), "web".into()), spec)]),
        )
        .unwrap();
    let shutdown = CancellationToken::new();
    let bound = bind_proxy(
        WrapperConfig {
            http_port: 0,
            https_port: 0,
            ..config
        },
        Arc::new(tokio::sync::RwLock::new(routes)),
        shutdown.clone(),
    )
    .await
    .unwrap();
    let url = format!("http://127.0.0.1:{}/", bound.http_addr.port());
    tokio::spawn(async move { bound.serve().await.ok() });
    (url, shutdown)
}

/// Serve an axum router on a loopback port.
async fn backend(app: axum::Router) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.ok() });
    port
}

/// A backend that waits `delay` before it sends anything at all.
async fn slow_first_byte(delay: Duration) -> u16 {
    backend(axum::Router::new().route(
        "/",
        axum::routing::get(move || async move {
            tokio::time::sleep(delay).await;
            "first token"
        }),
    ))
    .await
}

// The issue's case is a 90-second first token against a 30-second default.
// The ratio is what matters, so the test scales it down: a 1.5-second wait
// against a 3-second and a 1-second idle timeout.

#[tokio::test]
async fn a_slow_first_byte_arrives_when_the_route_waits_long_enough() {
    let port = slow_first_byte(Duration::from_millis(1500)).await;
    let (url, shutdown) = proxy(port, ingress(Some("3s"), None), WrapperConfig::default()).await;
    let response = reqwest::Client::new()
        .get(url)
        .header("host", "web.test")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "first token");
    shutdown.cancel();
}

#[tokio::test]
async fn a_slow_first_byte_is_a_gateway_timeout_when_the_route_gives_up_first() {
    let port = slow_first_byte(Duration::from_millis(1500)).await;
    let (url, shutdown) = proxy(port, ingress(Some("1s"), None), WrapperConfig::default()).await;
    let started = std::time::Instant::now();
    let response = reqwest::Client::new()
        .get(url)
        .header("host", "web.test")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 504);
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "the proxy waited for the backend instead of its own idle timeout"
    );
    shutdown.cancel();
}

/// A pause between tokens longer than the route's idle timeout cuts the
/// stream; a shorter one doesn't.
#[tokio::test]
async fn a_pause_between_chunks_is_bounded_by_the_route_idle_timeout() {
    let app = axum::Router::new().route(
        "/",
        axum::routing::get(|| async {
            let stream = futures_util::stream::iter([500u64, 1500]).then(|pause| async move {
                tokio::time::sleep(Duration::from_millis(pause)).await;
                Ok::<_, std::io::Error>(format!("data: after {pause} ms\n\n"))
            });
            Body::from_stream(stream)
        }),
    );
    let port = backend(app).await;
    let (url, shutdown) = proxy(port, ingress(Some("1s"), None), WrapperConfig::default()).await;
    let mut response = reqwest::Client::new()
        .get(url)
        .header("host", "web.test")
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.chunk().await.unwrap().unwrap(),
        "data: after 500 ms\n\n"
    );
    assert!(
        response.chunk().await.is_err(),
        "a 1.5 s pause outlived a 1 s idle timeout"
    );
    shutdown.cancel();
}

#[tokio::test]
async fn server_sent_events_reach_the_client_as_they_are_sent() {
    // The test hands the backend each event, and only sends the next once
    // the client has the last one. A proxy that buffered the response would
    // deadlock here: the client would wait for an event the backend hasn't
    // been given.
    let (events, receiver) = tokio::sync::mpsc::channel::<&'static str>(1);
    let receiver = Arc::new(tokio::sync::Mutex::new(Some(receiver)));
    let app = axum::Router::new().route(
        "/events",
        axum::routing::get(move || {
            let receiver = Arc::clone(&receiver);
            async move {
                let receiver = receiver.lock().await.take().unwrap();
                let stream = tokio_stream::wrappers::ReceiverStream::new(receiver)
                    .map(Ok::<_, std::io::Error>);
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(stream))
                    .unwrap()
            }
        }),
    );
    let port = backend(app).await;
    let (url, shutdown) = proxy(port, ingress(None, None), WrapperConfig::default()).await;
    let mut response = reqwest::Client::new()
        .get(format!("{url}events"))
        .header("host", "web.test")
        .send()
        .await
        .unwrap();
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    for event in ["data: one\n\n", "data: two\n\n", "data: three\n\n"] {
        events.send(event).await.unwrap();
        let chunk = tokio::time::timeout(Duration::from_secs(2), response.chunk())
            .await
            .expect("an event sent by the backend did not reach the client")
            .unwrap()
            .unwrap();
        assert_eq!(chunk, event);
    }
    drop(events);
    assert!(response.chunk().await.unwrap().is_none());
    shutdown.cancel();
}

const MIB: usize = 1024 * 1024;

#[tokio::test]
async fn a_large_request_body_streams_to_the_backend() {
    // 50 MiB against a 4 MiB buffering budget: a proxy that held the body
    // whole would answer 503. The operator allows 64 MiB bodies on the node
    // and the route asks for all of it.
    let received = Arc::new(AtomicUsize::new(0));
    let (progress, mut seen) = tokio::sync::watch::channel(0usize);
    let counter = Arc::clone(&received);
    let app = axum::Router::new().route(
        "/upload",
        axum::routing::post(move |body: Body| async move {
            let mut stream = body.into_data_stream();
            while let Some(chunk) = stream.next().await {
                let total = counter.fetch_add(chunk.unwrap().len(), Ordering::SeqCst);
                progress.send_replace(total);
            }
            counter.load(Ordering::SeqCst).to_string()
        }),
    );
    let port = backend(app).await;
    let (url, shutdown) = proxy(
        port,
        ingress(None, Some("64Mi")),
        WrapperConfig {
            max_request_body_bytes: 64 * MIB,
            request_body_budget_bytes: 4 * MIB,
            ..WrapperConfig::default()
        },
    )
    .await;

    // The client sends 4 MiB, then waits until the backend has seen 3 MiB
    // before it sends the rest. A proxy that buffered the whole body would
    // never pass anything on, and the wait would time out.
    let (chunks, chunk_receiver) = tokio::sync::mpsc::channel::<Bytes>(4);
    let body = reqwest::Body::wrap_stream(
        tokio_stream::wrappers::ReceiverStream::new(chunk_receiver).map(Ok::<_, std::io::Error>),
    );
    let request = tokio::spawn(
        reqwest::Client::new()
            .post(format!("{url}upload"))
            .header("host", "web.test")
            .body(body)
            .send(),
    );
    let piece = Bytes::from(vec![b'x'; MIB]);
    for _ in 0..4 {
        chunks.send(piece.clone()).await.unwrap();
    }
    tokio::time::timeout(
        Duration::from_secs(5),
        seen.wait_for(|total| *total >= 3 * MIB),
    )
    .await
    .expect("the backend saw nothing until the body was complete")
    .unwrap();
    for _ in 4..50 {
        chunks.send(piece.clone()).await.unwrap();
    }
    drop(chunks);
    let response = request.await.unwrap().unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), (50 * MIB).to_string());
    shutdown.cancel();
}

/// An upload that says up front it is over the route's limit is refused
/// before any of it is read.
#[tokio::test]
async fn a_declared_body_over_the_route_limit_is_refused_with_413() {
    let port =
        backend(axum::Router::new().route("/", axum::routing::post(|| async { "ok" }))).await;
    let (url, shutdown) = proxy(port, ingress(None, Some("2Mi")), WrapperConfig::default()).await;
    let response = reqwest::Client::new()
        .post(url)
        .header("host", "web.test")
        .body(vec![b'x'; 3 * MIB])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 413);
    shutdown.cancel();
}

/// The node's `max_request_body_bytes` caps every route: a route can lower
/// its limit but not raise it past what the operator allows (#1215, decided
/// 9 Dec 2026).
#[tokio::test]
async fn a_route_cannot_raise_its_body_limit_past_the_node_cap() {
    let port =
        backend(axum::Router::new().route("/", axum::routing::post(|| async { "ok" }))).await;
    let (url, shutdown) = proxy(
        port,
        ingress(None, Some("64Mi")),
        WrapperConfig {
            max_request_body_bytes: 2 * MIB,
            ..WrapperConfig::default()
        },
    )
    .await;
    let response = reqwest::Client::new()
        .post(url)
        .header("host", "web.test")
        .body(vec![b'x'; 3 * MIB])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 413);
    shutdown.cancel();
}

/// A chunked upload has no length to check up front. It is refused once
/// it grows past the route's limit, even though it has started streaming.
#[tokio::test]
async fn a_streamed_body_that_grows_past_the_route_limit_is_refused_with_413() {
    let app = axum::Router::new().route(
        "/",
        axum::routing::post(|body: Body| async move {
            let mut stream = body.into_data_stream();
            while let Some(Ok(_)) = stream.next().await {}
            "the backend saw the end of the body"
        }),
    );
    let port = backend(app).await;
    let (url, shutdown) = proxy(port, ingress(None, Some("2Mi")), WrapperConfig::default()).await;
    // 64 KiB pieces, ending with the one that crosses the limit, so the
    // client has written its whole body when the refusal comes back.
    let pieces = (2 * MIB) / (64 * 1024) + 1;
    let stream = futures_util::stream::iter(0..pieces)
        .map(|_| Ok::<_, std::io::Error>(Bytes::from(vec![b'x'; 64 * 1024])));
    let response = reqwest::Client::new()
        .post(url)
        .header("host", "web.test")
        .body(reqwest::Body::wrap_stream(stream))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 413);
    shutdown.cancel();
}

/// How a raw client frames the body it uploads.
#[derive(Clone, Copy)]
enum Framing {
    /// A `Content-Length` header the proxy can refuse before reading.
    Declared,
    /// Chunked: the proxy finds out only as the body grows.
    Chunked,
}

/// A backend that reads every request body to the end before it answers.
fn reading_backend() -> axum::Router {
    axum::Router::new().route(
        "/",
        axum::routing::post(|body: Body| async move {
            let mut stream = body.into_data_stream();
            while let Some(Ok(_)) = stream.next().await {}
            "the backend saw the end of the body"
        }),
    )
}

/// Upload a 3 MiB body through a route limited to `limit` from a raw
/// socket that keeps writing whatever the proxy answers, the way a slow
/// real client does. Returns the response, or the first error a write or
/// the read hit.
async fn upload_slowly(
    framing: Framing,
    app: axum::Router,
    limit: &str,
) -> Result<String, std::io::Error> {
    let port = backend(app).await;
    let (url, shutdown) = proxy(port, ingress(None, Some(limit)), WrapperConfig::default()).await;
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let mut socket = tokio::net::TcpStream::connect(address).await?;
    let length = match framing {
        Framing::Declared => format!("content-length: {}", 3 * MIB),
        Framing::Chunked => "transfer-encoding: chunked".to_string(),
    };
    socket
        .write_all(
            format!("POST / HTTP/1.1\r\nhost: web.test\r\nconnection: close\r\n{length}\r\n\r\n")
                .as_bytes(),
        )
        .await?;
    let piece = vec![b'x'; 64 * 1024];
    for index in 0..(3 * MIB) / piece.len() {
        if let Framing::Chunked = framing {
            socket
                .write_all(format!("{:x}\r\n", piece.len()).as_bytes())
                .await?;
        }
        socket.write_all(&piece).await?;
        if let Framing::Chunked = framing {
            socket.write_all(b"\r\n").await?;
        }
        // Give the proxy and the backend time to answer, and, if they are
        // going to, close, while a good part of the body is still to come.
        let pause = if index == 0 || index == 34 { 300 } else { 2 };
        tokio::time::sleep(Duration::from_millis(pause)).await;
    }
    if let Framing::Chunked = framing {
        socket.write_all(b"0\r\n\r\n").await?;
    }
    let mut response = Vec::new();
    socket.read_to_end(&mut response).await?;
    shutdown.cancel();
    Ok(String::from_utf8_lossy(&response).into_owned())
}

/// A client that writes its whole over-limit body, slowly, still reads the
/// 413: the proxy reads and drops the rest instead of resetting the
/// connection under the client's writes (#2961).
#[tokio::test]
async fn a_client_still_writing_a_declared_body_past_the_limit_reads_the_413() {
    let response = upload_slowly(Framing::Declared, reading_backend(), "2Mi")
        .await
        .unwrap();
    assert!(response.starts_with("HTTP/1.1 413"), "{response}");
}

/// The same for a chunked body, refused once it has grown past the limit.
#[tokio::test]
async fn a_client_still_writing_a_streamed_body_past_the_limit_reads_the_413() {
    let response = upload_slowly(Framing::Chunked, reading_backend(), "2Mi")
        .await
        .unwrap();
    assert!(response.starts_with("HTTP/1.1 413"), "{response}");
}

/// A backend may answer before it has read the upload, an authentication
/// failure for one. The client still writing its body reads that answer,
/// not a reset (#2961).
#[tokio::test]
async fn a_client_still_writing_reads_a_backend_answer_that_came_early() {
    let app = axum::Router::new().route(
        "/",
        axum::routing::post(|| async { (axum::http::StatusCode::UNAUTHORIZED, "who are you") }),
    );
    let response = upload_slowly(Framing::Chunked, app, "64Mi").await.unwrap();
    assert!(response.starts_with("HTTP/1.1 401"), "{response}");
}

/// Read one HTTP/1.1 request head off a raw socket.
async fn request_head(socket: &mut tokio::net::TcpStream) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(socket.read_u8().await.unwrap());
    }
    String::from_utf8(head).unwrap()
}

/// Wait until the peer closes `socket`, reading and dropping anything it
/// sends. True if it closed within `limit`.
async fn closes_within(socket: &mut tokio::net::TcpStream, limit: Duration) -> bool {
    let mut buffer = [0u8; 1024];
    tokio::time::timeout(limit, async {
        loop {
            match socket.read(&mut buffer).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
    })
    .await
    .is_ok()
}

/// What the raw backend does once it has the proxy's request.
#[derive(Clone, Copy)]
enum Answer {
    /// Nothing: a model still working out its first token.
    Nothing,
    /// A chunked response head and one chunk, then nothing more.
    FirstChunk,
}

/// A raw backend that answers one request as `answer` says, then reports
/// on `closed` whether the proxy closed the upstream connection.
async fn abandoned_backend(answer: Answer) -> (u16, tokio::sync::oneshot::Receiver<bool>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (closed, report) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        request_head(&mut socket).await;
        if let Answer::FirstChunk = answer {
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n")
                .await
                .unwrap();
            socket.write_all(b"d\r\ndata: one\n\n\r\n").await.unwrap();
        }
        let _ = closed.send(closes_within(&mut socket, Duration::from_secs(5)).await);
    });
    (port, report)
}

/// The client's side of an abandoned request: send it, read as far as
/// `answer` lets it, and hang up.
async fn abandon(url: &str, answer: Answer) {
    let address = url
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_string();
    let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
    client
        .write_all(b"GET / HTTP/1.1\r\nHost: web.test\r\n\r\n")
        .await
        .unwrap();
    match answer {
        // Give the proxy time to send the request on before hanging up.
        Answer::Nothing => tokio::time::sleep(Duration::from_millis(300)).await,
        Answer::FirstChunk => {
            let mut seen = Vec::new();
            while !String::from_utf8_lossy(&seen).contains("data: one") {
                let mut buffer = [0u8; 256];
                let n = client.read(&mut buffer).await.unwrap();
                assert!(n > 0, "the proxy closed before the first event");
                seen.extend_from_slice(&buffer[..n]);
            }
        }
    }
    drop(client);
}

#[tokio::test]
async fn a_client_that_hangs_up_before_the_first_byte_closes_the_upstream_request() {
    let (port, closed) = abandoned_backend(Answer::Nothing).await;
    let (url, shutdown) = proxy(port, ingress(Some("1h"), None), WrapperConfig::default()).await;
    abandon(&url, Answer::Nothing).await;
    assert!(
        closed.await.unwrap(),
        "the upstream request outlived its client"
    );
    shutdown.cancel();
}

#[tokio::test]
async fn a_client_that_hangs_up_mid_stream_closes_the_upstream_request() {
    let (port, closed) = abandoned_backend(Answer::FirstChunk).await;
    let (url, shutdown) = proxy(port, ingress(Some("1h"), None), WrapperConfig::default()).await;
    abandon(&url, Answer::FirstChunk).await;
    assert!(
        closed.await.unwrap(),
        "the upstream stream outlived its client"
    );
    shutdown.cancel();
}

/// A raw backend that reads the request head and `read` bytes of body,
/// answers 401 in full, and resets the connection with the rest of the
/// body unread, the way a server that closes on an unread upload does.
///
/// The answer says `connection: close`, as a server that means to close
/// the connection should. Without it the proxy may pool the connection
/// once it has written the whole body into the kernel's buffers, which on
/// Linux hold all 4 MiB, and send the next request down it just before the
/// reset lands: a 502 for a request the backend never saw. That is
/// HTTP/1.1's keep-alive race, not the one under test (#2980).
async fn early_answer_then_reset(read: usize) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                request_head(&mut socket).await;
                let mut buffer = vec![0u8; read];
                let _ = socket.read_exact(&mut buffer).await;
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 401 Unauthorized\r\nconnection: close\r\ncontent-length: 11\r\n\r\nwho are you",
                    )
                    .await;
                let _ = socket2::SockRef::from(&socket).set_linger(Some(Duration::ZERO));
                drop(socket);
            });
        }
    });
    port
}

/// A backend that answers early and resets the connection under the
/// upload: the answer and the reset can reach the proxy between hyper's
/// read and its next write, which used to fail the request with the answer
/// unread, a 502 for a request the backend had answered (#2980). Forty runs
/// lost about one in five before the fix.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backend_answer_followed_by_a_reset_reaches_a_client_still_writing() {
    let port = early_answer_then_reset(256 * 1024).await;
    let (url, shutdown) = proxy(port, ingress(None, Some("64Mi")), WrapperConfig::default()).await;
    let address = url
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_string();
    let mut failures = 0;
    let runs = 40;
    for _ in 0..runs {
        let mut socket = tokio::net::TcpStream::connect(&address).await.unwrap();
        socket
            .write_all(b"POST / HTTP/1.1\r\nhost: web.test\r\nconnection: close\r\ntransfer-encoding: chunked\r\n\r\n")
            .await
            .unwrap();
        let (mut reader, mut writer) = socket.into_split();
        // The write side stays open until the answer has been read. Dropping
        // it would send a FIN, and the proxy takes a client that half-closes
        // before its answer for one that hung up: hyper's `half_close` is
        // off. When the proxy took the whole body before the backend's
        // answer came back, which a loaded Linux VM managed about one time
        // in three, the client read nothing at all (#2980).
        let upload = async {
            let piece = vec![b'x'; 64 * 1024];
            let send = async {
                for _ in 0..64 {
                    writer
                        .write_all(format!("{:x}\r\n", piece.len()).as_bytes())
                        .await?;
                    writer.write_all(&piece).await?;
                    writer.write_all(b"\r\n").await?;
                }
                writer.write_all(b"0\r\n\r\n").await
            };
            // A write that fails because the proxy has answered and closed
            // is expected; only the answer matters.
            let _ = send.await;
            std::future::pending::<()>().await
        };
        let mut response = Vec::new();
        tokio::select! {
            _ = reader.read_to_end(&mut response) => {}
            _ = upload => {}
        }
        drop(writer);
        let response = String::from_utf8_lossy(&response).into_owned();
        if !response.starts_with("HTTP/1.1 401") {
            failures += 1;
            eprintln!("got: {}", response.lines().next().unwrap_or(""));
        }
    }
    shutdown.cancel();
    assert_eq!(
        failures, 0,
        "{failures} of {runs} lost the backend's answer"
    );
}

/// Read one request head off a raw socket, or `None` if the connection
/// ends first.
async fn next_request_head(socket: &mut tokio::net::TcpStream) -> Option<String> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(socket.read_u8().await.ok()?);
    }
    String::from_utf8(head).ok()
}

/// A raw keep-alive backend that answers an upload early and then drops
/// the connection under the next request.
///
/// A request with an `x-early` header is answered 401 at once, its body
/// unread, and the answer keeps the connection alive: no `connection:
/// close`. The backend then reads and drops what follows until the next
/// request on that connection begins, and resets the connection under it,
/// the way a server that gives up on an unread upload behaves. Any other
/// request is read to the end of its `content-length` and answered 200.
/// Returns the port and the number of connections accepted.
async fn early_answer_keep_alive() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                while let Some(head) = next_request_head(&mut socket).await {
                    let head = head.to_ascii_lowercase();
                    if head.contains("x-early:") {
                        let _ = socket
                            .write_all(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 11\r\n\r\nwho are you")
                            .await;
                        reset_at_the_next_request(socket).await;
                        return;
                    }
                    let length = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    let mut body = vec![0u8; length];
                    if socket.read_exact(&mut body).await.is_err() {
                        return;
                    }
                    if socket
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
    (port, accepted)
}

/// Read and drop bytes until another request starts on `socket`, then
/// reset the connection.
async fn reset_at_the_next_request(mut socket: tokio::net::TcpStream) {
    let mut seen = Vec::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        match socket.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(read) => seen.extend_from_slice(&buffer[..read]),
        }
        if seen.windows(6).any(|window| window == b"POST /") {
            break;
        }
        // Keep only a tail long enough to hold a split "POST /".
        let keep = seen.len().saturating_sub(5);
        seen.drain(..keep);
    }
    let _ = socket2::SockRef::from(&socket).set_linger(Some(Duration::ZERO));
    drop(socket);
}

/// Send a raw request through the proxy and read the whole response.
async fn raw_exchange(address: &str, request: &[u8]) -> String {
    let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
    socket.write_all(request).await.unwrap();
    let mut response = Vec::new();
    let _ = socket.read_to_end(&mut response).await;
    String::from_utf8_lossy(&response).into_owned()
}

/// A streamed upload the backend answers before the proxy has sent all of
/// it. The client reads the answer, then finishes its body.
async fn upload_answered_early(address: &str) -> String {
    let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
    socket
        .write_all(b"POST / HTTP/1.1\r\nhost: web.test\r\nx-early: yes\r\nconnection: close\r\ntransfer-encoding: chunked\r\n\r\n")
        .await
        .unwrap();
    // More than the proxy buffers, so the body streams to the backend.
    let piece = vec![b'x'; 64 * 1024];
    for _ in 0..(MIB / piece.len()) + 2 {
        socket
            .write_all(format!("{:x}\r\n", piece.len()).as_bytes())
            .await
            .unwrap();
        socket.write_all(&piece).await.unwrap();
        socket.write_all(b"\r\n").await.unwrap();
    }
    let mut answer = Vec::new();
    let mut buffer = [0u8; 1024];
    // The proxy streams the answer chunked, so look for its text.
    while !answer.windows(11).any(|window| window == b"who are you") {
        match socket.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => answer.extend_from_slice(&buffer[..read]),
        }
    }
    // The rest of the body, after the answer: the proxy's request to the
    // backend ends only now.
    socket
        .write_all(format!("{:x}\r\n", piece.len()).as_bytes())
        .await
        .unwrap();
    socket.write_all(&piece).await.unwrap();
    socket.write_all(b"\r\n0\r\n\r\n").await.unwrap();
    let _ = socket.read_to_end(&mut answer).await;
    String::from_utf8_lossy(&answer).into_owned()
}

/// A backend that answers an upload early and keeps the connection alive
/// may still drop it a moment later. The proxy must not reuse that
/// connection: a POST sent down it is lost to the reset and can't be sent
/// again, so its client got a 502 from a healthy backend (#3053).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_after_an_early_answer_does_not_reuse_that_connection() {
    let (port, accepted) = early_answer_keep_alive().await;
    let (url, shutdown) = proxy(port, ingress(None, Some("64Mi")), WrapperConfig::default()).await;
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let runs = 5;
    for run in 0..runs {
        let early = upload_answered_early(address).await;
        assert!(early.starts_with("HTTP/1.1 401"), "run {run}: {early}");
        // Long enough for the connection to go back to the pool.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let next = raw_exchange(
            address,
            b"POST / HTTP/1.1\r\nhost: web.test\r\nconnection: close\r\ncontent-length: 5\r\n\r\nhello",
        )
        .await;
        assert!(next.starts_with("HTTP/1.1 200"), "run {run}: {next}");
    }
    // Each early answer cost its connection: the plain POSTs that followed
    // went on new ones.
    assert!(accepted.load(Ordering::SeqCst) >= runs + 1);
    shutdown.cancel();
}

/// Ordinary requests, buffered and streamed, still share one kept-alive
/// backend connection: only an early answer stops a connection's reuse.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_answered_after_their_body_reuse_one_backend_connection() {
    let (port, accepted) = early_answer_keep_alive().await;
    let (url, shutdown) = proxy(port, ingress(None, Some("64Mi")), WrapperConfig::default()).await;
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let big = 2 * MIB;
    let mut streamed = format!(
        "POST / HTTP/1.1\r\nhost: web.test\r\nconnection: close\r\ncontent-length: {big}\r\n\r\n"
    )
    .into_bytes();
    streamed.extend(std::iter::repeat_n(b'x', big));
    let requests: [&[u8]; 4] = [
        b"POST / HTTP/1.1\r\nhost: web.test\r\nconnection: close\r\ncontent-length: 5\r\n\r\nhello",
        b"GET / HTTP/1.1\r\nhost: web.test\r\nconnection: close\r\n\r\n",
        &streamed,
        b"POST / HTTP/1.1\r\nhost: web.test\r\nconnection: close\r\ncontent-length: 5\r\n\r\nagain",
    ];
    for (index, request) in requests.iter().enumerate() {
        let response = raw_exchange(address, request).await;
        assert!(
            response.starts_with("HTTP/1.1 200"),
            "request {index}: {response}"
        );
        // Long enough for the connection to go back to the pool.
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
    shutdown.cancel();
}
