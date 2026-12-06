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
part (whitepaper §4). A review of this plan's first draft (6 December 2026)
found that more of it is already a choice than the draft said:

| Part | What it does | A choice today? |
|---|---|---|
| Bun, Meat, Grill, Mustard, Council, Sesame | Agent, scheduler, runtimes, gossip, Raft, mTLS | No, and they stay that way |
| Pickle | Registry on every node | No. Grill pulls layers into its blob store (`src/grill/oci_pull.rs`), the scheduler checks signatures against its catalogue (`src/meat/scheduler.rs`), and every cluster upgrade fetches Bun from it (`src/upgrade/`). It's core |
| Onion | Service routing, `.internal` DNS | Per node: `[dns] enabled` and `[ebpf] enabled`, off by default, gossiped as capabilities (`src/bun/capabilities.rs`) and used by placement |
| Wrapper | Ingress | Per node: `[ingress] enabled`, off by default, gossiped as a capability |
| Lettuce | GitOps | Cluster-wide: the configuration in Raft wins, a node's `[gitops]` only seeds it, and `relish gitops disable` turns it off |
| Smoker | Fault injection | Yes: every fault goes through `[testing] allowed_operations`, which is empty by default (`src/testkit/safety.rs`), so faults are refused unless someone allows them |
| Mayo | Metrics | Partly: intervals, retention, `alerts_enabled`. Turning it off reaches far (below) |
| Ketchup | Logs | Partly: retention and limits. Grill's output capture writes into its store |
| Brioche | Web dashboard | No. It's routes on the API (`src/bun/api.rs`), with no idle memory of its own |

`--profile lite` (`[resources] profile`, the 1 December plan) already
shrinks a node for 1 GiB of RAM, by writing node config at setup.

So the burger is already customisable, per node, where it makes sense
(ingress on edge nodes, DNS where workloads want it) and cluster-wide where
it has to be (GitOps, the fault policy). What's missing is smaller than the
first draft thought: one switch, one preset and one place to see it all.

## Does it make sense?

Yes, for small reasons:

- **Attack surface.** A cluster run only from the CLI or GitOps doesn't
  need a dashboard answering on the API. Faults are already refused by
  default, so Smoker needs documenting, not a new switch.
- **Smaller machines,** but measure before promising. An idle Bun is about
  200 MB, and the parts people want to leave off first hold almost nothing
  idle: Brioche and Smoker are code paths, and Mayo's buffer is 10–20 MB.
  The real cost on a Wyse or a Pi is Mayo and Ketchup writing to eMMC, and
  those are the hardest parts to leave off.
- **Plugging into what you have** (Prometheus, Loki, a vendor) needs
  OpenTelemetry export first. That's #1091, not built yet, and it belongs to
  0.4.2's "plug into what you have". A `bring-your-own` recipe waits for it.

And no, for the big version the first draft proposed. A cluster-wide recipe
in council state would be a second source of truth beside node config, as
GitOps already shows (a node's `[gitops]` that disagrees with Raft earns a
warning), and it's the wrong shape for parts that are per node by design.
Four recipes tested in CI would cost about four times the portable suite's
CI time, and the suite's registry, ingress and service-discovery cases would
need skipping per recipe.

## Where the line goes

**The bun and the patty are the burger.** Bun, Meat, Grill, Mustard,
Council, Sesame and Pickle never come off. Sesame is the one people ask
about: mTLS between nodes is what makes the rest safe on a LAN. Pickle is
the surprise: images, signatures and upgrades all go through it.

**Toppings come off where it's already safe:** Wrapper and Onion per node,
Lettuce and Smoker per cluster, and Brioche once it has a switch.

**Mayo and Ketchup stay on for now.** Leaving Mayo off would take, at
least: the autoscaler's rollups (through the reporting tree to the
council), `relish metrics`, `relish top`, the TUI's and the dashboard's
charts, the alerts in `relish status`, the loop-stall histogram and the
job-failure webhooks (whose code lives in `mayo::webhook`); Bun refuses to
start today if Mayo's store won't open. Leaving Ketchup off needs a drain
for Grill's output capture, and `wtf` and the portable suite read logs.
That's a release's work, and it only pays once OpenTelemetry export gives
the data somewhere else to go.

**Extra cheese means portions, not more parts.** Five slices of cheddar is
a reasonable order: retention, scrape intervals, council size, the
registry's cache. Those knobs exist and their limits are checked. Two
schedulers isn't on the menu.

## The design

### A `lean` preset

`relish setup --quickstart`, `--ssh` and `relish bare-metal` take
`--recipe lean`, which writes node config the way `--profile lite` does:
no dashboard, no DNS responder unless asked, and the shorter retention the
lite profile uses. It's node config, so there's no new state, nothing in
the council and no `CURRENT` bump. `classic` (today's defaults) stays the
default.

### A Brioche switch

`[dashboard] enabled = false` (the same shape as `[ingress]` and `[dns]`) stops the API serving the dashboard's routes;
they answer 404 with "the dashboard is off on this node". It's gossiped as
a capability, so `relish dashboard` can send you to a node that has it.

### `relish recipe show`

Read-only: what's on this cluster's burger, built from what already
exists: each node's gossiped capabilities and profile, the GitOps state in
Raft, the fault policy, and whether the dashboard is on. Each line says
what having that part off means ("faults are refused unless
`[testing] allowed_operations` allows them"). Nothing to set, so nothing to
get out of step.

## Steps

One PR each, failing tests first:

0. **Measure.** On a 1 GiB lite node and a 2 GiB Wyse: memory, threads and
   disk writes with each optional part on and off. If a part saves nothing
   measurable, the docs say its reason is attack surface only.
1. **Document what exists.** The manual gets a "Your burger" section:
   which parts are per node, which per cluster, how to turn each off, and
   the Smoker policy. The whitepaper's naming table gets a "can you leave
   it off?" column.
2. **The Brioche switch,** with a test that the routes answer 404 with the
   reason and the capability is gossiped.
3. **`relish recipe show`,** with insta snapshots for a classic, a lean and
   a mixed cluster.
4. **`--recipe lean`** on the three setup paths, with the same tests the
   lite profile has.
5. **The book:** "The Full Package" on why the line sits where it does, in
   the same PRs as the code.

Later, with #1091 in 0.4.2: `bring-your-own`, and the work to leave Mayo
and Ketchup off.

## Compatibility

No council state, no wire change: the Brioche capability is a new field in
a gossiped struct, and if that struct's format is strict, that PR bumps
`protocol` in `CURRENT`.

## What this leaves out

- **A cluster-wide recipe in council state.** Revisit if `relish recipe
  show` finds clusters drifting into states nobody meant.
- **Compile-time toppings.** One binary for every recipe, for the reasons
  the crate split plan rejected Cargo features.
- **Swapping a core part.** etcd instead of Council, or Consul instead of
  Mustard, is a different project.

## Questions for the maintainer

Each has a default the plan assumes:

1. The flag's name: `--recipe lean` beside `--profile lite`, or fold both
   into one? Default: keep them apart; the profile sizes a node, the recipe
   picks its parts.
2. Should `lean` become the default for clusters set up over SSH?
   Default: no, not before step 0's numbers.
3. Mayo and Ketchup off: part of 0.4.2's "plug into what you have", or
   later? Default: 0.4.2, after #1091.
