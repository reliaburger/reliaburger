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
| db | 1 replica, `MAX_ACTIVE=20`, `MAX_CONNECTIONS=24`, queries of 1 ms CPU + 17 ms wait | 1 replica, `MAX_ACTIVE=10`, queries of 1.5 ms CPU + 16.5 ms wait, CPU near its 1-core limit at peak | as V1 |
| saturates | the pool: 10 connections can't carry ~12 | db's active limit: its queue grows | web's CPU quota |
| fixes that work | `POOL_SIZE` 7–12, or web to 3–4 replicas | db to 2 replicas | web CPU ≥ 400m, or 3+ replicas |
| fixes that fail | `POOL_SIZE` ≥ 13 (2 × 13 > 24) | more web or a bigger pool | more pool, more db |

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
3. **Calibration** on both labs to a knee of 160 rps ±10%, including V3's
   db CPU so raising `MAX_ACTIVE` doesn't help, and a check that a staging
   rollout fits the quota on Reliaburger.
4. **Scripted baselines**, a validation pass, then a Sonnet smoke pass.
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
