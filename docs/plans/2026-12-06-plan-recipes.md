# Plan: recipes, the burger your way

At a meetup in Uruguay someone asked the obvious question: why does every
Reliaburger come with everything on it? Maybe I want mine without lettuce.
Maybe I want five slices of cheddar and one patty. The bun stays the same,
but the rest should be up to me, as long as what comes out is still a
burger.

This plan asks whether that makes sense for the product, not the sandwich.
Its answer is yes, for a short list of toppings, and no for the parts that
make it a burger at all. It says where the line goes, how the cluster stops
a recipe that doesn't hold together, and the order we'd build it in.

## What a burger is today

Every node runs one binary, and every subsystem in it, named after a burger
part (whitepaper §4). Some of them can already be left off, scattered over
the node config:

| Part | What it does | Can you leave it off today? |
|---|---|---|
| Bun | The agent on every node | No |
| Meat | Scheduler | No |
| Grill | Runtimes | No (you pick which runtime) |
| Mustard | Gossip | No |
| Council | Raft state | No (`council` size has a cap) |
| Sesame | mTLS, identity, tokens | No |
| Onion | Service routing, `.internal` DNS | Partly: `[dns] enabled` and `[ebpf] enabled` default to `false` |
| Wrapper | Ingress | Yes: `[ingress] enabled` defaults to `false` |
| Lettuce | GitOps | Yes: off unless `[gitops]` is configured |
| Pickle | Registry on every node | No |
| Mayo | Metrics | Partly: `[metrics] alerts_enabled`, intervals, retention |
| Ketchup | Logs | Partly: retention and limits |
| Brioche | Web dashboard | No |
| Smoker | Fault injection | No, only limits (`[smoker]`) |
| Relish | CLI and TUI | It's the client, not on the burger |

`--profile lite` (`[resources] profile`, the 1 December plan) already
shrinks a node for 1 GiB of RAM. So the idea isn't new; what's missing is a
single place that says what's on this cluster's burger, and a rule that
stops you taking off something another part needs.

## Does it make sense?

Three reasons it does:

- **Smaller machines.** A Wyse 3040 or a Pi has 2 GiB. Every subsystem
  that runs but isn't used costs memory, threads and disk writes on eMMC.
- **A smaller attack surface.** A production cluster that never runs chaos
  experiments shouldn't have a fault injector that a stolen admin token can
  use. A cluster run only from the CLI doesn't need a web dashboard
  listening.
- **Plugging into what you have.** A team with Prometheus and Loki already
  wants Reliaburger to export to them (OpenTelemetry export exists) and not
  run its own metrics and log stores as well. That's one of the 0.4.x
  headlines.

Three reasons to keep it small:

- **The test matrix.** Fifteen parts with an on/off switch each is 32,768
  burgers. We test a handful, and an untested combination is a bug report
  waiting to happen.
- **Half-features.** `relish logs` on a cluster without Ketchup must say
  "logs are off on this cluster", not print nothing. Every switch has a
  dependents list, and each dependent needs a clear answer.
- **One binary stays one binary.** Leaving a part off is a run-time choice.
  The crate split plan rejected Cargo features for the same reason it
  applies here: `#[cfg]` on every edge and feature unification hiding the
  mistakes. Code you left off is still in the binary, just never started.

## Where the line goes

**The bun and the patty are the burger.** Bun, Meat, Grill, Mustard,
Council and Sesame can't come off: without them nothing gets scheduled,
nobody finds anybody, nothing is stored, and nothing is trusted. Sesame is
the one people will ask about. The answer is still no: mTLS between nodes
is what makes the rest safe to leave on a LAN.

**Toppings can come off, if nothing on the plate needs them.** Each topping
declares what depends on it, and the cluster refuses a recipe, or an app,
that would leave a dependent hanging:

| Topping | What needs it | Leave it off and... |
|---|---|---|
| Lettuce (GitOps) | Nothing | `relish gitops` says it's off |
| Wrapper (ingress) | Apps with an `ingress` block, ACME | `relish apply` refuses those apps |
| Onion DNS | Apps that resolve `.internal` names | Apps use VIPs or addresses |
| Brioche (dashboard) | Nothing | The API's dashboard routes answer 404 with a reason |
| Smoker (faults) | `relish fault`, `relish test --chaos`, the gym's faults | Those commands refuse with "faults are off on this cluster" |
| Mayo (metrics) | Autoscaling, alerts, `relish top`, part of `wtf` | `apply` refuses `autoscale`; `[alerts]` is refused; `wtf` skips its metric checks and says so |
| Ketchup (logs) | `relish logs`, `relish agent diagnose`'s log evidence | Those say logs are off; OpenTelemetry export can still ship them if configured |
| Pickle (registry) | In-cluster builds, the pull-through cache, image distribution between nodes | Every image comes from an external registry; `[build.*]` is refused |

Pickle is the hard one: the appliance and every air-gapped cluster need it,
and "every node pulls from outside" is a different product. It's a
question for the maintainer below.

**Extra cheese means portions, not more parts.** Five slices of cheddar is
a reasonable order; two schedulers isn't. Portions are the quantities a
cluster already has knobs for: council size, metric and log retention,
scrape intervals, rollup retention, the registry's cache size. A recipe can
set them within the limits the config already checks. It can't add a
second copy of a core part.

## The design

### A recipe is cluster-wide

Leaving Smoker off on two nodes out of five is worse than useless, because
`relish fault` then works on some nodes. The recipe lives in council state,
so every node and every `relish apply` see the same one. Node-level sizing
stays where it is (`[resources] profile`).

```toml
[recipe]
base = "classic"          # the default: what every cluster gets today
leave_off = ["smoker", "brioche"]

[recipe.portions]
metrics_retention_days = 30
logs_retention_days = 7
```

`relish recipe show` prints the burger and what each topping's absence
means. `relish recipe set recipe.toml` checks it and writes it through the
council, with a proposal if an agent asks. `relish status` names the
recipe.

### Named recipes are the tested ones

| Recipe | What's on it | For |
|---|---|---|
| `classic` | Everything, as today | The default |
| `lean` | No Smoker, no Brioche | Production clusters run from the CLI or GitOps |
| `edge` | No Smoker, no Brioche, short retention, no Lettuce | Wyses, Pis, shop back rooms |
| `bring-your-own` | No Mayo store, no Ketchup store, OpenTelemetry export on | Teams with Prometheus, Loki or a vendor |

Each named recipe gets a CI run of the portable suite against a cluster
that uses it, and a line in the release gate. A custom recipe that passes
the dependency check is allowed, with a warning in `relish recipe show`
that it isn't one of the tested ones.

### The check is code, not prose

One `Topping` enum, one function `dependents(topping) -> &[Dependent]`, and
one check that runs on `relish recipe set` (against the recipe) and on
`relish apply` (against the app). A proptest generates recipes and apps
and checks the invariant: nothing accepted uses a topping that's off. The
same table renders the manual's page, so the docs can't drift from the
check.

## Steps

One PR each, failing tests first:

0. **Measure.** On a 1 GiB lite node and a 2 GiB Wyse, the memory, threads
   and disk writes each topping costs when idle. If a topping costs nothing
   measurable, leaving it off is only about attack surface, and the docs
   say so instead of promising savings.
1. **The table and the check.** `Topping`, `dependents`, the validation on
   `apply`, typed refusals, the proptest.
2. **Off switches that don't exist yet**: Smoker and Brioche, each with a
   test that the subsystem doesn't start and its API answers with the
   reason.
3. **The cluster recipe**: council state, `relish recipe show` and `set`,
   `relish status`, a proposal path for agents. A `make test-cluster` test
   that turns Smoker off and checks every node refuses a fault.
4. **Named recipes and CI**: the four recipes, the CI matrix, the release
   gate line.
5. **Docs and the book**: a recipes section in the manual, a "can you leave
   it off?" column in the whitepaper's naming table, and the book's "The
   Full Package" chapter on why the line sits where it does, in the same
   PRs as the code.

## Compatibility

The recipe is new council state, so step 3 bumps `state` in `CURRENT`
(`src/compatibility.rs`): an older cluster starts fresh, as every format
change does before 1.0.

## What this leaves out

- **Compile-time toppings.** One binary for every recipe.
- **Per-node toppings.** Revisit only if a measured case needs, say,
  Wrapper on three edge nodes and nowhere else (node labels and placement
  may already cover that).
- **Swapping a core part.** etcd instead of Council, or Consul instead of
  Mustard, is a different project.

## Questions for the maintainer

Each has a default the plan assumes:

1. Can Pickle come off at all? Default: no, not before the "plug into what
   you have" release looks at external registries.
2. The name, `recipe`, and the burger names in user-facing output (`leave_off
   = ["smoker"]`) or plain ones (`["faults"]`)? Default: burger names in
   config, plain words beside them in `relish recipe show`.
3. Ship `lean` as the default for new production clusters set up over SSH?
   Default: no, `classic` stays the default until the four recipes have a
   release of CI behind them.
