# Bending Without Forking

Picture a platform team that likes Reliaburger. One binary, no YAML sprawl, a
cluster up in minutes. Then the security review asks a simple question: can you
stop anyone deploying to `prod` without a memory limit? And the answer is no.
Not "no, but here's a flag". Just no. Somebody suggests a wrapper script around
`relish apply`, somebody else points out that GitOps doesn't go through the
wrapper, and a week later the team is back on Kubernetes, where a policy engine
is one Helm chart away.

That's the problem this chapter is about. Kubernetes has CRDs and admission
webhooks so that one missing feature doesn't force you onto another platform.
They work. They also cost a great deal, and much of what makes Reliaburger
simple comes from not paying that cost. So the question for 0.2.4 is narrow:
what's the smallest set of extension points that lets a team bend Reliaburger
to its rules, without forking it and without turning it into Kubernetes?

This chapter is unusual for the book: we wrote it before the code. The design
needs more context than any of the issues can carry, and the context is mostly
other people's mistakes. The research behind it is in the
[extension points note](../plans/archive/2026-10-19-research-extension-points.md), and
the order of the work is in the [0.2.4 plan](../plans/archive/2026-10-23-plan-0.2.4.md).
The sections near the end that show the Rust and the tests were
placeholders when we started. Each issue on the 0.2.4 train filled in its
part as it landed, and the exit test, which uses all of them, came last.

Here's the answer, up front, so you know where we're going:

1. **Policies in the council.** A new `[policy.*]` kind, stored in Raft and
   evaluated on the leader, in the one function both `relish apply` and GitOps
   already share. A policy can deny or warn with a CEL expression, and fill in
   fields you left out. It never overwrites what you wrote.
2. **A few built-in escape hatches** for the gaps that push teams away:
   sidecars, stop hooks and a gated list of runtime knobs, plus an exec-based
   secret provider on each node.
3. **Templates instead of CRDs.** A `[template.*]` that expands into ordinary
   apps at apply time, and a written contract for running your own controller.

And what we don't do: no webhooks on the write path, no CRDs, no dynamic
libraries, and no Wasm, for now.

## What extensibility cost Kubernetes

Kubernetes lets you extend almost everything. That's not an accident, and it's
not a mistake. But the bill came in two parts, and it's worth reading both
before we design anything.

### Webhooks put your control plane in someone else's hands

An admission webhook is an HTTP call the API server makes on every matching
write. Mutating webhooks run first, one after another; validating webhooks run
after schema validation, in parallel
([dynamic admission control](https://kubernetes.io/docs/reference/access-authn-authz/extensible-admission-controllers/)).
Each call has a timeout between 1 and 30 seconds, 10 by default, and the
default failure policy is `Fail`. So if the webhook doesn't answer, the write
doesn't happen.

Google's GKE documentation puts the consequence in one sentence: "When a
webhook is configured to fail closed, the availability of the Kubernetes
control plane becomes dependent on the availability of the webhook"
([GKE, optimise webhooks](https://docs.cloud.google.com/kubernetes-engine/docs/how-to/optimize-webhooks)).
The same page warns that a webhook which blocks ClusterRole updates can stop
the API server becoming healthy, and block an upgrade.

Can you see the trap? A webhook is usually served by pods inside the cluster.
If those pods die, the webhook can block the very writes that would restart
them. Kubernetes' own
[webhook good practices](https://kubernetes.io/docs/concepts/cluster-administration/admission-webhooks-good-practices/)
spends much of its length on avoiding exactly this deadlock: exclude the
webhook's own namespace, stay away from `kube-system`. And it recommends that
mutating webhooks fail *open*, because failing closed rejects compliant
requests while the webhook is down. So you get to pick. Either an outage, or a
policy that isn't enforced when it matters.

The incidents bear this out:

- In February 2026 an upgrade from 1.32 to 1.34 put a kube-apiserver into a
  crash loop. Kyverno's fail-closed webhook rejected the default ServiceCIDR
  that the API server creates at boot. The usual fix, deleting the webhook
  configuration, needs a running API server. Recovery meant restarting it with
  webhook admission switched off
  ([zwindler, "Kyverno killed my API server. Again."](https://blog.zwindler.fr/en/2026/02/26/kyverno-killed-my-api-server.-again.)).
- On GKE, losing every Gatekeeper pod at once, while its webhook still
  intercepted `kube-system`, left DaemonSet pods unable to start and nodes
  never Ready. Finding the cause took more than two weeks
  ([Heureka on DEV](https://dev.to/fourstepper/dealing-with-a-google-kubernetes-engine-cluster-outage-2kf1)).
- Kyverno's troubleshooting guide has a section called "API server is
  blocked", and the fix is to delete Kyverno's webhook configurations
  ([Kyverno troubleshooting](https://kyverno.io/docs/troubleshooting/)).
  Gatekeeper's emergency procedure is the same
  ([Gatekeeper emergency](https://open-policy-agent.github.io/gatekeeper/website/docs/emergency/)),
  which is why Gatekeeper ships failing open by default
  ([Gatekeeper, failing closed](https://open-policy-agent.github.io/gatekeeper/website/docs/failing-closed/)).

These are small teams and the projects' own documentation, not big-company
postmortems. We didn't find one of those with a webhook as the root cause. But
when two policy engines both document "how to get your API server back from
us", that tells you something.

Webhooks also cost time on every write. Each mutating call adds latency in
series, and Kyverno's own load test measured p95 admission latency of about
161 ms at 25 virtual users and 783 ms at 100
([CNCF blog, Kyverno performance](https://www.cncf.io/blog/2024/02/09/the-need-for-speed-optimizing-kyvernos-performance/)).
And whoever controls a webhook configuration can read, and change, every
object it admits
([RBAC good practices](https://kubernetes.io/docs/concepts/security/rbac-good-practices/)).

Now the punchline. Kubernetes itself moved away from this model.
ValidatingAdmissionPolicy is a declarative, in-process alternative to
validating webhooks, written in CEL and stable since 1.30
([VAP docs](https://kubernetes.io/docs/reference/access-authn-authz/validating-admission-policy/)),
and the good-practices page now says: "The Kubernetes project recommends that
you use CEL-based admission control when possible"
([webhook good practices](https://kubernetes.io/docs/concepts/cluster-administration/admission-webhooks-good-practices/)).
That's the most useful sentence in this whole chapter. The project that
invented out-of-process admission learned it was the wrong default.

### CRDs turn your API server into everyone's database

A custom resource definition adds a new kind to the Kubernetes API. Pair it
with a controller and you get a declarative API for anything: that's the
operator pattern
([custom resources](https://kubernetes.io/docs/concepts/extend-kubernetes/api-extension/custom-resources/)).
It's a lovely idea. Then you install a cloud provider.

Crossplane puts each CRD at roughly 3 MiB of API server memory, and one AWS
provider installs about 200 of them
([Crossplane, disabling unused resources](https://docs.crossplane.io/v2.1/guides/disabling-unused-managed-resources/)).
Upbound measured a little over 4 MiB per CRD, and found that installing
hundreds at once spiked CPU, because every CRD change rebuilt the aggregated
OpenAPI spec. Hosted control planes went unavailable for anything from seconds
to about an hour
([Upbound, thousands of CRDs](https://www.upbound.io/blog/scaling-kubernetes-to-thousands-of-crds)).
A Crossplane issue reports that installing around 680 CRDs took a GKE control
plane offline
([crossplane#2649](https://github.com/crossplane/crossplane/issues/2649)).
Fixing that took years of upstream work, ending in aggregated discovery, stable
in 1.30
([KEP-3352](https://github.com/kubernetes/enhancements/blob/master/keps/sig-api-machinery/3352-aggregated-discovery/kep.yaml)).

Versions are the other half. Each CRD has one storage version, and if schemas
differ between versions you need a conversion webhook. A failing one can cut
off reads and writes to every object of that kind, including the ability to
delete them
([CRD versioning](https://kubernetes.io/docs/tasks/extend-kubernetes/custom-resources/custom-resource-definition-versioning/)).
So the webhook problem comes back in through the side door.

### Version skew makes every add-on move with you

Kubernetes maintains three minor releases at a time
([skew policy](https://kubernetes.io/releases/version-skew-policy/)). When 1.22
removed the v1beta1 CRD and admission APIs, every add-on built on them had to
move
([1.22 changes](https://kubernetes.io/blog/2021/07/14/upcoming-changes-in-kubernetes-1-22/),
[deprecation guide](https://kubernetes.io/docs/reference/using-api/deprecation-guide/)).
dockershim's removal in 1.24 did the same for runtimes
([1.24 release](https://kubernetes.io/blog/2022/05/03/kubernetes-1-24-release-announcement/#dockershim-removed-from-kubelet)).
And even a webhook that keeps working can drift: "webhooks that worked as
expected with earlier versions of an API might not be able to reconcile more
recent changes to that API"
([webhook good practices](https://kubernetes.io/docs/concepts/cluster-administration/admission-webhooks-good-practices/)).

Reliaburger has its own version of this, and it's worse. Before 1.0.0 we don't
keep backwards compatibility at all (see
[cluster compatibility](../releasing.md#compatibility-before-100)). Any API we
hand to plugin authors would break on their heads several times a year.

### So what's the lesson?

It isn't "extensibility is bad". It's narrower than that. The expensive parts
are *synchronous out-of-process calls on the write path*, and *new reconciled
kinds in the shared store*. In-process, bounded policy is the cheap part, and
it's where Kubernetes is heading anyway.

## What the others chose

If Kubernetes is one end of the scale, the lighter orchestrators sit at the
other. Their choices teach as much as Kubernetes' do, mostly by what their
users built around them.

### Nomad: real plugins, but no admission hook

Nomad has proper plugins, all out of process. Task drivers and device plugins
run under HashiCorp's go-plugin over gRPC, and a task outlives its driver: a
crashed driver is relaunched and reattaches to its tasks
([Nomad plugins](https://developer.hashicorp.com/nomad/docs/concepts/plugins),
[task drivers](https://developer.hashicorp.com/nomad/docs/concepts/plugins/task-drivers)).
Secret providers and host-volume plugins use something simpler, a "common
plugin interface": a binary that does one thing and exits. Hold on to that
one. We'll borrow it.

Admission is where Nomad stopped. Inside the server there's a compiled-in chain
of job mutators and validators
([`job_endpoint_hooks.go`](https://github.com/hashicorp/nomad/blob/main/nomad/job_endpoint_hooks.go)),
but nothing outside can join it. Sentinel policy is Enterprise only
([Nomad Sentinel](https://developer.hashicorp.com/nomad/docs/enterprise/sentinel)).
In 2018 someone opened [nomad#4735](https://github.com/hashicorp/nomad/issues/4735),
"Admission controllers", asking for policy hooks and sidecar injection; it was
closed in 2022 without being built. So the community built
[NACP](https://github.com/mxab/nacp), a proxy that sits in front of the Nomad
API and validates and mutates jobs with OPA or webhooks.

That's the pattern to remember. When the platform has no hook, someone puts
one in front of it, with none of the platform's guarantees.

On CRDs, Nomad's engineering lead was blunt: "Nomad has chosen not to implement
CRDs/Controllers/Operators as seen in Kubernetes", while adding "I could
absolutely see Nomad gaining CRD-like capabilities someday"
([LWN](https://lwn.net/Articles/905803/)).

### Docker and Swarm: the authorisation plugin that approved too much

Docker Engine's plugins are daemons speaking JSON over HTTP
([plugin API](https://docs.docker.com/engine/extend/plugin_api/)). The
authorisation plugin is a cautionary tale for any hook that inspects requests.
It sees JSON bodies only, the first request of a stream only, and has to decode
them exactly as the daemon would
([authz plugins](https://docs.docker.com/engine/extend/plugins_authorization/)).
CVE-2024-41110 was a regression where a request reached the plugin with an
empty body, so the plugin approved what it would have denied
([Docker advisory](https://www.docker.com/blog/docker-security-advisory-docker-engine-authz-plugin/)).
Any hook that re-parses a request is a second parser, and two parsers disagree
eventually.

Swarm itself has no admission or scheduler hooks we could find. Its users'
requests for runtime knobs stayed open for years: `--privileged` since 2016
([moby#24862](https://github.com/moby/moby/issues/24862)), devices
([moby#24865](https://github.com/moby/moby/issues/24865)), and `cap_add`, which
took four years ([moby#25885](https://github.com/moby/moby/issues/25885)).

### Fly.io: expose the primitives

Fly.io went a different way. It carved Nomad's scheduler out of its platform
and exposed the pieces: "In the new design, the basic primitives are directly
exposed, and we just write code to configure them the way we want"
([Fly, carving the scheduler out](https://fly.io/blog/carving-the-scheduler-out-of-our-orchestrator/)).
The [Machines API](https://docs.fly.io/machines/api) is the extension point.
Failover and multi-region logic live in code that calls it.

That fits Reliaburger well. We already have an API, scoped tokens and an
event stream. A controller that uses them doesn't need a new kind of anything.

### systemd: overrides without forks

systemd is the best model we know for changing something without forking it.
A drop-in file in `foo.service.d/` merges over the vendor's unit, with `/etc`
beating `/run` beating `/usr/lib`. Generators translate foreign config into
units at boot, and may touch nothing else
([systemd.unit](https://www.freedesktop.org/software/systemd/man/latest/systemd.unit.html),
[systemd.generator](https://www.freedesktop.org/software/systemd/man/latest/systemd.generator.html)).

Reliaburger's `_defaults.toml` is already this idea, on the client side
([Chapter 7](07-ship-it.md#defaults-must-survive-compilation)). Defaults merge
in, and the workload's own fields win.

### Envoy and the Wasm hosts

Envoy offers every model at once, which makes it a useful catalogue.
`ext_authz` and `ext_proc` call out over gRPC, failing closed unless you flip
`failure_mode_allow`
([ext_authz](https://www.envoyproxy.io/docs/envoy/latest/api-v3/extensions/filters/http/ext_authz/v3/ext_authz.proto)).
Its Wasm filter is still marked experimental
([Wasm filter](https://www.envoyproxy.io/docs/envoy/latest/configuration/http/http_filters/wasm_filter)),
and its newer dynamic modules are native shared libraries behind a C ABI, with
no sandbox at all
([dynamic modules](https://www.envoyproxy.io/docs/envoy/latest/intro/arch_overview/advanced/dynamic_modules)).

WebAssembly is the interesting one. It gives you a sandbox and, with the
component model, typed interfaces between host and guest
([component model](https://component-model.bytecodealliance.org/)). Wasmtime
can bound a guest's CPU with fuel or epochs, and its memory with a resource
limiter
([interrupting Wasm](https://docs.wasmtime.dev/examples-interrupting-wasm.html)).
It works well for narrow hooks:
[Kubewarden](https://docs.kubewarden.io/admission-controller/1.35/en/explanations/architecture.html)
ships admission policies as Wasm, and
[Shopify Functions](https://shopify.dev/docs/apps/build/functions) run JSON
in, JSON out under an instruction budget.

But a sandbox is code too. CVE-2023-26489 was a Cranelift miscompile that let
a guest reach far outside its memory
([GHSA-ff4p-7xrq-q5r8](https://github.com/bytecodealliance/wasmtime/security/advisories/GHSA-ff4p-7xrq-q5r8)),
and on 14 October 2026 the project published ten advisories at once
([advisories](https://github.com/bytecodealliance/wasmtime/security/advisories)).
Embedding Wasmtime means taking on its release cadence and its advisory
stream. We'll come back to whether that's worth it.

### What makes people actually leave?

Before choosing extension points, it helps to know which gaps make teams pick
something else. No survey asks that question directly, so the evidence is
migration write-ups and forum threads. Treat it as directional.

The biggest reasons aren't features at all. Figma moved off ECS partly because
"we are able to hire people with a lot more prior experience running on
Kubernetes" ([Figma](https://www.figma.com/blog/migrating-onto-kubernetes/)).
Playtomic left Swarm partly because Mirantis wrote "The primary orchestrator
going forward is Kubernetes"
([Playtomic](https://dev.to/playtomic/time-to-say-goodbye-to-docker-swarm-2iej)),
though Mirantis later committed to Swarm until 2030
([Mirantis](https://www.mirantis.com/blog/mirantis-guarantees-long-term-support-for-swarm/)).
One homelab left Nomad over licensing alone: "There's no technical reason to
replace Nomad and Consul"
([mei-home](https://blog.mei-home.net/posts/k8s-migration-0-plan/)). In the big
Hacker News thread on Nomad and Kubernetes, the ecosystem comes up again and
again; one commenter's "main downside" was "a lack of plug and play pieces,
e.g. a helm chart for Grafana or Prometheus"
([HN, Nomad vs Kubernetes](https://news.ycombinator.com/item?id=28875764)).
Extension points don't fix any of that.

Among real features, a rough order emerges:

1. **Operators and stateful apps.** Figma again: "ECS doesn't support
   StatefulSets", and it couldn't run services packaged as Helm charts
   ([Figma](https://www.figma.com/blog/migrating-onto-kubernetes/)).
2. **Networking and ingress**, such as Swarm's routing mesh hiding the client
   IP, open since 2016 ([moby#25526](https://github.com/moby/moby/issues/25526)).
3. **Autoscaling**: Playtomic needed "tools that allow us to scale up and down
   automatically as required" ([Playtomic](https://dev.to/playtomic/time-to-say-goodbye-to-docker-swarm-2iej)).
4. **Access control**: "giving full access to the cluster to every team is
   risky" (Playtomic, same post).
5. **Sidecars.** Swarm has no pods, so projects like
   [Podlike](https://github.com/rycus86/podlike) emulate them. Even Kubernetes
   took until 1.33 to get native sidecar lifecycles right
   ([KEP-753](https://www.kubernetes.dev/resources/keps/753/)).
6. **Admission and defaulting**: the Nomad request and proxy above.
7. **Devices and runtime knobs**: the Swarm issues above.

Reliaburger already has autoscaling, ingress, scoped tokens and namespaces. What
it lacks is a policy hook, sidecars, a way to package a stateful app, and a few
runtime knobs. Not custom schedulers, not network or storage plug-ins. That's
the list this release answers.

## Policies in the council

Let's start with the gap at the top of the chapter: "every app in `prod` must
have a memory limit". Here's what it looks like:

```toml
[policy.prod-needs-limits]
match = "app.namespace == 'prod'"
deny = "!has(app.memory)"
message = "apps in prod need a memory limit"

[policy.no-latest]
deny = "app.image.endsWith(':latest')"
action = "warn"
```

A policy is a declarative kind, like a permission or a namespace. You apply it
with `relish apply`, it's committed to Raft, and every council member has a
copy. `match` and `deny` are CEL expressions. When `match` is true (or absent)
and `deny` is true, the apply is refused with the message, or, for
`action = "warn"`, accepted with a warning. Only an admin token can write
policies, and every write lands in the audit log. The apply route checks
that before it compiles a policy's expressions, so a deployer's manifest
with a `[policy]` table is refused without its CEL ever being parsed: only
an admin's expressions reach the parser. The field names survived
the build ([#1117](https://github.com/reliaburger/reliaburger/issues/1117))
unchanged: `match`, `deny`, `message` and `action`.

Three questions decide whether this is a good design: where does the check
run, what language is it in, and what happens when things race? Let's take
them in turn.

### One function, one shared path

[Chapter 7](07-ship-it.md#one-config-two-front-doors-one-path) built one path
for desired state. `config_to_desired_writes` in `src/council/apply.rs` turns a
parsed config into Raft writes, and both `relish apply` (through
`cluster_apply` in `src/bun/api/apply.rs`) and the GitOps runner in
`src/lettuce/runner.rs` call it. Its module comment says why: so the same
config "converges identically whether you apply it by hand or through git",
because there's no second code path that could drift.

That gives us the hook for free. If the leader evaluates policy just before
`config_to_desired_writes`, in both callers, then both front doors enforce the
same rules by construction. No proxy in front of the API, as Nomad's users had
to build, and no second parser to disagree with the first, as Docker's
authorisation plugin had.

The evaluation itself is one *pure function* in a new `policy` module. The
design sketched it like this:

```text
evaluate(&PolicySet, &Config, &Caller) -> Result<Evaluated, Denials>
```

The real one is close, and we'll see it in the walkthrough below. The sketch
is worth reading closely first, because it carries the whole design.

A pure function is one whose result depends only on its arguments, and which
changes nothing else: no files, no network, no clock, no global state. You've
met the idea in Python or Go, where it's a convention you keep by discipline.
Rust lets the signature say a good deal of it out loud. The `&` in `&PolicySet`
is a *shared reference*: the function may read the policy set but can't change
it. To change it, the parameter would have to be `&mut PolicySet`, a *mutable
reference*, and the compiler refuses to let anyone else hold a reference to
the same value while that one exists. So a caller who sees only `&` parameters
knows the function leaves its inputs alone. That's a guarantee in Rust, not a
code-review hope.

Rust can't prove the rest. A function with only `&` parameters can still call
`std::time::SystemTime::now()`, or open a socket. We keep that half by
discipline: a small module, no `async`, and inputs that are all explicit: the app or job spec, its namespace, the caller's token name
and role, and whether the change came from `apply` or GitOps. Nothing from the
network, no clock, no other apps.

The return type does the rest. `Result<Evaluated, Denials>` is Rust's standard
way of returning either a success value or an error, and the caller has to
handle both before it can get at the evaluated config. You can't forget to
check a denial the way you can forget to check `err` in Go. And the shape
makes the property tests easy to write, as we'll see.

Why does purity matter here? Because the same function will run in three
places: on the leader for `relish apply`, on the leader for GitOps, and on
your laptop for `relish policy test -f policies.toml -f apps.toml`, offline,
in CI. If the result depended on anything outside its arguments, those three
could disagree. Kubernetes users will know this idea from `kyverno test` and
conftest.

### Why not in the state machine?

Here's a tempting alternative. Raft already has a state machine that applies
every committed entry on every council member
([Chapter 2](02-finding-friends.md#raft-consensus)). Why not check policies
there, as each `AppSpec` entry applies? Then there'd be no way round them.

Because the state machine has to be deterministic, and policy isn't.

Raft's guarantee is that every member applies the same entries in the same
order. That only gives every member the same state if applying an entry is a
pure function of the entry and the state before it. Replay the log on a new
node a month later, and it must reach exactly the state the others reached.
Now suppose the state machine evaluated policy. A new member replaying the log
would evaluate old entries against today's policies, not the ones in force
when the entries were written. Upgrade the CEL crate, and an expression that
used to be true might now be false. Either way, the same log produces a
different state on different nodes, and the cluster has quietly forked. That's
the worst kind of bug Raft can have, because nothing fails.

Determinism in Rust has a trap that catches C and Go programmers too. The
standard `HashMap` seeds its hash function randomly in each process, to resist
denial-of-service attacks, so iterating over the same map gives a different
order on every node. Go does the same with its maps on purpose. Anything in the
state machine that depends on iteration order has to use a `BTreeMap`, which
keeps its keys sorted. The endpoint catalogue in
[Chapter 3](03-talking-to-each-other.md) is a `BTreeMap` for this reason.
Policy has the same problem in a smaller form: if two `default` fragments both
filled the same field, the winner must not depend on map order, so policies
apply in name order.

So the rule is: **policies change what the leader proposes, never how an entry
applies.** The state machine stores policies and stores apps. It never runs
CEL. The same rule shows up in the job bookkeeping of
[Chapter 17](17-a-million-jobs.md#the-leaders-bookkeeping-and-a-fence), which
never reads a clock because it lives inside the state machine.

### The generation fence

Evaluating on the leader and committing later opens a gap. What if a policy
changes between the two?

Say an app is evaluated against policy set 41 and passes. Before its write
commits, an admin commits a stricter policy, making the set 42. If the app's
write then lands, it lands under a policy that would have refused it.

The fix is a fence, an idea this book keeps coming back to. The leader stamps
each write with the *policy generation* it was evaluated against. The state
machine compares that generation with its own; if the policy set has moved, it
refuses the write, and the apply retries against the new set. The state
machine doesn't evaluate anything. It compares two numbers, which is as
deterministic as it gets.

Lettuce already does exactly this with the Raft term. Each GitOps write is a
`GitOpsWrite` stamped with the term the sync read desired state in, and the
state machine refuses it if leadership has moved since
([Chapter 7](07-ship-it.md#gitops-owns-what-it-wrote-and-nothing-else)). The
policy generation is the same idea, keyed on a different thing that can
change under you. The distributed-systems name for both is a fencing token.

### Why CEL

The policy language had to be bounded. A policy runs on the leader, inside the
apply path, so an expression that loops forever would stop the cluster taking
writes, which is the webhook failure mode all over again.

[CEL](https://github.com/google/cel-spec), Google's Common Expression Language,
says of itself: "CEL evaluates in linear time, is mutation free, and not
Turing-complete." It's
also what Kubernetes chose for ValidatingAdmissionPolicy, so a platform team's
existing expressions mostly carry over. The other candidates were weaker fits:

- **Rego**, OPA's language, is powerful and has a Rust implementation in
  Microsoft's [regorus](https://github.com/microsoft/regorus), but it's a
  second language to learn and a much larger surface.
- **Cedar** ([cedar](https://github.com/cedar-policy/cedar)) is built for
  authorisation, with formal proofs behind it. It's the right tool if we ever
  replace `[permission.*]` with something richer, but it answers "may this
  principal do this action", not "is this spec acceptable".
- **CUE** allows structural cycles that can loop
  ([CUE spec](https://cuelang.org/docs/reference/spec/)), and only has a Go
  implementation.

CEL's "linear time" is linear in the size of the program and the data it's
handed, but its macros iterate, and a macro inside another multiplies. So the
real bound is the expression's size times the input's size raised to how
deeply the macros nest. We cap all three when a policy is committed or a
workload is judged; the next section has the numbers. Kubernetes goes further, with a cost model that refuses
expensive expressions at write time and halts them at run time
([CEL in Kubernetes](https://kubernetes.io/docs/reference/using-api/cel/)).

### The `cel` crate

In Rust, CEL comes from the [`cel`](https://crates.io/crates/cel) crate
([cel-rust](https://github.com/cel-rust/cel-rust)), version 0.15 at the time
of writing. Its API follows the usual compile-then-run split. Here's the
example from its own documentation
([docs.rs](https://docs.rs/cel/latest/cel/struct.Program.html)), not our code:

```rust
use cel::{extensions, Context, Env, Value};
use std::sync::Arc;

let mut env = Env::stdlib();
env.add_extension(extensions::strings).unwrap();
let env = Arc::new(env);
let program = env.compile("'TacoCat'.lowerAscii()").unwrap();
let context = Context::with_env(env);
assert_eq!(program.execute(&context), Ok(Value::from("tacocat")));
```

Reading it line by line:

- `Env` is the environment: which functions and extensions exist.
  `Env::stdlib()` starts with CEL's standard library.
- `Arc::new(env)` wraps it in an `Arc`, an *atomically reference-counted*
  pointer. Several owners can share one `Arc`, and the value is freed when the
  last one goes. Think of a refcounted pointer in C, with the count kept
  correct for you, even across threads. The environment is shared because both
  compiling and running need it.
- `env.compile(...)` parses and checks the expression once and returns a
  `Result` holding a `Program`. A parse error is a value you handle, not an
  exception. This is where a policy with broken CEL gets refused, at commit
  time, before it can match anything.
- A `Context` holds the variables an expression can see. In a policy, that's
  `app` and friends.
- `program.execute(&context)` evaluates it and returns a `Result` holding a
  `Value`, CEL's runtime value type, which our code then checks is a boolean.

The `.unwrap()` calls are fine in a doc example. In Reliaburger they'd be
`?`, because a broken policy must never panic the leader.

Compile-once matters to us. A policy is compiled when it's checked at apply
time, and each apply compiles the set it runs under once and reuses the
programs for every app in it. GitOps keeps its compiled set for a whole sync
and compiles again only when the policy generation moves.

There was a catch, and we said we'd check it before building: we couldn't
confirm how closely the crate follows the CEL conformance suite, or whether it
tracks evaluation cost the way Kubernetes does. If CEL disappointed, the
fallback was a much smaller predicate language (field, operator, value).

Here's what the check found, in `cel` 0.15:

- **Conformance.** The crate runs the CEL conformance suite in its own
  repository (the published package doesn't ship it, but its changelog and
  source refer to the runner). We wrote our own table of the features
  policies use, in `src/policy/tests.rs`: field access, `has()`, `in` on a
  map, `startsWith` and `endsWith`, the `exists` and `all` macros, `size()`,
  `type()`, and int comparisons. Every row passed on the first run.
- **Cost.** There's no cost model and no step limit. The parser caps nesting
  at 96 levels, and that's all. So our own caps do the bounding. The first
  draft of this section said an expression of at most 1,024 bytes was enough,
  because "the work is bounded by expression size times input size". The
  review of the train proved it wrong
  ([#1431](https://github.com/reliaburger/reliaburger/issues/1431)): a macro
  like `all` runs its body once per element, so
  `app.env.all(a, app.env.all(b, …))` costs the number of env entries
  squared, and 1,024 bytes fit 96 levels of that. Worse, the deployer
  chooses the input. An admin's perfectly plausible quadratic rule, "no
  argument given twice", became a CPU amplifier for anyone with a deploy token
  and a long list. Now three caps hold. The expression is still at most
  1,024 bytes. `check_names`, which already walked every expression to
  check its variables, counts comprehensions on the way down and refuses
  nesting deeper than two (`MAX_COMPREHENSION_NESTING`), which still allows
  comparing a list with itself. And the input: `workload_value` refuses a
  workload with any list or map of more than 1,024 entries
  (`MAX_COLLECTION_ENTRIES`), and every policy that applies to it fails
  closed, naming the field, the same as an expression that can't be
  evaluated. We could have truncated the list instead, but then padding
  `env` with a thousand dummies would push the entry a deny looks for past
  the end. Refusing is the only answer an attacker can't use.
- **Stack.** The parser is generated by ANTLR, and it recurses: each
  bracket, and each `? :`, goes about ten grammar rules deeper, every one its
  own stack frame. Its 96-level cap counts only one of those rules, and it's
  checked on the way down, so by the time it refuses an expression the
  frames are already on the stack. A request handler runs on a tokio worker,
  whose stack is 2 MiB, and Rust has no way to turn "this needs more
  stack" into an error the handler could return, so the budget has to hold
  by construction. Unoptimised, `cel` needs about 170 KiB a level, so a
  dozen `{` used up a test thread's 2 MiB. So
  `compile_checked` measures the nesting first, in `policy/nesting.rs`, and
  refuses anything deeper than 32 levels (`MAX_EXPRESSION_NESTING`) before
  the parser starts. The scan is a loop, not a parser, and it reads the
  expression the way CEL's lexer does, so `')))'` in a string can't cancel
  the `(((` around it. Where the lexer would fail, the scan refuses rather
  than guesses: after an error ANTLR drops the characters it had read plus
  the one it failed on, so `{&}{&}` reaches the parser as `{{`, and the two
  would disagree about the depth. Each of those inputs is invalid CEL anyway.
  No policy we've seen nests more than three. Operator chains, `1+1+1+…`, parse
  as deep as they're long without a bracket, but 1,024 bytes hold about 500
  of them, which needs under 1 MiB. Since `cel` 0.15.1 the parser refuses
  more than 96 nested operators itself, as cel-go does, so a chain that long
  is now invalid CEL. `&&` chains and prefix operators such as `!` aren't
  counted. `Cargo.toml` builds `cel` and
  `antlr4rust` optimised in debug builds too, so tests and debug nodes use
  the stack a release does.
- **The calls.** `Env::stdlib()` plus the strings extension, `env.compile` to
  get a `Program`, `Context::with_env` and `add_variable_from_value` to bind
  `app`, `caller` and `source`, then `program.execute`. A spec becomes a CEL
  value through `serde_json`, which we then walk ourselves, so whole numbers
  become CEL `int` and `app.port == 8080` compares like with like.

So CEL stays, and the fallback isn't needed. One surprise: `namespace` is a
reserved word in CEL, so `namespace.cpu` doesn't even parse. That suits us,
because a policy can't name a namespace anyway; it reads `app.namespace`.

We also turn off the crate's default `chrono` feature. Policies see no clock,
so they don't need timestamps, and it saves a time-zone database in the
binary.

### Break-glass

What if someone commits a policy that denies everything? With webhooks, that's
the "API server is blocked" page. Here, two rules keep it from happening.
Policies match only apps and jobs, never policies, permissions or namespaces,
so `relish policy delete` always works. And there's no external service whose
absence can block writes, because everything runs inside Bun, from state that
Raft already replicates. The worst a bad policy can do is refuse apps until an
admin removes it.

### Jobs, and rules you only watch

Apps aren't the only thing a platform team wants rules for. A nightly report
job pulling `:latest` is the same mistake as an app doing it
([#1119](https://github.com/reliaburger/reliaburger/issues/1119)). So a policy
can say what it judges:

```toml
[policy.no-latest-anywhere]
applies_to = "both"                      # apps (the default), jobs or both
deny = "workload.image.endsWith(':latest')"
```

The default is `apps`, so every policy written before jobs could be judged
still means exactly what it meant. A jobs policy sees the job as `job`. A
policy for both sees `workload`, which holds only the fields apps and jobs
share, so `workload.port` is refused when the policy is committed rather
than failing on every job at apply time. We could have bound one variable
to whatever the workload was, but then an expression that reads `app.port`
would be fine on apps and broken on jobs, and you'd find out from a refused
cron job at three in the morning. Making the variable name carry the kind
keeps the commit check honest.

A job also has more than one way in. `relish apply` posts a manifest to
`/v1/apply`, but `relish run --batch` posts to `/v1/batch/array`, `relish
batch FILE` to `/v1/batch`, `relish batch submit` to `/v1/batch/manifest`, and a cron
job can be registered straight through `/v1/jobs/runs`. The first cut judged
jobs only on `/v1/apply`, so the same `:latest` job a policy refused there
went through untouched on the other four
([#1424](https://github.com/reliaburger/reliaburger/issues/1424)). The fix
puts the check where every route already meets: `admit_definition` in
`src/bun/job_api.rs`, which each of them calls to authorise and bind a job
before it's written. It takes a `PolicyCheck`, `Judge` or `Judged`, because
`/v1/apply` has already judged the job together with the rest of its
manifest and shouldn't record its audit findings twice. An enum with two
named variants reads better at the call site than a bare `true`, and the
compiler won't let a new caller forget to choose. A job definition keeps
its schedule and retry policy outside its template, so
`JobDefinition::to_spec` puts them back before judging: `job.schedule` reads
the same whichever route the job came in by. Warnings come back in the
answer as `policy_warnings`, and `relish` prints each as a `warning:` line.

The second addition is a third action. `action = "audit"` lets the apply go
ahead without telling the caller and records the finding in the audit log.
It's how you roll out a strict rule: commit it as `audit`, watch what it
would have refused, and change it to `deny` when nothing breaks it any more.
Gatekeeper calls this dry run.

And there's the question every new policy raises. It judges workloads as
they're applied, so it never touches what's already running, which is the
promise that keeps a policy commit from turning into a redeploy. But then
what *is* running that the new rule would refuse? `relish policy audit`
answers that, and a `relish wtf` row shows the same. It judges every
committed app and job the way its next apply would be judged, and changes
nothing. Gatekeeper runs a controller for this; we run the same pure
function when someone asks.

## Defaults only fill gaps

The second job admission does in Kubernetes is mutation: fill in a label, add
a limit, inject a sidecar. Platform teams want this badly. "Fill in our team
label" is as common a request as "deny `:latest`". So a policy can carry a
`default` fragment:

```toml
[policy.team-label]
match = "app.namespace == 'payments'"

[policy.team-label.default]
env.TEAM = "payments"
deploy.max_unavailable = 1
```

Here's the rule: **a default fills only fields you left out. It never
overwrites a value you wrote.** It's the same rule `_defaults.toml` already
follows, with the workload's explicit fields winning.

Why so strict? Kubernetes mutating webhooks can rewrite anything, and that's
where the confusion comes from. A later mutator changes a field an earlier one
set, so Kubernetes added `reinvocationPolicy: IfNeeded` to call mutators again,
and documents that "the number of additional invocations is not guaranteed to
be exactly one"
([dynamic admission control](https://kubernetes.io/docs/reference/access-authn-authz/extensible-admission-controllers/)).
Your manifest says one thing and the cluster runs another, and you find out by
diffing.

Fill-only removes most of that. Filling an absent field twice is a no-op, so
defaulting is idempotent by construction: evaluating twice gives the same
result as evaluating once. There's no reinvocation, because nothing can undo
anyone else's work. Defaults apply in policy-name order, then built-in
validation runs, then every `deny`, so validation sees the final spec. And you
always see your own values honoured. If a team must not use a value, the
answer is a `deny`, not a silent rewrite.

Two details came out of building it
([#1118](https://github.com/reliaburger/reliaburger/issues/1118)). First, each
policy's `match` sees the app as the policies before it left it, so a
`b-health` policy can say `match = "has(app.port)"` and pick up a port that
`a-port` filled in. That's what "in name order" has to mean if the order is to
matter at all. It also bounds the idempotence promise: filling twice gives the
same app unless an earlier policy's `match` tests a field a later one fills.
We never fill twice in practice, though, because the cluster always fills the
spec as you declared it, never the filled one, as the next section explains.
Second, "a field you left out" needs a precise meaning. We serialise the app
to JSON, and a field is absent when the JSON doesn't hold it or holds `null`.
That covers every optional field and every empty list or map. It doesn't
cover `replicas`, which always has a value (1 when you leave it out), so a
policy that tries to default `replicas` is refused when it's committed.
Nor can a default set `exec`, `script`, host volumes, `init`, `runtime` or
`sidecar`. The apply path checks those against the caller's token, on the
spec as declared, before any policy runs. A default filled in afterwards
would hand every matching app host access its deployer was never granted,
and the token check would never see it. The same goes for `owner`
([#1125](https://github.com/reliaburger/reliaburger/issues/1125)): only the
controller's own token or an admin may claim an app, and that's checked on the
declared spec too, so a default that filled it in would claim apps for a
controller their deployer can't speak for.

That rules some things out on purpose. A default can't rewrite an image
registry; that belongs with the trust policy and the pull-through cache
([Chapter 10](10-locking-it-down.md#trust-the-image-or-dont-run-it)). It can't
inject a sidecar either. If fill-only turns out too weak, we'll widen it with
evidence, not in advance.

### The diff trap

Fill-only defaults have one sharp edge, and it's with GitOps.

Lettuce works by comparing what's in git with the cluster's desired state, and
applying the difference. Now suppose we store only the *effective* spec, the
one with defaults filled in. Git says the app has no `TEAM` variable. The
cluster says it has `TEAM = "payments"`. Lettuce sees a difference and
re-applies. The policy fills the field again. The next sync sees the same
difference, and re-applies again. Forever.

The fix is to store the *declared* spec beside the effective one (or the list
of filled fields), and have Lettuce diff git against the declared spec. Then
what git owns is exactly what you wrote, and what the policy added sits beside
it. There's a precedent: the autoscaler's replica override is already a runtime
value that git doesn't own.

We store the whole declared spec, not the list of filled fields. Taking
fields back out of a spec would need a second, inverse operation that has to
agree with filling for ever, and a stored spec needs nothing but an equality
check. An app gets an entry, in a new `declared_apps` map in desired
state, whenever the spec the cluster stores differs from the one you wrote.
A default is one reason. The other was already there: the leader binds each
image tag to a digest before it writes the app, so `web:v1` is stored as
`web:v1@sha256:…`. Lettuce had a special case that read the digest back off
before comparing. With the declared spec stored, that special case only
matters for apps written before it, and `relish apply --dry-run` stops
calling an app with a bound image "updated" when nothing changed.

This has a consequence worth stating plainly: a new or changed default doesn't
reach a GitOps app until git changes that app. That's the same promise a new
`deny` makes, that a new policy never touches what already runs, and it's the
only behaviour that doesn't turn one policy commit into a redeploy of
everything it matches.

`relish apply --dry-run` shows each filled field and the policy that filled
it, so a default is never a surprise:

```text
Policies:
  FILL  policy team-label fills deploy.max_unavailable = 1 on app payments/web
  FILL  policy team-label fills env.TEAM = "payments" on app payments/web
```

## Templates, not new kinds

A CRD plus a controller exists to turn one high-level object ("a Postgres
cluster") into many low-level ones, and then keep them right. Those are two
different jobs, and splitting them is the whole trick.

**Expansion is a template.** A template has typed parameters and a body of
ordinary app, job and volume declarations, with `${param}` substitution and
nothing else. No conditionals, no loops, no functions.

```toml
[template.postgres]
params = { name = "string", size = "string", replicas = { type = "int", default = 1 } }
body = """
[app.${name}]
image = "postgres:17"
replicas = ${replicas}
[[app.${name}.volumes]]
path = "/var/lib/postgresql/data"
size = "${size}"
"""

[use.orders-db]
template = "postgres"
name = "orders-db"
size = "50Gi"
```

The expansion happens at apply time, in the compiler `relish` and Lettuce
share, and before policy runs. So what policy sees, and what lands in Raft, is
ordinary apps, plus a note of which template they came from. `relish apply
--dry-run`, our plan, shows the expanded result:

```text
  + app.orders-db
      image     postgres:17
      replicas  1
      from      use.orders-db (template postgres)
```

A few decisions came out of building it
([#1124](https://github.com/reliaburger/reliaburger/issues/1124)).

**Substitution knows where it is.** The body is a string, and the obvious
implementation is a find-and-replace followed by a TOML parse. Think about
what that does with a value like `x"` followed by a newline and
`[app.evil]`. The quote closes the string, and the value has just declared
an app of its own. It's SQL injection with square brackets. So the
substitution reads the body the way a TOML parser would, enough to know
whether each placeholder sits outside quotes, in a basic `"..."` string, in
a literal `'...'` string or in a comment. Inside a basic string the value is
escaped, so it stays one string whatever it holds. Outside quotes, where
`[app.${name}]` lives, a string must be a plain key of letters, digits, `-`
and `_`. A literal string can't escape anything, so a value with a `'` in it
is refused there. Integers and booleans can't break anything and go in as
written. No value can change the shape of the body, the same promise a bound
parameter makes for an SQL statement.

**Expanded apps are ordinary apps of the file that uses them.** In a
repository, a template in `templates.toml` can serve a `use` in
`payments/db.toml`, and the app it makes lands in the `payments` namespace
with `payments/_defaults.toml` filled in, exactly as if you'd written it
there. Policies judge it like any other app, and they can tell where it came
from: `app.provenance.template == 'postgres'` is a fine `match` for a rule
that only makes sense for databases.

It's a fine `match` for adding a rule, and a terrible one for lifting one
([#1430](https://github.com/reliaburger/reliaburger/issues/1430)).
Templates aren't an admin thing: any manifest can declare `[template.approved]`
and use it, and `provenance` is an ordinary field, so a hand-written app can
set it too. We looked at refusing a hand-written `provenance`, but it wouldn't
close the hole, because the self-declared template still would, and the
cluster can't tell one apart from `relish`'s own expansion anyway: `relish
apply` expands on your laptop and sends the apps with their provenance. So
the manual says what it is, a label. A policy that wants "only blessed
templates" needs the blessing to live somewhere a deployer can't write, and
today that's the policy itself: match the fields the template sets, not the
name it claims.

**Provenance is two strings.** The template's name and the `use`'s name, and
nothing else. No template version, no parameter values, no copy of the
body. The values are already in the spec they produced, and the body lives
in git. Because provenance is part of the spec, the declared-spec diff from
the last section needs no special case: what git declares after expansion
is exactly what the cluster stores, so a re-sync writes nothing. Like a
controller's `owner`, it isn't part of the app's version, so moving a
hand-written app into a template restarts nothing when the expansion comes
out the same. And because expansion runs before everything else, a body
that declares `owner = "${controller}"` gets no special treatment: the
owner rules see an ordinary app declaring an owner, and only that token or
an admin may apply it.

**No nesting, and no fighting.** A body holds apps and jobs and nothing
else, so a template can't use another template. Nesting is how a template
language grows into a programming language, and refusing it was the
simplest guard rail we could find. An expanded name that collides with an
app you declared, or with another `use`'s output, is refused. `relish
compile` normally lets a later file override an app with a warning, but not
when a template made either one. Two sources of truth fighting over one
name is a bug, not a feature.

**A placeholder no parameter fills is refused, even in a template nobody
uses.** Otherwise a typo like `${imgae}` would sit there quietly until the
day somebody tried the template.

Why not a new kind? Because every new kind the council stores and reconciles is
something the scheduler, the agent, the snapshot format and every future
version have to understand. That's the CRD sprawl from the start of the
chapter, in miniature. With templates, the council stores no new reconciled
kind, and the scheduler and agent never learn templates exist.

The risk is turning into Helm, with logic creeping into templates until
they're programs. The guard rails are deliberate: no logic in templates, a
template is a TOML resource like any other, and no template registry in the
first slice. Templates come from files or git.

**Day-two logic is a controller you run yourself.** Failover, backups and
version upgrades need code. Instead of an operator framework, we write down a
contract. A controller is an ordinary app with a token scoped to its namespace.
It reads the API and the event stream, and writes ordinary apps. Each app it
manages carries an `owner`, the name of its token, like Lettuce's ownership
set, so `relish apply`, GitOps and the controller don't fight over the same
app: an apply that doesn't name the owner skips the app with a note, GitOps
leaves it out of its diff, and only the owner or an admin can stop, delete,
roll back or release it. That's Fly's "expose the
primitives" model, with the guarantees Reliaburger already has: scoped tokens,
audit, and the one apply path. No SDK, no framework, no new kinds. The 0.2.4
exit test ([#1126](https://github.com/reliaburger/reliaburger/issues/1126)) is
a Postgres template plus a small controller that fails over a replica, written
against the public API only. It's at the end of the chapter, with what it
honestly proves.

## Escape hatches

Some gaps are better closed directly than through an extension point. The
evidence names a few things teams need badly and simple orchestrators refused
for years. Each of these is just a spec field, with its own tests.

**Sidecars** ([#1120](https://github.com/reliaburger/reliaburger/issues/1120)).
The whitepaper planned a `sidecar` field for v2
([what's deliberately not included](../whitepaper.md#23-whats-deliberately-not-included)).
The evidence says sidecars are one of the commonest reasons teams leave a
simple orchestrator, so we're bringing them forward. A sidecar shares the
parent's network namespace and lifecycle, starts before it and stops after it.
That ordering is precisely what Kubernetes needed KEP-753 to get right. A
sidecar's resources count towards the app's requests when it's scheduled:

```toml
[app.api]
image = "registry.example.com/api:3.2"
port = 8080

[[app.api.sidecar]]
name = "proxy"
image = "envoyproxy/envoy:v1.31.0"
args = ["-c", "/etc/envoy/envoy.yaml"]
cpu = "50m-200m"
memory = "64Mi-128Mi"
```

A sidecar that crashes restarts on its own. An app that crashes takes its
sidecars down with it and brings them back up first.

**Stop hooks** ([#1121](https://github.com/reliaburger/reliaburger/issues/1121)).
A `stop_signal`, a grace period and a `pre_stop` command. They're cheap, and
they remove a whole class of "we had to write a custom entrypoint" workarounds.
A deploy's drain and every other stop honour them:

```toml
[app.worker]
image = "registry.example.com/worker:2.1"
stop_signal = "SIGQUIT"
stop_grace = "2m"
pre_stop = ["/app/bin/worker", "hand-back-jobs"]
pre_stop_timeout = "20s"
```

**Gated runtime knobs** ([#1122](https://github.com/reliaburger/reliaburger/issues/1122)).
A small `[app.x.runtime]` allowlist: added capabilities, namespaced sysctls,
devices. Each use needs two keys, like host paths already do: the node must
allow it in `node.toml`, and the token must carry `host-exec`. Anything else is
refused at apply, with a reason. That's the Swarm `--privileged` and
`--device` lesson. Few teams need these flags, but those that do can't live
without them:

```toml
[app.files]
image = "ghcr.io/example/files:2.0"

[app.files.runtime]
capabilities = ["SYS_ADMIN"]
sysctls = { "net.core.somaxconn" = "4096" }
devices = [{ path = "/dev/fuse", permissions = "rw" }]
```

The node's half lives in its own `node.toml`:

```toml
[runtime]
allowed_capabilities = ["SYS_ADMIN"]
allowed_sysctls = ["net.core.somaxconn"]
allowed_devices = ["/dev/fuse"]
```

(The first version of this example was a VPN client with `CAP_NET_ADMIN`
and `/dev/net/tun`. It couldn't have worked, and the walkthrough below says
why.)

### The exec secret provider

The whitepaper also deferred external secret managers to v2. Linking a Vault
SDK, an AWS SDK and a GCP SDK into Bun is the opposite of a simple binary, and
each would bring its own release cadence. But there's a much older protocol
that solves this: the credential helper. Git and Docker both ask a separate
binary for secrets, over JSON on stdin and stdout. Nomad's "common plugin
interface" works the same way.

So an env value can name a provider
([#1123](https://github.com/reliaburger/reliaburger/issues/1123)):

```toml
[app.api]
image = "registry.example.com/api:1.4"
env = { DB_PASSWORD = "PROVIDER[vault:secret/db#password]" }
```

When an instance launches, the node runs the provider binary, allowlisted in
`node.toml` like `allowed_binaries`, with a JSON request on stdin and a
timeout, and reads the secret from its stdout. No vendor SDK is linked into
Bun. A node advertises which providers it has, and the scheduler only places
the app on nodes that have them.

It fails closed. If the provider is missing, slow or broken, the instance
doesn't start, and `relish wtf` says why. Only the apps that use that provider
are affected. That's the difference from a webhook: the failure stays with the
app that chose the dependency, instead of spreading to the whole cluster's
write path.

## What we chose not to do

Every one of these was considered. Here's why each is out.

**No synchronous admission webhooks.** The first section is the argument.
Reliaburger would have a nastier variant too: a webhook served by an app
inside the cluster can deny the deploy that would fix it, and the leader's
apply path would block on a network call. Fail open, and the policy isn't a
policy. Fail closed, and the cluster's writes depend on someone's service. If
you want to react to changes, the existing signed alert webhooks and the
planned event stream let a controller act *after* a write, off the write path.

**No CRDs or operator framework.** No user-defined kinds that the council
stores and reconciles. Templates expand to existing kinds, and controllers are
API clients.

**No dynamic libraries.** Rust's default type layout makes no guarantees
([type layout](https://doc.rust-lang.org/reference/type-layout.html)), so a
Rust `dylib` only works with the same compiler and flags
([linkage](https://doc.rust-lang.org/reference/linkage.html)). A stable Rust
ABI has been an open tracking issue since 2023
([rust#111423](https://github.com/rust-lang/rust/issues/111423)). Even with a
C ABI, a native plugin shares Bun's address space and privileges, and Bun runs
as root on most nodes. There's no sandbox at all. That alone rules it out.

**No Wasm, for now.** Wasm is the one real contender, and Kubewarden shows it
works for admission. But Wasmtime is a large dependency with its own advisory
stream, and the interface we'd hand module authors would become an API. Before
1.0 we break APIs freely, which makes modules a poor deal for the people
writing them. Scheduler hooks would be worse: the leader admits job chunks at
thousands a second, and a module call per candidate node per placement is a
new cost on that path, plus a new way for two leaders to place differently.
So Wasm waits behind a gated spike
([#1127](https://github.com/reliaburger/reliaburger/issues/1127)), triggered
only by a documented gap that policies, escape hatches, providers and
templates can't close.

**No mutation that overwrites user values**, and no reinvocation.

**No network, storage or runtime plug-in interfaces** (CNI, CSI, CRI). The
whitepaper's reasons still hold, and the evidence doesn't show these as
reasons teams leave.

**No Rego, no CUE, no general scripting** (Lua, Rhai, JavaScript) inside Bun.

**No plugin binaries for `relish`.** The CLI's design keeps "no plugins".
`--output json` and the API are its extension points.

## Rust walkthrough

Each issue on the 0.2.4 train adds its part here, with real listings from the
source.

### The policy kind and the pure function

([#1117](https://github.com/reliaburger/reliaburger/issues/1117)) A policy is
a plain struct in `src/config/policy.rs`:

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicySpec {
    #[serde(rename = "match", default, skip_serializing_if = "Option::is_none")]
    pub match_expression: Option<String>,
    pub deny: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default)]
    pub action: PolicyAction,
}
```

`match` is a keyword in Rust, the way `switch` is in C, so the field can't be
called that. `#[serde(rename = "match")]` keeps the Rust name readable and the
TOML name what people expect. `deny_unknown_fields` turns a typo like
`mesage` into an error rather than a policy without a message.

The function the leader runs lives in `src/policy/mod.rs`. Its signature:

```rust
pub fn evaluate_app(
    set: &PolicySet,
    app_id: &AppId,
    spec: &AppSpec,
    caller: &Caller,
    source: Source,
) -> Verdict
```

Every parameter is a shared reference except `source`, which is a small
`Copy` enum passed by value. `Verdict` holds two lists, `denials` and
`warnings`. We didn't end up with `Result<Evaluated, Denials>` here, because
GitOps needs both lists for every app, denied or not, and a `Result` gives you
one side or the other. The `Result` lives one level up instead, in `admit`:

```rust
pub fn admit(
    committed: &BTreeMap<String, PolicySpec>,
    generation: u64,
    config: &Config,
    caller: &Caller,
    source: Source,
    writes: Vec<RaftRequest>,
) -> Result<Admitted, AdmitError>
```

`writes` is a `Vec` passed by value, not a slice: `admit` *takes ownership* of
the writes and hands them back wrapped. In Go you'd pass the slice and hope
nobody kept using the old one. In Rust the caller's `writes` variable is moved
into the call and can't be touched again, so nobody can accidentally send the
unwrapped writes to Raft. A denied config gets `Err(AdmitError::Denied(..))`
and the writes are dropped with it. There's no way to get them back out.

Inside, one policy is two compiled programs and a decision:

```rust
fn decide(policy: &CompiledPolicy, context: &Context) -> Result<bool, String> {
    if let Some(program) = &policy.match_program
        && !run(PolicyField::Match, program, context)?
    {
        return Ok(false);
    }
    run(PolicyField::Deny, &policy.deny_program, context)
}
```

`if let ... && ...` is a *let chain*, new in the 2024 edition: it binds
`program` only when the policy has a `match`, and goes on to the condition in
the same `if`. The `?` after `run(...)` returns early with the error, so an
expression that fails to evaluate becomes an `Err`, which `evaluate_app` turns
into a finding: a broken deny policy refuses the app. Failing closed is the
point. A policy that can't decide must not wave things through.

`run` itself wraps the crate's `execute` in `std::panic::catch_unwind`. Rust
code shouldn't panic on bad input, and the crate is young. A panic inside the
GitOps loop would kill the loop, so we turn one into a refused app instead.
`catch_unwind` needs its closure to be *unwind safe*, a marker trait saying
nothing half-updated is visible after a panic. Ours only reads, so we tell the
compiler with `AssertUnwindSafe`.

### Checking a policy before it's committed

`check_policy` in `src/policy/check.rs` compiles each expression, then walks
its syntax tree. The tree is the crate's `Expr` enum, and the walk is one
`match` with an arm per variant:

```rust
Expr::Select(select) => {
    if let Expr::Ident(variable) = &select.operand.expr
        && !bound.contains(variable)
    {
        check_field(field, variable, &select.field)?;
    }
    check_names(field, &select.operand, bound)
}
```

A `Select` is `app.memory`; when its operand is the bare identifier `app`, the
field must be one of `APP_FIELDS`. A free identifier must be `app`, `caller`
or `source`, and that's how a policy is stopped from matching policies: it
can't name them. The `bound` vector holds the loop variables of the macros
(`app.command.all(word, ...)` binds `word`), pushed on the way into a
comprehension and truncated on the way out. Because `match` on an enum must
cover every variant, a future crate version that adds an expression kind
breaks our build, not our check. We'd rather find out that way.

`APP_FIELDS` is a hand-written list, and hand-written lists drift. A test
keeps it honest: it asks serde to parse an `AppSpec` with an unknown key, and
reads the list of expected keys out of the error message.

### The generation fence

The state machine's side is short, as promised:

```rust
RaftRequest::PolicyFenced { generation, change } => {
    // (checks that `change` is an app write)
    if *generation != self.state.policy_generation {
        return Some(CouncilResponse::PolicyGenerationMoved {
            current: self.state.policy_generation,
        });
    }
    return self.apply_request_at(change, position);
}
```

`PolicyFenced` *wraps* another `RaftRequest` in a `Box`. An enum variant can't
contain its own type directly, because the compiler needs to know the size of
every value, and a type containing itself would be infinitely big. A `Box` is
a pointer to the heap, a fixed size, so the recursion is fine. `GitOpsWrite`
uses the same trick, and the two nest: GitOps sends a `PolicyFenced` around a
`GitOpsWrite` around an `AppSpec`, and each layer checks one thing.

Why a new response variant rather than a `Refused { reason }` string? Because
the callers act on it. `cluster_apply` and the Lettuce runner `match` on
`PolicyGenerationMoved` and judge the remaining apps again; matching on the
text of a reason would break the first time someone rewords it.

A config can carry policies and apps together. Its policy writes come first,
and each moves the generation by one, so `admit` fences the apps on
`generation + config.policy.len()`. If anyone else writes a policy in
between, the numbers don't match, the fence trips, and the apply judges again,
now with the committed set, which includes its own policies.

### Fill-only defaults

([#1118](https://github.com/reliaburger/reliaburger/issues/1118)) A policy's
`default` arrives as a TOML table, but we keep it as JSON:

```rust
#[serde(default, skip_serializing_if = "Option::is_none")]
pub default: Option<serde_json::Map<String, serde_json::Value>>,
```

`serde_json::Value` is serde's "any JSON value" enum: `Null`, `Bool`,
`Number`, `String`, `Array` or `Object`. Because serde separates the data
model from the format, the TOML parser can fill a `serde_json::Map` directly:
it walks the TOML table and hands serde maps, strings and numbers, and serde
doesn't care which format they came from. Raft carries desired state as JSON
anyway, so the table crosses the wire as itself. `deny` became an
`Option<String>` at the same time, because a policy that only fills defaults
has nothing to deny. `check_policy` refuses a policy with neither.

Filling is one recursive function in `src/policy/defaults.rs`:

```rust
pub(super) fn fill(
    target: &mut Map<String, Value>,
    fragment: &Map<String, Value>,
    prefix: &str,
    filled: &mut Vec<(String, Value)>,
) {
    for (key, value) in fragment {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        let absent = matches!(target.get(key), None | Some(Value::Null));
        match (target.get_mut(key), value) {
            (Some(Value::Object(existing)), Value::Object(inner)) => {
                fill(existing, inner, &path, filled);
            }
            (_, Value::Object(inner)) if absent && !inner.is_empty() => {
                let mut table = Map::new();
                fill(&mut table, inner, &path, filled);
                target.insert(key.clone(), Value::Object(table));
            }
            _ if absent => {
                target.insert(key.clone(), value.clone());
                filled.push((path, value.clone()));
            }
            _ => {}
        }
    }
}
```

The parameters show who may change what. `target` is `&mut`, the app being
filled; `fragment` is `&`, the policy's table, which nothing here can alter;
and `filled` is `&mut` so each call can append the paths it filled. In C you'd
pass pointers and promise in a comment; here the compiler holds every caller
to it.

The `match` is on a *tuple* of two things at once: what the app holds at this
key, and what the default holds. Rust checks the arms top to bottom. Both are
tables: recurse, which is how `env.TEAM` joins an app's own `env` without
disturbing its other variables. The default is a table and the app has
nothing: build the table leaf by leaf, so `relish apply` can report
`deploy.max_unavailable` rather than all of `deploy`. The app has nothing and
the default is a plain value: copy it. Anything else, `_ => {}`, means the app
holds a value, and the app wins. There's no arm that writes over a value, so
"never overwrites" isn't a rule the code follows. It's a rule the code can't
break.

The `if absent` after a pattern is a match guard, and `absent` comes from
`matches!`, both of which we've met before. What's worth a closer look is
why `absent` is worked out *before* the `match`. `target.get_mut(key)`
borrows `target` mutably for the whole `match`, and while a mutable borrow is
alive the compiler won't let anything else read `target`, not even a guard.
This is the borrow checker's one-writer-or-many-readers rule at small scale.
Asking the question first, while nothing holds a mutable borrow, is the usual
way round it.

`apply_default` serialises the app to JSON, fills it, and deserialises the
result back into an `AppSpec`. The round trip is what keeps the types honest:
if a default gave `port` a string, serde refuses to turn it back into a `u16`.
The commit check uses the same trick. It fills the default into an app that
sets nothing, reads it back, and refuses the policy if serde complains or if
a key the default named has vanished on the way, which is what happens to a
key no field keeps.

`judge_app` runs the three stages in order. For each policy with a default,
in name order, it evaluates `match` against the spec so far and fills;
then, if anything was filled, it runs the same `validate_app_spec` that
`relish apply` runs on a declared app; then every `deny`. `admit` returns the
filled specs. `fence` compares each app write with the app as declared, and
when they differ it hands the fence the declared one:

```rust
PolicyFenced {
    generation: u64,
    change: Box<RaftRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    declared: Option<Box<AppSpec>>,
},
```

The state machine applies `change` first, and only if that wasn't refused
does it record `declared` in `DesiredState::declared_apps`, or remove the
entry when `declared` is `None`. Any other write that changes an app's spec,
a rollback say, clears the entry, because the new spec is its own
declaration. A write of the *same* spec keeps it. That's what a GitOps
adoption sends: the spec the cluster already runs, filled fields and all,
to record that GitOps owns it.

On the GitOps side the fix is one line in `diff_apps`, with a comment that
names the trap:

```rust
let current_spec = current.declared_apps.get(app_id).unwrap_or(effective_spec);
```

`get` returns an `Option<&AppSpec>`, and `unwrap_or` gives the effective spec
when there's no declared one.

### Jobs, the audit action and `relish policy audit`

([#1119](https://github.com/reliaburger/reliaburger/issues/1119)) Which
workloads a policy judges is an enum with a default:

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PolicyTarget {
    #[default]
    Apps,
    Jobs,
    Both,
}
```

and the field that holds it skips itself when it's the default:

```rust
#[serde(default, skip_serializing_if = "PolicyTarget::is_apps")]
pub applies_to: PolicyTarget,
```

`#[default]` on a variant tells `#[derive(Default)]` which one
`PolicyTarget::default()` returns, and `#[serde(default)]` calls that when
the TOML leaves the key out. The two together are the whole compatibility
story for old policies: they parse as `Apps`, and they serialise without
the key, exactly as before.

Which variables an expression may name now depends on the target, so the
name check takes it as a parameter:

```rust
pub fn workload_variables(target: PolicyTarget) -> &'static [&'static str] {
    match target {
        PolicyTarget::Apps => &["app", "workload"],
        PolicyTarget::Jobs => &["job", "workload"],
        PolicyTarget::Both => &["workload"],
    }
}
```

The return type, `&'static [&'static str]`, is a slice that lives for the
whole program: each arm returns a reference to an array the compiler bakes
into the binary, so there's nothing to allocate and nothing to free. It's
the Rust spelling of a `static const char *[]` in C. `WORKLOAD_FIELDS` is
the intersection of `APP_FIELDS` and the new `JOB_FIELDS`, and a test checks
it is exactly that, the same way `APP_FIELDS` is checked against serde.

When the leader judges a workload, the context binds the same value twice,
once as `app` or `job` and once as `workload`. The policy loop skips a
policy whose target doesn't cover the workload's kind, using a `matches!`
over a tuple, `(kind, target)`, with `(_, PolicyTarget::Both)` as the first
pattern: `_` matches anything, so "both" covers either kind without a
separate arm per combination.

`PolicyAction` grew an `Audit` variant, and adding it broke the build in
every `match` that turned an action into words or a list. That's the
exhaustive `match` from Chapter 1 earning its keep: the compiler listed
each place that needed a decision about audit findings, and `Verdict` got a
third list, `audits`, beside `denials` and `warnings`. A `Finding` now also
carries a `WorkloadKind`, so a refusal says `policy pinned denies job
default/nightly` rather than calling a job an app.

The audit itself, in `src/policy/audit.rs`, is two functions. `audit` reads
desired state and gathers what to judge: each app's declared spec where
the cluster kept one (#1118), otherwise the stored spec with its image read
back as the tag it was bound from, and each job definition with its
schedule put back. `audit_workloads` takes plain slices and runs
`judge_app` and `judge_job` over them, so the unit tests can hand it apps
and jobs without building a cluster. The route runs it on a copy of
desired state inside `tokio::task::spawn_blocking`, because judging every
workload is CPU work that would otherwise hold up an async thread.

At first only the audit did that. The apply path judged inline, on whichever
tokio worker took the request, and so did the GitOps runner and the job
routes ([#1431](https://github.com/reliaburger/reliaburger/issues/1431)).
One judgement is microseconds, which is why nobody noticed, but its cost is
partly the caller's to choose, and a worker busy judging is a worker not
serving heartbeats and API calls. Now they all go through `spawn_blocking`.
`policy::admit_blocking` wraps `admit`, taking every argument by value:
`spawn_blocking` wants a `'static` closure, because the thread may outlive
the function that started it, so nothing it holds can borrow from the
caller's stack. In Go you'd capture what you like in a goroutine and the
garbage collector keeps it alive; Rust makes you hand ownership over, and a
clone of the config is the price. The GitOps runner's cached `PolicySet`
moved into an `Arc` for the same reason: the blocking thread gets a second
handle to the compiled set rather than a borrow of the cache.

Who is the caller, when nobody is applying? The audit asks what the next
write would get, so it judges each app as its next writer: GitOps for an app
GitOps owns, the controller's token for an app a controller owns
([#1125](https://github.com/reliaburger/reliaburger/issues/1125)), with the
role read from that token, and the cluster's own `audit` caller for the rest.

And who may read it? Any token can read the policies themselves, so the
first cut let any token read the audit too. That was a leak
([#1432](https://github.com/reliaburger/reliaburger/issues/1432)): a policy
is a rule, but a finding names a workload, its namespace and why it's
broken, and a controller's token scoped to `team-a` could list every other
team's apps that way. Everywhere else a scoped token reads only its own
namespaces, events included (#1125). So `audit` became a thin wrapper round
`audit_visible`, which takes a predicate, `impl Fn(&AppId) -> bool`, and
judges only the workloads it keeps. `impl Trait` in argument position is
Rust's way of saying "any type that implements this", much like a Go
parameter of interface type, except that the compiler generates a copy of
the function for each closure it's called with, so there's no indirect call.
The handler builds the predicate from the caller's scope and moves it into
`spawn_blocking`. The counts come from the filtered lists, so a scoped
caller can't even tell how many other workloads there are.

The job half of the audit went untested at first: building job definitions
in desired state needs the task-array machinery, so #1119 covered it by
review (#1322). The tests now go through the real router instead, which
already has that machinery: they submit a job to `/v1/jobs/runs`, commit a
jobs policy, and read the audit. One checks a scheduled job is judged with
its schedule put back, by a rule that names `job.schedule`. Another pins a
decision the review left open: a one-off job is judged while a run refers
to it; once its last run is pruned its definition expires, and so does its
place in the audit, because a job that will never run again has nothing
left to refuse.

The third decision didn't stay a decision for long. Take a job pinned as
`report:latest@sha256:…`. It runs exactly that digest, so a rule against
`:latest` has nothing to say about it. But the audit judged it as
`report:latest`, because it read every job image back through `unbound`.
It had to: `report:latest` bound by the leader is stored as
`report:latest@sha256:…` too, and nothing in the definition said which of
the two the caller wrote. Apps escaped that because #1118 keeps the declared
spec beside the stored one. Since 0.3.4 jobs do the same.

What does a job's declared spec hold? We looked at what admission changes.
Policy defaults fill in apps, not jobs. Binding swaps a tag for a digest,
and a signature check pins a signed image the same way. That's the whole
list, and both touch only the image. So `JobDefinition` grew one field
rather than a second copy of itself:

```rust
/// The image the job declared, kept when admission bound its tag to a
/// digest or pinned a signed image, so the stored image differs.
#[serde(default, skip_serializing_if = "Option::is_none")]
pub declared_image: Option<String>,
```

`declared_spec()` is `to_spec()` with that image put back, and the audit
judges it. A whole `JobSpec` would have doubled every definition, and they
all count against a 20 KiB cap. If jobs ever take policy defaults, the
field grows into a spec then.

Admission settles the field in one place, `admit_definition`, which every
route that keeps a definition calls:

```rust
let declared = definition.template.image.clone();
super::task_array_api::admit_template_image(state, binder, &mut definition.template).await?;
definition.settle_declared_image(declared);
```

and `settle_declared_image` is one line:

```rust
self.declared_image = declared.filter(|declared| {
    self.template.image.as_deref() != Some(declared.as_str())
});
```

`Option::filter` keeps the value only when the closure says yes, so the
field is `None` whenever the image came through unchanged. One stored form
for one definition matters here: the definition's digest decides whether a
retried submission is the same run, and `validate` refuses a declared image
equal to the stored one, or one beside no image at all. `/v1/jobs/runs`
takes a whole `JobDefinition` as JSON, so a caller could name a
`declared_image` of their own. `admit_definition` clears it before anything
reads it: the declared image is what admission saw, never what the request
claims.

The awkward part was the two writes that don't carry definitions. A batch
(`RegisterJobs`) and a job manifest (`DeployBegin`) carry `JobSpec`s, and
the store turns them into definitions itself, later in a deployment's case,
once its apps commit. A `JobSpec` is the manifest's own type, so a field
there would be one any manifest could set. Instead each write carries a map
beside its specs, `declared_images: BTreeMap<String, String>`, job name to
image, and a deployment keeps it in its record until its jobs commit. The
store refuses a name the write doesn't carry, and a replayed deployment
must match its declared images as well as its config.

`JobDefinition` and `DeploymentRecord` refuse unknown fields, and they live
in Raft state, so an older node can't read what a newer one writes. That's
a protocol and state bump, which is why this waited for a release that
bumped the format anyway: 0.3.4.

### The exec secret provider

([#1123](https://github.com/reliaburger/reliaburger/issues/1123)) The code
lives in `src/sesame/secret_provider.rs`. It has three jobs: parse the
reference, run the provider safely, and hand the launch either a secret or a
reason.

**A reference is a type, not a string.** `EnvValue` already had two variants,
`Plain` and `Encrypted`. It gets a third:

```rust
pub enum EnvValue {
    Plain(String),
    Encrypted(String),
    /// `PROVIDER[name:path]`: resolved on the node when an instance launches.
    Provider(crate::sesame::secret_provider::SecretReference),
}
```

Adding a variant to an enum is the cheapest code review you'll ever get.
Every `match` on `EnvValue` that listed `Plain` and `Encrypted` stopped
compiling, so the compiler walked us through each place that has to decide
what a provider value means: the dashboard shows the reference (it names
where the secret lives, not the secret), the Kubernetes exporter writes the
reference and warns, the GitOps "this looks like a plaintext secret" check
leaves it alone, and the job paths never see one, because validation refuses
it. In Go you'd add a constant to a string-typed kind and grep for the
switches; here, missing one is a build error.

The deserialiser does the parsing, so a malformed reference never gets as far
as Raft:

```rust
} else if crate::sesame::secret_provider::SecretReference::is_reference(&s) {
    crate::sesame::secret_provider::SecretReference::parse(&s)
        .map(EnvValue::Provider)
        .map_err(serde::de::Error::custom)
}
```

`serde::de::Error::custom` turns our `ReferenceError` into whatever error type
the format in use (TOML, JSON, postcard) wants. The provider's name is a
newtype, `ProviderName`, with `#[serde(try_from = "String", into = "String")]`,
which tells serde to deserialise a `String` and then run our `TryFrom`, so a
name that isn't a lowercase DNS label can't exist, whether it came from an
env value or from `node.toml`.

**Running the provider.** This is `tokio::process::Command`, the async twin of
`std::process::Command`:

```rust
let mut command = tokio::process::Command::new(&config.binary);
command
    .env_clear()
    .env("PATH", PROVIDER_PATH)
    .envs(&config.env)
    .current_dir("/")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true);
#[cfg(unix)]
command.process_group(0);
```

`env_clear()` matters more than it looks. Bun runs as root with whatever its
service manager handed it, and none of that is the provider's business, so
the provider gets a default `PATH` and exactly the `env` the operator wrote.
`process_group(0)` makes it the leader of a new process group, which pays off
when it has to die. `kill_on_drop(true)` is a belt to go with those braces: if
the future holding the child is dropped, say because the deploy is cancelled,
tokio kills the process instead of leaking it.

The exchange itself is one `async` function, and the timeout wraps all of it:

```rust
let outcome = tokio::time::timeout(timeout, exchange(&mut child, &request, limit)).await;
```

`exchange` writes the request, reads stdout and waits for the exit. The read
is the interesting line:

```rust
stdout
    .take(limit as u64 + 1)
    .read_to_end(&mut output)
    .await?;
```

`AsyncReadExt::take` wraps the reader in one that reports end-of-file after
`limit + 1` bytes. If we get that extra byte, the provider wrote too much, and
we never buffered more than one byte past the cap. A provider stuck in a loop
printing `yes` costs Bun 64 KiB, not its memory.

Our first version read to end-of-file and only then waited for the exit. It
passed every test on its own, and timed out in a crowd. End-of-file on a pipe
means every copy of its write end is closed, and on macOS a copy can leak:
Rust's standard library creates the pipe and only then marks it close-on-exec,
so a process spawned by another thread in between inherits it. One test's
`sleep 30` was holding the stdout of every other test's provider. Linux
creates the pipe close-on-exec in one call, but a provider that leaves a
child running would do the same thing anywhere. So the read races the exit:

```rust
tokio::select! {
    result = &mut read => {
        result?;
        None
    }
    status = child.wait() => {
        if let Ok(result) = tokio::time::timeout(DRAIN_AFTER_EXIT, &mut read).await {
            result?;
        }
        Some(status?)
    }
}
```

`tokio::select!` polls both futures and runs the branch of whichever finishes
first, dropping the other. `read` is pinned with `tokio::pin!` and passed as
`&mut read`, so losing the race doesn't drop it: when the exit wins, we keep
reading for a tenth of a second, which is plenty to empty a pipe whose writer
has gone. The request got the matching change: it ends in a newline, so a
provider can answer after one line instead of waiting for end-of-file on
stdin.

`tokio::time::timeout` returns `Err(Elapsed)` when the deadline wins, and
drops the inner future. Dropping a future in Rust cancels it: there's no
thread to interrupt, the state machine just stops being polled. But the
*process* is still running, and so is anything it started. A shell script
that runs `sleep 30` has a child of its own, which `kill` on the script would
orphan, and that orphan would hold stdout open. That's why we put the provider
in its own group, and kill the group:

```rust
async fn kill_provider(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(group) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
        // The child isn't reaped yet, so the group id can't have been reused.
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(group),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    let _ = child.kill().await;
}
```

The comment is the subtle part. A process group id is the leader's pid, and
pids get reused. But a child that has exited and hasn't been waited for is a
zombie, and a zombie still holds its pid. We only call `killpg` before
`child.kill()` reaps it, so we can't hit some unrelated process that inherited
the number.

**Errors that can't leak.** The rule is that no error carries a secret. That
sounds easy until you remember where errors come from. The provider's answer
is parsed with serde:

```rust
// A parse error's message can quote the input, which is the secret, so
// only whether it parsed is kept.
let response = serde_json::from_slice::<ProviderResponse>(output).ok();
```

`serde_json`'s errors are helpful: `invalid type: string "hunter2", expected
u32`. That's exactly what we can't print. `.ok()` turns the `Result` into an
`Option` and throws the message away, and a malformed answer gets a fixed
reason instead. `ProviderResponse` doesn't derive `Debug`, so nobody can
`{:?}` a secret into a log by accident. The tests feed the provider answers
designed to trip each of these, and check that the secret appears in no
message.

**Where it runs.** Building the OCI spec happens on the agent loop, which must
never wait (chapter 14's loop rule). A provider can take five seconds. So
`build_env_with_decryptor` passes a provider value straight through, and the
call happens later, on the deploy or restart task, just before the runtime
creates the instance:

```rust
pub(super) async fn create_with_secrets<'s, G: Grill>(
    grill: &G,
    providers: &crate::sesame::secret_provider::SecretProviders,
    target: LaunchTarget<'_>,
    spec: &'s crate::grill::oci::OciSpec,
) -> Result<std::borrow::Cow<'s, crate::grill::oci::OciSpec>, crate::grill::GrillError> {
```

Two Rust things are going on in that signature. `'s` is a named lifetime: it
says the returned value may borrow from `spec`, and so can't outlive it. And
`Cow` (clone on write, which we met in chapter 5) is either `Borrowed(&'s
OciSpec)` or `Owned(OciSpec)`. An app with no provider values gets the
caller's spec back, borrowed, with no copy. One with provider values gets an
owned copy with the secrets filled in. The caller uses either through `&*`
without caring which.

**Which values are references.** The first version found them by scanning
the built environment for strings that start with `PROVIDER[`. By then that
environment held more than references: the decrypted plaintext of every
`ENC[AGE:...]` secret. So an encrypted value whose
plaintext started with `PROVIDER[` was sent to a provider (#1819). The
apply-time checks never saw it, because nobody can read an encrypted value
at apply. It took someone who could set the app's secrets, and it could only
reach a provider an admin had installed on the node, but it meant those
checks didn't hold.

The type knew all along. `EnvValue::Provider` is a different variant from
`EnvValue::Encrypted`, and the information was lost only when the env was
flattened into `KEY=value` strings. So the flattening keeps it: `OciProcess`
gains `provider_env`, the names of the variables the config declared as
references, and `resolve_env` resolves those names and nothing else. Every
other entry passes through, whatever it looks like. An init container or a
sidecar inherits the app's names, minus any its own `env` replaces, plus its
own references. Jobs and task arrays never resolve anything: validation
refuses a provider value there, so their `provider_env` stays empty. The
test seals a real `ENC[AGE:...]` value whose plaintext is
`PROVIDER[vault:secret/db#password]`, builds the spec with the key, launches
it through a provider script that records any call, and checks the workload
gets the plaintext and the provider is never run.

That copy goes to the runtime, and nowhere else in Bun. The supervisor
keeps the original, references and all, so a restart asks the provider again.
That means a secret rotated at the source reaches the next restart, and Bun's
memory holds no secrets it doesn't need.

**Two copies that have to agree (#2334).** The runtime does keep its copy.
runc writes the spec it was handed into its launch intent (chapter 10's
`intent.json`, 0600, scrubbed to names when the generation retires), and
when Bun restarts it compares that intent with its own adoption record
before it adopts anything. The record holds
`DB_PASSWORD=PROVIDER[vault:secret/db#password]` and
`provider_env = ["DB_PASSWORD"]`. The intent holds `DB_PASSWORD=hunter2` and
no `provider_env` at all. `matches_journal` saw two different requests and
retired the launch. So every restart and every self-upgrade killed each app
that used a provider, and its sidecars with it, which is exactly what
adoption exists to prevent.

We had two ways out. We could journal the references and resolve only when
writing runc's bundle, but the intents a 0.3.2 node already wrote hold
values, and they have to adopt after the upgrade too. Or we compare on a
shape both copies share, which handles old intents and new ones alike. We
took the second:

```rust
fn without_provider_values(&self, declared: &[&str]) -> OciSpec {
    let mut shape = self.clone();
    for entry in &mut shape.process.env {
        if let Some((name, _value)) = entry.split_once('=')
            && declared.contains(&name)
        {
            *entry = name.to_string();
        }
    }
    shape.process.provider_env.clear();
    shape
}
```

`matches_journal` collects the declared names from both sides (so it
doesn't matter which one you call it on), cuts those variables down to their
names in both, clears `provider_env`, and compares what's left the same two
ways as before. The `if let ... && ...` is a *let chain*, new in Rust 2024: the
pattern has to match and the condition hold, in one `if`, without nesting a
second one inside. Only the provider's own variables lose their values. A
literal value that just looks like a reference isn't in `provider_env`
(#1819), so it still has to match exactly, and so does every other field: a
launch from another image, other arguments or another plain variable is
still a conflict. What we give up is noticing that the reference itself
changed. That's fine, because a changed reference is a new deploy, and a new
deploy writes a new record and a new intent together.

The process runtime had the same bug twice over. Its owner records the
resolved spec too, and `ProcessGrill::adopt` compared it with the record using
plain `!=`. That didn't just restart the app: the adoption error stopped the
new Bun starting at all, so a self-upgrade crash-looped and reverted. It now
calls `matches_journal` like everything else. The real-binary self-upgrade
test found that one, which is a fair argument for keeping a test that runs the
whole binary even when the unit tests are green.

The tests drive a restart through the sidecar adoption harness: deploy an app
whose env and whose proxy sidecar both use a provider, hand the restarted
agent a launch inventory holding the resolved specs the runtime got, and
check that the instance and both sidecars see only `adopt`. They also check
that no adoption record on disk contains the provider's value. A twin test
changes one argument in the journalled spec and checks all three are killed
instead.

**Failing closed.** A provider error becomes a new `LaunchProblem` variant:

```rust
/// A `PROVIDER[...]` env value couldn't be resolved (#1123). The launch
/// fails closed: the instance never runs without its secret.
#[error(transparent)]
SecretUnavailable(#[from] crate::sesame::secret_provider::SecretResolutionError),
```

`LaunchProblem` is what a missing binary already produced (#881), and
everything downstream already knew what to do with one: mark the instance
`Failed` with the reason, show it in `/v1/status` and `relish wtf`, and not
burn the restart budget on a launch that would fail the same way. The
`#[from]` attribute generates `impl From<SecretResolutionError> for
LaunchProblem`, which is why `create_with_secrets` can write
`problem: error.into()`. We wrote no new failure path, just a new reason to
take the existing one.

**Brief outages (#1308).** Failing closed is right when the provider says no,
but not when it's down for a second, restarting say. Then a restarted instance
stayed failed until the next deploy. So one provider call is wrapped in a
retry loop:

```rust
loop {
    match self.resolve(reference, variable, context).await {
        Err(error) if error.is_transient() && attempt < RESOLVE_ATTEMPTS => {
            tokio::time::sleep(pause).await;
            pause *= 2;
            attempt += 1;
        }
        outcome => return outcome,
    }
}
```

The `if` after a pattern is a *match guard*: the arm matches only when the
pattern fits and the condition holds. Anything else, a success, a
non-transient error or the last attempt's error, falls through to `outcome`,
a pattern that binds the whole value, and is returned. `loop` is Rust's
endless loop, and the `return` inside it is the only way out. `is_transient`
lists the failures worth repeating: a spawn failure, broken pipes, a timeout,
an exit with no answer. A provider that answers with an `error` has made a
decision, and asking again would only repeat it. The sleep is
`tokio::time::sleep`, which yields to the runtime, and the loop runs on the
deploy worker or the restart task, never the agent loop, so a slow provider
holds up only its own instance.

**Placement.** A node advertises its providers in its capability report,
`NodeCapabilities::secret_providers`, and `node_can_run` gains one line:

```rust
&& requirements
    .secret_providers
    .is_subset(&node.capabilities.secret_providers)
```

Both are `BTreeSet<ProviderName>`, and `is_subset` is the whole check. An app
that names no provider has an empty set, which is a subset of anything.

### Stop hooks

Stop hooks were the smallest escape hatch, so they landed first. Before
them, every stop did the same thing: withdraw the instance from routing,
drain it, send SIGTERM, wait, send SIGKILL. That's right for most programs.
It's wrong for nginx, which finishes its requests on SIGQUIT and drops them
on SIGTERM, and for a queue worker that needs a minute and a command to hand
its jobs back. Teams worked round it with wrapper entrypoints that trapped
SIGTERM and translated it. Now an app says what it wants, and Bun does it.

#### Parsing is the validation

The first question was where a bad value gets refused. A grace of `"0s"`
makes no sense, `"SIGKILL"` defeats the point of a grace, and `"15"` is
SIGTERM on both Linux and macOS but a guess in a config file. We could have
kept the fields as strings and checked them in `validate_app`. Instead
they're types that can't hold a bad value:

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum StopSignal {
    #[default]
    Term,
    Int,
    Quit,
    Hup,
    Usr1,
    Usr2,
    Winch,
}
```

`#[serde(try_from = "String", into = "String")]` tells serde to read the
field as a plain `String` first and then convert it with our own
`TryFrom<String>` implementation. If that returns an error, deserialising the
whole `AppSpec` fails, and the error carries our message. Writing goes the
other way, through `From<StopSignal> for String`. So the TOML, the Raft
entry and the API JSON all hold `"SIGQUIT"`, and the Rust code holds an enum
it can `match` on.

The conversion itself is `FromStr`, the trait behind `str::parse`. It's
Rust's version of Go's `strconv.Atoi` or Python's `int(s)`, except that you
implement it for your own types, and `"SIGINT".parse::<StopSignal>()` picks
yours from the type you ask for:

```rust
impl FromStr for StopSignal {
    type Err = StopSettingError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let upper = value.trim().to_ascii_uppercase();
        let bare = upper.strip_prefix("SIG").unwrap_or(&upper);
        StopSignal::ALL
            .into_iter()
            .find(|signal| &signal.name()[3..] == bare)
            .ok_or_else(|| StopSettingError::UnknownSignal(value.to_string()))
    }
}
```

`TryFrom<String>` then just calls `value.parse()`. Durations work the same
way: `StopDuration` wraps a `Duration` and refuses anything under a second or
over an hour. The payoff shows up in the error. A typo fails `relish lint`
with the file's line and column, and with the list of signals that would
have worked:

```text
failed to parse TOML: TOML parse error at line 3, column 15
  |
3 | stop_signal = "SIGFOO"
  |               ^^^^^^^^
unknown stop signal "SIGFOO": use one of SIGTERM, SIGINT, SIGQUIT, SIGHUP, SIGUSR1, SIGUSR2, SIGWINCH
```

What's left for `validate_app` is how the fields fit together: a
`pre_stop_timeout` with no `pre_stop`, an empty program name, and an `exec`
or `script` app whose pre-stop program isn't an absolute path. That last one
matters because such an app's pre-stop runs on the host, so it has to pass
the node's `allowed_binaries` like the app's own binary does. It joins the
app's host binaries for placement too, so the scheduler won't pick a node
that would refuse it.

#### The signal travels with the instance

The obvious design was a `signal` argument on `Grill::stop`. We didn't take
it. Some callers of `stop` know nothing about apps (a Bun shutdown stops
whatever is running), and threading a signal through every one of them is
churn that buys nothing. Instead, `generate_oci_spec` copies the app's
fields into the instance's spec as a `StopPolicy`:

```rust
pub struct StopPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<StopSignal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grace: Option<Duration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_stop: Option<PreStop>,
}
```

Every runtime already keeps that spec. The process runtime signals the
workload's process group with `entry.spec.stop_signal()`, the process owner
reads the spec it was launched with, runc passes the name to `runc kill`, and
Apple Container gets `container kill --signal`. Why not `container stop
--signal`, which looks made for this? Because it waits for the exit itself
and kills the workload after its own `--time`, 5 s unless told otherwise, so
`stop_grace = "2m"` bought two minutes on Linux and five seconds on a Mac
(#1435). `Grill::stop` only signals, on every runtime, and Bun owns the
grace. `container kill` refuses a workload that's already gone, so Apple's
`stop` checks the state before it calls that a failure. Because the spec is in the
instance record too, a Bun that restarts and adopts its instances still
knows how to stop them. And a deploy retires an old instance with *its own*
policy, not the new spec's. That matters when the new image has dropped the
program the old one's pre-stop runs.

The spec is durable state, so this is a format change: it's the change that
moved `CURRENT` in `src/compatibility.rs` to 55/72 for 0.2.4.

#### Four steps, four bounds

The sequence lives in `stop_runtime_instance`, which every graceful stop
already went through:

```rust
pub async fn stop_runtime_instance<G: Grill>(
    grill: &G,
    id: &InstanceId,
    stop: &InstanceStop,
    confirmation_timeout: std::time::Duration,
) -> Result<(), BunError> {
    if let Some(pre_stop) = &stop.pre_stop {
        run_pre_stop(grill, id, pre_stop).await;
    }
    tokio::time::timeout(confirmation_timeout, grill.stop(id))
        .await
        .map_err(|_| BunError::StopUnconfirmed {
            instance_id: id.clone(),
            reason: "graceful stop request timed out",
        })??;
    if observe_runtime_exit(grill, id, stop.grace).await? {
        return Ok(());
    }
    kill_runtime_instance(grill, id, confirmation_timeout).await
}
```

Notice that `run_pre_stop` returns nothing at all. It isn't allowed to fail
the stop, so its type says it can't: a pre-stop command that exits non-zero,
can't start or runs over its bound gets a line in `bun`'s log, and the
signal goes out regardless. A broken hook must never keep an instance
running.

The bound is a `tokio::time::timeout` around `Grill::exec`. As chapter 2
explained, a timeout cancels by dropping the future, so the exec has to
clean up when it's dropped. The process owner already did: the exec's
socket lives in the caller's future, and the owner retires the command when
it closes. The plain process runtime didn't. It spawned the command with
`tokio::process::Command`, whose child carries on after its handle is
dropped unless you ask otherwise, so `exec` now sets `kill_on_drop(true)`.

A stop can also reach an instance that's already stopped, and then the
hook has nowhere to run. The 0.4.1 Wyse lab saw it on every node an OS
rollout drained: a second or two after the drain's last replica had run its
pre-stop and exited, `bun` logged `pre_stop could not run: ... runtime exec
admission is sealed` for it (#3216). Two paths can stop an instance again. The
orchestrator retries a retirement whose finish failed, because the other
nodes hadn't yet confirmed the service's backend was gone, and each retry
began the whole app stop afresh. And Bun's own shutdown, for the reboot,
stops every instance it still lists. It skips one the runtime reports
stopped, but a runc instance whose retirement has sealed its intent record
refuses that question too, and an unanswered state reads as "maybe
running". Neither was
wrong to ask the runtime again: that confirms the exit and finishes any
cleanup. But the hook had already run once. So `instance_stop`, which builds
the `InstanceStop` for both, leaves out the pre-stop for an instance the
supervisor already records as `Stopped`, and logs that it did.

`InstanceStop::for_policy` turns a policy into the grace and pre-stop for
one stop, with the caller's own grace wherever the app names none. That
keeps the old behaviour exactly: a deploy still gives an old instance its
`drain_timeout`, and any other stop still gives it 10 s.

#### A node shutdown takes the same path

Almost every stop. Bun's own shutdown, when systemd stops the unit or the
OS rollout reboots the node, kept its old loop until 0.3.1: SIGTERM to
everything, a fixed 5 s, then SIGKILL. No pre-stop, and no `stop_grace`.
That was harmless until the rollout. It drains the apps it can move before
it reboots a node, so the ones left for shutdown are exactly the ones with a
managed volume, the databases. Every weekly OS update gave a database five
seconds and no checkpoint (#2118).

Now `shutdown_all` builds each instance's `InstanceStop` the way an
operator stop does and hands the lot to `stop_round`:

```rust
let graceful = futures_util::future::join_all(stops.iter().map(|(id, stop)| async move {
    // One that has already gone needs no pre-stop and no signal.
    match tokio::time::timeout(confirmation_timeout, grill.state(id)).await {
        Ok(Ok(ContainerState::Stopped))
        | Ok(Err(crate::grill::GrillError::NotFound { .. })) => return,
        _ => {}
    }
    if let Err(error) = stop_instance_alone(grill, id, stop, confirmation_timeout).await {
        eprintln!("bun: {id}: shutdown stop not confirmed: {error}");
    }
}));
let left = deadline.saturating_duration_since(Instant::now());
if tokio::time::timeout(left, graceful).await.is_err() {
    eprintln!("bun: shutdown budget spent; killing what still runs");
}
```

`join_all`, which chapter 7 met in the ordinary stop, runs every instance's
four steps side by side, so a database with a two-minute grace doesn't
spend the web server's time as well as its own. Each `async move` block
moves in copies of references, to the runtime (`grill`) and to one
`(id, stop)` pair, not the values themselves. That's fine here, unlike on the
spawned stop wait in chapter 7, because these futures never outlive the
function that borrows them.

What it can't do is wait for ever. systemd gives Bun the unit's
`TimeoutStopSec`, 30 s in every unit we ship, and then kills it. With
`KillMode=process` it kills only Bun, so whatever Bun hadn't stopped keeps
running without anyone watching it. So the whole shutdown shares one budget,
`SHUTDOWN_STOP_BUDGET`, 20 s counted from the moment shutdown starts.
`tokio::time::timeout` drops the joined future when the budget runs out,
which cancels every stop still in its pre-stop or grace, and a short kill
round (`SHUTDOWN_KILL_BOUND`, 2 s) takes whatever is left. Sidecars still go
after their apps, in a second round, with up to 5 s of the budget kept back
for them. 20 s, two kill rounds and a few seconds for Bun's own exit fit in
30, and a test reads every unit file to keep it that way.

That's a real limit, and we chose to state it rather than hide it. An app
that asks for `stop_grace = "2m"` gets its two minutes from `relish stop` and
from a deploy, but at most about 20 s when its node shuts down. Why not raise
`TimeoutStopSec`? Because the unit's timeout is also how long a stuck Bun
holds up a reboot, and a node that takes minutes to reboot makes every OS
rollout slower. Moving the app off the node first is the better answer for
anything that needs longer, and it's what the rollout does for every app it
can move.

#### The image has a say too

Look at the `signal` field above. It started life as a plain `StopSignal`
with SIGTERM as its default, and that turned out to be one default too many.
Images carry a stop signal of their own: a Dockerfile's `STOPSIGNAL` lands
in the image config as `StopSignal`, and the official nginx image sets it to
SIGQUIT, which is nginx's graceful shutdown. Docker and Kubernetes send it
when you don't say otherwise. We sent SIGTERM, which tells nginx to drop
everything at once (#1309).

The fix sounds like one line: use the image's signal when the app doesn't
name one. But with a plain `StopSignal`, "the app doesn't name one" and "the
app asked for SIGTERM" are the same value. An app that sets `stop_signal =
"SIGTERM"` on purpose, because its image's choice is wrong for it, must get
SIGTERM. So the field became `Option<StopSignal>`, and the order is a chain
of `Option`s:

```rust
pub fn signal_with_image(policy: Option<&Self>, image: Option<StopSignal>) -> StopSignal {
    policy
        .and_then(|policy| policy.signal)
        .or(image)
        .unwrap_or_default()
}
```

If you write Go, read `and_then` as "if there's a policy, look inside it",
`or` as "otherwise take this one", and `unwrap_or_default` as "otherwise the
type's `Default`", which is SIGTERM. No sentinel value, and the compiler
made us visit every place that built a policy with a bare signal.

The harder question was where to keep the image's answer. The stop policy
lives in the instance's `OciSpec`, which runc writes to its intent journal
before it does anything else, so a crash at any point leaves a record of
what was asked for. The image is pulled after that, so the intent's spec
can't hold the image's signal, and we can't change it afterwards either:
adoption after a restart compares that spec with the supervisor's, field by
field. Keeping the signal in memory would have been easy, and it would have
been wrong after every Bun upgrade, which keeps containers running and
forgets everything in memory.

So the intent got one more field beside the spec, `image_stop_signal`,
written by `record_image_stop_signal` once the image config is read and
before the container starts, the same way `retain_network` records an
address once it's reserved. `RuntimeIntent::stop_signal` puts the chain
above together, and `runc kill` sends what it returns. An image that asks for
a signal we can't send (systemd images want `SIGRTMIN+3`) still runs; Bun
logs it, and the stop sends SIGTERM. Docker would run that image, so
refusing it would only make Reliaburger the odd one out.

The test that proves it runs nginx under real runc, stops it, and reads
nginx's own log for `signal 3 (SIGQUIT) received`, then does the same with
`stop_signal = "SIGTERM"` and expects signal 15. It's the only way to know
the signal reached PID 1 rather than just our journal.

#### A deadline that knows the app

One deadline didn't move with the hooks. When the leader moves a replica off
a node, the node's placement loop sends its agent a retirement and waits for
the answer, but only for `retire_timeout`, which was sized for the node's
10 s grace. An app with a two-minute `stop_grace` overran it every time. The
loop logged a timeout, kept ownership, asked again on its next pass, and
that second request joined the stop still running. It worked, but it said
"failed" for a stop that was going exactly as planned. That matters more in
0.4.0, because a drain retires everything on a node through this path.

The fix is `retirement_deadline`: the base deadline plus what the app's own
hooks add, its whole `pre_stop_timeout`, whatever its `stop_grace` exceeds
the node's 10 s by, and a stop for each sidecar, since they go one at a time
after their app. The loop already has the spec: an assignment it finished
deploying is recorded as `Applied`, with the serialised `AppSpec` as its
fingerprint.

Writing it met the borrow checker in a way worth showing. The retirements
are a lazy stream, built by mapping over the apps to remove, and a first
draft read each deadline from `applied` inside that `map`. But the loop
below it updates `applied` as each retirement finishes, and a lazy iterator
keeps its borrow alive until it's done:

```text
error[E0502]: cannot borrow `*applied` as mutable because it is also borrowed as immutable
```

In Go this would compile and read the map while you wrote to it. Rust
refuses, so the deadlines are now read first, into a `Vec`, and the stream
owns that. A `Pending` assignment has no spec, so it keeps the base
deadline. That's the honest limit: an app whose deploy never finished, or
whose instances weren't all running when the node restarted, can still
overrun and be asked twice.

### Sidecars

A sidecar is three promises: it shares its app's network, it's up before the
app, and it's still up after the app. Kubernetes shipped the first in 2015
and spent until 1.33 on the other two. We had a head start, because init
containers already had most of the machinery: an auxiliary identity per
instance, built from the app's finished spec, registered with the loop before
the runtime hears of it so retirement can always find it. A sidecar is the
long-running cousin.

#### The config is a list, like `init`

`[[app.api.sidecar]]` is an array of tables, the TOML spelling of a list of
structs, exactly as `[[app.api.init]]` is:

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SidecarSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, EnvValue>,
    // memory and cpu, with the same range parsers as the app's
}
```

`image` is an `Option` for two reasons. A sidecar can run the app's own
image with a different command, which an init container already allowed.
And Pickle's binder pins every image an apply names to a digest through a
list of `&mut Option<String>` slots. With the same type, a sidecar's image
is just one more slot.

Validation refuses what can't work: a name that isn't a DNS label or appears
twice, a sidecar on an `exec` or `script` app (whose network is the node's,
so there's nothing to share) and an encrypted value in a sidecar's own
`env`. Until 0.4.1 it also refused an app that had both sidecars and an
`egress` allowlist. That one was a security call, and we come back to it
under cgroups below.

#### Joining a namespace, without a new field

The portable half is `generate_sidecar_oci_spec`. It builds on the app's
finished spec, as `generate_init_oci_spec` does, and changes one thing an
init doesn't: the network namespace gets a path.

```rust
let mut namespaces = app.linux.namespaces.clone();
let shared = network_namespace_path(parent);
match namespaces.iter_mut().find(|ns| ns.ns_type == "network") {
    Some(network) => network.path = Some(shared),
    None => namespaces.push(OciNamespace {
        ns_type: "network".to_string(),
        path: Some(shared),
    }),
}
```

An OCI namespace entry with a `path` means "join this one" rather than
"make a new one", so runc does the joining for us. The question was how the
runtime learns it's looking at a sidecar. The obvious answer is a new
`OciSpec` field. That spec has fifty struct literals across the runtimes,
half of them in Linux-only files this laptop can't compile, and the runtime
knobs branch (#1122) was editing the same struct at the same time. So the
spec already says it:

```rust
pub fn joined_network(&self) -> Option<&str> {
    self.linux
        .namespaces
        .iter()
        .find(|ns| ns.ns_type == "network")
        .and_then(|ns| ns.path.as_deref())
}
```

Nothing else in Bun sets that path today, so it's unambiguous, and the
runc side shrinks to two conditions. `owned_create` reserves no address
for a spec that joins a network, and `prepare_with_commands` skips the veth
setup and checks the parent's namespace is still there. Cleanup needed no
change at all: with no reservation, there's no network to tear down. To
keep both sides naming the same path, `netns::namespace_path` now calls the
portable `network_namespace_path` instead of formatting its own.

Apple Container and the process runtime can't do this. Each Apple container
is a VM with its own network stack, and the `container` CLI has no way to
put one inside another; a process workload runs in the node's own network.
Rather than pretend, each runtime answers a new trait method:

```rust
fn shares_network_namespaces(&self) -> bool {
    false
}
```

A trait method with a body is a default, which an implementation may
override and otherwise inherits. Rootful runc overrides it, and the mixed
runtime asks its container backend. Admission refuses an app with sidecars
on a node that says no, with the runtime's name in the reason, and the node
reports the answer as `shared_network` in its capability report, which the
scheduler reads. Apple's `create` refuses a joining spec too, in case one
ever gets past both.

#### Two containers, two cgroups

An init container borrows its app's cgroup, because it has exited before the
app starts. A sidecar can't: runc warns about a non-empty cgroup at best,
and `runc delete --force` on the app would kill everything in it, sidecar
included. So a sidecar gets a sibling, `/reliaburger/default/api/0-sidecar-proxy`,
with its own `cpu` and `memory` limits.

That has a consequence. Egress allowlists are keyed by cgroup in the eBPF
programs, so a sidecar in its own cgroup isn't held to its app's allowlist.
A proxy could reach what the app can't. Programming the sidecar's cgroup
too means another set of egress bindings to own and retire, so at first
validation refused the combination with a reason that said why. 0.4.1
lifted it (#1315), once the ownership below existed to build on; "Held to
the app's allowlist" further down tells how.

Namespace isolation has the same shape, and the first version got it wrong.
The connect hook looks up the caller's cgroup in `cgroup_namespace_map`,
and when that misses, its `/reliaburger/<namespace>` ancestor. We wrote
here that the fallback held sidecars to their namespace. It doesn't: that
ancestor is bound only while a delegated job of the namespace runs on the
node. The rest of the time a sidecar's cgroup had no namespace at all, and
a caller with no namespace is a host daemon as far as the hook can tell, so
it went anywhere. The review of the 0.2.4 train caught it (#1426), and a
`make test-linux` case showed a sidecar in `tenant-a` connecting to a
`tenant-b` address nothing had granted.

The fix is the one the egress note above put off, and it's cheap here,
because namespace bindings have no owner to retire: the reconcile rebuilds
both maps from scratch every time. So `reconcile_namespace_firewall` asks
the runtime for each sidecar's cgroup as it does for each instance's, and
files it under the app's `(namespace, app)` key:

```rust
for instance in self.supervisor.list_instances() {
    let key = (instance.namespace.clone(), instance.app_name.clone());
    if sidecars::runs_beside(instance.state) {
        for sidecar in self.sidecars.running_beside(&instance.id) {
            sidecar_ids.push((key.clone(), instance.id.clone(), sidecar));
        }
    }
    pairs.push((key, instance.id.clone(), instance.is_being_created()));
}
```

Everything downstream works off that key, so the sidecar gets its app's
namespace and its app's `allow_from` grants in the same pass, no more and no
less. A sidecar whose cgroup isn't there yet, because it's still being
created or has just been restarted, keeps the sync stale, so the next tick
tries again; and a finished sidecar restart marks it stale too, because its
new cgroup has a new id.

That "no owner to retire" didn't stay true. Later releases made Bun's kernel
policy durable: the eBPF maps are pinned in bpffs, so they outlive the Bun
that wrote them, and every instance's namespace identity has an owner in
`egress-owners.checkpoint`, written before the kernel entry is. A restarted
Bun reads that checkpoint, lists `cgroup_namespace_map` and `firewall_map`,
and refuses to start if the kernel holds a source entry no owner accounts
for. It can't just delete one, because a cgroup the map doesn't know is a
cgroup the hook lets go anywhere: deleting the wrong entry opens a hole,
and refusing keeps it shut.

The sidecar's entry had no owner. The reconcile wrote it straight from the
runtime's answer, and the checkpoint only recorded each instance's own
cgroup. Nothing noticed until a soak of the 0.4.0 train killed Bun with
`SIGKILL` on a node running an app with a sidecar (#2693). Every start after
that failed with

```
Error: cannot restore workload ownership: kernel source entries have no original ownership
```

and systemd restarted it 120 times in five minutes. The node's map held 13
entries and the checkpoint 11 owners. One extra was
`default/soak-kitchen/2-sidecar-helper`. The other was
`/reliaburger/default`, the namespace's own cgroup, which a job's delegated
runtime binds while it runs; that one has its own journal,
`batch-namespaces.json`, and adoption already counted it. A graceful restart
and `relish upgrade` hit the same wall, because neither touches the pinned
maps: shutdown stops the workloads and leaves the policy, and an upgrade
`execv`s the new binary over the same data directory.

So the owner answers for its sidecars now. `EgressBinding` grew a field:

```rust
pub sidecar_cgroups: BTreeSet<u64>,
```

A `BTreeSet` rather than a `HashSet` because it serialises in order, so the
same owners always write the same bytes. The rule for what goes in it is one
small function:

```rust
pub(super) fn sidecar_cgroups_to_record(
    recorded: &BTreeSet<u64>,
    live: &BTreeSet<u64>,
    published: &std::collections::HashSet<u64>,
) -> BTreeSet<u64> {
    recorded
        .iter()
        .copied()
        .filter(|cgroup| published.contains(cgroup))
        .chain(live.iter().copied())
        .collect()
}
```

Every live sidecar cgroup, plus every one recorded before whose entry the
kernel may still hold. `reconcile_namespace_firewall` hands the live ones to
`record_sidecar_sources`, which checkpoints the owner whenever that set
changes and binds a sidecar's cgroup only once the checkpoint that names it
has landed. A write still in flight at the turn's deadline leaves the
sidecar unbound and the sync stale, and the next tick looks again, the same
way an instance's start waits for its own owner (#1263). A sidecar that
restarts gets a new cgroup, so for one sync the record holds both: the new
one is written, the reconcile deletes the old one's entry, and the next sync
drops it from the record. Whenever Bun dies, the record is a superset of
what the kernel holds.

Adoption counts the sidecars through `owned_sources`, and the check itself
moved into `account_kernel_sources` so a portable test can drive it with
node 3's numbers. Retirement goes the other way: `clear_egress` deletes the
kernel state of the instance's cgroup and each of its sidecars', skipping
any a co-tenant still owns, then records the owner `Retired` with an empty
sidecar set. Retirement kills the sidecars before it clears the policy, so
none runs unbound.

The checkpoint's format changed, so its schema went from 2 to 3 and
`CURRENT.state` in `src/compatibility.rs` from 78 to 79. A node with a
schema 2 checkpoint refuses it; before 1.0 there's no migration, and the
node starts from a fresh cluster.

Three portable tests in `src/bun/egress_owners.rs` cover the accounting:
`a_sidecars_kernel_source_is_accounted_for_by_its_instances_owner` builds
node 3's owner, sidecar and namespace root, and shows the same map refused
when the sidecar isn't recorded; `a_relaunched_sidecars_old_cgroup_stays_recorded_until_its_entry_is_gone`
walks a restart; and a checkpoint round trip refuses a sidecar cgroup on an
owner with no namespace. `a_restarted_bun_adopts_an_instance_whose_sidecar_has_kernel_entries`,
in `tests/ebpf.rs`, does it for real under `make test-linux`: it deploys an
app with a sidecar, waits for the sidecar's entry, checks the checkpoint
names it, aborts the agent with the maps still loaded, adopts with a fresh
one, retires the app and checks the entry is gone.

The same soak turned up a cost hiding in that loop. Notice what
`reconcile_namespace_firewall` does for an instance: if the instance's egress
owner is recorded, it takes the cgroup id from there and moves on. A sidecar
has no owner of its own, so the loop asked the runtime every time, and on
runc that question is `runc state`, run through the journalled command
supervisor, which fsyncs `mutations/commands` before it runs anything. The
sync runs every few seconds, and more often while anything changes. So
every running sidecar cost a journal write and an fsync per sync, on a
loop with a 500 ms turn budget (#2727). On the soak's three nodes it hit
the full firewall-sync limit 320 times in an hour and a half:

```
sesame: source identity for sidecar default__soak-kitchen-1__sidecar-helper did not arrive within the turn; the next tick retries
bun: agent loop turn took 500 ms in follow_up (consumer_sync/journal): ... firewall sync 491 ms
```

It never failed a run, because each turn stayed inside its budget, just. But
it spent almost all of it, and the fsyncs were what a slower turn queued
behind.

A sidecar's cgroup doesn't change while it runs. It changes when the
sidecar does: a restart, alone or with its app, creates a new container in
a new cgroup. So the loop remembers it. `SidecarRun`, the agent's record of
one sidecar, gained a field:

```rust
cgroup: Option<u64>,
```

and the sync goes through one method:

```rust
pub(super) async fn sidecar_cgroup(
    &mut self,
    sidecar: &InstanceId,
) -> Result<Option<u64>, crate::grill::GrillError> {
    if let Some(cgroup) = self.sidecars.cgroup_of(sidecar) {
        return Ok(Some(cgroup));
    }
    let cgroup = self.supervisor.grill().workload_cgroup(sidecar).await?;
    if let Some(cgroup) = cgroup {
        self.sidecars.remember_cgroup(sidecar, cgroup);
    }
    Ok(cgroup)
}
```

The first sync after a sidecar starts asks runc once; every later one reads
the field. `None` isn't remembered, because it means the runtime has no
cgroup yet, and the next sync should ask again.

The hard part of any cache is forgetting at the right moment, and here the
wrong moment matters. A stale id would bind the dead cgroup and leave the
new one with no namespace entry, and a cgroup the connect hook doesn't know
goes anywhere. So every place that changes a sidecar's runtime clears the
field: `mark_exited` when the state sweep sees it exit, `begin_relaunch` and
`finish_relaunch` around a restart alone, `started_with` when its app
restarts with it, `cancel_relaunches` when its app stops or crashes, and
`park` when the node gate refuses it. A new registration starts with
nothing, and so does a restarted Bun, which reads each adopted sidecar's
cgroup once on its first sync. `remember_cgroup` also refuses to store
anything for a sidecar that's down, restarting or parked, so an answer can't
outlive the runtime it described. The await in `sidecar_cgroup` holds
`&mut self`, so nothing else on the loop can change the sidecar while runc
answers. That's the borrow checker doing the locking for us: no other code
can touch `self.sidecars` until the method returns.

Nothing in the ownership from #2693 changes. The live set handed to
`record_sidecar_sources` is the same set of ids it was before, just read
from memory. A restarted sidecar's old cgroup leaves the live set when it
exits, stays in the record until its entry is deleted, and the new one is
recorded before its entry is written.

The tests count runtime calls. `MockGrill` now counts its
`workload_cgroup` reads per instance, and five portable tests in
`src/bun/agent/tests/sidecars.rs` drive `sidecar_cgroup` on a deployed app:
three syncs read a running sidecar's cgroup once; a sidecar with no cgroup
yet is asked again; a sidecar restarted alone, and one restarted with its
app, each get their new cgroup read exactly once more; and an adopted
sidecar is read once after a Bun restart. A unit test on `Sidecars` walks
every lifecycle change and checks each one forgets. Under `make test-linux`,
`a_running_sidecars_cgroup_is_read_once_and_again_after_it_restarts` in
`tests/ebpf.rs` runs the real sync on every tick: after the sidecar's entry
lands, four seconds of ticks read nothing. Then the sidecar crashes and
comes back in a new cgroup at the same path, and the test waits for the new
id to replace the old one in `cgroup_namespace_map` and in the checkpoint,
and checks the next ticks read nothing again. Before the fix it counted one
read per tick.

The requests, meanwhile, are simple arithmetic in `app_requests`, the one
function placement, quotas and a node's own admission all call:

```rust
let cpu = spec
    .sidecar
    .iter()
    .map(|sidecar| request(sidecar.cpu.as_ref()))
    .fold(request(spec.cpu.as_ref()), u64::saturating_add);
```

`fold` starts from the app's request and combines each sidecar's into it.
The combining function is `u64::saturating_add`, named rather than written
as a closure: in Rust a method is also a plain function whose first
argument is the receiver, so `u64::saturating_add(a, b)` is `a.saturating_add(b)`
and the name can be passed wherever a two-argument function fits. Three
places used to compute the request inline from the app alone; they all call
this now.

#### Held to the app's allowlist

The refusal from the start of this section waited on the ownership #2693
built. Once an instance's egress owner records its sidecars' cgroups, an
allowlist on those cgroups is just more of what the owner already answers
for (#1315).

The hard requirement is the one the app's own allowlist meets: no moment in
which the sidecar runs unbound. The connect hook lets a cgroup without an
`egress_enforced` flag go anywhere, so an allowlist written a tick after
the sidecar starts is a tick in which a compromised proxy can reach
anything. The app avoids that by making its cgroup directory itself before
runc creates the container. A directory's inode number is the id
`bpf_get_current_cgroup_id()` reports, and runc joins a `cgroupsPath` that
already exists without replacing it, so the maps are programmed for the id
before any process has it.

A sidecar gets the same treatment, one step later. `launch_sidecars`, the
one function the deploy, an app restart and a sidecar's own restart all
use, now asks the loop to prepare each sidecar before it creates it:

```rust
if let Some(ops) = network
    && let Some(cgroup_path) = launch.spec.linux.host_cgroup_path()
{
    super::deploy_ops::retry_while_still_running(|| {
        ops.prepare_sidecar_network(&launch.id, &cgroup_path)
    })
    .await
    .map_err(|error| SidecarLaunchFailure { /* ... */ })?;
}
```

`if let ... && let ...` chains two patterns in one condition, a Rust 2024
feature: the body runs only if both match. `network` is an
`Option<&DeployOps>`, the handle a deploy worker already uses to send the
loop a request and wait for the reply. The worker passes its own; a restart
task gets one built from the loop's sender. It's `None` wherever the kernel
holds no policy, which also means a unit test that drives the agent without
running its loop never waits on a reply that can't come.

On the loop, `prepare_sidecar_network` makes the directory, reads its id,
adds it to the owner's `sidecar_cgroups` and checkpoints the owner, then
writes the namespace entry and grants and programs the allowlist. It's the
same order the app's start uses, so a Bun that dies at any point leaves no
kernel entry the checkpoint doesn't name. A checkpoint write still in
flight answers `StillRunning`, and `retry_while_still_running` asks again,
exactly as an app's start does (#1263). Two small idioms do the checking:

```rust
let cgroup = crate::sesame::egress::cgroup_id_of_path(cgroup_path)
    .filter(|cgroup| *cgroup != owner.cgroup_id)
    .ok_or_else(|| BunError::DeployFailed { /* ... */ })?;
// ...
if owner.sidecar_cgroups.insert(cgroup) {
    // checkpoint the owner
}
```

`Option::filter` keeps a `Some` only if the closure agrees, so a sidecar
directory that somehow resolved to the app's own cgroup counts as a
failure. `BTreeSet::insert` returns whether the value was new, so a retry
after `StillRunning` finds it recorded and doesn't write again.

Under `make test-linux`,
`a_sidecar_restarted_alone_is_held_to_the_allowlist_in_its_new_cgroup` in
`tests/ebpf.rs` removes a sidecar's cgroup, as runc does when the sidecar
dies, and checks the restart binds the allowlist to the new one. Its first
version waited for the new cgroup to appear and then counted the runtime's
`create` calls. That order is the bug: the directory is the first thing the
restart makes, and the checkpoint and the kernel writes come between it and
the create. On a loaded CI runner the test once read the calls in that gap
and failed with "the sidecar was never restarted" (#3135). It now waits for
the restart's `create`, which comes last, and so finds the allowlist
already bound when it looks. A test that waits for a sign of progress has to
wait for the last step it checks, not the first.

The rest was making every place that handles an owner's cgroup see the
sidecars'. `EgressBinding` grew one method, `answers_for(cgroup)`, for
"this cgroup is mine or one of my sidecars'", and `egress_cgroups` lists
every cgroup an owned allowlist binds. `reprogram_cgroup_egress` rebuilds a
cgroup's maps from every owner that answers for it; `clear_egress`
retires the sidecars' allowlists with the app's; the one-second live check,
the periodic sweep and adoption expect them, repair them, and fence the app
if one goes missing; and a re-resolved DNS name rewrites them all.

One gap needed new state. The firewall sync reads a sidecar's cgroup from
the runtime only while it should be running beside a started instance, and
`sidecar_cgroups_to_record` drops a recorded cgroup that is neither live
nor published. A sidecar restarting alone, or starting beside an instance
that hasn't started yet, is neither of those to the sync, so the next sync
would have deleted the entries just written for it and dropped it from the
record. `SidecarRun` gained `prestarted: Option<u64>`, the cgroup Bun made
for the latest launch, and the sync binds it from there until the runtime
names it. Every change that clears the remembered `cgroup` clears this one
too, except the end of a restart: that's exactly when the sync hasn't read
the new cgroup yet.

The review of this work found the hole that matters most, and it was in
the window the next part opens up. The firewall sync asked about a
sidecar only while its instance was `Running` or close to it, and a
retirement's `cancel_relaunches` forgot the sidecar's cgroup. So the moment
an app began to stop, or crashed, its sidecars dropped out of the live set:
one sync deleted their namespace entries, the next dropped them from the
record, and the departure code deleted their allowlists. The sidecars were
still running, and with the network kept for them (next part) they could
now reach anything for the rest of their stop. Binding by the parent's
state was the mistake: a sidecar's policy has to follow the sidecar.

Now `SidecarRun` carries `exited`, set only when there's evidence the
runtime is gone: a sweep saw it exit, its restart failed or was cancelled,
or the gate refused it. `cancel_relaunches` cancels restarts and leaves the
remembered cgroup alone. `sidecars_to_bind` asks about every sidecar not
known to have exited, beside an instance in any state but those before
its sidecars exist (`binds_sidecars`), so a stopping, stopped or failed
instance's sidecars keep their entries and allowlists until each one has
exited or retirement forgets it after confirming its exit.
`a_stopping_or_failed_instances_sidecars_stay_bound` drives that on the
mock runtime, and the eBPF test now checks the allowlist while the app is
stopping and its sidecar ignores its signal.

The second review found two corners the first fix missed. An instance that
restarts as a whole goes back to `Pending` while it waits its turn, and its
old sidecars run until the restart's Clear step kills them, which can wait
on other restarts or fail and retry. So `binds_sidecars` now excludes only
the states in which sidecars are being started; a fresh `Pending` instance
has none registered, and a dead one just answers `NotFound`. And a
sidecar's restart that its instance cancelled after it had started the new
process killed it again with `let _ =`, throwing the answer away, then
marked the sidecar exited. Now an unconfirmed kill comes back as
`RelaunchFailure::KillUnconfirmed`, and `finish_unconfirmed_relaunch` keeps
the sidecar bound, with the cgroup Bun made for it, until retirement
confirms its exit. Finally, as defence in depth, neither the departure code
nor the sweep deletes a cgroup's egress state while `populated_cgroup` finds
its directory still holding a process: a future slip in the bookkeeping
then denies more, rather than letting a live sidecar go anywhere.

The third review (#3089) tightened that backstop in four ways. It read
`cgroup.procs`, which lists only the cgroup's own processes, so a process in
a child cgroup didn't count; `cgroup.events` has a `populated` line that
covers every cgroup below, for the same one read. It kept the allowlist but
not the namespace identity: a dropped cgroup still holding a process lost
its namespace entry, and the connect hook lets a source with no known
namespace through. It rewrote the egress checkpoint on every sync while
such a cgroup stayed populated, because the extended record always differed
from the one it was computed from. And it stat'ed every candidate directory
once per stale cgroup, inside the eBPF lock. The fix pulls the decision out
into a pure function:

```rust
pub(super) fn plan_sidecar_record(
    recorded: &BTreeSet<u64>,
    live: &BTreeSet<u64>,
    published: &std::collections::HashSet<u64>,
    mut populated: impl FnMut(u64) -> bool,
) -> SidecarRecordPlan {
```

It returns the new record, whether it `changed`, the `held` cgroups (recorded,
not live by the bookkeeping, but still holding a process) and the `departed`
ones. Held cgroups are bound under their app's namespace like live ones, so
their entries stay published and the record stays as it was: no checkpoint.
The `populated` argument is a closure, `FnMut` because it fills a cache: the
sync builds the map from cgroup id to directory, `cgroup_directories`, the
first time a leftover needs looking at and never again that sync. The sweep
builds it once too, and decides what to keep before it takes the eBPF lock.
In the tests the closure is a plain `|cgroup| cgroup == 7`, and one test
passes a closure that panics, to prove live cgroups are never looked at.

The same review caught the unconfirmed-kill fix overreaching. A cancelled
restart whose launch failed before it created anything kills an identity the
runtime has never heard of, and runc answers `NotFound`. That's not an
unconfirmed kill, it's proof there's nothing to kill, so the cancel path now
calls `kill_unless_forgotten`, which takes `NotFound` as done, and the
sidecar counts as exited.

Two smaller fixes came with it. `prepare_sidecar_network` binds nothing
where the runtime doesn't start the sidecar in the cgroup its spec names,
such as rootless runc, and refuses the launch if there's an allowlist it
can't hold the sidecar to. And whether there is one is decided from the
instance's own launch spec or its owner, not the app's current spec, which
a rollout may already have changed. The decision is a pure function,
`sidecar_binding`, with a table of cases in its test.

When a cgroup does leave the record, `record_sidecar_sources` rewrites its
allowlist from the owners that still answer for it, which is none, so it's
deleted. A crash between the two leaves an allowlist nobody owns. That's
the safe direction: it denies more, not less, and the sweep scrubs egress
state no owner expects.

Tests: `an_allowlist_binds_the_sidecars_cgroups_as_well_as_the_instances` in
`src/bun/egress_owners.rs` checks the set the live check and the sweep
expect; `a_prestarted_cgroup_is_bound_until_the_runtime_names_it` walks a
sidecar's lifecycle; and `sidecars_and_an_egress_allowlist_validate_together`
replaced the test of the refusal. Under `make test-linux`,
`a_sidecar_is_held_to_its_apps_egress_allowlist` in `tests/ebpf.rs` deploys
an app with an allowlist and a sidecar on the mock runtime with the real
eBPF programs loaded. The agent has made the sidecar's cgroup and enforced
it by the time the deploy ends; a process in it reaches the listed address
and is refused the other; and the stop lifts the allowlist.

#### Up first, down last

The order lives in portable agent code. A fresh launch runs create, the init
containers, then `drive_sidecars`, then the app's start. `drive_sidecars`
registers every sidecar identity with the loop before it creates the first,
so a launch that dies half-way leaves nothing retirement can't find, and it
fails the instance with the sidecar's reason if one won't start. The rolling
replacement path makes the same call in the same place.

Stopping went into `stop_runtime_instance`, which every graceful stop already
used. `InstanceStop` grew the instance's sidecars, and once the instance's
exit is confirmed, each sidecar gets its signal and grace in turn. The first
draft called `stop_runtime_instance` for each sidecar, and rustc refused:

```text
error[E0733]: recursion in an async fn requires boxing
```

An `async fn` compiles to a state machine: a struct that holds every local
the function keeps across an `.await`. If the function awaits itself, that
struct contains itself, and has no finite size. Go and Python don't care,
because their coroutines live on the heap. Rust wants you to say so, with
`Box::pin`. Here the honest fix was smaller. A sidecar has no sidecars, so
the four steps moved into `stop_instance_alone`, which both the instance and
each sidecar use, and the recursion disappeared.

The graceful sidecar stop is best effort. The guarantee comes from
retirement, which kills every registered sidecar and confirms its exit
before it forgets an instance, as it does for init containers. Even a stop
that failed half-way can't leave a sidecar behind.

"Still up after the app" had a hole on runc until 0.4.1 (#1315). The
network namespace, its veth pair and its address belong to the app's
instance: the app's create makes them, and the sidecars join by path. The
runtime tears them down when it completes the app's retirement, and on runc
that happens the moment anything reads the app's state after its process
has gone, which is exactly what `stop_instance_alone` does to confirm the
exit. So by the time a sidecar got its signal, its `eth0` was gone, and a
log shipper's last flush to a remote store had nowhere to go.

The fix splits the runtime's cleanup in two. Everything about the dead
process still happens at once: runc deletes the container, the rootfs is
unmounted, the decrypted spec goes. The network waits while a sidecar
still runs in it:

```rust
if !self.rootless && self.hold_network_for_sidecars(id).await? {
    return Ok(());
}
```

`sidecars_still_running` looks in runc's state directory for a container
named after the instance's sidecars. `runc run`, which we run in the
foreground, deletes a container's state when its process exits, but a
launcher killed uncleanly can leave state behind, so an entry counts only if
its `state.json` names a live process with the start time runc recorded.
Even a live one holds the network for at most `SIDECAR_NETWORK_HOLD_LIMIT`,
two hours and ten minutes, longer than any sidecar's pre-stop and grace: a
sidecar that outlives that is an orphan nobody will stop. The first version
started that clock once per instance, which the third review of the pull
request caught: sidecars stop in turn, so two with an hour's pre-stop and an
hour's grace each would have had the second lose its interface halfway
through its stop. `network_hold` is a pure function of the last hold, how
many sidecars run now and the time, and it starts the clock again whenever
the count has dropped since the last look, so each sidecar gets the whole
limit from when the one before it exited. The clocks live in memory, so a
Bun restart starts them again; startup recovery then retires the sidecars
anyway, so nothing waits on a clock that restarted. Returning early leaves the instance's
intent sealed and retiring, the same state a network reference still held
by discovery leaves it in, and the next state read, kill or release
finishes the job.

That puts a duty on the agent: once the sidecars are gone, ask for the app
again. Four places stop sidecars, and each now does. `stop_runtime_instance`
calls `release_parent_network` after `stop_sidecars`; a restart's Cleanup
step kills the app again after `kill_sidecars`, before the Create step
needs its identity; `retire_sidecars` does it inside the same deadline; and
a node shutdown, which stops apps and sidecars in two rounds, releases each
app's network after the second. The kill is idempotent: on an instance
whose retirement has finished it answers at once, and one the runtime has
forgotten answers `NotFound`, which `kill_unless_forgotten` takes as done.

Returning `Ok(())` from a deferred cleanup was too quiet, the review said:
a new caller that stopped sidecars and didn't ask again would leak the
network without a sign. So the deferral is now something the runtime
reports. `Grill::holds_network_for_sidecars` answers whether an instance's
network is still held, and retirement checks it before it forgets an
instance: if it's held, it asks for the instance once more, and if that
doesn't release it, the retirement answers `StillRunning` and tries again
on a later turn. `retirement_waits_while_the_runtime_holds_an_instances_network`
drives it with the mock runtime. The rootless runtime never defers: it has
no named namespace to keep, and it can't run sidecars anyway.

The ordering tests are in `src/bun/agent/tests/sidecars.rs`: a stop, a
crash and restart, and a node shutdown each ask for the app again after the
last sidecar, and the restart does it before it creates the app again.
`runc_sidecar_keeps_its_apps_network_until_it_exits` in `src/grill/runc.rs`
proves it on real runc under `make test-linux`: it kills the app, reads
`/proc/net/dev` inside the sidecar and finds `eth0`, then kills the sidecar,
asks for the app, and checks the namespace and the host's veth are gone.

Until 0.4.1 every sidecar stopped the same way: SIGTERM, then the grace
its app's caller gave, with no pre-stop hook. A log shipper that wants
SIGINT and twenty seconds to flush couldn't say so (#1315). Now a sidecar
takes the four stop fields an app does, `stop_signal`, `stop_grace`,
`pre_stop` and `pre_stop_timeout`, and never its app's. `StopPolicy` already
turned an app's four fields into a policy, so its body moved into a private
`from_fields`, and `from_app` and the new `from_sidecar` each pass their own
four in. The sidecar's runtime spec carries the policy in `stop`, which is
where runc reads the signal from, so the signal needed nothing else.

The grace and the hook needed `InstanceStop` to change shape. It held the
sidecars as a list of ids and one `sidecar_grace` for all of them; now
each sidecar comes with a stop of its own:

```rust
pub struct InstanceStop {
    pub grace: std::time::Duration,
    pub pre_stop: Option<crate::grill::stop::PreStop>,
    pub sidecars: Vec<(InstanceId, InstanceStop)>,
}
```

A struct that contains itself sounds like the recursion rustc refused a
few paragraphs up, but this one compiles. A `Vec` keeps its elements on the
heap and is itself three words, a pointer, a length and a capacity, so
`InstanceStop` has a fixed size however deep the nesting goes. The async
recursion was different: the state machine would have held the next state
machine inline, with nothing in between. The same `Box`-or-`Vec`
indirection is how you write a linked list or a tree in Rust. In practice
the nesting is one level, since a sidecar has no sidecars.

`Sidecars::stops_of` builds the list from each sidecar's registered
definition, giving `default_grace` to one that names no grace, so a stop,
a deploy's retirement of an old instance and a node shutdown all stop each
sidecar its own way. `app_stop_allowance`, which tells the placement loop
how long a retirement may take, adds each sidecar's own pre-stop bound and
its grace when that's longer than the node's. Validation checks a sidecar's
fields as it does an app's, naming the field `sidecar.logs.pre_stop_timeout`
so the error says which sidecar, and the spec reader hides the words of a
sidecar's `pre_stop`, as it does an app's, because a command line can carry
a token.

`a_sidecar_stops_with_its_own_pre_stop_and_grace` in
`src/bun/agent/tests/sidecars.rs` gives the app a 1 s grace and its sidecar
a 3 s grace and a pre-stop, makes both ignore their signals, and stops the
app on a paused clock: the sidecar's hook runs before its signal, and the
whole stop takes the app's second plus the sidecar's three, not the 10 s
the caller offered.

#### Two crash policies

Kubernetes restarts a crashed sidecar alone, and so do we. The health tick's
state sweep already read each running instance's state off the loop; it now
reads each sidecar too, under its instance's incarnation so a stale answer
can't hit a successor. An exited sidecar becomes due, and the tick starts it
again in a follow-up task: kill what's left of it, create, start. The first
restart is immediate, then the backoff doubles:

```rust
pub(super) fn sidecar_backoff(restarts: u32) -> Duration {
    if restarts == 0 {
        return Duration::ZERO;
    }
    let seconds = 1u64.checked_shl(restarts - 1).unwrap_or(u64::MAX);
    Duration::from_secs(seconds).min(SIDECAR_MAX_BACKOFF)
}
```

`1 << n` in C is undefined once `n` reaches the width of the type. Rust's
plain `<<` panics in a debug build and wraps in a release one, and
`checked_shl` returns `None` instead, which turns into "a very long time"
and then the one-minute cap.

The first version never counted back down. A sidecar that crashed seven
times over a few days waited a full minute after every crash from then on,
as if it were in a crash loop. A kubelet forgets a container's back-off
once it has run for ten minutes, and the registry now does the same: each
restart alone records when it succeeded, and a crash at least
`SIDECAR_STABLE_RUN` later starts the count from zero, so it's restarted at
once again.

Restarting it from *what* turned out to matter too (#1434). The first
version rebuilt a crashed sidecar from the app's current spec, the one
`deployed_specs` holds. That's right until a rollout begins: the deploy
worker stores the new spec as it starts, while the old instances still run.
An old instance's proxy that crashed then came back with the new proxy
image, next to the old app. A sidecar the new spec added was created but
never registered, so nothing would ever retire it. And one the new spec
dropped was never relaunched and stayed due on every tick. The fix is to
remember what each instance was launched with. `RegisterSidecars` now
carries the `SidecarSpec`s, not just their names, and every registered
sidecar keeps its own:

```rust
struct SidecarRun {
    id: InstanceId,
    spec: SidecarSpec,
    restarts: u32,
    restarted_at: Option<Instant>,
    due: Option<Instant>,
    relaunching: Option<CancellationToken>,
}
```

A restart alone, and a whole-instance restart's Start step, build their
launches from those and the instance's own stored OCI spec, never from the
app's current one. An adopted instance registers the sidecars of the app
spec in its own record, for the same reason.

An app that crashes is different. On runc the network namespace belongs to
the app's launch. The restart's Clear step tears it down with the app and
the Create step makes a new one, so a sidecar left running would sit in a
namespace nobody else is in. So an app's crash restarts the whole instance:
Clear kills the app, then its sidecars, and Start creates and starts the
sidecars before it starts the app. The same ordering as a fresh launch,
just from the restart steps.

Two races needed fencing. A sidecar restart in flight could create a sidecar
after the app's Clear step killed them all, so an instance with one in
flight waits a tick before its own restart begins, and every stop cancels
it with a `CancellationToken` the task checks between steps. Retirement
answers `StillRunning` until the task has ended, which is how every
retirement step already says "ask me again".

#### What a Bun restart does

A restarted Bun adopts the instances it has records for and retires every
other launch. At first sidecars had no records, so they were retired with
the rest, and adoption registered each adopted instance's sidecars as due
for the next tick to start. That was a second or so without a proxy or a
log shipper on every Bun restart and every self-upgrade. An outside tester
upgrading a cluster would see every sidecar restart and wonder why the app
didn't ([#1315](https://github.com/reliaburger/reliaburger/issues/1315)).

So now each sidecar gets a record of its own. It's the same
`InstanceRecord` an instance gets, with the sidecar's pid, its process
start time, its log files and the spec it was launched from, but it goes in
a `sidecars/` directory beside the instances' records. Why not the same
directory? Startup checks every record there as a replica of an app
(`web-0`, or a canary's `web-g3-0`) and refuses to start at all on one
that isn't, because a record it can't account for is a record it can't
safely ignore. `default__web-0__sidecar-proxy` isn't a replica. The
subdirectory has no `.json` name, so `load_records` already skips it.

The record is written when its instance's own record lands, in
`persist_instance_record` and `persist_rolling_instance`, because the
sidecars started just before the instance did. A sidecar restarted on its
own writes its record again, since its process changed. Retirement removes
them. The writes are best effort, from a task, and that's a deliberate
asymmetry with an instance's record. An instance with no record can't be
told apart from a launch that never finished, so its write holds up the
deploy. A sidecar with no record, or a stale one, gets what every sidecar
got before: it's retired and started again. Nothing worse can happen,
because adoption never trusts a record without asking the runtime.

Startup does the asking in two places. `reconcile_runtime_launches`, which
retires every launch nobody recorded, now also takes the sidecar records,
and keeps a sidecar's launch only if its record names the spec the runtime
launched and its instance has a record that survived the same checks. Then,
after an instance is adopted, `adopt_sidecars` hands each kept sidecar's
record to `Grill::adopt`, which on runc checks the launcher's pid, start
time and log files, exactly as it does for an instance. Adopted sidecars
run on, and the rest are retired and due:

```rust
pub(super) fn register_adopted(
    &mut self,
    parent: &InstanceId,
    specs: &[SidecarSpec],
    adopted: &HashSet<InstanceId>,
    now: Instant,
) -> Result<Vec<InstanceId>, BunError> {
    self.register_with(parent, specs, |id| (!adopted.contains(id)).then_some(now))
}
```

`register_with` used to take a single `due: Option<Instant>` for every
sidecar. It now takes `due_of: impl Fn(&InstanceId) -> Option<Instant>`, a
closure it calls once per sidecar. `impl Fn` in argument position means
"any type that can be called like this", and the compiler generates a copy
of `register_with` for each closure passed in, so there's no allocation and
no dynamic dispatch, unlike a function pointer in C or a callback in Go.
`bool::then_some(now)` is `Some(now)` when the bool is true and `None` when
it isn't.

That version had a gap review found (#2336): every sidecar came back with
`restarts: 0`, and one that was waiting out a backoff when Bun stopped was
refused by the runtime (its process was gone), retired, and made due at
once. So a crash-looping sidecar showed `RESTARTS 0` after every Bun
restart and skipped its backoff, though the manual says the count is how
often it restarted on its own.

The fix keeps both in the sidecar's record. `InstanceRecord` gained one
field, which only a sidecar's record fills in:

```rust
#[serde(default, skip_serializing_if = "Option::is_none")]
pub sidecar_restarts: Option<SidecarRestarts>,

pub struct SidecarRestarts {
    pub count: u32,
    pub restarted_at_unix_ms: Option<u64>,
    pub due_at_unix_ms: Option<u64>,
}
```

`#[serde(default)]` makes a record without the field, an older Bun's,
read as `None`. The other direction works because `InstanceRecord` doesn't
say `#[serde(deny_unknown_fields)]`: serde ignores a field it doesn't know,
so an older Bun reads a newer record and skips the count. With both
directions readable, the record format needs no `state` bump in
`src/compatibility.rs`.

The times are wall-clock milliseconds, not `Instant`s. A Rust `Instant` is
a reading of the monotonic clock, which only means something inside the
process that took it; there's no way to serialise one, by design. So the
record converts each one through "now" on both clocks, `to_unix_ms` on the
way out and `from_unix_ms` on the way in. A wall clock can step, so a
backoff read back is clamped to at most a minute from now.

Three writes keep the record current. The full record, written when a
sidecar starts or restarts, carries the count. A crash the state sweep sees
calls `record_sidecar_restarts`, which rewrites only that field
(`update_sidecar_restarts` reads the record, changes it and writes it
back) with the time the backoff ends. A restart that fails does the same
with its longer backoff. All three are best effort, like the records
themselves: a lost write only means the next Bun starts the backoff over.

They mustn't land out of order, though. Each write carries the loop's
state at the moment it was queued, and the first version gave each its own
task. Coverage CI, an instrumented build on a busy runner, then caught a
record that never showed its restart: the crash's write had read the
record, the restart's whole record had landed, and the crash's write put
its older count back over it. The fix is one writer.
`SidecarRecordWriter` holds the sending half of a `tokio::sync::mpsc`
channel, and a single task drains the other half, one write at a time, so
the order on disk is the order the loop queued. The loop never waits on a
record, so the channel is unbounded; a sidecar's backoff bounds how fast
it fills.

The sender sits in a `std::sync::OnceLock`, which runs its initialiser
once, on first use, through a shared reference. That matters because
`record_sidecars` takes `&self`, and spawning the writer needs a running
Tokio runtime, which the agent's constructor can't count on. When the
agent is dropped, so is the sender; the writer's `recv()` then returns
what's still queued and finally `None`, and the task ends after the last
write has landed. Tests use a `Flush` write that answers through a
`oneshot` once everything queued before it is on disk, so they wait for
exactly that rather than polling.

At startup, `register_adopted` takes what the records kept:

```rust
pub(super) fn register_adopted(
    &mut self,
    parent: &InstanceId,
    specs: &[SidecarSpec],
    adopted: &HashSet<InstanceId>,
    restored: &HashMap<InstanceId, SidecarRestarts>,
    now: Instant,
    wall_now: SystemTime,
) -> Result<Vec<InstanceId>, BunError>
```

Every sidecar gets its count back. One the runtime adopted runs on. One it
retired whose record says it was in backoff waits out the rest. One it
retired with no backoff pending was running when the last Bun stopped, so
it crashed while Bun was down: `register_adopted` calls `mark_exited` on
it, as the state sweep would have, and it waits the backoff its count
earns. With no record at all the count is 0 and that backoff is nothing,
which is what happened before.

`now` and `wall_now` are parameters rather than read inside, so the unit
test can say "this sidecar's backoff ends twenty seconds from now" exactly,
with no sleeping.

Last, `finish_sidecar_adoption` kills every kept sidecar that nobody
adopted (its instance's own adoption failed, say), so no sidecar runs
beside nothing, and removes every sidecar record but the adopted ones'.

Review caught two ways this stopped Bun starting at all, and the mock
runtime hid both. First, a sidecar that died while Bun was down is refused
by the runtime and retired, and retirement makes runc forget it: the
launch's intent journal goes, and from then on runc answers `NotFound` for
that identity. It was still "kept", though, so `finish_sidecar_adoption`
killed it a second time, the `NotFound` came back as an error, and startup
failed. `MockGrill::forget_retired` remembered nothing, so every kill
succeeded. Now the mock can forget for real, `adopt_sidecars` returns what
it retired as well as what it adopted, and the sweep skips both. The same
`NotFound` met the sidecar's restart a moment later, since a restart begins
by killing what's left of the last launch. `kill_unless_forgotten` treats
it as nothing to kill, because a runtime with no intent for an identity
has no launch under it. That one was older than #1315: before sidecars had
records, every Bun restart retired them this way, and their restart then
failed the same way.

Second, an error or a timeout from the runtime while adopting a sidecar
went up through `??` and refused startup, exactly as it does for an
instance. That's the right call for an instance, whose record is the only
proof of what runs. It's the wrong one for a sidecar, whose record is an
optimisation. So a sidecar the runtime can't vouch for either way is killed
and retired like one it refused, and starts again.

One change was in the runtime. Runc's adoption of an instance ends by
finding its network: the address it reserved and the veth it plugged in.
A sidecar has neither, because it lives in its instance's namespace, so
adoption looked up a reservation that didn't exist and failed. Now a spec
that joins another's namespace stops before that step: its instance's
adoption restores the network they share.

#### Seeing them

For a while the only trace of a sidecar in `relish` was a Restart event.
Now each instance's status carries a `sidecars` list, built from the same
registry the restarts use: a sidecar with a restart in flight is
`restarting`, one waiting out its backoff is `backoff`, one beside an
instance that isn't running is `stopped`, and the rest are `running`, each
with its restart count.

The first version mapped the instance's state to a `bool`, "has it
started", and said `stopped` whenever it hadn't. But sidecars start before
their app, so during a slow app start (a big image to pull, a long init)
`relish apps` listed running sidecars as `stopped` (#2336). A `bool` had
too few values for the three answers there are, so it became an enum:

```rust
pub(super) enum SidecarPhase {
    Starting,
    Beside,
    Stopped,
}
```

`SidecarPhase::of` matches every `ContainerState` by name, with no `_`
arm, so a state added later won't compile until someone decides what its
sidecars say. Preparing, Initialising and Starting give the new
`SidecarState::Starting`, shown as `starting`. A sidecar the node gate
refused (#2335) is checked first: it stays `stopped`, with its reason, in
every phase, and its record keeps the count the refused restart raised. `relish apps NAME` prints them under their
instance, and `-o json` carries the list as it is. The list is skipped when
it's empty, so an app without sidecars answers as it did before.

`SidecarState` is an enum, not a string, so a new state can't be added
without every `match` on it being updated. Its `Display` uses
`Formatter::pad` rather than `write_str`. The difference shows in a table:
`format!("{:<10}", state)` asks for a width, and only `pad` honours it.
With `write_str` the state column came out one word wide and everything
after it shifted left, which the snapshot test caught on its first run.

`relish apps NAME` answers when you already know which app to look at.
0.4.1 put sidecars where you look first (#1315). Each node's share of the
cluster summary counts, per app, the sidecars beside its instances whose
process is up: running, or down (in backoff, restarting, or refused). One
beside an instance that's stopped follows its instance and isn't counted,
and one still starting with its instance is neither. That counting moved
out of the API handler into `count_app_instances`, a plain function over a
`Vec<InstanceStatus>`, so a unit test can hand it statuses without standing
up a node. The two new fields on `AppInstances` and `InstancesSection` are
`#[serde(default)]`: a summary from a node that doesn't send them reads as
zero, not as an error.

`relish status` prints them on its `instances` line, `12 of 12 running; 12
sidecars running`, and a sidecar that's down flags the line, pointing at
`relish apps --instances`, which lists each sidecar under its instance. At
first that was a note, not a problem, on the grounds that the app still
answers. The maintainer overruled it once sidecars had health checks: a
proxy that's down means the app's traffic fails, and a log shipper that's
down means its logs are lost, so a cluster with one isn't `HEALTHY`. The
line is now `Mark::Problem`, and the verdict `DEGRADED`. That made `wtf`
owe an explanation for every sidecar the line counts, so a pure function,
`sidecar_trouble`, sorts each one: a crash loop, merely down (`not-ready`,
or restarting short of the threshold, the new `sidecar-down` warning), or
fine. Its match names every `SidecarState`, so a state added later won't
compile until someone decides whether `wtf` names it. Expect the verdict to
be noisier for it: one sidecar crash, waiting out even its first backoff,
reads `DEGRADED` until the sidecar is back. That's the point of the
decision; `sidecar-crash-loop` remains the signal that it keeps happening. `wtf`'s replica check already warned about a
refused sidecar; it now also warns `sidecar-crash-loop` about one in backoff
or restarting after `SIDECAR_CRASH_LOOP_RESTARTS` (three) restarts, naming
it, its node and its count. The constant sits in `findings.rs` with the
other thresholds, so `relish agent explain sidecar-crash-loop` reports the
number the check compares against.

#### A health check of their own

The last part of #1315 was a sidecar's own health check. A proxy that's
running but not answering is worse than one that's down: the app starts
behind it, takes traffic, and fails every request it forwards. Kubernetes
gives a native sidecar a startup probe that holds the next container back,
and a liveness probe that restarts it alone. We wanted the same two
behaviours, with nothing new to learn: a sidecar's `health` is an app's
`[health]` table, the same `HealthSpec` type, parsed and validated by the
same code.

```toml
[[app.api.sidecar]]
name = "proxy"
image = "envoyproxy/envoy:v1.31.0"

[app.api.sidecar.health]
path = "/ready"
port = 9901
restart_after = 30
```

One rule differs. An app's check falls back on the app's `port`; a sidecar
has no port of its own, and falling back on the app's would probe the app
and pass whenever the app is up. So `validate_sidecar_health` refuses an
`http`, `https` or `tcp` check with no `port`, then hands the rest to
`validate_health`, the app's function. That function takes a `refuse`
closure that builds the error, so the sidecar's version only has to
prefix every field with `sidecar.NAME.`. Resolving it into a
`HealthCheckConfig` reuses the app's private `resolve`, with the check's own
port instead of the app's:

```rust
pub fn for_sidecar(health: &HealthSpec) -> Option<Self> {
    Self::resolve(health, health.port)
}
```

**Holding the app's start.** Sidecars start in `launch_sidecars`, one after
another, before the app. Each `SidecarLaunch` now carries its resolved check,
and after starting a checked sidecar the loop calls `wait_sidecar_ready`
before it moves on. It's the deploy gate's loop (`wait_instance_healthy`)
in miniature: wait out `initial_delay`, probe, count passes in a row until
`threshold_healthy`, sleep at most half a second between network probes,
and give up at `startup_timeout`. The probe goes to the instance's address,
because the sidecar is in the instance's network namespace; an exec probe
runs in the sidecar's own container, since `ProbeTarget.instance` is the
sidecar's identity.

The wait can last minutes, and `launch_sidecars` has three callers that
each know about cancellation in their own way: the deploy worker has an
operation that may be cancelled, a restart step has its `RestartGate`, and
a sidecar restarting alone has a `CancellationToken`. Rather than make them
agree on a type, the function takes the question itself:

```rust
is_cancelled: &(dyn Fn() -> bool + Send + Sync),
```

`dyn Fn() -> bool` is a *trait object*: any closure that takes nothing and
returns a `bool`, behind a reference, called through a vtable the way a C
function pointer with a context argument would be. Each caller writes its
own one-liner, such as `&|| gate.is_cancelled()`. The `Send + Sync` bounds
are there because the future that holds this reference runs on tokio's
worker threads: a reference to something `Sync` can be sent between
threads, and the compiler checks that each closure's captures are.

The first version asked the question only between probes. The fourth
review found the waits it missed: an `initial_delay` of up to a day, an exec
probe queueing for a slot, the pause before the next exec probe. Meanwhile
a stop or a drain of that instance cancelled its restart and waited for the
step to settle, failing with `StopUnconfirmed` every turn until the wait
next looked. A closure can't wake anyone, so `unless_cancelled` races each
of those futures against a loop that asks it every 50 ms:

```rust
tokio::select! {
    done = work => Some(done),
    () = cancelled => None,
}
```

`select!` polls both and drops the loser. Dropping a sleep cancels it, and
dropping an exec probe closes its socket, which tells the runtime's owner
to kill the command. A `CancellationToken` would wake the wait at once, but
the deploy worker's cancellation isn't one, and 50 ms is far inside any
confirmation timeout. The same review caught a second cost: on a deploy,
each checked sidecar waited its own `startup_timeout`, 300 s by default,
before the deploy's `health_timeout` even began, so a 30 s timeout meant
for a fast rollback could hold an instance for minutes. The deploy worker
now passes its health wait as a deadline, `cap`, which every sidecar of the
instance shares.

A sidecar that never passes fails the launch exactly as one that can't
start does, and that path already kills the sidecars it started. One path
didn't: a sidecar restarting alone whose launch failed was marked exited,
which was harmless when "failed" meant the runtime never ran it. A sidecar
that failed its check is certainly running, so `relaunch` now kills what
the launch started before it reports the failure, and an unconfirmed kill
comes back as `KillUnconfirmed`, which keeps the sidecar bound to its app's
policies.

**Restarting it alone.** Once the app runs, the agent probes each checked
sidecar at its interval. The state is a small struct beside the sidecar's
registry entry, `SidecarHealth`, with the app's `HealthCounters` inside and
a `ContainerState` that's only ever `Running` or `Unhealthy`. That lets it
call the app's `evaluate_result` and `restart_due` unchanged: the rules for
`threshold_unhealthy`, `threshold_healthy` and `restart_after` exist once.
What a sidecar doesn't have is traffic, so "not ready" only shows, as
`not-ready` in its status, and counts as down on `relish status`'s line.

A restart is the crash path's. Once the sidecar has been not ready for
`restart_after`, the loop records a `restart.sidecar_unhealthy` decision
and stops it in a follow-up task, confirming its exit. The first version
sent SIGKILL straight away, as `kill_unless_forgotten` does; the fourth
review pointed out that a log shipper then loses its final flush. Now
`health_restart_stop` builds the stop from the sidecar's own: its signal
(which travels in its runtime spec), its grace capped at
`HEALTH_RESTART_MAX_GRACE` (30 s), and no `pre_stop`, because a sidecar
failing its check may hang in that command for its whole bound. When the kill comes
back confirmed, `mark_exited` makes it due after its backoff, exactly as if
a sweep had seen it crash, and the restart alone, its backoff and its count
all follow. Reusing that path is also why the kill must be confirmed first:
`mark_exited` takes the sidecar out of the firewall sync's live set, and a
sidecar still running outside its app's allowlist is the hole the reviews
of this work kept finding.

Probes and kills run off the loop and report back as `FollowUp`s, so a
result can arrive after the sidecar it's about has exited and come back.
`SidecarHealth` carries an `epoch`, moved on by every start and every exit,
and each probe and kill carries the epoch it began in; a result from an
earlier runtime changes nothing. It's the same trick as an instance's
`created_at` check in `complete_probe`, made explicit.

### Runtime knobs

([#1122](https://github.com/reliaburger/reliaburger/issues/1122)) Runtime
knobs are the escape hatch with the sharpest edges. A capability, a sysctl or
a device reaches past the container in a way a stop signal never could, so
the work here is mostly about saying no, clearly, in the right place.

#### Two keys, in two places

Host paths already had the shape we wanted. A volume `source` needs the
token's `host-exec` permission at apply, and the node's own
`[storage] allowed_host_paths` when the instance is admitted. Neither key
opens the door alone: a cluster admin can't push a host path onto a node
that never agreed to it, and a node that allows a path doesn't hand it to
any deployer who asks. Runtime knobs reuse both halves.

The token half is two lines of defence in `apply.rs`. A knob counts in
`AppSpec::needs_host_access`, so the existing workload check demands
`host-exec` for it, and a CI guard script insists every app goes through
that check. But its refusal says only that the token lacks `host-exec`,
which isn't enough to act on. So a few lines just before it ask the same
question for each app with a knob, and refuse with a message that names the
knob and the gate:

```text
app.files: runtime.capabilities CAP_SYS_ADMIN refused by the token gate: a runtime knob needs the host-exec permission, and this token's permission doesn't grant it
```

The node half is `WorkloadSupervisor::admit_runtime_knobs`, which `admit_app`
calls beside `admit_host_paths`, and which a rolling replacement calls before
it prepares anything, because a replacement never goes through `admit_app`.
It refuses in one of two ways: the runtime can't apply knobs at all, or the
allowlist doesn't list one. The check itself is a walk over the three kinds
that keeps every knob the allowlist doesn't name:

```rust
pub fn check(&self, knobs: &RuntimeKnobs) -> Result<(), KnobRefusal> {
    let use_of = |kind, value: String| KnobUse { kind, value };
    let capabilities = knobs
        .capabilities
        .iter()
        .filter(|capability| !self.capabilities.contains(capability))
        .map(|capability| use_of(KnobKind::Capability, capability.to_string()));
    // ... the same for sysctls (by pattern) and devices (by path)
    let refused: Vec<KnobUse> = capabilities.chain(sysctls).chain(devices).collect();
    if refused.is_empty() {
        Ok(())
    } else {
        Err(KnobRefusal::NotAllowed { knobs: refused })
    }
}
```

The first version returned at the first knob it didn't like. That was
shorter, but an app with three missing knobs took three deploys to find
them all (#1316). Iterators are lazy in Rust: `filter` and `map` only
describe the work, and nothing runs until `collect` pulls the values
through, so building three of them and `chain`ing them costs one pass.
`collect` works out what to build from the type we ask for, here
`Vec<KnobUse>`. The refusal carries the whole list, and its `Display`
gives each knob its own clause, because each kind is fixed under its own
node key. A runtime that can't apply knobs at all names every one too.

`KnobKind` is a three-variant enum, not a `&str` like `"capabilities"`.
The refusal's message needs both the app-side field name and the node-side
key (`allowed_capabilities`), and two `match`es on the enum keep those in
step. A typo in a string would compile.

#### Placement asks the same question

The exec secret provider showed the pattern: a node advertises what it can
do, and `node_can_run` asks before placing. Here the node advertises its
whole allowlist as `NodeCapabilities::runtime_knobs`, and placement calls the
same `admits` the node will:

```rust
&& node
    .capabilities
    .runtime_knobs
    .admits(&requirements.runtime_knobs)
```

So an app that needs `/dev/fuse` lands on the two nodes that list it, and
stays unplaced with a reason if none do, instead of bouncing between nodes
that refuse it. One detail matters: a node advertises its allowlist only if
its runtime applies knobs (`Grill::applies_runtime_knobs`, true only for
rootful runc). A Mac on Apple Container with a generous `[runtime]` section
advertises nothing, so the scheduler never sends it an app it would have to
refuse.

#### Asking again at restart

A gate that's checked once can be walked around. When a container exits,
Bun doesn't deploy it again: it restarts it from the `OciSpec` it stored
when the deploy passed, so the gates a deploy goes through never run. That
was fine until someone narrowed a node's `node.toml` and restarted Bun. The
containers it adopted carried on, and the next time one crashed, it came
back with the knob the node had just stopped allowing (#1316). Host paths
had the same hole, so we closed both together.

The restart already runs in steps: kill what's left, create, start, publish.
Create is the one that matters, and it runs in a task off the agent loop,
because a runtime call can take seconds. The knob check is cheap and reads
the supervisor's allowlist, which lives on the loop, so the loop takes the
verdict when it hands Create to its task. The host-path check resolves
symlinks, and a source on NFS can take seconds to answer, so the task does
that one itself with a copy of the policy. Both travel in `CreateInput`:

```rust
/// The node gate's verdict on the stored spec's runtime knobs, taken
/// on the loop from this node's allowlist as it is now (#1316).
knobs: Result<(), crate::grill::knobs::KnobRefusal>,
/// The node's host-path policy, to approve the stored spec's host
/// paths again off the loop: resolving them can block (#797, #1316).
host_paths: crate::bun::host_paths::HostPathPolicy,
```

A field of type `Result<(), E>` looks odd if you know `Result` only as a
return type. It's an ordinary enum, so a struct can hold one: here it's a
verdict that was reached in one place and is acted on in another. The task
asks before it calls the runtime:

```rust
async fn admit(&self, bound: Duration) -> Option<StepResult> {
    if let Err(refusal) = &self.knobs {
        return Some(StepResult::Refused(refusal.to_string()));
    }
    match recheck_host_paths(&self.host_paths, &self.oci_spec, bound).await {
        Ok(()) => None,
        Err(HostPathDenial::Refused(refusal)) => Some(StepResult::Refused(restart_refusal(
            "restart", &refusal,
        ))),
        Err(HostPathDenial::Unanswered(reason)) => {
            Some(StepResult::Failed(BunError::DeployFailed {
                app_name: self.app_name.clone(),
                reason,
            }))
        }
    }
}
```

`None` means admitted. A first draft returned `Result<(), StepResult>`, and
clippy's `result_large_err` lint refused it: a `StepResult` can carry launch
evidence, and every `Result` is as big as its larger variant, so an `Ok(())`
would still have been moved around at that size. `Option` says what we
mean anyway: there's either a result that ends the step or nothing. `if let
Err(refusal) = &self.knobs` borrows the verdict rather than moving it out of
`self`, which we only borrowed (`&self`): Rust won't let us move a field
out of a value we don't own. Both checks read the stored spec, not the app's config,
because the spec is what the runtime will create.

The first version got that half right. The knob check read the stored
spec's knobs, but the host-path check asked about the app's *current* spec,
the one in `deployed_specs` (#2335). Mid-rollout that's the new version,
while the instance restarting is old and mounts the old version's paths, so
the check judged the wrong mounts. With no deployed spec at all, as after a
Bun restart that adopted the instance from its record, it quietly checked
nothing. The stored spec can't be read back for host paths, though: a bind
mount of `/srv/import` looks the same as the node's own bind of an inline
config file or the identity directory. So the spec builder now records them
as it goes, as it already did for managed volumes:

```rust
/// The host paths among [`Self::mounts`]: every volume and config-file
/// `source` the app named, as the node's host-path policy approved
/// them, recorded when the spec is built. ...
#[serde(default, skip_serializing_if = "Vec::is_empty")]
pub host_path_sources: Vec<PathBuf>,
```

The sidecar and init specs copy the app's list along with its mounts, and
the adoption record stores the spec, so every restart, whoever's spec it
is, asks about exactly what it will mount. A record written before the
field existed reads back with an empty list, because of
`#[serde(default)]`, so an instance adopted after an in-place upgrade from
0.3.2 isn't re-checked until it's next deployed. Before 1.0 we don't migrate
records, and refusing to adopt them would have restarted every workload on
the upgrade.

Resolving those paths can hang. `canonicalize` on a source whose NFS server
has gone quiet doesn't return, and the Create step holds its restart's lane
while it waits, so every stop of that instance failed `StopUnconfirmed`
until the server answered. `recheck_host_paths` wraps the check in
`tokio::time::timeout`, bounded by `[runtime] stop_confirmation_timeout_secs`,
the bound the same step's kill already uses. Timing out isn't a refusal:
the path may answer next time, so it's an ordinary failed attempt that
spends the restart budget and is retried, as `BunError::HostPathUnanswered`.

The blocking thread can't be cancelled. A `canonicalize` stuck on a dead NFS
server never returns, so the first version left one more stuck thread
behind each retry, about one a minute for a crashing sidecar, without limit.
The policy now keeps the set of sources a check is resolving, shared by
every copy of it, and a check refuses to start while one of its sources is
in the set:

```rust
struct ResolvingClaim {
    resolving: Arc<Mutex<HashSet<PathBuf>>>,
    sources: Vec<PathBuf>,
}

impl Drop for ResolvingClaim {
    fn drop(&mut self) {
        let mut resolving = self
            .resolving
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for source in &self.sources {
            resolving.remove(source);
        }
    }
}
```

The claim moves into the `spawn_blocking` closure, so it's dropped when the
thread is done, however long that takes, and the sources are free again.
That's the "drop guard" pattern: `Drop` runs when a value goes out of
scope, on every path, including a panic, so cleanup can't be forgotten. It's
a `std::sync::Mutex`, not tokio's, because the drop runs on a blocking thread
outside the runtime and no `.await` ever happens while it's held. `lock`
returns an error if a thread panicked while holding the lock ("poisoned");
`PoisonError::into_inner` takes the set anyway, because a half-edited set of
paths is still a set of paths. A retry that finds its source claimed gets
`HostPathRefusal::StillResolving`, which the restart treats as no answer, not
as a refusal.

A refusal comes back as a new `StepResult::Refused(String)`, and the loop
records it the way it records a binary that's gone: the instance is
`Failed` with the reason, and the restart budget isn't spent. Retrying
would fail the same way each time and only bury the reason. The reason says
where and why, once: `restart refused: a host path it mounts isn't allowed
on this node any more, though the deploy was: host path "/srv/import" isn't
under any of ...`. It doesn't claim `allowed_host_paths` changed, because a
symlink in a listed prefix that now points elsewhere is refused the same
way. We didn't make it stop a running container the moment Bun
starts with a narrower list. Killing work because of a config edit is a
bigger decision than refusing to start it again, and an operator who wants
that can redeploy.

Sidecars were the other way round the gate. A sidecar that crashes on its
own is created again from a spec carrying its app's mounts, and that relaunch
never asked anyone. Now it runs the same `recheck_host_paths` first. A
refused sidecar is parked: `SidecarRun::refused` holds the reason, the
sidecar is never due again, and sweeps stop reading it. Its app keeps
running, still holding the mount the gate refused, until the app's own next
restart, which the same check refuses. The first version stopped the app
here, on the grounds that its own restart would be refused anyway. The
maintainer chose the rule above instead: a node never kills a running
instance over a policy change. So the refusal has to be visible where an
operator looks. `relish apps` lists the sidecar as `refused`, with the
reason; `SidecarStatus` carries it as an optional `refused` field beside the
`stopped` state, which an older `relish` ignores rather than failing on an
enum variant it doesn't know. The event log has it, and `relish wtf` warns
`sidecar-refused` for an app that runs without one. A restart of the whole
instance clears it, because that restart asks the gate again.

A refusal that comes back after the instance cancelled the sidecar's restart
(the app crashed meanwhile and restarts with its sidecars) is ignored: it's
about a launch that's gone, and the app's own restart asks the gate anyway.

`WorkloadSupervisor::check_runtime_knobs` is the deploy's own check with the
`AppSpec` taken out: it takes an `Option<&RuntimeKnobs>`, so the deploy
passes `spec.runtime.as_ref()` and the restart passes the stored spec's
knobs. `as_ref` turns a `&Option<T>` into an `Option<&T>`, which borrows
what's inside instead of moving it out.

#### Parsing is the validation, again

Some values must never reach any node, whatever its `node.toml` says.
`kernel.panic` is a sysctl, but it isn't namespaced: writing it from one
container changes the whole machine. So, as with stop hooks, the fields parse
into types that can't hold a bad value. `SysctlName` accepts only the
families the kernel keeps per namespace, the same list Docker, runc and
Kubernetes use:

```rust
fn namespaced_sysctl(name: &str) -> bool {
    name.starts_with("net.")
        || name.starts_with("fs.mqueue.")
        || name.starts_with("kernel.shm")
        || name.starts_with("kernel.msg")
        || name == "kernel.sem"
}
```

The node's list uses `SysctlPattern`, which goes through the same check, so
an operator who writes `allowed_sysctls = ["kernel.*"]` gets a startup error
saying why, not a node that quietly allows `kernel.panic`. A pattern may end
in `.*` only after `net.` or `fs.mqueue.`, where everything underneath is
namespaced.

`Capability` was the more interesting type. There are exactly 41 Linux
capabilities, so it holds a `&'static str` pointing into a table of them.
`'static` is a lifetime: it says the borrowed string lives for the whole
program, which a string literal does. That makes `Capability` `Copy`, as
cheap to pass around as an integer, and unable to hold a name the kernel
doesn't know. But serde's derive balked at it. A derived
`Deserialize<'de>` may borrow from its input, whose lifetime is `'de`, and a
`&'static str` field made it demand that the input live forever. No config
file does. So we wrote the impl by hand, reading an owned `String` and
looking it up:

```rust
impl<'de> Deserialize<'de> for Capability {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}
```

Six lines, and the borrow question goes away: the `String` is dropped once
`parse` has found the table entry.

#### What about CAP_SYS_ADMIN?

We had to decide what to do with the capabilities that amount to root
inside the container: `CAP_SYS_ADMIN`, `CAP_SYS_PTRACE` and
`CAP_SYS_BOOT`. Refusing them outright was tempting. But a FUSE filesystem needs
`CAP_SYS_ADMIN`, and "use a different orchestrator" is exactly the Swarm
answer this issue exists to avoid. So we allow them, on three conditions.
There's no wildcard anywhere: `ALL` is a parse error on both sides, so no
node allows `CAP_SYS_ADMIN` by accident. The node must name each one. And
Bun prints a warning at startup for every escape-hatch capability its
`[runtime]` lists, so it shows up in the node's log rather than hiding in a
config file. It helps that a rootful container runs in its own user
namespace (chapter 1): `CAP_SYS_ADMIN` there acts on the container's own
mounts and namespaces, not the host's. It's still the capability behind most
container escapes, which is why it needs naming.

#### The OCI half, and a namespace that isn't ours

The knobs travel to the runtime in the instance's `OciSpec`, like the stop
policy, and only rootful runc acts on them. The process runtime and Apple
Container refuse a spec that carries them with a `LaunchProblem`, rather than
running the app without the capability it asked for. A missing capability
fails in confusing ways much later; a refusal fails now.

runc's part is deliberately thin. Everything that can be tested on a laptop
lives in one portable function, `grill::knobs::apply_to_spec`:

```rust
pub fn apply_to_spec<F>(
    spec: &mut OciSpec,
    knobs: &RuntimeKnobs,
    lookup: F,
) -> Result<(), DeviceLookupError>
where
    F: Fn(&Path) -> Result<HostDevice, DeviceLookupError>,
```

The `where F: Fn(...)` clause says `lookup` can be any function or closure
that takes a path and returns a device, the way a Go function might take a
`func(string) (Device, error)`. runc reads the real devices first, with
`host_devices`, and passes a closure that looks them up there. (The first
version passed `host_device` itself, which called the blocking
`std::fs::metadata` from the async `create`; reading them up front with
`tokio::fs` keeps the `stat` off the runtime's worker threads, and keeps
`apply_to_spec` synchronous and easy to test.) The tests pass a closure over a table, so they can describe a
block device with major 8 on a Mac that has no such thing. Because the
compiler generates a copy of `apply_to_spec` for each `F` it's called with,
there's no indirect call, as with the `Grill` generics in chapter 1.

The function joins the added capabilities to the set the user namespace
already granted (runc's code calls it after `userns::apply`), writes the
sysctls into `linux.sysctl`, and gives each device both a node in
`linux.devices` and an allow rule in `linux.resources.devices`. Without the
rule, the device cgroup would deny the device the container can see.

Then the surprise. runc writes `linux.sysctl` from inside the container, as
container root. For `kernel.shmmax` that works: the IPC namespace is the
container's own. For `net.core.somaxconn` it doesn't. Bun creates each
container's network namespace before runc starts, so the namespace belongs
to the node's user namespace, and container root has no say over it. (That's
why chapter 1's networking code already writes two sysctls itself, to let
container users bind low ports.) So `take_network_sysctls` lifts the `net.*`
entries out of the spec, and runc's prepare step writes them with
`ip netns exec`, like those two:

```rust
let network_sysctls = super::knobs::take_network_sysctls(&mut spec);
netns::write_sysctls_with_commands(commands, instance, &network_sysctls)
    .await
    .map_err(|e| failed(e.to_string()))?;
```

We fixed the sysctls and didn't follow the thought to its end. If container
root can't write the namespace's sysctls, it can't configure the namespace
either. The kernel checks `CAP_NET_ADMIN`, `CAP_NET_RAW` and the other
network capabilities against the user namespace that owns the network
namespace, which is the node's. So the manual's own example, a VPN client
with `CAP_NET_ADMIN` and `/dev/net/tun`, passed both gates, started, and then
got "operation not permitted" from `TUNSETIFF`, `ip route` and every raw
socket. The review of the 0.2.4 train spotted it from the code (#1427), and
nothing had caught it because no test ran runc with a knob.

So the first thing we wrote was one.
`runc_net_admin_knob_changes_the_containers_network` started Alpine with
`capabilities = ["NET_ADMIN"]` and ran `ip link set dev lo mtu 1400` inside
it. It failed with exit code 2 and `ip: ioctl 0x8922 failed: Operation not
permitted` (0x8922 is `SIOCSIFMTU`), exactly as predicted.

There were two ways out. One was to make it work: create the network
namespace *inside* the container's user namespace, so container root owns
it. But Bun wires up the veth pair and the address before runc runs, and
adoption, rootless networking and the eBPF bindings all assume that order.
Moving that setup into a runc hook is a redesign of chapter 3's networking
for a feature with no user yet. The other was to say no, clearly, at parse
time, the way `kernel.panic` is refused: a value no node could make work
shouldn't be one a node can allow. We chose that.

```rust
pub const NETWORK_CAPABILITIES: [&str; 4] = [
    "CAP_NET_ADMIN",
    "CAP_NET_BIND_SERVICE",
    "CAP_NET_BROADCAST",
    "CAP_NET_RAW",
];
```

`Capability::from_str` checks this table before the list of known ones,
and the error explains the namespace and points at `sysctls`, which do
work. `CAP_NET_BIND_SERVICE` goes too, though it's harmless: every port is
already bindable, thanks to the node's `ip_unprivileged_port_start=0`. The
runc test turned into its mirror image,
`runc_a_container_cannot_use_a_network_capability_or_make_device_nodes`.
It can't ask for `CAP_NET_ADMIN` any more, and forcing it into the spec
doesn't work either: the runtime's intent is stored and read back through
the same parser, which refuses it, so the refusal goes deeper than we'd
planned. Instead, the test runs `ip link` through `nsenter` from the host
into the container's user and network namespaces. Joining a user namespace
grants every capability in it, `CAP_NET_ADMIN` included, and the kernel
still says no. If a future kernel or a redesign changes that, the
test fails and tells us the refusal can go.

The same reasoning took `m` out of device permissions. A device cgroup rule
with `m` lets a process `mknod` that device, but the kernel only lets a
process holding `CAP_MKNOD` in the *initial* user namespace make a device
node at all. No container has that, so `m` granted nothing, and it was the
default. Permissions are now `r`, `w` or `rw` (the default), `m` is a parse
error, and the same runc test checks `mknod` fails inside the container.

#### Every other capability gets the same question

Fixing the network capabilities left an awkward thought. If the kernel
checks `CAP_NET_ADMIN` against whoever owns the network namespace, what does
it check `CAP_SYS_TIME` against? The clock isn't in any namespace the
container owns. Neither is the module loader, the kernel log or the
realtime scheduler. The manual now said "anything checked against the host
itself fails", and the parser still accepted every one of them, so an app
could pass both gates and fail at run time: #1427 all over again. That was
#1474.

The kernel has two ways to check a capability. `ns_capable(ns, cap)` asks
whether the caller holds `cap` in user namespace `ns`, or in one of its
ancestors. Most checks pass the namespace that owns the object: the
process's for `kill` and `ptrace`, the mount namespace's for `mount`, the
IPC namespace's for shared memory. Those work in a container, because the
container's user namespace owns all of them. The other way is plain
`capable(cap)`, which is `ns_capable(&init_user_ns, cap)`: the host's own
namespace, which no container is in. Reading kernel source told us which
capability went where, mostly. It didn't tell us which ones have *both*
kinds of check, or whether a distribution patched one. So we asked the
kernel instead.

The trick is the one #1427's test used. A process that joins a user
namespace from outside, as `nsenter --user` does, gets every capability in
it, which is the most any knob could ever grant. So
`tests/fixtures/capability_probe.py` (Python with `ctypes`, because it has
to make a dozen raw system calls and the Linux test hosts all have Python)
runs the operation each capability guards and prints one line: `allowed:`
or `denied:`. `runc_capability_knobs_work_only_where_the_container_owns_the_check`
starts an Alpine container and runs every probe twice:

- For the capabilities we expected to be refused, once as root on the host,
  where the operation has to work (otherwise the probe is wrong, not the
  container), and once through `nsenter` in the container's user, pid, IPC,
  UTS and network namespaces, where it has to fail.
- For the ones we expected to work, once through `nsenter` and once through
  `nsenter` with the capability cleared from the effective set first
  (`--drop`, which calls `capset`), to show the probe really needs it.

Here's part of what it printed in the Lima VM (Ubuntu, Linux 6.8):

```text
CAP_SYS_TIME: host root allowed: set the clock; container, every capability denied: EPERM
CAP_SYS_NICE: host root allowed: lowered its nice value below zero; container, every capability denied: EACCES
CAP_IPC_LOCK: host root allowed: locked 1 MiB beyond a 64 KiB RLIMIT_MEMLOCK; container, every capability denied: ENOMEM: locked memory is limited to RLIMIT_MEMLOCK
CAP_SYS_MODULE: host root allowed: passed init_module's capability check (ENOEXEC); container, every capability denied: EPERM
CAP_AUDIT_WRITE: host root allowed: audit answered AUDIT_GET; container, every capability denied: ECONNREFUSED
CAP_BLOCK_SUSPEND: host root allowed: EPOLLWAKEUP kept; container, every capability denied: the kernel dropped EPOLLWAKEUP
CAP_SYS_ADMIN: container allowed: set the hostname; container without it denied: EPERM
CAP_SYS_PTRACE: container allowed: attached to another user's process; container without it denied: EPERM
```

All 21 probed host capabilities came out the way the issue guessed, and a
few it didn't name joined them. Some probes stop short on purpose. Loading a
real module or rebooting the test host would prove the point rather too
well, so `init_module` gets an empty buffer: `ENOEXEC` means the capability
check passed and the ELF parser said no, while `EPERM` means it never got
that far. `CAP_BLOCK_SUSPEND` doesn't fail at all: the kernel quietly drops
the `EPOLLWAKEUP` flag, so the probe reads it back from
`/proc/self/fdinfo`. And the audit system refuses every user namespace but
the host's with `ECONNREFUSED` before it looks at a capability.

Two results needed thought. `CAP_SYS_NICE` isn't entirely dead in a
container: it lets container root lower the priority of processes that
belong to the container's other users, and change their CPU affinity. But nobody adds `SYS_NICE`
for that. They add it for a negative nice value or realtime scheduling, and
both are checked against the host. `CAP_DAC_READ_SEARCH` is the other
way round: reading past file permissions works in the container, but every
container already has `CAP_DAC_OVERRIDE`, which covers it, and the one call
that's only `CAP_DAC_READ_SEARCH`'s, `open_by_handle_at`, is checked against
the host. Adding either changes nothing an app would notice, so both are
refused. `CAP_MAC_OVERRIDE` has no probe: only Smack checks it (against the
host), and the test hosts run AppArmor. We refuse it on the source alone and
say so in the test.

The result is a second table beside `NETWORK_CAPABILITIES`, this time of
pairs:

```rust
pub const HOST_CAPABILITIES: [(&str, &str); 22] = [
    ("CAP_AUDIT_CONTROL", "controlling the audit system"),
    // ...
    ("CAP_SYS_TIME", "setting the clock"),
    ("CAP_SYS_TTY_CONFIG", "configuring terminals"),
    ("CAP_WAKE_ALARM", "alarms that wake the system"),
];
```

`[(&str, &str); 22]` is a fixed-size array of 22 tuples, each a name and
what the kernel checks it for. `from_str` looks the canonical name up with
`.find(|(host, _)| *host == canonical)`. The closure's parameter is a
pattern, like a `match` arm: it takes the pair apart, binds the name to
`host` and throws the description away with `_`. The error is a struct-like
enum variant, `KnobError::HostCapability { capability, guards }`, whose
message reads:

```text
CAP_SYS_TIME can't be granted: the kernel checks it against the node's own user namespace, not the container's, for setting the clock, so the container would still get "operation not permitted"
```

That leaves 15 capabilities a container can be given: Docker's defaults
plus `CAP_CHECKPOINT_RESTORE`, `CAP_IPC_OWNER`, `CAP_SYS_ADMIN`,
`CAP_SYS_BOOT` and `CAP_SYS_PTRACE`. The same test starts its container
with the last five as a knob, reads `CapEff` from `/proc/self/status` inside
it to check each one arrived, and runs `hostname` there, which needs
`CAP_SYS_ADMIN` in the container's UTS namespace. Seven of the ten escape
hatches turned out to be host capabilities, so `ESCAPE_CAPABILITIES` is
down to `CAP_SYS_ADMIN`, `CAP_SYS_PTRACE` and `CAP_SYS_BOOT`. (`CAP_SYS_BOOT`
in a container can only end the container: `reboot` in a child pid
namespace kills its init. It still needs naming.)

`CAP_MKNOD` and `CAP_AUDIT_WRITE` are refused as knobs but stay in the
default set every container gets, as do `CAP_NET_RAW` and
`CAP_NET_BIND_SERVICE`. They do nothing there either, but the default set
is Docker's, and changing what every container starts with is its own
decision.

The test fixtures had used `SYS_NICE` and `IPC_LOCK` as the ordinary,
harmless capability. They now use `IPC_OWNER` and `CHECKPOINT_RESTORE`,
which work.

The knobs are new fields in Raft desired state, OCI specs and the capability
report, so they get a line under the 0.2.4 heading in `src/compatibility.rs`.
The bump itself came with stop hooks.

#### Kubernetes

`relish import` maps the parts that have a home. A container's
`securityContext.capabilities.add` becomes `capabilities`, the pod's
`securityContext.sysctls` becomes `sysctls`, and a `hostPath` volume of a
device becomes a device. Everything else is a warning: an unknown capability,
a sysctl that isn't namespaced, `capabilities.drop` (we only add) and
`privileged: true`, which is the very flag this design replaces with a list.
Export goes back the same way, but a device can only leave as a `hostPath`
mount, which Kubernetes won't let a pod open without a device plugin or a
privileged container, so the export report says so.

### Templates

([#1124](https://github.com/reliaburger/reliaburger/issues/1124)) The code is
in `src/config/template.rs`. `Config` gains two maps, and the second one
can't use its TOML name:

```rust
/// Template definitions keyed by name (#1124).
#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
pub template: BTreeMap<String, TemplateSpec>,
/// Template instances keyed by name. `use` is a Rust keyword, so the
/// field has another name.
#[serde(rename = "use", default, skip_serializing_if = "BTreeMap::is_empty")]
pub uses: BTreeMap<String, UseSpec>,
```

`use` is Rust's `import`, so like `match` in the policy struct it gets a
Rust name and a serde rename.

#### Two shapes for one parameter

A parameter can be written two ways, `name = "string"` or `replicas = { type
= "int", default = 1 }`. serde reads that with an *untagged* enum:

```rust
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum RawParam {
    Short(String),
    Full(FullParam),
}
```

A normal Rust enum in serde is *tagged*: the data says which variant it is,
the way a JSON `{"Short": "string"}` would. Untagged means there's no tag, so
serde tries each variant in order and keeps the first that fits. A string
fits `Short`; a table fits `Full`. It's the closest thing Rust has to
Python's "is it a str or a dict?", except the compiler makes us handle both
answers.

`RawParam` is private. What the rest of the code sees is `ParamSpec`, with
the type parsed into an enum and the default checked against it. The
`try_from` attribute we used for stop signals joins the two:

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawParam", into = "RawParam")]
pub struct ParamSpec {
    pub kind: ParamType,
    pub default: Option<ParamValue>,
}
```

So `{ type = "int", default = "x" }` fails while the file parses, with
TOML's line number on it, rather than later when somebody uses the template.
A `[use.*]` table works the same way: it's a map of values, and `try_from`
takes the `template` key out of it and keeps the rest as parameter values.

#### Reading the body like a parser

The scanner splits a body into pieces without copying it:

```rust
enum Piece<'a> {
    Text(&'a str),
    Placeholder { name: &'a str, slot: Slot },
}

fn scan(body: &str) -> Result<Vec<Piece<'_>>, String>
```

Each `&'a str` is a slice of `body`, a pointer and a length into memory
somebody else owns. In C you'd hand out pointers into the buffer and hope
nobody freed it. Here the lifetime `'a` ties every piece to `body`, and `'_`
in the return type tells the compiler "the same lifetime as the one
borrowed argument". If the caller dropped the body while it still held the
pieces, the program wouldn't compile.

The scanner itself is a small state machine. `Context` says where we are,
and one function says what the next few bytes do to it:

```rust
fn advance(context: Context, rest: &str) -> (Context, usize) {
    match context {
        Context::Bare if rest.starts_with('#') => (Context::Comment, 0),
        Context::Bare if rest.starts_with("\"\"\"") => (Context::MultiBasic, 3),
        Context::Bare if rest.starts_with('"') => (Context::Basic, 0),
        // ...
        Context::Basic | Context::MultiBasic if rest.starts_with('\\') => {
            let escaped = rest[1..].chars().next().map_or(0, char::len_utf8);
            (context, 1 + escaped)
        }
        Context::Basic if rest.starts_with('"') => (Context::Bare, 0),
        // ...
        _ => (context, 0),
    }
}
```

The match guards are checked top to bottom, so `"""` is tried before `"`.
The backslash arm is there so `"say \"hi\""` doesn't end at the escaped
quote. The fiddly part is `char::len_utf8`. A Rust `&str` is always valid
UTF-8, and slicing one in the middle of a multi-byte character panics. So the
scanner steps over whole characters, never single bytes, and a template full
of emoji still scans.

The closing arms had one TOML subtlety we first got wrong. A multi-line
string may end with up to two quotes of its own before the closing three,
so `x = '''a''''` is the string `a'`. Matching exactly three quotes closed
it early and read the fourth as the start of a one-line literal string,
which then ran on past the newline, so a `"${p}"` on the next line was taken
to be in a literal string and its value went in unescaped. The arms for
`MultiLiteral` and `MultiBasic` now consume the whole run of quotes, up to
five, and a one-line `Basic` or `Literal` context ends at a newline, as
TOML's do, so a mistake can't leak into the next line. The test feeds three,
four and five quotes of each kind and checks the slot of the placeholder
that follows.

A placeholder records its `Slot`, which is the context with the comment case
taken away: placeholders in comments never become pieces at all. `render`
then decides, per slot, what the value may be:

```rust
let text = match value {
    ParamValue::Int(number) => return Ok(number.to_string()),
    ParamValue::Bool(flag) => return Ok(flag.to_string()),
    ParamValue::String(text) => text,
};
match slot {
    Slot::Basic => Ok(escape_basic(text)),
    Slot::Bare => { /* a plain key, or refused */ }
    Slot::Literal | Slot::MultiLiteral => { /* no quote or control character */ }
}
```

The first `match` returns early for the two types that are safe anywhere,
and binds `text` for the one that isn't. After it, the compiler knows
`text` is a string, so the second `match` only has to think about where it
goes. Because `match` must be exhaustive, adding a fourth slot one day
won't compile until somebody decides what a string may hold there.

#### Expanding, and taking the maps

`expand` moves the `use` tables out of the config before it expands them:

```rust
let uses = std::mem::take(&mut config.uses);
```

`std::mem::take` swaps a value out and leaves its type's default behind,
here an empty map. We need it because we're about to insert apps into
`config` while walking the uses. If we iterated `config.uses` directly, we'd
hold a shared borrow of `config` while trying to change it, and the borrow
checker refuses that. Taking the map out first gives us our own copy to
walk, and leaves the config without uses, which is what we want at the end
anyway. In Go you'd copy the map, or not notice the aliasing.

Each expanded app gets its provenance, and a clash check runs first: was
this name made by an earlier `use` (named in the error), or declared by the
config itself? Uses expand in name order, because a `BTreeMap` iterates in
key order, so the same files always give the same apps and the same first
error.

#### Substitution multiplies

The injection argument above was about what a value can *say*. The review
of the train found a problem with how much it can *weigh*
([#1425](https://github.com/reliaburger/reliaburger/issues/1425)). A body
of 250,000 `${v}` placeholders fits in a 2 MB request, and so does a
megabyte-long value for `v`. Substitution writes the value once per
placeholder: 250 gigabytes, asked for by one apply, before any namespace or
permission check, on the leader. That's a denial of service anyone with a
deploy token, or a commit to a GitOps repository, could send.

So `substitute` now takes a `limit` and checks the running length before it
appends each piece, text or value, rather than after the loop, by which time
the memory is gone. A use may expand to at most 4 MiB
(`MAX_EXPANDED_BYTES`), and all the uses in one expansion (one manifest, or
one file of a GitOps tree) to 16 MiB together (`MAX_TOTAL_EXPANDED_BYTES`),
because ten thousand uses that each stay under the first cap would add up to
the same problem. `expand` keeps the remaining budget and hands each use the
smaller of the two; a use that would pass it is refused with
`TemplateError::TooLarge`, naming the use and the template.

`substitute` used to return `Err((parameter, reason))`, a tuple, because
the only failure was a value in the wrong place. A second failure that has
no parameter at all made that tuple a lie, so the error is now a small
private enum, `Unfillable`, with `Placement { parameter, reason }` and
`TooLarge`, and `expand_one` maps each to its `TemplateError`. A tuple is
fine for one kind of failure; as soon as there are two, an enum makes the
compiler check every caller handles both. Each rendered value is a
`Cow<str>`, "clone on write": a borrowed slice for a piece of the body, an
owned `String` for a rendered value, so the length check reads the same
for both without copying the body.

#### Three callers, one function

`expand` has three callers, all before validation and policy. The compiler
shared by `relish compile` and Lettuce collects every file's templates
first, then expands each file's uses before that file's defaults and
namespace apply. `relish::manifest::parse`, which `apply`, `lint`, `diff`
and `policy test` read through, expands a single file's own templates. And
the apply endpoint expands a manifest that arrives unexpanded, say from
`curl`. Finally, `Config::validate` refuses a `use` that's still there, so a
future fourth caller that forgets to expand fails loudly instead of quietly
dropping apps.

The only wire and state change is `provenance` on `AppSpec` and `JobSpec`,
so it's a line under the 0.2.4 heading in `src/compatibility.rs`, not a
bump.

### The controller contract

([#1125](https://github.com/reliaburger/reliaburger/issues/1125)) The contract
has three parts, and only one of them needed much new code.

**The scoped token already existed.** `relish token create --namespaces pg`
has been there since chapter 10, and `authorize_scoped` checks it on every
route that names an app. A namespace-scoped `deployer` can't write
namespaces, permissions or policies either; those need an unscoped admin. So a
controller's token was already confined. What it couldn't do was read events.
`/v1/events` refused every scoped token, because events span every tenant,
and filtering looked like work nobody needed. A controller needs it, so now
the handler filters instead of refusing:

```rust
pub(super) fn event_visible(
    auth: Option<&crate::sesame::auth::AuthContext>,
    event: &crate::bun::events::ClusterEvent,
) -> bool {
    if !is_scoped(auth) {
        return true;
    }
    let Some(namespace) = event.namespace.as_deref() else {
        return false;
    };
    match event.app.as_deref() {
        Some(app) => crate::sesame::auth::authorize_scoped(auth, app, namespace).is_ok(),
        None => auth.is_some_and(|context| {
            context.scoped_apps.is_none()
                && context
                    .scoped_namespaces
                    .as_ref()
                    .is_some_and(|namespaces| namespaces.iter().any(|name| name == namespace))
        }),
    }
}
```

An event that names no namespace, a token being minted say, is for unscoped
tokens only. The same predicate filters the list and the live feed, and a
test reads the handler's source to make sure both call it. While we were
there, `?follow=true` learned to stream every node's events, as the
dashboard's WebSocket already did; it used to stream only the node you asked.

That merge is why a leader change doesn't touch a controller's stream. The
node you ask serves it: it subscribes to its own store and opens a feed to
every other member, `?follow=true&local=true`, reopening any feed that ends
on its next pass, every two seconds. Nothing in it goes through the leader.
The 0.4.1 soaks showed it: a controller on a follower never saw a leader kill
on another node, and its stream dropped only when its own node's Bun went
down (#3220, and the soak's side of that story is in chapter 15).

Looking at it turned up one hole, though. A feed only reopens once it ends,
and a member that loses power never ends it. TCP notices a dead peer only
when it sends something, and a reader that only reads never does, so the
feed would wait forever and the stream would go deaf to that member without
a word. The fix leans on something the stream already sent: axum's `Sse`
writes a keep-alive comment when it has nothing else to say, every 15
seconds by default. We now set that interval by name, `FOLLOW_KEEP_ALIVE` in `bun::events`, and
each feed treats three missed ones as death:

```rust
loop {
    let Ok(next) = tokio::time::timeout(idle, body.next()).await else {
        return Err(format!(
            "node {node}: event feed silent for {}s",
            idle.as_secs_f64()
        ));
    };
    let Some(chunk) = next else {
        return Ok(());
    };
    // ... decode the chunk's events and pass them on
}
```

`tokio::time::timeout` wraps any future and gives back a `Result`: `Ok` with
the future's own output if it finished in time, `Err(Elapsed)` if it didn't.
`body.next()` gives an `Option`, `None` once the peer closes the stream. So
there are two layers to peel, and `let ... else` peels each one: bind the
pattern if it matches, or run the `else` block, which has to leave the
function (or the loop). It reads like Go's early return on error, without
the nesting a `match` would add. A keep-alive is a chunk like any other, so
it resets the timer, though the decoder finds no event in it. The ended feed
is reopened on the next pass. While the member stays gone, each attempt gives
up after five seconds if it can't start, and the next pass tries again, so
the feed is back within seconds of the member.

The manual now tells controller writers the same thing: expect a keep-alive
every 15 seconds, and treat 45 seconds of silence as a dead connection. The
soak's own controller used to wait 600.

`relish tui` had the same hole one level up. Its events view reads
`/v1/ws/events`, a WebSocket, and the server sends nothing on it while the
cluster is quiet, so silence proved nothing. Its logs view, on
`/v1/ws/logs`, had it too. WebSockets have their own
keep-alive, though: a ping frame, which the other side must answer with a
pong. axum answers pings for us as long as the session keeps reading, and it
does. So the TUI pings every `FOLLOW_KEEP_ALIVE` and treats `FOLLOW_IDLE`
without any frame, pongs included, as a dead socket. One `SocketFollow::read`
does it for both views; each passes a closure that turns a text frame into
what its view shows (`impl FnMut(&str) -> StreamItem`, a parameter that
takes any closure of that shape, which the compiler specialises per caller,
like a generic, rather than calling through a pointer). Both constants now live
in `bun::events`, beside the events they're about, so the server and the TUI
can't drift apart.

**The owner is one field.** `AppSpec` gains `owner: Option<String>`, with
`#[serde(default, skip_serializing_if = "Option::is_none")]` so an app without
one serialises exactly as before. Policies see the spec as JSON, so they got
`app.owner` for free. The `APP_FIELDS` test from #1117 noticed the new key and
failed until we added it to the list, which is the test doing its job.

**The rules are pure functions.** `src/council/owner.rs` has one function per
kind of change. Here's the one an apply calls for each app:

```rust
pub fn judge_apply(
    app: &AppId,
    declared: Option<&str>,
    current: Option<&str>,
    caller: &OwnerCaller,
) -> Result<ApplyVerdict, OwnerError> {
    if let Some(owner) = declared
        && !caller.speaks_for(owner)
    {
        return Err(OwnerError::NotTheCaller { /* … */ });
    }
    match (current, declared) {
        (None, _) => Ok(ApplyVerdict::Write),
        (Some(current), Some(declared)) if current == declared => Ok(ApplyVerdict::Write),
        (Some(current), Some(declared)) => Err(OwnerError::Claimed { /* … */ }),
        (Some(current), None) => Ok(ApplyVerdict::Skip {
            owner: current.to_string(),
        }),
    }
}
```

`match (current, declared)` builds a tuple of the two `Option`s and matches
both at once. Each arm is a pattern over the pair; `_` matches anything, and
`if current == declared` is a *guard*, an extra condition the arm needs before
it's chosen. Arms are tried top to bottom, so the guarded arm gets first go at
two owners, and the next arm only sees two that differ. The compiler checks
that the four arms cover every combination of `Some` and `None`. Delete the
last one and the build fails, naming the missing case. In C or Go this would be
a ladder of `if`s, and nothing would tell you if you'd forgotten a rung.

Two choices in that table deserve their reasons.

*Why skip, not refuse?* Because of how people use apply. A template expands to
`db-a`; a controller later claims it. If re-applying the directory that holds
the template refused the whole apply, every re-apply would fail, and GitOps
would fail every sync and never advance its commit. Skipping with a note is
what Lettuce already does with what it didn't write, and the note means it
isn't silent.

The plan has to tell the same story. At first `relish apply --dry-run`
showed an owned app as an update (`~`), because
`GET /v1/apps` carried only an image and a fingerprint, and the file's spec
differed from the controller's (#1322). The apply would then skip it. Now each
row carries the app's `owner`, and an app with an owner the file doesn't
declare gets its own plan action, `owned_skipped` (shown as `!`, "owned by
'db-failover', skipped"). Adding a variant to `PlanAction` made the compiler
list every `match` that needed an answer for it: the symbol, the JSON name,
and nothing else, because the counts filter on `==`. The plan applies the
same rule as `judge_apply` without the caller's token, so it can't tell you
that a file which declares the owner will be refused for the wrong token;
the apply still does.

*Why tie the owner to a token's name?* The first sketch let any string be an
owner, and treated it as a label. Then anyone allowed to deploy in `pg` could
write `owner = "db-failover"` by copying a file, and silently take part in the
controller's writes. Requiring the token named, or an admin, makes the owner
mean something, and it's what makes `relish release` safe to offer: the
release endpoint knows who's asking.

**The state machine is the backstop.** The leader checks owners in
`cluster_apply` before policy runs, so a skipped app is neither judged nor
written. But the leader reads desired state and then proposes, and a
controller and a human can both read "unowned" in the same moment. So the
state machine refuses an app write that would change a stored owner:

```rust
if let Some(reason) = self.owner_conflict(app_id, spec) {
    return Some(CouncilResponse::Refused { reason });
}
```

It can't check *who* is writing: a Raft entry carries no caller, and the state
machine must apply the same log the same way on every node. So it compares two
strings, the stored owner and the incoming one, and that's all. It's the
policy fence's principle again: the state machine compares, the leader judges.
That leaves exactly one way to clear an owner, a dedicated entry:

```rust
RaftRequest::AppRelease { app_id } => {
    let Some(spec) = self.state.apps.get_mut(app_id) else { /* refuse */ };
    if spec.owner.take().is_none() {
        return Some(CouncilResponse::Refused { /* "has no owner to release" */ });
    }
}
```

`Option::take` moves the value out of the `Option` and leaves `None` behind,
returning what was there. One call clears the owner and tells us whether
there was one to clear. `get_mut` hands out a mutable borrow of the stored
spec, so the change happens in place, and the borrow ends with the block.

**Claiming isn't a new version.** A rollout compares versions by
`rollout_fingerprint`, a hash of the spec with the replica count set aside.
The owner is set aside too, and so is it in each node's placement
fingerprint. Without that, a controller claiming an app would roll every
replica of it, which is the kind of surprise that makes people distrust a
contract.

**Check where you write.** A follower can't write to Raft, so a `relish
delete` that lands on one is forwarded to the leader. The first cut
forwarded it under the node's service token, which loses the caller, so
`stop`, `delete` and `release` checked the owner on the follower before
forwarding, and the leader let the service principal through. The review
found the hole in that ([#1442](https://github.com/reliaburger/reliaburger/issues/1442)):
a follower's replica can lag. A controller claims the app, the claim commits
on the leader, and a follower that hasn't applied it yet sees an unowned app
and waves a human's `delete` through, with the leader none the wiser. Now
the forward carries the caller's own credentials, as `relish apply`'s
always did, and the owner check runs on the leader, against the state the
write will land on. `rollback` checks where it's asked and re-applies
through the apply path, whose forward now carries the caller too, so the
leader's owner rules judge it again.

That last sentence went untested until #1310 asked for proof, and when a
later review read the same handler it found the lag problem again, one step
earlier. The follower picked the rollback's *target* from its own replica
and only then forwarded the chosen spec as an apply. Deploy v3, ask a
follower that hasn't applied it yet to roll back, and it sees v2 as current
and v1 as the one before: the leader applies v1, two versions back. The
owner and GitOps refusals read the same stale replica (#2001). So `rollback` now
works like `stop` and `delete`: a follower forwards `POST
/v1/rollback/{app}/{namespace}` (with `?force=true` if it was given) to the
leader as the caller before it reads anything, and the leader picks the
target, checks the owner and builds the apply from its own state.
`a_follower_forwards_a_rollback_to_the_leader_before_choosing_its_target`
posts a rollback to a follower whose fake leader records what it receives.
It seeds the follower with two completed deploy records, so the follower
*could* pick a target, and checks that what reaches the leader is the
rollback itself, with an empty body, the caller's bearer and the forwarded
mark. With the bearer there, the leader audits the rollback under the
caller's token name and a policy's `caller.role` is the caller's.

**The JSON is pinned.** `src/bun/api/contract_tests.rs` builds one example of
every shape a controller reads or writes, and checks its JSON against a
snapshot with `insta`, the snapshot library the CLI's output tests use. A
snapshot is a file committed next to the test. Change a field's name, and the
test fails and shows the difference. The manual's "Writing a controller"
chapter documents the same shapes field by field, and the test's comment says
to update both.

**Reading a spec back.** Desired apps answer "how many, and where", but a
controller deciding whether to fail a database over also wants "what":
which image, how much memory. The first contract had no read for that
(#1322), and the terminal UI's Config tab said as much on screen. `GET
/v1/apps/{app}/{namespace}/spec` now answers an `AppSpecView`, built in
`src/bun/spec_read.rs`: the spec the cluster runs, the declared spec where
#1118 kept a different one, and a list of every field it redacted.

The spec is also where secrets live, and the answer goes to any token whose
scope covers the app. So the view redacts on the way out, the same way for
everyone: every secret-looking env value in the app and in each init
container and sidecar; every inline config file; and anything the
redaction rules recognise in a command, argument or script. A
`PROVIDER[...]` reference stays, because it names where a secret lives, not
the secret. We considered showing plain values to admins and decided
against it: one rule is easier to trust than a rule per role, and an admin
who wants the values has the manifest.

At first "secret-looking" meant every env value, plain or encrypted. The
agent benchmark showed that hid the `POOL_SIZE` an operator needs, so since
#2857 a plain value is shown unless its name or its shape says secret
(chapter 19 has the rule, and the `[security] spec_redaction = "all"`
setting that restores the old one). The env loop asks one function and
writes through the map:

```rust
for (key, value) in env.iter_mut() {
    if let Some(reason) = why_secret(key, value, mode) {
        *value = EnvValue::Plain(REDACTED.to_string());
        redactions.hide(format!("{prefix}.{key}"), reason);
    }
}
```

Arguments needed one more rule after review. The text rules catch
`--password=hunter2`, where key and value share a word, but not
`--password hunter2`, where they arrive as two. So `redact_words`
remembers whether the word before named a secret, by the same
`is_secret_key` the diagnostics redaction uses with any leading `-`
stripped, and redacts the next word whole if it did. MySQL's `-phunter2`
still gets through: `p` means "password" only to MySQL, and a rule that
redacted every `-p…` would take out `-port` too, so the manual says to
pass such secrets through env.

`iter_mut` on a `BTreeMap` yields each key by shared reference and each
value by mutable reference, so the loop rewrites values in place while the
keys, which decide the map's order, stay untouchable. `*value = ...` writes
through the reference, much as `*p = x` does in C. `if let Some(reason) =
...` runs its block only when the function found a reason, binding it for
the block's use.

A redacted view invites one mistake: a controller reads the spec, changes
the image, and applies the whole thing back, writing the text `[redacted]`
over the real password. So apply refuses a spec whose env value, inline
config file, or command, argument, script or `pre_stop` word is exactly
the placeholder, with `Config::refuse_redaction_placeholders` in
`src/config/validate.rs` naming the first such field (#2296). It compares
against the same `REDACTED` constant the view writes, so the two can't
drift apart, and only a whole value or word counts: `x[redacted]y` is
somebody's real data. The search is a chain of `Option`s:

```rust
in_env(&app.env)
    .or_else(|| in_words("command", &app.command))
    .or_else(|| in_words("args", &app.args))
    .or(script)
    // ...pre_stop, config files, init containers, sidecars
```

`Option::or_else` takes a closure and only calls it when the value so far
is `None`, so the search stops at the first hit, much like a chain of `||`
in C or Go; `or` takes a value that has already been computed. The check
runs where an apply comes in (the `POST /v1/apply` handler, the GitOps sync,
and `relish apply`, `deploy` and `lint`, so that a dry run refuses what the
cluster would), but not in `validate_against`. The council's state machine
calls that one on every node as it applies a log entry, and a rule added
there in a release that keeps the protocol version would let a node on
0.3.2 accept an entry a node on 0.3.3 refuses, so their states would
differ. Refusing at the door changes nothing on the wire, so the protocol
version stays where it was.

Where to redact matters as much as what. A follower forwards the read to
the leader under its service token, like the desired-apps read, and the
leader builds the view and redacts before it answers, so no secret crosses
between nodes for this read. Telling "no such app" from "this leader
doesn't know the route", which an older leader would answer during a
rolling upgrade, needed the leader read to report a 404 apart from other
failures. `read_from_leader` grew a sibling that returns a two-variant enum,
`Found(T)` or `Missing(body)`, rather than folding the 404 into its error
string, and the old function is now a thin wrapper that turns `Missing` back
into the error it always gave. The follower passes an empty leader 404 on as
a 404 whose `error` says the leader may run an older release, the rule
#2302 settled for every forwarded read. Adding a route is additive, so the
protocol version stays where it was.

The rule only holds if every read of a spec follows it, and one didn't.
Each deploy history entry carries the spec that deploy ran, and `GET
/v1/deploys/history/{app}` handed the entries back whole to any token, so a
read-only token got from the history route exactly what the spec route took
out (#2400). The history route now runs each entry's spec through the same
`redact_spec`, made `pub(crate)` for it, unless the caller is the service
principal:

```rust
if let Some(spec) = entry.row.spec.as_mut() {
    **spec = crate::bun::spec_read::redact_spec(spec, "spec", &mut Vec::new());
}
```

`spec` is a `&mut Box<AppSpec>` here, so it takes two `*`s to reach the
`AppSpec`: one through the reference, one through the box. The exception
is there because nodes read each other's history over this same route, and
a rollback applies what they return; a peer that got `[redacted]` back
would roll the app onto the placeholder. The first version forgot the
cluster with no tokens yet, where a peer sends no token at all and the
handler sees no `AuthContext`: `make test-cluster` caught a rollback
restoring `VERSION = "[redacted]"`. With no tokens nothing is
access-controlled anyway, so `Option::is_none_or` now reads "no caller, or
the service principal" in one call. A rollback on the node you asked
calls `cluster_deploy_history` in-process, and only the handler redacts,
so that path never sees a redacted spec. The dashboard's env page followed
the same rule for the same reason: a browser session is read-only, so
`safe_env` now shows `[redacted]` for a plain value, as it already did
`[encrypted]` for a sealed one, and keeps a provider reference.
`deploy_history_leaves_out_env_values_and_config_content` and
`a_peer_reading_history_for_a_rollback_still_gets_the_full_spec` pin both
sides.

**A scoped token's events, filtered first.** A controller reads events
through a token scoped to its namespace (#1125). The first version read
each node's whole buffer, merged them, took the newest `limit` and only then
dropped the events the token can't see. On a busy cluster that loses
events: with three nodes the merge holds up to 3,072, the newest 1,024
survive, and if another namespace made all of those, a controller asking for
its last ten got none (#1322). The filter now runs on each node's answer
before the merge:

```rust
for (_, events) in &mut answers {
    events.retain(|event| event_visible(auth, event));
}
```

`&mut answers` iterates the vector of `(node, events)` pairs by mutable
reference, and the pattern `(_, events)` takes the tuple apart, ignoring the
node name; `events` is then a `&mut Vec`, and `retain` keeps the elements
for which the closure says `true`, in place. The test,
`a_scoped_token_keeps_its_events_when_another_namespace_is_busy`, gives a
fake peer 1,024 newer events from another namespace and the local node two
older events from the token's own, and expects those two back. It failed
against the old code with an empty list.

**The example runs as a test.** `examples/controller/main.rs` imports nothing
from `reliaburger`: it's `reqwest`, `serde_json` and `toml`, the way anyone's
controller would be. The portable suite compiles that same file into itself:

```rust
#[allow(dead_code)]
#[path = "../../examples/controller/main.rs"]
mod controller;
```

`#[path]` tells the compiler where a module's file is, instead of the usual
`controller.rs` next to the parent. The example's `main` is never called from
the test, hence `allow(dead_code)`. Its functions are `pub` for a reason that
surprises people coming from Python: Rust's privacy works downwards. A module
sees everything in its parents, but a parent sees only what a child marks
`pub`. The test is the parent here.

The controller decides with one pure function, `decide`, and part of it
uses a *slice pattern*:

```rust
let existing: Vec<usize> = (0..2).filter(|&index| views[index].exists).collect();
let current = match existing[..] {
    [] => return Decision::Write { active: 0, /* … */ },
    [only] => only,
    _ => { /* both exist: keep the one that runs */ }
};
```

`existing[..]` is the vector viewed as a slice, and `[]`, `[only]` and `_`
match a slice with no elements, exactly one (binding it to `only`), or any
other length. It reads like the rule it implements: none, one, or more.

### Everything together

([#1126](https://github.com/reliaburger/reliaburger/issues/1126),
[#1311](https://github.com/reliaburger/reliaburger/issues/1311)) The exit
test adds almost no production code, and that's the point of it. It takes
what the rest of the train built and puts it together the way a platform
team would: one file of policies, a template, a controller, a cluster. What
it adds is that file, a few lines in the example controller, three cluster
tests, a benchmark and a check in the soak.

#### Four policies in one file

`examples/policies/platform.toml` is the four rules platform teams ask for
most, and the cluster test applies it unchanged. Two of them are worth
reading closely, because the obvious version is wrong:

```toml
[policy.no-latest]
applies_to = "both"
match = "has(workload.image)"
deny = "workload.image.matches(':latest(@|$)') || !workload.image.matches(':[^/:@]+(@|$)')"

[policy.trusted-registries]
applies_to = "both"
match = "has(workload.image)"
deny = "!['registry.example.com/', 'ghcr.io/example/'].exists(prefix, workload.image.startsWith(prefix))"
```

The chapter's first example, `app.image.endsWith(':latest')`, misses
`web` with no tag at all, which pulls `:latest` too, and `web:latest@sha256:…`.
`matches` is CEL's regular expression test (the crate's `regex` feature
provides it). The second pattern asks for a tag: a colon followed by
characters that aren't `/`, `:` or `@`, at the end or before a digest. That
also stops `registry.example.com:5000/web` passing, since its only colon is
a port. A digest on its own, `web@sha256:…`, passes: a digest is a pin. The
`match` keeps both rules off host processes, which have no image.

The registry rule uses `exists`, a CEL macro that's true when its expression
holds for some element of the list, binding each one to `prefix` in turn.
The trailing `/` on each registry is the important character. Without it,
`registry.example.com.evil.net/web` passes. `src/policy/check.rs` gives
the loop variable its own scope, so `prefix` can't leak out and be mistaken
for a field.

#### A controller that drives a template

The example controller took two `[app.*]` tables. To drive a template it
needed two small changes, and neither touches the crate. Given a manifest
with `[use.*]` tables, `manifest` keeps the active `use` and fills in two of
its parameters, `owner` and `namespace`, and the cluster expands it. And
`app_names` reads each `use`'s `name` parameter, the app it makes:

```rust
let names = uses
    .iter()
    .map(|(key, value)| {
        value
            .get("name")
            .and_then(toml::Value::as_str)
            .map(str::to_string)
            .ok_or(format!("use.{key} has no `name` parameter naming its app"))
    })
    .collect::<Result<Vec<String>, String>>()?;
```

The closure gives back a `Result` for each `use`, so the iterator yields
`Result<String, String>` items. `collect` can build many things, and the
type in its turbofish (`::<...>`) picks which one. Asking for
`Result<Vec<String>, String>`, rather than `Vec<Result<...>>`, turns the
whole list inside out: `Ok` holding every name if each item was `Ok`, or the
first `Err`, at which point it stops reading. The `?` after it returns that
error. In Go this is the loop that appends and returns on the first error;
here the error handling is in the type you collect into.

`.and_then(toml::Value::as_str)` passes a method as a function. `as_str`
takes `&Value` and returns `Option<&str>`, which is just the shape
`and_then` wants, so there's no need to write `|value| value.as_str()`.

#### Waiting on a cluster with an async closure

Every cluster test polls: wait until a leader answers, until GitOps reports,
until the standby runs. The fixture's `wait_until` takes a description, a
deadline and a condition, and the condition is an *async closure*:

```rust
wait_until(
    "the controller fails over to db-b, running on rack b",
    Duration::from_secs(150),
    async || {
        check_once(&mut db_failover, &api).await;
        let state = nodes[1].council.desired_state().await;
        !state.apps.contains_key(&db_a)
            && state.apps.contains_key(&db_b)
            && running_on(&nodes, &[1, 2], "db-b").await.as_deref()
                == Some(nodes[1].name.as_str())
    },
)
.await;
```

`async || { ... }` arrived in Rust 1.85. Calling it gives a future, and
`wait_until` awaits one per poll; its parameter is `impl AsyncFnMut() ->
bool`. The older spelling, `|| async { ... }`, is a plain closure that
returns a future, and it can't do what this one does. The future would need
to borrow `db_failover` mutably, but a plain closure's result can't hold a
borrow of the closure's own captures, because nothing stops you calling the
closure again while the first future is still alive. An async closure's
call ties the borrow to that one future, so each poll gets the controller
mutably, in turn. The C equivalent is a callback with a context pointer and
a promise in a comment that nobody calls it twice at once; here the
signature makes the promise.

#### The benchmark

`benches/policy.rs` builds a set of 10, 100 or 1,000 policies: the four
platform ones, which match every app, and copies of the same four shapes
scoped to other teams' namespaces. Those don't match the app being judged,
but each one's `match` still runs, and a quarter of them carry a default.
That's the shape a cluster grows into with many teams, rather than a best
case where nothing is evaluated. It measures two things per size:

```rust
group.bench_with_input(BenchmarkId::new("compile", count), &specs, |b, specs| {
    b.iter(|| PolicySet::compile(specs).expect("the set compiles"));
});
// ...
group.bench_with_input(BenchmarkId::new("judge_app", count), &set, |b, set| {
    b.iter(|| judge_app(set, &app_id, &spec, &caller, Source::Apply));
});
```

`bench_with_input` is Criterion's way of running one benchmark per
parameter, naming each `policy/compile/100` and so on. Compiling happens
once per apply; judging happens once per app. Before timing anything the
bench asserts the app passes and exactly one field is filled, so a change
that made every policy fail closed couldn't quietly report a fast number.

## Tests

The research set out the plan, and each issue fills in what its tests check
and how to read them.

### Policies

([#1117](https://github.com/reliaburger/reliaburger/issues/1117))

- **The decision table** (`policy::tests::the_decision_table`) is one `Vec`
  of rows: a policy, an app, and the decisions expected. A failure prints the
  row's policy and app, so you can see which kind of decision broke.
- **Every kind of bad policy** (`every_kind_of_bad_policy_is_refused_at_commit`)
  checks a bad name, an empty expression, invalid CEL, an expression or
  message over the cap, an unknown field, a variable that isn't `app`,
  `caller` or `source`, and a loop variable used outside its loop. Each case
  also goes through `Config::validate`, so neither front door commits it.
- **Property tests.** `a_denied_config_produces_no_writes` generates a handful
  of apps and checks that `admit` refuses exactly when one breaks the rule,
  and otherwise fences every app. `evaluation_order_does_not_depend_on_map_order`
  inserts the same policies in a shuffled order, and through a `HashMap`, and
  checks the verdict never changes.
- **Snapshots** with `insta`: the `relish policy test` report, the `relish
  policy list` table, and a `relish apply --dry-run` plan with its policy
  section.
- **The state machine**: every policy write moves the generation by one; a
  fenced write at an old generation answers `PolicyGenerationMoved` and
  leaves no trace; the fence carries nothing but app writes.
- **Through the router** (`bun::api::policy_tests`): only an admin writes a
  policy, a denial answers 422 and is audited, a warning streams and the apply
  goes ahead, and an admin deletes a policy that refuses everything.
- **The portable suite** (`tests/suite/policies.rs`): a denied apply leaves the
  Raft log index where it was but an audit record behind; a GitOps commit with
  one denied app applies the rest and names the policy; and a policy committed
  between judging and writing makes the write retry. That second test found a
  real bug on its first run: the config compiler that GitOps uses to merge a
  repository's files dropped `[policy.*]` tables on the floor, so a
  repository's policies never reached the cluster.
- **The cluster** (`make test-cluster`): a three-node cluster whose leader is
  killed during an apply under a policy. The new leader holds the same policy
  at the same generation, refuses a breaking app, and accepts the interrupted
  apply when it's sent again.

Defaults ([#1118](https://github.com/reliaburger/reliaburger/issues/1118))
added their own:

- **The default table** (`the_default_table`): a default fills an absent
  field key by key; `match` decides; the app's own value wins; an existing
  table gains only the keys it lacks; the first policy by name wins a field
  two of them fill; and a `match` sees what earlier policies filled.
- **Validation and deny see the filled spec**: a `deny` on `!has(app.memory)`
  passes once a default fills `memory`, and a default of `port = 0`, which has
  the right type and so commits, refuses the app on the built-in check,
  naming the policy.
- **Every kind of bad default** is refused at commit: no `deny` and no
  `default`, an empty default, an unknown field, `namespace` or `replicas`, a
  misspelt nested key, a value of the wrong type, and a table over the cap.
- **Property tests.** `defaulting_is_idempotent` fills a generated app and
  fills the result again, and expects nothing more to fill.
  `a_default_never_changes_a_field_the_user_set` checks that every value of
  the declared spec is in the filled one, unchanged, and that no field the
  user set is reported as filled. `default_order_does_not_depend_on_map_order`
  builds the policy set from shuffled and hashed maps and expects the same
  judgement, with the first name winning each contested field. The four
  generated policies overlap on purpose, two on `memory` and two on
  `env.TEAM`, because a property test of non-overlapping defaults would prove
  very little.
- **Snapshots**: the `relish policy test` report and the `relish apply
  --dry-run` plan, each listing the filled fields. The plan test also checks
  that a defaulted app reads as unchanged.
- **The state machine** (`a_declared_spec_lives_beside_the_effective_one_until_the_spec_changes`):
  a fenced write keeps the declared spec, the same spec again keeps it, a
  different spec clears it, and a refused write or a delete leaves no entry.
- **The diff** (`a_field_a_policy_filled_in_is_not_drift_from_git`) checks
  the trap both ways: with the declared spec there's no change, and without
  it there's an update on every sync.
- **The portable suite** (`repeated_syncs_of_a_defaulted_app_do_not_reapply_it`)
  syncs a repository whose policy fills `env.TEAM`, then commits an unrelated
  app and then a comment. The sync history must show one add and no
  modification, then nothing at all. We checked it the honest way: with the
  diff line reverted, it fails with `modified: 1`.
- **Through the router**: an apply streams `policy team-label fills env.TEAM
  = "payments"`, stores the filled spec and the declared one, and keeps the
  app's own `memory`.

Jobs and the audit action
([#1119](https://github.com/reliaburger/reliaburger/issues/1119)):

- **What a policy applies to** (`what_a_policy_applies_to_decides_what_it_judges`)
  judges one app and one scheduled job, both on `:latest`, by a policy of
  each kind: no `applies_to`, `jobs`, `both`, an apps policy reading
  `workload`, and an `audit` policy for both. The first row is the
  compatibility promise: an old policy still judges the app and only the
  app.
- **Every kind of bad job policy** is refused at commit: `job` in an apps
  policy, `app` in a jobs policy or one for both, `workload.port`, a field
  jobs don't have, and a default on a jobs policy. One case checks the full
  message, because it tells the reader which variables they do have.
- `job_fields_match_the_job_spec` and
  `workload_fields_are_the_fields_apps_and_jobs_share` keep the two new
  hand-written lists honest.
- **The audit** (`the_audit_lists_what_the_policies_would_now_say`) judges
  two apps and a job and checks each finding, including that the
  GitOps-owned app is judged as a GitOps sync. Its report is an `insta`
  snapshot. Another test covers the three quiet answers: every workload
  passes, there are no policies, and a policy no longer compiles.
- **Every job route** (`a_jobs_policy_refuses_a_job_on_every_submission_route`,
  `a_jobs_warn_policy_warns_on_every_submission_route`, #1424) posts the same
  `:latest` job to `/v1/jobs/runs` (with a cron), `/v1/batch`,
  `/v1/batch/array` and `/v1/batch/manifest`. A deny policy refuses it with
  422 and a `policy.denied` record on each, and writes no definition; a warn
  policy lets it through with the finding in `policy_warnings`.
- **Through the router**: a jobs policy refuses a job manifest with 422 and a
  `policy.denied` record, and writes no job definition; an audit policy lets
  an apply through, says nothing to the caller, and leaves one
  `policy.audited` record; and the audit route lists an app committed before
  a policy that would now refuse it, without changing the app.
- **A scoped audit** (`the_audit_shows_a_scoped_token_only_its_own_namespaces`,
  #1432): with an app in `team-a`, and an app and a cron job in `team-b`, all
  on `:latest`, a token scoped to `team-a` reads one app, no jobs and one
  denial, and the body never mentions `team-b`; the admin still reads all
  three.
- **`relish wtf`** (`warns_about_committed_workloads_the_policies_would_now_refuse`):
  denials and audit findings become warnings named by workload, warnings are
  left to the audit report, a clean audit is an OK, and no policies says
  nothing.
- **The portable suite** (`a_new_policy_leaves_running_work_alone_and_the_audit_names_it`)
  does the same on a real council through the public router: the app's
  stored spec is unchanged after the policy commits, and the audit names it.

The two cluster tests the plan still wanted, an admin removing a policy
that denies everything on more than one node and the exit test itself,
arrived together at the end of the train. They're described in
[The exit test](#the-exit-test) below.

### Testing the exec secret provider

The provider tests don't mock the provider. Each one writes a real `/bin/sh`
script into a temporary directory, marks it executable, and points a
`SecretProviders` at it. That's the only honest way to test a timeout that
has to kill a process group, or a cap that has to stop reading a pipe.

The unit tests in `src/sesame/secret_provider/tests.rs` cover:

- **Parsing**: a good reference, a path holding `:` and `]`, and each kind of
  malformed reference (no `]`, no `:`, a bad provider name, an empty path, a
  control character, an over-long path), each with its own `ReferenceError`.
- **Node config**: the defaults, an unknown field or a bad name refused, and
  a relative binary or out-of-range bounds refused by `validate`.
- **The protocol**: `a_provider_gets_one_versioned_request_and_its_value_is_the_secret`
  has the script copy its stdin to a file, and compares it with the exact
  JSON object the manual documents. Another checks the provider sees only its
  configured environment, not Cargo's.
- **The bounds**: `a_slow_provider_is_killed_with_everything_it_started`
  starts `sleep 30 &`, records its pid, and asserts both that the call fails
  in about a second and that the `sleep` is dead afterwards. Without
  `process_group(0)` and `killpg`, that second assertion fails.
  `a_provider_that_writes_too_much_is_killed_at_the_cap` runs `yes`.
- **The faults the research asked Smoker for**: delay (the slow provider),
  kill (`kill -9 $$`, which must read "was killed by signal 9") and a full
  disk (a provider that reports `No space left on device` on stderr and exits
  1, which must read "exited with status 1").
- **No leaks**: answers in the wrong version, with the wrong types, or as
  bare text, each carrying a marker secret, and an assertion that the marker
  appears in neither the error's `Display` nor its `Debug`.

The agent tests in `src/bun/agent/tests/secret_providers.rs` run whole deploys
against `MockGrill`:

- the secret reaches the spec the runtime creates, and the spec the
  supervisor keeps still holds the reference;
- a slow provider fails the deploy, the instance is `failed` with the reason
  in its status, and the runtime is never asked to create it;
- a provider the node doesn't run fails that app, and a plain app deployed
  next starts normally;
- a provider that answers in the wrong version never puts its value in an
  event or a status;
- a restart asks the provider again, and when the provider has started
  failing, the restart fails closed at once with the reason;
- the node's capability report lists its providers.

Smoker's faults target workloads, nodes and the network, not a short-lived
host process Bun spawns, so the delay, kill and full-disk cases are scripts
rather than Smoker rules. A full disk is the one that only a script can fake
here. On Linux, the honest version mounts a tiny tmpfs, fills it, and points
the provider's cache at it.

### Testing stop hooks

The stop hook tests use real processes, because a trap in a shell script is
the only honest witness to which signal arrived. Each workload is a few
lines of `sh`: it sets its traps, touches a `ready` file so the test can't
signal it before the traps exist, and loops. A trap writes the signal's name
to a log and exits.

- `the_configured_signal_arrives_and_a_trapping_workload_exits_within_its_grace`
  sets `stop_signal = SIGINT` and traps TERM, INT and QUIT. The log must
  read `INT` alone, the exit code must be 0 (it left by itself), and the
  stop must finish in under 30 s, well inside its 45 s grace.
- `a_workload_that_ignores_its_signal_is_killed_once_the_grace_runs_out`
  ignores SIGTERM with a 1 s grace. The stop must take at least the grace,
  and not much more, which also proves the app's grace beat the caller's
  30 s default.
- `pre_stop_runs_inside_the_workloads_environment_before_the_signal` has the
  pre-stop command append to the same log, which must read `pre-stop`, then
  `TERM`.
- `a_failing_pre_stop_never_prevents_the_stop` tries a command that exits 3
  and one that doesn't exist; both stops complete with the signal logged.
- `a_pre_stop_that_overruns_costs_only_its_own_bound` runs `sleep 30` with
  a 1 s bound and checks that the stop moved on after about a second.

Those drive the in-process runtime. Two more in the integration suite,
`an_owned_workload_gets_its_own_signal_after_its_pre_stop` and
`an_owned_workload_that_ignores_its_signal_is_killed_after_its_grace`, run
the same story through the production path, where every workload sits under
its own `bun` owner process. There it's the owner, not Bun, that picks the
signal, so only these tests prove the owner reads the spec.

The first of those tests timed out once, in a full `make ci` on a loaded
Mac on 28 December 2026, and passed alone straight after. The stop's SIGINT
reached a shell whose trap never ran, and the stop waited out the whole 60 s
grace, as long as nextest's limit. The workload sits in a process group of
its own, so when nextest killed the test, the shell lived on, looping. We
found it still running an hour later.

Chasing it turned up a real bug, though not, in the end, this one. A command
a non-interactive shell starts with `&` begins with SIGINT and SIGQUIT
ignored, and `nohup` does the same to SIGHUP. An ignored signal stays
ignored across `fork` and `exec`, and POSIX says a non-interactive shell
can't trap a signal that was ignored when it started. So when we started the
test's loop in the background of a script, every run failed the same way:
`trap ... INT` did nothing and the SIGINT went nowhere. The leftover shell
from the original failure, though, had its SIGINT *caught*, not ignored (on
macOS, `sysctl` with `KERN_PROC_PID` reads a process's dispositions), so its
trap had been installed, and a SIGINT sent to it by hand the next day ended
it at once. The stop had sent its own SIGINT to that same pid. Under six
parallel loops beside the whole library suite, 3 of 6,000 runs hung the same way, and a pure-shell copy of the stop
didn't, at first. So the test learned to ask the question itself: if the
workload is still running 30 s into the stop, it sends a second SIGINT
straight to the shell and says in its failure message whether that one
reached the trap. Its grace went down to 45 s, so a recurrence fails the
test's own assertion, with the workload killed, instead of a nextest timeout
that leaves the shell behind.

The answer was in bash's source (Apple ships 3.2 as `/bin/sh`), in
`jobs.c` ([`wait_for`](https://github.com/apple-oss-distributions/bash/blob/main/bash-3.2/jobs.c)).
While a script waits for a foreground command, bash swaps its SIGINT trap
for a handler of its own, `wait_sigint_handler`, which only sets a flag.
bash reads that flag once, as it reaps the command: if it's set, the trap
runs. Then bash tidies up its job table and puts the trap back. A SIGINT that lands in that tidy-up still
finds the private handler, which sets the flag, and nothing reads it again:
the next command's wait starts by clearing it. The trap never runs, and a
later SIGINT, with the trap back in place, works. That's both clues at once.

The window is a few system calls wide, so a loop of `sleep 0.05` hardly ever
hits it. A loop of `/usr/bin/true`, which ends as soon as it starts, spends
far more of its time there. With the test's script changed to that loop,
and six `yes` spinners beside six lanes of the test, 5 of 6,000 runs failed, every one with the second
SIGINT reaching the trap. dash, which is `/bin/sh` on Debian and Ubuntu,
lost none of 3,000 in a pure-shell copy, and bash lost no SIGTERM: only
SIGINT gets the private handler.

Our first fix idled in `sleep 0.05 & wait $!`, since the `wait` builtin
hands a SIGINT straight to the trap. It still failed 2 of 12,000 runs, and
that pointed at the test itself. The script said it was ready with
`touch ready`, which is a foreground command too, and the test sent its
signal the moment the file appeared: just as `touch` ended, right in the
window. Worse, a pure-shell copy of the `wait` version once died of SIGSEGV
on its SIGINT. So the script now marks itself ready with `: > ready`, a
redirection that runs no command, and idles in `sleep 1`, which the stop's
group signal kills; a SIGINT has to land within microseconds of a
one-second sleep ending to be lost. The test then passed 12,000 of 12,000
runs under the same load
([#3328](https://github.com/reliaburger/reliaburger/issues/3328)).

Bun couldn't have fixed this: the signal was delivered, and the shell
forgot it. A real script that traps SIGINT can lose its stop the same way,
so the manual says so. The stop still ends, with the grace and a SIGKILL,
slower but certain.

The ignored signals weren't only a test's problem either. A Bun started as `bun ... &` from a script,
or under `nohup`, hands the same ignored signals to every process workload,
and an app whose `stop_signal` is one of them never sees its stop. So each
runtime now gives the workload a clean slate before it runs it:
`grill::stop::restore_default_stop_signals` sets every signal a stop can
send back to its default action. The in-process runtime calls it in a
`pre_exec` closure, and the owner's exec gate calls it just before it
`exec`s the workload. `pre_exec` is `unsafe`, because the closure runs in
the forked child, where another thread may have held a lock at the moment of
the fork. Only async-signal-safe calls are allowed there, and `signal(2)` is
one. A process that sets a signal to ignored itself, as `trap '' TERM` does,
keeps it: the reset happens before the workload runs, not after.

`a_stop_signal_bun_was_started_ignoring_still_reaches_the_workload` ignores
all seven stop signals in the test process, then stops three workloads with
SIGINT, SIGQUIT and SIGHUP and wants each logged.
`an_owned_workload_gets_a_stop_signal_bun_was_started_ignoring` does the
same through an owner and its gate with SIGQUIT. Changing a signal's
disposition affects the whole process, which is safe here because nextest
runs each test in a process of its own, and a guard puts the old
disposition back when the test ends. Before the fix, both failed with an
empty log.

The wiring tests use the mock runtime and read its call log: an operator
stop calls `exec` before `stop`, an app with no `pre_stop` never calls
`exec`, and a rolling deploy runs the *old* instance's pre-stop before it
signals it, even though the new spec has none. Three more do the same for a node
shutdown (#2118), on a mock runtime whose workloads ignore their signal:
`a_node_shutdown_runs_pre_stop_and_gives_the_app_its_own_grace` checks the
order is `exec`, `stop`, `kill` and that the kill came after the app's own
2 s, not the old fixed 5 s;
`a_node_shutdown_stops_every_instance_at_once` stops two apps with a 2 s
grace each and wants it done in well under 4 s; and
`a_node_shutdown_ends_within_its_budget_whatever_the_app_asks_for` gives an
app an hour of grace and a pre-stop that never returns, then checks a 1 s
budget still ends in a kill. `the_shutdown_budget_fits_inside_every_units_stop_timeout`
reads `TimeoutStopSec` from the quickstart's unit, the appliance image's unit
and the units in `docs/linux-servers.md`, and fails if the budget outgrows
any of them. The first three run the shutdown on tokio's paused clock, which
`tokio::time::pause()` switches on once the deploy is done: every sleep and
timeout then moves virtual time only, so "two 2 s graces took 2 s, not 4 s"
is an exact claim, not a race against the host's load. That's safe because
`shutdown_all` polls its stops with `join_all` inside the call and spawns
nothing; a spawned task on a paused clock is the trap the project guide
warns about. Against the old code, they fail. The old loop timed itself with
`std::time::Instant`, which the paused clock doesn't move, so it spun
through 61,503 virtual seconds waiting for five real ones.

A longer shutdown has a cost elsewhere too. The test harnesses that SIGTERM
a `bun` process, or cancel an in-process agent, used to give it 5 s and
10 s before they killed it. That would now cut a legitimate shutdown short
and leave its workloads running, so both now wait for
`shutdown_completion_bound()`, the budget plus both kill rounds, and a few
seconds more. The parsing tests in
`grill::stop` and `config::validate` cover each refusal, and
`stop_hooks_survive_an_export_and_import_round_trip` sends an app through
`relish export` and back in. To check the tests check something, we put
SIGTERM back in both runtimes and skipped the pre-stop: eight of them failed,
each saying what it saw instead.

Two more came out of the review of the 0.2.4 train. On Apple silicon,
`make test-apple` runs
`a_stop_only_signals_so_a_slow_workload_finishes_within_bun_s_grace`: a
workload traps SIGTERM, sleeps 10 s and prints `finished-cleanly`. The stop
must return within 3 s, the workload must print its line, and a second stop
of the exited workload must succeed. Against `container stop` it failed
before it got that far: the CLI held the call for its own 5 s, then gave up
with an XPC timeout. And `the_wait_for_remote_withdrawal_gives_up_at_its_patience`
covers the wait before a rollout stops an old instance, the one that holds
it serving until every node has dropped its backend (#1355). A node that
never confirms mustn't hold the stop for ever, so the test answers
"pending" to every ask, on tokio's paused clock, and checks the wait gives
up at its 5 s patience, not before and not after.

The image's signal and the retirement deadline (#1309) have tests at each
layer. `an_image_stop_signal_is_read_by_name_or_by_its_linux_number` and its
refusing twin cover the image's spelling, and
`the_apps_own_signal_beats_the_images_and_sigterm_is_the_last_resort` pins
the order. `an_image_stop_signal_survives_recovery_and_yields_to_the_apps_own`
records SIGQUIT in a real intent journal, drops the claim, reads the journal
back as a restarted Bun would, and still gets SIGQUIT. Under `make
test-linux`, `runc_stops_an_image_with_its_stopsignal_unless_the_app_names_one`
is the nginx test above. For the deadline,
`the_retirement_deadline_grows_with_pre_stop_and_a_long_stop_grace` and three
siblings check the arithmetic, and
`an_app_whose_stop_hooks_outlast_the_base_deadline_retires_first_time` runs
the placement loop against a stand-in agent whose stop takes 2 s, with a
1 s base deadline and a 3 s `pre_stop_timeout`. It must see exactly one
retirement. With the old deadline it never finished: each attempt timed out
after a second and the next began a fresh two-second stop.

### Testing sidecars

The ordering is the feature, so the agent tests in
`src/bun/agent/tests/sidecars.rs` read the mock runtime's call log and
compare positions in it. Each deploys one app with an init container and
two sidecars, `proxy` and `logs`:

- `sidecars_start_after_the_init_containers_and_before_their_app`: the app
  is created first (its namespace is what they join), then the init runs,
  then `proxy` is created and started, then `logs`, then the app starts. The
  spec the runtime got for `proxy` joins `/var/run/netns/rb-default__web-0`,
  and `logs`, which names no image, runs the app's.
- `an_app_stop_stops_its_sidecars_after_the_app_has_exited`: the app's stop
  signal, then a state read that sees it exit, and only then each sidecar's
  signal, in order. Retirement kills what's left and forgets them.
- `a_rolling_deploy_starts_new_sidecars_first_and_stops_old_ones_last`: the
  replacement's sidecars start before it does and join its namespace, not
  the old one's; the old instance stops before its sidecars do.
- `a_sidecar_that_crashes_restarts_alone_and_its_app_keeps_running`: the
  sweep sees `proxy` exit, and the only runtime calls that follow are kill,
  create and start on `proxy`. The app and `logs` are untouched, and the app
  is still Running.
- `a_sidecar_that_keeps_crashing_waits_out_its_backoff`: the first restart
  is immediate and the second isn't.
- `a_sidecar_that_crashes_mid_rollout_comes_back_from_its_own_instances_spec`
  swaps the stored spec for one with a newer proxy image, a new `metrics`
  sidecar and no `logs`, the way a rollout's start does, then crashes both
  of the old instance's sidecars. `proxy` must come back on its old image,
  `logs` must come back at all, nothing called `metrics` may appear, and
  nothing may stay due. Before the fix it failed on the first: the proxy
  came back on the new image.
- `an_app_that_crashes_restarts_with_its_sidecars_stopped_after_and_started_before_it`:
  the restart's Clear kills the app before `proxy` and `proxy` before
  `logs`, and its Start starts both sidecars before the app.
- `a_sidecar_that_cannot_start_fails_its_instance_which_never_starts`: when
  `logs` can't be created, the deploy fails naming it, the app is never
  started, and `proxy`, which did start, is killed.
- `a_node_whose_runtime_cannot_share_a_network_refuses_sidecars_with_a_reason`
  and `the_capability_report_says_whether_the_runtime_can_run_sidecars`
  cover the Apple, rootless and process case: the deploy fails before the
  runtime sees a create, and the node reports `shared_network: false`.
- `an_adopted_instance_gets_its_sidecars_started_again`: an instance adopted
  from a record with no sidecar records beside it gets both sidecars back
  on the next tick, joined to its namespace, without the instance itself
  being touched.
- `a_started_sidecar_is_recorded_for_adoption`: a deploy writes one record
  per sidecar into `sidecars/`, naming its process, its image and the spec
  its launch was created from, and leaves the instance's own record alone
  in the main directory.
- `a_bun_restart_adopts_running_sidecars_instead_of_restarting_them` is
  #1315's own test. A second agent on a fresh runtime handle starts over the
  first one's records, and the only runtime call either sidecar sees is
  `adopt`: no kill, no create, no start, no restart counted.
- `a_sidecar_the_runtime_will_not_adopt_starts_again`: the runtime vouches
  for `proxy` but not `logs`, so `proxy` runs on and `logs` is killed,
  created and started, and recorded again.
- `the_sidecars_of_an_instance_that_is_not_adopted_are_retired`: the
  runtime would adopt both sidecars but not their instance, so neither is
  even asked about, both are killed, and their records go.
- `startup_keeps_recorded_sidecar_launches_and_retires_the_rest` gives the
  runtime a launch inventory, as runc has, with one extra sidecar launch
  beside an instance nobody recorded. The recorded sidecars are adopted and
  never killed; the stray one is killed and never adopted.
- `a_restarted_sidecar_is_recorded_again_and_a_stop_removes_the_records`
  deletes `proxy`'s record, crashes it, and waits for the restart to write
  the record back. Stopping the app removes both.
- `a_sidecar_that_died_while_bun_was_down_is_retired_once_and_bun_starts`
  turns on the mock's real forgetting and refuses `logs`'s adoption: startup
  must succeed, forget `logs` once and never kill it after, and the next
  tick must start it again.
- `a_sidecar_whose_adoption_fails_starts_again_and_bun_still_starts`: the
  runtime errors on `logs`'s adoption, and the node still starts, with
  `logs` killed, retired and started again.
- `an_instances_status_lists_its_sidecars_with_their_restarts`: the
  instance's status carries its sidecars, `running` with no restarts, then
  `backoff` after `proxy` exits, then `running` with one restart.
- `a_bun_restart_keeps_a_sidecars_restart_count` (#2336): `proxy` restarts
  once, Bun restarts, and the adopted `proxy` still says one restart.
- `a_sidecar_in_backoff_at_a_bun_restart_keeps_its_backoff` (#2336):
  `proxy` crashes twice, and the second crash writes when its backoff ends.
  The test stretches that to thirty seconds so it has time to look, then
  restarts Bun with `proxy`'s process gone. `proxy` isn't created again,
  says `backoff` with one restart, and is due after thirty seconds, not
  before.
- `sidecars_say_starting_while_their_app_starts_slowly` (#2336): with the
  instance held in Starting, both sidecars say `starting`.
- `a_crash_write_never_overwrites_a_later_restart_record` (#2336): three
  rounds of crash then restart, each queueing the crash's write just
  before the restart's whole record; after each the record says the right
  count and no backoff, and a last crash's backoff lands on top.
- `a_rolling_replacements_sidecar_records_name_its_pinned_image` (#2336):
  the sidecar records a rolling replacement writes name the image the
  supervisor holds for the instance, which the trust policy may have pinned
  to a digest, as a fresh instance's records do. They used to copy the
  spec's.

On Linux, `a_bun_restart_adopts_a_sidecar_with_its_process_and_its_instances_network`
in `tests/owned_runc.rs` (run with `make test-linux`) does it with real
runc: an instance and a busybox sidecar in its namespace, the runtime handle
dropped as a Bun restart drops it, and a new one adopting both. The sidecar
keeps its pid, has no address of its own, and its process is still in the
same network namespace as its instance's.
`a_sidecar_that_died_before_adoption_is_refused_and_then_forgotten` kills
the sidecar's process first: adoption refuses it, and after
`forget_retired` a kill answers `NotFound`, which is what the mock now
models. To check that the agent tests
check something, we made startup adopt no sidecar at all: the restart, the
refused-adoption and the inventory tests failed.

Around them, unit tests pin the pieces. `grill::oci` checks the generated
spec: the joined namespace, the image and argv, the env with the sidecar's
own on top, the app's mounts and a sibling cgroup with the sidecar's limits.
`config::validate` covers each refusal. `meat::admission` and `meat::filter`
check that a sidecar's requests add to its app's, that an app which fits
alone doesn't fit with its sidecar on a node with room for only the app, and
that only a node reporting `shared_network` is a candidate.
`AppleContainerGrill::create_command_args` refuses a joining spec before the
CLI runs, `pickle::binding` pins a sidecar's image, and the Kubernetes
importer turns a native sidecar and a pod's second container into sidecars
and survives a round trip through `relish export`. The registry's backoff
and cancellation have their own tests in `bun::agent::sidecars`, and
`a_sidecar_that_ran_stably_restarts_at_once_again` crashes a sidecar seven
times, checks a crash a minute later still waits the longest backoff, and
one ten quiet minutes later doesn't wait at all.

To check that the agent tests check something, we started the sidecars
after the app and stopped them before it. Four tests failed: the start
order, the stop order, the rolling deploy and the failed launch, whose app
now started before its sidecar could fail.

The runc half can't be compiled on a Mac, so CI's Linux jobs compile it, and
`make test-linux` runs `runc_sidecar_reaches_its_app_on_localhost`: Redis as
the app, a sidecar in the same image running `sleep`, and `redis-cli -h
127.0.0.1 ping` executed inside the sidecar. `PONG` means they share a
namespace, and the sidecar must have no address of its own.

`a_sidecar_is_held_to_its_apps_namespace`, in `tests/ebpf.rs`, runs the
agent with the real eBPF programs loaded. It deploys `web` in `tenant-a`
with a `proxy` sidecar, and `db` in `tenant-b` with `allow_from =
["tenant-a/web"]`. The mock runtime runs nothing, so the test makes the
sidecar's cgroup where runc would and connects from a process inside it: to
an address of `db`'s, which must work, and to one of a third namespace's,
which must get `EPERM`. Before the fix, the second connect went through.

### Testing runtime knobs

Each gate is tested alone first, then both together, because a double gate
whose halves are never tested apart can quietly become a single gate.

- **The token gate alone**: `a_runtime_knob_needs_host_exec_and_the_refusal_names_the_token_gate`
  applies an app with `CAP_IPC_OWNER` as a deployer whose permission block
  grants only `deploy`. It must get a 403 whose body names
  `runtime.capabilities CAP_IPC_OWNER` and "token gate", and the council
  must hold no app. The same manifest under `deploy` and `host-exec` goes
  through.
- **The node gate alone**: `runtime_knobs_pass_only_the_node_gate_of_a_runtime_that_applies_them`
  admits the app in a supervisor whose runtime applies knobs but whose
  allowlist is empty, and reads the refusal for the knob, "node gate" and
  `allowed_capabilities`. The agent test
  `a_deploy_the_node_gate_refuses_never_reaches_the_runtime` runs a whole
  deploy and checks the mock runtime was never asked to create anything.
- **Both keys**: `a_deploy_both_gates_allow_hands_the_knobs_to_the_runtime`
  checks the spec the runtime received carries exactly the app's knobs.
- **The wrong runtime**: the process runtime and Apple Container each refuse
  a spec with knobs, with a message naming the knob and the runtime, and a
  node advertises its allowlist only when its runtime applies knobs.
- **What no node may allow**: `a_host_wide_sysctl_is_refused_and_says_why`
  tries `kernel.panic`, `vm.overcommit_memory`, `fs.file-max` and the
  near miss `kernel.semx`. `a_node_cannot_allowlist_a_host_wide_sysctl` does
  the same to `node.toml`, with `kernel.*` and a bare `*` as well. And
  `a_host_wide_sysctl_fails_the_whole_config_at_parse` shows the error at
  `relish lint`, before any gate is asked.
- **Escape hatches**: `an_escape_hatch_capability_needs_the_node_to_name_it`
  shows that a node allowing `CAP_IPC_OWNER` doesn't admit `CAP_SYS_ADMIN`,
  and that naming it does, and appears in the startup warning's list.
  `a_capability_wildcard_is_refused_with_its_reason` covers `ALL`, `all` and
  `CAP_*`.
- **Placement**: `an_app_with_runtime_knobs_lands_only_where_the_node_allows_them`
  builds three nodes (one allowing FUSE, one allowing network tuning, one
  allowing nothing) and checks each app lands only where every knob is
  listed, and that one asking for a mix no node allows is unplaced with
  `NoCapableNode`.
- **OCI generation**: the tests in `src/grill/knobs/tests.rs` compare the
  serialised spec against the JSON runc expects: added capabilities joined
  to the user namespace defaults with no duplicates, `linux.sysctl`, and
  each device as a node plus a matching cgroup rule, with the resource
  limits already in the spec left alone. `network_sysctls_are_taken_out_for_the_node_to_write`
  checks the split. `linux_device_numbers_split_like_glibc` round-trips
  device numbers through a copy of glibc's `makedev`, including a major
  above 4095 that needs the high bits.
- **Kubernetes**: one import test carries every case at once, mapped and
  unmapped, and a round trip sends an app's knobs through `relish export`
  and back in.

- **What no container can use**: `a_network_capability_is_refused_in_an_app_and_in_a_node`
  tries all four network capabilities, spelt three ways, in an app and in
  `node.toml`, and `the_mknod_device_permission_is_refused` tries `m`,
  `rwm` and `mr`. `a_capability_checked_against_the_node_is_refused_in_an_app_and_in_a_node`
  does the same for all 22 host capabilities, and pins the 15 that are
  left, so a capability can't drift from one list to the other unnoticed.
- **Restarts** (#1316): `a_restart_after_the_node_drops_a_knob_is_refused_with_the_reason`
  deploys an app with two knobs the node allows, empties the allowlist the
  way a restarted Bun with a shorter `node.toml` would, crashes the
  instance and drives its restart. The instance must be `Failed`, its
  reason must name both knobs, it mustn't be waiting to retry, and the mock
  runtime must have been asked to create it only once, at deploy.
  `a_restart_after_the_node_drops_a_host_path_is_refused_with_the_reason` does
  the same with a volume `source` and the host-path policy, and
  `a_restart_the_node_still_allows_creates_the_instance_again` checks the
  re-check refuses only what changed. The two refusal tests failed before
  the fix: the instance came back `Running`.
- **Restarts, again** (#2335):
  `an_old_instance_restarting_mid_rollout_is_checked_against_its_own_host_paths`
  stores a new spec mounting another path, as a rollout does, then lets the
  node allow only that one: the old instance's restart must be refused for
  its own path. `an_adopted_instance_that_crashes_under_a_narrower_gate_is_refused`
  deploys with records, starts a fresh agent with an empty allowlist, adopts
  the instance, crashes it, and checks the runtime is never asked to create
  it. `a_host_path_check_that_runs_out_of_time_fails_the_restart_and_retries_it`
  stalls the check past its bound, then lets the retry through.
  `a_sidecar_restart_after_the_node_drops_a_host_path_is_refused_and_its_app_runs_on`
  crashes only the sidecar, checks the app was never touched and the
  sidecar shows `refused` with the reason, then crashes the app and checks
  its restart is refused. All four failed before the fix: the first two
  restarts came back `Running`, the stalled check waited out its stall, and
  the sidecar was created again. The review added four more:
  `a_sidecar_retry_while_its_first_host_path_check_is_stuck_starts_no_new_check`
  counts the blocking threads a stuck source gets (one, however many
  retries), `a_sidecar_whose_host_path_check_runs_out_of_time_is_retried_and_its_app_runs_on`
  checks a timeout is no refusal,
  `a_cancelled_sidecar_restart_that_comes_back_refused_leaves_its_instance_alone`
  crashes the app while its sidecar's refusal is on its way, and
  `an_adopted_instance_whose_record_names_no_host_paths_restarts_unchecked`
  pins the gap an in-place upgrade from 0.3.2 leaves.

None of those run runc. The first version said the runc half was
"exercised by `make test-linux`", and it wasn't: no Linux test ran a knob.
`runc_a_container_cannot_use_a_network_capability_or_make_device_nodes`
is the first, and it's the one that proved #1427 before we touched the
code. `runc_capability_knobs_work_only_where_the_container_owns_the_check`
is the second, and it ends by checking the parser agrees with the kernel.
Neither set a sysctl or passed a device, so the third,
`runc_sysctl_and_device_knobs_take_effect_inside_the_container` (#1316),
does both. It starts Alpine with `CAP_IPC_OWNER`, `net.core.somaxconn` at
4321, `kernel.shmmni` at 2345 and `/dev/fuse`, then reads each sysctl from
`/proc/sys` inside the container, opens the device read-write with the
shell's `exec 3<>/dev/fuse`, and checks the capability's bit in `CapEff`.
The values are ones no kernel picks by default, so reading them back
proves the knob, not the host. The two sysctls take different roads, the
node writing the network one and runc the IPC one, so the test checks each.
It ends by reading the host's own values again: a namespaced sysctl that
leaked would show there.

### Testing templates

([#1124](https://github.com/reliaburger/reliaburger/issues/1124)) Templates
are pure functions from text to config, so nearly all of their tests are
unit tests in `src/config/template/tests.rs`, with no node in sight:

- **Parsing**: both shapes of parameter, a `use` with typed values, a TOML
  and JSON round trip, and a table of malformed ones (an unknown type, a
  default of the wrong type, a misspelt key, no `body`, a `use` without
  `template`, a float value), each failing with its reason.
- **Expansion**: a `use` makes an ordinary app with its provenance and the
  default filled in; two uses make two apps; a body's jobs carry provenance
  too; a config with no templates comes out unchanged.
- **Injection**: `a_value_inside_quotes_is_escaped_so_it_cannot_add_tables`
  passes a value that closes its string and declares `[app.evil]`, and
  checks there's still one app, with the value intact in its environment.
  Its siblings check the other slots: a string outside quotes must be a
  plain key, a literal string refuses a quote, integers and booleans go
  anywhere, `$${` survives as `${` for a shell, comments are left alone, and
  a value that looks like a placeholder isn't expanded again.
- **Every refusal has a test**: an unknown template, an unknown parameter, a
  missing one, the wrong type, a clash with a declared app, two uses making
  one name, a nested template or `use`, a body with a policy in it, a
  placeholder no parameter resolves, bad names, and a body that isn't valid
  TOML. The ones whose wording matters compare the whole message.
- **Size** (#1425): `a_use_that_expands_past_the_limit_is_refused` turns
  about 20 KiB of input (2,048 placeholders and a 4 KiB value) into a
  refusal instead of 8 MiB; `uses_that_together_expand_past_the_total_are_refused`
  has five uses of about 3.5 MiB each, every one under the per-use cap, and
  checks the fifth is refused with the budget the first four left; and
  `a_use_under_the_limit_expands` checks the cap doesn't bite ordinary
  templates.
- **A property test**, `expansion_is_deterministic_and_leaves_no_placeholders`,
  generates names, counts, flags and strings full of quotes, backslashes,
  newlines and Unicode, puts them in a basic string, a multi-line string, a
  literal string, a command array and a bare position, and checks three
  things: expanding twice gives the same config, the rendered result holds no
  `${`, and every value comes back out of the parsed app exactly as it went
  in. That last one is the injection promise, stated as a property.

Around it:

- **The compiler** (`relish::compile::tests`): a template in one file serves
  a `use` in another, and the app takes the `use`'s directory namespace and
  `_defaults.toml`, under both duplicate policies; a template declared twice
  is refused, naming both files; an expanded app that collides with one in
  another file is refused even when `relish compile` would only warn.
- **Policies** (`policy::tests`): a `deny` matching `app.provenance.template`
  refuses a one-replica Postgres and passes a two-replica one; a `default`
  fills a field on an expanded app and keeps its provenance; and a default
  that tries to set `provenance` is refused at commit. A job policy matching
  `job.provenance.template` refuses a templated migration job pinned to
  `:latest`. `provenance_is_a_label_anyone_can_write` (#1430) pins down the
  limit: a policy that exempts template `approved` exempts a hand-written
  app claiming it and an app from a template the manifest declared itself. `app_fields_match_the_app_spec`
  failed the moment `provenance` joined `AppSpec`, which is the job it was
  written for.
- **Owners** (`bun::api::owner_tests`): a template whose body declares
  `owner = "${controller}"` is refused with a 403 for a human's token and
  committed for the controller's, and the stored app keeps its owner, its
  provenance and the field a policy default filled, with the declared spec
  holding the owner and provenance but not the filled field.
  `the_provenance_is_not_part_of_the_version` checks the rollout
  fingerprint, beside the test that does the same for `owner`.
- **Plan and diff**: an insta snapshot of `relish apply --dry-run` for two
  uses and a hand-written app, with a policy denying one of them, plus a
  check that the same apps planned against their own fingerprints are all
  unchanged. A `relish diff` test changes one parameter and expects a change
  to the app, not to a `use`.
- **The portable suite** (`tests/suite/templates.rs`): the config `relish
  apply` sends and the raw manifest both store one ordinary app, the same
  one, with its provenance; a policy refuses an expanded app with a 422 and
  writes nothing; a `use` that can't expand answers 400. And
  `repeated_syncs_of_a_templated_app_do_not_reapply_it` is #1118's diff-trap
  test for templates: a GitOps repository with the template in one file and
  the `use` in another syncs one app, then an unrelated app is added without
  touching it, then a comment-only commit changes nothing, and finally a
  changed parameter is exactly one modification.
- **Published manifests**: `documented_manifests` and `doc_snippets` now
  expand templates before they validate, the way `relish apply` does, so the
  manual's template and `examples/templates/container-postgres.toml` are
  checked like any other manifest. Before that change, the example's
  `use`-only shape would have been skipped as "not a workload" and never
  checked at all.

### Testing the controller contract

([#1125](https://github.com/reliaburger/reliaburger/issues/1125)) Each rule in
the owner table has a test at the level where it lives.

- **The pure rules** (`council::owner::tests`) walk the table: an unowned app
  is written, only the named token or an admin may declare an owner, an
  apply without the owner skips an owned app whoever sends it (even the owner:
  only a release clears it), a different owner is a 409 even for an admin,
  and the imperative changes need the owner or an admin.
- **The state machine** (`state_machine::tests`): an owned app refuses a write
  that drops or changes its owner and keeps the owner's spec; a release clears
  it and then an ordinary write applies; claiming doesn't clear a failed
  rollout; git can't declare an owner, and a claim takes the app out of the
  GitOps ownership set, so GitOps can't prune it afterwards.
- **Through the router** (`bun::api::owner_tests`), with a real council, a
  controller token scoped to `pg`, a human deployer and an admin: a re-apply
  skips the owned app with the note and still writes the rest of the file;
  the owner's writes go through; declaring someone else's name is a 403; a
  rival controller gets a 409; stop, delete (with or without `force`) and
  release are 409 for the human and allowed for the admin and the owner; a
  release hands the app back; the controller's token can't touch another
  namespace; and the desired-apps listing names the owner within the token's
  scope.
- **Job manifests** (`a_job_manifest_cant_take_an_owned_app`,
  `a_job_manifest_skips_an_owned_app`, #1429). A manifest with a `[job.*]`
  goes down a different path, `job_apply`, and the first cut forgot the
  owner check there: a deployer who added any job to a file could replace
  a controller's app, because the state machine's backstop only checks that
  a write keeps the stored owner, not who's asking. Now the same
  `skip_owned_apps` runs first. Declaring someone else's owner is a 403, a
  rival's is a 409, and a manifest that doesn't declare the owner deploys
  its jobs without the owned app.
- **GitOps** (`lettuce::diff::tests::diff_leaves_controller_owned_apps_alone`):
  git declaring a newer image doesn't update an owned app, and git dropping
  one GitOps wrote before the claim doesn't prune it.
- **Events** (`a_scoped_token_reads_only_its_own_namespaces_events`): a token
  scoped to `team-a` gets its own app's event and its namespace's, not
  `team-b`'s and not the cluster's.
- **Not a version** (`the_owner_is_not_part_of_the_version`): claiming leaves
  the rollout fingerprint alone.
- **Policies** (`a_policy_sees_the_owner`): `app.owner` is there to match on,
  and `every_kind_of_bad_default_is_refused_at_commit` refuses a default that
  sets it.
- **The audit** (`the_audit_judges_a_controller_owned_app_as_its_controller`,
  `the_audit_reads_the_controllers_role_from_its_token`): `relish policy
  audit` judges an owned app as the controller's token, with that token's
  role, and falls back to the cluster's `audit` caller when the token is gone.
- **The JSON** (`bun::api::contract_tests`): one snapshot per shape. A failure
  here means the wire format changed; the diff `insta` prints is the change.
- **The example** (`tests/suite/controller_example.rs`): the decision rules on
  their own, then the controller against a real council over HTTP. It starts
  and claims `db-a`, an admin's re-apply of `db-a` is skipped, and since
  nothing runs in the test, the second missed check fails over: `db-b` is
  applied and `db-a` deleted. A second test points the controller at another
  namespace and gets a 403.

  A third, `the_example_controller_leaves_a_ready_active_app_alone`, came
  later and the hard way. The controller counted an app's instances whose
  `state` was `running`. In 0.4.0 the health lifecycle (#634, chapter 1)
  moved that word to `runtime_state` and made `state` say `ready`, so the
  count was always zero. A healthy `db-a` looked down to the controller,
  which failed it over to `db-b` every `threshold` checks, then back. None of
  the tests saw it, because each one either had nothing running or stopped
  checking once the failover it expected had happened. The fix is one word,
  `ready`. The new test serves a ready `db-a` for more checks than the
  threshold and expects every one to wait. The exit test below now does the
  same on three nodes before it kills one.

### The exit test

([#1126](https://github.com/reliaburger/reliaburger/issues/1126),
[#1311](https://github.com/reliaburger/reliaburger/issues/1311)) The exit
test runs on the `make test-cluster` fixture in `tests/cluster_failover.rs`:
three nodes in one process, each a full node with gossip, Raft, the HTTP API,
the scheduler and a real agent, talking to each other over TCP on
localhost. It isn't three machines, and it doesn't run containers, which
matters for the third test.

- **The four policies through both front doors and a leader kill**
  (`the_platform_policies_hold_through_apply_gitops_and_a_leader_kill`).
  An admin applies `examples/policies/platform.toml` as published. Through
  `relish apply`, sent to a follower, which forwards it with the caller's
  token, each rule refuses its case with a 422 naming it, and a passing
  `prod` app is stored with `TEAM = "platform"` filled in and its declared
  spec kept beside it. Through GitOps, running on all three nodes as Bun
  runs it, one commit with three apps lands the one that passes and names
  `trusted-registries` and `no-latest` for the two that don't. Then the
  leader is killed twenty milliseconds into an apply of twenty apps. The new
  leader holds the same four policies at the same generation, refuses
  `:latest` through `relish apply`, refuses it again in the next GitOps
  commit, which its own loop picks up, and accepts the interrupted apply
  when it's sent again, every app with its team filled in.
- **Break-glass on three nodes**
  (`an_admin_removes_a_policy_that_denies_everything_through_any_node`,
  #1311's third item). A policy with `deny = "true"` for apps and jobs
  refuses a deployer's app, an admin's app and an admin's job. It doesn't
  refuse a policy write, because policies never judge policies. With the
  leader killed, a deployer's delete through a follower of the new leader
  gets a 403; an admin's succeeds, forwarded to the leader, and both
  survivors then hold the other policy and the app that now applies.
- **A template and a controller failing over**
  (`a_controller_fails_a_templated_database_pair_over_when_its_node_dies`).
  The nodes carry `rack=a`, `rack=b` and `rack=c`. The example controller,
  compiled into the test with `#[path]` and using nothing but HTTP and JSON,
  drives `examples/controller/postgres-pair.toml` with a token scoped to
  `pg`, with the platform policies in force. It starts `db-a`, pinned to rack
  `a`. When the node on rack `a` is killed, `db-a` has nowhere to run; after
  enough missed checks the controller applies `db-b`, which runs on rack `b`,
  and deletes `db-a`. The stored `db-b` carries the controller as owner, the
  template in its provenance and the team a policy filled in, because a
  controller's writes go through the same apply path as everyone's.

Two things here are stand-ins, and it's better to say so plainly. **Postgres
is a stand-in.** The fixture's nodes run each container's command as a host
process (`tests/support/host_containers.rs`) and pull nothing, and a host
process can't enforce a memory limit. So the test takes the published
template and changes three lines: its image becomes one from a trusted
registry with a command, its memory limit goes, and its port moves from
5432 to 6397, which a developer's own Postgres won't hold. The command was
`/bin/sleep 600` until 0.4.0. Then an app with a `port` and no `[health]`
became ready only once that port accepts a connection (#634), and a
stand-in that never listened never became ready, so the controller failed
it over while it was healthy. So it ran `python3 -m http.server` on its
port, until that failed every run on one Mac (#3042). The module's
`HTTPServer` looks up the name of the address it has bound, `127.0.0.1`,
before it calls `listen`. After a macOS upgrade, Homebrew's Python 3.13
took 35 seconds over that lookup on that machine, while the C library's
own `getnameinfo` answered at once. For those 35 seconds the port was bound
but not listening, so `db-a` wasn't ready, and seven checks two seconds
apart ran out first. The node log's `no wrapping IKM available` line looked
like the cause and wasn't: the fixture's nodes have no master key, so no
instance gets a workload certificate, on every host. Now the stand-in is a
one-line `socketserver.TCPServer`, which binds and listens without asking
DNS anything, and the test first checks, on a port of its own, that the
stand-in listens within five seconds, so a host like that fails with its
real cause. Everything else (the parameters, the rack placement, the owner) is
the published file. **The failover has no data.** The controller fails
over a cold standby, and the standby starts empty. A real database failover
streams the data ahead of time, promotes the standby and fences the old
primary, and that is the database's job and the controller author's, not the
contract's. What the test proves is the contract: a controller written
against the public API, scoped to one namespace, can see a member die and
bring up its replacement on another rack, with the cluster's policies
judging what it writes.

All three pass. The first run of the third failed, and taught us something.
The test checked every half second, with a threshold of three misses, and a
fresh app takes several seconds to be placed and started. So `db-a` counted
as failed before it ever ran, and the controller swapped the pair back and
forth every few seconds without either one running. The fix was to check
every two seconds with a threshold of seven, about the five-second checks
the example makes. The manual now says to keep the threshold times the
interval longer than an app takes to start.

The soak (#1311's first item): the V02 workload,
`scripts/release/sustained/soak-workloads.toml`, now carries
`soak-pinned-images` (a deny), `soak-memory-limits` (a warn) and
`soak-team` (a default). The harness applies the file at the start and at
every generation, including the rolling deploy it kills a node under, so
evaluation runs under faults. Each policy matches only workloads named
`soak-*`. A first draft denied any unpinned image anywhere, which would have
refused the catalogue pulse's `relish test` apps in their leased
namespaces: policies are cluster-wide, so a soak's policies need a `match`.
`tests/suite/platform_policies.rs` checks offline that the three admit every
soak app and job, as the harness writes the file, and that the warn and the
default fire on every soak app, so every apply exercises them. The checker,
`sustained_check.py`, reads `relish policy list` after the first apply and in
every snapshot, and fails on a policy that's gone or changed, or a policy
generation that went backwards. The agent-loop turn budget check is
untouched: it already judges every turn, whatever caused it, and
`test_the_turn_budget_is_still_judged_with_the_policies_in_force` checks it
still fails a slow turn in a snapshot where the policies are in force. No
soak has run with the policies yet; the next V02 tier is the first.

The bench (#1311's second item), run once on the release laptop
([record](../qualification/2026-10-24-policy-evaluation-bench.md)):

| Policies in force | Compile the set (per apply) | Judge one app |
|------------------:|----------------------------:|--------------:|
| 10 | 1.21 ms | 69 µs |
| 100 | 11.5 ms | 248 µs |
| 1,000 | 115 ms | 2.06 ms |

Both grow linearly: about 115 µs per policy to compile, and about 2 µs
per policy for each app judged. At the tens of policies we expect, policy
adds well under a millisecond per app. At 1,000, one app's apply pays about
117 ms, nearly all of it compiling, because compiling repeats every commit
check. GitOps already keeps its compiled set while the generation holds;
`relish apply` could do the same if anyone ever runs a thousand policies.
The laptop was shared with other builds during the run, so these are upper
bounds for it, not a quiet baseline.

## Lessons

We wrote one lesson before the code, because Kubernetes paid for it so we
don't have to: the cost of an extension point isn't in what it lets people
do. It's in what it can stop the cluster from doing when it breaks. Keep
extensions in-process, bounded and off the state machine, and most of that
cost goes away. The exit test is where we checked it: a policy that denies
everything was removed through a follower of a leader that had just taken
over, and a leader killed mid-apply handed over the same policies at the
same generation.

A few more came from building it.

- **The obvious rule is often the wrong rule.** `endsWith(':latest')` reads
  like "no `:latest`" and lets an untagged image through. A registry prefix
  without its trailing `/` lets a look-alike host through. Publishing a
  tested file of policies is worth more than a page of advice, which is why
  `examples/policies/platform.toml` has a table of cases behind it.
- **Policies are cluster-wide, so scope them.** The first draft of the soak's
  deny would have refused the apps the soak's own catalogue pulse deploys.
  A `match` costs one line.
- **A controller's patience must outlast placement.** Our first cluster run
  failed a healthy pair back and forth because three quick checks were
  shorter than an app takes to start. The contract can't know how long your
  apps take; the controller has to.
- **Measure before optimising.** We expected judging to dominate. It's
  compiling, and only at sizes nobody has asked for yet, so it stays a note
  rather than a cache.
