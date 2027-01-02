//! Per-app request metrics for the ingress.
//!
//! [`super::metrics`] counts every request the node handles. This module
//! counts the ones that reached a known app: how many it answered, how many
//! of those were 5xx, and how long each took to get its response head.
//!
//! The proxy gives every request an [`AppTally`]. It names the app once the
//! route is known, and the tally records the outcome. The collection loop
//! turns the totals into Mayo samples with [`AppIngressMetrics::samples`].
//!
//! Three kinds of request are counted apart, because mixing them in would
//! hide a broken app:
//!
//! - **Intercepted:** the HTTPS redirect and the ingress's own rate limit. The
//!   app never saw them, and they're answered in microseconds.
//! - **Abandoned:** the client went away while the app was still working.
//! - **Cut off:** the response failed after its head was sent. It's still
//!   counted by the status the client saw.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::http::StatusCode;

use crate::mayo::collector::CollectedMetric;
use crate::mayo::types::MetricKey;

/// Most apps one node counts. Past it, the app that has gone longest without
/// a request makes room, and starts again from zero if it comes back.
pub const MAX_INGRESS_APPS: usize = 256;

/// Upper bounds of the latency buckets, in milliseconds. One more bucket,
/// `+Inf`, catches the rest. A histogram answers exactly only at these
/// values, so they're also the only `p99` bounds a check can have.
pub const LATENCY_BUCKETS_MS: [u64; 18] = [
    5, 10, 25, 50, 75, 100, 150, 200, 300, 400, 500, 750, 1_000, 1_500, 2_000, 3_000, 5_000, 10_000,
];

/// How long an app with no route on this node is still exported after its
/// last request.
pub const IDLE_APP_AFTER: Duration = Duration::from_secs(15 * 60);

/// What every per-app ingress metric's name starts with. A query for one asks
/// every node, since the node that served a request needn't run the app.
pub const APP_METRIC_PREFIX: &str = "ingress_app_";

/// Requests the app answered, or the ingress answered for it.
pub const REQUESTS_METRIC: &str = "ingress_app_requests_total";
/// The 5xx answers among [`REQUESTS_METRIC`].
pub const ERRORS_METRIC: &str = "ingress_app_errors_total";
/// Requests whose client went away before the app answered.
pub const ABANDONED_METRIC: &str = "ingress_app_abandoned_total";
/// Requests the ingress answered itself before the app saw them. The `reason`
/// label is an [`Intercepted`].
pub const INTERCEPTED_METRIC: &str = "ingress_app_intercepted_total";
/// Responses that failed after their head was sent.
pub const CUT_OFF_METRIC: &str = "ingress_app_cut_off_total";
/// Time to the response head, as a cumulative histogram: `le` is a bucket's
/// upper bound in seconds.
pub const LATENCY_BUCKET_METRIC: &str = "ingress_app_request_duration_seconds_bucket";
/// The times in [`LATENCY_BUCKET_METRIC`] added up, in seconds.
pub const LATENCY_SUM_METRIC: &str = "ingress_app_request_duration_seconds_sum";
/// How many requests were timed.
pub const LATENCY_COUNT_METRIC: &str = "ingress_app_request_duration_seconds_count";
/// When this node began counting the app, in Unix seconds. Two samples with
/// different values have a gap between them, even if every counter went up.
pub const COUNTING_START_METRIC: &str = "ingress_app_counting_start_time_seconds";

/// Why the ingress answered a request itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intercepted {
    /// It came over HTTP to a route that only serves HTTPS.
    HttpsRedirect,
    /// The client is over the route's rate limit.
    RateLimit,
}

impl Intercepted {
    const ALL: [Self; 2] = [Self::HttpsRedirect, Self::RateLimit];

    /// Its value of the `reason` label.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HttpsRedirect => "https_redirect",
            Self::RateLimit => "rate_limit",
        }
    }
}

static GLOBAL: OnceLock<AppIngressMetrics> = OnceLock::new();

/// The process-wide per-app counters, shared by the proxy and the
/// collection loop.
pub fn global_app_metrics() -> &'static AppIngressMetrics {
    GLOBAL.get_or_init(AppIngressMetrics::new)
}

/// One app's counters since [`COUNTING_START_METRIC`].
#[derive(Debug)]
pub struct AppCounters {
    requests: AtomicU64,
    errors: AtomicU64,
    abandoned: AtomicU64,
    /// One count per [`Intercepted`].
    intercepted: [AtomicU64; Intercepted::ALL.len()],
    cut_off: AtomicU64,
    /// One count per bucket, not cumulative; the last is `+Inf`.
    latency: [AtomicU64; LATENCY_BUCKETS_MS.len() + 1],
    latency_sum_us: AtomicU64,
    since_unix_ms: u64,
    /// The last request, in nanoseconds since the registry was made.
    last_request: AtomicU64,
}

impl AppCounters {
    fn new(since_unix_ms: u64, last_request: u64) -> Self {
        Self {
            requests: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            abandoned: AtomicU64::new(0),
            intercepted: std::array::from_fn(|_| AtomicU64::new(0)),
            cut_off: AtomicU64::new(0),
            latency: std::array::from_fn(|_| AtomicU64::new(0)),
            latency_sum_us: AtomicU64::new(0),
            since_unix_ms,
            last_request: AtomicU64::new(last_request),
        }
    }

    fn record_latency(&self, elapsed: Duration) {
        // A bucket holds everything up to and including its bound, so 300.4
        // ms is over 300 ms and must not be rounded into that bucket.
        let bucket =
            LATENCY_BUCKETS_MS.partition_point(|bound| Duration::from_millis(*bound) < elapsed);
        self.latency[bucket].fetch_add(1, Ordering::Relaxed);
        let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        self.latency_sum_us.fetch_add(micros, Ordering::Relaxed);
    }

    /// Record that a response failed after its head was sent.
    pub fn record_cut_off(&self) {
        self.cut_off.fetch_add(1, Ordering::Relaxed);
    }
}

/// Namespace, then app name.
type Apps = HashMap<String, HashMap<String, Arc<AppCounters>>>;

/// Every app this node's ingress counts, at most [`MAX_INGRESS_APPS`].
#[derive(Debug)]
pub struct AppIngressMetrics {
    // A std lock: each critical section is a few map operations with no
    // `.await` inside, and the request path only takes the read side unless
    // the app is new. The maps are nested so a lookup borrows both names
    // instead of allocating a key for every request.
    apps: RwLock<Apps>,
    epoch: Instant,
}

impl Default for AppIngressMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl AppIngressMetrics {
    /// An empty set of counters.
    pub fn new() -> Self {
        Self {
            apps: RwLock::new(Apps::new()),
            epoch: Instant::now(),
        }
    }

    /// A tally for one request, which counts nothing until
    /// [`AppTally::begin`] names its app.
    pub fn tally(&self) -> AppTally<'_> {
        AppTally {
            metrics: self,
            app: None,
            waiting_since: None,
        }
    }

    fn since_epoch(&self, now: Instant) -> u64 {
        u64::try_from(now.saturating_duration_since(self.epoch).as_nanos()).unwrap_or(u64::MAX)
    }

    /// The counters of an app that got a request at `now`, making room for
    /// it if it's new.
    fn touch(&self, namespace: &str, app: &str, now: Instant) -> Arc<AppCounters> {
        let now = self.since_epoch(now);
        {
            let apps = self.apps.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(counters) = apps.get(namespace).and_then(|apps| apps.get(app)) {
                counters.last_request.fetch_max(now, Ordering::Relaxed);
                return Arc::clone(counters);
            }
        }
        let mut apps = self.apps.write().unwrap_or_else(PoisonError::into_inner);
        // Another request may have added it between the two locks.
        if !contains(&apps, namespace, app) && count(&apps) >= MAX_INGRESS_APPS {
            remove_longest_idle(&mut apps);
        }
        let counters = apps
            .entry(namespace.to_string())
            .or_default()
            .entry(app.to_string())
            .or_insert_with(|| Arc::new(AppCounters::new(unix_ms(), now)));
        counters.last_request.fetch_max(now, Ordering::Relaxed);
        Arc::clone(counters)
    }

    /// Start counting every app in `routed` that isn't counted yet, while
    /// there's room. Its first sample is then zero, so a later reader can
    /// tell "no requests" from "nobody was counting". It never evicts: an
    /// app without requests mustn't push out one that has some.
    fn start_counting(&self, routed: &BTreeSet<(String, String)>, now: Instant) {
        let now = self.since_epoch(now);
        let mut apps = self.apps.write().unwrap_or_else(PoisonError::into_inner);
        let mut room = MAX_INGRESS_APPS.saturating_sub(count(&apps));
        for (namespace, app) in routed {
            if room == 0 {
                break;
            }
            if contains(&apps, namespace, app) {
                continue;
            }
            apps.entry(namespace.clone())
                .or_default()
                .insert(app.clone(), Arc::new(AppCounters::new(unix_ms(), now)));
            room -= 1;
        }
    }

    /// Mayo samples for every counted app that has a route on this node
    /// (`routed`, as namespace and name) or had a request in the last
    /// [`IDLE_APP_AFTER`].
    pub fn samples(
        &self,
        node: &str,
        routed: &BTreeSet<(String, String)>,
        now: Instant,
    ) -> Vec<CollectedMetric> {
        self.start_counting(routed, now);
        let now = self.since_epoch(now);
        let idle_after = u64::try_from(IDLE_APP_AFTER.as_nanos()).unwrap_or(u64::MAX);
        let apps = self.apps.read().unwrap_or_else(PoisonError::into_inner);
        let mut samples = Vec::new();
        for (namespace, apps) in apps.iter() {
            for (app, counters) in apps {
                let idle = now.saturating_sub(counters.last_request.load(Ordering::Relaxed));
                if idle >= idle_after && !routed.contains(&(namespace.clone(), app.clone())) {
                    continue;
                }
                samples.extend(app_samples(namespace, app, node, counters));
            }
        }
        samples
    }
}

fn unix_ms() -> u64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}

fn contains(apps: &Apps, namespace: &str, app: &str) -> bool {
    apps.get(namespace)
        .is_some_and(|apps| apps.contains_key(app))
}

fn count(apps: &Apps) -> usize {
    apps.values().map(HashMap::len).sum()
}

fn remove_longest_idle(apps: &mut Apps) {
    let idle = apps
        .iter()
        .flat_map(|(namespace, apps)| {
            apps.iter().map(move |(app, counters)| {
                let last = counters.last_request.load(Ordering::Relaxed);
                (last, namespace, app)
            })
        })
        .min()
        .map(|(_, namespace, app)| (namespace.clone(), app.clone()));
    let Some((namespace, app)) = idle else {
        return;
    };
    if let Some(in_namespace) = apps.get_mut(&namespace) {
        in_namespace.remove(&app);
        if in_namespace.is_empty() {
            apps.remove(&namespace);
        }
    }
}

fn app_samples(
    namespace: &str,
    app: &str,
    node: &str,
    counters: &AppCounters,
) -> Vec<CollectedMetric> {
    // `app` is `namespace/app`, as on every other per-app series: the app
    // query filters on it.
    let labels = BTreeMap::from([
        ("app".to_string(), format!("{namespace}/{app}")),
        ("namespace".to_string(), namespace.to_string()),
        ("node".to_string(), node.to_string()),
    ]);
    let sample = |name: &str, value: f64| CollectedMetric {
        key: MetricKey::with_labels(name, labels.clone()),
        value,
    };
    let metric = |name: &str, value: u64| sample(name, value as f64);
    let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
    let mut samples = vec![
        metric(REQUESTS_METRIC, read(&counters.requests)),
        metric(ERRORS_METRIC, read(&counters.errors)),
        metric(ABANDONED_METRIC, read(&counters.abandoned)),
        metric(CUT_OFF_METRIC, read(&counters.cut_off)),
        sample(COUNTING_START_METRIC, counters.since_unix_ms as f64 / 1e3),
    ];
    for reason in Intercepted::ALL {
        let count = &counters.intercepted[reason as usize];
        let mut intercepted = metric(INTERCEPTED_METRIC, read(count));
        let label = ("reason".to_string(), reason.as_str().to_string());
        intercepted.key.labels.extend([label]);
        samples.push(intercepted);
    }
    let mut cumulative = 0;
    for (index, bucket) in counters.latency.iter().enumerate() {
        cumulative += read(bucket);
        let bound = LATENCY_BUCKETS_MS
            .get(index)
            .map_or_else(|| "+Inf".to_string(), |ms| (*ms as f64 / 1e3).to_string());
        let mut bucket = metric(LATENCY_BUCKET_METRIC, cumulative);
        bucket.key.labels.insert("le".to_string(), bound);
        samples.push(bucket);
    }
    samples.push(metric(LATENCY_COUNT_METRIC, cumulative));
    samples.push(sample(
        LATENCY_SUM_METRIC,
        read(&counters.latency_sum_us) as f64 / 1e6,
    ));
    samples
}

/// What becomes of one request, counted against its app.
///
/// The proxy's handler owns it. If hyper drops the handler because the
/// client went away, Rust drops the tally with it, and `Drop` counts the
/// request as abandoned. No return path has to remember to.
#[derive(Debug)]
pub struct AppTally<'a> {
    metrics: &'a AppIngressMetrics,
    app: Option<Arc<AppCounters>>,
    waiting_since: Option<Instant>,
}

impl AppTally<'_> {
    /// Name the app the request is for.
    pub fn begin(&mut self, namespace: &str, app: &str) {
        self.app = Some(self.metrics.touch(namespace, app, Instant::now()));
    }

    /// The ingress is answering this request itself, on purpose: it says
    /// nothing about the app.
    pub fn intercept(&mut self, reason: Intercepted) {
        if let Some(app) = self.app.take() {
            app.intercepted[reason as usize].fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The request is going to the app now. Its latency runs from here, so
    /// a client that uploads slowly doesn't make the app look slow.
    pub fn start_waiting(&mut self) {
        self.waiting_since = Some(Instant::now());
    }

    /// The app's counters, for the part of the response that outlives the
    /// handler.
    pub fn app(&self) -> Option<Arc<AppCounters>> {
        self.app.clone()
    }

    /// The client gets an answer with this status.
    pub fn answered(mut self, status: StatusCode) {
        let Some(app) = self.app.take() else {
            return;
        };
        app.requests.fetch_add(1, Ordering::Relaxed);
        if status.is_server_error() {
            app.errors.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(since) = self.waiting_since {
            app.record_latency(since.elapsed());
        }
    }
}

impl Drop for AppTally<'_> {
    fn drop(&mut self) {
        // `answered` and `leave_out` take the app, so what's left is a
        // request nobody answered. Before `start_waiting` the client gave up
        // on its own upload, not on the app.
        if let Some(app) = self.app.take()
            && self.waiting_since.is_some()
        {
            app.abandoned.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routed(apps: &[&str]) -> BTreeSet<(String, String)> {
        apps.iter()
            .map(|app| ("shop".to_string(), app.to_string()))
            .collect()
    }

    /// One app's value of `name`, with the bucket bound if it has one.
    fn value(samples: &[CollectedMetric], app: &str, name: &str, le: Option<&str>) -> Option<f64> {
        let app = format!("shop/{app}");
        samples
            .iter()
            .find(|sample| {
                sample.key.name.as_str() == name
                    && sample.key.labels["app"] == app
                    && sample.key.labels.get("le").map(String::as_str) == le
            })
            .map(|sample| sample.value)
    }

    fn answer(metrics: &AppIngressMetrics, app: &str, status: StatusCode) {
        let mut tally = metrics.tally();
        tally.begin("shop", app);
        tally.start_waiting();
        tally.answered(status);
    }

    #[test]
    fn a_5xx_is_a_request_and_an_error_and_a_4xx_only_a_request() {
        let metrics = AppIngressMetrics::new();
        answer(&metrics, "web", StatusCode::OK);
        answer(&metrics, "web", StatusCode::NOT_FOUND);
        answer(&metrics, "web", StatusCode::BAD_GATEWAY);
        let samples = metrics.samples("n1", &routed(&[]), Instant::now());
        assert_eq!(value(&samples, "web", REQUESTS_METRIC, None), Some(3.0));
        assert_eq!(value(&samples, "web", ERRORS_METRIC, None), Some(1.0));
        assert_eq!(
            value(&samples, "web", LATENCY_BUCKET_METRIC, Some("+Inf")),
            Some(3.0)
        );
    }

    #[test]
    fn every_metric_has_the_prefix_that_makes_a_query_ask_every_node() {
        let metrics = AppIngressMetrics::new();
        answer(&metrics, "web", StatusCode::OK);
        for sample in metrics.samples("n1", &routed(&[]), Instant::now()) {
            let name = sample.key.name.as_str();
            assert!(name.starts_with(APP_METRIC_PREFIX), "{name}");
        }
    }

    #[test]
    fn a_request_without_an_app_counts_for_nobody() {
        let metrics = AppIngressMetrics::new();
        metrics.tally().answered(StatusCode::NOT_FOUND);
        assert!(
            metrics
                .samples("n1", &routed(&[]), Instant::now())
                .is_empty()
        );
    }

    #[test]
    fn an_intercepted_request_is_neither_an_answer_nor_abandoned() {
        let metrics = AppIngressMetrics::new();
        let mut tally = metrics.tally();
        tally.begin("shop", "web");
        tally.intercept(Intercepted::RateLimit);
        tally.answered(StatusCode::TOO_MANY_REQUESTS);
        let samples = metrics.samples("n1", &routed(&[]), Instant::now());
        let intercepted = |reason: Intercepted| {
            samples
                .iter()
                .find(|sample| {
                    sample.key.name.as_str() == INTERCEPTED_METRIC
                        && sample.key.labels["reason"] == reason.as_str()
                })
                .map(|sample| sample.value)
        };
        assert_eq!(intercepted(Intercepted::RateLimit), Some(1.0));
        assert_eq!(intercepted(Intercepted::HttpsRedirect), Some(0.0));
        assert_eq!(value(&samples, "web", REQUESTS_METRIC, None), Some(0.0));
        assert_eq!(value(&samples, "web", ABANDONED_METRIC, None), Some(0.0));
    }

    #[test]
    fn a_dropped_request_is_abandoned_only_while_the_app_was_working() {
        let metrics = AppIngressMetrics::new();
        let mut uploading = metrics.tally();
        uploading.begin("shop", "web");
        drop(uploading);
        let mut waiting = metrics.tally();
        waiting.begin("shop", "web");
        waiting.start_waiting();
        drop(waiting);
        let samples = metrics.samples("n1", &routed(&[]), Instant::now());
        assert_eq!(value(&samples, "web", ABANDONED_METRIC, None), Some(1.0));
        assert_eq!(value(&samples, "web", REQUESTS_METRIC, None), Some(0.0));
    }

    #[test]
    fn a_latency_on_a_bound_is_within_it_and_one_just_over_is_not() {
        let metrics = AppIngressMetrics::new();
        let counters = metrics.touch("shop", "web", Instant::now());
        counters.record_latency(Duration::from_millis(300));
        counters.record_latency(Duration::from_micros(300_001));
        counters.record_latency(Duration::from_secs(60));
        let samples = metrics.samples("n1", &routed(&[]), Instant::now());
        let bucket = |le| value(&samples, "web", LATENCY_BUCKET_METRIC, Some(le));
        assert_eq!(bucket("0.2"), Some(0.0));
        assert_eq!(bucket("0.3"), Some(1.0));
        assert_eq!(bucket("0.4"), Some(2.0));
        assert_eq!(bucket("10"), Some(2.0));
        assert_eq!(bucket("+Inf"), Some(3.0));
        assert_eq!(
            value(&samples, "web", LATENCY_COUNT_METRIC, None),
            Some(3.0)
        );
        let sum = value(&samples, "web", LATENCY_SUM_METRIC, None).unwrap();
        assert!((sum - 60.600_001).abs() < 1e-9, "{sum}");
    }

    #[test]
    fn a_routed_app_with_no_requests_reports_zero() {
        let metrics = AppIngressMetrics::new();
        let samples = metrics.samples("n1", &routed(&["web"]), Instant::now());
        assert_eq!(value(&samples, "web", REQUESTS_METRIC, None), Some(0.0));
        assert!(value(&samples, "web", COUNTING_START_METRIC, None) > Some(1.7e9));
    }

    #[test]
    fn one_app_too_many_drops_the_longest_idle() {
        let metrics = AppIngressMetrics::new();
        let start = Instant::now();
        for index in 0..MAX_INGRESS_APPS {
            let at = start + Duration::from_secs(index as u64);
            metrics.touch("shop", &format!("app-{index}"), at);
        }
        // app-0 is the oldest by name, but it's just had a request.
        let now = start + Duration::from_secs(MAX_INGRESS_APPS as u64);
        metrics.touch("shop", "app-0", now);
        metrics.touch("shop", "new", now);

        let apps = metrics.apps.read().unwrap();
        assert_eq!(count(&apps), MAX_INGRESS_APPS);
        assert!(contains(&apps, "shop", "app-0"));
        assert!(contains(&apps, "shop", "new"));
        assert!(!contains(&apps, "shop", "app-1"));
    }

    #[test]
    fn a_routed_app_with_no_requests_never_evicts_one_that_has_some() {
        let metrics = AppIngressMetrics::new();
        let now = Instant::now();
        for index in 0..MAX_INGRESS_APPS {
            metrics.touch("shop", &format!("app-{index}"), now);
        }
        let samples = metrics.samples("n1", &routed(&["quiet"]), now);
        assert_eq!(value(&samples, "quiet", REQUESTS_METRIC, None), None);
        assert_eq!(value(&samples, "app-0", REQUESTS_METRIC, None), Some(0.0));
    }

    #[test]
    fn an_idle_app_is_exported_while_it_has_a_route() {
        let metrics = AppIngressMetrics::new();
        answer(&metrics, "web", StatusCode::OK);
        let later = Instant::now() + IDLE_APP_AFTER;
        assert!(metrics.samples("n1", &routed(&[]), later).is_empty());
        let samples = metrics.samples("n1", &routed(&["web"]), later);
        assert_eq!(value(&samples, "web", REQUESTS_METRIC, None), Some(1.0));
    }
}
