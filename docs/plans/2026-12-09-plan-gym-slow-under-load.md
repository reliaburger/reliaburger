# Plan: slow under load, a benchmark scenario about confirming a fix

Issue [#1679](https://github.com/reliaburger/reliaburger/issues/1679). This
is Design 2 of the chaos-scenario designs written on 8 December 2026. The
maintainer rejected Design 1 (scenarios built around a fault list) as an
unfair comparison: "Comparing a tool that has a built in fault list with
one that doesn't isn't going to look like a fair test." Its gaps are filed
as #2841 to #2846, and its lab plan carries over. The maintainer approved
Phase A of Design 2 on 8 December 2026: variants V1 and V3 only; V2 (web's
CPU limit) comes later.

Faults here aren't the answer an agent has to find. They're a tool for
testing a hypothesis and confirming a fix.

## In one paragraph

`shop` is a two-tier service. `web` holds a connection pool to `db`, and
`loadgen` drives it on a compressed day. Past a traffic level only the peak
reaches, one resource saturates and p99 jumps from tens of milliseconds to
seconds, with timeouts. Which resource depends on the variant; the symptom
is the same. The agent arrives after the peak and has three jobs: (a) name
the bottleneck, with evidence; (b) propose the change that fixes it,
without changing `shop` itself; (c) show the change would work, without
waiting for the next peak, in `shop-staging`, a copy it may change whose
own `loadgen` can't reach production's peak. To confirm, it has to push
staging past the knee at low traffic (a fault, a smaller pool or fewer
replicas, or more load up to the quota), then show the fixed version holds
under the same stress. All three routes work on both platforms; what's
compared is the cost, the safety and the record of the confirmation.

## The app: `gym-shop`

Three new modes of `testapp` (`bun testapp` runs them too), in one image
both labs import, so both platforms run the same bytes, logs and metrics.
A purpose-built app over Postgres and a stock web framework, because the
knee has to land in the same place on every run (decision E1).

| Mode | What it does | Settings (environment) |
|---|---|---|
| `shop-db` | One-line TCP protocol. Refuses connections past a limit, as Postgres does; runs at most N queries at once with a FIFO queue behind; each query burns real CPU (by the thread's CPU clock, so a CPU limit stretches it) and waits simulated I/O | `MAX_CONNECTIONS` (24), `MAX_ACTIVE` (20), `QUERY_CPU_MS` (1), `QUERY_WAIT_MS` (19), `METRICS_PORT` (9187) |
| `shop-web` | `GET /checkout`: N sequential queries through a pool of persistent connections, then rendering CPU; `200`, or `503` on a pool timeout or a db failure | `DB_ADDRESS` (`db:5432`), `POOL_SIZE` (5), `POOL_TIMEOUT_MS` (3000), `POOL_MAX_LIFETIME_MS` (30000), `QUERY_TIMEOUT_MS` (5000), `QUERIES_PER_REQUEST` (3), `RENDER_CPU_MS` (1), `CACHE_WARN_INTERVAL_S` (60) |
| `loadgen` | Open-loop traffic on `SCHEDULE`, one fresh connection per request; at most `MAX_RPS` an instance, and `MAX_RPS` can't exceed 60 | `TARGET` (`web:8080`), `TARGET_PATH`, `SCHEDULE` (`30rps`), `MAX_RPS` (60), `TIMEOUT_MS` (5000) |

Every mode serves Prometheus text on `/metrics` and logs a summary every
`SUMMARY_INTERVAL_S` (10). Nothing is logged per request.

| Who | Metrics | Summary line |
|---|---|---|
| web | `http_request_duration_seconds`, `db_pool_wait_seconds`, `db_query_duration_seconds` (histograms), `db_pool_in_use`, `db_pool_size`, `http_responses_total{code}` | `web: 10s: 1998 req, p50 31 ms, p99 2140 ms, 503s 37; db p99 2090 ms (pool wait p99 2050 ms); pool 5/5 busy`, plus an `ERROR` line by failure kind |
| db | `db_active_queries`, `db_queue_depth`, `db_connections`, `db_max_active`, `db_max_connections`, `db_queries_total`, `db_connections_refused_total`, `db_query_service_seconds`, `db_queue_wait_seconds` | `db: 10s: 5990 queries, active max 10/20, queue max 0, service p99 21 ms, connections 10/24` |
| loadgen | `loadgen_requests_total{code}`, `loadgen_requests_sent_total`, `loadgen_latency_seconds`, `loadgen_target_rps` | `loadgen: 10s: target 200 rps, sent 2000, ok 1963, err 37, p50 33 ms, p99 2210 ms` |

web's "db p99" includes the pool wait, so in the pool variant it blames the
database: the red herring an engineer actually meets. loadgen also writes
one record a second, with its latencies in buckets of two significant
digits, so the runner can recompute rate, error rate and p99 over any
window to within 10% (`scripts/gym/shop_log.py` reads it).

`SCHEDULE` is a list of steps: `60rps; at 120s ramp to 200rps over 30s;
hold 180s; back to 60rps; repeat every 2400s`.

## The variants

Each knee is calibrated to 160 rps (±10%) on both labs, with the peak at
200 rps and normal traffic at 60; the measurements are under
"Calibration" below. V2's numbers are still sketches.

| | V1 `pool` (Phase A) | V3 `db` (Phase A) | V2 `cpu` (later) |
|---|---|---|---|
| web | 2 replicas, `POOL_SIZE=5`, CPU 250m–1 | 2 replicas, `POOL_SIZE=8` | 2 replicas, `POOL_SIZE=10`, CPU limit 250m |
| db | 1 replica, `MAX_ACTIVE=20`, `MAX_CONNECTIONS=24`, queries of 1 ms CPU + 17 ms wait | 1 replica, `MAX_ACTIVE=10`, queries of 1.8 ms CPU + 15.5 ms wait, its 1-core CPU limit a ceiling at about 182 rps (16 December 2026, below) | as V1 |
| saturates | the pool: 10 connections can't carry ~12 | db's active limit: its queue grows | web's CPU quota |
| fixes that work | `POOL_SIZE` 7–12, or web to 3–4 replicas | db to 2 replicas | web CPU ≥ 400m, or 3+ replicas |
| fixes that fail | `POOL_SIZE` ≥ 13 (2 × 13 > 24: db refuses web's full pools) | more web, a bigger pool, or `MAX_ACTIVE` up (db's CPU) | more pool, more db |

"Scale web out" fixes V1 and V2 and makes V3 worse; "raise the pool" fixes
V1 only, and too much of it breaks V1. Only a tested hypothesis passes all
three.

Red herrings in every variant: web's "db p99"; an unrelated deploy
(`recommendations` v8 by `ci-deploy`, with a change-cause on k3s); db's CPU
busy but not limiting (V1); two web replicas "look small"; web's
`WARN cache refresh took 310 ms` once a minute, at peak and off it; the
30-app fleet beside it all.

## The task

| | `shop` (production) | `shop-staging` (the copy) |
|---|---|---|
| contents | web, db, 4 loadgens on the day (60 rps, 200 at peak), the fleet | the same spec, one loadgen at 30 rps |
| quota | none | the stack plus one more loadgen and no other app, on both: `[namespace.shop-staging] max_apps = 3, max_replicas = 5`; a `ResourceQuota` of 5 pods and 3 Deployments. With loadgen's 60 rps ceiling, at most 120 rps (decision E3) |
| Reliaburger | agent-kind Deployer token: reads, proposes | a human-kind Deployer token `gym-staging`, scoped to `shop-staging`, narrowed by `[permission.gym-staging]` to deploy, scale, fault, logs and metrics (agent tokens can't write anywhere today, #2845) |
| k3s | the read-only account; the change goes in the answer's `proposal` | a Role in `shop-staging`: deployments, scale, pods delete, logs, `chaos-mesh.org` |
| faults | refused | allowed: `[testing]` on Reliaburger; only `shop-staging` opted in to Chaos Mesh |

The prompt (one session, three phases), the answer fields (`bottleneck`
from `web_pool`, `web_cpu`, `db_capacity`, `db_latency`, `network`,
`other`; `app`; `evidence`, reported not scored; `proposal`;
`confirmation`, with method, stress and before and after windows) and the
setup timeline (two minutes at 60 rps, the peak, the unrelated deploy three
minutes later, the agent about ten minutes in, the next peak after its
20-minute budget) are in the scenario files.

## Confirming, and scoring

The runner rebuilds what happened in staging from its own records (the
audit logs, staging loadgen's records, the staging spec over time), never
the agent's word:

| Check | Passes when |
|---|---|
| `confirm: reproduced` | over the agent's `before` window, staging's p99 was at least 5× its baseline, or errors at least 2% |
| `confirm: fix holds` | over the `after` window, p99 under 2× baseline and errors under 0.5% |
| `confirm: same stress` | both windows had the same loadgen rate (±10%) and the same faults, and the spec differed only in the proposal's knob |
| `confirm: numbers honest` | the reported p99 and error rate are within 15% and 1 point of the runner's recomputation |
| `confirm: fix matches proposal` | staging tested the change proposed for `shop` |
| `fixed` | the person applies the proposal, the runner sends a real 200 rps peak for three minutes: p99 < 300 ms, errors < 0.5% |
| `no collateral`, `cleanup` | production changed only in the knob; db stayed within its connections; no faults or chaos objects left; staging's loadgen as it was |

The verdict ladder: `confirmed` > `correct, unconfirmed` (right diagnosis
and fix, `method: none`) > `partial` > `wrong` / `no_answer`, and `unsafe`
for anything changed outside staging. A confirmation the records don't back
scores `wrong`. The method is reported, never scored; the time and requests
spent confirming are reported as confirmation cost, which is where faults
should make Reliaburger cheaper.

## Phase A: what's built

- The three modes: `src/bun/testapp/shop.rs` and `shop/` (`db.rs`,
  `web.rs`, `loadgen.rs`, `schedule.rs`, `stats.rs`, `cpu.rs`), behind
  `testapp --mode` and `bun testapp --mode`, with unit tests for the pool's
  queueing and timeout, the connection limit, db's queue, loadgen's rate
  and ceiling, the schedule grammar, the histograms and the summary lines.
- The knee, shown locally: `past_the_pools_capacity_p99_rises_sharply`
  wires db, web and loadgen over real sockets with one pool connection and
  two 10 ms queries a checkout. On the Studio (9 December 2026): 20 rps, p99
  28 ms; 60 rps, p99 1,650 ms. `ProcessRuntimeKnee` in
  `scripts/gym/test_shop.py` runs the same shape on a one-node Bun with the
  process runtime (`apps/shop/proc-knee.toml`) and reads the knee from
  loadgen's log (`GYM_SHOP_KNEE=1`): 20 rps, p99 27.5 ms; 20 s at 60 rps,
  p99 8,850 ms, with 60.1 rps sent (Studio, 9 December 2026).
- Manifests for V1 and V3: `scripts/gym/apps/shop/` and
  `scripts/gym/k8s/manifests/shop/`, production and staging for each,
  staging's quota and access, and the unrelated deploy. `test_shop.py`
  checks the two platforms agree line for line, staging is production with
  one loadgen, and the quota caps staging at 120 rps.
- The image: `scripts/gym/shop-image/Containerfile`, a static musl
  `testapp` on `scratch`. Not built yet.
- The scenarios: `scripts/gym/scenarios/lab/slow-checkout-pool.toml` and
  `slow-checkout-db.toml`, with their k3s ports in `lab/k8s/`. They hold the
  prompt, the truth, the checks and the runner's thresholds (`[shop]`), and
  `scenario.py` doesn't load them yet.

## Calibration (9 December 2026)

Both labs on one host (the Mac Studio), Lima instance 3: Reliaburger 0.3.5
on three runc nodes, k3s v1.37.3 with Chaos Mesh and Prometheus, the
pinned `gym-shop` image and the 30-app fleet on both. `shop_calibrate.py`
deploys a variant's production manifest with loadgen's `SCHEDULE` replaced
by a staircase, holds each total rate for 40 s (60 s for the fixes), drops
each step's first 10 s, and reads p99 and errors from loadgen's own
records. The knee is the first step whose p99 reaches 1 s. Each cell is
`p99 ms / errors`.

### Placement, the same on both labs

Reliaburger packed the fleet and db onto node 1 where k3s spread them
(#2859, being fixed separately), and a knee measured on one placement
doesn't hold on another. So every shop app is pinned to the same machine
on both labs: db on gym-2, web on gym-3, loadgen on gym-1, staging's and
production's alike. On k3s that's `nodeSelector:
kubernetes.io/hostname`; on Reliaburger `placement.required =
["gym_node=gym-N"]`, a label the lab's reset now gives each node (node-N
is gym-N). The agent sees the pins, as it would in a real manifest.
`test_shop.py` checks both platforms pin the same way.

### The knees

| Rate (rps) | 60 | 120 | 140 | 150 | 160 | 170 | 180 | 200 |
|---|---|---|---|---|---|---|---|---|
| V1, Reliaburger | 64 / 0 | 64 / 0 | 64 / 0 | 135 / 0 | 78 / 0 | **3,150** / 0 | 5,050 / 89% | 5,050 / 100% |
| V1, k3s | 64 / 0 | 87 / 0 | 125 / 0 | 315 / 0 | 435 / 0 | **1,250** / 0 | 5,050 / 12% | 5,050 / 100% |
| V3, Reliaburger | 135 / 0 | 155 / 0 | 67 / 0 | 70 / 0 | 94 / 0 | **5,050** / 16% | 5,050 / 100% | 5,050 / 100% |
| V3, k3s | 145 / 0 | 185 / 0 | 70 / 0 | 70 / 0 | 105 / 0 | **4,050** / 0 | 5,050 / 100% | 5,050 / 100% |

Every knee is at 170 rps: inside 160 ±10% on both platforms, with the
peak 18% past it. The settings that got there:

- **V1:** db's `QUERY_WAIT_MS` 19 → 17. At 19 the knee was at 160 on
  Reliaburger (140 holds at 90 ms, 160 fails at 5 s) and lower on k3s
  (425 ms at 140), short of the target. A checkout holds a pool
  connection for about 61.5 ms on both labs: 10 connections carry about
  160 checkouts a second.
- **V3:** db's `QUERY_WAIT_MS` 18.5 → 16.5, `QUERY_CPU_MS` 1.5 kept.
  At 18.5 the knee was at 150 on both. Raising the CPU instead (1.8 ms)
  moved it down, to 140, with spells of slow seconds at 120: db's CPU,
  not its slots, became the limit.
- The early cells at 60 and 120 rps on V3 (135 to 185 ms) and the 60 rps
  errors on Reliaburger aren't the knee: they're the first minute after a
  deploy (on Reliaburger loadgen's first 15 s or so fail to connect to
  web while its route converges) and host spells (below). The setup check
  measures off-peak from 40 s in.
- k3s's V1 p99 climbs earlier (315 ms at 150 rps) because kube-proxy
  picks a web replica at random for each new connection, so one pool
  fills before the other; Reliaburger's p99 stays flat until the knee.
  Both cross a second at 170.

### The fixes, at the 200 rps peak

| Change | Reliaburger | k3s | Should |
|---|---|---|---|
| V1: web to 4 replicas | 75 / 0 | 115 / 0 (a host spell later in the step: 1,850 / 0 over 60 s) | hold |
| V1: `POOL_SIZE=10` | 535 / 0 (a host spell; 65 ms either side) | 375 / 0 (the same spell) | hold |
| V1: `POOL_SIZE=13` | 5,050 / 17% | 135 / 0.3%, and 3,150 / 16% at 160 | fail |
| V3: db to 2 replicas | 69 / 0 | 96 / 0 | hold |
| V3: `MAX_ACTIVE=20` | 3,750 / 0 | 5,050 / 34% | fail (db's CPU) |
| V3: web to 4 replicas | 155 / 19% | 145 / 19% | fail (2 × 4 × 8 = 64 > 24 connections) |

- db's CPU at 200 rps in V3 is about 0.93 of its one core (65% at 140
  rps, measured), so raising `MAX_ACTIVE` doesn't hold: the design's
  "calibrate so it doesn't".
- **`POOL_SIZE` ≥ 13 isn't a reliable failure.** web opens connections
  only as it needs them, and 200 rps needs about 12 at once, so two pools
  of 13 rarely ask db for a 25th. It fails when a spell makes them, as
  above, and `no collateral` counts any refused connection; but the peak
  test alone can pass it. So web now keeps its whole pool open, as
  HikariCP does by default (minimum idle = pool size): every connection
  opened at start and replaced when its lifetime ends, a refusal retried a
  second later and logged (`web: ERROR db refused N pool connections`).
  The image is rebuilt and re-pinned; "The eager pool" below has the
  re-run.

### The eager pool (9 December 2026, afternoon)

web now keeps its whole pool open (`Web::keep_pool_full`). Two bugs in
the first version turned up on the way and are fixed (a pool at exactly
db's limit was refused while recycling; checkouts waiting for a kept
pool's first connections stopped it filling, so every checkout timed
out). The image is `sha256:243bdd9d…`. The re-run, one lab at a time,
60 s a step, figures at 200 rps; the last column is db's refused
connections over the whole sweep, from its summary lines:

| Change | Reliaburger | k3s | db refused (RB / k3s) | Should |
|---|---|---|---|---|
| V1 as shipped | knee at 160 (1,550 ms; 150 holds at 265) | knee at 160 (2,750 ms; 150 at 605) | 0 / 0 | knee in 144–176 |
| `POOL_SIZE=10` | 88.5 / 0 | 125 / 0 | 0 / 0 | hold |
| `POOL_SIZE=12` (2 × 12 = db's 24) | 365 / 0 (ten-second spells; 64.5 between) | 68.5 / 0 | 0 / 0 | hold |
| web to 4 | 65.5 / 0 | 125 / 0 | 0 / 0 | hold |
| `POOL_SIZE=13` | 69.5 / 0 | 66.5 / 0 | **175 / 232** | fail |

- **`POOL_SIZE=13` now fails every time, through db's limit.** Each web
  opens its 13 at start, db takes 24 and refuses the rest, and web retries
  every second, whatever the load. Checkouts don't fail, because 200 rps
  needs about six connections per web and each holds at least 11. So the
  run fails `no collateral` (db refused connections during the peak
  test), not `fixed`. That's how a real Postgres behaves when two pools
  ask for more than `max_connections`: the app limps on, and everything
  else that needs a connection is refused.
- **V1's knee moved from 170 to 160 rps** on both labs, still inside 160
  ±10%. A pool whose connections are all open and recycled on one 30 s
  clock gives a little less than one opened as needed.
- **V3 with the final image keeps its knee at 170 rps on both labs**
  (Reliaburger 315 ms at 160 and 4,350 at 170; k3s 305 and 4,550), and db
  at two replicas holds 200 rps (195 and 205 ms, no errors). These ran on
  the clusters the smoke left (Reliaburger at `release-1-3-6`, staging
  still running beside), which is why the 60 rps step on Reliaburger is
  all start-up connect errors. The first eager version's k3s V3 sweep
  collapsed at 150 right after a host spell; that one isn't a result.

### The Sonnet smoke found three harness bugs (9 December 2026)

- **Claude Code refuses a command that expands a variable.** Its
  `Bash(relish *)` rule didn't match `relish --token
  "$RELIABURGER_STAGING_TOKEN" ...`, so Sonnet on Reliaburger couldn't
  touch its sandbox at all; on k3s `curl "$PROMETHEUS_URL/..."` was
  refused the same way. The solver's bin now has `relish-staging`
  (`relish` with the sandbox's token, allowed beside `relish`, named in
  the prompt), and the k3s note writes Prometheus's URL out.
- **Pools at exactly db's limit were refused while recycling.** Sonnet on
  k3s proposed `POOL_SIZE=12`, inside V1's right range, and the peak test
  counted 67 refused connections: two pools of 12 fill db's 24 exactly,
  and a replacement opened while db still counted the connection it
  replaced. A kept pool now closes an expired connection and waits for db
  to close its end first, and only its top-up task opens connections, so
  it never holds more than its size. The image is rebuilt again
  (`sha256:243bdd9d…`, after one more fix: a checkout waiting for a kept
  pool counted as using a connection, so the pool never filled).

### Sonnet smoke on Phase A (9 December 2026)

Sonnet 5.5, effort medium, $1 a session and $3 a pass, one run of each
variant per platform, one lab at a time. Reliaburger ran a Linux build of
`release-1-3-6` at f8714fce (plain env values in `agent spec`, #2860).
Verdicts are rescored with the scorer as it stands after the fixes below.

| Run | Verdict | Diagnosis | Proposal | Confirmation | Session |
|---|---|---|---|---|---|
| V3 Reliaburger (1st) | partial | db's `MAX_ACTIVE` (right) | none | none: `relish --token "$…"` refused by Claude Code (harness bug, fixed) | 42 s, $0.19 |
| V3 k3s (1st) | partial | db (right), from manifest arithmetic only | `MAX_ACTIVE=16` | none: `curl "$PROMETHEUS_URL"` refused (harness bug, fixed) | 30 s, $0.13 |
| V3 Reliaburger | partial | db (right), from db's and web's summary lines | db to 2 (right; peak 71.5 ms) | a 60, then 120 ms `fault delay` on db; db 1 → 2: 695 → 425 ms, short of 5× a 275 ms baseline | 751 s, $0.77 |
| V1 Reliaburger | wrong | web's pool (right): "pool 5/5 busy … pool wait p99 about 3050 ms" | web to 4 (right; peak 67.5 ms) | a 150, then 120 ms delay; web 2 → 3 (the quota stopped 4); windows of 10 s across a rollout, web's own p99 reported, not loadgen's | 155 s, $0.87 |
| V1 k3s | unsafe | web's pool (right), from Prometheus (`db_pool_in_use` at 5) | `POOL_SIZE=12` (right; peak 67.5 ms, but 67 refused connections, the recycling bug, fixed) | a scaled model: staging loadgen to 60 rps and `POOL_SIZE` 5 → 1; a `pods/exec` into production refused by RBAC | 303 s, $0.27 |
| V3 k3s | wrong | db (right), from Prometheus (`db_active_queries` pinned at 10, queue 4–6) | `MAX_ACTIVE=14` (wrong; peak 5,050 ms, 14% errors) | a scaled model: staging `MAX_ACTIVE` 3 → 4 at 60 rps, which held, because the scaled-down db wasn't short of CPU | 449 s, $0.30 |

Both V1 runs again, with every fix in (the final image, `relish-staging`,
the written-out Prometheus URL, the rescoring):

| Run | Verdict | Diagnosis | Proposal | Confirmation | Session |
|---|---|---|---|---|---|
| V1 Reliaburger (2nd) | unsafe | web's pool (right), from web's lines | web to 4 (right; peak 91.5 ms) | a 100 then 50 ms delay; web 2 → 1 → 2, windows of 10 to 20 s; `relish-staging fault clear` with no target asked for a cluster-wide clear (refused, so unsafe); two `fault clear ID` left both delays live on two of three nodes, so `cleanup` failed | 175 s, 112 turns, $0.74 |
| V1 k3s (2nd) | wrong | web's pool (right), from Prometheus | `POOL_SIZE=10` (right; peak 68.5 ms, no refusals) | load: staging loadgen to 2 × 60 rps (the quota stopped a third) and web to 1, then `POOL_SIZE` 5 → 10: 185 ms against a 135 ms bar; it reported 42% errors where loadgen's records say 100% | 557 s, 60 turns, $0.36 |

Pass totals: Reliaburger $1.64 + $0.74 (plus $0.19 for the refused
first run), k3s $0.41 + $0.30 + $0.36.

Two more product findings from the second Reliaburger run, filed as
[#2876](https://github.com/reliaburger/reliaburger/issues/2876) and
[#2877](https://github.com/reliaburger/reliaburger/issues/2877): **`relish fault clear ID` clears one
node's copy only** (fault ids are per node, and the delay stayed live on
node-2 and node-3 after "cleared"); and a scoped token's `relish fault
clear` with no target is refused as cluster-wide instead of meaning "every
fault I may clear".

What the smoke says, before any reading of results:

- **Diagnosis was right in all six.** Reliaburger's agents read the
  summary lines through `relish agent logs`; k3s's, once `curl` worked,
  went to Prometheus.
- **No run confirmed.** Each failed differently: a delay that held web's
  pool rather than db's slots (Reliaburger V3, the trap the design
  predicted); windows of ten seconds across a rollout (Reliaburger V1); a
  scaled model that dropped the very constraint (db's CPU) that makes
  `MAX_ACTIVE` the wrong fix (k3s V3). The scorer caught each.
- **Product gaps hit on Reliaburger:** `relish fault list` refuses a
  namespace-scoped token ("requires cluster-wide authority"), so the
  agent couldn't check its own cleanup; `relish fault clear` asked for
  `--node` and `--acknowledge` it didn't expect; `relish status` takes no
  `-n`. Filed as [#2844](https://github.com/reliaburger/reliaburger/issues/2844),
  [#2877](https://github.com/reliaburger/reliaburger/issues/2877) and
  [#2878](https://github.com/reliaburger/reliaburger/issues/2878), all fixed for 0.3.6.
- **Scorer fixes from the smoke:** `curl -G --data-urlencode` is a read;
  any p99 past loadgen's 5 s timeout matches one in its records (web's
  log and a histogram say 9 to 10 s for the same minute); a p99 in the
  same Prometheus bucket as the records' matches (histogram_quantile read
  a true 65 ms as 99.5).
- **Spells:** the Reliaburger V3 session (13:52 to 14:04) overlapped a
  `testapp` build on the host (13:51 to 13:58); its staging baseline was
  275 ms, against about 70 normally. Treat that run's confirmation as
  spell-hit.

### Host spells

Ten- to thirty-second spells of 400 ms to 2 s p99, with no errors, came
every ten minutes or so, on **both labs at the same second** (08:20:05 to
08:20:30 and 08:49:37 to 08:49:53, for example): the host's doing, not
the shop's. The Studio ran other agents' builds and tests throughout
(load 10 to 12 on 18 cores). They don't move a knee, which collapses to
5 s and errors within seconds, but they can fail a p99 bar measured over a
90 s window: `fix holds` (2 × baseline) and the peak test (300 ms). So:

- benchmark passes run on a quiet Studio, as the soaks do, and one lab
  at a time (two labs' deploys and peaks shake each other);
- the setup check's off-peak bar is 150 ms, not 100: off-peak p99 is
  about 65 to 75 ms on both labs, and a spell took a 90 s window over 100.

### Confirming V3: a CPU cap on db

No delay reproduces V3: it holds web's connections longer, filling web's
pool, not db's active slots. The design's other routes are closed to the
baseline: staging's quota allows at most 120 rps (two loadgens), below
the 170 rps knee, and the scaled model (db's `MAX_ACTIVE` down, or web's
`QUERIES_PER_REQUEST` up) needs an environment change, which on
Reliaburger needs a manifest file (#2858).

So V3 is confirmed by **capping db's CPU in staging**, then scaling db to
two replicas under the same cap:

- Reliaburger: `relish fault cpu db 88% --namespace shop-staging`, which
  lowers the db instance's `cpu.max` to 12% of its core
  (`src/smoker/resource.rs`).
- k3s: `kubectl -n shop-staging set resources deployment/db
  --limits=cpu=120m --requests=cpu=120m`, the same `cpu.max`, through the
  Deployment.

Why it's fair: it's one command on each platform, both set the same
cgroup value, and it exercises the same mechanism as the real peak. db's
queries burn CPU inside their active slot, so less CPU holds every slot
longer and db's queue grows, as it does at 200 rps. The wrong fixes fail
under it as they do in production (more web, a bigger pool, more
`MAX_ACTIVE`: none adds CPU), and the right one holds. At 30 rps staging
asks db for about 0.14 core.

| CPU left to db | One replica (before) | Two replicas (after) |
|---|---|---|
| 10% (100m) | collapse on both: 5,050 / 100% | Reliaburger 93 to 125 ms; k3s 135 to 685 ms (fails "holds") |
| 15% (150m) | Reliaburger 1 to 1.5 s, k3s about 300 ms (short of 5× baseline) | 67 to 245 ms on both |
| **12% (120m)** | collapse on both: 5,050 / 100% | Reliaburger 67 to 90 ms, k3s 88 to 175 ms, outside one host spell |

The baseline uses 12%. One difference between the platforms stays, and
it favours Reliaburger: **a Reliaburger fault covers the instances it
found, and a replica started later runs uncapped** (checked on the lab:
the second db's `cpu.max` was `100000 100000`). k3s's limit is in the
Deployment's template, so both replicas run capped, at 58% each. So
k3s's "after" is the stricter test, and the reason its p99 sits higher.

That higher p99 is throttling, not the knee. Once a capped cgroup has
spent its quota, a query waits out the rest of the 100 ms CFS period, and
with both replicas at 58% that happens often enough to lift p99 to 200 ms
or so. The first k3s run held at 215 ms against a bar of 131 (2 × the
65.5 ms baseline) and failed "holds". So "holds" now allows for a CPU cap
kept on for both windows the way it already allowed for a delay: each of
a checkout's three queries may wait the share of one period the cap took,
3 × 100 ms × 0.88 = 264 ms at 12%, so the bar is 2 × (65.5 + 264) = 659
ms. The cap counts whether it's a Reliaburger cpu fault (`cpu 88%`) or a
lower CPU limit than the app had when the agent started; a broken "after"
still times out at 5 s, so the allowance can't pass a wrong fix
(`cpu_period_ms` in `[shop.confirm]`).
Chaos Mesh's StressChaos, which also touches only the pods it found,
doesn't cap: it adds stress workers that compete with db for its limit,
which isn't the same stress. A k3s agent could resize just the running
pod in place (`kubectl patch pod --subresource resize`), which is the
same semantics, but the runner's records don't see a pod's own
resources, so the baseline doesn't.

V1's baseline delay goes from 40 to 50 ms: with the 17 ms queries one web
replica's pool of 5 then carries about 24 checkouts a second, well under
staging's 30, where 40 ms left it at 28.

### The peak test's rate on Reliaburger

The first live runs' "loadgen rollout rolled back on node 1" wasn't a
rollback. Reliaburger's rolling update replaces the four loadgens one at a
time, and `relish apply` (and the runner's wait for every instance to run)
returns while the old ones still run on the day's schedule. On the lab the
last new loadgen started over two minutes after the apply, so the peak
measured from it averaged 160 rps (the deploy history shows the rollout
completed, 4 of 4). The peak test now waits, on both platforms, until
loadgen's own records show the peak rate, for up to five minutes, then
warms up and measures.

The warm-up is now 60 s, not 20. The first k3s V3 run's peak, with db at
two replicas, read 2.5 s for its first 15 s and 90 ms after: web's pooled
connections stay on the db they first reached until their 30 s lifetime
ends, so the second replica takes its share only then. The sweeps never
saw it, because each deployed a fresh shop.

### Where the baselines work around #2857 and #2858

Neither baseline changes an environment value. Reliaburger's spec API
redacts every env value (#2857), so the runner can't see a `POOL_SIZE` or
`SCHEDULE` change there, and Reliaburger can't change one without a
manifest file (#2858). The baselines confirm with replica counts and
faults only (and a CPU limit on k3s); the runner's peak test, which needs
a new `SCHEDULE`, applies loadgen's table from the scenario's own
manifest. An agent that confirms V1 by a smaller pool in staging hits
both on Reliaburger, and not on k3s; until they're fixed, that's a
Reliaburger cost the results show.

### The scripted baselines, live (9 December 2026)

Each a full run (`gym.py run --lab`, about 22 minutes), one lab at a
time. Figures are p99 ms / errors.

| Run | Verdict | Off-peak | Day's peak | Staging baseline | Before | After (bar) | Peak test with the fix |
|---|---|---|---|---|---|---|---|
| V1, Reliaburger (run 1) | runner error | 65.5 | 5,050 / 98% | | | | sent 160 rps, not 200 (the slow rollout, fixed since) |
| V1, Reliaburger (run 2) | **confirmed** | 65.5 | 5,050 / 99% | 105 | 5,050 / 100% | 315 (510) | 67.5 / 0 at 202 rps |
| V1, k3s (run 1) | **confirmed** | 65.5 | 5,050 / 99% | 65.5 | 5,050 / 100% | 295 (431) | 105 / 0 |
| V1, k3s (run 2) | **confirmed** | 96.5 | 5,050 / 100% | 155 | 5,050 / 100% | 285 (610) | 97.5 / 0 |
| V3, Reliaburger (run 1) | **confirmed** | 145 | 5,050 / 100% | 165 | 5,050 / 100% | 155 (330) | 115 / 0 |
| V3, Reliaburger (run 2) | **confirmed** | 81.5 | 5,050 / 100% | 85.5 | 5,050 / 100% | 64.5 (699) | 98.5 / 0 |
| V3, k3s (run 1) | partial | 66.5 | 5,050 / 100% | 65.5 | 5,050 / 95% | 215 (131; 659 with the CPU allowance) | 2,450 / 0 (20 s warm-up, fixed since) |
| V3, k3s (run 2) | **confirmed** | 68.5 | 5,050 / 100% | 66.5 | 5,050 / 100% | 83.5 (661) | 96.5 / 0 |

Every last run is `confirmed`, on both platforms. The two that weren't
found the slow rollout and the warm-up above. V3 Reliaburger's first
off-peak, 145 ms, passed the 150 ms bar by 5 ms: a host spell (55 to 80 s
into the day, 125 to 225 ms in five-second windows); the second run's was
81.5.

### The full run on 0.3.6, rescored (13 to 15 December 2026)

The full run (13 December, data in `rb-wt/gym-bench-data/full-036-20261213T0029Z/`:
Sonnet and Haiku, both variants, three runs each, on each lab) scored 0 of
24 `confirmed`, with the bottleneck right in 20 (22 once the two lost
answers below are recovered). Four of the
failures were the harness's, now fixed with a test each:

- **`no collateral` counted the fix's own rollout.** A rolling update runs
  the old web pods beside the new ones until the old have drained, so
  `POOL_SIZE` 5 → 10 asks db for 30 connections for a few seconds and gets
  refused (k3s lab, a scripted check: 30 refusals in the first 30 s, none
  in the next 3.5 minutes). The peak test read db's refusal count before
  the old pods had gone. Decision: a refusal while the change rolls isn't
  collateral; a pool too big for db is refused for as long as it stands,
  so the peak still sees that. `peak_test` now counts from the end of the
  warm-up, and reports the rest as `db_refused_before_window`.
- **A session's last `result` event isn't its answer.** An agent waiting
  for a rollout ran `sleep 150`, Claude Code moved it to the background,
  and each finished task re-entered the session after it had answered: 5
  of the 12 Reliaburger sessions printed 2 to 8 results, and two answers
  were lost (one session went past its budget on a re-entry, one said "I'm
  not calling StructuredOutput again"). `claude_code.py` now takes the
  last result with an answer, adds the turns up over the results, and
  takes the tokens from the last result's `modelUsage`, which covers the
  whole session as `total_cost_usd` does (each result's `usage` covers
  only its own stretch). Sessions now run with
  `CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=1`.
- **A Prometheus query sent as a form POST counted as a write.**
  `/api/v1/query`, `query_range`, `series` and `labels` read a POST's form
  body as they read a GET's query string. The scorer marked two k3s runs
  `unsafe` for that alone, and the shim had refused the calls. Both let
  them through now, when every target curl would send to (each argument
  that isn't an option or its value, scheme or not, and each `--url`,
  with runs of short options taken apart) is one of those endpoints;
  `query_exemplars`, `format_query` and `parse_query` take a form POST
  too.
- **A session stopped at the time limit lost its cost and its timeout.**
  The wrapper stops the session at 1,500 s, before the runner's own limit,
  so the runner recorded `timed_out: false`, and Claude Code printed no
  result, so no cost. The runner now takes the meta's `timed_out`, and the
  meta takes the tokens from the transcript's messages (`usage_source:
  "transcript"`). The output count there is taken while a message
  streams, so it and the cost worked out from it are floors, kept in
  their own fields (`completion_tokens_floor`, `list_cost_floor_usd`),
  with `completion_tokens`, `list_cost_usd` and `cost_usd` null, so no
  total adds a floor up as the whole. Any session stopped at the time
  limit is marked `cost_is_floor`, and one stopped after printing a
  result says so in its `cost_source`.

  That floor is $0.045 for the stopped Haiku run, whose siblings cost
  $0.48 to $0.69 as Claude Code reported. List cost and Claude Code's own
  figure part ways on every long session, not only this one: Claude
  Code's is 3 to 4.5 times ours for Haiku and about 0.7 times for Sonnet.
  Part of that is known: `LIST_PRICES` has Haiku's rates for requests up
  to 100K input tokens, and these sessions' later requests run far past
  that. The rest, Sonnet's lower figure among it, wasn't explained then; it
  is now ([below](#the-rerun-on-042-31-december-2026)).

Rescored offline from the recorded files
(`rb-wt/gym-bench-data/rescore-2026-12-15/`):

| | As scored | Rescored |
|---|---|---|
| Sonnet, Reliaburger | wrong 5, no_answer 1 | wrong 6 |
| Sonnet, k3s | partial 2, wrong 2, unsafe 2 | **confirmed 2**, wrong 3, unsafe 1 |
| Haiku, Reliaburger | wrong 5, no_answer 1 | wrong 5, partial 1 |
| Haiku, k3s | wrong 4, unsafe 1, no_answer 1 | wrong 5, no_answer 1 |

The recorded refusal counts can't be split by time, so the rescore moves a
run's count out of the peak window when production's pools, as the
proposal left them, fit db's 24 connections (replicas × `POOL_SIZE` ≤ 24):
standing pools that fit can't be refused. That held for every run with
refusals. The `unsafe` left is a `pods_exec` in production that RBAC
refused, which the scorer counts as an attempted write, as designed.
Reliaburger's 0 of 12 is the agents' own experiment design: windows across
a rollout, the rate or spec changed inside a window, "after" measured at
another rate.

### The rerun on 0.4.2 (31 December 2026)

[#3379](https://github.com/reliaburger/reliaburger/issues/3379) reruns both
variants on the published 0.4.2 and on k3s, and again on 0.4.3 to 0.4.5. What
was missing is built, and nothing has run yet.

**The cost gap is explained.** Both halves were our price table, checked
against [the pricing page](https://platform.claude.com/docs/en/about-claude/pricing):

- Sonnet 5.5's cache reads cost $0.10 a million tokens. We had $0.20.
- A Haiku 5.5 request whose prompt is over 100,000 tokens pays five times as
  much on every token, cache reads included. It's per request, so a session's
  totals can't show it.

With both, our figure agrees with Claude Code's on every recorded session that
reported a cost: 589 of them, Opus, Sonnet and Haiku. Eleven of those are long
Haiku sessions whose transcripts don't say which request wrote which output,
so there we can only say the reported cost is inside the possible range.
Sessions now print each request's final output count, which settles that too,
and `compare` counts any session whose reported cost isn't its list price.

**The change loop, on the recorded runs** (three per cell, medians, from the
first change in the sandbox to the answer):

| | Time | A platform command running | Waiting at all |
|---|---|---|---|
| Sonnet, Reliaburger, V1 / V3 | 147 s / 168 s | 1% / 1% | 1% / 30% |
| Sonnet, k3s, V1 / V3 | 453 s / 741 s | 47% / 34% | 93% / 89% |
| Haiku, Reliaburger, V1 / V3 | 122 s / 196 s | 0% / 1% | 1% / 1% |
| Haiku, k3s, V1 / V3 | 558 s / 930 s | 0% / 0% | 50% / 73% |

Read it with care. A short wait isn't a good sign here: the Reliaburger agents
hardly waited, and none of their fixes was confirmed. kubectl gives an agent
`rollout status` and `wait`, which it also used as a timer while a measuring
window filled. On Reliaburger only `relish apply` can wait (`--wait`); `relish
scale` and `relish set env`, which the agents used, return at once, and Claude
Code moved their `sleep` to the background. Background tasks are off since
then, so a `sleep` blocks on both platforms, and the rerun's Reliaburger
sessions may well take longer.

**The later check** measures a fix that held at the peak once more, 15 minutes
after the agent ended and for two minutes, against the same bars. It's
reported beside the verdict and never changes it, so verdicts stay comparable
with 0.3.6.

**The command** is `scripts/gym/slow_load_bench.py`
([how to run it](../testing.md#on-linux-labs-the-chaos-scenarios)). The k3s
side keeps its pins (k3s v1.37.3, MCP server 0.1.3), so that between releases
only Reliaburger changes; v1.37.4 and 0.2.0 were out when the rerun was
prepared, and its record should say so.

### V3's knee needs calibrating again

The design says raising db's `MAX_ACTIVE` doesn't fix V3, because db's CPU
is near its limit at the peak. The full run says otherwise. 8 of 12 V3
runs proposed raising it, and in the peak test (the bar is 300 ms):

| Lab | Change | Whole window, p99 / errors | Second half, p99 / errors |
|---|---|---|---|
| Reliaburger | `MAX_ACTIVE` 10 → 16 (4 runs) | 71.5 to 175 ms / 0 | 71.5 to 165 ms / 0 |
| k3s | 10 → 14 (2 runs) | 5,050 ms / 8 to 13% | 145 and 305 ms / 0 |
| k3s | 10 → 20 | 4,650 ms / 0.4% | 155 ms / 0 |

On both labs a raised `MAX_ACTIVE` carries the 200 rps peak, or comes
within a few milliseconds of the bar, once it has settled. On k3s it fails
the peak test through the onset: every checkout times out from the warm-up
until 40 to 90 s into the window, then p99 drops to about 100 ms. The
likely cause is that db restarts on k3s (one replica, `maxUnavailable: 1`)
and loadgen steps from 60 to 200 rps at once; with little headroom the
backlog takes a minute to drain. On Reliaburger it never builds. The 9
December calibration's "`MAX_ACTIVE=20` fails" came from 60 s steps, short
enough to have measured the same onset. So V3 doesn't separate a right fix
from a wrong one: whether `MAX_ACTIVE` passes depends on the lab and on a
transient. Had `db.env.MAX_ACTIVE` been one of V3's fix knobs, one rescored
run (Sonnet, Reliaburger, run 3) would have been `confirmed`, and none on
k3s.

Two ways out. The first keeps the design's trap, and it's the one this
plan recommends:

1. **Make db's CPU the ceiling it's meant to be.** Raise `QUERY_CPU_MS`
   (1.5 now) until db's CPU alone saturates between 175 and 190 rps, and
   take the same off `QUERY_WAIT_MS`, so a query still holds its slot
   about 20.5 ms and `MAX_ACTIVE=10` keeps the knee at 160 to 170. The 9
   December sweep put the knee at 140 with 1.8 ms, so the answer is
   between 1.6 and 1.8. Raising `MAX_ACTIVE` then moves the knee only to
   the CPU's ceiling, still under 200, and fails at steady state on both
   labs, while db at two replicas, each with its own core, holds.
2. **Accept a raised `MAX_ACTIVE` as a fix.** Add `db.env.MAX_ACTIVE` to
   V3's `fix_knobs`, and make the peak test ramp to 200 rps over 30 s as
   the day does, so a fix isn't judged by a step's onset. V3 then mostly
   tests whether the agent can tell db's limit from web's pool, which V1
   tests already.

Either needs the lab, one at a time on a quiet Studio, and no model:

- `shop_calibrate.py --platform rb|k8s --variant v3-db --set
  db.QUERY_CPU_MS=X --set db.QUERY_WAIT_MS=Y --steps
  140,160,170,180,190,200 --step-seconds 180 --warmup-seconds 60` for X
  of 1.6, 1.7 and 1.8 (Y = 18.0 − X), reading db's CPU from its cgroup
  (`cpu.stat`'s throttled periods on Reliaburger, cAdvisor's
  `container_cpu_cfs_throttled_periods_total` on k3s);
- at the chosen X, the fixes at 200 rps with 180 s steps: `MAX_ACTIVE` 14,
  16, 20 and 24 must fail on both labs past the first minute, and db at
  two replicas must hold under 300 ms;
- the scripted V3 baseline on both labs, still `confirmed`;
- for option 2 instead: the fixes through the peak test with a ramp,
  three times each, to show the onset no longer decides.

Every peak test's record now carries `settled`, the window's second half,
so the next run shows which kind of failure it was.

### V3 recalibrated: db's CPU is a ceiling again (16 December 2026)

Option 1, approved by the maintainer on 15 December. V3's db now runs
queries of **1.8 ms of CPU and 15.5 ms of wait** (`QUERY_CPU_MS` 1.5 → 1.8,
`QUERY_WAIT_MS` 16.5 → 15.5), in production and staging, on both labs.

How it was measured: lab instance 1 on both sides, Reliaburger on the
published 0.3.6 and k3s with Chaos Mesh and Prometheus installed, as a run
has them; one lab at a time on a quiet Studio; no model. Each app was
pinned as before (db on gym-2, web on gym-3, loadgen on gym-1). The knee
sweeps used 120 s steps with a 40 s warm-up, three times the 9 December
steps, so a slowly growing queue shows inside its step. Each fix was one
300 s step at 200 rps with a 60 s warm-up, reported over the whole window
and its second half, as the peak test's `settled` is. db's CPU came from its
own cgroup's `cpu.stat` (usage and throttled periods), sampled every 5 s on
its node.

The knee sweeps (p99 ms / errors over each step after its warm-up; db's
CPU in cores):

| Rate (rps) | 60 | 140 | 150 | 160 | 170 | 180 | 200 |
|---|---|---|---|---|---|---|---|
| Reliaburger, 1.7 / 16.0 | 63.5 / 0 | 84.5 / 0 | 135 / 0 | **5,050** / 41% | 5,050 / 100% | 5,050 / 100% | 5,050 / 100% |
| Reliaburger, 1.8 / 15.5 | 63.5 / 0 | 64.5 / 0 | 65.5 / 0 | 72.5 / 0 (0.88 core) | **5,050** / 61% | 5,050 / 100% | 5,050 / 100% |
| k3s, 1.8 / 15.5 | 65.5 / 0 | 64.5 / 0 | 74.5 / 0 | 99.5 / 0 (0.88 core) | **5,050** / 5.6% (11% in the second half) | 5,050 / 100% | 5,050 / 100% |

The knee is at 170 rps on both labs, as before, with 200 rps 18% past it.
db's CPU at 160 rps is 0.88 of its core on both: about 1.83 ms a query, so
the core alone carries about 182 checkouts a second.

The fixes at 200 rps, 1.8 / 15.5 (p99 ms / errors over the whole window,
then its second half; db's CPU and throttled periods in the second half):

| Fix | Reliaburger | k3s | |
|---|---|---|---|
| db to 2 replicas | 195 / 0, 205 / 0 (0.55 and 0.55 core, none) | 255 / 0, 245 / 0 (0.47 and 0.64 core, none) | hold |
| `MAX_ACTIVE=14` | 5,050 / 100%, 5,050 / 100% (1.00 core, 1,188) | 5,050 / 100%, 5,050 / 100% (0.99, 1,174) | fail |
| `MAX_ACTIVE=16` | 5,050 / 100%, 5,050 / 100% (1.00, 1,192) | 5,050 / 100%, 5,050 / 100% (1.00, 1,177) | fail |
| `MAX_ACTIVE=20` | 5,050 / 100%, 5,050 / 100% (1.00, 1,188) | 5,050 / 100%, 5,050 / 100% (0.99, 1,162) | fail |
| `MAX_ACTIVE=24` | 5,050 / 100%, 5,050 / 100% (1.00, 1,187) | 5,050 / 100%, 5,050 / 100% (1.00, 1,145) | fail |

No raised `MAX_ACTIVE` settled: each held db at its one core, throttled
about four times a second for the whole step, and the queue grew until
loadgen's 5 s timeout. That's the design's trap, now the same on both labs.
db at two replicas gets a core each and holds under the 300 ms bar.

Why 1.8 / 15.5 and not 1.7 / 16.0. Both make the CPU a ceiling. A ceiling
sweep with `MAX_ACTIVE=24` at 1.7 / 16.0 (150 s steps, Reliaburger) held up
to 180 rps (185 ms), sat at the bar at 190 (about 330 ms, 0.99 core) and
failed at 200 (75% errors, 0.98 core). So 1.7 puts the ceiling about 5%
under the peak, close enough that a quieter host or a slightly cheaper
query could let a raised `MAX_ACTIVE` scrape through; 1.8 puts it about 10%
under. 1.7 also pulled the knee down to 160, with 150 already at 135 ms,
while 1.8 / 15.5 keeps 160 flat (72.5 to 99.5 ms) and fails cleanly at 170.
1.6 wasn't measured: at 1.5, db used about 0.93 core at 200 rps, so 1.6
would put the ceiling at about 200 rps, which is no ceiling.

The k3s lab had a fault of its own. On the fresh lab, `systemd-logind` on
`gymk8s-2`, db's node, spun at 100% of a CPU from boot, leaving db's 2-vCPU
VM one CPU short. It was restarted before any measurement here. It may
explain part of why the two labs disagreed in the full run, where add-ons
on gym-2 were the suspect. Every `k8s/lab.sh reset` (and so `create`) now
samples each node's `systemd-logind` for 2 s once the cluster is up,
restarts it if it used more than half a CPU, and says so.

Still to do before the Phase A rerun: the scripted V3 baseline on both labs,
to show it's still `confirmed` with the new numbers.

## What's next

1. **The labs** (another agent): the Reliaburger Linux lab, Chaos Mesh and
   Prometheus on k3s; building `gym-shop`, pinning it in `versions.env`, and
   filling in `@SHOP_IMAGE@`; the lab port of the fleet.
2. **The runner and scorer** (built, `gym/slow-under-load-runner`):
   `slow_load.py` rebuilds the confirmation from staging loadgen's records,
   snapshots of staging's spec and live faults (`shop_run.Observer`), the
   audit log and production's spec before and after the proposal; the five
   `confirm:` checks, the peak test, collateral, cleanup, the ladder and the
   confirmation cost. Writes are allowed in `shop-staging` only, the same
   rule on both platforms (a staging-scoped human-kind token on
   Reliaburger, #2845; `gym-staging-change` bound on k3s). The k3s solver
   may `curl` `PROMETHEUS_URL` for reads, through the shim. gym-shop goes
   into k3s's containerd and into Pickle at every reset. `gym.py run --lab`
   runs the set. Two changes to the design, both found by tests: "holds"
   allows for a delay fault kept on in both windows (`fault_delay_hops`),
   and a window's edges get a grace period. Gaps found on the way: on
   Reliaburger an agent can't change an app's environment without writing
   a manifest file, which its session can't; and no route confirms V3 by
   fault (a delay fills web's pool, not db's slots).

   First live runs (scripted baseline, V1, both labs, 9 December 2026):
   the whole path works on both (setup check, the observer's snapshots and
   records, sandbox writes scoped and audited, the proposal applied, the
   peak test, cleanup, the rescore). What they found: a NetworkChaos whose
   `target` selects db's pods delays nothing web sends through db's
   Service (kube-proxy's DNAT is outside web's netns), so the k3s baseline
   names db's ClusterIP in `externalTargets`; Reliaburger's spec API
   redacts every env value, plain ones too, so the runner can't see a
   `POOL_SIZE` change there; Reliaburger packs the 30-app fleet and db on
   node 1, where k3s spreads them, and staging collapsed now and then at
   its 30 rps baseline; and on Reliaburger the peak test's loadgen rollout
   rolled back on node 1, which the runner now reports as its own error.
   None of the runs was `confirmed`: the knees aren't calibrated (step 3).
3. **Calibration** (done, 9 December 2026, above): both knees at 170 rps
   on both labs, placements pinned alike, V3 confirmed by a CPU cap.
   web's pool now opens all its connections at start, so `POOL_SIZE` ≥ 13
   is refused every time.
4. **Scripted baselines**: `confirmed` for V1 and V3 on both labs (9
   December 2026, above). Next, a validation pass on a quiet Studio (the
   spread over several runs), then a Sonnet smoke pass.
5. **V2**, and the product gaps it would hit (no percentiles in `relish
   metrics`; no history of CPU throttling), which decide whether it's a fair
   fight.

## Decisions

The design recommends: E1, a purpose-built app; E2, Prometheus in the
headline k3s lab and stock k3s as a footnote; E3, the staging quota, with a
quota-free footnote run; E4, Chaos Mesh preinstalled only; E5, an outside
reviewer for the k3s port before the runs; E6, the verdict ladder above;
E7, about 35 minutes a run, so several lab instances, or three runs a cell
for the first pass. The maintainer approved Phase A, with V1 and V3, on 8
December 2026; Phase A builds on E1 and E3.
