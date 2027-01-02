# Eyes Everywhere

In Chapter 6, we built a per-node metrics database. Arrow for columnar storage, DataFusion for SQL queries, Parquet for persistence. Every node collects system metrics, scrapes Prometheus endpoints, and stores everything locally. That works brilliantly for a single node. You query `localhost:9117/v1/metrics` and get exactly what you need.

But what happens when you have 500 nodes? Or 5,000? "Show me total CPU usage across the cluster" means hitting every single node's API, waiting for every response, and merging the results. That's O(N) fan-out. At scale, it's slow, fragile, and creates thundering-herd problems when someone refreshes the dashboard.

We need a way to answer cluster-wide questions without talking to every node. That's hierarchical metrics aggregation.

## The insight: partial aggregates

The trick is that most cluster-wide queries don't need raw data points. "Total CPU usage" needs a sum. "Peak memory" needs a max. "Average request latency" needs a sum and a count (to compute the average). You can pre-compute these aggregates on each node and ship the summaries instead of the raw samples.

A 1-minute window of CPU measurements might contain 6 samples (one every 10 seconds). Instead of shipping all 6 values, you ship one rollup: min=23.5, max=67.2, sum=285.3, count=6. From that rollup, the receiver can compute any standard aggregate without seeing the original data. The sum of sums is the total sum. The min of mins is the global min. The max of maxes is the global max. And the sum of sums divided by the sum of counts is the global average.

This is the same idea behind pre-aggregation in Prometheus recording rules and in Thanos/Cortex downsampling. We just bake it into the architecture.

## The two-tier tree

Here's the architecture. It mirrors the reporting tree from Chapter 7:

```
Worker nodes (hundreds or thousands)
    │
    │  Push 1-minute rollups every 60 seconds
    │  (deterministic assignment: hash(node_id) % council_size)
    ▼
Council members (3-7 nodes)
    │
    │  Store rollups in a separate RollupStore
    │  Answer cluster-wide queries from rollup data
    ▼
Query client (Brioche UI, relish CLI, API consumer)
    Fans out to council members only (3-7 requests, not 5,000)
```

The fan-out for a cluster-wide query is bounded by the council size, regardless of how many worker nodes exist. A 5-node council serves a 50-node cluster and a 5,000-node cluster with the same query latency.

## Rollup types

Let's start with the data model. A rollup captures the statistical summary of a metric over one time window:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RollupAggregate {
    pub min: f64,
    pub max: f64,
    pub sum: f64,
    pub count: u32,
}
```

`Copy` is the right derive here. This is a 28-byte value type (three `f64`s and one `u32`). Passing it by value is cheaper than passing a reference. Rust's `Copy` trait marks types that can be duplicated by just copying bytes, no `clone()` needed. Numbers, booleans, and small structs of copyable fields qualify.

Each rollup entry preserves the metric identity, so the aggregator can answer label-filtered queries:

```rust
pub struct RollupEntry {
    pub metric_name: String,
    pub labels: BTreeMap<String, String>,
    pub aggregate: RollupAggregate,
}
```

And a `NodeRollup` bundles all entries from one node for one time window:

```rust
pub struct NodeRollup {
    pub node_id: NodeId,
    pub timestamp: u64,        // start of the 1-minute window
    pub entries: Vec<RollupEntry>,
}
```

A typical node running 10 apps produces roughly 20-30 rollup entries per minute (system metrics plus per-app metrics). The serialised `NodeRollup` fits comfortably under 5 KB. Even with 2,000 nodes pushing to a single council member, that's about 10 MB per minute. Easily manageable.

## Generating rollups

The `RollupGenerator` sits on each node. Every 60 seconds, it queries the local `MayoStore` for the previous *complete* minute and rolls it up with a GROUP BY query:

```rust
pub async fn generate(&self, store: &MayoStore, now: u64) -> Result<NodeRollup, MayoError> {
    // Align the window end down to a minute boundary, then step back one
    // window. `now - (now % 60)` is the start of the current minute; the
    // completed window we roll up is the one before it.
    let aligned_end = now - (now % DEFAULT_ROLLUP_WINDOW_SECS);
    let start = aligned_end.saturating_sub(DEFAULT_ROLLUP_WINDOW_SECS);
    self.window_rollup(store, start, aligned_end).await
}
```

There's a second entry point, `generate_backfill`, which produces the last five minutes as five separate one-minute rollups. It matters during reassignment. More on that shortly.

Why align? Two nodes ticking a few seconds apart would otherwise stamp the same data with different `timestamp`s, and the council couldn't tell a re-sent window from a genuinely new one, so it couldn't deduplicate. Aligning to a minute boundary gives every node the same `(node, window)` key for the same minute.

Alignment has a consequence worth spelling out, because it bit us in a test. The generator rolls up the minute *before* the one it's pushing in, never the current (incomplete) one. So a metric only appears in a rollup once its whole minute has closed. Our first cluster test seeded a single sample at `now - 30` and asserted the leader ingested it. That passed... about half the time. If the test happened to run in the first half of a wall-clock minute, `now - 30` landed in the previous (closed) minute and got rolled up. If it ran in the second half, `now - 30` was still inside the *current* minute, the previous minute was empty, and the leader dutifully ingested rollups with zero entries forever. Delivery worked perfectly every run; the data simply wasn't in the window the generator asked for. The fix was to seed a sample into each complete minute the worker might roll up, not one at a fixed offset that only sometimes lands in a closed window. The lesson: when you test a time-windowed pipeline, seed your fixtures relative to the window boundaries the code actually queries, not relative to "now".

Under the hood, `query_window_aggregates` runs this SQL through DataFusion:

```sql
SELECT metric_name, labels,
       MIN(value), MAX(value), SUM(value), COUNT(*)
FROM metrics
WHERE timestamp >= {start} AND timestamp < {end}
GROUP BY metric_name, labels
```

DataFusion handles the columnar aggregation efficiently. We're leveraging the same query engine from Chapter 6, just with a GROUP BY instead of a raw SELECT.

### A Rust pattern: `saturating_sub`

Notice `now.saturating_sub(window)` instead of `now - window`. In Rust, unsigned integer subtraction panics on underflow in debug builds and wraps in release builds. Neither is what you want. `saturating_sub` clamps the result to zero, which is the correct behaviour when `now` is smaller than the window size (for instance, just after the node started). This is one of those Rust habits that prevents subtle bugs: use saturating arithmetic for any subtraction on unsigned integers where the result might logically be negative.

## Storing rollups on the council

When a council member receives a `NodeRollup` (via the reporting transport), it ingests the data into a `RollupStore`. This is a separate store from the node's local `MayoStore`, with a different Arrow schema:

```
timestamp (u64) | node_id (utf8) | metric_name (utf8) | labels (utf8)
| min_val (f64) | max_val (f64) | sum_val (f64) | count_val (u32)
```

Eight columns instead of four. The extra columns capture the originating node and the aggregate statistics. The `RollupStore` follows the same buffer-flush-query pattern as `MayoStore`: insert into an in-memory buffer, periodically flush to a Parquet-backed RecordBatch, query via DataFusion SQL.

We could have reused `MayoStore` with synthetic metric names like `rollup_cpu_min`. But that would pollute the local metric namespace and make queries awkward. A separate store with its own schema keeps things clean. The Arrow/DataFusion infrastructure is cheap to instantiate -- the real cost is in the data, not the bookkeeping.

## Wiring into the reporting tree

The reporting tree already sends `StateReport` messages from workers to council members. We extend the `ReportingMessage` enum with one new variant:

```rust
pub enum ReportingMessage {
    Report(StateReport),
    Ack { node_id: NodeId },
    MetricsRollup(NodeRollup),   // new
}
```

The `ReportAggregator` already handles `Report`. We add a case for `MetricsRollup`:

```rust
ReportingMessage::MetricsRollup(rollup) => {
    if Self::report_identity_ok(&peer, &rollup.node_id)
        && let Some(tx) = &self.rollup_tx
        && tx.try_send(rollup).is_err()
    {
        self.rollups_dropped += 1;
        // ...and say so in Bun's log, at 1, 2, 4, 8... drops
    }
    false
}
```

`peer` is the node id the connection's mTLS certificate proves, and `report_identity_ok` refuses a rollup that claims to be from anyone else. Without that check node X could send a rollup for node Y, poisoning Y's metrics and pre-claiming Y's dedup keys so Y's real rollups were dropped as duplicates.

The first version of this arm ingested inline: `store.write().await.ingest(&rollup)`. That looks harmless, since `ingest` only appends to a buffer. The `await` is the problem ([#2443](https://github.com/reliaburger/reliaburger/issues/2443)). This one `select!` loop handles every state, capability and readiness report the leader receives, and three other tasks held the rollup store's lock across slow work: the autoscaler and the metrics API across DataFusion queries, and the flush task across a Parquet write. While the aggregator waited for the write lock, no report was processed, its 16-slot admission queue filled, and workers were refused. Report handling depended on query latency.

So rollups leave the loop. When `run` starts it spawns an ingest task that owns the write side of the store and reads a bounded `mpsc` queue of 1,024 rollups; the arm above only `try_send`s into it. `try_send` never waits: if the queue is full the rollup is dropped and counted, and the worker's five-minute backfill after a failed push covers most such gaps. When `run` returns it drops the sender, and the task ingests whatever is still queued and ends, because `recv()` returns `None` once every sender is gone. The other two holders changed as well. Queries now read a snapshot taken in one statement (see [Watching Everything](06-watching-everything.md)), and the flush task calls `rollup_store::flush_off_lock`, which takes the write lock only to freeze the buffer into a pending batch and again to drop it once the file is written; the Parquet write itself runs with no lock held, and queries read the pending batch from memory until then. `a_report_is_published_while_the_rollup_store_is_locked` holds a read guard on the store, sends a rollup and then a report, and expects the report published within 500 ms and the rollup ingested once the guard is dropped. Measured on a debug build with six hours of rollups from three nodes (360 files), the autoscaler's five-minute aggregate took 9 ms (33 ms for the first, which reads every footer once) and a flush 9 ms: the stall was a structural bug before it was a slow one.

The enum used to have one more variant, `AggregatedReport { reports: HashMap<NodeId, StateReport> }`, for a council member forwarding its workers' reports to the leader. It carried many nodes' reports, so it couldn't be bound to one certificate, and the aggregator stored every report in it unchecked. Production never sent it (every worker reports straight to the leader), but any authenticated peer could, and keep a dead node "fresh" or inject endpoints for it. We deleted it in 0.2.1. If the two-level tree is ever built, the forwarding message comes back with council-peer authentication rather than trust.

So the rollup path is one match arm. The existing transport handles framing, serialisation, and delivery, and the existing assignment logic routes rollups to the aggregator (today, the leader). No new transport layer needed.

## The RollupWorker

On each node, a `RollupWorker` runs as a separate spawned task with its own 60-second interval. It's separate from the `ReportWorker` (which sends `StateReport` every 1-5 seconds) because the data source, interval, and message type are all different. Combining them in one event loop would just add complexity.

The worker watches for council membership changes via a `watch` channel. When the assignment changes (because a council member joined or left), it sets a flag to backfill on the next tick: instead of the usual single rollup, it sends the previous five minutes so the new aggregator can answer queries immediately, rather than having a 5-minute gap.

```rust
fn update_parent(&mut self) {
    let council = self.council_rx.borrow().clone();
    let new_parent = assign_parent_address(&self.node_id, &council);

    if new_parent != self.parent_address {
        self.send_extended = true;
    }
    self.parent_address = new_parent;
}
```

### The backfill that keyed itself out of existence

Our first backfill was one message: a single rollup covering the whole 300 seconds, stamped at `aligned_end - 300`. Compact, obvious, wrong. Can you see the problem? Every minute boundary is a multiple of 60, and so is 300 — so the backfill's timestamp was *always* a key some ordinary rollup had already claimed.

That one stamp broke both directions of reassignment. Reassigned back to an aggregator you'd pushed to before? Its `(node, timestamp)` dedup saw a key it already held and dropped the entire backfill, including the four minutes it had genuinely never received. Reassigned to a fresh aggregator? It accepted the 5-minute blob happily, but the old aggregator still served its own 1-minute rows for the same span, and the cluster query merge summed both. The same minute counted twice, and a five-minute sum sat on a single timestamp where every consumer (the autoscaler included) expected one minute's worth.

The fix wasn't cleverer dedup. It was making the data honest: `generate_backfill` emits five ordinary one-minute rollups, each stamped at its own minute start — exactly the keys the ordinary ticks would have used. Now dedup does the right thing with no new logic at all: an aggregator that already holds a minute drops that minute and keeps the rest. The worker clears its backfill flag only after every send succeeds; a partial failure re-sends some minutes next tick, and idempotent keys make the re-send free.

We deliberately did *not* add a "window length" field to `NodeRollup`. The reporting messages cross the wire as postcard, where enum discriminants and struct layouts are part of the wire format: a new field means a new protocol generation, and nodes of different generations refuse to talk to each other at all. Five sends of the unchanged type cost a few extra kilobytes once per reassignment and keep the wire format stable. When a schema is pinned, change the *usage*, not the shape.

That leaves the old and new aggregators both holding the same minutes. Rather than teach them to hand history over, the cluster query keeps each worker's identity until after it has removed duplicates, as we'll see in "Two merge strategies" below.

### Switching it on

Everything above was true of the library long before it was true of the running system. The July 2026 review found the `RollupWorker` was never spawned, the aggregator's rollup store was hardcoded to `None`, and `/v1/metrics/cluster` returned "no rollup store configured" — permanently. The chapter you just read described machinery with the ignition wires cut.

The wiring itself is small, which is rather the point. The cluster runtime now creates the rollup store on every node (cheap when empty — only the leader's aggregator ever receives rollups to put in it, and running it everywhere means a leadership change needs no start/stop dance), hands it to the aggregator, spawns a `RollupWorker` per node against the local Mayo store, and exposes the store to the API. Three connections, maybe forty lines. The reason it took a whole review to notice they were missing is that every component *worked* — in its own unit tests, against its own fakes.

And here's the lesson that pays for the whole exercise. The moment the wired path first ran end-to-end, it panicked. Not our code — DataFusion's. `/v1/metrics/cluster` defaulted its time range to `timestamp <= u64::MAX`, and DataFusion 45's filter-selectivity estimator computes the cardinality of that interval: the full unsigned domain, `u64::MAX` values, then adds one. In a debug build, that's an overflow panic in the middle of physical planning; in a release build it wraps silently and the planner carries on with a garbage estimate. Four handlers had the same `unwrap_or(u64::MAX)` default, all now clamped to `i64::MAX`.

No unit test ever caught it because unit tests pass polite little timestamps like `1000`, and nothing exercised the open-ended default until a real endpoint served a real store. "Library-only" doesn't just mean features you can't use — it means bugs that haven't been allowed to happen yet.

The same "polite little inputs" blind spot hid a nastier one. Those cluster-metric queries build their SQL with `format!`, dropping the caller's metric name straight into `WHERE metric_name = '{name}'`. The name arrived from `/v1/metrics/rollup?name=…` — attacker-controlled — so `x' OR '1'='1` turns a scoped lookup into a full-table scan across every tenant's metrics, and worse constructions are possible. The fix is the boring one: the same `escape_sql_literal` that doubles quotes for the per-node store now guards the rollup queries too. The lesson is that a query engine you drive with string concatenation is a SQL-injection surface whether the strings come from a user form or a metrics label — parameterise or escape every interpolated value, not just the ones that look dangerous.

### Capacity, honestly

The same wiring pass fixed the other zeroed field: `StateReport.resource_usage` used to be all zeroes, which would have made the Phase-2 scheduler's bin-packing arithmetic an elaborate way of dividing by zero. Reports now carry the node's schedulable capacity (system totals from `sysinfo`, minus the `[resources]` reservation — a config section that was parsed and ignored until now) and per-instance usage.

One honesty note baked into the field docs: "used" is the sum of *requested* resources across running instances, not measured consumption. Requests are what the scheduler must respect when placing new work — a node with 4000m capacity and 3000m requested has 1000m to offer, however idle the workloads are right now. Measured consumption is Mayo's job, and it flows through the rollups above. Two numbers, two purposes; conflating them is how you end up with schedulers that overcommit a node because its workloads happened to be quiet during the measurement window.

In 0.2.8 the two numbers finally sit side by side where people look. `relish status` prints a `capacity` line (`cpu 61% allocated (147 of 240 cores)`: the requests, from these reports, via `GET /v1/cluster/capacity`) and, just below it, a `usage` line (`cpu 34% (busiest node-7 81%)`: what Mayo measured, with the newest sample's age as proof the pipeline is still running). `relish nodes` gives the same split per node, in its `CPU`/`MEM`/`DISK` and `ALLOCATED` columns. A node can be 90% allocated and 5% busy, and now you can see both ([Built for Humans and Their Agents](19-built-for-agents.md#one-screen-relish-status)).

"Running instances" turned out to hide a lie of its own. The first version summed over *every* supervisor entry — including stopped apps, failed instances, and batch jobs that had finished days ago (finding CP6). Run twenty short jobs on a node and its report claimed twenty apps' worth of committed CPU, forever; the scheduler would route around a machine that was actually idle. The report builder now classifies instances first: terminal states (`Stopped`, `Failed`) are excluded from `running_apps`, from the request sums, and from the allocated-port list. `Stopping` deliberately stays counted — a draining instance still holds its port and memory until it's done. The test is the plainest sentence in the suite: a node with 2 running and 3 completed instances reports 2 apps and only their resources.

### Reporting has an admission boundary

How big can a report get? Counting series doesn't answer that, since one enormous label can outweigh a thousand small series. So the sender asks postcard for the exact encoded size and refuses anything over 1 MiB before it allocates a buffer; we don't truncate a batch and call it delivered. The receiver runs its connection tasks in a tokio `JoinSet` (a collection that owns spawned tasks and cancels them when dropped), queues at most 256 reports, and gives a new connection ten seconds for its handshake and first frame together, and every later frame ten seconds once its length has arrived.

How many tasks it runs at once took two tries. The first version counted a connection the moment TCP accepted it, against a single budget of 16, so anyone who could reach port 9445 could open 16 sockets, send nothing, and hold every slot for ten seconds at a time, with no certificate. Every node's reports, the leader's own included, were then turned away, and after 30 seconds the leader saw the whole cluster as stale: it published a service catalogue with no backends and stopped placing anything ([#2380](https://github.com/reliaburger/reliaburger/issues/2380)). Raising the budget to 64 for [#1411](https://github.com/reliaburger/reliaburger/issues/1411) (chapter 15) only raised the number of idle sockets needed.

The fix is to spend the report budget only on connections that have proved something. A connection is *pending* from accept until its whole frame has arrived, which under mTLS includes the handshake that checks its client certificate. Pending connections get a budget of their own, `MAX_PENDING_CONNECTIONS` (64), and only a connection with a whole frame in takes one of the `MAX_REPORT_CONNECTIONS` admission slots, where it waits for room in the queue and writes its acknowledgement. Both budgets are `tokio::sync::Semaphore`s. A task hands its pending slot back only once it holds an admission slot, so every task holds at least one slot for its whole life, and there are never more than the two budgets together; `stalled_connections_cannot_create_unbounded_receiver_tasks` counts them while 104 idle sockets press on the listener. (The admission budget was 64 when each report had a connection of its own. Since [#2605](https://github.com/reliaburger/reliaburger/issues/2605) a worker keeps one connection open and holds its admission slot for as long as the connection lives, so the budget is 4,096 established connections; chapter 2 tells that story. The pending budget, and the rules below, didn't change.)

A separate budget alone would just move the attack, so two rules keep idle sockets from filling it:

- **The oldest stalled connection makes room.** When the pending budget is full and a new connection is waiting, the accept loop closes the oldest pending connection once it has been pending for a second (`PENDING_EVICTION_AGE`). An honest sender finishes its handshake and frame in milliseconds on a LAN, so the oldest pending connection is the likeliest to be stalled. Under one second, the newcomer waits, and connections behind it wait in the kernel's listen backlog: the backpressure chapter 15 built for #1411 still holds for an honest burst.
- **One address holds at most four pending slots** (`MAX_PENDING_PER_SOURCE`). A node opens one connection and keeps it, so it needs one. Loopback is exempt, because the hollow-node harness runs a thousand nodes on 127.0.0.1. Nodes behind one NAT address share its four slots, which is plenty while each finishes in milliseconds.

Each rule alone has a hole: the per-address cap does nothing against many addresses (or one address shared by many nodes), and eviction alone lets a fast flood push out honest handshakes. Together, an attacker needs many addresses and keeps each socket for about a second, while every honest connection that finishes inside that second gets through.

The accept loop needs to know which connections are still pending without asking their tasks. Each task holds the sending half of a `tokio::sync::oneshot` channel and never sends on it; it drops it when its frame is in. The loop keeps the receiving half, and `try_recv` returning `Empty` means "still pending", while `Closed` means the sender is gone. A oneshot used only for its drop is a cheap one-way flag that can't be forgotten on an error path, the same reason chapter 3 ties connection slots to permits. Eviction is a `CancellationToken` the task selects on while it handshakes and reads; once the frame is in, the task stops listening for it.

`stalled_connections_do_not_stop_a_complete_report_being_admitted` opens 96 idle sockets and checks a plain report still gets through within five seconds; `idle_sockets_do_not_take_report_slots_from_mtls_peers`, in `tests/reporting_tcp.rs`, does the same against an mTLS listener with 100 sockets that never start a handshake. Before the fix both waited out their deadlines.

Behind the listener, the aggregator's cost per report has to stay flat too, or its queue fills and the senders wait anyway. It stores every queued report and publishes its view once per burst, and it reconciles its freshness table with gossip's member list only when that list or the leadership epoch changes, not once per report ([#2440](https://github.com/reliaburger/reliaburger/issues/2440)); chapter 15 has the details.

A successful socket write doesn't prove the leader took the report, so the receiver answers with a one-byte acknowledgement once it has decoded and queued it. A lost acknowledgement can cause a duplicate, which is harmless: snapshots replace older ones and rollups are deduplicated by worker and minute. A failed rollup send asks for the same five-minute backfill a reassignment uses. Longer outages leave a gap in the cluster view; the node-local metrics keep the data until retention removes it.

Two related fixes from the same review live in chapter 2, where the aggregator is introduced: report freshness is now judged on the aggregator's own receive time rather than the sender's wall clock (a future-dated clock used to make a report immortal), and every report is tagged with the leadership term it arrived under, so a new leader's aggregator never mistakes pre-failover leftovers for current truth. If you're reading this chapter to understand what the metrics *mean*, the one-line summary is: everything the leader aggregates is now bounded by when it was heard and who was leading when it was heard.

The reporting topology stays a flat star: every node reports straight to the leader. The consistent-hash tree this chapter's title promises is real in the library (`assignment.rs`) and deliberately unwired — with the council capped at seven and reports every few seconds, a star to the leader handles thousands of nodes before the maths says otherwise. When it does, the tree slots in behind the same `watch` channel interface without touching the workers. What did change in 12b.2 is who can *find* the star's centre: the gossip directory (chapter 2) now tells every node, voter or not, where the leader's reporting endpoint lives, so the star finally extends past the council.


### A minute too big for one message

A rollup carries one entry per series the node had in that minute, and the reporting transport refuses any frame over 1 MiB. We measured an entry at about 149 bytes in postcard, for a series labelled the way an app scrape labels it (`app`, `namespace`, `instance`, `node` and one label of its own), so a node with about 7,000 series, 30 instances of an ordinary instrumented service, crossed the limit ([#2426](https://github.com/reliaburger/reliaburger/issues/2426)). Every push then failed with `ReportTooLarge`. The worker treated that like any failed send and asked for a backfill, which built five rollups of the same size and failed on the first, every minute, for ever. The node vanished from `/v1/metrics/cluster` and the only trace was a line in its stderr.

Now `split_to_fit` cuts a minute into parts that each fit. It measures every entry with `postcard::experimental::serialized_size` (which walks the value without allocating the encoding) and fills a part greedily up to the frame limit, less the part's fixed cost. The split depends only on the entries, which come out of the store sorted by name and labels, so a backfill re-sending the same minute cuts it the same way. That matters because of the dedup above: each part carries a `part` number, and the council's key is now `(node_id, window, part)`. That's a wire format change (`NodeRollup` grew a field), so it moves the protocol version.

A part can still be refused if one entry is over the limit on its own, a label with a megabyte in it say. Retrying can't help, so the worker no longer starts a backfill for `ReportTooLarge`. It counts the part in a node metric, `mayo_rollups_refused_total`, logs it, and sends the minute's other parts. `a_rollup_larger_than_one_report_frame_still_reaches_the_parent` pushes 8,000 series through an in-memory transport that now applies the same frame check as TCP, and expects all 8,000 at the other end in more than one part; `a_rollup_too_large_to_send_does_not_start_a_backfill` and `a_split_is_deterministic_and_every_part_fits` pin the rest.

One edge we chose rather than fixed: after a restart the council seeds its dedup set from the Parquet files, which don't record parts. So any part of a minute already on disk counts as seen, and a part that arrives across a restart is dropped rather than risk counting the minute twice.
## Two merge strategies

When results come back from multiple sources, how you combine them depends on the query type.

**Single-app queries** fan out to the 3-10 nodes running that app. Each node returns its own local data points. These might overlap (if a metric was reported by multiple sources), so we deduplicate by (timestamp, metric_name, labels):

```rust
pub fn merge_metrics_results(mut sources: Vec<Vec<MetricsQueryRow>>) -> Vec<MetricsQueryRow> {
    let mut all: Vec<MetricsQueryRow> = sources.drain(..).flatten().collect();
    all.sort_by_key(|r| r.timestamp);
    all.dedup_by(|a, b| {
        a.timestamp == b.timestamp
        && a.metric_name == b.metric_name
        && a.labels == b.labels
    });
    all
}
```

**Cluster-wide queries** fan out to the council aggregators, and here the partial results must be *summed*. If c1 reports `cpu_sum=30` (from workers w1 and w2) and c2 reports `cpu_sum=70` (from w3 and w4), the cluster total is 100. But after a reassignment both aggregators can hold the same worker's minute, and summing their totals counts it twice: our HTTP fan-out test got 60 where the answer was 50. Once you've summed, you can't tell which part was the overlap. So the aggregators return individual contributions tagged with the worker that measured them, and the coordinator deduplicates *before* it sums:

```rust
pub fn merge_owned_rollups(sources: Vec<Vec<OwnedRollupRow>>) -> MetricsQueryResult {
    let mut contributions: BTreeMap<(String, u64, String, String), Option<f64>> = BTreeMap::new();
    for owned in sources.into_iter().flatten() {
        let row = owned.row;
        let key = (owned.node_id, row.timestamp, row.metric_name, row.labels);
        contributions
            .entry(key)
            .and_modify(|value| {
                if *value != Some(row.value) {
                    *value = None;
                }
            })
            .or_insert(Some(row.value));
    }
    // ... Some(v) becomes a row, None becomes a DataUnavailable warning,
    // then the rows go through merge_cluster_results below
}
```

The key is a tuple of worker, minute, metric and labels. `entry(key)` looks the slot up once and handles both cases: `and_modify` runs when the key exists, `or_insert` fills it when it doesn't. The `Option<f64>` value does double duty: `Some` is the agreed contribution, and `None` means two copies of the same worker's minute *disagreed*, which becomes a `DataUnavailable` warning rather than a coin toss. (`OwnedRollupRow` is a query row plus a `node_id`; `#[serde(flatten)]` puts the row's fields beside `node_id` in the JSON instead of nesting them.) A query over 10,000 contributions is refused with a hint to narrow the range, because truncating would quietly shrink the sum.

The surviving contributions then go through the plain summing merge:

```rust
pub fn merge_cluster_results(mut sources: Vec<Vec<MetricsQueryRow>>) -> Vec<MetricsQueryRow> {
    let mut sums: BTreeMap<(u64, String, String), f64> = BTreeMap::new();
    for source in sources.drain(..) {
        for row in source {
            let key = (row.timestamp, row.metric_name, row.labels);
            *sums.entry(key).or_default() += row.value;
        }
    }
    // ... convert back to rows
}
```

This distinction is easy to miss and causes subtle bugs if you get it wrong. The dedup merge produces correct results for single-app queries but silently drops data for cluster-wide queries. We discovered this during testing, which is exactly why you write tests first.

### `BTreeMap` for deterministic output

You might wonder why `merge_cluster_results` uses `BTreeMap` instead of `HashMap`. The `BTreeMap` keeps keys sorted, which means the output rows come out in a deterministic order (by timestamp, then metric name, then labels). A `HashMap` would produce correct sums but in an unpredictable order, making tests flaky and API responses inconsistent. When you need consistent ordering and your keys are comparable, `BTreeMap` is the right choice.

## The API endpoints

These endpoints expose the aggregation:

- `GET /v1/metrics/rollup/owned` -- internal fan-out endpoint returning per-worker contributions.
- `GET /v1/metrics/rollup/reporters` -- internal fan-out endpoint naming the newest window this aggregator holds from each node.
- `GET /v1/metrics/cluster` -- cluster-wide query. Fans out to council aggregators, deduplicates ownership, then sums.
- `GET /v1/metrics/app/{app}/{namespace}` -- single-app query. Queries local metrics filtered by app labels.

There used to be a fifth, `GET /v1/metrics/rollup`: one aggregator's own summed view. It was the first draft's fan-out endpoint. Once a member had to say which worker each row came from, `/owned` replaced it, and nothing called it again. We removed it before 1.0, along with `/v1/metrics/summary`, which listed the same names as `/v1/metrics/keys` ([#3434](https://github.com/reliaburger/reliaburger/issues/3434)). A route nobody uses still has to be kept working once the API is frozen, so the cheapest time to delete one is before.

The cluster endpoint returns a `MetricsQueryResult` with both data and warnings:

```rust
pub struct MetricsQueryResult {
    pub data: Vec<MetricsQueryRow>,
    pub warnings: Vec<QueryWarning>,
}

pub enum QueryWarning {
    NodeUnresponsive { node_id: String },
    DataUnavailable { node_id: String, from: u64, to: u64 },
    QueryRefused { node_id: String, reason: String },
    Truncated { node_id: String, limit: usize },
    NodeSilent { node_id: String, last_seen: Option<u64> },
}
```

Graceful degradation is the goal. If one council member is down, you get partial results plus a warning telling you which data is missing. No 500 error, no empty response, no silent data loss. The caller can decide whether partial data is good enough for their use case.

`QueryRefused` arrived with the audit ([#2451](https://github.com/reliaburger/reliaburger/issues/2451)), and it's the log fan-out's lesson below, learned a second time. Each member refused any answer of more than 10,000 contributions, one row per node, minute and series. With no `start`, the window was the whole 24-hour rollup retention, and one unlabelled series on one node is 1,440 rows a day, so a member aggregating seven nodes failed a dashboard's very first request. It answered 500 with "narrow the time range", the fan-out's `error_for_status()` threw that body away, and the operator saw every council member "unresponsive" on a healthy cluster.

Three changes. With no `start`, `/v1/metrics/cluster` reads the last hour. A member answers in pages: `/v1/metrics/rollup/owned` returns at most 10,000 rows ending on a whole minute, plus an `x-reliaburger-next-start` header naming where the next page begins, and the entry node follows it until there's no header. A header rather than a new response type keeps the body the same `Vec<OwnedRollupRow>`. And a member's refusal (past `MAX_OWNED_ROWS`, 200,000 rows, or one minute too big for a page) comes back as `QueryRefused` with the member's own words, read from the error body, instead of `NodeUnresponsive`. A single node with no council refuses the same way, as a 400. `a_cluster_query_over_a_day_of_one_series_on_ten_nodes_succeeds` is 14,400 contributions that used to be refused; `a_member_answer_in_pages_is_read_to_the_end` and `a_member_that_refuses_the_query_is_not_reported_as_unresponsive` drive the fan-out against a small axum server.

`NodeSilent` closes the gap #2426 left ([#2536](https://github.com/reliaburger/reliaburger/issues/2536)). A node whose rollups stopped reaching the council, because its sender died or every frame was refused, simply vanished from the sums, and nothing in the answer said so. The trouble is that a council member only knows who *has* reported, not who *should*. Gossip knows that: every live member runs a rollup worker. So the entry node takes its live members from the table of remembered members, which now also records when each one joined (or came back after being down), and asks every council member a second, cheap question beside the owned rows: `/v1/metrics/rollup/reporters`, the newest window each node has sent it. A member whose newest rollup is more than five minutes older than the end of the window (or now, for a window that hasn't ended) is named, with when it was last heard; five minutes is the span a reassigned worker re-sends, so a shorter gap is ordinary. A member that joined within those five minutes owes nothing yet. The newest window comes from an in-memory map the store updates on every ingest, duplicates included, so the answer doesn't depend on which metric you asked about: a node that runs none of the app whose metric you queried is still reporting. And if any council member can't answer the second question, nobody is called silent, because its workers would all look silent; its failure is already in the warnings.

The two questions go out at once with `tokio::join!`, which polls both futures on the current task and returns both results as a tuple when both have finished. Unlike `tokio::spawn` it needs no `'static` future, so the two can borrow the query and the URL list. `Option::is_none_or` reads as it says: `last_seen.is_none_or(|last| last < due_by)` is true for no rollup at all or one that's too old.

## Testing hierarchical aggregation

The roadmap requires a specific test: "node-level partial aggregates combine correctly at council level." Here's the key test:

```rust
async fn hierarchical_aggregation_correctness() {
    // Simulate 3 nodes with known CPU values
    let values = [10.0, 20.0, 30.0];

    // Generate rollups from each node's local MayoStore
    // Ingest all into a single council RollupStore
    // Query the RollupStore

    assert_eq!(agg.min, 10.0);   // min of mins
    assert_eq!(agg.max, 30.0);   // max of maxes
    assert_eq!(agg.sum, 60.0);   // sum of sums
    assert_eq!(agg.count, 3);    // sum of counts
    assert_eq!(agg.avg(), Some(20.0));  // sum / count
}
```

The integration test scales this up: 5 workers assigned to 3 council members, deterministic CPU values, verify the total across all council stores is exactly 150.0 (10+20+30+40+50). A second test simulates a downed aggregator and verifies that the partial sum from the remaining two council members is correct and consistent.

## Cross-node log queries

Metrics aggregate naturally -- a sum of sums is still a sum. Logs don't. You can't "aggregate" log lines; you can only collect them from everywhere and interleave them in the right order. That's what cross-node log queries do.

### The problem

When `relish logs web` runs, it needs to show logs from every instance of the "web" app across every node in the cluster. If web has 3 replicas on nodes 1, 3, and 7, we need to query all three and present a unified timeline.

### The approach

The leader (or any council member) receives the query and:

1. Looks up which nodes run the app from the Raft placement state
2. Fans out the query to those nodes in parallel
3. Each node queries its local LogStore and returns `Vec<LogEntry>` as JSON
4. The leader merge-sorts the results by timestamp
5. Returns the combined stream to the caller

This is simpler than the metrics case because there's no aggregation involved -- just concatenation and sorting. We already built `fan_out_query()` and `merge_log_entries()` back in Phase 6 and never wired them in. Now we do.

### Two endpoints, two purposes

We add two endpoints that work together:

`GET /v1/logs/entries/{app}/{namespace}` is the **internal** endpoint. It queries the local LogStore via DataFusion SQL and returns a JSON array of `LogEntry` objects. This is what `fan_out_query` calls on each node. It supports `start`, `end`, `grep` (a regular expression), `instance` and `tail` query parameters.

`GET /v1/logs/query/{app}/{namespace}` is the **cross-node** endpoint. It performs the full fan-out:

```rust
async fn logs_cross_node_handler(...) -> Response {
    // Look up placement from council
    let desired = council.desired_state().await;
    let app_id = AppId::new(&app, &namespace);
    let node_ids = desired.scheduling.get(&app_id)
        .map(|placements| placements.iter().map(|p| p.node_id.clone()).collect())
        .unwrap_or_default();

    // Resolve NodeIds to HTTP URLs via membership table
    let mut node_urls = Vec::new();
    for node_id in &node_ids {
        if let Some(info) = members.iter().find(|m| m.node_id == *node_id) {
            node_urls.push(format!("http://{}", info.address));
        }
    }

    // Fan out and merge
    let entries = fan_out_query(&log_query, &node_urls, &client, timeout).await?;

    // Apply tail after merge (important: each node applies its own tail,
    // but we want the global last-N after merging)
    if let Some(tail) = query.tail {
        if entries.len() > tail {
            entries = entries.split_off(entries.len() - tail);
        }
    }
}
```

### Why separate the existing endpoint

The original `/v1/logs/{app}/{namespace}` returns `{"logs": "multiline string"}`, which the CLI already depends on. The fan-out mechanism needs `Vec<LogEntry>` as JSON. Rather than breaking backward compatibility, we add `/v1/logs/entries/...` as the structured variant. Clean separation, no migration needed.

### Tail after merge

There's a subtle detail with `tail`. If you ask for `?tail=10` and the app runs on 3 nodes, each node returns its last 10 lines. After merge-sort, you have up to 30 lines. The cross-node handler applies `tail` again on the merged result, so the caller gets exactly the 10 most recent lines from the global timeline. The per-node tail is still useful -- it prevents each node from sending its entire log history when you only want the end.

### Graceful degradation

If a node is unreachable, the fan-out returns empty for that node. The response includes a `warnings` array listing which nodes didn't answer, and why:

```json
{
  "entries": [...],
  "node_count": 3,
  "warnings": [{"NodeFailed": {
    "node_id": "node-7",
    "reason": {"kind": "timed_out", "after_ms": 10000}
  }}]
}
```

You get partial results rather than a hard failure. The caller decides whether that's acceptable.

The first version of this warning was `NodeUnresponsive { node_id }`, and it taught us something. A user reported `warning: node wolf4 did not respond` and nothing else (issue #241). Did wolf4 time out? Refuse the TLS handshake? Answer 403? The fan-out knew. Each per-node task already produced an error string, and the handler threw it away when it built the warning. "Did not respond" was also wrong half the time: a node that answers HTTP 500 responded just fine.

So the reason is now a type, not a string:

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NodeFailureReason {
    NotInMembership,
    MemberDown { state: NodeState },
    TimedOut { after_ms: u64 },
    Transport { detail: String },
    HttpStatus { status: u16, body: String },
    BadBody { detail: String },
    Internal { detail: String },
}
```

Each kind points somewhere different. `NotInMembership` and `MemberDown` are gossip questions: the app is placed there, but gossip has never heard of the node, or marks it dead or left. `TimedOut` is a slow or stuck node. `Transport` is the network or the certificates. `HttpStatus` and `BadBody` are the node's own API. `#[serde(tag = "kind")]` makes serde write the variant name *inside* the object (`{"kind": "timed_out", ...}`) rather than wrapping it (`{"TimedOut": {...}}`), which reads better in JSON and is what most non-Rust clients expect. `rename_all = "snake_case"` turns `TimedOut` into `timed_out`.

Two details make the reasons worth reading. First, reqwest's top-level error says "error sending request for url (...)"; the useful part ("connection refused", "invalid peer certificate: UnknownIssuer") sits further down the `source()` chain, so `error_chain` walks it and joins every level. Second, a non-2xx answer keeps the first 200 characters of its body, because the body is usually where the node says *why* it refused.

`LogQueryWarning` implements `Display`, the trait behind `{}` in format strings (Go's `String()` method, Python's `__str__`). Both consumers use it, so `relish logs` and `relish wtf` can't drift apart:

```text
warning: no logs from node wolf4: timed out after 10s
warning: no logs from node wolf4: request failed (connect or TLS): ...: invalid peer certificate: UnknownIssuer
warning: no logs from node wolf4: answered HTTP 500: {"error":"..."}
```

### Which nodes to ask

An app's history is spread over every node it ever ran on, so the query asks every member, not just where the app is placed now. "Every member" first meant every member gossip calls alive, and that cost us a stale tail ([#2926](https://github.com/reliaburger/reliaburger/issues/2926)). In a soak, a fault window closed and, a second later, the node running the app was slow enough that gossip marked it suspect. `relish logs --tail 20` left it out and printed another node's lines from an instance that had stopped 35 minutes earlier, under `warning: no logs from node ...-2: not in the membership table`. Both halves were wrong. The node was in the table, as suspect, and it would have answered: suspect means "missed a probe", not "gone".

So the query now asks every member that's alive or suspect. A suspect node that really has gone costs one per-node deadline, ten seconds, and nothing more: each node's request runs in its own task under `tokio::time::timeout`, which covers the connection, the headers and the whole body, so the other nodes' answers arrive regardless. Only dead and departed members are skipped, and a placed one is named with the state gossip gives it:

```text
warning: no logs from node wolf4: gossip marks it dead
warning: no logs from node wolf4 (gossip marks it suspect): timed out after 10s
```

The live-only table other fan-outs read couldn't say which state a missing node was in, because it holds live members only. The node keeps a second table, of every member gossip has told it about with its last state, for relaying to a dead node and listing it in `relish nodes`. The log query reads that one. The suspect flag on the warning is a plain `bool` with `#[serde(default, skip_serializing_if = "std::ops::Not::not")]`: `skip_serializing_if` takes the path of a function that returns `true` when the field should be left out, and `std::ops::Not::not` is the `!` operator as a function, so `false` is never written; `default` reads a missing field back as `false`.

`relish logs -f` had the same blind spot in a worse form. A follow re-reads placements and membership every two seconds (`LOG_FOLLOW_REFRESH`), opens a stream to each placed node it isn't following yet, and drops the stream of any node that has gone. It read the live-only table, so "gone" included suspect. A node that missed one probe had its stream cut, the reader got `node ... left the cluster`, and the lines it wrote until gossip called it alive again were lost, because a reconnect carries on from new lines rather than replaying the tail. Now the follow reads the same remembered-member table through the same `log_query_members`. Alive and suspect nodes are followed; a dead or departed one is dropped with one warning that names its state, `node wolf4: gossip marks it dead; no longer following its logs`. A placed node that was already down when the follow started, which the follow used to skip in silence, gets the same warning ending `not following its logs`. Coming back works as before: the set of warned nodes forgets a node as soon as gossip calls it alive or suspect again, so the next refresh opens a new stream to it.

Asking suspect nodes has a cost the one-shot query doesn't have. A follow retries a failed stream every refresh, so a suspect node that really has gone would fail to connect every two seconds until gossip declares it dead, and each failure used to be a warning. The follow keeps a set of suspect nodes it has already warned about and says it once, `node wolf4 (gossip marks it suspect): log stream failed: ...`; the set forgets a node when its state changes. The tests in `src/bun/api/cluster_view_tests.rs` drive a real router whose council places `web` on a fake peer that streams a tick every 100 ms. `a_follow_keeps_a_suspect_node_and_names_a_dead_one_until_it_returns` moves the peer through alive, suspect, dead and alive again, checking that the ticks keep coming while it's suspect, stop with one warning when it's dead and resume when it's back. Two more check the warning for a placed node that's already down and the single warning for a suspect node that refuses connections.

The warning is part of the API response between `relish` and bun, not something nodes exchange with each other (they swap plain `Vec<LogEntry>`), so the protocol generation didn't need a bump. The tests give each kind its own expected sentence, and the fan-out tests check that a refused connection, a 500, a bad body and a stalled body each land in the right variant.

### Testing cross-node queries

The integration tests spin up lightweight axum servers (one per simulated node), each backed by a LogStore with known entries at specific timestamps. Then they call `fan_out_query` and verify:

- Entries from all nodes appear in the result
- Results are sorted by timestamp
- Duplicate entries (same timestamp + line) are deduplicated
- Grep filtering works per-node before merge
- Unreachable nodes produce partial results, not errors

No Raft setup needed for these tests. The fan-out mechanism is the same regardless of whether the caller found the node URLs via Raft or a hardcoded list. We test the coordination layer in isolation.

## Log export and remote search

Logs stored on local disk eventually need to go somewhere more durable. A node might die, disks fill up, compliance requires retention. The original design said "export as jsonl.gz." We went a different direction: export as Parquet.

Why? Because we already produce Parquet files. The LogStore flushes its Arrow RecordBatches to Parquet every 60 seconds. Exporting means copying those files to a destination directory (local path, S3, GCS). No format conversion, no serialisation step, no gzip compression pipeline. Copy the bytes.

But the real payoff is on the read side. DataFusion can query Parquet files directly from any `object_store` backend. So `relish logs-search /tmp/backup/ "SELECT * FROM logs WHERE app='web'"` runs a full SQL query against exported archives, with predicate pushdown, without downloading the files first.

### The export engine

The exporter is deliberately simple:

```rust
pub fn export_logs(
    source_dir: &Path,
    destination: &str,
    node_id: &str,
    checkpoint: &mut ExportCheckpoint,
) -> Result<ExportResult, KetchupError>
```

It lists Parquet files in the source directory, skips any that have already been exported (tracked by an `ExportCheckpoint`), and copies the rest to `{destination}/{node_id}/`. The checkpoint is a JSON file persisted to disk, so export is incremental across restarts.

In the `bun` binary, the export runs as a spawned task on a configurable interval (default: 1 hour). The pattern is identical to the metrics collection and log flush tasks we've seen before.

### Remote search via DataFusion ListingTable

The search command creates a DataFusion `ListingTable` backed by the exported Parquet files:

```rust
let table_url = ListingTableUrl::parse(source_path)?;
let listing_options = ListingOptions::new(Arc::new(ParquetFormat::default()))
    .with_file_extension(".parquet");
let config = ListingTableConfig::new(table_url)
    .with_listing_options(listing_options)
    .with_schema(Arc::new(log_schema()));
let table = ListingTable::try_new(config)?;
ctx.register_table("logs", Arc::new(table))?;
```

`ListingTable` tells DataFusion "there's a directory of Parquet files, treat them all as one table." DataFusion handles the rest: listing files, reading row groups, applying predicate pushdown, columnar filtering. You get the full SQL engine over your log archives for free.

The `ListingTableUrl` abstraction is what lets one code path take both a local path and a URL. We wrote here, for a long time, that turning on the `object_store` crate's `aws` and `gcp` features would make `s3://` and `gs://` URLs work "with no code changes". It didn't. The features were on, the export side used them every hour, and `relish logs-search s3://soak-export/logs` failed every time:

```text
error: API error (status 0): search failed: io error: query execution failed: Internal error: No suitable object store found for s3://soak-export/logs/rb-ff2a335793f9-1. See `RuntimeEnv::register_object_store`.
```

The 0.4.1 release gate's dry run found it, searching node 1's real export: 1,691 objects in the bucket, and not one search answered (#3069). The same files copied to a local directory answered at once.

A DataFusion session doesn't go and build a store for whatever scheme a URL names. It keeps a registry, keyed by `scheme://bucket`, and out of the box that registry holds the local filesystem and nothing else. Compiling the S3 client into the binary makes an S3 store *possible*; somebody still has to build one, with credentials, a region and an endpoint, and hand it to the session. The listing table only asks the registry at execution time, which is why the error came from the query rather than from parsing the URL.

We already had the somebody. `crate::object_storage::open` is how export, council backups and snapshot uploads open a bucket, configured from the backend's standard variables (`AWS_*` for S3, `GOOGLE_*` for GCS). The search now goes through it too:

```rust
fn register_source_store<I>(
    ctx: &SessionContext,
    table_url: &ListingTableUrl,
    env: I,
) -> Result<(), KetchupError>
where
    I: IntoIterator<Item = (String, String)>,
{
    match table_url.scheme() {
        "file" => return Ok(()),
        "s3" | "gs" => {}
        other => {
            return Err(KetchupError::QueryRejected {
                reason: format!(
                    "can't search a {other}:// archive: give a local directory, an s3:// URL or a gs:// URL"
                ),
            });
        }
    }
    // `object_store()` is the URL with its path dropped: `s3://bucket/`.
    let bucket_url = table_url.object_store();
    let (store, _) =
        crate::object_storage::open_with_env(bucket_url.as_ref(), env).map_err(/* ... */)?;
    ctx.register_object_store(bucket_url.as_ref(), Arc::from(store));
    Ok(())
}
```

Two bits of Rust are worth a look. The environment comes in as a generic `I: IntoIterator<Item = (String, String)>` rather than being read inside, so production passes `std::env::vars()` and a test passes a `Vec` of made-up credentials. Setting a real environment variable from a test is `unsafe` in Rust 2024, because another thread may be reading the environment at that moment. And `open_with_env` hands back a `Box<dyn ObjectStore>` (one owner), while the session wants an `Arc<dyn ObjectStore>` (shared, reference-counted, since every file the query reads borrows the store). `Arc::from(store)` moves the boxed value into a reference-counted allocation. In Go you'd just pass the interface value around and let the garbage collector sort out who holds it; Rust makes you say that it's now shared.

The store is registered for the bucket, not the prefix. DataFusion looks a URL's store up by `scheme://bucket` and puts the path inside the bucket in each request, so one registration covers `s3://soak-export/logs/node-1` and every other prefix in that bucket. A scheme we don't support (`ftp://`, say) is refused before the query is planned, with a message that says what would work, instead of the "this is probably a bug in DataFusion" text the registry's miss produces.

The tests come in two halves. Three portable unit tests build a session, register a store from a fake environment and ask the session's runtime for it: an `s3://` URL gets a store for its bucket (and only that bucket), carrying the region from the environment; a `gs://` URL gets one too; a local path adds nothing. A fourth checks that `ftp://` is refused as `QueryRejected`. Then `logs_search_reads_an_s3_archive` runs under `make test-s3`, against the throwaway SeaweedFS server that `scripts/test-s3.sh` starts. It uploads the checked-in Parquet fixture into a node's subdirectory of a bucket, runs `SELECT count(*) AS n FROM logs` over the `s3://` URL, and checks the answer matches the same file searched locally. Before the fix it failed with exactly the dry run's "No suitable object store found".

The lesson is about our own sentence, not DataFusion's. "Works with no code changes" was a prediction nobody had run, and it sat in the book and the code's doc comment for months because every test searched a temporary directory. A path that only ever gets tested with `file://` is a `file://` feature.

### Two CLI commands

`relish logs-export --dest /tmp/backup/` copies a node's Parquet files to a directory on your machine, over the API, into `/tmp/backup/<node>/`. It skips what you already have and tells you what it copied and where. Give it an `s3://` or `gs://` URL and the node ships them itself. Chapter 6 tells the story of how `--dest` came to mean "here".

`relish logs-search /tmp/backup/ "SELECT app, COUNT(*) FROM logs GROUP BY app"` runs SQL directly against the exported files, every node's under that directory (or point it at `/tmp/backup/node-1/` for one node). Give it the `s3://` or `gs://` URL a node exports to instead, and it reads the bucket with the credentials in your environment. No running agent needed. DataFusion reads Parquet, executes the query, and prints JSON results. Aggregations, joins, window functions, LIKE patterns -- the full SQL dialect.

## Disk pressure: export before you delete

There's a subtle problem with scheduled export. The export runs every hour. Pruning runs separately based on retention days or storage limits. What if the disk fills up between exports? You lose data that was never backed up.

The solution is to tie these two operations together. Before deleting anything, make sure it's been exported first.

The `check_and_relieve` function runs every 5 minutes and does exactly this:

```rust
pub fn check_and_relieve(
    source_dir: &Path,
    export_dest: Option<&str>,
    node_id: &str,
    checkpoint: &mut ExportCheckpoint,
    max_bytes: u64,
    retention_days: u32,
) -> PressureResult
```

When the Parquet directory exceeds `max_bytes`, it:

1. Exports any un-exported files to the configured destination
2. Collects all Parquet files sorted oldest-first
3. For each file that's past retention OR over the size limit, checks whether it's been exported
4. Only deletes files that have been safely exported (or that have no export destination configured)
5. Stops once usage is under the threshold

The key invariant: **files are never deleted locally until they've been successfully exported.** If the export destination is unreachable, the disk fills up — which is the correct behaviour. You'd rather run out of disk space (which triggers alerts) than silently lose data.

This applies to both logs and metrics. The `bun` binary spawns one disk pressure task that checks both directories. Configuration is per-section:

```toml
[logs]
max_storage_mb = 500    # prune exported log files when exceeding 500 MB
export_path = "/mnt/backup/logs/"

[metrics]
max_storage_mb = 200    # prune exported metrics files when exceeding 200 MB
export_path = "/mnt/backup/metrics/"
```

The caps are on by default: 2,048 MB for logs and 1,024 MB for metrics. Setting `max_storage_mb = 0` turns size-based pruning off. Retention-based pruning (via `retention_days`) still applies. You can use both: retention handles the steady state, max_storage handles spikes.

## Upgrading Brioche: from meta-refresh to HTMX

Back in Chapter 6, we built the Brioche dashboard as a single page. Format strings, inline CSS, and a `<meta http-equiv="refresh" content="5">` tag that reloaded the entire page every five seconds. It worked, but it was blunt. Every reload flashed the screen, reset scroll position, and re-fetched everything whether it changed or not.

Now we need more pages — app detail, node detail — and the old approach doesn't scale. So we're introducing two small libraries: HTMX for partial page updates and uPlot for time-series charts. No React, no Vue, no build pipeline. `cargo build` still produces everything.

### Why not Askama?

The design doc specifies Askama templates — compile-time type-checked HTML rendering. It's a good idea when you have 10+ pages. We have three. Format strings got us this far and they'll keep working. Each page is a self-contained render function in its own file under `src/brioche/`. If the page count grows, we can migrate to Askama without touching anything outside `src/brioche/`.

### HTMX for partial updates

The key insight is that you don't need a JavaScript framework to update part of a page. HTMX adds a few HTML attributes and the browser does the rest:

```html
<div hx-get="/ui/fragment/apps"
     hx-trigger="every 5s"
     hx-swap="innerHTML">
  <!-- Server-rendered table goes here -->
</div>
```

Every 5 seconds, HTMX fires a GET request to `/ui/fragment/apps`, receives a bare `<table>` fragment (no `<html>` wrapper), and swaps it into the `<div>`. The rest of the page stays put. No flashing, no scroll reset, no wasted bandwidth.

We split rendering into two layers:

1. **Full page renders** (`render_dashboard`, `render_app_detail`, `render_node_detail`) produce complete HTML documents with `<head>`, `<body>`, and all the script/CSS links.
2. **Fragment renders** (`render_apps_table_fragment`, `render_instance_table_fragment`, etc.) produce bare HTML that HTMX can swap in. The full-page renders call these internally, so the initial page load and subsequent HTMX updates use the same rendering code.

Jobs got a card of their own once every job ran on the common lifecycle of Chapter 17. "Job runs and schedules" polls `/ui/fragment/batches` every three seconds and renders the same scoped summaries as `GET /v1/batch/summaries`: one row per retained run, with its counts, backlog and accepted success rate, and one row per cron schedule with its last five outcomes from the definition's durable history (#684). It shows retained runs only. There's no standalone jobs page, so a run whose receipt has been pruned survives only in its schedule's history.

In 0.2.8 the three big numbers at the top of the page (nodes, apps, alerts) gave way to a "Cluster" card that polls `/ui/fragment/summary`. It prints `relish status`'s lines from the cluster summary, including the two that prove this chapter's pipelines are alive: `usage`, with the age of the newest metrics sample, and `logs`, with the newest line any node ingested and the node that's furthest behind. A stalled metrics pipeline shows there as a sample minutes old, coloured, rather than as a chart that merely stopped moving. The card is a fragment like every other, and like the others it says `partial (2 of 3 nodes)` when a node didn't answer ([Built for Humans and Their Agents](19-built-for-agents.md#brioches-dashboard)). Its last row, `agents`, counts the agent leases held and the proposals waiting for a person. It's coloured while one waits, because someone should look, but the badge stays `HEALTHY` unless a proposal has gone stale and can't apply any more ([Agents on the screen](19-built-for-agents.md#agents-on-the-screen)). The row's text links to a fourth full page, Proposals (`render_proposals` and `render_proposal` in `src/brioche/proposals.rs`), where a person reads what an agent asked for and, if their token may, approves it ([Deciding in the browser](19-built-for-agents.md#deciding-in-the-browser)).

### uPlot for charts

uPlot is a 10KB JavaScript library that renders time-series charts on a canvas element. It handles millions of data points at 60fps — massively overkill for our use case, but that means it'll never be the bottleneck.

The server doesn't know about uPlot. It renders a `<div>` with a JSON `data-chart-config` attribute: the endpoint to poll, a title, a unit, and how often and how far back to fetch.

A small custom script (`brioche.js`) finds these elements on page load, creates uPlot instances, and periodically fetches data from the existing metrics API. The metrics endpoints already return JSON arrays of `{timestamp, value}` objects — no new backend work needed.

### Units a human can read

The first version put the raw numbers on the axis: `0.0003` next to the word "seconds", `10M` next to "bytes". On the dark panels the tick labels and legend were dark grey on navy, and the legend read `TIME: --` until you hovered over a point. You could read the charts. You just had to squint and do arithmetic.

So each chart now carries a unit instead of an axis title. In Rust that's an enum, not a string:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartUnit {
    Percent,
    Bytes,
    Seconds,
    RequestsPerSecond,
    Number,
}
```

Every unit owns a *ladder*: bytes go B → KiB → MiB → GiB, seconds go ns → µs → ms → s. A value is shown in the largest step that doesn't exceed it, with three significant figures at most. So 1023 bytes is `1023 B` and 1024 is `1 KiB`; 999 µs stays `999 µs` and 0.001 s becomes `1 ms`. An axis picks one step for all its ticks, from the largest, so it reads `0.5 MiB, 1 MiB, 1.5 MiB` rather than mixing units.

The ladders are constant arrays built with a `const fn`, a function the compiler can run at compile time (think of a C macro that type-checks):

```rust
const fn step(factor: f64, suffix: &'static str) -> UnitStep {
    UnitStep { factor, suffix }
}

const SECONDS: [UnitStep; 4] = [
    step(1e-9, " ns"),
    step(1e-6, " µs"),
    step(1e-3, " ms"),
    step(1.0, " s"),
];
```

`&'static str` is a string slice that lives for the whole program: string literals are baked into the binary, so the borrow checker knows they never go away. That's what lets `ChartUnit::steps()` hand out `&'static [UnitStep]` without anybody owning a copy.

Now, the formatting has to happen in the browser, because uPlot picks tick positions as you resize. Brioche has no JavaScript test harness, and we didn't want Node in the portable test suite just for eight lines of arithmetic. So Rust owns the part that's easy to get wrong, the boundaries, and ships it to the browser. Instead of `#[derive(Serialize)]`, `ChartUnit` implements the trait by hand and serialises as its ladder:

```rust
impl Serialize for ChartUnit {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.steps().serialize(serializer)
    }
}
```

A derive would have written `"Seconds"`, and then `brioche.js` would need its own copy of every ladder. Writing the impl ourselves is the Rust way of saying "this type goes over the wire as something else". The config now looks like this:

```html
<div data-chart-config='{"endpoint":"/v1/metrics/app/web/default/chart?name=process_cpu_percent&kind=gauge",
                          "title":"CPU Usage","unit":[{"factor":1.0,"suffix":"%"}],
                          "refresh_secs":10,"range_secs":900}'>
</div>
```

`brioche.js` runs the same two rules as `ChartUnit::format` and `ChartUnit::format_axis` over whatever ladder it receives, and the unit tests in `src/brioche/units.rs` pin the boundaries: 1023/1024 B, 999 µs/1 ms, zero, and values far past the top step. The JavaScript mirror is the one piece the tests don't execute, which is why it stays small enough to read side by side with the Rust. For byte axes it also asks uPlot for tick spacings of 1, 2 and 5 times each step, so ticks land on whole mebibytes instead of every 2,000,000 bytes.

The legend got two fixes. uPlot calls a series' `value` function with a null index when nobody is hovering; ours answers with the newest value (and `latest` for the time column) instead of `--`. And the dashboard's table styles were leaking into uPlot's legend, which is a table: uppercase, grey `th` cells. The legend now uses the theme's tokens.

Those tokens live in `brioche.css`:

```css
:root {
    --bg: #1a1a2e;
    --panel: #16213e;
    --fg: #e0e0e0;
    --fg-muted: #b4bccb;
    --chart-grid: #34416a;
}
```

A canvas can't read CSS variables, so `brioche.js` reads them once with `getComputedStyle` and hands uPlot plain colours for the tick labels and gridlines. A test in `src/brioche/assets.rs` parses the embedded stylesheet, computes the WCAG contrast ratio of each text token against each background, and fails below 4.5:1 (AA for normal text). The muted grey now sits at about 8.3:1 on the chart panel (the old `#888` managed 4.5:1 by a whisker, and the legend was darker still). Gridlines aren't text, so they only have to show and stay fainter than the labels; the same test checks that too. Change a colour and the build tells you whether people can still read it.

The app page's live log view is the other thing `brioche.js` does, and for a long time it only ever added. Each event became a `<div>`, appended, with the view scrolled to the bottom, and nothing removed a line (#2433). A page left on a wall screen for an app logging 300 lines a second held about a million nodes after an hour, until the browser gave up on the tab, and the jump to the bottom on every line meant nobody could scroll back to read. The handler now keeps the newest `MAX_LOG_LINES` (2,000), removing the oldest as new ones arrive, and follows the tail only when the reader was already at the bottom. It still sets `textContent`, never `innerHTML`, so a log line can't become markup. There's no JavaScript test runner in the repository, so `the_log_viewer_script_trims_old_lines` in `src/brioche/assets.rs` reads the embedded script and checks the cap, the removal and the bottom check are there. It's a text check: it can't tell the code works, only that nobody deleted it.

### Vendored assets, no build pipeline

HTMX and uPlot ship as single minified JS files. We vendor them into `brioche/dist/` and embed them into the binary via `rust-embed`:

```rust
#[derive(rust_embed::Embed)]
#[folder = "brioche/dist/"]
struct BriocheAssets;
```

At runtime, `GET /ui/static/htmx.min.js` serves the file from the binary's memory. No filesystem reads, no CDN dependency, no separate install step. Total JS payload: ~50KB (HTMX) + ~50KB (uPlot) + ~10KB (custom) — about 110KB uncompressed. For comparison, Grafana loads 2-5MB of JavaScript.

### App detail page

Navigate to `/ui/app/web/default` and you get a page with:

- **Header**: app name, namespace, state, instance count
- **Charts**: CPU and memory usage over the last hour, auto-refreshing every 10 seconds
- **Instance table**: each running instance with state, restarts, port, PID — auto-refreshing via HTMX
- **Streaming logs**: an SSE connection to the existing log follow endpoint, appending lines in real time
- **Deploy history**: past deployments with image, result, and step counts
- **Environment variables**: every env var from the app spec, with encrypted values displayed as `[encrypted]`

That last point is important. The `EnvValue` type has `Plain` and `Encrypted` variants, and the `Serialize` impl outputs the raw ciphertext. We can't use that — it would send `ENC[AGE:longbase64...]` to the browser.

Instead, we define a `SafeEnvValue` type that replaces encrypted values before serialisation:

```rust
pub fn safe_env(env: &BTreeMap<String, EnvValue>) -> Vec<SafeEnvValue> {
    env.iter()
        .map(|(k, v)| SafeEnvValue {
            key: k.clone(),
            value: match v {
                EnvValue::Plain(s) => s.clone(),
                EnvValue::Encrypted(_) => "[encrypted]".to_string(),
            },
            encrypted: v.is_encrypted(),
        })
        .collect()
}
```

A test verifies the invariant: serialise the output to JSON and assert it never contains `ENC[AGE:`. The masking happens at the API layer, not the UI layer — even a direct `curl` to the env endpoint gets masked values.

### Locking the dashboard behind a session

When we first shipped the dashboard, every UI route was public. That was fine while the API itself was open, but the moment you create the first token and the API starts enforcing auth, the dashboard breaks in an ugly way: the page loads, but its `hx-get` polls and its uPlot chart fetches all hit protected `/v1/metrics` and `/v1/logs` endpoints and come back `401`. Half a dashboard.

The obvious fix is to make the dashboard send a token too. But a browser can't. An `EventSource` — which is how the live log stream works — has no API for setting an `Authorization` header, and baking a CLI token into page JavaScript is exactly the kind of thing you regret later. Browsers do have one credential they attach to same-origin requests automatically: cookies. So the browser authenticates with a cookie, and the CLI keeps using its bearer token. Same middleware, two credentials.

The flow is a single exchange. The operator visits the dashboard, gets redirected to a small login page, and pastes a token. `POST /ui/session` validates it against the same token store the bearer path uses, and on success sets a cookie:

```
Set-Cookie: rb_session=<256-bit hex>; HttpOnly; SameSite=Strict; Path=/
```

The session id is opaque — it is not the token, just a random handle into an in-memory `SessionStore` that lives for 12 hours at most. `HttpOnly` keeps page JavaScript from reading it; `SameSite=Strict` keeps it off cross-site requests. From then on the `hx-get` fragments, the metrics fetches and the `EventSource` all carry the cookie without a line of JavaScript changing, because the browser sends it for us.

There is one deliberate asymmetry worth calling out. A session is **always read-only**, even if the token you logged in with is an Admin token. The dashboard only ever reads, so a session never needs write permission — and withholding it contains the blast radius of a forged request. If someone tricks your browser into POSTing to `/v1/apply` while your cookie rides along, the worst they achieve is a `403`. The test that pins this logs in with an Admin token and asserts that an apply through the cookie is still forbidden. Authentication and authorisation are different questions; a cookie answers the first, not the second.

In 0.2.8 the dashboard grew exactly one kind of write: a person approving, rejecting or undoing an agent's proposal. It didn't loosen the rule above. A session is still read-only on every route; the decision forms post to three routes of their own, which need the session's anti-forgery token, a same-origin request from a page that isn't framed, and the person's API token pasted into the form; the decision acts as that token, through the API's own handlers. The cookie alone still can't change anything: an apply through it is still a `403`, and so is an approval. [Deciding in the browser](19-built-for-agents.md#deciding-in-the-browser) tells that story.

The middleware change is small: after the bearer check, if there's no token, look for the session cookie and, if it names a live session, attach a read-only context. If neither is present, a browser navigation (one that says `Accept: text/html`) gets a `303` to the login page instead of a bare `401` — because a human staring at a JSON error is a worse experience than a form. Public routes stay public: health, version, JWKS, the static assets, and the login page itself.

#### A session is only as good as its token

The first version of the session store had a fixed 12-hour TTL and no memory of which token created it, beyond a name kept for display. So revoking a token did nothing to the browser sessions it had already bought. Neither did the token expiring: log in five minutes before your token lapses and you kept reading for another twelve hours. Same PR #258 review, finding B11. The middleware even loaded the token store a few lines above the session check; it just never looked.

A token's name isn't good enough to link them, because names get reused. Revoke `ci`, mint a new `ci`, and a name check would happily revive every session the old one created. We already had a better handle. `AuthContext::principal_id` for a stored token is `token:` plus the SHA-256 of its Argon2 hash, which names that exact credential. A reissue under the same name has a new hash and so a new principal id. The session records it:

```rust
pub struct SessionIdentity {
    pub token_name: String,
    pub principal_id: String,
    pub scope: TokenScope,
}
```

`SessionStore::create` now takes the identity plus the token's `expires_at`, an `Option<SystemTime>`, and caps the lifetime at whichever comes first:

```rust
let lifetime = credential_expires_at
    .map(|at| at.duration_since(now).unwrap_or(Duration::ZERO))
    .map_or(SESSION_TTL, |left| left.min(SESSION_TTL));
```

`Option::map` transforms the value inside a `Some` and leaves `None` alone, and `map_or` then supplies a default for `None`. `duration_since` returns a `Result` because the other instant might be later (the clock isn't monotonic), and `unwrap_or(Duration::ZERO)` turns "already expired" into a zero lifetime rather than a panic. The login handler hands the lifetime back to the browser as the cookie's `Max-Age`, so the cookie and the session die together.

Capping the TTL covers expiry, not revocation, so the middleware checks every session request against the token store it has already snapshotted:

```rust
fn session_credential_is_live(
    identity: &SessionIdentity,
    tokens: &[ApiToken],
    service_token_configured: bool,
) -> bool {
    if identity.principal_id == SYSTEM_PRINCIPAL {
        return service_token_configured;
    }
    let now = std::time::SystemTime::now();
    find_token_by_principal(&identity.principal_id, tokens)
        .is_some_and(|token| token.expires_at.is_none_or(|at| now < at))
}
```

`is_some_and` and `is_none_or` are the `Option` versions of "exists and satisfies" and "absent or satisfies"; a token with no expiry passes. A session that fails the check is removed from the store and the request carries on as unauthenticated, which means a browser gets redirected to the login page. The internal service token isn't in the store at all (it's derived from the master key), so a session made from it holds for as long as the node has a service token.

Hashing every stored token's hash on every cookie request sounds wasteful, but SHA-256 over a few dozen bytes takes microseconds, and the store holds tens of tokens, not millions. If that ever changes, a map from principal id to token is a small refactor. The tests log in, then revoke the token, expire it in place, or replace it with a same-name reissue, and each time the cookie that worked a moment earlier gets a `401`.

#### The login form is a public Argon2 endpoint

Public routes stay public, and one of them does something expensive. `POST /ui/session` has to check the pasted token against the store, which means Argon2. In Chapter 10 we bounded that work for bearers: a string check turns away anything that isn't `rbrg_` plus 64 hex characters, and a process-wide semaphore (`VERIFY_PERMITS`) admits at most four hashes at a time. The login handler didn't use any of it. It had its own copy of the verification, a `spawn_blocking` straight into `authenticate`, with no shape check and no permit.

You can't demand a credential from someone who's trying to log in, so anyone who could reach a node could post junk tokens as fast as they liked. Each one ran Argon2 against every stored token, about 19 MiB apiece, on a blocking pool that grows to 512 threads. That's roughly 10 GB and every core pinned, from an unauthenticated form. A static review of the release (PR #258) caught it.

The fix is one call. `authenticate_off_lock` became `pub(crate)` (visible anywhere in our crate, invisible outside it) and the login handler uses it instead of rolling its own:

```rust
let tokens = auth.tokens.read().await.clone();
crate::sesame::auth::authenticate_off_lock(&form.token, tokens)
    .await
    .ok()
```

Two tests pin both halves. With every permit held (a test-only `hold_all_verify_permits` calls `acquire_many` on the semaphore), a login of `nope` still comes back `401` inside the timeout, so it never went near Argon2. A well-shaped login under the same conditions is still pending after 200 ms, and finishes with a redirect once we drop the permits. A bound only works if every path to the expensive thing goes through it. Two copies of the same check is one too many.

In 0.2.1 the expensive thing went away. Tokens are now stored as SHA-256 digests (Chapter 4 explains why Argon2 was the wrong hash for random tokens), so verifying one costs microseconds and the semaphore was removed with it. The lesson about a single path stayed: the login handler and the bearer middleware both call `sesame::auth::authenticate`, which does the shape check itself. The permit test went too, and `a_malformed_login_is_refused_promptly` is what's left.

### Node detail page

Navigate to `/ui/node/node-01` for per-node resource charts (system CPU and memory from Mayo) and a table of all running instances on that node. App names link back to their detail pages.

### Storing deployed specs

To serve environment variables, the API needs the original `AppSpec` after deployment. The agent previously discarded configs once instances were running. We added a `deployed_specs: HashMap<(String, String), AppSpec>` field to `BunAgent` and populate it during deploy. A new `AgentCommand::AppConfig` variant retrieves it for the env endpoint.

## Alert webhooks

In Chapter 6, we built the alert state machine: the built-in rules, three states (Inactive → Pending → Firing), and a `firing_alerts()` method for the API. But we never actually drove it. The evaluator sat there, idle, waiting for someone to call `evaluate()`. Now we wire it up and add webhook delivery.

### The evaluation loop

A new background task in `bun.rs` runs every 30 seconds (configurable via `alerts.evaluation_interval_secs`). It:

1. Reads the latest metric values from MayoStore (last 120 seconds, DESC by timestamp, first value per metric wins)
2. Computes derived percentage metrics (`node_memory_usage_percent`, `node_disk_usage_percent`) from the raw byte values the collector produces
3. Calls `evaluator.evaluate(latest_values)`, which now returns a `Vec<AlertTransition>`
4. For each transition, spawns a fire-and-forget webhook delivery task

That last point matters. If a webhook endpoint is slow or down, the retry loop (three attempts with a 10-second timeout each, and waits of 1 s and 5 s between them) can take 36 seconds. We can't block the next evaluation tick waiting for that. So each dispatch runs in its own `tokio::spawn`. The evaluation loop moves on immediately.

### Detecting transitions

The original `evaluate()` updated state in-place and returned nothing. We needed to know *what changed*: which alerts just started firing, which just resolved. So we modified `evaluate()` to snapshot the previous states, compare after the update, and return a `Vec<AlertTransition>`:

```rust
let was_firing = matches!(prev_state, AlertState::Firing { .. });
let now_firing = matches!(new_state, AlertState::Firing { .. });

if now_firing && !was_firing {
    transitions.push(AlertTransition { kind: TransitionKind::Firing, .. });
} else if was_firing && !now_firing {
    transitions.push(AlertTransition { kind: TransitionKind::Resolved, .. });
}
```

Resolved notifications are just as important as firing ones. An operator who gets paged about high memory usage wants to know when it recovers, without having to check the dashboard.

### The webhook payload

A generic webhook receives this JSON structure:

```json
{
  "version": "1",
  "alert": {
    "name": "cpu_throttle",
    "labels": {"node": "worker-a"},
    "severity": "critical",
    "status": "firing",
    "message": "CPU usage above 90% for 5 minutes",
    "value": 95.3,
    "fired_at": 1700000000
  },
  "cluster": "prod",
  "timestamp": 1700000030
}
```

Slack and PagerDuty receive their provider-specific formats. Every notification preserves the metric labels: Slack includes them in its text, and PagerDuty carries them in `custom_details`. Its incident key includes the cluster, rule and a digest of the sorted labels. Two workers can fire the same CPU rule independently, and one worker's recovery cannot resolve the other's incident. Chapter 6 follows that identity from stored readings through the evaluator.

### HMAC signing

When a destination has a `secret` configured, we sign the payload body with HMAC-SHA256 and include the signature in the `X-Mayo-Signature-256` header:

```rust
let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
let tag = hmac::sign(&key, body);
format!("sha256={}", hex::encode(tag.as_ref()))
```

This is the same pattern we use in `lettuce/webhook.rs` for verifying incoming Git webhooks, just running in the opposite direction. The receiver computes the same HMAC over the request body with the shared secret and compares. If the signatures match, the payload is authentic.

### Retry with backoff

Failed deliveries get three attempts, 1 second and then 5 seconds apart. (The code lists a third delay of 25 seconds, but nothing comes after the third attempt, so it never waits it.) After three failures, the notification is dropped and logged. We considered a queue with persistent retries, but that adds complexity for diminishing returns. Notifications are transition-driven: an alert that stays firing does not generate a new transition on the next evaluation. Exhausted delivery retries therefore remain a limitation; operators must inspect delivery errors and the active alert list.

### Configuration

```toml
[alerts]
evaluation_interval_secs = 15

[[alerts.destinations]]
type = "webhook"
url = "https://hooks.slack.com/services/T/B/xxx"
severity = ["critical", "warning"]

[[alerts.destinations]]
type = "webhook"
url = "https://events.pagerduty.com/v2/enqueue"
severity = ["critical"]
secret = "my-shared-secret"
```

Empty `severity` means all alerts. Each destination can filter independently. PagerDuty gets only critical alerts; Slack gets everything.

## What we learned

**Two merge functions that look interchangeable aren't.** `merge_metrics_results` deduplicates; `merge_cluster_results` sums. Swap them and single-app queries still pass while cluster totals silently halve. We caught it because the tests came first and one of them asserted a known total of 150. A reminder that the most dangerous bugs aren't crashes — they're plausible-looking wrong numbers.

**Export as the format you already have.** The original plan was `jsonl.gz`. But the LogStore already flushes Parquet every 60 seconds, so exporting became "copy the bytes" instead of "build a serialise-and-gzip pipeline", and DataFusion queries the archives in place. When you find yourself about to convert data, check whether you can just move it.

**Fire-and-forget, or the loop stalls.** A webhook retry chain runs up to 36 seconds. The alert evaluator ticks every 30. Block on delivery and the next evaluation is already late. Each dispatch gets its own `tokio::spawn`, and the loop moves on. Anything slow and external belongs off the critical path.

**The whole design exists to bound fan-out.** Hierarchical aggregation isn't there because partial aggregates are elegant. It's there so a cluster-wide query costs council-size requests (3–7) instead of N (thousands). When a feature's shape looks elaborate, check whether it's buying you a complexity bound — here it turns O(N) into O(1).

## Tests

This chapter is about combining data from many nodes, so the interesting tests simulate *several nodes inside one process*. None of it needs eBPF, root, or a real cluster — a council member is a struct, a worker's rollup is a value, and a "remote" node is a lightweight axum server on localhost. Everything here runs under a plain `cargo test`.

### Unit tests

The merge strategies get tested head to head, because their difference is the whole ballgame: `merge_metrics_results` must deduplicate and `merge_cluster_results` must sum. The alert path adds transition detection (firing-vs-resolved edges) and webhook HMAC signing. And the Brioche UI carries the security-critical `safe_env` test — serialise the env endpoint's output and assert it *never* contains `ENC[AGE:`, so a secret can't leak to the dashboard or a `curl`.

### Integration tests — many nodes in one process

- **`tests/suite/metrics_aggregation.rs`** is the roadmap's headline test. `five_node_cluster_hierarchical_aggregation` builds five workers' rollups, ingests them into three council `RollupStore`s, and asserts the cluster total is exactly 150.0 (10+20+30+40+50). `partial_results_when_aggregator_down` proves graceful degradation, and `multi_metric_aggregation_with_labels` checks label-scoped sums.
- **`tests/suite/logs_cross_node.rs`** spins up one axum server per simulated node, each backed by a `LogStore` with known entries, then drives `fan_out_query`: `three_nodes_merge_sorted`, `deduplicates_overlapping_entries`, `grep_filter_across_nodes`, `time_range_filter_across_nodes`, and `partial_results_when_node_unreachable`. No Raft — the coordination layer is tested in isolation.
- **`tests/suite/log_export.rs`** covers the export round-trip: `export_and_query_round_trip`, `incremental_export` (the checkpoint skips already-exported files), and `query_exported_with_filter` / `query_exported_aggregation` (full SQL over the archives via DataFusion).

### Running them

No gating — all in-memory or local-disk Parquet:

```sh
cargo test --lib mayo::rollup mayo::query brioche  # merges, masking, charts
cargo test --test suite metrics_aggregation::      # hierarchical correctness
cargo test --test suite logs_cross_node::          # cross-node log fan-out
cargo test --test suite log_export::               # Parquet export + remote SQL
```

## What's next

Phase 11 is complete. We have cluster-wide metrics via hierarchical aggregation, cross-node log queries, Parquet log export with remote search, disk pressure management, a multi-page Brioche UI with HTMX and uPlot charts, and alert webhooks with HMAC signing and retry.

PromQL-to-SQL translation is deferred to v2. The SQL interface works well enough for now, and building a correct PromQL translator is a project in itself. Better to ship what works and add compatibility later.

### Desired replicas come from desired state

The overview used to count every local instance, including failed ones, then
reuse that count as the desired replica count. Under-replication was invisible.
An app with one running replica out of three could appear as 1/1.

The dashboard and its app-table refresh now collect actual instances across the
cluster and obtain desired replicas separately from the replicated app specs.
Standalone Bun uses its stored deployment specs. Only running instances count
as running; desired apps without placements still get a row. If either collection
fails, the endpoint returns an error instead of rendering invented empty state.
The regression covers failed and stopped instances, a partially placed app,
and an app with no instances at all.

The app detail page needs the same cluster view as the overview. A restart can
move `hello` off the node serving the browser. Reading only that node's agent
then displays `unknown` and `0/0`, even while ingress serves the app normally.
Both the detail page and its periodically refreshed instance fragment now use
the bounded cluster collector. They report an unavailable member instead of
silently displaying an incomplete list. The denominator comes from desired
state, so an unscheduled replica remains visible. Environment values come from
the replicated spec, with the existing encrypted-value masking; standalone
agents answer through a bounded command request. Local deployment history also
filters by namespace, because two tenants can use the same app name.
