//! `gym-shop`: a two-tier shop that gets slow under load, for the agent
//! benchmark's "slow under load" scenarios (#1679, Design 2).
//!
//! Three more modes of the test app, configured by environment variables so
//! the same image runs unchanged on Reliaburger and on Kubernetes:
//!
//! - `shop-db` ([`db`]): a Postgres-shaped query service with a connection
//!   limit, an active-query limit with a queue behind it, and a real CPU
//!   cost per query.
//! - `shop-web` ([`web`]): HTTP `GET /checkout`, which makes a few queries
//!   through a pool of persistent connections to `db`, then spends some CPU
//!   rendering.
//! - `loadgen` ([`loadgen`]): an open-loop traffic generator that follows a
//!   compressed day (`SCHEDULE`, see [`schedule`]).
//!
//! Every mode serves Prometheus text on `/metrics` and logs a summary line
//! every `SUMMARY_INTERVAL_S` seconds (10 by default). Nothing is logged per
//! request, so a peak doesn't rotate the logs away.
//!
//! Past a traffic level that only the peak reaches, one resource saturates
//! (web's pool, web's CPU limit or db's active slots, depending on the
//! numbers), and p99 jumps from tens of milliseconds to seconds. Where that
//! knee sits is set by the environment, and calibrated in the labs.

pub mod cpu;
pub mod db;
pub mod loadgen;
pub mod schedule;
pub mod stats;
pub mod web;

use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

/// Which part of the shop this process is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Web,
    Db,
    Loadgen,
}

impl Role {
    /// The role a `--mode` names, or `None` for a plain test-app mode.
    pub fn from_mode(mode: &str) -> Option<Self> {
        match mode {
            "shop-web" => Some(Self::Web),
            "shop-db" => Some(Self::Db),
            "loadgen" => Some(Self::Loadgen),
            _ => None,
        }
    }
}

/// A setting in the environment that can't be used.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ConfigError {
    #[error("{name}={value:?} isn't a valid {expected}")]
    Invalid {
        name: String,
        value: String,
        expected: &'static str,
    },
    #[error("{name}={value} is above the ceiling of {ceiling}")]
    AboveCeiling {
        name: String,
        value: f64,
        ceiling: f64,
    },
    #[error("SCHEDULE: {0}")]
    Schedule(schedule::ScheduleError),
}

/// Why a shop mode stopped.
#[derive(Debug, thiserror::Error)]
pub enum ShopError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("failed to listen on port {port}: {reason}")]
    Bind { port: u16, reason: String },
}

/// The environment a shop mode reads its settings from.
///
/// A copy, not the live process environment, so tests can hand one in.
#[derive(Debug, Clone, Default)]
pub struct Env {
    values: BTreeMap<String, String>,
}

impl Env {
    /// The process's environment.
    pub fn from_process() -> Self {
        Self {
            values: std::env::vars().collect(),
        }
    }

    /// An environment of exactly these pairs.
    pub fn from_pairs(pairs: &[(&str, &str)]) -> Self {
        Self {
            values: pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    /// A text setting, or `default` when unset.
    pub fn text(&self, name: &str, default: &str) -> String {
        self.values
            .get(name)
            .cloned()
            .unwrap_or_else(|| default.to_string())
    }

    /// A number, or `default` when unset or empty.
    pub fn number<T: FromStr>(&self, name: &str, default: T) -> Result<T, ConfigError> {
        match self.values.get(name).map(|v| v.trim()) {
            None | Some("") => Ok(default),
            Some(value) => value.parse().map_err(|_| ConfigError::Invalid {
                name: name.to_string(),
                value: value.to_string(),
                expected: "number",
            }),
        }
    }

    /// A non-negative number of milliseconds, fractions allowed.
    pub fn millis(&self, name: &str, default: f64) -> Result<Duration, ConfigError> {
        let value: f64 = self.number(name, default)?;
        if !value.is_finite() || value < 0.0 {
            return Err(ConfigError::Invalid {
                name: name.to_string(),
                value: value.to_string(),
                expected: "non-negative number of milliseconds",
            });
        }
        Ok(Duration::from_secs_f64(value / 1000.0))
    }

    /// A whole number of seconds; 0 is allowed where a caller treats it as
    /// "off".
    pub fn seconds(&self, name: &str, default: u64) -> Result<Duration, ConfigError> {
        Ok(Duration::from_secs(self.number(name, default)?))
    }
}

/// The path from an HTTP request's head, or `None` if it isn't one.
pub fn request_path(head: &str) -> Option<&str> {
    let mut parts = head.lines().next()?.split_whitespace();
    let _method = parts.next()?;
    parts.next()
}

/// Read an HTTP request head (up to the blank line, at most 8 KiB).
pub async fn read_head(socket: &mut TcpStream) -> std::io::Result<String> {
    let mut head = Vec::with_capacity(512);
    let mut buffer = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 8192 {
        let n = socket.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        head.extend_from_slice(&buffer[..n]);
    }
    Ok(String::from_utf8_lossy(&head).into_owned())
}

/// A short plain-text response that closes the connection.
pub fn text_response(code: u16, reason: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// Serve `/metrics` (from `render`) and `/healthz` on `listener`, for the
/// modes whose main port isn't HTTP (db) or isn't a server (loadgen).
pub async fn serve_metrics<F>(listener: TcpListener, render: F, shutdown: CancellationToken)
where
    F: Fn() -> String + Send + Sync + 'static,
{
    let render = Arc::new(render);
    loop {
        let mut socket = tokio::select! {
            _ = shutdown.cancelled() => return,
            accepted = listener.accept() => match accepted {
                Ok((socket, _)) => socket,
                Err(_) => continue,
            },
        };
        let render = Arc::clone(&render);
        tokio::spawn(async move {
            let Ok(head) = read_head(&mut socket).await else {
                return;
            };
            let response = match request_path(&head) {
                Some("/metrics") => stats::metrics_response(&render()),
                Some("/healthz") | Some("/") => text_response(200, "OK", "ok"),
                _ => text_response(404, "Not Found", "not found"),
            };
            let _ = socket.write_all(response.as_bytes()).await;
        });
    }
}

async fn bind(port: u16) -> Result<TcpListener, ShopError> {
    TcpListener::bind(("0.0.0.0", port))
        .await
        .map_err(|error| ShopError::Bind {
            port,
            reason: error.to_string(),
        })
}

/// Run `role` on `port` with settings from `env` until `shutdown` is
/// cancelled. Configuration errors come back before anything listens.
pub async fn run(
    role: Role,
    port: u16,
    env: &Env,
    shutdown: CancellationToken,
) -> Result<(), ShopError> {
    let interval = env
        .seconds("SUMMARY_INTERVAL_S", 10)?
        .max(Duration::from_secs(1));
    match role {
        Role::Db => {
            let config = db::DbConfig::from_env(env)?;
            let metrics_port: u16 = env.number("METRICS_PORT", 9187)?;
            let listener = bind(port).await?;
            let metrics = bind(metrics_port).await?;
            crate::diag_stdout!(
                "db: listening on 0.0.0.0:{port}, metrics on {metrics_port}; MAX_CONNECTIONS={} MAX_ACTIVE={} QUERY_CPU_MS={} QUERY_WAIT_MS={}",
                config.max_connections,
                config.max_active,
                config.query_cpu.as_secs_f64() * 1000.0,
                config.query_wait.as_secs_f64() * 1000.0,
            );
            let server = db::Db::new(config);
            let for_metrics = Arc::clone(&server);
            tokio::spawn(serve_metrics(
                metrics,
                move || for_metrics.render_metrics(),
                shutdown.clone(),
            ));
            let for_summary = Arc::clone(&server);
            let mut queries_before = 0;
            spawn_summaries(interval, shutdown.clone(), move || {
                vec![for_summary.summary(interval, &mut queries_before)]
            });
            server.serve(listener, shutdown).await;
        }
        Role::Web => {
            let config = web::WebConfig::from_env(env)?;
            let listener = bind(port).await?;
            crate::diag_stdout!(
                "web: listening on 0.0.0.0:{port}; DB_ADDRESS={} POOL_SIZE={} POOL_TIMEOUT_MS={} QUERIES_PER_REQUEST={} RENDER_CPU_MS={}",
                config.db_address,
                config.pool_size,
                config.pool_timeout.as_millis(),
                config.queries_per_request,
                config.render_cpu.as_secs_f64() * 1000.0,
            );
            let cache_warning = config.cache_warning_every;
            let server = web::Web::new(config);
            let for_summary = Arc::clone(&server);
            spawn_summaries(interval, shutdown.clone(), move || {
                for_summary.summary(interval)
            });
            // The whole pool open from the start, as HikariCP keeps it.
            tokio::spawn(Arc::clone(&server).keep_pool_full(shutdown.clone()));
            if !cache_warning.is_zero() {
                tokio::spawn(web::warn_about_the_cache(cache_warning, shutdown.clone()));
            }
            server.serve(listener, shutdown).await;
        }
        Role::Loadgen => {
            let config = loadgen::LoadgenConfig::from_env(env)?;
            let listener = bind(port).await?;
            crate::diag_stdout!(
                "loadgen: metrics on 0.0.0.0:{port}; TARGET={}{} MAX_RPS={} TIMEOUT_MS={} SCHEDULE={:?}",
                config.target,
                config.path,
                config.max_rps,
                config.timeout.as_millis(),
                env.text("SCHEDULE", loadgen::DEFAULT_SCHEDULE),
            );
            let generator = loadgen::Loadgen::new(config);
            let for_metrics = Arc::clone(&generator);
            tokio::spawn(serve_metrics(
                listener,
                move || for_metrics.render_metrics(),
                shutdown.clone(),
            ));
            tokio::spawn(Arc::clone(&generator).report(interval, shutdown.clone()));
            generator.run(shutdown).await;
        }
    }
    Ok(())
}

/// Print `lines()` every `interval` until `shutdown`.
fn spawn_summaries<F>(interval: Duration, shutdown: CancellationToken, mut lines: F)
where
    F: FnMut() -> Vec<String> + Send + 'static,
{
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(interval);
        ticks.tick().await;
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = ticks.tick() => {
                    for line in lines() {
                        crate::diag_stdout!("{line}");
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shop_modes_are_recognised_and_others_left_alone() {
        assert_eq!(Role::from_mode("shop-web"), Some(Role::Web));
        assert_eq!(Role::from_mode("shop-db"), Some(Role::Db));
        assert_eq!(Role::from_mode("loadgen"), Some(Role::Loadgen));
        assert_eq!(Role::from_mode("healthy"), None);
    }

    #[test]
    fn settings_parse_or_name_the_bad_variable() {
        let env = Env::from_pairs(&[("POOL_SIZE", "7"), ("QUERY_CPU_MS", "0.5"), ("BAD", "x")]);
        assert_eq!(env.number::<usize>("POOL_SIZE", 5), Ok(7));
        assert_eq!(env.number::<usize>("UNSET", 5), Ok(5));
        assert_eq!(
            env.millis("QUERY_CPU_MS", 1.0),
            Ok(Duration::from_micros(500))
        );
        let error = env.number::<usize>("BAD", 1).unwrap_err();
        assert_eq!(error.to_string(), "BAD=\"x\" isn't a valid number");
        let negative = Env::from_pairs(&[("QUERY_WAIT_MS", "-1")]);
        assert!(negative.millis("QUERY_WAIT_MS", 1.0).is_err());
    }

    /// The knee, at small scale: db, web and loadgen wired together over
    /// real sockets. One pool connection and two 10 ms queries a checkout
    /// carry about 50 checkouts a second. At 20 rps p99 is about the
    /// queries' own 20 ms; at 60 rps the pool's queue grows every second,
    /// and p99 goes to hundreds of milliseconds. Same app, same numbers,
    /// three times the traffic: that's the shape the labs calibrate. The
    /// checks compare the two loads within one run, never with a fixed
    /// ceiling, so a slow host slows both sides of each comparison.
    #[tokio::test]
    async fn past_the_pools_capacity_p99_rises_sharply() {
        let shutdown = CancellationToken::new();
        let db_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let db_address = db_listener.local_addr().unwrap().to_string();
        let db = db::Db::new(
            db::DbConfig::from_env(&Env::from_pairs(&[
                ("QUERY_CPU_MS", "0"),
                ("QUERY_WAIT_MS", "10"),
            ]))
            .unwrap(),
        );
        tokio::spawn(Arc::clone(&db).serve(db_listener, shutdown.clone()));
        let web_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let web_address = web_listener.local_addr().unwrap().to_string();
        let web = web::Web::new(
            web::WebConfig::from_env(&Env::from_pairs(&[
                ("DB_ADDRESS", &db_address),
                ("POOL_SIZE", "1"),
                ("POOL_TIMEOUT_MS", "10000"),
                ("QUERIES_PER_REQUEST", "2"),
                ("RENDER_CPU_MS", "0"),
            ]))
            .unwrap(),
        );
        tokio::spawn(Arc::clone(&web).serve(web_listener, shutdown.clone()));

        let below = run_loadgen(&web_address, "20rps", Duration::from_secs(3)).await;
        let past = run_loadgen(&web_address, "60rps", Duration::from_secs(3)).await;
        let (below_p50, past_p50) = (below.quantile(0.5).unwrap(), past.quantile(0.5).unwrap());
        let (below_p99, past_p99) = (below.quantile(0.99).unwrap(), past.quantile(0.99).unwrap());
        let service = db.stats().service.take_window().quantile(0.99).unwrap();
        crate::diag!(
            "knee: 20 rps p50 {} p99 {} ms over {} requests; 60 rps p50 {} p99 {} ms over {} requests; db p99 {} ms",
            stats::format_ms(Some(below_p50)),
            stats::format_ms(Some(below_p99)),
            below.count(),
            stats::format_ms(Some(past_p50)),
            stats::format_ms(Some(past_p99)),
            past.count(),
            stats::format_ms(Some(service)),
        );
        // Every bound compares numbers from this one run, or is a floor
        // that a slow host only raises. The p99 of 60 requests is the
        // slowest of them, so a single scheduler stall sets the p99 below
        // the knee: under coverage on a loaded CI runner it read 125 ms
        // (docs/flakes.md). A fixed ceiling on it measured the runner.
        assert!(past_p99 > Duration::from_millis(250), "{past_p99:?}");
        assert!(past_p99 > below_p99 * 5, "{below_p99:?} -> {past_p99:?}");
        // A queue, not a slow tail: past the knee the median request waits
        // longer than the slowest one below it, and five times the median
        // below it.
        assert!(past_p50 > below_p99, "{below_p99:?} -> median {past_p50:?}");
        assert!(past_p50 > below_p50 * 5, "{below_p50:?} -> {past_p50:?}");
        // db wasn't the bottleneck: its own service time stayed a small part
        // of what web's callers waited.
        assert!(service * 5 < past_p99, "{service:?} against {past_p99:?}");
        shutdown.cancel();
    }

    /// Run a loadgen at `schedule` for `how_long`, wait for its requests to
    /// finish, and return their latencies.
    async fn run_loadgen(target: &str, schedule: &str, how_long: Duration) -> stats::Window {
        let generator = loadgen::Loadgen::new(
            loadgen::LoadgenConfig::from_env(&Env::from_pairs(&[
                ("TARGET", target),
                ("SCHEDULE", schedule),
                ("TIMEOUT_MS", "20000"),
            ]))
            .unwrap(),
        );
        let stop = CancellationToken::new();
        let running = tokio::spawn(Arc::clone(&generator).run(stop.clone()));
        tokio::time::sleep(how_long).await;
        stop.cancel();
        running.await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !generator.all_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "requests never finished"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        generator.take_latency_window()
    }

    #[test]
    fn request_paths_come_from_the_first_line() {
        assert_eq!(
            request_path("GET /checkout HTTP/1.1\r\nHost: web\r\n\r\n"),
            Some("/checkout")
        );
        assert_eq!(request_path(""), None);
    }
}
