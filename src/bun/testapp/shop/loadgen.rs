//! `loadgen`: open-loop traffic on a compressed day.
//!
//! Requests go out at the scheduled rate whether or not earlier ones have
//! answered, as real users behave. A closed-loop generator (send, wait,
//! send) slows down when the service does, and so hides the very knee the
//! shop is built to show.
//!
//! Each instance is capped at `MAX_RPS`, and `MAX_RPS` itself can't go above
//! [`MAX_RPS_CEILING`]. That ceiling is what makes a namespace quota on
//! loadgen's replicas a quota on traffic: staging's two instances can't send
//! production's peak, however they're configured.
//!
//! loadgen logs two kinds of line:
//!
//! - every second, a record the runner reads to recompute rates, error rates
//!   and percentiles over any window:
//!   `loadgen: 1s at=1765256401 target=200 sent=200 ok=198 err=2 err_503=1
//!   err_timeout=1 err_connect=0 lat_us=31000:12,32000:40,…`. `at` is the
//!   Unix second the record closes; `sent` counts requests started in that
//!   second; `ok`, `err` and `lat_us` count requests that finished in it,
//!   with their latencies by bucket (see [`super::stats::Window::encode`]);
//! - every `SUMMARY_INTERVAL_S`, the line a person reads:
//!   `loadgen: 10s: target 200 rps, sent 2000, ok 1963, err 37, p50 33 ms,
//!   p99 2210 ms`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

use super::schedule::Schedule;
use super::stats::{LatencyHistogram, Window, format_ms, render_gauge};
use super::{ConfigError, Env};

/// The most requests per second one loadgen instance will send.
pub const MAX_RPS_CEILING: f64 = 60.0;

/// The schedule when `SCHEDULE` is unset: staging's steady 30 rps.
pub const DEFAULT_SCHEDULE: &str = "30rps";

/// How `loadgen` behaves, from its environment.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadgenConfig {
    /// Where web listens (`TARGET`, `host:port`).
    pub target: String,
    /// The path it requests (`TARGET_PATH`).
    pub path: String,
    /// The rate over time (`SCHEDULE`).
    pub schedule: Schedule,
    /// This instance's cap (`MAX_RPS`, at most [`MAX_RPS_CEILING`]).
    pub max_rps: f64,
    /// How long a request may take before it counts as an error
    /// (`TIMEOUT_MS`).
    pub timeout: Duration,
}

impl LoadgenConfig {
    /// Read the configuration from `env`.
    pub fn from_env(env: &Env) -> Result<Self, ConfigError> {
        let max_rps: f64 = env.number("MAX_RPS", MAX_RPS_CEILING)?;
        if !max_rps.is_finite() || max_rps < 0.0 {
            return Err(ConfigError::Invalid {
                name: "MAX_RPS".to_string(),
                value: max_rps.to_string(),
                expected: "non-negative rate",
            });
        }
        if max_rps > MAX_RPS_CEILING {
            return Err(ConfigError::AboveCeiling {
                name: "MAX_RPS".to_string(),
                value: max_rps,
                ceiling: MAX_RPS_CEILING,
            });
        }
        Ok(Self {
            target: env.text("TARGET", "web:8080"),
            path: env.text("TARGET_PATH", "/checkout"),
            schedule: Schedule::parse(&env.text("SCHEDULE", DEFAULT_SCHEDULE))
                .map_err(ConfigError::Schedule)?,
            max_rps,
            timeout: env.millis("TIMEOUT_MS", 5000.0)?,
        })
    }
}

/// How one request ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// An HTTP answer, by status code.
    Status(u16),
    /// No answer within `TIMEOUT_MS`.
    Timeout,
    /// Couldn't connect, or the connection broke.
    ConnectError,
}

/// Counters loadgen keeps, by window and since start.
#[derive(Debug, Default)]
struct Counters {
    sent: AtomicU64,
    ok: AtomicU64,
    status_503: AtomicU64,
    other_status: AtomicU64,
    timeout: AtomicU64,
    connect: AtomicU64,
}

impl Counters {
    fn record(&self, outcome: Outcome) {
        let counter = match outcome {
            Outcome::Status(code) if (200..300).contains(&code) => &self.ok,
            Outcome::Status(503) => &self.status_503,
            Outcome::Status(_) => &self.other_status,
            Outcome::Timeout => &self.timeout,
            Outcome::ConnectError => &self.connect,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// Empty the counters and return their values.
    fn take(&self) -> Taken {
        Taken {
            sent: self.sent.swap(0, Ordering::Relaxed),
            ok: self.ok.swap(0, Ordering::Relaxed),
            status_503: self.status_503.swap(0, Ordering::Relaxed),
            other_status: self.other_status.swap(0, Ordering::Relaxed),
            timeout: self.timeout.swap(0, Ordering::Relaxed),
            connect: self.connect.swap(0, Ordering::Relaxed),
        }
    }
}

/// One window's counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Taken {
    pub sent: u64,
    pub ok: u64,
    pub status_503: u64,
    pub other_status: u64,
    pub timeout: u64,
    pub connect: u64,
}

impl Taken {
    /// Requests that finished without a 2xx.
    pub fn errors(&self) -> u64 {
        self.status_503 + self.other_status + self.timeout + self.connect
    }

    fn add(&mut self, other: Taken) {
        self.sent += other.sent;
        self.ok += other.ok;
        self.status_503 += other.status_503;
        self.other_status += other.other_status;
        self.timeout += other.timeout;
        self.connect += other.connect;
    }
}

/// A running loadgen.
pub struct Loadgen {
    config: LoadgenConfig,
    started: Instant,
    /// Since the last one-second record.
    window: Counters,
    /// Since start, for `/metrics`.
    total: Counters,
    latency: LatencyHistogram,
    /// The current target in millirequests per second, for the gauge.
    target_millirps: AtomicU64,
}

impl Loadgen {
    /// A loadgen with `config`, its schedule's clock starting now.
    pub fn new(config: LoadgenConfig) -> Arc<Self> {
        Arc::new(Self {
            config,
            started: Instant::now(),
            window: Counters::default(),
            total: Counters::default(),
            latency: LatencyHistogram::default(),
            target_millirps: AtomicU64::new(0),
        })
    }

    /// The rate it aims for `elapsed` after starting, cap applied.
    pub fn target_at(&self, elapsed: Duration) -> f64 {
        self.config
            .schedule
            .rate_at(elapsed)
            .min(self.config.max_rps)
    }

    fn target_now(&self) -> f64 {
        self.target_millirps.load(Ordering::Relaxed) as f64 / 1000.0
    }

    /// Send requests on schedule until `shutdown` is cancelled.
    ///
    /// Pacing by credit: each wake-up adds `rate × time since the last` to
    /// a credit and sends one request per whole unit of it, so the average
    /// rate follows the schedule even as it ramps. Credit is capped at a
    /// second's worth: after a stall (a paused process, a starved host)
    /// loadgen carries on at the scheduled rate rather than firing the
    /// backlog at once, and the stall shows as a short `sent` in that
    /// second's record.
    pub async fn run(self: Arc<Self>, shutdown: CancellationToken) {
        let mut credit = 0.0f64;
        let mut last = Instant::now();
        loop {
            let now = Instant::now();
            let rate = self.target_at(now - self.started);
            self.target_millirps
                .store((rate * 1000.0).round() as u64, Ordering::Relaxed);
            credit = (credit + rate * (now - last).as_secs_f64()).min(rate.max(1.0));
            last = now;
            while credit >= 1.0 {
                credit -= 1.0;
                self.window.sent.fetch_add(1, Ordering::Relaxed);
                self.total.sent.fetch_add(1, Ordering::Relaxed);
                let generator = Arc::clone(&self);
                tokio::spawn(async move { generator.request().await });
            }
            let wait = if rate > 0.0 {
                ((1.0 - credit) / rate).clamp(0.001, 0.05)
            } else {
                0.05
            };
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs_f64(wait)) => {}
            }
        }
    }

    async fn request(&self) {
        let started = Instant::now();
        let outcome = match tokio::time::timeout(self.config.timeout, self.exchange()).await {
            Ok(outcome) => outcome,
            Err(_) => Outcome::Timeout,
        };
        self.latency.observe(started.elapsed());
        self.window.record(outcome);
        self.total.record(outcome);
    }

    /// One request on a fresh connection, so each one is balanced across
    /// web's replicas on its own, as browsers' connections are.
    async fn exchange(&self) -> Outcome {
        let Ok(mut stream) = TcpStream::connect(&self.config.target).await else {
            return Outcome::ConnectError;
        };
        let _ = stream.set_nodelay(true);
        let request = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            self.config.path, self.config.target
        );
        if stream.write_all(request.as_bytes()).await.is_err() {
            return Outcome::ConnectError;
        }
        let mut response = Vec::with_capacity(256);
        if stream.read_to_end(&mut response).await.is_err() && response.is_empty() {
            return Outcome::ConnectError;
        }
        parse_status(&response).map_or(Outcome::ConnectError, Outcome::Status)
    }

    /// Write the one-second records, and every `interval` the summary,
    /// until `shutdown` is cancelled.
    pub async fn report(self: Arc<Self>, interval: Duration, shutdown: CancellationToken) {
        let per_summary = interval.as_secs().max(1);
        let mut summary_counts = Taken::default();
        let mut summary_latency = Window::empty();
        let mut ticks = tokio::time::interval(Duration::from_secs(1));
        ticks.tick().await;
        for second in 1u64.. {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = ticks.tick() => {}
            }
            let counts = self.window.take();
            let latency = self.latency.take_window();
            crate::diag_stdout!("{}", self.record_line(unix_seconds(), counts, &latency));
            summary_counts.add(counts);
            summary_latency.merge(&latency);
            if second % per_summary == 0 {
                crate::diag_stdout!(
                    "{}",
                    summary_line(
                        per_summary,
                        self.target_now(),
                        summary_counts,
                        &summary_latency
                    )
                );
                summary_counts = Taken::default();
                summary_latency = Window::empty();
            }
        }
    }

    /// The one-second record for `counts` and `latency`, closing at `at`.
    pub fn record_line(&self, at: u64, counts: Taken, latency: &Window) -> String {
        format!(
            "loadgen: 1s at={at} target={} sent={} ok={} err={} err_503={} err_other={} err_timeout={} err_connect={} lat_us={}",
            format_rate(self.target_now()),
            counts.sent,
            counts.ok,
            counts.errors(),
            counts.status_503,
            counts.other_status,
            counts.timeout,
            counts.connect,
            latency.encode(),
        )
    }

    /// Whether every request sent so far has finished.
    pub fn all_finished(&self) -> bool {
        let total = &self.total;
        let finished = [
            &total.ok,
            &total.status_503,
            &total.other_status,
            &total.timeout,
            &total.connect,
        ]
        .iter()
        .map(|counter| counter.load(Ordering::Relaxed))
        .sum::<u64>();
        finished >= total.sent.load(Ordering::Relaxed)
    }

    /// Empty the latency window and return what it held, for a caller that
    /// reads loadgen directly rather than through its log.
    pub fn take_latency_window(&self) -> Window {
        self.latency.take_window()
    }

    /// The Prometheus text for `/metrics`.
    pub fn render_metrics(&self) -> String {
        let total = &self.total;
        let mut body = String::from(
            "# HELP loadgen_requests_total Requests finished, by outcome.\n# TYPE loadgen_requests_total counter\n",
        );
        for (code, counter) in [
            ("200", &total.ok),
            ("503", &total.status_503),
            ("other", &total.other_status),
            ("timeout", &total.timeout),
            ("connect_error", &total.connect),
        ] {
            body.push_str(&format!(
                "loadgen_requests_total{{code=\"{code}\"}} {}\n",
                counter.load(Ordering::Relaxed)
            ));
        }
        body.push_str(&format!(
            "# HELP loadgen_requests_sent_total Requests started.\n# TYPE loadgen_requests_sent_total counter\nloadgen_requests_sent_total {}\n",
            total.sent.load(Ordering::Relaxed)
        ));
        body.push_str(&self.latency.render(
            "loadgen_latency_seconds",
            "Time from sending a request to its answer or timeout.",
        ));
        body.push_str(&render_gauge(
            "loadgen_target_rps",
            "The rate the schedule asks for now, cap applied.",
            format_rate(self.target_now()),
        ));
        body
    }
}

/// The person's summary line over `seconds`.
pub fn summary_line(seconds: u64, target: f64, counts: Taken, latency: &Window) -> String {
    format!(
        "loadgen: {seconds}s: target {} rps, sent {}, ok {}, err {}, p50 {} ms, p99 {} ms",
        format_rate(target),
        counts.sent,
        counts.ok,
        counts.errors(),
        format_ms(latency.quantile(0.5)),
        format_ms(latency.quantile(0.99)),
    )
}

/// A rate without a needless fraction: `200`, `30.5`.
fn format_rate(rate: f64) -> String {
    if (rate - rate.round()).abs() < 0.05 {
        format!("{}", rate.round() as u64)
    } else {
        format!("{rate:.1}")
    }
}

/// The status code of an HTTP response, if it starts like one.
pub fn parse_status(response: &[u8]) -> Option<u16> {
    let head = std::str::from_utf8(response.get(..response.len().min(64))?).ok()?;
    let mut parts = head.split_whitespace();
    parts.next().filter(|v| v.starts_with("HTTP/"))?;
    parts.next()?.parse().ok()
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::net::TcpListener;

    #[test]
    fn max_rps_cant_go_past_the_ceiling() {
        let error = LoadgenConfig::from_env(&Env::from_pairs(&[("MAX_RPS", "200")])).unwrap_err();
        assert_eq!(error.to_string(), "MAX_RPS=200 is above the ceiling of 60");
        let config = LoadgenConfig::from_env(&Env::from_pairs(&[("MAX_RPS", "50")])).unwrap();
        assert_eq!(config.max_rps, 50.0);
        // The default is the ceiling.
        let config = LoadgenConfig::from_env(&Env::from_pairs(&[])).unwrap();
        assert_eq!(config.max_rps, MAX_RPS_CEILING);
        assert_eq!(config.schedule, Schedule::constant(30.0));
    }

    #[test]
    fn the_cap_applies_to_the_schedule() {
        let config = LoadgenConfig::from_env(&Env::from_pairs(&[
            ("SCHEDULE", "10rps; at 5s 100rps"),
            ("MAX_RPS", "40"),
        ]))
        .unwrap();
        let generator = Loadgen::new(config);
        assert_eq!(generator.target_at(Duration::from_secs(1)), 10.0);
        assert_eq!(generator.target_at(Duration::from_secs(6)), 40.0);
    }

    #[test]
    fn statuses_parse_from_the_response_line() {
        assert_eq!(
            parse_status(b"HTTP/1.1 503 Service Unavailable\r\n"),
            Some(503)
        );
        assert_eq!(parse_status(b"HTTP/1.1 200 OK\r\n\r\nok"), Some(200));
        assert_eq!(parse_status(b"garbage"), None);
        assert_eq!(parse_status(b""), None);
    }

    #[test]
    fn the_record_and_the_summary_carry_what_the_runner_and_a_person_read() {
        let generator = Loadgen::new(LoadgenConfig::from_env(&Env::from_pairs(&[])).unwrap());
        generator.target_millirps.store(200_000, Ordering::Relaxed);
        let histogram = LatencyHistogram::default();
        histogram.observe(Duration::from_micros(31_400));
        histogram.observe(Duration::from_micros(2_140_000));
        let window = histogram.take_window();
        let counts = Taken {
            sent: 2,
            ok: 1,
            status_503: 1,
            ..Taken::default()
        };
        assert_eq!(
            generator.record_line(1_765_256_401, counts, &window),
            "loadgen: 1s at=1765256401 target=200 sent=2 ok=1 err=1 err_503=1 err_other=0 \
             err_timeout=0 err_connect=0 lat_us=31000:1,2100000:1"
        );
        assert_eq!(
            summary_line(10, 200.0, counts, &window),
            "loadgen: 10s: target 200 rps, sent 2, ok 1, err 1, p50 32 ms, p99 2150 ms"
        );
    }

    /// Open loop at a fixed rate: a server that answers counts what it got.
    /// 40 rps for 1.5 s is 60 requests; scheduling on a busy host may lose a
    /// few, never add any.
    #[tokio::test]
    async fn loadgen_sends_at_the_scheduled_rate() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let served = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&served);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let _ = crate::bun::testapp::shop::read_head(&mut socket).await;
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                });
            }
        });
        let config = LoadgenConfig::from_env(&Env::from_pairs(&[
            ("TARGET", &address),
            ("SCHEDULE", "40rps"),
        ]))
        .unwrap();
        let generator = Loadgen::new(config);
        let shutdown = CancellationToken::new();
        let running = tokio::spawn(Arc::clone(&generator).run(shutdown.clone()));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        shutdown.cancel();
        running.await.unwrap();
        let sent = generator.total.sent.load(Ordering::Relaxed);
        assert!((54..=61).contains(&sent), "sent {sent}, wanted about 60");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(generator.total.ok.load(Ordering::Relaxed), sent);
        assert_eq!(served.load(Ordering::Relaxed) as u64, sent);
    }

    #[tokio::test]
    async fn a_target_that_isnt_listening_counts_as_a_connect_error() {
        // Port 1 refuses at once: a port from `bind(0)`, once dropped, can be
        // handed to another process that answers (#1844, #3030).
        let address = crate::refused_address::refused_address().to_string();
        let config = LoadgenConfig::from_env(&Env::from_pairs(&[("TARGET", &address)])).unwrap();
        let generator = Loadgen::new(config);
        generator.request().await;
        assert_eq!(generator.window.take().connect, 1);
    }
}
