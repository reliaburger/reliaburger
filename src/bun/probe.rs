/// Health probing.
///
/// Runs one probe of the kind a check declares and classifies the outcome
/// into a `HealthStatus`: an HTTP `GET` with `reqwest`, a TCP connect with
/// `tokio::net::TcpStream`, or a command run inside the instance through
/// [`Grill::exec`]. Separates effectful I/O (this module) from pure decision
/// logic (`health.rs`).
use std::sync::OnceLock;
use std::time::Duration;

use tokio::sync::Semaphore;

use super::health::{HealthCheckConfig, HealthStatus, ProbeKind, failure_words};
use crate::grill::{Grill, InstanceId};

/// Most exec probes one node runs at once (#634, decision 7). Each is a
/// process (on runc, a `runc exec` too), so forty instances probing by exec
/// can't start forty at once on a small node.
pub const MAX_CONCURRENT_EXEC_PROBES: usize = 4;

/// Most bytes of an exec probe's output kept as evidence for the decision
/// that restarts or gives up its instance. The rest is dropped.
pub const EXEC_OUTPUT_LIMIT: usize = 4096;

/// Most of the node's exec slots one app's probes hold at once, so one app
/// can't starve the others (review of #2958).
pub const MAX_EXEC_PROBES_PER_APP: usize = 2;

/// The exec probe slots of one node: [`MAX_CONCURRENT_EXEC_PROBES`] for the
/// node, and [`MAX_EXEC_PROBES_PER_APP`] of them at most for any one app.
#[derive(Debug)]
pub struct ExecSlots {
    /// The node's slots.
    pub node: Semaphore,
    per_app: usize,
    // A std mutex: it's held only to look up or insert an app's semaphore,
    // never across an await.
    apps: std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<Semaphore>>>,
}

impl ExecSlots {
    /// `node` slots for the node, at most `per_app` of them per app.
    pub fn new(node: usize, per_app: usize) -> Self {
        Self {
            node: Semaphore::new(node),
            per_app,
            apps: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// The semaphore that bounds `app`'s share, made on first use.
    fn app(&self, app: &str) -> std::sync::Arc<Semaphore> {
        let mut apps = self
            .apps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::sync::Arc::clone(
            apps.entry(app.to_string())
                .or_insert_with(|| std::sync::Arc::new(Semaphore::new(self.per_app))),
        )
    }
}

/// The node's exec probe slots, shared by the steady-state checks and the
/// deploy gate. One Bun is one node, so a process-wide value is a per-node
/// cap.
pub fn exec_probe_slots() -> &'static ExecSlots {
    static SLOTS: std::sync::OnceLock<ExecSlots> = std::sync::OnceLock::new();
    SLOTS.get_or_init(|| ExecSlots::new(MAX_CONCURRENT_EXEC_PROBES, MAX_EXEC_PROBES_PER_APP))
}

/// What one probe found: its result and, for an exec probe, what the
/// command said (its exit and the start of its output), as evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    /// Whether the probe passed, and how it failed if it didn't.
    pub status: HealthStatus,
    /// What an exec probe's command said, cut to [`EXEC_OUTPUT_LIMIT`]
    /// bytes. The app wrote it, so it's shown as untrusted text. `None` for
    /// the network kinds.
    pub output: Option<String>,
    /// The status an HTTP check was answered with, when it was answered.
    /// The number only: the reason phrase and the body are the app's text.
    pub http_status: Option<u16>,
}

impl From<HealthStatus> for ProbeReport {
    fn from(status: HealthStatus) -> Self {
        Self {
            status,
            output: None,
            http_status: None,
        }
    }
}

impl ProbeReport {
    /// How the probe failed, in the node's words; `None` when it passed.
    pub fn failure(&self) -> Option<String> {
        failure_words(self.status, self.output.as_deref(), self.http_status)
    }
}

/// The instance a probe checks, and what it takes to reach it.
pub struct ProbeTarget<'a, G> {
    /// The runtime that runs an exec probe inside the instance.
    pub grill: &'a G,
    /// The instance itself.
    pub instance: &'a InstanceId,
    /// The address a network probe connects to (see `probe_host`).
    pub host: &'a str,
    /// The node's exec probe slots, normally [`exec_probe_slots`].
    pub exec_slots: &'a ExecSlots,
    /// The longest an exec probe waits for its slots before it gives up as
    /// a local error: the check's interval for a steady probe, what's left
    /// of the deadline for a deploy's gate.
    pub slot_patience: Duration,
}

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
    /// The runtime couldn't run an exec probe's command at all: the
    /// instance isn't running, or its owner didn't answer. A command that
    /// ran and failed isn't this.
    #[error("exec health check couldn't run: {0}")]
    Exec(String),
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

/// Probe `target` once, the way its check says, within the check's
/// timeout. The same function serves steady-state checks and the deploy
/// gate, so a replacement is judged by the probe that will route to it. A
/// local error (a bad request, a runtime that couldn't run the command) is
/// a [`ProbeError`], never a failure of the workload.
pub async fn probe_instance<G: Grill>(
    config: &HealthCheckConfig,
    target: &ProbeTarget<'_, G>,
) -> Result<ProbeReport, ProbeError> {
    match &config.kind {
        ProbeKind::Exec { command } => probe_exec(target, command, config.timeout).await,
        _ => probe_network(config, target.host).await,
    }
}

/// Probe the instance at `host` once over the network, the way an `http`,
/// `https` or `tcp` check says, within the check's timeout. An exec check
/// needs the runtime, so it goes through [`probe_instance`]; here it's a
/// local error.
pub async fn probe(config: &HealthCheckConfig, host: &str) -> Result<HealthStatus, ProbeError> {
    probe_network(config, host)
        .await
        .map(|report| report.status)
}

/// [`probe`], with the status an HTTP check was answered with.
async fn probe_network(config: &HealthCheckConfig, host: &str) -> Result<ProbeReport, ProbeError> {
    match &config.kind {
        ProbeKind::Http { path, tls, port } => {
            probe_http(path, *tls, *port, host, config.timeout).await
        }
        ProbeKind::Tcp { port } => Ok(probe_tcp(host, *port, config.timeout).await.into()),
        ProbeKind::Exec { .. } => Err(ProbeError::Unsupported("exec")),
    }
}

/// Run `command` inside the instance once: exit status 0 within `timeout`
/// passes.
///
/// The probe first takes one of the node's exec slots, and waits for one
/// without counting the wait against the app: the timeout starts once the
/// command can run. On timeout the `Grill::exec` future is dropped, and
/// dropping it is what kills the command. The runtime's owner holds it, and
/// the closed socket tells the owner to kill it and everything it started,
/// including the process `runc exec` left inside the container (#710).
/// Nothing here blocks a worker thread: the command runs in the owner, and
/// this task only waits on its socket.
async fn probe_exec<G: Grill>(
    target: &ProbeTarget<'_, G>,
    command: &[String],
    timeout: Duration,
) -> Result<ProbeReport, ProbeError> {
    // The app's share first, then a node slot, so an app at its share
    // never holds a node slot it can't use. Neither semaphore is closed, so
    // `acquire` can't fail; waiting longer than the patience gives up.
    let app = crate::grill::InstanceIdentity::parse(&target.instance.0).map_or_else(
        || target.instance.0.clone(),
        |id| format!("{}/{}", id.namespace, id.app),
    );
    let app_slots = target.exec_slots.app(&app);
    let slots = tokio::time::timeout(target.slot_patience, async {
        let app_slot = app_slots.acquire().await;
        let node_slot = target.exec_slots.node.acquire().await;
        (app_slot, node_slot)
    })
    .await;
    let Ok((Ok(_app_slot), Ok(_node_slot))) = slots else {
        return Err(ProbeError::Exec(format!(
            "no exec probe slot on this node within {}s",
            target.slot_patience.as_secs()
        )));
    };
    let ran = tokio::time::timeout(timeout, target.grill.exec(target.instance, command)).await;
    let Ok(ran) = ran else {
        return Ok(ProbeReport {
            status: HealthStatus::Timeout,
            output: Some(format!(
                "no exit within {}s; the command was killed",
                timeout.as_secs()
            )),
            http_status: None,
        });
    };
    let output = ran.map_err(|error| ProbeError::Exec(error.to_string()))?;
    // A command that couldn't start (no such program in the image) is the
    // check's own failure, not the node's: it fails like a non-zero exit.
    let (status, said) = match &output.start_failure {
        Some(failure) => (
            HealthStatus::Unhealthy,
            format!("couldn't start: {}", failure.reason),
        ),
        None if output.exit_code == 0 => (HealthStatus::Healthy, "exited 0".to_string()),
        None => (
            HealthStatus::Unhealthy,
            format!("exited {}", output.exit_code),
        ),
    };
    let text = output.output.trim_end();
    let evidence = if text.is_empty() {
        said
    } else {
        format!("{said}: {text}")
    };
    Ok(ProbeReport {
        status,
        output: Some(cut_to(evidence, EXEC_OUTPUT_LIMIT)),
        http_status: None,
    })
}

/// `text` cut to at most `limit` bytes, at a character boundary.
fn cut_to(mut text: String, limit: usize) -> String {
    if text.len() > limit {
        let mut end = limit;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

/// Probe the local workload with a shared HTTP pool and a per-request deadline.
/// Local configuration errors are distinct from workload health failures.
async fn probe_http(
    path: &str,
    tls: bool,
    port: u16,
    host: &str,
    timeout: Duration,
) -> Result<ProbeReport, ProbeError> {
    let url = probe_url(path, tls, port, host)?;
    let client = probe_client().as_ref().map_err(Clone::clone)?;
    match tokio::time::timeout(timeout, client.get(url).timeout(timeout).send()).await {
        Ok(Ok(response)) => Ok(ProbeReport {
            status: if response.status().is_success() {
                HealthStatus::Healthy
            } else {
                HealthStatus::Unhealthy
            },
            output: None,
            http_status: Some(response.status().as_u16()),
        }),
        Ok(Err(error)) if error.is_builder() => Err(ProbeError::Request(error.to_string())),
        Ok(Err(error)) => Ok(if error.is_timeout() {
            HealthStatus::Timeout.into()
        } else {
            HealthStatus::ConnectionRefused.into()
        }),
        Err(_) => Ok(HealthStatus::Timeout.into()),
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
        // Port 1 refuses at once: a port from `bind(0)`, once dropped, can be
        // handed to another process that answers (#1844, #3030).
        let port = crate::refused_address::refused_address().port();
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
    async fn an_exec_probe_needs_the_runtime_so_the_network_probe_refuses_it() {
        let result = probe(&exec_config(Duration::from_secs(2)), "127.0.0.1").await;
        assert!(
            matches!(result, Err(ProbeError::Unsupported("exec"))),
            "{result:?}"
        );
    }

    fn exec_config(timeout: Duration) -> HealthCheckConfig {
        HealthCheckConfig {
            kind: ProbeKind::Exec {
                command: vec!["pg_isready".to_string(), "-q".to_string()],
            },
            timeout,
            ..test_config(1)
        }
    }

    /// Probe the mock's `default/db` instance with `config`, through
    /// `slots`.
    async fn exec_probe(
        grill: &crate::grill::mock::MockGrill,
        config: &HealthCheckConfig,
        slots: &ExecSlots,
    ) -> Result<ProbeReport, ProbeError> {
        exec_probe_of(
            grill,
            config,
            slots,
            "default__db-0",
            Duration::from_secs(60),
        )
        .await
    }

    /// Probe `instance` with `config`, waiting at most `patience` for slots.
    async fn exec_probe_of(
        grill: &crate::grill::mock::MockGrill,
        config: &HealthCheckConfig,
        slots: &ExecSlots,
        instance: &str,
        patience: Duration,
    ) -> Result<ProbeReport, ProbeError> {
        let instance = InstanceId(instance.into());
        let target = ProbeTarget {
            grill,
            instance: &instance,
            host: "127.0.0.1",
            exec_slots: slots,
            slot_patience: patience,
        };
        probe_instance(config, &target).await
    }

    fn ran(exit_code: i32, output: &str) -> crate::grill::ExecOutput {
        crate::grill::ExecOutput {
            output: output.to_string(),
            exit_code,
            start_failure: None,
        }
    }

    #[tokio::test]
    async fn an_exec_probe_passes_on_exit_zero() {
        let grill = crate::grill::mock::MockGrill::new();
        grill.push_exec_result(ran(0, "accepting connections\n"));
        let slots = ExecSlots::new(1, 1);
        let report = exec_probe(&grill, &exec_config(Duration::from_secs(2)), &slots)
            .await
            .unwrap();
        assert_eq!(report.status, HealthStatus::Healthy);
        assert_eq!(
            report.output.as_deref(),
            Some("exited 0: accepting connections")
        );
    }

    #[tokio::test]
    async fn an_exec_probe_fails_on_a_non_zero_exit_and_keeps_what_it_said() {
        let grill = crate::grill::mock::MockGrill::new();
        grill.push_exec_result(ran(2, "no response\n"));
        let slots = ExecSlots::new(1, 1);
        let report = exec_probe(&grill, &exec_config(Duration::from_secs(2)), &slots)
            .await
            .unwrap();
        assert_eq!(report.status, HealthStatus::Unhealthy);
        assert_eq!(report.output.as_deref(), Some("exited 2: no response"));
    }

    /// A program the image doesn't have is the check's own failure: it
    /// counts against the app, like a non-zero exit, and says why.
    #[tokio::test]
    async fn an_exec_probe_whose_command_cannot_start_fails() {
        let grill = crate::grill::mock::MockGrill::new();
        grill.push_exec_result(crate::grill::ExecOutput {
            output: String::new(),
            exit_code: 127,
            start_failure: Some(crate::grill::StartFailure::from_errno(2)),
        });
        let slots = ExecSlots::new(1, 1);
        let report = exec_probe(&grill, &exec_config(Duration::from_secs(2)), &slots)
            .await
            .unwrap();
        assert_eq!(report.status, HealthStatus::Unhealthy);
        assert!(
            report
                .output
                .as_deref()
                .is_some_and(|text| text.starts_with("couldn't start: ")),
            "{report:?}"
        );
    }

    /// A command that hangs fails at its timeout, and the runtime's exec is
    /// dropped there: dropping it is what kills the command.
    #[tokio::test]
    async fn a_hanging_exec_probe_times_out_and_lets_go_of_the_command() {
        let grill = crate::grill::mock::MockGrill::new();
        grill.block_execs();
        let slots = ExecSlots::new(1, 1);
        let started = std::time::Instant::now();
        let report = exec_probe(&grill, &exec_config(Duration::from_millis(200)), &slots)
            .await
            .unwrap();
        assert_eq!(report.status, HealthStatus::Timeout);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            slots.node.available_permits(),
            1,
            "the slot wasn't given back"
        );
    }

    /// The runtime failing to run the command at all (no such instance, an
    /// owner that didn't answer) is a local error, never the app's failure.
    #[tokio::test]
    async fn an_exec_probe_the_runtime_cannot_run_is_a_local_error() {
        let grill = crate::grill::mock::MockGrill::new();
        let slots = ExecSlots::new(1, 1);
        let result = exec_probe(&grill, &exec_config(Duration::from_secs(2)), &slots).await;
        assert!(matches!(result, Err(ProbeError::Exec(_))), "{result:?}");
    }

    #[tokio::test]
    async fn an_exec_probes_output_is_cut_to_four_kibibytes() {
        let grill = crate::grill::mock::MockGrill::new();
        grill.push_exec_result(ran(1, &"é".repeat(5000)));
        let slots = ExecSlots::new(1, 1);
        let report = exec_probe(&grill, &exec_config(Duration::from_secs(2)), &slots)
            .await
            .unwrap();
        let output = report.output.unwrap();
        assert!(output.len() <= EXEC_OUTPUT_LIMIT, "{}", output.len());
        assert!(output.len() > EXEC_OUTPUT_LIMIT - 4);
    }

    /// A probe waiting for a slot isn't timing out: the wait doesn't count
    /// against the app, and its timeout starts once it has a slot.
    #[tokio::test]
    async fn an_exec_probe_waits_for_a_slot_without_failing() {
        let grill = crate::grill::mock::MockGrill::new();
        grill.push_exec_result(ran(0, ""));
        let slots = ExecSlots::new(1, 1);
        let held = slots.node.try_acquire().unwrap();
        let config = exec_config(Duration::from_millis(100));
        let probe = exec_probe(&grill, &config, &slots);
        tokio::pin!(probe);
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut probe)
                .await
                .is_err(),
            "the probe ran without a slot"
        );
        drop(held);
        let report = probe.await.unwrap();
        assert_eq!(report.status, HealthStatus::Healthy);
    }

    /// The node runs at most [`MAX_CONCURRENT_EXEC_PROBES`] exec probes at
    /// once, however many instances are due.
    #[tokio::test]
    async fn no_more_exec_probes_run_at_once_than_the_node_has_slots() {
        let grill = crate::grill::mock::MockGrill::new();
        grill.block_execs();
        let slots = std::sync::Arc::new(ExecSlots::new(
            MAX_CONCURRENT_EXEC_PROBES,
            MAX_EXEC_PROBES_PER_APP,
        ));
        let mut probes = Vec::new();
        for app in 0..40 {
            let grill = grill.clone();
            let slots = std::sync::Arc::clone(&slots);
            probes.push(tokio::spawn(async move {
                let instance = format!("default__db{app}-0");
                exec_probe_of(
                    &grill,
                    &exec_config(Duration::from_secs(30)),
                    &slots,
                    &instance,
                    Duration::from_secs(60),
                )
                .await
            }));
        }
        grill
            .wait_for_execs(MAX_CONCURRENT_EXEC_PROBES as u32)
            .await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let execs = grill
            .calls()
            .iter()
            .filter(|(operation, _)| operation == "exec")
            .count();
        assert_eq!(execs, MAX_CONCURRENT_EXEC_PROBES);
        for probe in probes {
            probe.abort();
        }
    }

    /// Review of #2958: one app can't take every slot on the node. Its own
    /// probes past its share wait, and another app's still run.
    #[tokio::test]
    async fn one_app_holds_at_most_its_share_of_the_exec_slots() {
        let grill = crate::grill::mock::MockGrill::new();
        grill.block_execs();
        let slots = std::sync::Arc::new(ExecSlots::new(4, 2));
        let mut probes = Vec::new();
        for (index, instance) in [
            "default__hog-0",
            "default__hog-1",
            "default__hog-2",
            "default__web-0",
        ]
        .into_iter()
        .enumerate()
        {
            let grill = grill.clone();
            let slots = std::sync::Arc::clone(&slots);
            probes.push(tokio::spawn(async move {
                let _ = index;
                exec_probe_of(
                    &grill,
                    &exec_config(Duration::from_secs(30)),
                    &slots,
                    instance,
                    Duration::from_secs(60),
                )
                .await
            }));
        }
        grill.wait_for_execs(3).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let probed: Vec<String> = grill
            .calls()
            .iter()
            .filter(|(operation, _)| operation == "exec")
            .map(|(_, id)| id.0.clone())
            .collect();
        assert_eq!(probed.len(), 3, "{probed:?}");
        assert_eq!(probed.iter().filter(|id| id.contains("hog")).count(), 2);
        assert!(probed.iter().any(|id| id == "default__web-0"), "{probed:?}");
        for probe in probes {
            probe.abort();
        }
    }

    /// Review of #2958: a probe that can't get a slot within its patience
    /// gives up as a local error, never the app's failure, so a stuck slot
    /// can't hold a probe (or a deploy's gate) for ever.
    #[tokio::test]
    async fn an_exec_probe_that_cannot_get_a_slot_in_time_is_a_local_error() {
        let grill = crate::grill::mock::MockGrill::new();
        let slots = ExecSlots::new(1, 1);
        let _held = slots.node.try_acquire().unwrap();
        let started = std::time::Instant::now();
        let result = exec_probe_of(
            &grill,
            &exec_config(Duration::from_secs(5)),
            &slots,
            "default__db-0",
            Duration::from_millis(200),
        )
        .await;
        assert!(matches!(result, Err(ProbeError::Exec(_))), "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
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
        // The answer is named by its number, never by the phrase the app
        // wrote beside it (#3375).
        let report = probe_network(&test_config(port), "127.0.0.1")
            .await
            .unwrap();
        assert_eq!(report.status, HealthStatus::Unhealthy);
        assert_eq!(report.failure().as_deref(), Some("302"));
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
