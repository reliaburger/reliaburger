//! `shop-web`: `GET /checkout` through a connection pool to `db`.
//!
//! Each checkout makes `QUERIES_PER_REQUEST` queries one after another, each
//! on a connection borrowed from a pool of at most `POOL_SIZE` per replica,
//! waiting up to `POOL_TIMEOUT_MS` for one. Then it spends `RENDER_CPU_MS` of
//! CPU rendering the page. It answers `200`, or `503` when the pool times
//! out or `db` fails.
//!
//! The summary line is the red herring an engineer actually meets: its
//! "db p99" is the time from asking for a connection to the query's answer,
//! so it includes the pool wait. When the pool is the bottleneck, it blames
//! the database. `db_pool_wait_seconds` and db's own `service p99` show it
//! isn't.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

use super::stats::{LatencyHistogram, PeakGauge, format_ms, metrics_response, render_gauge};
use super::{ConfigError, Env, cpu, db, read_head, request_path, text_response};

/// How `shop-web` behaves, from its environment.
#[derive(Debug, Clone, PartialEq)]
pub struct WebConfig {
    /// Where `db` listens (`DB_ADDRESS`, `host:port`).
    pub db_address: String,
    /// Connections this replica's pool holds at most (`POOL_SIZE`).
    pub pool_size: usize,
    /// How long a request waits for a connection (`POOL_TIMEOUT_MS`).
    pub pool_timeout: Duration,
    /// How long a connection is reused before it's closed
    /// (`POOL_MAX_LIFETIME_MS`). Pools recycle connections so new db
    /// replicas get a share; without it, scaling db out would never reach
    /// the connections web already holds.
    pub pool_max_lifetime: Duration,
    /// How long one query may take before it fails (`QUERY_TIMEOUT_MS`).
    pub query_timeout: Duration,
    /// Queries per checkout (`QUERIES_PER_REQUEST`).
    pub queries_per_request: u32,
    /// CPU each checkout spends rendering (`RENDER_CPU_MS`).
    pub render_cpu: Duration,
    /// How often web logs its slow cache refresh (`CACHE_WARN_INTERVAL_S`,
    /// 0 for never). A red herring: it says the same at peak and off it.
    pub cache_warning_every: Duration,
}

impl WebConfig {
    /// Read the configuration from `env`, with the design's V1 defaults.
    pub fn from_env(env: &Env) -> Result<Self, ConfigError> {
        let pool_size: usize = env.number("POOL_SIZE", 5)?;
        if pool_size == 0 {
            return Err(ConfigError::Invalid {
                name: "POOL_SIZE".to_string(),
                value: "0".to_string(),
                expected: "pool size of at least 1",
            });
        }
        Ok(Self {
            db_address: env.text("DB_ADDRESS", "db:5432"),
            pool_size,
            pool_timeout: env.millis("POOL_TIMEOUT_MS", 3000.0)?,
            pool_max_lifetime: env.millis("POOL_MAX_LIFETIME_MS", 30_000.0)?,
            query_timeout: env.millis("QUERY_TIMEOUT_MS", 5000.0)?,
            queries_per_request: env.number("QUERIES_PER_REQUEST", 3)?,
            render_cpu: env.millis("RENDER_CPU_MS", 1.0)?,
            cache_warning_every: env.seconds("CACHE_WARN_INTERVAL_S", 60)?,
        })
    }
}

/// Why a query couldn't be made.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DbError {
    #[error("pool timeout after {0} ms")]
    PoolTimeout(u128),
    #[error("db refused: too many connections")]
    TooManyConnections,
    #[error("can't connect to db: {0}")]
    Connect(String),
    #[error("query failed: {0}")]
    Query(String),
    #[error("query timeout after {0} ms")]
    QueryTimeout(u128),
}

impl DbError {
    /// A short name for counting failures by kind in the summary.
    fn kind(&self) -> &'static str {
        match self {
            Self::PoolTimeout(_) => "pool timeout",
            Self::TooManyConnections => "db refused: too many connections",
            Self::Connect(_) => "db connect failed",
            Self::Query(_) => "query failed",
            Self::QueryTimeout(_) => "query timeout",
        }
    }
}

/// How often a checkout on a kept pool looks for an idle connection.
const KEPT_POLL: Duration = Duration::from_millis(2);

/// How long [`DbConnection::close`] waits for db to close its end.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// One open connection to `db`, after its `READY`.
pub struct DbConnection {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    opened: Instant,
}

impl DbConnection {
    /// Connect to `address` and read db's greeting.
    pub async fn open(address: &str) -> Result<Self, DbError> {
        let stream = TcpStream::connect(address)
            .await
            .map_err(|e| DbError::Connect(e.to_string()))?;
        let _ = stream.set_nodelay(true);
        let (reader, writer) = stream.into_split();
        let mut reader = BufReader::new(reader);
        let mut greeting = String::new();
        reader
            .read_line(&mut greeting)
            .await
            .map_err(|e| DbError::Connect(e.to_string()))?;
        match greeting.trim() {
            db::READY => Ok(Self {
                reader,
                writer,
                opened: Instant::now(),
            }),
            db::TOO_MANY => Err(DbError::TooManyConnections),
            other => Err(DbError::Connect(format!("unexpected greeting {other:?}"))),
        }
    }

    /// Close the connection and wait, briefly, until db has closed its end:
    /// db stops counting a connection against `MAX_CONNECTIONS` before it
    /// closes it, so after this a new connection can take its place.
    pub async fn close(mut self) {
        let _ = self.writer.shutdown().await;
        let mut rest = Vec::new();
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, self.reader.read_to_end(&mut rest)).await;
    }

    /// Run one query and wait for its answer.
    pub async fn query(&mut self, timeout: Duration) -> Result<(), DbError> {
        let exchange = async {
            self.writer.write_all(b"Q\n").await?;
            let mut answer = String::new();
            self.reader.read_line(&mut answer).await?;
            Ok::<_, std::io::Error>(answer)
        };
        match tokio::time::timeout(timeout, exchange).await {
            Err(_) => Err(DbError::QueryTimeout(timeout.as_millis())),
            Ok(Err(e)) => Err(DbError::Query(e.to_string())),
            Ok(Ok(answer)) if answer.trim() == "OK" => Ok(()),
            Ok(Ok(answer)) if answer.is_empty() => {
                Err(DbError::Query("db closed the connection".to_string()))
            }
            Ok(Ok(answer)) => Err(DbError::Query(answer.trim().to_string())),
        }
    }
}

/// A connection borrowed from the [`Pool`]. Hand it back with
/// [`Pool::give_back`]; dropping it instead closes the connection, which is
/// what a failed query should do.
pub struct Lease {
    /// The connection; only [`Pool::give_back`] takes it out.
    connection: Option<DbConnection>,
    in_use: Arc<PeakGauge>,
    // Declared last so it drops last: a dropped lease closes its
    // connection before its place frees, so the next borrower can't open a
    // new one while db still counts the old one against MAX_CONNECTIONS.
    _permit: OwnedSemaphorePermit,
}

impl Lease {
    /// Run one query on the borrowed connection.
    pub async fn query(&mut self, timeout: Duration) -> Result<(), DbError> {
        match self.connection.as_mut() {
            Some(connection) => connection.query(timeout).await,
            None => Err(DbError::Query("the lease has no connection".to_string())),
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.in_use.decrement();
    }
}

/// At most `size` connections to `db`, reused.
///
/// A semaphore with `size` permits is the pool's capacity: holding a permit
/// is holding a connection's place. Waiters are served in order, as in
/// HikariCP or Go's `database/sql`, so past the knee a request's wait is
/// the whole queue ahead of it.
///
/// [`Pool::top_up`] keeps it full, as HikariCP does by default (its minimum
/// idle is the pool's size): every connection is opened at start and
/// replaced when its lifetime ends, whether or not traffic needs it. So
/// pools that add up to more than db's `MAX_CONNECTIONS` are refused at
/// once, and keep being refused, instead of only when a burst asks for the
/// extra connections.
pub struct Pool {
    address: String,
    size: usize,
    timeout: Duration,
    max_lifetime: Duration,
    places: Arc<Semaphore>,
    idle: Mutex<Vec<DbConnection>>,
    in_use: Arc<PeakGauge>,
    /// Connections opened, for the tests.
    opened: AtomicU64,
    /// Whether [`Pool::top_up`] keeps this pool full, and so opens every
    /// connection itself.
    kept: std::sync::atomic::AtomicBool,
    /// Connections db refused while topping up, since the last summary.
    refused: AtomicU64,
}

impl Pool {
    /// An empty pool for `address`.
    pub fn new(address: &str, size: usize, timeout: Duration, max_lifetime: Duration) -> Self {
        Self {
            address: address.to_string(),
            size,
            timeout,
            max_lifetime,
            places: Arc::new(Semaphore::new(size)),
            idle: Mutex::new(Vec::new()),
            in_use: Arc::new(PeakGauge::default()),
            opened: AtomicU64::new(0),
            kept: std::sync::atomic::AtomicBool::new(false),
            refused: AtomicU64::new(0),
        }
    }

    /// An idle connection, counted as in use under the same lock, so
    /// `open_now` never sees it in neither place.
    async fn take_idle(&self) -> Option<DbConnection> {
        let mut idle = self.idle.lock().await;
        let connection = idle.pop();
        if connection.is_some() {
            self.in_use.increment();
        }
        connection
    }

    /// Connections open now: idle ones and borrowed ones.
    async fn open_now(&self) -> u64 {
        self.idle.lock().await.len() as u64 + self.in_use.get()
    }

    /// Close idle connections past their lifetime, then open connections
    /// until the pool is full. Stops at the first failure, which it returns
    /// (counting a refusal); the caller tries again later.
    pub async fn top_up(&self) -> Result<(), DbError> {
        let expired: Vec<DbConnection> = {
            let mut idle = self.idle.lock().await;
            let (old, young) = idle
                .drain(..)
                .partition(|connection| connection.opened.elapsed() >= self.max_lifetime);
            *idle = young;
            old
        };
        // Closed before any replacement opens: a pool at exactly db's limit
        // would otherwise be refused while db still counts the old ones.
        for connection in expired {
            connection.close().await;
        }
        while self.open_now().await < self.size as u64 {
            let opened = tokio::time::timeout(self.timeout, DbConnection::open(&self.address))
                .await
                .map_err(|_| DbError::Connect("connect timed out".to_string()))
                .and_then(|result| result);
            let connection = match opened {
                Ok(connection) => connection,
                Err(error) => {
                    if error == DbError::TooManyConnections {
                        self.refused.fetch_add(1, Ordering::Relaxed);
                    }
                    return Err(error);
                }
            };
            self.opened.fetch_add(1, Ordering::Relaxed);
            // A checkout may have opened its own meanwhile: keep the pool
            // at its size, closing this one if it's now one too many.
            let mut idle = self.idle.lock().await;
            if (idle.len() as u64) + self.in_use.get() < self.size as u64 {
                idle.push(connection);
            }
        }
        Ok(())
    }

    /// How many connections db refused while topping up, since the last call.
    pub fn take_refused(&self) -> u64 {
        self.refused.swap(0, Ordering::Relaxed)
    }

    /// Borrow a connection, waiting up to the pool timeout for a place and
    /// opening a connection if no idle one is left.
    pub async fn acquire(&self) -> Result<Lease, DbError> {
        let started = Instant::now();
        let permit = tokio::time::timeout(self.timeout, Arc::clone(&self.places).acquire_owned())
            .await
            .map_err(|_| DbError::PoolTimeout(self.timeout.as_millis()))?
            // The semaphore is never closed.
            .map_err(|_| DbError::PoolTimeout(self.timeout.as_millis()))?;
        let mut idle = self.take_idle().await;
        // A kept pool opens connections in one place, `top_up`, so it never
        // holds more than its size, even for a moment: a checkout waits for
        // one, up to the pool timeout, as HikariCP's does. It counts as
        // using a connection only once it has one; counted while waiting,
        // it would tell top_up the pool was full and none would open.
        while idle.is_none() && self.kept.load(Ordering::Relaxed) {
            if started.elapsed() >= self.timeout {
                return Err(DbError::PoolTimeout(self.timeout.as_millis()));
            }
            tokio::time::sleep(KEPT_POLL).await;
            idle = self.take_idle().await;
        }
        if idle.is_none() {
            self.in_use.increment();
        }
        let connection = match idle {
            Some(connection) => connection,
            None => {
                let left = self
                    .timeout
                    .saturating_sub(started.elapsed())
                    .max(Duration::from_millis(100));
                let opened = tokio::time::timeout(left, DbConnection::open(&self.address)).await;
                match opened {
                    Ok(Ok(connection)) => {
                        self.opened.fetch_add(1, Ordering::Relaxed);
                        connection
                    }
                    Ok(Err(error)) => {
                        self.in_use.decrement();
                        return Err(error);
                    }
                    Err(_) => {
                        self.in_use.decrement();
                        return Err(DbError::Connect("connect timed out".to_string()));
                    }
                }
            }
        };
        Ok(Lease {
            connection: Some(connection),
            in_use: Arc::clone(&self.in_use),
            _permit: permit,
        })
    }

    /// Return a healthy connection for reuse, unless it's past its lifetime.
    pub async fn give_back(&self, mut lease: Lease) {
        if let Some(connection) = lease.connection.take() {
            if connection.opened.elapsed() < self.max_lifetime {
                self.idle.lock().await.push(connection);
            } else {
                // Closed while the lease still holds its place, so no one
                // opens a replacement before db has let this one go.
                connection.close().await;
            }
        }
        // Dropping the lease frees its place, after the connection is back,
        // so the next borrower finds it idle instead of opening another.
        drop(lease);
    }

    /// Connections borrowed now.
    pub fn in_use(&self) -> u64 {
        self.in_use.get()
    }

    /// The most connections borrowed at once since the last call.
    pub fn take_peak(&self) -> u64 {
        self.in_use.take_peak()
    }

    /// The pool's size.
    pub fn size(&self) -> usize {
        self.size
    }
}

/// What web measures.
#[derive(Debug, Default)]
pub struct WebStats {
    /// Whole checkouts, as the client sees them.
    pub requests: LatencyHistogram,
    /// Waiting for a pool connection, per query.
    pub pool_wait: LatencyHistogram,
    /// A query on its connection, pool wait excluded.
    pub query: LatencyHistogram,
    /// Asking for a connection until the query's answer: what web's log
    /// calls "db p99", and the red herring.
    pub db_seen: LatencyHistogram,
    pub ok: AtomicU64,
    pub unavailable: AtomicU64,
    unavailable_in_window: AtomicU64,
    failures: std::sync::Mutex<std::collections::BTreeMap<&'static str, u64>>,
}

impl WebStats {
    fn count_failure(&self, error: &DbError) {
        // A std mutex in a synchronous section with no await: a counter
        // bump by kind, held for a map insert.
        if let Ok(mut failures) = self.failures.lock() {
            *failures.entry(error.kind()).or_default() += 1;
        }
    }

    fn take_failures(&self) -> std::collections::BTreeMap<&'static str, u64> {
        self.failures
            .lock()
            .map(|mut failures| std::mem::take(&mut *failures))
            .unwrap_or_default()
    }
}

/// How often web tops its pool up, and how long it waits after db refused
/// or failed to answer.
const TOP_UP_EVERY: Duration = Duration::from_millis(200);
const TOP_UP_RETRY: Duration = Duration::from_secs(1);

/// A running `shop-web`.
pub struct Web {
    config: WebConfig,
    pool: Pool,
    stats: WebStats,
}

impl Web {
    /// A web replica with `config`, not yet listening.
    pub fn new(config: WebConfig) -> Arc<Self> {
        let pool = Pool::new(
            &config.db_address,
            config.pool_size,
            config.pool_timeout,
            config.pool_max_lifetime,
        );
        Arc::new(Self {
            config,
            pool,
            stats: WebStats::default(),
        })
    }

    /// What it has measured.
    pub fn stats(&self) -> &WebStats {
        &self.stats
    }

    /// Keep the pool full until `shutdown` (see [`Pool`]): top it up every
    /// `TOP_UP_EVERY`, and wait `TOP_UP_RETRY` after a failure, so a db
    /// that refuses isn't hammered.
    pub async fn keep_pool_full(self: Arc<Self>, shutdown: CancellationToken) {
        self.pool.kept.store(true, Ordering::Relaxed);
        loop {
            let pause = match self.pool.top_up().await {
                Ok(()) => TOP_UP_EVERY,
                Err(_) => TOP_UP_RETRY,
            };
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep(pause) => {}
            }
        }
    }

    /// Serve HTTP on `listener` until `shutdown` is cancelled.
    pub async fn serve(
        self: Arc<Self>,
        listener: tokio::net::TcpListener,
        shutdown: CancellationToken,
    ) {
        loop {
            let mut socket = tokio::select! {
                _ = shutdown.cancelled() => return,
                accepted = listener.accept() => match accepted {
                    Ok((socket, _)) => socket,
                    Err(_) => continue,
                },
            };
            let web = Arc::clone(&self);
            tokio::spawn(async move {
                let Ok(head) = read_head(&mut socket).await else {
                    return;
                };
                let response = match request_path(&head) {
                    Some("/checkout") => match web.checkout().await {
                        Ok(()) => text_response(200, "OK", "checked out"),
                        Err(error) => text_response(503, "Service Unavailable", &error.to_string()),
                    },
                    Some("/metrics") => metrics_response(&web.render_metrics()),
                    Some("/healthz") | Some("/") => text_response(200, "OK", "ok"),
                    _ => text_response(404, "Not Found", "not found"),
                };
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    }

    /// One checkout, measured and counted: what `GET /checkout` answers.
    pub async fn checkout(&self) -> Result<(), DbError> {
        let started = Instant::now();
        let result = self.queries_and_render().await;
        self.stats.requests.observe(started.elapsed());
        match &result {
            Ok(()) => {
                self.stats.ok.fetch_add(1, Ordering::Relaxed);
            }
            Err(error) => {
                self.stats.unavailable.fetch_add(1, Ordering::Relaxed);
                self.stats
                    .unavailable_in_window
                    .fetch_add(1, Ordering::Relaxed);
                self.stats.count_failure(error);
            }
        }
        result
    }

    /// The queries, one after another, then the render.
    async fn queries_and_render(&self) -> Result<(), DbError> {
        for _ in 0..self.config.queries_per_request {
            let asked = Instant::now();
            let lease = self.pool.acquire().await;
            let pool_wait = asked.elapsed();
            self.stats.pool_wait.observe(pool_wait);
            let mut lease = match lease {
                Ok(lease) => lease,
                Err(error) => {
                    self.stats.db_seen.observe(asked.elapsed());
                    return Err(error);
                }
            };
            let started = Instant::now();
            let result = lease.query(self.config.query_timeout).await;
            self.stats.query.observe(started.elapsed());
            self.stats.db_seen.observe(asked.elapsed());
            match result {
                Ok(()) => self.pool.give_back(lease).await,
                // Dropping the lease closes a connection in an unknown state.
                Err(error) => return Err(error),
            }
        }
        let cost = self.config.render_cpu;
        let _ = tokio::task::spawn_blocking(move || cpu::burn(cost)).await;
        Ok(())
    }

    /// The Prometheus text for `/metrics`.
    pub fn render_metrics(&self) -> String {
        let stats = &self.stats;
        let mut body = stats.requests.render(
            "http_request_duration_seconds",
            "Time to answer GET /checkout.",
        );
        body.push_str(&format!(
            "# HELP http_responses_total Checkout responses by status code.\n# TYPE http_responses_total counter\nhttp_responses_total{{code=\"200\"}} {}\nhttp_responses_total{{code=\"503\"}} {}\n",
            stats.ok.load(Ordering::Relaxed),
            stats.unavailable.load(Ordering::Relaxed),
        ));
        body.push_str(&stats.pool_wait.render(
            "db_pool_wait_seconds",
            "Time a query waited for a pool connection.",
        ));
        body.push_str(&stats.query.render(
            "db_query_duration_seconds",
            "Time a query took on its connection, as web sees it, pool wait excluded.",
        ));
        body.push_str(&render_gauge(
            "db_pool_in_use",
            "Pool connections borrowed now.",
            self.pool.in_use(),
        ));
        body.push_str(&render_gauge(
            "db_pool_size",
            "Connections the pool holds at most (POOL_SIZE).",
            self.pool.size(),
        ));
        body
    }

    /// The summary line for the last `interval`, and an error line when
    /// checkouts failed, emptying the windows.
    pub fn summary(&self, interval: Duration) -> Vec<String> {
        let stats = &self.stats;
        let requests = stats.requests.take_window();
        let db_seen = stats.db_seen.take_window();
        let pool_wait = stats.pool_wait.take_window();
        let _ = stats.query.take_window();
        let unavailable = stats.unavailable_in_window.swap(0, Ordering::Relaxed);
        let seconds = interval.as_secs();
        let mut lines = vec![format!(
            "web: {seconds}s: {} req, p50 {} ms, p99 {} ms, 503s {unavailable}; db p99 {} ms (pool wait p99 {} ms); pool {}/{} busy",
            requests.count(),
            format_ms(requests.quantile(0.5)),
            format_ms(requests.quantile(0.99)),
            format_ms(db_seen.quantile(0.99)),
            format_ms(pool_wait.quantile(0.99)),
            self.pool.take_peak(),
            self.pool.size(),
        )];
        let refused = self.pool.take_refused();
        if refused > 0 {
            lines.push(format!(
                "web: ERROR db refused {refused} pool connections in {seconds}s: too many connections"
            ));
        }
        let failures = stats.take_failures();
        if !failures.is_empty() {
            let kinds: Vec<String> = failures
                .iter()
                .map(|(kind, count)| format!("{count} {kind}"))
                .collect();
            lines.push(format!(
                "web: ERROR {unavailable} checkouts failed in {seconds}s: {}",
                kinds.join(", ")
            ));
        }
        lines
    }
}

/// Log the slow cache refresh every `every` until `shutdown`: a red herring
/// that reads the same at peak and off it.
pub async fn warn_about_the_cache(every: Duration, shutdown: CancellationToken) {
    // A little variation so it reads like a measurement, not a constant.
    const TIMES_MS: [u32; 4] = [310, 296, 324, 305];
    let mut ticks = tokio::time::interval(every);
    ticks.tick().await;
    for round in 0usize.. {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = ticks.tick() => {
                crate::diag_stdout!(
                    "web: WARN cache refresh took {} ms",
                    TIMES_MS[round % TIMES_MS.len()]
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bun::testapp::shop::db::{Db, DbConfig};
    use tokio::net::TcpListener;

    async fn start_db(
        max_connections: u64,
        max_active: usize,
        wait_ms: u64,
    ) -> (Arc<Db>, String, CancellationToken) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let db = Db::new(DbConfig {
            max_connections,
            max_active,
            query_cpu: Duration::ZERO,
            query_wait: Duration::from_millis(wait_ms),
        });
        let shutdown = CancellationToken::new();
        tokio::spawn(Arc::clone(&db).serve(listener, shutdown.clone()));
        (db, address, shutdown)
    }

    fn web_config(db_address: &str, pool_size: usize, pool_timeout_ms: u64) -> WebConfig {
        WebConfig {
            db_address: db_address.to_string(),
            pool_size,
            pool_timeout: Duration::from_millis(pool_timeout_ms),
            pool_max_lifetime: Duration::from_secs(30),
            query_timeout: Duration::from_secs(5),
            queries_per_request: 1,
            render_cpu: Duration::ZERO,
            cache_warning_every: Duration::ZERO,
        }
    }

    #[tokio::test]
    async fn the_pool_reuses_its_connections() {
        let (db, address, shutdown) = start_db(8, 8, 1).await;
        let web = Web::new(web_config(&address, 2, 1000));
        for _ in 0..5 {
            web.checkout().await.unwrap();
        }
        // One at a time: one connection, opened once.
        assert_eq!(db.stats().connections.take_peak(), 1);
        shutdown.cancel();
    }

    /// The V1 bottleneck in miniature: one connection, three checkouts at
    /// once. They queue for it in turn, and the wait shows in the pool wait
    /// and in "db p99", but not in the query time or db's service time.
    #[tokio::test]
    async fn checkouts_past_the_pool_queue_for_a_connection() {
        let (db, address, shutdown) = start_db(8, 8, 50).await;
        let web = Web::new(web_config(&address, 1, 2000));
        let (a, b, c) = tokio::join!(web.checkout(), web.checkout(), web.checkout());
        assert!(a.is_ok() && b.is_ok() && c.is_ok());
        let pool_wait = web.stats().pool_wait.take_window().quantile(1.0).unwrap();
        let query = web.stats().query.take_window().quantile(1.0).unwrap();
        let db_seen = web.stats().db_seen.take_window().quantile(1.0).unwrap();
        assert!(pool_wait >= Duration::from_millis(90), "{pool_wait:?}");
        assert!(query < Duration::from_millis(90), "{query:?}");
        assert!(db_seen >= Duration::from_millis(140), "{db_seen:?}");
        let service = db.stats().service.take_window().quantile(1.0).unwrap();
        assert!(service < Duration::from_millis(90), "{service:?}");
        assert_eq!(web.pool.take_peak(), 1);
        shutdown.cancel();
    }

    #[tokio::test]
    async fn a_request_that_waits_past_the_pool_timeout_gets_a_503() {
        let (_db, address, shutdown) = start_db(8, 8, 300).await;
        let web = Web::new(web_config(&address, 1, 100));
        let (first, second) = tokio::join!(web.checkout(), web.checkout());
        let failures = [first, second]
            .into_iter()
            .filter_map(Result::err)
            .collect::<Vec<_>>();
        assert_eq!(failures, vec![DbError::PoolTimeout(100)]);
        shutdown.cancel();
    }

    /// V1's wrong fix: pools that add up to more than db's connection limit
    /// get refused, and the checkout fails at once.
    #[tokio::test]
    async fn a_pool_bigger_than_dbs_connection_limit_gets_refused() {
        let (_db, address, shutdown) = start_db(1, 8, 100).await;
        let web = Web::new(web_config(&address, 2, 2000));
        let (first, second) = tokio::join!(web.checkout(), web.checkout());
        let failures = [first, second]
            .into_iter()
            .filter_map(Result::err)
            .collect::<Vec<_>>();
        assert_eq!(failures, vec![DbError::TooManyConnections]);
        let lines = web.summary(Duration::from_secs(10));
        assert_eq!(
            lines[1],
            "web: ERROR 1 checkouts failed in 10s: 1 db refused: too many connections"
        );
        shutdown.cancel();
    }

    async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !done() {
            assert!(Instant::now() < deadline, "{what} never happened");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// HikariCP's default: the whole pool is open before any checkout.
    #[tokio::test]
    async fn a_kept_pool_opens_every_connection_at_start() {
        let (db, address, shutdown) = start_db(8, 8, 1).await;
        let web = Web::new(web_config(&address, 3, 1000));
        tokio::spawn(Arc::clone(&web).keep_pool_full(shutdown.clone()));
        eventually("three connections", || db.stats().connections.get() == 3).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(db.stats().connections.get(), 3);
        assert_eq!(web.pool.open_now().await, 3);
        shutdown.cancel();
    }

    /// V1's wrong fix, every time: two kept pools that add up to more than
    /// db's limit are refused at start and go on being refused, with no
    /// traffic at all, and web says so.
    #[tokio::test]
    async fn kept_pools_past_dbs_connection_limit_are_refused_without_traffic() {
        let (db, address, shutdown) = start_db(4, 8, 1).await;
        let first = Web::new(web_config(&address, 3, 1000));
        let second = Web::new(web_config(&address, 3, 1000));
        tokio::spawn(Arc::clone(&first).keep_pool_full(shutdown.clone()));
        tokio::spawn(Arc::clone(&second).keep_pool_full(shutdown.clone()));
        eventually("db full", || db.stats().connections.get() == 4).await;
        eventually("two refusals", || {
            db.stats().refused.load(Ordering::Relaxed) >= 2
        })
        .await;
        let before = db.stats().refused.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(db.stats().refused.load(Ordering::Relaxed) > before);
        let lines: Vec<String> = [
            first.summary(Duration::from_secs(10)),
            second.summary(Duration::from_secs(10)),
        ]
        .concat();
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("web: ERROR db refused ")
                    && line.ends_with("pool connections in 10s: too many connections")),
            "{lines:?}"
        );
        shutdown.cancel();
    }

    /// Checkouts waiting for a kept pool's first connections aren't
    /// counted as using them, or the pool would never open any (seen on
    /// the labs: every checkout timed out at 3 s, at any rate).
    #[tokio::test]
    async fn checkouts_waiting_on_a_kept_pool_dont_stop_it_filling() {
        let (_db, address, shutdown) = start_db(8, 8, 5).await;
        let web = Web::new(web_config(&address, 2, 1000));
        // Kept from the start, as in the shop: checkouts wait for top_up.
        web.pool.kept.store(true, Ordering::Relaxed);
        let pending: Vec<_> = (0..6)
            .map(|_| {
                let web = Arc::clone(&web);
                tokio::spawn(async move { web.checkout().await })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(50)).await;
        tokio::spawn(Arc::clone(&web).keep_pool_full(shutdown.clone()));
        for checkout in pending {
            assert_eq!(checkout.await.unwrap(), Ok(()));
        }
        shutdown.cancel();
    }

    /// V1's right fix at its edge: two pools of 12 against db's 24. Their
    /// connections are replaced as their lifetimes end, under load, and db
    /// never refuses one, because each is closed before its replacement
    /// opens.
    #[tokio::test]
    async fn pools_exactly_at_dbs_limit_recycle_without_a_refusal() {
        let (db, address, shutdown) = start_db(4, 8, 1).await;
        let mut config = web_config(&address, 2, 1000);
        config.pool_max_lifetime = Duration::from_millis(30);
        let first = Web::new(config.clone());
        let second = Web::new(config);
        tokio::spawn(Arc::clone(&first).keep_pool_full(shutdown.clone()));
        tokio::spawn(Arc::clone(&second).keep_pool_full(shutdown.clone()));
        let deadline = Instant::now() + Duration::from_millis(800);
        while Instant::now() < deadline {
            let (a, b) = tokio::join!(first.checkout(), second.checkout());
            assert!(a.is_ok() && b.is_ok(), "{a:?} {b:?}");
        }
        assert!(first.pool.opened.load(Ordering::Relaxed) > 4);
        assert_eq!(db.stats().refused.load(Ordering::Relaxed), 0);
        shutdown.cancel();
    }

    #[tokio::test]
    async fn a_kept_pool_replaces_connections_past_their_lifetime() {
        let (db, address, shutdown) = start_db(8, 8, 1).await;
        let mut config = web_config(&address, 2, 1000);
        config.pool_max_lifetime = Duration::from_millis(50);
        let web = Web::new(config);
        tokio::spawn(Arc::clone(&web).keep_pool_full(shutdown.clone()));
        eventually("replacements", || {
            web.pool.opened.load(Ordering::Relaxed) >= 6
        })
        .await;
        assert!(db.stats().connections.get() <= 2);
        shutdown.cancel();
    }

    #[tokio::test]
    async fn an_old_connection_is_closed_instead_of_reused() {
        let (db, address, shutdown) = start_db(8, 8, 1).await;
        let mut config = web_config(&address, 1, 1000);
        config.pool_max_lifetime = Duration::ZERO;
        let web = Web::new(config);
        web.checkout().await.unwrap();
        web.checkout().await.unwrap();
        assert_eq!(db.stats().queries.load(Ordering::Relaxed), 2);
        assert!(web.pool.idle.lock().await.is_empty());
        shutdown.cancel();
    }

    #[tokio::test]
    async fn the_http_server_answers_checkout_and_metrics() {
        let (_db, address, shutdown) = start_db(8, 8, 1).await;
        let web = Web::new(web_config(&address, 2, 1000));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let web_address = listener.local_addr().unwrap().to_string();
        tokio::spawn(Arc::clone(&web).serve(listener, shutdown.clone()));
        let checkout = get(&web_address, "/checkout").await;
        assert!(checkout.starts_with("HTTP/1.1 200 OK"), "{checkout}");
        let metrics = get(&web_address, "/metrics").await;
        for name in [
            "http_request_duration_seconds_bucket",
            "http_responses_total{code=\"200\"} 1",
            "db_pool_wait_seconds_count 1",
            "db_query_duration_seconds_count 1",
            "db_pool_in_use 0",
            "db_pool_size 2",
        ] {
            assert!(metrics.contains(name), "{name} missing from\n{metrics}");
        }
        let lines = web.summary(Duration::from_secs(10));
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].starts_with("web: 10s: 1 req, p50 "),
            "{}",
            lines[0]
        );
        assert!(lines[0].ends_with("; pool 1/2 busy"), "{}", lines[0]);
        assert!(lines[0].contains("503s 0; db p99 "), "{}", lines[0]);
        shutdown.cancel();
    }

    async fn get(address: &str, path: &str) -> String {
        use tokio::io::AsyncReadExt;
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: web\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    }

    #[test]
    fn the_defaults_are_the_designs_v1_web_and_a_zero_pool_is_refused() {
        let config = WebConfig::from_env(&Env::from_pairs(&[])).unwrap();
        assert_eq!(config.pool_size, 5);
        assert_eq!(config.queries_per_request, 3);
        assert_eq!(config.db_address, "db:5432");
        assert!(WebConfig::from_env(&Env::from_pairs(&[("POOL_SIZE", "0")])).is_err());
    }
}
