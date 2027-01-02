# Mayo: Embedded Metrics Store

**Component:** Mayo (Metrics store + Built-In Alerts)
**Binary:** Embedded in Bun (the single-node agent)
**Status:** Partly shipped. Collection, Parquet storage, rollups and the four built-in node alerts ship; the sections marked planned don't.
**Reconciled against:** not reconciled at a named release; an earlier pass reconciled it with the shipped code, and §10.3 was checked against 0.3.4 (#2515)
**Sketches:** tiered retention in §3.2, §3.4, §4.4, §5.3, §5.8, the planned tests in §10.3
**Whitepaper Reference:** Section 15

---

## 1. Overview

Mayo is Reliaburger's embedded, per-node metrics store. It provides a metrics pipeline -- collection, storage, querying, and alerting -- with zero configuration required. Every Bun instance runs a Mayo store that:

- **Auto-collects** node infrastructure metrics (CPU, memory, disk, network) and per-process metrics (CPU, memory) for every running instance.
- **Stores data locally** as flat Parquet files (`metrics_NNNNNN.parquet`), queried with **DataFusion SQL**, and prunes them by a single `retention_days` window.
- **Pushes 1-minute rollups** to the Raft leader over the reporting transport, so the leader can serve a coarse cluster view. (A tree of council parents, each holding part of the cluster, is planned (#364); today every node reports straight to the leader.)
- **Evaluates built-in threshold alert rules** (metric, operator, threshold, duration), with webhook, Slack, and PagerDuty notification.

The result is a batteries-included metrics store embedded in the single Bun binary, with no external database and no configuration for the common case.

A note on this document: the storage engine is **Parquet + DataFusion SQL**, not a custom Gorilla/ULID TSDB, and the internal query language is **SQL** (DataFusion over Parquet), not PromQL. SQL is internal: the HTTP metrics API takes a metric name, a time range and an app, never SQL (the one route that accepts SQL, `/v1/logs/sql`, is for logs). Several capabilities are now wired: outbound Prometheus scraping of `[[metrics.scrape_targets]]`, cross-council query fan-out and merge, ingress request/response counters, and rollup retention pruning. Others the original design imagined -- remote-read federation, tiered downsampling, PromQL alert expressions, per-app alert tuning -- remain **not wired into a running system** and are each flagged below with **Status: planned -- not yet implemented.**

---

## 2. Dependencies

### Internal Components

| Component | Relationship |
|-----------|-------------|
| **Bun** (node agent) | Host process. Bun's collection loop samples node and per-process metrics (via the `sysinfo` crate) into the local Mayo store, drives the periodic flush to Parquet, runs the alert evaluation loop, and drives retention/disk-pressure pruning. |
| **Council** (Raft consensus group) | Each worker node pushes a 1-minute `NodeRollup` to the Raft leader over the reporting transport (the council-parent tree is planned, #364). The leader stores rollups in a separate rollup store, served at `/v1/metrics/rollup` and `/v1/metrics/cluster`. **Cross-council query fan-out and merge is implemented**: `/v1/metrics/cluster` fans out across council voters and sums their rollups, and `/v1/metrics/app` fans out to the nodes running the app (see §5.5). |
| **Brioche** (web UI) | Queries Mayo over the internal HTTP API (`/v1/metrics*`) for dashboard rendering. |
| **Relish** (CLI) | `relish` queries the per-app metrics endpoint over HTTP. |
| **Mustard** (gossip) | Provides cluster membership and node identity, used (with Raft metrics) to find the leader a node reports rollups to. |
| **Meat** (scheduler) | Provides the app-to-node placement map. The `/v1/metrics/app` endpoint uses it to fan single-app queries out to the nodes running the app and sum the results. |
| **Wrapper** (ingress proxy) | **Implemented.** The proxy maintains a process-global `IngressMetrics` counter (total, per-status-class, in-flight); Bun's collection loop folds `global_ingress_metrics().snapshot()` into the time series as `ingress_requests_total`, `ingress_responses_Nxx`, and `ingress_requests_in_flight`. It also counts requests, errors and latency per app (§5.1). Per-route series aren't collected. |

### External Interfaces

| Interface | Direction | Status |
|-----------|-----------|--------|
| Webhook notifications | Outbound | **Shipped.** Alert notifications dispatched to generic HTTP, Slack, or PagerDuty destinations. |
| Prometheus remote-read API | Inbound | **Status: planned -- not yet implemented.** There is no `remote_read` endpoint. |
| Prometheus scrape endpoint (`/metrics` exposition) | Inbound | **Status: planned -- not yet implemented.** Mayo does not expose its data in Prometheus exposition format. |
| Application `/metrics` scraping | Outbound (node-local) | **Implemented.** An app that declares `metrics = { port, path }` (or imports `prometheus.io/*` annotations) is scraped by each node on its own running instances every `app_scrape_interval_secs` (default 10), at the instance's container IP (loopback for process workloads), up to 16 at a time with a per-request timeout. Samples are labelled `app` (`namespace/app`), `namespace`, `instance` and `node` (an app's own clashing label becomes `exported_<name>`), histograms are stored as `_bucket{le}`, `_sum` and `_count` series, and an `up` gauge per instance records whether the scrape worked (`src/mayo/scrape.rs`). Separately, `[[metrics.scrape_targets]]` scrapes fixed URLs every `scrape_interval_secs`, tagged with the target's `job`. |

---

## 3. Architecture

### 3.1 Per-Node Storage (No Central Database)

Each node stores its own metrics locally. There is no central metrics database. This design means:

- Metrics storage scales linearly with cluster size.
- There is no single bottleneck or point of failure for metrics.
- A node failure loses only that node's local historical data (the 1-minute rollups the leader holds provide a coarse cluster-level view).
- No inter-node replication of raw metric data is required.

```
┌──────────────────────────────────────────────────────────────────┐
│  Node (Bun)                                                      │
│                                                                  │
│  ┌──────────────────────────┐                                    │
│  │ Collection loop (sysinfo)│  node CPU/mem/disk/net,            │
│  │  every collection_interval│  per-process CPU/mem               │
│  └────────────┬─────────────┘                                    │
│               ▼                                                  │
│       ┌────────────────────────────────┐                         │
│       │        Mayo store              │                         │
│       │  in-memory buffer ─flush─▶      │                         │
│       │  metrics_NNNNNN.parquet files   │                         │
│       │  queried via DataFusion SQL     │                         │
│       │  (buffer ∪ on-disk Parquet)     │                         │
│       └───────────────┬────────────────┘                         │
│                       │                                          │
│           ┌───────────┼─────────────┐                            │
│           ▼           ▼             ▼                            │
│   Local SQL query  Rollup push   Retention prune                 │
│   (/v1/metrics*)   to council    (retention_days;               │
│                    parent        disk-pressure)                  │
└──────────────────────────────────────────────────────────────────┘
```

Inserts land in an in-memory buffer. Bun flushes it every ten minutes, or at the next 10-second collection tick once it holds 10,000 rows (50,000 in 0.3.5, which cost about 50 MiB of Bun memory on a busy 3-node cluster, #2663) (`METRICS_FLUSH_INTERVAL` and `METRICS_FLUSH_ROWS` in `src/mayo/flush_schedule.rs`), and once more on a graceful shutdown; after a failed flush only the interval retries. Until 0.3.5 it flushed every minute, and on an idle appliance that was about 0.55 GB of device writes a day for 6 KB files (#2587). Queries read the buffer, so the longer interval hides nothing from them; what it costs is a crash (not a shutdown) losing up to ten minutes of samples instead of one. The rollup store follows the same rule (`ROLLUP_FLUSH_INTERVAL`, `ROLLUP_FLUSH_ROWS`), checked once a minute. On flush the buffer becomes an Arrow `RecordBatch`, is written to a new `metrics_NNNNNN.parquet` file, and dropped from memory. The write goes to a `.mayo-pending-*` temporary file, which is synced and renamed into place, and the directory is synced. The directory's own entry in its parent is synced on a store's first flush and again only when the flush had to create the directory, not on every flush (#2587), so a steady-state flush is two fsyncs; `MayoStore::new` deletes any such file a crash left behind, since nothing else would (the size cap doesn't count it). Rollup files are written the same way. A rollup flush whose directory sync fails removes the file it just renamed, reports the failure and keeps its rows for the next flush: a rename that isn't synced can vanish in a power cut, and a file left in place would count those rows twice until the retry. A filesystem that can't sync directories at all (`EINVAL`, `ENOTSUP`, `ENOSYS`) isn't a failure. Queries see the Parquet files plus the unflushed buffer as a DataFusion `metrics` table (columns `timestamp UInt64`, `metric_name Utf8`, `labels Utf8` (a JSON object), `value Float64`) and run SQL over the union, streamed as §3.1.1 describes. A corrupt or truncated Parquet file is skipped with a log rather than failing the whole query.

#### 3.1.1 Streamed queries

Every read path streams (#377): `/v1/metrics` by name or `*`, `/v1/metrics/app/…`, SQL over metrics (`query_sql`, `query_sql_since`), the alert evaluator (`gather_latest_values`), the rollup generator, `relish top`, the council's rollup store (every `/v1/metrics/rollup`, `/v1/metrics/cluster` and autoscaler query, plus `hydrate_seen_windows` at startup), on the local and the object-store backend alike. None of them loads files up front.

- **The table.** `src/mayo/scan.rs` defines `ParquetTable`, a DataFusion `TableProvider` over a list of sources (local paths, or bucket keys with their sizes) and the buffer. Building a session only lists file names. When a query runs, its single partition reads one source at a time, in listing order, then the buffer, so at most one file's decoded batches are held by the scan at once.
- **Pushdown.** The table accepts every filter as `Inexact`. From the filters DataFusion pushes, `ScanBounds` derives an inclusive `timestamp` range and a set of `metric_name`s: `=`, `<`, `<=`, `>`, `>=`, `BETWEEN`, `IN`, `AND`, and `OR` (as the hull of its sides). Anything else gives no bound. A row group whose footer statistics (min/max of `timestamp` and `metric_name`) can't overlap the bounds isn't decoded; a file with no admitted row group isn't read past its footer. DataFusion still applies the real filter on top, so pruning only has to be safe, never complete. `query_sql_since`'s `since` is one more lower bound.
- **Projection.** Only the columns a query uses are decoded (`SELECT DISTINCT metric_name` reads one column).
- **Object store.** A bucket object's footer is fetched with two range reads (the 8-byte tail, then the metadata), so an object the bounds rule out is never downloaded.
- **The source index.** A node wrote a file a minute (about 10,000 in seven days; since #2587 a file every ten minutes, about 1,000), and every query used to read every footer before deciding a file was out of range: the alert check every 30 s and the rollup worker every 60 s did that on every node (#2425). Each store now keeps a `SourceIndex` (`src/mayo/scan.rs`), an in-memory map from file path or bucket key to the file's `(min, max)` timestamp. A flush records the range of the batch it writes; any other file's range is recorded the first time its footer is read, so after a restart each footer is read once. A source the index places outside the query's time bounds isn't opened. Files never change once written, so an entry is never refreshed; pruning removes it, and prune itself takes a known file's newest timestamp from the index instead of its footer. The remote backend uses the same index keyed by object location, though each query still LISTs the prefix. Compacting minute files into hourly ones, which would bound the file count itself, is not done: it changes the on-disk layout and is a separate item.
- **Incremental aggregation.** DataFusion's filter, hash aggregate and top-k sort consume the stream as it arrives: an aggregate holds one accumulator per group, `ORDER BY … LIMIT n` holds `n` rows. Sessions use one target partition, because a repartition step after the scan reads ahead of its consumers and queued batches grew with the files read.
- **What still scales with history.** The list of file names a query starts from (a couple of hundred bytes per file). Answers no longer do (§3.1.2).

#### 3.1.2 Query bounds

Every read a caller drives has a row cap, a deadline and, where it lists names, a window (#2382):

| Read | Bound |
|---|---|
| `/v1/metrics?name=X` (`MayoStore::query`) | newest `ALL_QUERY_ROW_LIMIT` (10,000) rows, oldest first |
| `/v1/metrics?name=*`, `/v1/metrics?app=…`, `/v1/metrics/app/…` | 10,000 rows (`ALL_QUERY_ROW_LIMIT`, `APP_QUERY_ROW_LIMIT`); the per-app one defaults to the last 15 minutes |
| `/v1/metrics/summary`, `/v1/metrics/keys` | names with a sample in the last `METRIC_NAMES_WINDOW_SECS` (one hour) |
| `/v1/metrics/rollup?name=X` (`RollupStore::query_cluster_metric`) | newest 10,000 sums, oldest first |
| `/v1/metrics/rollup` (no name) | 10,000 rows |
| every query above, plus `query_sql`, the rollup and autoscaler aggregates | `QUERY_DEADLINE` (8 s), under the fan-out's 10 s wait |

Every read runs on a snapshot (#2449). `MayoStore::snapshot()` and `RollupStore::snapshot()` list the files and copy the unflushed buffer under the store's read guard, and the query methods live on the returned `MetricsSnapshot` and `RollupSnapshot`. Callers take the snapshot in one statement, so the guard is dropped before the query runs: tokio's `RwLock` is fair, and a guard held through a slow query stalls the collector's (or the aggregator's) write and every read queued behind it. The API handlers, the rollup worker and the alert check all query this way. On the council side the rollup store's write lock is taken only briefly: the report aggregator queues each `NodeRollup` for a separate ingest task (a bounded queue of 1,024; a full queue drops and counts), so its report loop never waits on the lock, and the flush task uses `rollup_store::flush_off_lock`, which freezes the buffer into a pending batch under the lock, writes the Parquet file without it, and drops the batch under the lock once written. Queries read a pending batch from memory, never its file, until then (#2443). The autoscaler (`src/cluster/orchestrate.rs`) takes one rollup snapshot per tick and runs one aggregate query per metric series its apps use, over the longest evaluation window, each app reading only the minutes inside its own (#2530); `relish top`'s local rows query a metrics snapshot too.

A query past its deadline is `MayoError::QueryRejected`, which the handlers answer with a 400 and the reason: the caller's range is the problem, and narrowing it helps where retrying doesn't. `hydrate_seen_windows` at startup has no deadline; it isn't a caller's query.

`tests/mayo_memory.rs` measures each path's peak heap with a counting allocator as history grows from one to four hours and fails if any grows by half. Golden snapshots recorded from the eager implementation (`src/mayo/snapshots/`) and a property test against an eager reference (`streamed_reads_match_the_eager_reader`) hold the answers identical.

### 3.2 Retention

**Status of the original three-tier design (10s full / 1-min downsampled / 1-hour archived, 24h/7d/90d): planned -- not yet implemented.** There is no downsampler, no archiver, and no tiered storage. What ships is a single flat retention window.

Retention is a single `retention_days` value (default **7**). Two paths prune Parquet files:

- `MayoStore::prune(before)` deletes any file whose **newest datapoint** is older than the cutoff. The newest timestamp is read from the file's Parquet row-group statistics, not the file's mtime, so a touched/copied file with old data is still pruned and a file with recent data is kept regardless of mtime.
- The disk-pressure task (`src/bun/disk_pressure.rs`) prunes oldest-first by file **mtime** when either `retention_days` has elapsed or `max_storage_mb` is exceeded (see §7.1). When an export destination is configured it exports a file before pruning it, and a tick whose export fails prunes nothing at all, so a broken destination holds both the cap and `retention_days` until an export succeeds. `relish wtf` reports that as `export-failing`.

### 3.3 Rollup Push to Council Members

**What ships:** each worker node runs a rollup worker (`src/mayo/rollup_worker.rs`) that, every `rollup_interval_secs` (default 60), generates a `NodeRollup` -- 1-minute (min, max, sum, count) aggregates of the local metrics -- and sends it to the Raft leader over the reporting transport (postcard-framed messages, `ReportingMessage::MetricsRollup`, not gRPC). The leader stores received rollups in a separate rollup store, exposed at `/v1/metrics/rollup` (this member's own data) and `/v1/metrics/cluster`.

Queries over these rollups, and over an app's samples on every node running it, fan out and merge; §5.5 says how.

**Also shipped:**

- **`rollup_retention_hours`.** Defaults to 24. Bun's disk-pressure loop calls `RollupStore::prune_expired` each tick to drop rollups older than this window (0 keeps all).

### 3.4 Prometheus-Compatible Remote-Read API

**Status: planned -- not yet implemented.** There is no `/v1/read` remote-read endpoint and no `/metrics` Prometheus-exposition endpoint. Mayo's data is reachable only through the `/v1/metrics*` JSON endpoints (see §5.7). External-Prometheus federation is future work.

---

## 4. Data Structures

### 4.1 Core Metric Types

These are the types the shipped collector, store, and alert engine use (`src/mayo/types.rs`).

```rust
use std::collections::BTreeMap;

/// A metric name (e.g. `node_cpu_usage_percent`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MetricName(pub String);

/// A metric key: name + a set of labels.
///
/// Labels live in a `BTreeMap` so the same metric with the same labels
/// always produces the same key regardless of insertion order. On storage
/// the labels are serialised to a JSON string (the `labels` Parquet column).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MetricKey {
    pub name: MetricName,
    pub labels: BTreeMap<String, String>,
}

/// A single metric data point.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    /// Seconds since Unix epoch (not milliseconds).
    pub timestamp: u64,
    pub value: f64,
}

/// The kind of metric. Note: only Gauge and Counter exist -- there are no
/// Histogram/Summary/Untyped kinds, because Mayo does not parse Prometheus
/// exposition into a running store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MetricKind {
    Gauge,
    Counter,
}
```

There is deliberately no `MetricDescriptor`, `TimeSeries`, `MetricId`, or interned label index: DataFusion plans over the Parquet columns directly, so Mayo carries no posting-list index of its own.

### 4.2 Rollup Types

The rollup worker and council rollup store use these (`src/mayo/rollup.rs`). One `NodeRollup` is generated per node per push interval and pushed to the council parent.

```rust
/// Min/max/sum/count aggregate of one metric series over the push window.
pub struct RollupAggregate {
    pub min: f64,
    pub max: f64,
    pub sum: f64,
    pub count: u64,
}

/// One (metric, labels, aggregate) entry within a NodeRollup.
pub struct RollupEntry { /* metric name, labels, RollupAggregate */ }

/// A node's 1-minute rollup, pushed to its council parent.
pub struct NodeRollup { /* node id, timestamp (secs), Vec<RollupEntry> */ }
```

**Status of tiered aggregates: planned -- not yet implemented.** There is no `RetentionTier`, `TierName`, `Compression` (Gorilla/zstd) enum, `AggregationRollup.counter_increase`, downsampler, or archiver. Rollups are a single 1-minute summary pushed to the council, not an on-disk downsampling tier.

### 4.3 Alert Data Structures

Alert rules are **threshold rules**, not PromQL expressions (`src/mayo/alert.rs`).

```rust
/// A threshold alert rule.
pub struct AlertRule {
    pub name: String,
    /// The metric name to check (matched against the latest value per name).
    pub metric_name: String,
    pub threshold: f64,
    pub operator: AlertOperator,   // GreaterThan | LessThan
    /// How long the breach must hold before firing.
    pub for_duration: Duration,
    pub severity: AlertSeverity,   // Warning | Critical  (no Info)
    pub description: String,
}

pub enum AlertOperator { GreaterThan, LessThan }
pub enum AlertSeverity { Warning, Critical }

/// State machine per rule: Inactive → Pending → Firing.
pub enum AlertState {
    Inactive,
    Pending { since: SystemTime },
    /// `missed`: evaluations in a row with no reading.
    Firing { since: SystemTime, missed: u32 },
}
```

A rule fires when the latest value for `metric_name` breaches `threshold` under `operator` continuously for `for_duration`. Evaluation is three-way, not two-way: a *missing* metric is not treated as "recovered" -- a firing alert whose telemetry goes stale stays firing until a genuine in-range reading resolves it or `MAX_MISSED_EVALUATIONS` (10) evaluations in a row pass without a reading (#2387), and a pending alert whose data vanishes drops back to inactive.

**Status: planned -- not yet implemented:** expression (PromQL) rules with `expr`; the `Info` severity; per-app suppression/tuning (`AlertOverride`, `is_builtin`, `app_overrides`); and the `!=`/`>=`/`<=`/`==` operators (only strict `>` and `<` exist).

Notification destinations are plain config structs (`AlertDestination` in `src/config/node.rs`): `dest_type` (`"webhook"` | `"slack"` | `"pagerduty"`), `url`, an optional `severity` filter list, and an optional HMAC `secret`.

### 4.4 On-Disk Format

**Status of the block/WAL/Gorilla/ULID design below: planned -- not yet implemented.** There is no WAL, no memory-mapped head chunk, no ULID blocks, no posting-list index, no Gorilla encoding, and no `downsampled/`/`archived/` directories.

What actually lands on disk is a flat directory of self-describing Parquet files:

```
<storage.metrics>/                 # default /var/lib/reliaburger/metrics
├── metrics_000000.parquet
├── metrics_000001.parquet
├── metrics_000002.parquet
└── ...
```

Each file is one flush of the in-memory buffer, written with Arrow's `ArrowWriter`. Every file carries the same schema:

| Column | Arrow type | Meaning |
|--------|-----------|---------|
| `timestamp` | `UInt64` | seconds since Unix epoch |
| `metric_name` | `Utf8` | e.g. `node_cpu_usage_percent` |
| `labels` | `Utf8` | the label `BTreeMap` serialised as a JSON object |
| `value` | `Float64` | the sample value |

File names come from a counter seeded one past the highest existing `metrics_NNNNNN.parquet`, so a restart resumes numbering instead of clobbering a previous run. Parquet's own column compression is the only compression applied -- there is no zstd wrapper managed by Mayo. Retention deletes whole files (§3.2); there is no sample-level tombstoning.

---

## 5. Operations

### 5.1 Auto-Collection

Bun's collection loop samples metrics at `collection_interval_secs` (default 10) via the cross-platform `sysinfo` crate (`src/mayo/collector.rs`). It works on Linux and macOS without cgroup/`/proc`-specific code. Every sample carries whatever labels the collector attaches; there is no automatic `node`/`instance` label injection.

**Per-node metrics** (9 gauges, no labels):

| Metric | Source |
|--------|--------|
| `node_cpu_usage_percent` | `sysinfo` global CPU usage, 0–100 across all cores |
| `node_memory_used_bytes` | `sysinfo` used memory: `MemTotal` − `MemAvailable` on Linux; app + wired + compressed (Activity Monitor's "Memory Used") on macOS |
| `node_memory_total_bytes` | `sysinfo` total memory (`MemTotal` on Linux, `hw.memsize` on macOS) |
| `node_disk_used_bytes` | sum over all disks |
| `node_disk_total_bytes` | sum over all disks |
| `node_network_rx_bytes` | sum over all interfaces |
| `node_network_tx_bytes` | sum over all interfaces |
| `node_network_rx_packets` | sum over all interfaces |
| `node_network_tx_packets` | sum over all interfaces |

Note: `node_memory_usage_percent` and `node_disk_usage_percent` (which the built-in alerts reference) are **not stored** -- they are derived on the fly at alert-evaluation time from the `used`/`total` pairs within one label set (see §5.6).

**Per-process metrics** (2 per running instance that has a PID, plus 3 throttling counters when its cgroup has the cpu controller):

| Metric | Source | Labels |
|--------|--------|--------|
| `process_cpu_percent` | The instance's cgroup `cpu.stat` `usage_usec` between two ticks, percent of one core (two busy cores read 200); without a readable cgroup, `sysinfo` process CPU | `app` = `"{namespace}/{app}"`, `pid` |
| `process_memory_bytes` | The instance's cgroup `memory.current`; without a readable cgroup, `sysinfo` process RSS | `app` = `"{namespace}/{app}"`, `pid` |
| `process_cpu_periods_total` | Counter: the cgroup's `cpu.stat` `nr_periods` (#2847) | as above |
| `process_cpu_throttled_periods_total` | Counter: `nr_throttled` | as above |
| `process_cpu_throttled_seconds_total` | Counter: `throttled_usec` / 10^6 | as above |

Instances without a PID are skipped. The cgroup is `/sys/fs/cgroup/reliaburger/{namespace}/{app}/{instance}` on Linux, so every process in the instance counts; runc's reported pid is its `runc run` launcher, which idles while the container works (#2722). A cgroup's first tick has no CPU sample, since CPU is the difference of two readings. The throttling counters are written from the first tick, and only when all three parse: a group without the cpu controller, an instance with no cgroup and a non-Linux node get no series and no log line. Their ratios are not stored. The throttled-period percent is `100 x increase(throttled periods) / increase(periods)` over the window read: `relish top` over the two newest samples, `relish metrics` as the derived `process_cpu_throttled_percent`, and the dashboard's `chart?kind=percent&over=` endpoint. The throttled-time ratio is the rate of `process_cpu_throttled_seconds_total`. Counters keep every window answerable from one set of rows; a stored per-tick ratio could only be averaged, which weighs an idle tick like a busy one. There are no restart or OOM metrics here, and no cgroup-derived limits.

**Histogram percentiles: implemented (#2848).** `relish metrics`, the per-app chart endpoint and the dashboard estimate a histogram's quantiles at read time from its stored `_bucket{le}` counters; nothing new is stored. `mayo::series::bucket_increases` turns each label set's cumulative counts into per-interval increases (a drop counts from zero, as in `rate()`), adds label sets that differ only outside `le` per instance and node, and `histogram_quantile` interpolates as Prometheus's [`histogram_quantile`](https://prometheus.io/docs/prometheus/latest/querying/functions/#histogram_quantile) does ([`BucketQuantile`](https://github.com/prometheus/prometheus/blob/main/promql/quantile.go)): linear within the bucket holding the rank, the highest finite bound for a rank in `+Inf`, the first bound when it's at or below zero, bucket counts forced monotonic. Where Prometheus answers NaN (no `+Inf` bucket, fewer than two buckets, no observations) or ±Inf (`q` outside 0 to 1), Reliaburger answers no value. Windows are not extrapolated to their edges. The overview shows p50, p95 and p99 of every instance's buckets added together over the newest interval (`sum by (le)`); `--name` shows them per instance over the whole `--since` window; `--quantile Q` (repeatable) chooses others; `-o json` carries `quantiles: [{q, value}]`. `GET /v1/metrics/app/{app}/{namespace}/chart?name=X&kind=quantile&q=Q` draws `X`'s `Q`-quantile per instance per scrape interval (400 without a `q` from 0 to 1), and the app page adds a "p99 Latency" chart when its latency histogram has buckets. Summaries have no buckets and get no percentiles.

**Latency against load: implemented (#2849).** A latency histogram's `+Inf` bucket counts the requests it timed, so one minute's bucket increases give that minute's request rate and its percentiles from the same observations; nothing else is lined up with it, and nothing new is stored. `mayo::load` cuts `bucket_increases` into whole minutes (`timestamp - timestamp % 60`, so nodes line up), adds an app's instances minute by minute, drops the window's partial first and last minutes, and groups minutes with requests into five equal-width rate bands from the quietest to the busiest, each band's quantiles from its minutes' buckets added together. `relish metrics APP --by-load` prints p50 and p99 per band (`--name` picks the histogram, `--quantile` the percentiles); the overview adds each histogram's observation rate (`rate`). The latency histogram is `http_request_duration_seconds`, else the first of the app's own whose name says duration or latency (`series::latency_histogram`). Each node's `/v1/diagnostics` sends every instance's latency minutes (`latency`, schema 4) for `relish wtf`'s `latency-knee` finding; the bounds travel as their `le` labels, since JSON has no infinity. The app page puts the requests chart beside the p99 chart, falling back to the histogram's `_count` rate when the app has no request counter.

**Job metrics: implemented (#684).** Array tasks and job singletons run in the task executor, outside the supervisor, so they have no instance status and no `process_*` samples. Instead each node's executor feeds a `JobTelemetry` (`src/mayo/job_metrics.rs`) every time the leader syncs it, with each run's live counters on that node, and the collection loop exports it. Labels are fixed: `namespace`, `definition` (job or array name), `profile` (a manifest's resource profile, `default` otherwise) and `node`, plus `le` on histogram buckets. A task index or run id is never a label, and a node keeps at most 1,024 label sets (the longest-idle set without running attempts goes first). A set with nothing running is exported for 15 minutes after its last activity (`IDLE_SERIES_AFTER`) and then left out of the samples; its totals stay, so the counters carry on if it runs again. Before this, every array a node had ever run was re-exported every 10 s: the 0.2.3 day run named each array afresh, and its metrics export grew from 6 to 42 MiB an hour over the day (#1417). The counters live on the node that ran the attempts, so a leader change doesn't reset them; a node restart does, like any Prometheus counter.

| Metric | Kind |
|--------|------|
| `job_attempts_started_total`, `job_tasks_succeeded_total`, `job_tasks_failed_total`, `job_task_retries_total` | Counters |
| `job_tasks_running` | Gauge: attempts holding a slot (busy executor slots for reusable runtimes) |
| `job_task_duration_ms_bucket{le}`, `job_task_duration_ms_count` | Cumulative final-attempt duration buckets, 1 ms to 16,384 ms plus `+Inf` |
| `job_cpu_percent`, `job_memory_bytes` | Gauges for the running attempts: each reusable executor's cgroup and each fresh runtime's cgroup on Linux (`cpu.stat` `usage_usec` deltas, `memory.current`); the process via `sysinfo` where the runtime has no cgroup |

An executor's cgroup holds its helper as well as its task groups, so the sample includes the helper's small overhead. `relish top` reads the same telemetry for its job rows.

**GPU metrics: none.** There is no `nvidia-smi` collection; no `*_gpu_*` metric is emitted.

**Ingress metrics: implemented.** The Wrapper proxy maintains a process-global `IngressMetrics` and Bun's collection loop emits `ingress_requests_total`, `ingress_responses_1xx`..`5xx`, and `ingress_requests_in_flight`.

Each ingress node also counts per app (`src/wrapper/app_metrics.rs`), labelled `app` (`namespace/app`), `namespace` and `node`:

| Metric | Meaning |
|---|---|
| `ingress_app_requests_total` | Requests that got an answer, from the app or from the ingress in its place |
| `ingress_app_errors_total` | The 5xx answers among them |
| `ingress_app_abandoned_total` | Requests whose client left while the app was working |
| `ingress_app_intercepted_total{reason}` | Requests the ingress answered itself before the app saw them, not in the requests: `https_redirect` or `rate_limit` |
| `ingress_app_cut_off_total` | Responses that failed after their head was sent |
| `ingress_app_request_duration_seconds_bucket{le}`, `_sum`, `_count` | Time from sending the request to the app until its response head, 5 ms to 10 s plus `+Inf` |
| `ingress_app_counting_start_time_seconds` | When this node began counting the app, in Unix seconds |

A node counts at most 256 apps; the next one replaces the app that's been idle longest. An app is exported while it has a route on the node, or for 15 minutes after its last request. WebSocket upgrades count as requests and aren't timed. An app query for these asks the nodes that serve ingress, since the one that served a request needn't run the app, and names each one that doesn't answer in `warnings`. Every node says over gossip whether its `[ingress]` is enabled (`DirectoryExtension::ingress`); one nobody has heard it from is asked, and a dead one counts by its last word, for a day. A query asks at most 64 nodes at a time. A query for anything else asks only the nodes that run the app, or every node when the one asked doesn't know where that is.

**Restarts: implemented.** `app_instance_restarts_total`, labelled `app`, `namespace`, `instance` and `node`, is each instance's restart count, the one `relish apps` shows.

**Log store drops: implemented.** Bun's collection loop emits `ketchup_log_lines_dropped_total`, the log lines the node's log store dropped since Bun started because its buffer was full (#2057). It's zero unless the store fell behind.

**Agent loop turns: implemented.** Bun times every turn of its agent loop by the `select!` branch that ran it (`snapshot`, `stop_wait`, `identity_signing`, `restart_step`, `state_sweep`, `follow_up`, `deploy_op`, `command`, `health_tick`) and its collection loop emits the histogram `bun_agent_loop_turn_seconds` as `_bucket{branch,le}` (bounds from 1 ms to 10 s, plus `+Inf`), `_sum{branch}` and `_count{branch}`. A branch that hasn't run yet emits nothing. The turn budget is 1 s (`src/bun/loop_meter.rs`, #351): `le="1"` against `le="+Inf"` is the share of turns within it. The V02 soak reads the histogram from `/v1/metrics` and fails a tier on any turn over the budget (`agent-loop-turn`, [releasing](../releasing.md)).

### 5.2 Prometheus Scraping

**Status: implemented (explicit targets); per-app auto-scrape planned.**

`src/mayo/scrape.rs` provides `parse_prometheus_text`, `scrape_endpoint` (an HTTP GET with a 5s timeout), and `scrape_once`, which Bun's scrape loop calls every `scrape_interval_secs` over the `[[metrics.scrape_targets]]` list -- each target's samples are ingested tagged with its `job`. A target that fails contributes nothing rather than failing the sweep, and an empty target list spawns no loop. Apps opt in with `metrics = {}` on the app spec (`port` defaults to the app's port, `path` to `/metrics`): the node running each instance scrapes it every `app_scrape_interval_secs` (node-wide, 10 by default), so the port needn't be published. An app's sample whose name the node writes itself (`is_reserved_metric_name`: the prefixes `node_`, `ingress_`, `ketchup_`, `bun_`, `mayo_`, `discovery_withdrawal_`, and the exact names `up`, `process_cpu_percent`, `process_memory_bytes`, the three CPU throttling counters, `process_cpu_throttled_percent` and the job metrics) is stored as `exported_<name>`, as a clashing target label is, so an app can't feed the node's alerts or charts (#2387). `[[metrics.scrape_targets]]` are operator config and keep their names. Every scrape, of an app or a static target, is capped at an 8 MiB body and 20,000 samples (`MAX_BODY_BYTES`, `MAX_SAMPLES_PER_SCRAPE` in `src/mayo/scrape.rs`; fixed constants, not settings). A scrape over either limit fails whole: nothing from it is stored, an app instance's `up` is 0, and Bun writes one line to stderr. Still **planned -- not yet implemented**: a per-app scrape interval, auto-detection of `/metrics` endpoints without the opt-in, and a scrape-timeout counter.

### 5.3 Downsampling

**Status: planned -- not yet implemented.** There is no downsampler and no archiver. Data is stored once as flat Parquet and pruned by age (§3.2). The two-stage full→downsampled→archived compaction described in earlier drafts does not exist.

### 5.4 Rollup Push to the Council

Every `rollup_interval_secs` (default 60) the rollup worker (`src/mayo/rollup_worker.rs`) reads the local Mayo store, generates a `NodeRollup` of 1-minute (min, max, sum, count) aggregates, and sends it to the Raft leader as a `ReportingMessage::MetricsRollup` over the reporting transport (postcard-framed, **not** gRPC or a bespoke TCP call). The worker still picks its parent with an FNV-1a hash of the node ID over a council list (`src/reporting/assignment.rs`), but the cluster runtime hands it a one-entry list holding only the current leader (`spawn_leader_target_maintainer` in `src/cluster/runtime.rs`), so every node reports to the leader. Spreading nodes over several council parents is planned (#364).

**Reassignment backfill: implemented.** When the council changes and a node's parent moves, the worker's next push is a backfill: the last five minutes as per-minute rollups (`RollupGenerator::generate_backfill`), each stamped with its own minute so the new parent's `(node, timestamp, part)` dedup makes re-sends idempotent. A failed send keeps the backfill request set and retries on the next tick; minutes older than the five-minute window stay only in the node's local store.

**Large rollups are split (#2426).** The reporting transport refuses frames over 1 MiB, and an entry is about 149 bytes, so a minute of more than about 7,000 series used to fail every send and silently drop the node from cluster queries. `split_to_fit` (`src/mayo/rollup_worker.rs`) cuts a minute into `NodeRollup` parts, numbered by `part` from 0, that each fit; the split depends only on the (sorted) entries, so a re-sent minute is cut the same way. A part refused as too large (one entry over the limit) doesn't start a backfill, which couldn't succeed either: the worker counts it in the node metric `mayo_rollups_refused_total` and sends the minute's other parts. After a restart the council seeds its dedup from the Parquet files, which don't record parts, so any part of a flushed minute counts as already ingested.

The council member stores received rollups in a rollup store and serves them at `/v1/metrics/rollup` and `/v1/metrics/cluster`. The per-query "data unavailable" gap annotation for a reassignment from earlier drafts is **planned -- not yet implemented**: `QueryWarning::DataUnavailable` is emitted today only when two aggregators return conflicting values for the same node and minute (§5.5).

### 5.5 Query Fan-Out

**Status: implemented.** The fan-out helpers in `src/mayo/query_fanout.rs` (`fan_out_app_query`, `fan_out_cluster_query`, and the merge functions) are now wired into the handlers:

- `/v1/metrics/app/{app}/{namespace}` resolves the app's nodes from the Meat placement map and fans the query out to each, merging the results (falling back to the local store when there's no placement). Each node answers with at most its newest `APP_QUERY_ROW_LIMIT` (10,000) rows; an answer at that limit adds `QueryWarning::Truncated { node_id, limit }`, on the fan-out and the local path alike (#2477). The merge sorts on `(timestamp, metric_name, labels)` and drops equal rows.
- `/v1/metrics/cluster` enumerates the Raft voters, maps each to its live membership address, and sums each member's `/v1/metrics/rollup/owned` after dropping duplicate worker contributions (falling back to local rollup data on a single node / no council).

Both the single-app path (`/v1/metrics/app`, via the Meat placement map) and the cluster-wide path (`/v1/metrics/cluster`, across council voters) fan out and merge, with a 10 s timeout on each member's whole answer (`src/bun/api/metrics.rs`).

`/v1/metrics/cluster` bounds (#2451): without `start` it reads the last hour (`CLUSTER_METRICS_DEFAULT_WINDOW_SECS`). Each member answers `/v1/metrics/rollup/owned` in pages of at most `OWNED_ROWS_PAGE` (10,000) contributions ending on a whole minute, with an `x-reliaburger-next-start` header while more remain; the entry node follows the pages up to `MAX_OWNED_ROWS` (200,000) per member. A member that refuses (past that total, or one minute larger than a page) is reported as `QueryWarning::QueryRefused { node_id, reason }`, the reason read from its error body; only a member that doesn't answer is `NodeUnresponsive`. The single-node fallback refuses the same ranges with a 400. A live member silent for the window's last `SILENT_AFTER_SECS` (five minutes, the backfill span) is `QueryWarning::NodeSilent { node_id, last_seen }` (#2536): the entry node takes the expected reporters from its remembered gossip members (`KnownMembers::live_since`, skipping any that joined within that span) and asks each council member's `/v1/metrics/rollup/reporters` for the newest window it holds from each node (`RollupStore::reporters`, kept on every ingest and seeded from the flushed files at startup). If any member doesn't answer that, nobody is named. The single-node fallback applies the same check to its own store. Top-N merge and annotations naming the nodes that didn't answer remain part of the planned design.

### 5.6 Alert Evaluation

The alert loop runs when `metrics.alerts_enabled` is set (default true), every `alerts.evaluation_interval_secs` (default **30**, not 15). Each tick, the loop reads the clock once and `gather_latest_values(store, now)` reads the metrics from 120 seconds before that instant onwards, keeps the newest reading per `(metric_name, labels)` series, drops any reading older than a 90-second freshness bound, derives the memory/disk usage percentages *within* a label set, then collapses to one value per metric name (freshest series wins, deterministic tie-break). The evaluator (`src/mayo/alert.rs`) applies each rule to that value.

**Built-in alert rules (4, always active, node-scoped):**

| Name | Metric | Condition | Duration | Severity |
|------|--------|-----------|----------|----------|
| `cpu_throttle` | `node_cpu_usage_percent` | `> 90` | 5 min | Critical |
| `oom_risk` | `node_memory_usage_percent` | `> 95` | 2 min | Critical |
| `memory_high` | `node_memory_usage_percent` | `> 85` | 10 min | Warning |
| `disk_high` | `node_disk_usage_percent` | `> 80` | 5 min | Warning |

The thresholds above are the defaults. Each node's `[alerts.thresholds]` (`cpu_throttle`, `oom_risk`, `memory_high`, `disk_high`; `config::node::AlertThresholds`) replaces them, and `builtin_rules(&thresholds)` formats each rule's description from its threshold, so an alert quotes the value its node used (#2757). `AlertsSection::validate`, run at startup and by `NodeConfig::validate`, refuses a threshold outside (0, 100] (NaN included) and a `memory_high` above `oom_risk`. The thresholds are per node, not council state: each Bun evaluates only its own node's series in its own store and sends its own webhooks, so no two nodes need to agree, as with `alerts_enabled`. The defaults moved from 85/70 to 95/85 in 0.3.6, when #2732's code lock put 2 GB soak nodes above 70% with nothing wrong. `node_memory_usage_percent` is `node_memory_used_bytes / node_memory_total_bytes`, and the collector's used bytes are `sysinfo`'s `used_memory()`, which on Linux is `MemTotal - MemAvailable`: reclaimable page cache counts as free, locked pages don't.

These are node-level rules against `node_*` metrics, not per-app rules: a rule on a `node_*` metric reads only series without an `app` label (#2387). The state machine is `Inactive → Pending → Firing`, with the stale-telemetry handling described in §4.3. A firing alert with no reading for `MAX_MISSED_EVALUATIONS` (10) evaluations in a row resolves, and its state is dropped. Bun hands each evaluation's transitions to `WebhookDispatcher::dispatch_all`; a semaphore shared by the dispatcher's clones lets at most `MAX_CONCURRENT_DISPATCHES` (8) deliveries run at once.

**Firing alerts survive a restart (#2478).** After any evaluation that produced a transition, Bun saves the firing instances (rule name, labels, firing-since in Unix seconds; `alert::FiringAlerts`) atomically to `<data dir>/alerts-firing.json`, and restores them at start-up before the first evaluation, skipping rules that no longer exist. A condition that cleared while Bun was down then produces its resolve on the first in-range reading. Pending state isn't kept: its timer restarting only delays a firing. A missing or unparseable file restores nothing. The file is node-local, not Raft state or a wire format.

Every rule fires on pressure, none on idleness. Up to 0.3.0 a fifth rule, `cpu_idle`, fired when node CPU stayed below 5 % for 30 minutes, labelled "possible zombie". An idle node isn't a fault: it's spare capacity, and it's what every new or quiet cluster looks like, so the rule turned healthy clusters `DEGRADED` in `relish status`, `relish wtf` and the dashboard. We dropped it in 0.3.1 ([#2171](https://github.com/reliaburger/reliaburger/issues/2171)).

**Per-app zombie detection: Status: planned -- not yet implemented.** A zombie is an app that holds a reservation and does no work, so the check belongs per app: instances whose CPU use stays far below their CPU reservation for a long window. A node has no reservation to waste, so this can't be a node rule. It's later work, not a built-in rule today.

**Custom / PromQL alert expressions: Status: planned -- not yet implemented.** There is no expression parser and no PromQL subset. Rules are the fixed threshold shape only; there is no `[[alert]]` TOML block, no `expr`, no range selectors, functions, or label matchers.

### 5.7 Alert Notification

When a rule transitions to `Firing` (or resolves), the webhook dispatcher (`src/mayo/webhook.rs`) builds a **provider-specific** body per destination and POSTs it. The endpoints Mayo itself exposes are the `/v1/metrics*` and `/v1/alerts` JSON endpoints; alert *delivery* is an outbound HTTP POST to the operator's destination.

**Generic (`dest_type = "webhook"`) payload:**

```json
{
  "version": "1",
  "alert": {
    "name": "cpu_throttle",
    "severity": "critical",
    "status": "firing",
    "message": "CPU usage above 90% for 5 minutes",
    "value": 95.3,
    "fired_at": 1700000000
  },
  "cluster": "prod",
  "timestamp": 1700000300
}
```

Note the real shape: `severity`/`status` are lowercase strings; `value` is the numeric metric value; `fired_at` and the top-level `timestamp` are **integer Unix seconds**, not RFC3339. There is **no** `labels` object and **no** `started_at` field. A resolve reuses the same schema with `status: "resolved"` and `fired_at: null`.

**Slack (`dest_type = "slack"`)** gets a `{ "attachments": [ ... ] }` body with a coloured bar (`danger` firing-critical, `warning` firing-warning, `good` resolved). **PagerDuty (`dest_type = "pagerduty"`)** gets an Events API v2 event (`routing_key` from `secret`, `event_action` `trigger`/`resolve`, a `dedup_key`, and a `payload` object on trigger). Posting one generic shape to all three would be silently dropped by Slack and PagerDuty, so each destination type is serialised to its own contract.

**Signing:** when a destination has a `secret`, the body is signed HMAC-SHA256 and the digest is sent as `X-Mayo-Signature-256: sha256=<hex>`. For PagerDuty the `secret` doubles as the routing key.

**Retry policy:** a delivery gets 3 attempts in all, with a 1 s wait after the first failure and a 5 s wait after the second (about 6 s of waiting, not counting request time); after the third failure the delivery is dropped with a log. There is no `mayo_alert_notification_failed_total` counter. Failure logs redact the URL to scheme+host so a Slack webhook path (which carries the secret) is never written to disk.

**Job runs (#684).** The leader also sends a built-in notification through the same dispatcher for every job run that ends with a failed task (`job_run_failed`) or whose outcome becomes unknown after its owner went quiet (`job_run_unknown_outcome`). It's a critical, firing-only alert with labels `job`, `namespace` and `run`, so each run is its own PagerDuty incident; nothing resolves it. The leader derives these from the replicated job state, not from task results (`src/bun/job_events.rs`), so a million-task run sends one. A new leader takes a silent first snapshot, so a leader change never re-announces retained runs; a run that finishes in the second before the change can go unannounced, and its outcome stays in the definition's history.

**HTTPS enforcement / `--allow-insecure-webhooks`: Status: planned -- not yet implemented.** HTTP webhook URLs are accepted; there is no scheme validation and no insecure-override flag.

### 5.8 Alert Suppression and Tuning Per-App

**Status: planned -- not yet implemented.** There is no per-app alert config (`[app.*.alerts]`), no suppression, and no threshold tuning. The four built-in rules are node-scoped and fixed; an operator cannot currently silence or retune them per app.

---

## 6. Configuration

All configuration is optional. The system operates with sensible defaults out of the box. The section is `[metrics]` (not `[mayo]`), with a separate `[alerts]` section; keys are integer `*_secs`/`*_days`/`*_mb`/`*_hours` values (there is no duration-string or byte-size parser here). Unknown keys are rejected (`deny_unknown_fields`).

### 6.1 Metrics Configuration (`[metrics]`)

```toml
[metrics]
# How often to collect node + process metrics (seconds). Default: 10.
collection_interval_secs = 10

# Days to retain metric Parquet files before pruning. Default: 7.
retention_days = 7

# How often to scrape Prometheus /metrics endpoints (seconds). Default: 30.
# Drives the scrape loop over [[metrics.scrape_targets]] (see §5.2).
scrape_interval_secs = 30

# Enable the built-in threshold alert loop. Default: true.
alerts_enabled = true

# [alerts.thresholds] sets the built-in rules' percentages (see §5.6):
# cpu_throttle = 90, oom_risk = 95, memory_high = 85 (at most oom_risk),
# disk_high = 80. Each must be above 0 and at most 100.

# Object-store URL for metric persistence. Empty = local filesystem.
# e.g. "s3://bucket/prefix" or "gs://bucket/prefix". Default: "".
# When set, flushed Parquet is written to (and queried from) the bucket, so
# metrics survive node loss. Retention is then the bucket's own lifecycle
# policy — the node-side `retention_days` prune applies only to local storage.
object_store_url = ""

# How often to push rollups to the council parent (seconds). Default: 60.
rollup_interval_secs = 60

# Intended rollup retention on council members (hours). Default: 24.
# Prunes rollups past this age on the disk-pressure tick (see §3.3).
rollup_retention_hours = 24

# Maximum local metrics Parquet storage (MB). Default: 1024. 0 = unlimited.
# When exceeded, files are pruned oldest-first (see §7.1). Bun refuses to
# start with a cap larger than the filesystem holding its data directory.
max_storage_mb = 1024

# Optional export destination for metrics Parquet files
# (local path, file://, s3://, gs://). Default: unset.
# export_path = "s3://bucket/metrics"
```

### 6.2 Scraping Configuration

**Status: partially implemented.** `scrape_interval_secs` now drives the scrape loop and `[[metrics.scrape_targets]]` declares the endpoints (see §5.2). Still absent: per-app `metrics`/`metrics_interval`, a `[metrics.scrape]` block, and a configurable sample limit (the 20,000-sample and 8 MiB caps are fixed constants, §5.2).

### 6.3 Alert Configuration (`[alerts]`)

```toml
[alerts]
# How often to evaluate the built-in rules (seconds). Default: 30.
# Rejected if zero (would panic tokio's interval timer at startup).
evaluation_interval_secs = 30

# Webhook / Slack / PagerDuty destinations. Repeatable.
[[alerts.destinations]]
type = "slack"                                   # "webhook" | "slack" | "pagerduty"
url = "https://hooks.slack.com/services/T/B/xxx"
severity = ["critical", "warning"]               # empty = all severities
# secret = "…"                                   # optional; HMAC key, or PagerDuty routing key

[[alerts.destinations]]
type = "pagerduty"
url = "https://events.pagerduty.com/v2/enqueue"
severity = ["critical"]
secret = "your-pagerduty-routing-key"
```

**Custom rules (`[[alert]]` with `expr`/`for`/`message`) and per-app suppression (`[app.*.alerts]`): Status: planned -- not yet implemented.** The four built-in threshold rules are fixed; there is no way to add, retune, or suppress rules from config today.

### 6.4 Aggregation Configuration

The push interval is `metrics.rollup_interval_secs` (§6.1). The consistent-hash assignment knob, per-tier rollup retention, and `max_rollup_size_bytes` from earlier drafts do **not** exist; `rollup_retention_hours` now prunes the rollup store on the disk-pressure tick (§3.3).

---

## 7. Failure Modes

### 7.1 Storage Exhaustion

**Trigger:** local metrics Parquet exceeds `max_storage_mb`, or `retention_days` elapses.

**Behaviour (`src/bun/disk_pressure.rs`):**

1. If `export_path` is set, un-exported Parquet files are shipped to the destination first (via `object_store`), and only files whose exact bytes are recorded in the export checkpoint become eligible for deletion.
2. Files are then pruned **oldest-first by mtime** when either they are past `retention_days` or total size exceeds `max_storage_mb`. The cap defaults to 1024 MB (#678); `max_storage_mb = 0` is an explicit opt-out, and then only the retention cutoff prunes.
3. Ingestion is never blocked; there is no in-memory ring-buffer degraded mode and no dedicated `mayo_storage_exhausted` alert.

**Recovery:** pruning is idempotent and runs each pressure check; once usage is back under the threshold nothing is deleted.

### 7.2 Aggregator Council Member Failure

Today the parent is always the current leader, so a reassignment is a leader change. The rollup worker keeps pushing to the last known parent and follows the new one. On a reassignment it backfills the last five minutes to the new parent as per-minute rollups, retrying until they're admitted (§5.4), so the new parent's history has no gap as long as the handoff took less than five minutes. **Still planned -- not yet implemented:** consistent-hash assignment (today's modulo hash can move many nodes when the council changes size) and per-query annotations for gaps older than the backfill window.

### 7.3 Stale Rollups

**Status: planned -- not yet implemented.** The council rollup store does not track a per-node last-seen timestamp, does not mark nodes `stale`, does not exclude stale data from responses, and emits no `mayo_aggregator_stale_node` metric.

### 7.4 Scrape Target Timeout

**Status: partially implemented.** The scrape loop (§5.2) is best-effort — a target that fails to respond contributes nothing that tick — but there is no dedicated scrape-timeout backoff or `mayo_scrape_timeout_total` counter yet.

### 7.5 Node Failure (Data Loss)

**Trigger:** A node crashes permanently, losing its local Mayo Parquet files.

**Behaviour:**

- All that node's local metric history is lost. This is an accepted trade-off of per-node storage.
- The leader retains the last rollups it received (a coarse 1-minute view); the cluster-wide query fan-out (§5.5) sums each council member's rollups, so that history is reachable through any voter.

**Mitigation for teams requiring durability:** set `export_path` so Parquet files are shipped to object storage before pruning. Remote-read federation into external Prometheus/Thanos is **planned -- not yet implemented**.

---

## 8. Security Considerations

### 8.1 Metrics Access Control

- **Internal API:** the `/v1/metrics*` and `/v1/alerts` routes require an authenticated token (`AnyToken` in `src/bun/authz.rs`); inter-node transports are secured by the Sesame PKI where mTLS is enabled.
- **Per-namespace isolation:** `/v1/metrics/app/{app}/{namespace}` enforces tenant scope via `authorize_scoped`, and every path/name segment that reaches SQL is escaped (single quotes doubled), so a scoped token cannot read another tenant's metrics and a crafted `?name=` cannot break out of the string literal. This is **shipped**, not future.
- **Prometheus remote-read auth: Status: planned -- not yet implemented** (there is no remote-read endpoint, §3.4).
- **Scrape limits / label scrubbing:** a scrape is capped at 8 MiB and 20,000 samples (`MAX_BODY_BYTES`, `MAX_SAMPLES_PER_SCRAPE` in `src/mayo/scrape.rs`), and one over either fails whole (§5.2). An app still chooses its own metric names and labels, apart from the names the node reserves (#2387); label scrubbing is planned -- not yet implemented.

### 8.2 Alert Webhook Authentication

- **HMAC signing (shipped):** when a destination has a `secret`, the body is signed HMAC-SHA256 and sent as `X-Mayo-Signature-256: sha256=<hex>`. For a PagerDuty destination the `secret` is the routing key.
- **TLS enforcement / `--allow-insecure-webhooks`: Status: planned -- not yet implemented.** HTTP webhook URLs are accepted; there is no scheme validation and no insecure-override flag. (Failure logs do redact the URL to scheme+host so a secret-bearing Slack path is not written to disk.)
- **Secret storage:** webhook secrets are read from the node's `[alerts.destinations]` config, held in memory by the dispatcher. They are **not** stored encrypted in Raft state.

---

## 9. Performance

**Reconciliation note:** the numbers in this section were derived for the planned Gorilla-encoded, tiered TSDB. The shipped store writes plain Parquet (Parquet's own column compression, no Gorilla) and holds the node + per-process metrics of §5.1 plus scraped and ingress series (no downsampled or archived tiers), with a scrape path but no remote-read endpoint. Treat the tables below as design *targets* for the planned system, not measurements of what ships.

### 9.1 Storage Footprint

At 10-second collection intervals with 100 apps per node, a busy node generates approximately:

| Component | Estimate |
|-----------|----------|
| Auto-collected metrics (100 apps x ~10 metrics x 8640 samples/day) | ~15MB/day (Gorilla-encoded) |
| Auto-collected node metrics (~15 metrics x 8640 samples/day) | ~0.2MB/day |
| Scraped application metrics (varies; estimate 500 series x 2880 samples/day at 30s) | ~10MB/day |
| Ingress metrics (estimate 50 routes x 5 metrics x 8640 samples/day) | ~3MB/day |
| Downsampled tier (all series, 1/6th sample count, +rollup fields) | ~8MB/day |
| Archived tier (all series, 1/360th sample count, +rollup fields) | ~0.5MB/day |
| **Total** | **~37-100MB/day** |

The whitepaper specifies **50-100MB/day per busy node** as the expected range, accounting for variance in application metric cardinality.

### 9.2 Query Latency Targets

| Query Type | Target | Mechanism |
|------------|--------|-----------|
| Single-app query (CPU for app.web, 3-10 nodes) | < 50ms | Fan out only to nodes running the app; parallel query; local index lookup |
| Cluster-wide query (top 10 CPU consumers, 10K nodes) | < 500ms | Fan out to 5-7 council aggregators; query pre-aggregated rollups |
| Local node query (single node's data, via CLI) | < 10ms | Direct local TSDB read, no network |
| Prometheus remote-read (single series, 1h range) | < 100ms | Direct TSDB read + protobuf serialisation |

### 9.3 Scrape Overhead

| Metric | Target |
|--------|--------|
| CPU overhead per scrape (per instance) | < 0.5ms of CPU time |
| Memory overhead per scrape target | ~4KB (connection buffer) + parsed samples |
| Network overhead per scrape (100 metrics) | ~5KB (Prometheus exposition format is compact) |
| Concurrent scrape goroutines per node | Capped at 50 (to avoid overwhelming the node) |

### 9.4 Aggregation Overhead

| Metric | Target |
|--------|--------|
| Rollup generation (per node, per push) | < 5ms CPU |
| Rollup payload size (100 apps) | ~10-50KB (serialised protobuf) |
| Council aggregator memory (rollups from 2000 nodes, 24h 1-min retention) | ~200MB |
| Cluster-wide query merge (5 aggregator results) | < 50ms |

---

## 10. Testing Strategy

**Reconciliation note:** the subsections below describe tests for the planned system (tier transitions, aggregation accuracy, Prometheus/PromQL compatibility, scraping). The shipped tests instead cover: Parquet flush/reopen/prune (by data timestamp, not mtime), SQL-injection escaping, concurrent query-during-flush, corrupt-file skipping, the collector's metric names and labelling, the alert state machine (including stale-telemetry handling), and per-provider webhook serialisation. Read what follows as the target test matrix for the planned features, not the current suite.

### 10.1 Retention Tier Transitions

**Unit tests:**

- Verify that full-resolution samples are correctly aggregated into `AggregationRollup` values (min, max, sum, count, counter_increase).
- Verify that counter resets within an aggregation window are handled correctly (`counter_increase` should reflect the total increase including resets).
- Verify that the downsampler processes exactly the closed time window and does not include samples from the next window.
- Verify that the archiver correctly aggregates 60 one-minute rollups into one one-hour rollup.

**Integration tests:**

- Ingest 2 hours of synthetic metrics at 10-second intervals. Verify that after 1 minute, the downsampled tier contains the expected rollups. Verify that after 1 hour, the archived tier contains the expected rollups.
- Advance the clock past the full-tier retention (24h). Verify that full-resolution blocks are pruned. Verify that downsampled data is still available.
- Advance the clock past the downsampled retention (7d). Verify that downsampled blocks are pruned. Verify that archived data is still available.
- Verify that `max_storage` enforcement correctly triggers emergency pruning.

### 10.2 Aggregation Accuracy

**Unit tests:**

- Generate `NodeRollup` payloads with known values. Push to a mock aggregator. Query and verify that `sum()`, `avg()`, `max()`, `min()` produce mathematically correct results.
- Verify that aggregation is commutative and associative: the result of merging partial aggregations from 5 aggregators should equal the result of aggregating all data at once.

**Integration tests:**

- Deploy a test cluster with 5 nodes. Generate deterministic metrics on each node (known CPU values). Query `sum(app_cpu_usage_seconds_total)` via the cluster-wide path and verify it equals the sum of individual node values.
- Kill a council aggregator mid-query. Verify that the query returns partial results with a warning annotation rather than failing entirely.
- Reassign nodes to a new aggregator and verify the 5-minute backfill produces continuous data.

### 10.3 Alert Firing Verification

**Unit tests:**

- Verify that an alert with `for = "5m"` transitions from `Inactive` -> `Pending` -> `Firing` after exactly 5 minutes of continuous threshold breach.
- Verify that a momentary dip below threshold during the `for` period resets the alert to `Inactive`.

**Integration tests:**

- Configure a webhook notification destination. Trigger an alert. Verify that the webhook receives the expected JSON payload with correct labels, severity, and timestamps.

**Planned, with custom alert rules (#1773).** The shipped rules are four fixed node rules (`default_rules` in `src/mayo/alert.rs`) with no per-app overrides, so these tests wait for that work: per-app suppression and threshold tuning, a per-app memory alert, an OOM-kill alert with no `for` duration, and a command that lists active alerts.

### 10.4 Prometheus Compatibility Tests

- Scrape a test app that exposes all 4 Prometheus metric types (counter, gauge, histogram, summary). Verify correct parsing and storage.
- Query Mayo via the Prometheus remote-read API using an external Prometheus instance. Verify that data round-trips correctly.
- Evaluate each supported PromQL function and operator against known data sets and compare results with a reference Prometheus implementation.

### 10.5 Scraping Tests

- Deploy an app with a `/metrics` endpoint. Verify that scraping begins automatically within one collection interval.
- Deploy an app without a `/metrics` endpoint. Verify that no scrape errors are logged and no scrape metrics are created.
- Deploy an app with a non-standard metrics path (`metrics = "/prom/metrics"`). Verify that the override is respected.
- Set `metrics = false` for an app. Verify that no probing occurs.
- Deploy an app whose `/metrics` endpoint takes 10 seconds to respond. Verify timeout handling and backoff behaviour.

---

## 11. Prior Art

### 11.1 Prometheus

[Prometheus](https://prometheus.io/) is the de facto standard for cloud-native metrics. Its TSDB design (described in [Fabian Reinartz's Prometheus TSDB design doc](https://fabxc.org/tsdb/)) is the primary inspiration for Mayo's on-disk format: block-based storage, Gorilla-style chunk encoding, and posting-list label indexes.

**What we borrow:** Prometheus data model (metric name + labels + samples), exposition format (for scraping), PromQL expression language (subset), remote-read API protocol.

**What we do differently:** Prometheus requires a central server that scrapes all targets and stores all data. At scale, this becomes a bottleneck requiring complex federation, sharding (Cortex, Thanos), or hierarchical federation. Mayo embeds the TSDB in every node, eliminating the central server entirely. There is no "Prometheus server" to operate, scale, or secure.

### 11.2 Thanos

[Thanos](https://thanos.io/tip/thanos/design.md/) extends Prometheus with a sidecar model that uploads blocks to object storage, enabling long-term retention and global querying across multiple Prometheus instances. Thanos Query fans out to multiple Thanos Store instances, similar to Mayo's query fan-out.

**What we borrow:** The concept of hierarchical query fan-out and deduplication of overlapping data from multiple sources.

**What we do differently:** Thanos requires deploying and operating multiple components (Sidecar, Store, Query, Compactor, Ruler) alongside Prometheus. Mayo provides equivalent functionality (per-node storage, hierarchical querying, downsampling/compaction, alert evaluation) in a single embedded component with no external dependencies or object storage.

### 11.3 VictoriaMetrics

[VictoriaMetrics](https://docs.victoriametrics.com/) is a high-performance TSDB that can serve as a long-term remote-write destination for Prometheus. Its architecture favours a centralized (or clustered) storage model with excellent compression and query performance.

**What we borrow:** Aggressive compression techniques and the emphasis on low storage overhead per sample.

**What we do differently:** VictoriaMetrics is a standalone database that must be deployed and operated separately. Mayo is embedded and requires no separate deployment. VictoriaMetrics uses a centralized storage model; Mayo uses fully distributed per-node storage.

### 11.4 Cortex

[Cortex](https://cortexmetrics.io/) provides horizontally scalable, multi-tenant Prometheus-compatible storage. It uses a complex microservices architecture (Distributor, Ingester, Querier, Store Gateway, Compactor) backed by object storage and a key-value store.

**What we borrow:** The concept of query fan-out to multiple storage backends, and the awareness that central Prometheus does not scale.

**What we do differently:** Cortex solves the scaling problem by adding complexity (many microservices, external dependencies). Mayo solves it by distributing storage to the edge (every node) and using hierarchical aggregation for cluster-wide queries, requiring zero additional infrastructure.

### 11.5 InfluxDB

[InfluxDB](https://www.influxdata.com/) is a general-purpose TSDB with a custom query language (InfluxQL/Flux). It uses a Time-Structured Merge Tree (TSM) storage engine.

**What we borrow:** The concept of configurable retention policies with automatic downsampling, and the tiered storage model.

**What we do differently:** InfluxDB is a standalone database with its own query language. Mayo uses the Prometheus data model and PromQL (which operators already know), and is embedded rather than standalone.

### 11.6 Summary of Design Decisions

| Decision | Prior art approach | Mayo approach | Rationale |
|----------|--------------------|---------------|-----------|
| Data model | Prometheus labels+samples (universal) | name + label map + f64 sample, stored as Parquet columns | Simple, columnar, queryable with a standard engine |
| Query language | PromQL (Prometheus), InfluxQL (InfluxDB) | **DataFusion SQL** (not PromQL) | Reuse a mature embedded SQL engine over Parquet; no PromQL parser to build or maintain |
| Storage topology | Central server (Prometheus), sharded cluster (Cortex/VM) | Per-node, no central DB | Eliminates operational complexity; scales linearly; no SPOF |
| Cluster-wide queries | Scatter-gather all instances (Thanos), query sharded cluster (Cortex) | Hierarchical aggregation via council | Bounds fan-out at O(council_size) not O(cluster_size) |
| Deployment | Separate infrastructure (all) | Embedded in Bun binary | Zero operational overhead; batteries-included philosophy |
| Long-term retention | Object storage (Thanos, Cortex) | Local tiered downsampling + optional federation | No external storage dependency; federation available for teams that want it |

---

## 12. Libraries & Dependencies

### 12.1 Rust Crates

| Crate | Purpose | Notes |
|-------|---------|-------|
| `datafusion` | SQL query engine over Parquet | Executes queries against the on-disk Parquet blocks. Parquet read/write support ships with DataFusion, so there is no separate arrow/parquet dependency. Mayo's query language is DataFusion SQL, not PromQL. |
| `object_store` | Block storage abstraction | Reads and writes Parquet blocks behind a single interface over a local path, `file://`, `s3://`, or `gs://`. |
| `prometheus-parse` | Prometheus exposition parsing | Parses `text/plain` `/metrics` scrape responses (with `# HELP`, `# TYPE`, and metric lines) into samples. |
| `postcard` | Rollup serialisation | Encodes `NodeRollup` payloads pushed node-to-council over TCP. |
| `axum`/`hyper` | HTTP server | Serves the `/v1/metrics*` and `/v1/alerts` JSON endpoints. (No remote-read or `/metrics` exposition endpoint -- planned.) |
| `sysinfo` | Node + process metrics | Cross-platform CPU/memory/disk/network sampling; works on Linux and macOS without cgroup/`/proc` code. |
| `tokio` | Async runtime | Drives the scrape scheduler, query fan-out, rollup push, and compaction background tasks. Already used by Bun. |
| `reqwest` | HTTP client | Scrapes application `/metrics` endpoints and delivers webhook notifications. |

### 12.2 Build Considerations

All dependencies are compiled into the single Bun binary. There are no runtime dependencies on external libraries. The `sled`-vs-`rocksdb` label-index question is **moot**: there is no custom label index. DataFusion plans directly over the Parquet columns, and `object_store` abstracts local/`file://`/`s3://`/`gs://` storage behind one interface.

---

## 13. Open Questions

**Reconciliation note:** several questions below assume the planned Prometheus/PromQL/Gorilla design and are moot for what ships. There is no PromQL implementation (§13.1) -- the query language is DataFusion SQL and alerts are threshold rules; the remote-read/federation questions (§13.2) presuppose an endpoint that does not exist (§3.4); and the `sled`/`rocksdb` index-backend question (§13.4) is moot because there is no custom label index. They are retained as design history.

### 13.1 PromQL Completeness Level

**Question:** How complete should the PromQL implementation be?

**Current plan:** Implement the subset described in Section 5.6 (instant/range selectors, common aggregations, `rate`/`irate`/`increase`/`delta`/`histogram_quantile`, arithmetic/comparison/logical operators). This covers the vast majority of real-world alert rules and dashboard queries.

**Deferred:** Subquery syntax (`metric[1h:5m]`), `label_replace()`, `label_join()`, `predict_linear()`, `holt_winters()`, `absent()`, `absent_over_time()`, `scalar()`, `vector()`, recording rules. These can be added incrementally based on user demand.

**Risk:** Teams migrating from Prometheus may have complex alert expressions that use unsupported functions. Mitigation: Mayo logs a clear error at config load time identifying the unsupported function, and the Prometheus remote-read API allows teams to continue using full PromQL in their external Prometheus.

### 13.2 Federation API Design

**Question:** Should Mayo expose a Prometheus-compatible federation endpoint (`/federate`) in addition to the remote-read API?

**Arguments for:** The `/federate` endpoint is simpler to configure in Prometheus (just another scrape target) and is widely understood. Many teams use federation today.

**Arguments against:** The remote-read API is more capable (supports time-range queries, not just instant snapshots) and is the modern Prometheus recommendation for cross-cluster data access. Supporting both increases API surface.

**Current leaning:** Implement remote-read first (higher value, more capable). Add `/federate` if user demand warrants it. The implementation cost is low (it is essentially a query + exposition format serialisation).

### 13.3 Exemplar Support

**Question:** Should Mayo support Prometheus exemplars (trace-ID-annotated samples)?

**Arguments for:** Exemplars bridge the metrics-to-traces gap. If Reliaburger ever adds distributed tracing, exemplars would allow clicking from a latency spike on a dashboard to the specific trace.

**Arguments against:** Reliaburger does not currently include a tracing component. Exemplar support adds storage and API complexity for a feature that has no consumer today.

**Current leaning:** Defer. Design the storage format to be extensible (reserve a field in the chunk encoding for per-sample metadata), but do not implement exemplar ingestion or query until a tracing component is designed.

### 13.4 Index Storage Backend

**Question:** Use `sled` (pure Rust) or `rocksdb` (C++ FFI) for the label index?

**Arguments for sled:** Pure Rust, simpler build, no C++ dependency, aligns with the "single binary, minimal dependencies" philosophy.

**Arguments for rocksdb:** Battle-tested at scale, superior write amplification characteristics, well-understood performance profile. Used by Prometheus (via LevelDB family), VictoriaMetrics, and many production TSDBs.

**Current leaning:** Start with `sled` for development velocity and build simplicity. Benchmark under realistic workloads (100 apps, 30s scrape interval, 10s collection interval, 24h of data). Switch to `rocksdb` if `sled` does not meet performance targets. The label index interface will be abstracted behind a trait to allow backend substitution.

### 13.5 Histogram and Summary Aggregation

**Question:** How should histogram and summary metrics be aggregated in the downsampled and archived tiers?

**Problem:** Prometheus histograms are composed of multiple counter series (`_bucket`, `_sum`, `_count`). Downsampling each bucket independently is correct for `histogram_quantile()` computation. Prometheus summaries (pre-computed quantiles) cannot be meaningfully aggregated across time windows or instances -- this is a known limitation of the Prometheus data model.

**Current plan:** Downsample histogram `_bucket`, `_sum`, `_count` series independently (preserving the ability to compute quantiles over longer time ranges). For summaries, store only the latest value in each aggregation window (since quantiles cannot be aggregated). Document this limitation.

### 13.6 Cross-Cluster Query

**Question:** Should Mayo support querying across multiple Reliaburger clusters?

**Current plan:** Out of scope for v1. Teams that need cross-cluster metrics should federate each cluster's data into a shared Thanos/Cortex instance via the remote-read API. A future "multi-cluster Brioche" could aggregate across clusters at the UI layer.
