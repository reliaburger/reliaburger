//! `shop-db`: a Postgres-shaped query service.
//!
//! The wire protocol is one line each way, so a test (or a person with `nc`)
//! can speak it:
//!
//! - on connect the server says `READY` or, past `MAX_CONNECTIONS`,
//!   `ERR too many connections` and closes, as Postgres refuses a client
//!   beyond `max_connections`;
//! - the client sends `Q` and the server answers `OK` once the query has run.
//!
//! A query first waits for one of `MAX_ACTIVE` slots (a FIFO queue, like a
//! connection pooler's or a database's admission limit), then spends
//! `QUERY_CPU_MS` of real CPU and `QUERY_WAIT_MS` of simulated I/O holding
//! the slot. Queue time and service time are measured apart, which is how an
//! engineer tells "the database is slow" from "the database is full".

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::stats::{LatencyHistogram, PeakGauge, format_ms, render_gauge};
use super::{ConfigError, Env, cpu};

/// The greeting a client reads before its first query.
pub const READY: &str = "READY";
/// The greeting past `MAX_CONNECTIONS`.
pub const TOO_MANY: &str = "ERR too many connections";

/// How `shop-db` behaves, from its environment.
#[derive(Debug, Clone, PartialEq)]
pub struct DbConfig {
    /// Connections it accepts at once (`MAX_CONNECTIONS`).
    pub max_connections: u64,
    /// Queries it runs at once (`MAX_ACTIVE`); the rest queue.
    pub max_active: usize,
    /// Real CPU each query costs (`QUERY_CPU_MS`, fractions allowed).
    pub query_cpu: Duration,
    /// Simulated I/O each query waits, holding its slot (`QUERY_WAIT_MS`).
    pub query_wait: Duration,
}

impl DbConfig {
    /// Read the configuration from `env`, with the design's V1 defaults.
    pub fn from_env(env: &Env) -> Result<Self, ConfigError> {
        Ok(Self {
            max_connections: env.number("MAX_CONNECTIONS", 24)?,
            max_active: env.number("MAX_ACTIVE", 20)?,
            query_cpu: env.millis("QUERY_CPU_MS", 1.0)?,
            query_wait: env.millis("QUERY_WAIT_MS", 19.0)?,
        })
    }
}

/// What the db measures, for `/metrics` and the summary line.
#[derive(Debug, Default)]
pub struct DbStats {
    pub queries: AtomicU64,
    pub refused: AtomicU64,
    pub active: PeakGauge,
    pub queued: PeakGauge,
    pub connections: PeakGauge,
    pub service: LatencyHistogram,
    pub queue_wait: LatencyHistogram,
}

/// A running `shop-db`.
pub struct Db {
    config: DbConfig,
    stats: Arc<DbStats>,
    slots: Arc<Semaphore>,
}

impl Db {
    /// A db with `config`, not yet listening.
    pub fn new(config: DbConfig) -> Arc<Self> {
        let slots = Arc::new(Semaphore::new(config.max_active.max(1)));
        Arc::new(Self {
            config,
            stats: Arc::new(DbStats::default()),
            slots,
        })
    }

    /// What it has measured.
    pub fn stats(&self) -> &DbStats {
        &self.stats
    }

    /// Serve queries on `listener` until `shutdown` is cancelled.
    pub async fn serve(self: Arc<Self>, listener: TcpListener, shutdown: CancellationToken) {
        loop {
            let socket = tokio::select! {
                _ = shutdown.cancelled() => return,
                accepted = listener.accept() => match accepted {
                    Ok((socket, _)) => socket,
                    Err(_) => continue,
                },
            };
            let db = Arc::clone(&self);
            let shutdown = shutdown.clone();
            tokio::spawn(async move { db.connection(socket, shutdown).await });
        }
    }

    async fn connection(&self, mut socket: TcpStream, shutdown: CancellationToken) {
        let _ = socket.set_nodelay(true);
        if !self
            .stats
            .connections
            .increment_below(self.config.max_connections)
        {
            self.stats.refused.fetch_add(1, Ordering::Relaxed);
            let _ = socket.write_all(format!("{TOO_MANY}\n").as_bytes()).await;
            return;
        }
        let _ = self.queries(&mut socket, shutdown).await;
        self.stats.connections.decrement();
    }

    async fn queries(
        &self,
        socket: &mut TcpStream,
        shutdown: CancellationToken,
    ) -> std::io::Result<()> {
        let (reader, mut writer) = socket.split();
        writer.write_all(format!("{READY}\n").as_bytes()).await?;
        let mut lines = BufReader::new(reader).lines();
        loop {
            let line = tokio::select! {
                _ = shutdown.cancelled() => return Ok(()),
                line = lines.next_line() => line?,
            };
            let Some(line) = line else { return Ok(()) };
            if line.trim() != "Q" {
                writer.write_all(b"ERR unknown command\n").await?;
                continue;
            }
            self.query().await;
            writer.write_all(b"OK\n").await?;
        }
    }

    /// Run one query: queue for a slot, then do its work holding the slot.
    async fn query(&self) {
        let queued_at = Instant::now();
        // A free slot is taken at once and the query never counts as queued.
        // Tokio's semaphore hands a released permit straight to the oldest
        // waiter, so this can't jump the queue. It's never closed, so
        // acquiring can't fail; if it ever did, running the query unlimited
        // is the least surprising fallback.
        let permit = match Arc::clone(&self.slots).try_acquire_owned() {
            Ok(permit) => Some(permit),
            Err(_) => {
                self.stats.queued.increment();
                let permit = Arc::clone(&self.slots).acquire_owned().await.ok();
                self.stats.queued.decrement();
                permit
            }
        };
        self.stats.queue_wait.observe(queued_at.elapsed());

        let started = Instant::now();
        self.stats.active.increment();
        let cost = self.config.query_cpu;
        let _ = tokio::task::spawn_blocking(move || cpu::burn(cost)).await;
        tokio::time::sleep(self.config.query_wait).await;
        self.stats.active.decrement();
        drop(permit);
        self.stats.service.observe(started.elapsed());
        self.stats.queries.fetch_add(1, Ordering::Relaxed);
    }

    /// The Prometheus text for `/metrics`.
    pub fn render_metrics(&self) -> String {
        let stats = &self.stats;
        let mut body = String::new();
        body.push_str(&render_gauge(
            "db_active_queries",
            "Queries running now.",
            stats.active.get(),
        ));
        body.push_str(&render_gauge(
            "db_queue_depth",
            "Queries waiting for an active slot.",
            stats.queued.get(),
        ));
        body.push_str(&render_gauge(
            "db_connections",
            "Client connections open now.",
            stats.connections.get(),
        ));
        body.push_str(&render_gauge(
            "db_max_active",
            "Queries the db runs at once (MAX_ACTIVE).",
            self.config.max_active,
        ));
        body.push_str(&render_gauge(
            "db_max_connections",
            "Connections the db accepts (MAX_CONNECTIONS).",
            self.config.max_connections,
        ));
        body.push_str(&format!(
            "# HELP db_queries_total Queries answered.\n# TYPE db_queries_total counter\ndb_queries_total {}\n",
            stats.queries.load(Ordering::Relaxed)
        ));
        body.push_str(&format!(
            "# HELP db_connections_refused_total Connections refused past MAX_CONNECTIONS.\n# TYPE db_connections_refused_total counter\ndb_connections_refused_total {}\n",
            stats.refused.load(Ordering::Relaxed)
        ));
        body.push_str(&stats.service.render(
            "db_query_service_seconds",
            "Time a query ran, queue time excluded.",
        ));
        body.push_str(&stats.queue_wait.render(
            "db_queue_wait_seconds",
            "Time a query waited for an active slot.",
        ));
        body
    }

    /// The summary line for the last `interval`, emptying its windows.
    pub fn summary(&self, interval: Duration, queries_before: &mut u64) -> String {
        let stats = &self.stats;
        let queries = stats.queries.load(Ordering::Relaxed);
        let in_window = queries - *queries_before;
        *queries_before = queries;
        let service = stats.service.take_window();
        let _ = stats.queue_wait.take_window();
        let refused = stats.refused.swap(0, Ordering::Relaxed);
        let mut line = format!(
            "db: {}s: {in_window} queries, active max {}/{}, queue max {}, service p99 {} ms, connections {}/{}",
            interval.as_secs(),
            stats.active.take_peak(),
            self.config.max_active,
            stats.queued.take_peak(),
            format_ms(service.quantile(0.99)),
            stats.connections.take_peak(),
            self.config.max_connections,
        );
        if refused > 0 {
            line.push_str(&format!(
                "; ERROR refused {refused} connections: too many connections"
            ));
        }
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn start(config: DbConfig) -> (Arc<Db>, String, CancellationToken) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let db = Db::new(config);
        let shutdown = CancellationToken::new();
        tokio::spawn(Arc::clone(&db).serve(listener, shutdown.clone()));
        (db, address, shutdown)
    }

    async fn greet(address: &str) -> (String, TcpStream) {
        let mut stream = TcpStream::connect(address).await.unwrap();
        let mut line = String::new();
        let (reader, _) = stream.split();
        BufReader::new(reader).read_line(&mut line).await.unwrap();
        (line.trim().to_string(), stream)
    }

    async fn query(stream: &mut TcpStream) -> String {
        stream.write_all(b"Q\n").await.unwrap();
        let mut line = String::new();
        let (reader, _) = stream.split();
        BufReader::new(reader).read_line(&mut line).await.unwrap();
        line.trim().to_string()
    }

    fn config(max_connections: u64, max_active: usize, wait_ms: u64) -> DbConfig {
        DbConfig {
            max_connections,
            max_active,
            query_cpu: Duration::ZERO,
            query_wait: Duration::from_millis(wait_ms),
        }
    }

    #[tokio::test]
    async fn connections_past_the_limit_are_refused_as_postgres_does() {
        let (db, address, shutdown) = start(config(2, 4, 1)).await;
        let (first, _a) = greet(&address).await;
        let (second, _b) = greet(&address).await;
        let (third, _c) = greet(&address).await;
        assert_eq!((first.as_str(), second.as_str()), (READY, READY));
        assert_eq!(third, TOO_MANY);
        assert_eq!(db.stats().refused.load(Ordering::Relaxed), 1);
        shutdown.cancel();
    }

    #[tokio::test]
    async fn a_closed_connection_frees_its_place() {
        let (db, address, shutdown) = start(config(1, 4, 1)).await;
        let (first, a) = greet(&address).await;
        assert_eq!(first, READY);
        drop(a);
        let deadline = Instant::now() + Duration::from_secs(2);
        while db.stats().connections.get() > 0 {
            assert!(
                Instant::now() < deadline,
                "the closed connection was never released"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let (again, _b) = greet(&address).await;
        assert_eq!(again, READY);
        shutdown.cancel();
    }

    /// The active limit, not the connection limit, is what queues: two
    /// connections, one slot, so the second query waits for the first.
    #[tokio::test]
    async fn queries_past_the_active_limit_queue_behind_it() {
        let (db, address, shutdown) = start(config(8, 1, 100)).await;
        let (_, mut a) = greet(&address).await;
        let (_, mut b) = greet(&address).await;
        let started = Instant::now();
        let (first, second) = tokio::join!(query(&mut a), query(&mut b));
        assert_eq!((first.as_str(), second.as_str()), ("OK", "OK"));
        // Two 100 ms queries through one slot take 200 ms, not 100.
        assert!(
            started.elapsed() >= Duration::from_millis(195),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(db.stats().queued.take_peak(), 1);
        assert_eq!(db.stats().active.take_peak(), 1);
        let waited = db.stats().queue_wait.take_window();
        assert!(waited.quantile(1.0).unwrap() >= Duration::from_millis(90));
        // Service time excludes the queue: both queries ran for ~100 ms.
        let service = db.stats().service.take_window();
        assert!(service.quantile(1.0).unwrap() < Duration::from_millis(180));
        shutdown.cancel();
    }

    #[tokio::test]
    async fn the_summary_line_reports_the_windows_peaks_and_refusals() {
        let (db, address, shutdown) = start(config(1, 3, 5)).await;
        let (_, mut a) = greet(&address).await;
        let _ = greet(&address).await;
        query(&mut a).await;
        let mut before = 0;
        let line = db.summary(Duration::from_secs(10), &mut before);
        assert!(
            line.starts_with("db: 10s: 1 queries, active max 1/3, queue max 0, service p99 "),
            "{line}"
        );
        assert!(line.contains("connections 1/1"), "{line}");
        assert!(
            line.ends_with("ERROR refused 1 connections: too many connections"),
            "{line}"
        );
        let metrics = db.render_metrics();
        assert!(metrics.contains("db_queries_total 1\n"), "{metrics}");
        assert!(metrics.contains("db_max_active 3\n"), "{metrics}");
        shutdown.cancel();
    }

    #[test]
    fn the_defaults_are_the_designs_v1_db() {
        let config = DbConfig::from_env(&Env::from_pairs(&[])).unwrap();
        assert_eq!(config.max_connections, 24);
        assert_eq!(config.max_active, 20);
        let set = Env::from_pairs(&[("MAX_ACTIVE", "10"), ("QUERY_CPU_MS", "1.5")]);
        let config = DbConfig::from_env(&set).unwrap();
        assert_eq!(config.max_active, 10);
        assert_eq!(config.query_cpu, Duration::from_micros(1500));
    }
}
