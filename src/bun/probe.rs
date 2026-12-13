/// Health probing.
///
/// Runs one probe of the kind a check declares and classifies the outcome
/// into a `HealthStatus`: an HTTP `GET` with `reqwest`, or a TCP connect
/// with `tokio::net::TcpStream`. Separates effectful I/O (this module) from
/// pure decision logic (`health.rs`).
use std::sync::OnceLock;
use std::time::Duration;

use super::health::{HealthCheckConfig, HealthStatus, ProbeKind};

/// A local failure which must not be attributed to the workload.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ProbeError {
    /// The node could not construct its shared HTTP client.
    #[error("health probe client unavailable: {0}")]
    Client(String),
    /// The configured probe cannot form a valid HTTP request.
    #[error("invalid health probe request: {0}")]
    Request(String),
    /// This node can't run this kind of probe.
    #[error("{0} health checks aren't supported on this node yet")]
    Unsupported(&'static str),
}

fn probe_client() -> &'static Result<reqwest::Client, ProbeError> {
    static CLIENT: OnceLock<Result<reqwest::Client, ProbeError>> = OnceLock::new();
    CLIENT.get_or_init(|| {
        crate::http_client::builder()
            .danger_accept_invalid_certs(true)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .pool_max_idle_per_host(1)
            .build()
            .map_err(|error| ProbeError::Client(error.to_string()))
    })
}

/// The URL to probe: the instance's address with the configured path and
/// query. The path is never pasted next to the authority as text, where
/// `@` or `//` would make it name another host (#2401); admission refuses
/// such a path, and this refuses one that skipped admission (a spec already
/// in desired state).
fn probe_url(path: &str, tls: bool, port: u16, host: &str) -> Result<reqwest::Url, ProbeError> {
    crate::config::validate::check_http_path(path)
        .map_err(|reason| ProbeError::Request(format!("health {reason}")))?;
    let scheme = if tls { "https" } else { "http" };
    let mut url = reqwest::Url::parse(&format!("{scheme}://{host}:{port}/"))
        .map_err(|error| ProbeError::Request(error.to_string()))?;
    let (path, query) = match path.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (path, None),
    };
    url.set_path(path);
    url.set_query(query);
    Ok(url)
}

/// Probe the instance at `host` once, the way its check says, within the
/// check's timeout. The same function serves steady-state checks and the
/// deploy gate, so a replacement is judged by the probe that will route to
/// it. A local error (a bad request, a kind this node can't run) is a
/// [`ProbeError`], never a failure of the workload.
pub async fn probe(config: &HealthCheckConfig, host: &str) -> Result<HealthStatus, ProbeError> {
    match &config.kind {
        ProbeKind::Http { path, tls, port } => {
            probe_http(path, *tls, *port, host, config.timeout).await
        }
        ProbeKind::Tcp { port } => Ok(probe_tcp(host, *port, config.timeout).await),
        // TODO(#634): exec probes, through `Grill::exec` with the timeout
        // killing the command. Admission refuses them until then.
        ProbeKind::Exec { .. } => Err(ProbeError::Unsupported("exec")),
    }
}

/// Probe the local workload with a shared HTTP pool and a per-request deadline.
/// Local configuration errors are distinct from workload health failures.
async fn probe_http(
    path: &str,
    tls: bool,
    port: u16,
    host: &str,
    timeout: Duration,
) -> Result<HealthStatus, ProbeError> {
    let url = probe_url(path, tls, port, host)?;
    let client = probe_client().as_ref().map_err(Clone::clone)?;
    match tokio::time::timeout(timeout, client.get(url).timeout(timeout).send()).await {
        Ok(Ok(response)) => Ok(if response.status().is_success() {
            HealthStatus::Healthy
        } else {
            HealthStatus::Unhealthy
        }),
        Ok(Err(error)) if error.is_builder() => Err(ProbeError::Request(error.to_string())),
        Ok(Err(error)) => Ok(if error.is_timeout() {
            HealthStatus::Timeout
        } else {
            HealthStatus::ConnectionRefused
        }),
        Err(_) => Ok(HealthStatus::Timeout),
    }
}

/// Connect to `host:port` and close the connection: an accepted connect
/// passes. Nothing is sent or read, because a TCP service (Redis,
/// PostgreSQL) needn't speak first and a probe that did would have to know
/// its protocol.
async fn probe_tcp(host: &str, port: u16, timeout: Duration) -> HealthStatus {
    match tokio::time::timeout(timeout, tokio::net::TcpStream::connect((host, port))).await {
        // Dropping the stream closes it.
        Ok(Ok(_stream)) => HealthStatus::Healthy,
        Ok(Err(_)) => HealthStatus::ConnectionRefused,
        Err(_) => HealthStatus::Timeout,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bun::health::{HealthCheckConfig, ProbeKind};
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    fn test_config(port: u16) -> HealthCheckConfig {
        HealthCheckConfig {
            kind: ProbeKind::Http {
                path: "/healthz".to_string(),
                tls: false,
                port,
            },
            interval: Duration::from_secs(10),
            timeout: Duration::from_secs(2),
            threshold_unhealthy: 3,
            threshold_healthy: 1,
            initial_delay: Duration::ZERO,
            startup_timeout: Duration::from_secs(300),
            restart_after: Some(Duration::from_secs(60)),
        }
    }

    fn set_path(config: &mut HealthCheckConfig, new_path: String) {
        if let ProbeKind::Http { path, .. } = &mut config.kind {
            *path = new_path;
        }
    }

    fn tcp_config(port: u16, timeout: Duration) -> HealthCheckConfig {
        HealthCheckConfig {
            kind: ProbeKind::Tcp { port },
            timeout,
            ..test_config(port)
        }
    }

    #[tokio::test]
    async fn a_tcp_probe_passes_when_the_port_accepts() {
        // The listener never reads or writes: a TCP service needn't speak
        // first, and the kernel completes the handshake before `accept`.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let status = probe(&tcp_config(port, Duration::from_secs(2)), "127.0.0.1")
            .await
            .unwrap();
        assert_eq!(status, HealthStatus::Healthy);
        drop(listener);
    }

    #[tokio::test]
    async fn a_tcp_probe_fails_on_a_refusing_port() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let status = probe(&tcp_config(port, Duration::from_secs(2)), "127.0.0.1")
            .await
            .unwrap();
        assert_eq!(status, HealthStatus::ConnectionRefused);
    }

    /// Linux only: macOS rounds a tiny backlog up and keeps accepting.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_tcp_probe_fails_within_its_timeout_when_the_backlog_is_full() {
        // A listener with a backlog of one that never accepts: once its
        // queue is full, Linux drops the next SYN, so the connect hangs.
        // The probe fails, and in no more than its timeout.
        let socket = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )
        .unwrap();
        socket
            .bind(
                &"127.0.0.1:0"
                    .parse::<std::net::SocketAddr>()
                    .unwrap()
                    .into(),
            )
            .unwrap();
        socket.listen(0).unwrap();
        let address = socket.local_addr().unwrap().as_socket().unwrap();
        let mut held = Vec::new();
        for _ in 0..8 {
            if let Ok(Ok(stream)) = tokio::time::timeout(
                Duration::from_millis(200),
                tokio::net::TcpStream::connect(address),
            )
            .await
            {
                held.push(stream);
            }
        }
        let timeout = Duration::from_millis(300);
        let started = std::time::Instant::now();
        let status = probe(&tcp_config(address.port(), timeout), "127.0.0.1")
            .await
            .unwrap();
        assert!(
            matches!(
                status,
                HealthStatus::Timeout | HealthStatus::ConnectionRefused
            ),
            "{status:?}"
        );
        assert!(started.elapsed() < timeout + Duration::from_secs(1));
    }

    #[tokio::test]
    async fn an_exec_probe_is_a_local_error_until_exec_probes_land() {
        let config = HealthCheckConfig {
            kind: ProbeKind::Exec {
                command: vec!["true".to_string()],
            },
            ..test_config(1)
        };
        let result = probe(&config, "127.0.0.1").await;
        assert!(
            matches!(result, Err(ProbeError::Unsupported("exec"))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn malformed_probe_target_is_a_local_error_not_connection_refused() {
        assert!(probe(&test_config(8080), "invalid host").await.is_err());
    }

    #[tokio::test]
    async fn a_path_cannot_move_the_probe_to_another_host() {
        // `@host` after the port turns the instance address into URL
        // userinfo and makes Bun probe a host the app's author chose (#2401).
        let a = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let b = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let b_port = b.local_addr().unwrap().port();
        let mut config = test_config(a.local_addr().unwrap().port());
        set_path(&mut config, format!("@127.0.0.1:{b_port}/"));
        config.timeout = Duration::from_millis(500);
        let result = probe(&config, "127.0.0.1").await;
        assert!(matches!(result, Err(ProbeError::Request(_))), "{result:?}");
        assert!(
            tokio::time::timeout(Duration::from_millis(200), b.accept())
                .await
                .is_err(),
            "the probe reached the other listener"
        );
    }

    #[tokio::test]
    async fn a_path_with_a_query_string_is_probed_as_written() {
        use tokio::io::AsyncReadExt;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let n = socket.read(&mut request).await.unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8_lossy(&request[..n]).to_string()
        });
        let mut config = test_config(port);
        set_path(&mut config, "/healthz?full=1".to_string());
        assert_eq!(
            probe(&config, "127.0.0.1").await.unwrap(),
            HealthStatus::Healthy
        );
        let request = server.await.unwrap();
        assert!(
            request.starts_with("GET /healthz?full=1 HTTP/1.1"),
            "{request}"
        );
    }

    #[tokio::test]
    async fn consecutive_probes_reuse_an_http_connection() {
        use tokio::io::AsyncReadExt;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            for _ in 0..2 {
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let byte = tokio::time::timeout(Duration::from_secs(3), socket.read_u8())
                        .await
                        .unwrap()
                        .unwrap();
                    request.push(byte);
                }
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n",
                    )
                    .await
                    .unwrap();
            }
        });
        let config = test_config(port);
        for _ in 0..2 {
            assert_eq!(
                probe(&config, "127.0.0.1").await.unwrap(),
                HealthStatus::Healthy
            );
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn redirect_is_not_a_successful_health_response() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket.write_all(b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/\r\nContent-Length: 0\r\n\r\n").await.unwrap();
        });
        assert_eq!(
            probe(&test_config(port), "127.0.0.1").await.unwrap(),
            HealthStatus::Unhealthy
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn healthy_on_200() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let response = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
            // Read the request first
            let mut buf = vec![0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let config = test_config(port);
        let status = probe(&config, "127.0.0.1").await.unwrap();
        assert_eq!(status, HealthStatus::Healthy);
    }

    #[tokio::test]
    async fn unhealthy_on_500() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let response = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 5\r\n\r\nerror";
            let mut buf = vec![0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let config = test_config(port);
        let status = probe(&config, "127.0.0.1").await.unwrap();
        assert_eq!(status, HealthStatus::Unhealthy);
    }

    #[tokio::test]
    async fn timeout_on_hung_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            // Accept but never respond
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let mut config = test_config(port);
        config.timeout = Duration::from_millis(200);
        let status = probe(&config, "127.0.0.1").await.unwrap();
        assert!(
            status == HealthStatus::Timeout || status == HealthStatus::ConnectionRefused,
            "expected timeout or connection refused, got {status:?}"
        );
    }

    #[tokio::test]
    async fn connection_refused_on_closed_port() {
        // Use a port that nothing is listening on
        let config = test_config(1);
        let status = probe(&config, "127.0.0.1").await.unwrap();
        assert_eq!(status, HealthStatus::ConnectionRefused);
    }

    #[tokio::test]
    async fn uses_correct_path_and_port() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 1024];
            let n = tokio::io::AsyncReadExt::read(&mut socket, &mut buf)
                .await
                .unwrap();
            let request = String::from_utf8_lossy(&buf[..n]);
            // Verify the path is correct
            assert!(
                request.contains("GET /healthz"),
                "expected /healthz in request, got: {request}"
            );
            let response = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let config = test_config(port);
        let status = probe(&config, "127.0.0.1").await.unwrap();
        assert_eq!(status, HealthStatus::Healthy);
    }
}
