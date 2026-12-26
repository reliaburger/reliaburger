# Reliaburger: The Batteries-Included Container Orchestrator

**A whitepaper on the design, architecture, and vision for Reliaburger, a radically simplified container orchestration platform written in Rust.**

**Version 0.4.1, December 2026**

---

## The Reliaburger Manifesto

We believe that:

1. Running workloads in production should not require a PhD in distributed systems.
2. The tools you use to deploy your code should be simpler than the code itself.
3. Batteries should be included, not sold separately.
4. A cluster of machines should be as easy to manage as a single machine.
5. Every node starts equal. Roles are earned dynamically, not assigned statically.
6. Your apps should keep running even when the control plane has a bad day.
7. The state of your cluster should be recoverable from the cluster itself.
8. Configuration should be measured in lines, not pages.
9. The default experience should be production-ready, not a starting point for further assembly.
10. Open source means open source. No bait-and-switch. No relicensing.
11. Trust comes from scrutiny anyone can repeat, not from how many people run the code.

---

## Table of Contents

- [1. Vision & Problem Statement](#1-vision--problem-statement)
- [2. Design Goals](#2-design-goals)
- [3. Design Principles](#3-design-principles)
- [4. Naming Conventions](#4-naming-conventions)
- [5. Core Concepts](#5-core-concepts)
- [6. Node Configuration (Getting Started)](#6-node-configuration-getting-started)
- [7. Cluster Architecture](#7-cluster-architecture)
- [8. Leader Election & State Management](#8-leader-election--state-management)
- [9. Networking](#9-networking)
- [10. Service Discovery (Onion)](#10-service-discovery-onion)
- [11. Security](#11-security)
- [12. Built-In Image Registry (Pickle)](#12-built-in-image-registry-pickle)
- [13. Deployments & Rollouts](#13-deployments--rollouts)
- [14. GitOps](#14-gitops)
- [15. Observability](#15-observability)
- [16. Debugging & Tooling (Relish)](#16-debugging--tooling-relish)
- [17. Built for Humans and Their Agents](#17-built-for-humans-and-their-agents)
- [18. Process Workloads (Non-Container)](#18-process-workloads-non-container)
- [19. Fault Injection (Smoker)](#19-fault-injection-smoker)
- [20. Testing & Benchmarks](#20-testing--benchmarks)
- [21. Self-Upgrades](#21-self-upgrades)
- [22. Multi-Cluster (Franchise)](#22-multi-cluster-franchise)
- [23. What's Deliberately Not Included](#23-whats-deliberately-not-included)
- [24. Comparison Matrix](#24-comparison-matrix)
- [25. Licensing](#25-licensing)
- [26. Questions & Answers](#26-questions--answers)

---

## 1. Vision & Problem Statement

### The Complexity Crisis

Kubernetes has become the de facto standard for container orchestration, commanding over 80% market share. Yet its own users consistently identify complexity as their biggest challenge. Industry surveys paint a clear picture:

- 4 in 5 production Kubernetes users say it is more complex than any other technology they use (Spectro Cloud, 2022).
- 48% of users struggle to choose which infrastructure components to use, up from 29% the previous year (Spectro Cloud, 2024).
- 57% of users cite the steep learning curve as their top challenge (Civo Developer Survey).
- 57% of respondents report their Kubernetes infrastructure consists of more than 11 distinct software elements (Spectro Cloud, 2024).
- 91% of enterprises running Kubernetes have over 1,000 employees, so smaller teams are disproportionately burdened by the complexity.

Before deploying a single container to production on Kubernetes, you typically need to install and configure:

- A Kubernetes distribution
- A CNI plugin (Flannel, Calico, or Cilium)
- An ingress controller (nginx, Traefik, or HAProxy)
- cert-manager for TLS certificates
- Prometheus for metrics
- Grafana for dashboards
- Loki or Elasticsearch for logs
- ArgoCD or Flux for GitOps
- A container registry (Harbor, Artifactory, or a cloud provider's offering)

That's eight separate systems (on top of Kubernetes itself) to install, configure, monitor, and keep compatible with each other.

### Lightweight Distributions Don't Solve This

K3s, k0s, and MicroK8s make Kubernetes smaller. They reduce binary size and resource footprint. But they maintain full API compatibility with upstream Kubernetes, which means they inherit all of its conceptual complexity. You still need to understand Pods, Deployments, ReplicaSets, Services, Endpoints, Ingresses, ConfigMaps, Secrets, PersistentVolumeClaims, StatefulSets, DaemonSets, CRDs, RBAC, NetworkPolicies, and dozens of other resource types. The YAML is the same. The learning curve is the same. The ecosystem sprawl is the same.

### Popularity Stopped Being a Security Model

For a long time we judged how safe infrastructure software was by how many people ran it. "Given enough eyeballs, all bugs are shallow", as [Linus's Law](https://en.wikipedia.org/wiki/Linus%27s_law) puts it, so the popular project was the safe bet. It was never as true as it sounded. [Heartbleed](https://heartbleed.com/) sat in OpenSSL, under much of the internet's TLS, for over two years. [Log4Shell](https://www.cisa.gov/news-events/news/apache-log4j-vulnerability-guidance) was in every Log4j from 2.0-beta9 to 2.14.1. The [xz backdoor](https://www.openwall.com/lists/oss-security/2024/03/29/4) was caught because one engineer wondered why ssh logins were using so much CPU, in a project its maintainer called ["an unpaid hobby project"](https://research.swtch.com/xz-timeline).

In 2026 the heuristic stopped working altogether, because finding bugs became cheap, and the CVE count shows it. 2025 ended at a record 48,185 CVEs by Jerry Gamblin's count ([via Trend Micro](https://www.trendmicro.com/es_mx/research/26/g/making-sense-of-the-vulnpocalypse.html)). 2026 then crossed 1,000 a week for the first time in March ([Gamblin](https://jgamblin.github.io/FirstForecast/)), and by RuntimeWire's count of the NVD API, January to October 2026 brought 92,319 CVEs against 41,213 in the same months of 2025, with 17,481 in October alone against 4,389 a year earlier ([RuntimeWire](https://runtimewire.com/article/nvd-recorded-2-24-times-as-many-cves-from-january-through-october-as-in-the-same)). The Linux kernel's own CNA published 5,683 CVEs in all of 2025 and 8,311 in 2026 by 7 November, peaking at 2,118 in September, by Linux CVE Tracker's count from NVD ([2025](https://linuxcvetracker.com/cve-statistics/2025/), [2026](https://linuxcvetracker.com/cve-statistics/2026/)). Those are third parties' counts of public data, and the causes are mixed: Trend Micro names AI-assisted discovery as one of three drivers, beside changes in reporting and sheer product sprawl, and in May Gamblin put AI-discovered CVEs at under 1% of the total. But the AI-found share is the part that's growing. In November OpenAI reported that one run of an unreleased model built working root exploits for 948 distinct Linux kernel bugs, for about $1.2 million in API credits ([OpenAI](https://openai.com/index/a-thousand-fewer-paths-to-root/), [SecurityWeek](https://www.securityweek.com/ai-agents-got-root-on-linux-via-948-kernel-flaws-in-openai-research/)), and Anthropic's Mythos Preview scanned more than 1,000 open-source projects and estimated 6,202 high- or critical-severity vulnerabilities among them ([Anthropic](https://www.anthropic.com/research/glasswing-initial-update)). Popularity used to mean more people looking. Now machines look at popular code at industrial scale, defenders and attackers alike, and they find bugs faster than most teams can upgrade.

So we don't ask you to trust Reliaburger because many people run it. Few do yet. We ask you to trust it because anyone can check it, any model can read it, and a fix reaches every node in one upgrade. That's a design goal (§2), and it's one of the main reasons the project exists.

### The Opportunity

There's a large and growing market of teams who need more than Docker Compose (which doesn't do multi-node or rolling deploys) but far less than Kubernetes. These teams typically have 2-200 nodes, run web applications and APIs behind load balancers, and want their containers running reliably without dedicating a full-time platform engineering team to the task.

Reliaburger is built for these teams. It's one node agent (`bun`) and one CLI (`relish`), and the agent includes everything you need to run containers: scheduling, networking, ingress with built-in TLS (from the cluster's own CA, your certificate or, from 0.4.0, an automatic ACME certificate, [#1667](https://github.com/reliaburger/reliaburger/issues/1667)), service discovery, a container image registry, log collection, metrics and dashboards, GitOps, and a web UI. No plugins. No ecosystem to assemble. No YAML to wrestle. Until 1.0.0, though, it's good enough for home labs and dev clusters, not production.

The architecture is designed for 10,000 nodes to provide headroom, but the primary audience is teams with 2-200 nodes who benefit from a single, well-tested architecture rather than separate solutions for small and large clusters. Those are design targets, not measurements: every release is soaked on three nodes, and the [hollow-node record](qualification/2026-10-28-hollow-nodes.md) found limits at 500 and 1,000 nodes ([#1411](https://github.com/reliaburger/reliaburger/issues/1411), [#1412](https://github.com/reliaburger/reliaburger/issues/1412), [#1413](https://github.com/reliaburger/reliaburger/issues/1413)). 0.3.4 and 0.3.5 fixed those three: on v0.3.5, 1,000 simulated nodes joined in about 37 s and small applies took 15 ms at the median and 40 ms at p99 (hollow nodes on one Mac, 4 December 2026) ([record](qualification/2026-12-01-v0.3.5-hollow-nodes-1000.md)), but the leader's tail is still slow ([#2633](https://github.com/reliaburger/reliaburger/issues/2633)).

More and more of those teams work with an LLM agent beside them. From 0.2.7 Reliaburger is built for both: every `relish` carries its own source, so an agent can trace a bug to the exact function, prove a fix on a throwaway cluster and draft a report for a human to post, and because releases come in days and upgrades take one command, the fix comes back to the team quickly. Section 17 describes that loop.

The same gap exists for AI work, and it's wider. A team with 8 to 256 GPUs that wants to serve models, fine-tune them and run the product around them has two incumbents. On Kubernetes, serving one model well takes a dozen or more extra projects: a GPU operator, a gang scheduler, an inference gateway, an autoscaler, a model cache. Slurm doesn't run services at all. Reliaburger plans to serve that team from the same single binary: GPUs as first-class devices, model serving, multi-node groups and fair sharing of a cluster between teams. None of it ships yet; the [release order](roadmap.md#releases-after-010) says when each part is due, and the [LLM workloads research](plans/2026-10-11-research-llm-workloads.md) says why.

---

## 2. Design Goals

### Trust from Scrutiny, Not Popularity

One goal comes before the numbers. If bugs are now found by machines at the scale §1 describes, an orchestrator is only as safe as three things: how quickly a fix reaches every node, how easily anyone can check the code, and how little code there is to check. Reliaburger is built around all three. Each part below says what exists and what doesn't yet.

**One thing to upgrade.** On Kubernetes a security fix lands in one of many places. The operating system, Kubernetes itself, etcd, containerd, the CNI, the ingress controller, cert-manager, Prometheus, Grafana, the log stack, Argo CD and the registry each ship on their own release cycle and publish their own advisories, so staying patched means tracking a dozen cycles, and one forgotten version is enough. Reliaburger compiles scheduling, ingress, the registry, metrics, logs, PKI, consensus and GitOps into `bun`, so a fix is a new `bun`, and `relish upgrade start` rolls it across the cluster: workers first, then council members one at a time, then the leader, each binary signature-checked, with automatic rollback (§21). `relish agent upgrade-check` says whether the cluster can take it now. The releases come quickly, twenty-two in the 67 days from 0.1.0 on 29 September to 0.3.5 on 4 December 2026 ([roadmap](roadmap.md#releases-after-010)). One advisory stream covers the whole platform, our own issues plus RustSec for the crates in `Cargo.lock`, and an advisory nobody has reviewed fails the dependency audit, and with it the release: 0.2.6's first candidate failed on one published against `arrow` that morning, and the second, with the fixed `arrow`, shipped ([release log](release-log.md#026-the-rest-of-the-evaluations-bugs-and-setup-over-ssh)). For contrast, Kubernetes's own [CVE feed](https://kubernetes.io/docs/reference/issues-security/official-cve-feed/) lists 95 CVEs from 2017 to 10 November 2026, 13 of them in 2026, and covers only what Kubernetes's security committee announces; one add-on, ingress-nginx, had a 9.8 [in March 2025](https://www.wiz.io/blog/ingress-nginx-kubernetes-vulnerabilities) that Wiz found in about 43% of cloud environments.

Since 0.3.0, "Bare metal in an hour", Reliaburger can own the operating system's cycle too. It ships an appliance image, our own mkosi build of Ubuntu 26.04, with `bun` as its only service, no SSH and no package manager, and a read-only, verified `/usr`. `relish netboot` installs it over the LAN, `relish image download` fetches each signed release and checks it, and `relish os upgrade` rolls the newest release, or one you name, across the cluster with A/B slots and a fallback boot ([appliance manual](manual/17_appliance.md), [design](design/appliance.md), [research](https://github.com/reliaburger/reliaburger/pull/218)). The weekly scheduled OS build (Mondays, 04:00 UTC) is on again from 0.3.5; until then each OS release was built by hand ([releasing](releasing.md#what-the-workflow-builds)). A Linux host you install yourself still patches its OS separately. Two smaller limits apply today: a person starts every upgrade (the cluster upgrades itself, but it doesn't decide to), and before 1.0 a release that changes a wire or storage format needs a fresh cluster rather than a rolling upgrade.

**Continuously scrutinised, by people and by models.** The code is Apache 2.0 (§25), and every release `relish` carries the exact source it was built from, identified by its SHA-256 (§17.3). `relish agent source` lets any agent search and read that code, and `relish agent patch` builds a fix, runs the tests and boots a throwaway cluster from it. That loop is measured: in 0.2.7's exit test Claude Code, holding a read-only token, found a bug we had planted in the source and patched it in 5 of 5 runs ([record](qualification/2026-11-06-v0.2.7-exit-test.md)). Machines check the code on a schedule: seventeen fuzz targets run nightly over the decoders that read untrusted bytes, mutation testing runs on every pull request that touches `src/` and weekly, and the RustSec dependency audit runs on every pull request and weekly. LLM agents have reviewed the code too, but only in audits someone starts, such as the one before 0.1.5 that ran three source-review agents in parallel and produced 28 issues ([record](qualification/2026-10-03-codebase-audit/README.md)). Continuous LLM scrutiny, a scheduled review of the whole code base whose findings are published as it runs, is a design goal for 1.0 ([#1840](https://github.com/reliaburger/reliaburger/issues/1840)). It isn't built yet.

**Ten times less code, counted the same way.** We counted Reliaburger and the Kubernetes projects that cover the same features with one tool and one set of rules: code lines of each project's main language, without blanks, comments, tests, vendored or marked-generated code, docs or examples ([record](qualification/2026-11-10-loc-comparison.md)). Reliaburger's `src/` is 202,730 lines of Rust. Kubernetes, etcd, containerd, CoreDNS, ingress-nginx, cert-manager, Prometheus, Alertmanager, Loki, Grafana's backend, Argo CD, distribution and Cilium, at their latest releases, are 2,134,280 lines of Go: 10.5 times as much. Leave out Cilium and Grafana, the two that do the most beyond Reliaburger, and it's 6.7 times. runc isn't in the comparison, because Reliaburger runs containers with it, and nor is Helm, which Reliaburger has no equivalent of. Those thirteen projects declare 698 distinct direct Go module dependencies and 1,194 in all. On 20 November 2026 Reliaburger had 69 direct dependencies, plus the two optional eBPF crates (`aya` and `aya-log`) a Linux build can turn on, and 529 other crate versions in all (`cargo tree -e normal --target x86_64-unknown-linux-gnu`); the count moves as crates come and go. Lines aren't bugs, Go is wordier than Rust, and the Kubernetes side does things Reliaburger doesn't (the record lists them). The evidence for why less code in Rust helps is narrower than "fewer lines, fewer bugs": in Android, vulnerabilities concentrate in new and recently changed code, and memory-safety vulnerabilities per line of Rust ran about a thousand times lower than in C and C++ ([Google, 2024](https://security.googleblog.com/2024/09/eliminating-memory-safety-vulnerabilities-Android.html), [Google, 2025](https://security.googleblog.com/2025/11/rust-in-android-move-fast-fix-things.html)).

**What this doesn't cover.** One binary is also one target: a bug in `bun` is on every node at once. On a Linux host you install yourself, rather than the appliance image, the OS patches separately: a node needs the kernel, glibc and packages such as `runc` and `nftables` (§3.1), and the [runc container escapes of November 2025](https://www.openwall.com/lists/oss-security/2025/11/05/3) would have reached a Reliaburger node through them too. And the crates inside the binary bring their own advisories: on 26 October 2026 RustSec published 13 against one compression crate, which 0.2.3 shipped with under a dated, reviewed exception ([record](qualification/2026-10-26-dependency-exceptions.md)).

### Quantitative Targets

Reliaburger is designed to meet the following quantitative targets. These engineering constraints inform every architectural decision in this document. A target isn't a result: the last column says which ones a release has measured, and links the record in [`qualification/`](qualification/). Everything marked "Target (unmeasured)" is a design goal no release has checked yet.

| Target | Value | Measured |
|--------|-------|----------|
| Maximum nodes per cluster | 10,000 | Target (unmeasured). Only simulated gossip membership has run at this size (`tests/gossip_10k.rs`); every node still reports to the leader directly (§8.1) |
| Maximum apps per node | 500 | Target (unmeasured) |
| Job scheduling throughput | 100,000,000 jobs per day (~1,160 per second sustained) | Met on a three-VM laptop cluster: 12 hours with apps and faults at 4,600 accepted a second ([record](qualification/2026-10-17-v0.2.0-job-qualification.md), [#668](https://github.com/reliaburger/reliaburger/issues/668)). The 0.2.8 day run accepted 2,649,391,295 no-op host-job tasks in 24 hours on three VMs ([record](qualification/2026-11-14-v0.2.8-memory-run.md)). Per-job overhead of each runtime on one small VM: [timed job scenarios](qualification/2026-10-09-timed-job-scenarios/README.md) |
| Leader election time | < 5 seconds | Target (unmeasured) |
| Time to full operability after leader loss | < 20 seconds (5s election + 15s learning period) | Target (unmeasured) |
| State reconstruction time (cold start, full cluster) | < 30 seconds | Target (unmeasured) |
| Time from bare metal to first deploy | < 5 minutes | Laptop quickstart only: 178 s and 282 s from the first `curl` to a ready three-node cluster on Apple silicon ([record](qualification/2026-09-27-v0.1.0-release-closure.md#how-it-ended)), and a median of 84.8 s (x86_64) and 83.2 s (arm64) on clean Linux hosts with the published 0.2.8 ([V04 record](qualification/2026-11-12-v04-cold-installs-linux.md)). Bare metal: three Dell Wyse 3040s went from power-on to a working cluster in at most 17 minutes on a lab build of the 0.3.5 train, over this target; first deploy not timed ([Wyse record](qualification/2026-11-20-wyse-3040.md)) |
| Cold start (new node joins and accepts work) | < 60 seconds | Target (unmeasured) |
| Image distribution to N total copies (default 2: the pusher plus one peer) | < 30 seconds per layer (replicated asynchronously by the leader's heal loop) | Target (unmeasured) |
| Idle node memory | No target | 63 MiB RSS for a single-node cluster, 48 MiB standalone, on macOS on the 0.2.0 development build ([record](qualification/2026-10-11-idle-node-memory.md), Q15); Linux unmeasured with nothing deployed, 110 to 122 MiB with one small app on 0.3.5's lite profile (Q15) |
| GPU scheduling | First-class resource: whole devices, allocated by identity and topology | Planned for 1.1.0 ([#359](https://github.com/reliaburger/reliaburger/issues/359)); not in the binary |
| Faulty GPU detected and its node cordoned | < 2 minutes | Planned for 1.1.0; not in the binary |
| Multi-node group restarted on a spare node after losing a node | < 5 minutes | Planned for 1.3.0; not in the binary |
| Minimum kernel version | Linux 5.8+ (for eBPF CO-RE, BTF, BPF_LINK support and the boot-time clock helper) | Requirement |
| cgroup version | v2 (required for eBPF service discovery and resource isolation) | Requirement |

> **Note on leader election time:** The < 5 second target measures the Raft election itself. The subsequent learning period (up to 15 seconds) runs before the new leader places new work. Total time to full operability after leader loss is < 20 seconds. The data plane is unaffected throughout.

**10,000 nodes per cluster** demands that the coordination layer never require all-to-all communication. The two-layer architecture (Mustard gossip for all nodes, Raft for a small council) is a direct consequence of this target. Raft doesn't scale beyond single digits; gossip scales to tens of thousands.

**500 apps per node** demands that the Bun agent, Onion eBPF service map, Ketchup log collector, and Mayo metrics store all have sub-millisecond per-app overhead. Rust's zero-cost abstractions and lack of garbage collection pauses make this achievable in a way that a garbage-collected runtime would struggle to match at the tail.

**100 million jobs per day** demands a scheduler (Meat) that can make placement decisions at high throughput without becoming a bottleneck. At a sustained rate, this is over a thousand jobs dispatched per second. The design implications (batch scheduling, delegated execution, and asynchronous reporting) are detailed in [design/scheduler-meat.md](design/scheduler-meat.md).

**GPU as a first-class schedulable resource** means that AI/ML workloads aren't a day-two feature. This is a target, not current behaviour: no release allocates a GPU. Today the Bun agent detects NVIDIA GPUs at startup (it probes `/dev/nvidia0` and parses `nvidia-smi`, so no vendor library is linked into the binary) and refuses a workload that asks for more cards than the node has, or any card when GPU support is off. Nothing passes `/dev/nvidia*` into a container yet, and the count doesn't reach the cluster scheduler, so `relish apply` refuses any `gpu` above 0 and the agent refuses one too, rather than start a workload without its device. Propagating GPU capacity (backlog item F01, [#359](https://github.com/reliaburger/reliaburger/issues/359)), assigning devices by identity and topology, and injecting them into the container through the Container Device Interface (CDI) are planned for 1.1.0, together with GPU health checks and per-container GPU metrics (see [design/agent-bun.md](design/agent-bun.md) §5.4 for the original device design). Model serving, multi-node groups and fair share follow in 1.2.0, 1.3.0 and after ([roadmap](roadmap.md#releases-after-010)).

**A faulty GPU detected and cordoned within two minutes** is the bar GPU clouds are now graded on ([ClusterMAX](https://newsletter.semianalysis.com/p/clustermax-30-the-industry-standard)). Hardware fails constantly at scale: Meta's Llama 3 run on 16,000 GPUs saw 419 unexpected interruptions in 54 days, most of them GPUs and their memory ([paper](https://arxiv.org/html/2407.21783)). The target is planned for 1.1.0 and unmeasured.

**A multi-node group restarted on a spare within five minutes** is what keeps a training run's lost work bounded without a human: diagnose, cordon, resume from the latest checkpoint. It's planned for 1.3.0 and unmeasured.

**Recovery from the loss of any single node, the leader, or the entire council** means that none of these failures interrupts the data plane. Applications continue running when the control plane is unavailable. Losing a node, the leader or a minority of council voters heals without an operator. Losing the whole council is the exception: an operator restores the desired state from a sealed backup (§8.3), because that recovery throws away Raft history and a human should choose which backup wins.

---

## 3. Design Principles

### 3.1 One Agent, Batteries Included

Reliaburger ships as two binaries: `bun`, the node agent, and `relish`, the CLI. Every component of a node (the scheduler, ingress proxy, image registry, metrics store, log collector, GitOps engine, eBPF service discovery, and web UI) is compiled into `bun`. There's no separate control-plane binary and no plugin to pick, and the two binaries come from one release, so there's no compatibility matrix between components.

The binaries aren't static. Release builds link glibc (`*-linux-gnu`), and a Linux node needs a few host packages: `runc`, `uidmap`, `iptables`, `iproute2`, `nftables` and `btrfs-progs` (the [Linux servers guide](linux-servers.md#1-prerequisites-and-network-requirements) installs them). Static musl builds are planned ([#1774](https://github.com/reliaburger/reliaburger/issues/1774)).

### 3.2 Apps, Not Pods

The unit of deployment is an **App**, not a Pod/Deployment/Service triple. At its simplest, an App is an image, a replica count, and a port: three lines of TOML. A single App resource replaces the Kubernetes concepts of Deployment, ReplicaSet, Service, Ingress, HorizontalPodAutoscaler, DaemonSet, and node affinity rules. Optional inline sections (placement constraints, autoscaling, firewall, identity, deploy strategy) add capabilities that would otherwise require separate Kubernetes resources, but the minimal definition stays minimal.

### 3.3 Convention Over Configuration

Sensible defaults everywhere, with security-sensitive choices left explicit. An ingress route is plain HTTP unless it selects `tls = "cluster"` (the cluster's Ingress CA) or `tls = "explicit"` (an operator-supplied certificate and key). Since 0.4.0, `tls = "acme"` gets a publicly trusted certificate from an ACME CA such as Let's Encrypt ([#1667](https://github.com/reliaburger/reliaburger/issues/1667)); `auto` is rejected rather than quietly weakening the route. Health checks use sane timeouts. Rolling deploys are the default strategy. Log collection is on by default. Reliaburger collects metrics automatically. Configuration is for overriding defaults, not for bootstrapping basic functionality.

### 3.4 Homogeneous Nodes

Every node in the cluster runs the same binary with the same capabilities. There's no separate "server" binary, no "agent" binary, and no installation-time role assignment. Nodes are *structurally* homogeneous. They are *functionally* differentiated at runtime: the cluster elects leaders, selects council members based on stability, and assigns coordination duties dynamically. Operators can tune node behaviour (disabling ingress on GPU-heavy compute nodes, reserving resources for council duties via `node.toml`) without this constituting a distinct "node type." The same binary, the same join process, and any node can assume any role if the cluster needs it to. Adding capacity means adding machines, not deciding what kind of machine to add.

### 3.5 Configuration at Scale

A single TOML file works for small deployments, but teams with dozens of apps need structure. Reliaburger supports both models: single-file mode (everything in one file) and directory mode (split across multiple `.toml` files with a `_defaults.toml` for shared values). `relish fmt` formats files and `relish lint` validates them.

### 3.6 Familiar but Not Compatible

Reliaburger uses TOML for configuration, chosen for its unambiguous type system (no YAML "Norway problem" where `NO` becomes a boolean), no significant whitespace, and alignment with the Rust ecosystem (`Cargo.toml`). It draws on concepts familiar to anyone who has used Docker, Kubernetes, or Nomad. But it isn't API-compatible with any of them. Full compatibility would inherit the complexity that Reliaburger exists to eliminate. Migration tooling bridges the gap in both directions: `relish import` converts Kubernetes YAML into Reliaburger TOML (with warnings for unsupported features), and `relish export` generates standard Kubernetes manifests from Reliaburger configuration. These are migration tools, not runtime interfaces.

### 3.7 Written in Rust

The entire system is implemented in Rust. This provides memory safety without garbage collection, predictable low-latency performance, small binary size, and minimal resource overhead, all qualities that matter for an always-on infrastructure component, especially in resource-constrained and edge environments.

---

## 4. Naming Conventions

Every component in the Reliaburger system is named after a burger part.

| Component | Name | Role |
|-----------|------|------|
| Project | **Reliaburger** | The product |
| Agent/daemon | **Bun** | Runs on every node; holds everything together |
| Scheduler | **Meat** | The core scheduling engine |
| Container runtime interface | **Grill** | Where containers get cooked |
| Image registry | **Pickle** | Preserved image layers, distributed across the cluster |
| Gossip protocol layer | **Mustard** | Spreads information everywhere |
| Log collector | **Ketchup** | Captures and stores application logs |
| Metrics store / TSDB | **Mayo** | Smooth, rich metrics coating everything |
| GitOps engine | **Lettuce** | Fresh layers from git |
| Security / mTLS / identity | **Sesame** | Seeds on top; "open sesame" for access |
| Service discovery (eBPF) | **Onion** | Invisible layers beneath the surface |
| Web UI | **Brioche** | The fancy presentation layer |
| Ingress / reverse proxy | **Wrapper** | The external-facing boundary |
| CLI + terminal UI | **Relish** | How you interact with the system |
| Fault injection engine | **Smoker** | Adds smoke to the grill to stress-test the meat |

---

## 5. Core Concepts

Reliaburger defines seven workload resource types today, plus `[build.*]` for in-cluster image builds (§5.2). Two more are planned: Group (§5.8, 1.3.0) for multi-node work and Queue (§5.9, after 1.3.0) for sharing a cluster between teams. A Model shorthand (§5.10, 1.2.0) expands to an App rather than adding a type. Every production workload can be expressed using a combination of these types.

### 5.1 App

An App is a long-running process with replicas, replacing the seven Kubernetes resource types described in Section 3.2.

```toml
[app.web]
image = "myapp:v1.4.2"
replicas = 3
port = 8080
memory = "128Mi-512Mi"
cpu = "100m-500m"

[app.web.health]
path = "/healthz"

[app.web.ingress]
host = "myapp.com"
tls = "cluster"  # certificate from the cluster's Ingress CA; omit for plain HTTP
```

**Replica modes:** `replicas = 3` places exactly 3 instances across available nodes. `replicas = "*"` runs one instance on every node (daemon mode). An App with a volume becomes stateful. GPU allocation (`gpu = 1`) is planned ([#359](https://github.com/reliaburger/reliaburger/issues/359)): no release passes a device into the container yet, so `gpu` above 0 is refused (§2). An App with `exec` instead of `image` runs a host binary as a process workload (see Section 18).

**Autoscaling:** Apps can declare an autoscale block to adjust replicas based on observed metrics:

```toml
[app.web]
image = "nginx:alpine"

[app.web.autoscale]
min = 2
max = 10
metric = "cpu"
target = "70%"
```

`metric` is `"cpu"` or `"memory"`, and `target` is utilisation of each replica's request, the Kubernetes HPA convention (an app with no CPU request is measured against one core; memory scaling requires a memory request). `min` must be at least 1: there's no scale-to-zero, because an app with no replicas reports no CPU or memory to scale back up on. The leader makes scaling decisions locally based on the per-instance CPU and memory Mayo records. The Lettuce GitOps engine treats autoscaler adjustments as runtime overrides (see Section 14).

CPU is the wrong signal for an inference server, which keeps its GPU busy whenever it's batching, whatever the load. Planned for 1.2.0: the metrics every inference engine already exports (queue depth, KV-cache use, running requests and latency) as autoscaling signals, and `min = 0` for models, with Wrapper holding requests while the first replica starts.

**Init containers:** Apps support init containers via an `[[app.web.init]]` block that runs before the main container starts, meant for database migrations, config generation, or dependency checks. Each init container runs its own `image` (or the app's, when it names none), trust-checked and pinned to a digest like the app's, with the app's environment (secrets decrypted) and the app's volume and config-file mounts.

**Placement constraints:** Nodes carry labels (configured in `node.toml`). Apps can use `required` labels (hard constraints) and `preferred` labels (soft constraints) to control placement. Among the nodes that qualify, an app's replicas go to the nodes running fewest of them, and then by default to the emptiest node, as Kubernetes does; `strategy = "pack"` prefers the fullest instead (0.3.6, [#2859](https://github.com/reliaburger/reliaburger/issues/2859)).

```toml
[app.web]
image = "nginx:alpine"

[app.web.placement]
required = ["region=us-east"]
preferred = ["ssd=true"]
```

> For scheduling algorithm details, see [design/scheduler-meat.md](design/scheduler-meat.md).

### 5.2 Job

A Job is a run-to-completion task, either on-demand or scheduled, replacing Kubernetes Job and CronJob. Jobs can run inside a container or as a host process (`exec`/`script`).

```toml
[job.db-migrate]
image = "myapp:v1.4.2"
command = ["npm", "run", "migrate"]
run_before = ["app.api"]

[app.api]
image = "myapp:v1.4.2"

[job.cleanup]
image = "cleanup:latest"
schedule = "0 3 * * *"
```

**Common execution lifecycle (since 0.2.0):** A definition describes work;
a run fixes its revision and trigger. A singleton is an indexed run with count
one. Manual jobs, arrays, cron and deployment hooks share placement, node-local
CPU/memory admission, owned attempts, cancellation and durable results. The
leader grants chunks of indexes; workers start each attempt when its actual
request fits beside applications. A chunk of 1,000 isn't 1,000 simultaneously
reserved jobs. Mixed manifests group distinct resource profiles.

Cron claims a UTC minute and creates its run in one durable transaction. Default
overlap is forbidden and missed minutes are skipped; clock rollback and leader
changes can't replay claimed occurrences. Deployment intent pins hook results
and gates app publication on accepted success. Standalone operation persists
the same state before acknowledging work.

Known failures follow the run's attempt policy. Ordinary jobs and hooks keep an
unknown outcome owned until a user acknowledges replay; bulk work can opt into
at-least-once retry. Neither policy promises exactly-once external effects.
Encrypted templates and authorised scripts retain namespace and host-execution
checks. Bounded summaries, accepted rates, backlog, duration histograms and
selected result pages replace listing millions of jobs. Each definition keeps
its last ten outcomes after the runs' detail is pruned, every node exports job
counters and duration histograms labelled only by namespace, definition,
profile and node, and the leader records one event per run (never per task),
sending failed and unknown-outcome runs to the alert webhooks. 0.2.0 met the
100M-a-day target: 12 hours with apps and faults at 4,600 accepted a second on
three laptop VMs ([record](qualification/2026-10-17-v0.2.0-job-qualification.md)).
Later day runs went further with no-op host jobs: 1.81 billion in one real day on
0.2.3 ([record](qualification/2026-10-28-v0.2.3-day-run.md)) and 2.65 billion on
0.2.8 ([record](qualification/2026-11-14-v0.2.8-memory-run.md)). Those count jobs
that do nothing, so container launch cost, resource demand, storage and service
quality still decide what a particular cluster sustains. See the
[job manual](manual/14_batch-jobs.md).

**Dependencies (planned, after 1.3.0):** an `after` key makes one job wait for another: for all of it, element by element (task *i* after task *i*), or for a share of its tasks to succeed. The condition is stored on the job definition and evaluated against compact index sets, not as per-task edges, so a 16-million-task pipeline costs no more Raft state than two arrays. There's no DAG language: full workflows stay in Airflow or Nextflow, which drive Reliaburger through a Python client and their own provider and executor (see §23).

<!-- snippet: planned #1238 -->
```toml
[job.embed]
image = "embed:v1"
count = 100000
after = { job = "shard", each = true }

[job.index]
image = "index:v1"
after = { job = "embed", min_success = "95%" }
```

**Image builds:** `relish build` builds container images from `[build.*]` declarations and pushes them to Pickle. A `destination` field (a `pickle://` reference) scopes registry access. This is a manual build path; Lettuce does not dispatch build jobs or inject `${GIT_SHA}` into their tags.

> For batch scheduling and build job details, see [design/scheduler-meat.md](design/scheduler-meat.md) and [design/registry-pickle.md](design/registry-pickle.md).

### 5.3 Secret

Reliaburger stores secrets encrypted in git using asymmetric encryption (age). The cluster's public key is distributed freely; only the cluster holds the private key. Developers can encrypt secrets offline without cluster access.

```toml
[app.api]
image = "ghcr.io/example/api:1.4.2"

[app.api.env]
DATABASE_URL = "ENC[AGE:YWdlLWVuY3J5cHRpb24...]"
NODE_ENV = "production"
```

`relish secret rotate` handles key rotation of the cluster-wide keypair with graceful transition periods (both old and new ciphertexts decrypt during the overlap).

**Namespace-scoped keypairs:** `secret_key = true` on a `[namespace.*]` gives that namespace its own age keypair. The leader generates it, re-seals the namespace's existing secrets to it, and from then on its values decrypt only with the namespace's keys. Every node still holds the cluster master key that wraps those keys, so the boundary holds against other tenants' tokens and workloads, not against a compromised node (see the [security manual](manual/10_security.md)).

> For encryption implementation details, see [design/security-sesame.md](design/security-sesame.md).

### 5.4 ConfigFile

A free-text file injected into a specific path inside the container. Unlike environment variables, ConfigFiles can contain arbitrary content (NGINX configs, application YAML, TLS certificates). Declared inline with `content`, which each instance gets as its own read-only copy (so two files with the same name can't collide, and a rollout never rewrites the file under a running instance), or with `source` naming a host path on the node, which the node bind-mounts. A `source` is gated like a host-path volume (§5.5): the node must list it under `[storage] allowed_host_paths`, and a token with a `[permission]` block needs `host-exec`.

```toml
[app.nginx]
image = "nginx:alpine"

[[app.nginx.config_file]]
path = "/etc/nginx/nginx.conf"
content = """
worker_processes auto;
events { worker_connections 1024; }
http { server { listen 80; location / { proxy_pass http://web.internal:8080; } } }
"""
```

### 5.5 Volume

Local persistent storage attached to an App. Volumes survive container restarts but are tied to the physical node.

```toml
[app.redis]
image = "redis:7-alpine"
port = 6379

[[app.redis.volumes]]
path = "/data"
size = "10Gi"
```

**Volumes are local by design.** Reliaburger doesn't include distributed storage. For data that must survive node loss: (1) use a managed database service, (2) use an application that handles its own replication, or (3) configure volume snapshots with off-node upload. A `relish wtf` warning for `replicas = 1` Apps whose volumes have no snapshot schedule is planned.

When a volume is created, a node running as root enforces `size` with a Btrfs subvolume quota, or a loop-mounted sparse file on ext4/xfs. A node that can do neither refuses a sized volume, and a deploy that changes `size` on an existing volume is refused too: resizing isn't supported yet. Built-in volume snapshots use copy-on-write filesystem snapshots, and Bun's snapshot loop on each node uploads them (Q9).

A volume can instead name a host directory with `source`, as a config file can name a host file. Because every rootful container on a node shares one user-namespace id range, a host path would let one tenant mount another's managed volume, so host paths are gated twice: each node refuses any `source` not under a prefix in its `[storage] allowed_host_paths` (empty by default) and always refuses its own storage and security directories, and a token with a `[permission]` block needs `host-exec` to deploy one. The node rechecks the path for every container it starts, rolling replacements included, and mounts the resolved path it approved rather than the one you wrote, so a symlink swapped in after the check can't redirect it. runc mounts later, after the image pull and on every restart, so just before each start the node opens the approved path without following any symlink, bind-mounts what it opened onto a staging point only root can write, and has runc mount that: a directory replaced with a symlink in between fails the start rather than redirecting the mount. A rootless node can't mount, so there the node only checks again just before runc mounts by name.

### 5.6 Permission

Simplified access control. Permissions define who can perform which actions.

```toml
[permission.deployer]
actions = ["deploy", "scale", "logs", "metrics"]
apps = ["web", "api"]
```

Valid actions: `deploy`, `scale`, `logs`, `metrics`, `exec`, `host-exec`, `fault`, `admin`, `secret-read`, `secret-write`. `secret-read` is accepted but grants nothing yet, because no API route returns a decrypted secret. The `host-exec` and `admin` actions are required for process workloads and cluster administration respectively; `host-exec` also covers apps that mount a host path with `source`. Snapshots and builds need `deploy` on their app, chaos faults need `fault`, and test leases need `admin`.

### 5.7 Namespace

Optional workload isolation with resource quotas (CPU, memory, GPU, app count, replica count). Reliaburger uses a single default namespace unless you explicitly create others. CPU, memory and GPU budgets cover jobs as well as apps: the leader charges every job attempt it grants against them, after the namespace's apps. Every namespace also gets its own share of the cluster's job capacity (64 active bulk runs and 64 job definitions), and cron fires and deployment hooks keep reserved headroom that bulk work can't use.

```toml
[namespace.team-backend]
cpu = "8000m"
memory = "16Gi"
gpu = 2
max_apps = 50
max_replicas = 200
```

---

### 5.8 Group (planned, 1.3.0)

A Group is several members that start together, fail together and restart together: a training job across nodes, a model too big for one node, or an RL job that mixes trainers, inference servers and sandboxes. Kubernetes needs JobSet, LeaderWorkerSet and a gang scheduler for this; Slurm gets it from allocating nodes to a job. It earns its own type because none of an App's or a Job's rules (independent replicas, independent retries) hold for it.

<!-- snippet: planned #1223 -->
```toml
[group.finetune]
members = 2                       # nodes
gpu = 8                           # per member
image = "trl:0.20"
command = ["torchrun", "--nnodes=${RB_GROUP_SIZE}", "--node-rank=${RB_RANK}",
           "--rdzv-endpoint=${RB_LEADER}:29500", "train.py"]
topology = { same = "rack" }
checkpoint = { dir = "/ckpt", grace = "120s" }
restart = { attempts = 5, use_spares = true }
```

The leader places every member in one decision or none, injects each member's rank, the group size and the leader's address, and gives rank 0 a stable name. Roles let one group hold different kinds of member (a Ray head and its workers, trainers and rollout servers). When any member fails, the group's generation changes, every member gets SIGTERM and its grace period, and the group is placed again, on a spare node if one is reserved. Health checks run before a group starts and after it fails. Topology constraints come from node labels, and `network = "rdma"` gives members InfiniBand or RoCE devices with host networking. See the [LLM workloads research](plans/2026-10-11-research-llm-workloads.md#080-groups).

### 5.9 Queue (planned, after 1.3.0)

A Queue is a weighted share of the cluster for batch work. Jobs, arrays and groups name a queue; the leader orders their grants by each queue's dominant share of CPU, memory and GPUs (dominant resource fairness), with usage that decays over time, so a team that ran a lot yesterday yields to one that didn't. Backfill lets small work run in front of a large waiting group without delaying it. Priority classes and preemption take capacity back for an under-share queue, with a grace period for checkpoints, and a preempted attempt doesn't spend a retry. Apps always rank above batch. Namespace quotas stay as hard caps on top of queues.

<!-- snippet: planned #1238 -->
```toml
[queue.research]
weight = 2

[queue.product]
weight = 1
guaranteed = { gpu = 8 }
```

See the [batch scheduler research](plans/2026-10-11-research-batch-schedulers.md) for how this compares with Slurm, Kueue and Armada.

### 5.10 Model shorthand (planned, 1.2.0)

`[model.*]` is shorthand for serving an LLM, not a new type. It expands to an ordinary App with an inference engine image (vLLM, SGLang or llama.cpp), a read-only mount of the model's weights from Pickle, readiness checked with a real generation, the engine's metrics endpoint, inference-aware routing in Wrapper and autoscaling on engine metrics. `relish apply --dry-run` shows the expansion.

<!-- snippet: planned #1221 -->
```toml
[model.qwen3]
source = "models/qwen3-32b:2026-09"
gpu = 2
replicas = { min = 0, max = 6 }
scale_on = { queue_depth = 4 }

[model.qwen3.ingress]
host = "qwen3.models.example.com"
routing = "prefix-affinity"
api_keys = true
```

`relish model run qwen3-32b` writes and applies the same thing in one command and prints an OpenAI-compatible URL. Reliaburger hosts the engines and doesn't replace them (see §23).

## 6. Node Configuration (Getting Started)

You configure each node's Bun agent via a single TOML file (`node.toml`). A node can join an existing cluster with a two-line configuration:

```toml
[cluster]
join = ["10.0.1.5:9443"]
```

The first node starts from the configuration and PKI generated by `relish
init`. The command writes files; it doesn't start Bun for you.

**First boot experience:**

```sh
# Build, generate a secure one-node cluster, then start it on Linux.
$ cargo build --bins --features ebpf
$ sudo target/debug/relish init cluster --cluster-name prod --node-id node-01
$ sudo target/debug/bun --cluster --runtime runc --config cluster/reliaburger.toml

# In another terminal, create the first administrator and deploy the generated app.
$ export RELIABURGER_TOKEN="$(target/debug/relish \
    --ca-cert cluster/identity/root-ca.crt \
    token create --name first-admin --role admin)"
$ target/debug/relish --ca-cert cluster/identity/root-ca.crt apply cluster/app.toml
$ target/debug/relish --ca-cert cluster/identity/root-ca.crt status
```

The API is HTTPS on `127.0.0.1:9117`; ports 9443, 9444 and 9445 are gossip,
Raft and reporting, not the operator API. Bun refuses `--runtime apple` (direct
Apple Container is disabled); on a Mac, run the cluster in the managed Linux VM
with `relish setup --quickstart` instead.
This bootstraps a real but non-resilient one-voter cluster. Run as root on
Linux with `runc` installed, `relish init` turns on `[ebpf]` and `[dns]`, so
namespace isolation holds from the first deploy; Bun refuses to start a
rootful runc node whose eBPF data path fails to load.

Adding a node is a separate two-part operation. Put its node-specific config
and cluster master key on the machine, including the existing node's gossip
address in `[cluster].join`. An authenticated administrator mints one
short-lived token per node against the current leader:

```sh
$ JOIN_TOKEN="$(relish --endpoint https://10.0.1.5:9117 \
    --ca-cert cluster/identity/root-ca.crt \
    join-token create --node-id node-02 --ttl 15m)"
```

The council stores only its hash and expiry. Relish prints the plaintext once;
the token enrols exactly one node. Then enrol that node's identity against the
leader's **API** address:

```sh
$ relish join --token "$JOIN_TOKEN" --node-id node-02 \
    --identity-dir node-02/identity \
    --ca-fingerprint sha256:<ROOT_CA_FINGERPRINT> \
    https://10.0.1.5:9117
```

`relish join` writes the certificate bundle. It doesn't rewrite node config,
start Bun or claim that the node has joined gossip. Start that node with
`bun --cluster --config node-02/reliaburger.toml` after enrolment. The
fingerprint check turns the initial certificate exchange from blind trust into
an out-of-band verified hand-off. If leadership changes, retry creation or
enrolment against the new leader. A follower refuses the write rather than
returning a token that Raft never committed.

> For the full `node.toml` reference, storage path design, and resource configuration, see [design/agent-bun.md](design/agent-bun.md).

### Dev cluster

Getting started with Kubernetes locally means choosing between minikube, kind, k3d, Docker Desktop's built-in cluster, or Rancher Desktop. Each has trade-offs, none gives you a real multi-node cluster, and you still need to install a CNI plugin, ingress controller, and metrics stack before you can do anything useful.

Reliaburger gives you a real multi-node cluster with a single command:

```bash
$ relish dev create --nodes 3
```

This spins up 3 Ubuntu VMs (via Lima), builds `bun` and `relish` from your current source tree in a separate Lima build VM, installs them, starts Bun as root with runc on each node, configures gossip networking and Raft consensus, and hands you a working cluster. Real VMs, real networking, real containers, running the binaries you just built. It's for working on Reliaburger itself: the build is a debug build, and the cluster's internal transports are plaintext inside the Lima network. Everyone else wants the quickstart, which installs the signed release.

```bash
$ limactl shell reliaburger-1 relish nodes
NODE                 ADDRESS              STATE      COUNCIL  LEADER
reliaburger-1        192.168.105.2:9443   alive      yes      yes
reliaburger-2        192.168.105.3:9443   alive      yes      -
reliaburger-3        192.168.105.4:9443   alive      yes      -

$ relish dev destroy
```

The dev cluster runs the same code as production, with no reduced-functionality variant. Run `relish` on a node (`limactl shell` or `relish dev shell reliaburger-1`): the CLI refuses a plain `http://` endpoint anywhere but loopback, and a remote cluster takes `--endpoint https://<node>:9117 --ca-cert <root-ca.crt>`.

---

## 7. Cluster Architecture

### 7.1 Homogeneous Nodes

Every node runs the same binary: **Bun**. There's no distinction between control plane and worker nodes. Nodes take on additional responsibilities dynamically.

```
┌──────────────────────────────────────────────────────────┐
│                   RELIABURGER CLUSTER                    │
│                                                          │
│  ┌────────┐  ┌────────┐  ┌────────┐  ┌────────┐          │
│  │ Node 1 │  │ Node 2 │  │ Node 3 │  │ Node 4 │  ...     │
│  │  Bun   │  │  Bun   │  │  Bun★  │  │  Bun   │          │
│  │  +apps │  │  +apps │  │  +apps │  │  +apps │          │
│  └───┬────┘  └───┬────┘  └───┬────┘  └───┬────┘          │
│      │           │           │           │               │
│      └───── Mustard gossip mesh ─────────┘               │
│                                                          │
│  ★ = current leader                                      │
│  Raft council: [Node 1, Node 3, Node 4]                  │
│                                                          │
│  Every Bun instance runs:                                │
│   • Container management (Grill)                         │
│   • eBPF service discovery (Onion)                       │
│   • Metrics collector (Mayo)                             │
│   • Log collector (Ketchup)                              │
│   • Image registry node (Pickle)                         │
│   • Gossip participant (Mustard)                         │
│   • Ingress proxy (Wrapper)                              │
│   • Web UI (Brioche)                                     │
│                                                          │
│  The leader additionally runs:                           │
│   • Scheduler (Meat)                                     │
│   • GitOps engine (Lettuce)                              │
│   • Report and metrics-rollup aggregation                │
│                                                          │
│  Council members additionally run:                       │
│   • A Raft voter's copy of the cluster state             │
└──────────────────────────────────────────────────────────┘
```

### 7.2 Leader and Council

The leader is an ordinary node that additionally runs the Meat scheduler. Leadership is lightweight: the leader runs application workloads alongside its scheduling duties. Every node serves the API. Some reads answer from the receiving node's own replica of the cluster state, which can lag the leader by a moment; reads that must be current go to the confirmed leader. Writes go to the leader via Raft.

```
Read:  User → any node → local replica, or the confirmed leader → response
Write: User → any node → leader → Raft commit → response
UI:    User → any node → Brioche (local) + API calls (routed as above)
```

---

## 8. Leader Election & State Management

### 8.1 Two-Layer Architecture

Reliaburger uses two distinct protocols for cluster coordination:

**Layer 1: Mustard (Gossip), all nodes.** Based on SWIM, handles membership discovery, failure detection and leader identity broadcast. SWIM is designed to scale to tens of thousands of nodes with O(log N) convergence and O(1) per-node overhead; we've simulated 10,000 members, not run them. Carrying a small per-node resource summary on gossip is planned ([#364](https://github.com/reliaburger/reliaburger/issues/364)); nothing fills it in today.

**Layer 2: Raft, small dynamic council.** A council of typically 3-7 nodes runs Raft consensus for leader election and desired-state replication. The cluster picks council members automatically: a candidate must have been alive in gossip for a few seconds, and among those it prefers a zone the council doesn't cover yet, then the oldest node. Resource-aware selection is planned ([#364](https://github.com/reliaburger/reliaburger/issues/364)).

Variable-size runtime state (what's running where, health, resource usage) travels separately from gossip, so every gossip message fits one 1,400-byte datagram: a probe carries as many membership updates as its header and the sender's endpoints and labels leave room for. Today every node sends its state reports straight to the leader. The design calls for a **hierarchical reporting tree**, where each node reports to an assigned council member and council members aggregate for the leader. That tree is planned ([#364](https://github.com/reliaburger/reliaburger/issues/364)), and it comes before any 10,000-node claim: a leader taking a report from every node directly won't get there.

### 8.2 Reconstructable State

When a new leader is elected, it enters a learning period, during which it collects StateReports from nodes before making scheduling decisions. The learning period ends when 95% of the nodes gossip shows alive have reported (counting the most it has seen alive during the period), or a 15-second timeout fires. Applies still commit to Raft while it learns, but the leader places nothing until the period ends, so new work waits unplaced. Unreported nodes are marked "state unknown," and the leader then schedules using only reported capacity. The data plane is completely unaffected during reconstruction.

### 8.3 Catastrophic Recovery

There are three cases, and they behave differently.

- **A minority of voters fails** (one of three, two of five). The survivors still form a quorum, so they elect a leader if they need one, and the council reconciler promotes healthy nodes to replace the dead voters before removing them. No operator is involved.
- **A majority of voters fails, but some survive.** There's no quorum, so nothing can be elected, scheduled or written; apps keep running. If the lost voters come back, quorum returns and the cluster carries on where it left off. If they're gone for good, the survivors can't regrow the council on their own (changing Raft membership needs a quorum too), so this becomes the operator-triggered recovery below. `relish council recover` runs on one stopped survivor. Before it changes anything, it reads the voter set the restored state names (the data directory's last membership, or the backup's) and asks each voter's API whether it still serves a council. It refuses, naming the voter, while any of them answers as one, and it fails closed when the state names no voters at all; `--force` overrides both. It also refuses a data directory whose fence record says another recovery already replaced it. The recovered node carries a new recovery epoch, above both the restored state's epoch and any epoch its own fence record knows, plus a random 128-bit recovery id. Every Raft RPC carries the pair, and so does every gossip probe it fits in (a full probe leaves it off, and anti-entropy sync datagrams never carry it). An old voter that later hears of a newer epoch, from a Raft refusal or from gossip, fences itself: it serves no Raft and refuses writes until you re-enrol it with `relish council re-enrol`. Two councils on the same epoch with different recovery ids came from two separate recoveries (two survivors recovered independently, say); each side fences itself as a split when it meets the other, and you recover one of them again to land it on a newer epoch. A restarted voter doesn't serve Raft until gossip has joined and synced and then had two anti-entropy intervals (20 seconds, `[cluster] recovery_probe_window_secs`) to show it its peers' epochs, unless every peer its membership names has advertised one sooner (a single voter, with no peers to hear from, serves once gossip is up); it logs when the window runs out without hearing from them all. Old voters that can reach only each other, never a newer-epoch node, still can't learn of the recovery, so re-enrol old voters before starting them. A fence record that fails to write (a full disk) is retried until it lands. `relish council status` and `relish wtf` compare every node's view and show a fence or a split as critical, and an unwritten fence as a warning.
- **Every voter fails at once.** There's nothing left to elect from.

Recovery from the last two cases is deliberately operator-triggered rather than automatic, because it discards the dead cluster's Raft history. A surviving node restores the desired state from the last sealed backup (or, if it was a voter, from its own snapshot and committed log), re-bootstraps a fresh single-voter Raft with a bumped recovery epoch, and the reconciler regrows the council. The cost is honest: anything written after the last backup is lost. Network partitions can't cause split-brain: Raft requires a majority quorum to elect a leader, so a minority side simply has no quorum. Nodes on the minority side operate in data-plane-only mode (apps continue running, no new deploys) until the partition heals.

> **Design note (fully-automatic recovery).** The original design called for *pre-seeded* recovery candidates chosen for zone diversity, gossiped as an encrypted list, so the highest-priority survivor could assume leadership with no operator in the loop. That remains an architecture proposal, not shipped behaviour: the operator-triggered restore above is what the binary does today (`relish council recover`, [design/gossip-mustard.md](design/gossip-mustard.md)). We chose to ship the operator-in-the-loop path first because full-council loss is the one failure where discarding history is unavoidable, and a human confirming *which* backup to restore is cheaper than getting an automated tie-break wrong.

**Partition degradation:** During a sustained partition, isolated nodes experience progressive degradation. The eBPF service map becomes stale for new cross-partition connections (immediate), certificate rotation fails (at 30 minutes), and workload certificates expire (at 1 hour, or 4 hours with the grace period). Apps with existing connections and valid certificates continue operating throughout.

**Clock synchronisation:** Reliaburger assumes nodes have reasonably synchronised clocks (NTP or equivalent). Certificate validation, token TTLs, and cron scheduling depend on clock accuracy within a few seconds.

**Backup and restore:** For disaster recovery from total cluster loss, the leader periodically exports an encrypted state-machine snapshot to external object storage (`file://`, `s3://` or `gs://`), sealed with a key derived from the cluster master key. You configure the destination and cadence under `[cluster.backup]`; the export runs automatically on the leader, no command to remember. Credentials and region come from each backend's standard environment variables. Each backup is named after the position of the state inside it (recovery epoch, Raft term, log index), so restores and retention follow the council's history rather than a leader's clock. To recover after losing the whole council, `relish council recover` restores the newest backup that unseals on a stopped survivor, skipping and listing any it can't use, or one you name with `--backup` (see §8.3 above).

**Disk exhaustion:** Council nodes watch the filesystem that holds their Raft directory and step down from the council once it's 95% full, or has no space left, for two checks in a row (about ten minutes; the 95% matches the level `relish wtf` calls critical, and there's no setting for it), preventing Raft from stalling on failed log writes. A pressured leader first hands leadership to a healthy voter, holding its own elections so it can't win the election that follows. The node rejoins the council automatically once disk pressure is resolved.

> For protocol details, state machine diagrams, and split-brain prevention, see [design/gossip-mustard.md](design/gossip-mustard.md).

---

## 9. Networking

### 9.1 No Overlay Network

Reliaburger doesn't use an overlay network, a CNI plugin, or any form of virtual networking. Each container runs in its own Linux network namespace with dynamic port mapping to the host. Each container gets host ports from a configurable range (default 10000-32766, about 22,700 ports per node), kept below Linux's ephemeral range so a published port never collides with an outgoing connection's source port. Bun also skips any port a host daemon already listens on. There's no virtual network, no tunnel encapsulation, and no cluster-wide IP space to manage.

This eliminates a large proportion of Kubernetes debugging pain: encapsulation overhead, MTU issues, IP exhaustion, opaque packet paths, and an entire plugin ecosystem to manage.

### 9.2 Built-In Ingress (Wrapper)

Wrapper can run on every node and handles TLS termination, host/path-based routing, health-aware load balancing, connection draining during deploys, and WebSocket support. It is opt-in in `node.toml`. The v1 TLS sources are the cluster's Ingress CA and an operator-supplied certificate/key pair. Automatic ACME/Let's Encrypt provisioning is deferred.

```toml
[app.web]
image = "nginx:alpine"

[app.web.ingress]
host = "myapp.com"
tls = "cluster"     # clients must trust the cluster root CA
```

There's no IngressClass, no annotations, no separate cert-manager installation. External traffic reaches the cluster via a standard TCP load balancer (or DNS round-robin) pointing to any set of nodes. Service VIPs and published host ports are TCP-only; UDP services aren't supported. Rate limits are per node, per client IP: behind a balancer that spreads one client over N nodes, that client gets up to N times the configured rate. `relish apply` refuses an ingress whose TLS mode or rate limit no node could serve, and if one reaches the cluster anyway, each node skips that route and keeps publishing the rest of the catalogue. Wrapper on each node can route traffic for any app, so you don't need application-aware routing at the load balancer layer.

**Inference routing (planned, 1.2.0).** Model servers need a different router: long-lived streams that may pause before the first token, request bodies too big to buffer, and a choice of replica that depends on the request. Wrapper will route by the OpenAI `model` field and LoRA adapter, prefer the replica that probably holds the prompt's prefix in its cache until that replica's queue fills (the approach that gave 2–3× the throughput of round-robin on prefill-bound traffic in [llm-d's study](https://llm-d.ai/blog/sticky-until-saturated-token-aware-routing)), and answer 429 when every replica is saturated. API keys and token rate limits are per namespace and model. Disaggregated prefill and decode and an external endpoint picker are later work.

> For routing, TLS modes, and connection draining details, see [design/ingress-wrapper.md](design/ingress-wrapper.md).

---

## 10. Service Discovery (Onion)

Onion resolves service names to virtual IPs, then rewrites connections to those VIPs onto live backends. It works at two points:

1. **DNS resolution (userspace):** When an app resolves an `.internal` name, a small userspace responder that Bun runs answers from the service map with a virtual IP. We originally planned to intercept DNS in the kernel, but the cgroup `sendmsg4`/`recvmsg4` eBPF hooks can rewrite socket addresses, not read or synthesise DNS packet payloads, so an in-kernel DNS server isn't possible. The responder is authoritative for `.internal`, so those names never leak to a public resolver.
2. **Connect interception (eBPF):** When an app calls `connect()` with a virtual IP, an eBPF program rewrites the destination to a healthy backend's actual `host:port`. No proxy in the data path.

```
App calls getaddrinfo("redis.payments.internal")
  → userspace responder answers with virtual IP 127.128.0.42

App calls connect(127.128.0.42, 6379)
  → eBPF rewrites to 10.0.1.5:30891 (real backend)
  → direct TCP connection, native performance
```

From an application's perspective, connecting to another service is identical to any network service: `http://web.internal:8080`, `redis://redis.payments.internal:6379`. Names are namespace-qualified (`<app>.<namespace>.internal`); a bare `<app>.internal` resolves within the caller's own namespace. Two apps of the same name in different namespaces are distinct services with distinct VIPs. The connect-rewrite layer is completely invisible.

Virtual IPs are allocated per namespace-qualified service (not per instance) from 127.128.0.0/16, within the loopback range so packets are guaranteed to be intercepted locally and never leak onto the network (~65K unique services, expandable to /10 for ~4M). The connect hook runs in the kernel, so a Bun crash doesn't break existing connections. The service map becomes stale for new connections until Bun restarts. The quickstart's systemd unit, the 0.3.0 appliance's and the units in the [Linux servers guide](linux-servers.md) restart Bun two seconds after it exits and set `OOMScoreAdjust=-900`, and Bun starts every workload, job and task at `oom_score_adj` +500, so under memory pressure the kernel kills workloads before Bun. On startup Bun re-populates the eBPF maps from the leader's service catalogue.

**External DNS:** Non-`.internal` names use the host's configured resolvers: Bun reads the `nameserver` lines of `/etc/resolv.conf` at start and tries them in order, skipping its own listen address. `[dns] upstream` overrides that, and with no usable resolver Bun refuses to start. Egress allowlists implicitly permit DNS (UDP and TCP port 53) to the node's responder, so an allowlisted app can still resolve the names on its list. Without `[dns]` there is no responder, and an allowlist must name its resolver itself.

> For BPF map layouts, eBPF program details, and the `firewall_map`, see [design/discovery-onion.md](design/discovery-onion.md).

---

## 11. Security

### 11.1 Certificate Authority Hierarchy (Sesame)

Sesame generates a root CA and three intermediate CAs at cluster initialisation:

```
Root CA (signs only intermediate CAs; key offline, only in the operator's backup)
├── Node CA         — signs node certificates for inter-node mTLS
├── Workload CA     — signs workload identity certificates (SPIFFE)
└── Ingress CA      — signs certificates for tls = "cluster" ingress routes
```

A compromise of any single intermediate CA doesn't affect the others. The root CA is offline: its private key never enters the council or reaches any node, including the one `relish init` ran on. `relish init` writes it only into a backup you name with `--root-backup`, sealed to a passphrase or your age key, and checks the backup before it reports success; without a terminal it refuses to run unless it's told where the backup goes and what seals it ([#709](https://github.com/reliaburger/reliaburger/issues/709)). The setups that run on your own machine (`relish setup --ssh`, the laptop quickstart, `relish cluster create --bare-metal`) write the backup there, sealed to a fresh age identity kept in a separate directory, and say to move both offline. Check a backup any time with `relish ca verify`, and re-seal it with `relish ca backup --from`. Intermediate CAs are issued with a 5-year lifetime.

`relish ca rotate --role node|workload|ingress --root-backup FILE` replaces an intermediate: the cluster makes the new key, `relish` signs its request with your root backup on your machine, and both CAs stay trusted while nodes and workloads move over (see the [security manual](manual/10_security.md#rotating-an-intermediate-ca)). `relish ca status` and `relish ca revoke`, with a 90-day expiry warning, are still planned ([#362](https://github.com/reliaburger/reliaburger/issues/362)).

**Node authentication:** Nodes join via short-lived join tokens (default 15 minutes, single-use). A token is 32 random bytes and carries nothing about the cluster, so it can't prove the cluster's identity on its own. Pass `relish join --ca-fingerprint sha256:...` to pin the root CA: the joiner then checks the root it fetched against the pin before it sends the token, and a man in the middle is caught. Without the pin, that first fetch is trust-on-first-use and the token goes to whichever server answered (§6). On successful join, the node receives a certificate signed by the Node CA. All subsequent communication is mTLS. TPM-based hardware attestation is **planned — not yet implemented** (the binary links no TPM library).

### 11.2 Workload Identity

Every app instance automatically receives a SPIFFE-compatible X.509 certificate and an OIDC JWT, with no configuration required from you:

- **X.509 cert** (1-hour lifetime, rotated every 30 minutes) for mTLS to services that trust the Workload CA
- **OIDC JWT** for cloud provider identity federation (AWS, GCP, Azure), signed with a key you can rotate: `relish identity rotate-signing-key` signs new tokens with a new key, and the old one stays in the JWKS and keeps verifying until every token it signed has expired

Delegated job tasks (fresh `runc`, `shared-runc` executors and host processes) don't receive an identity yet.

Worker nodes use a CSR model: they generate a keypair locally, send a CSR to their council member, and receive a signed certificate only if the workload is legitimately scheduled on that node. During council outages, a 4-hour grace period extension prevents running workloads from losing their identity.

### 11.3 Network Security

Three layers of built-in firewall:

1. **Cluster perimeter** (nftables): external traffic enters only through Wrapper. Container host ports answer only cluster members and the node itself, both on the input hook and, for ports published to containers (which the node's own containers can also reach), on the forward hook after the port map rewrites them to a container address. That check matches the rewrite rather than a port number, and only the ports Bun has published are closed: the input chain drops an nftables set that follows the port allocator, updated before a port is published and after it is released, so Bun's own ports (the API, ingress, the registry) and anyone else's listeners inside the host-port range keep their usual policy. The port map rewrites only connections addressed to the node, so a container's call to the same port number on another node or outside service leaves unchanged
2. **Namespace isolation** (eBPF, backed by nftables): cross-namespace traffic is blocked by default, at service VIPs and at real addresses alike: a backend's container address on any port and a published host port on any node. The socket hooks hold containers, delegated job tasks and host `exec`/`script` workloads (which start inside their own cgroup) to it; a forward-path nftables table catches traffic between local containers that never meets a socket hook, such as raw sockets or a host port reached through DNAT. Processes outside Reliaburger's cgroups (host daemons, Bun itself) stay outside the policy, and a host workload running as root can leave its cgroup, so isolation keeps honest host commands in bounds rather than containing hostile ones.
3. **Cross-namespace grants** (eBPF `allow_from`): an app or job names the apps and jobs in other namespaces that may connect to it. `allow_from` only opens cross-namespace paths; apps in one namespace always reach each other. Finer control inside a namespace would reuse the same real-address mechanism, and may come later.

Isolation needs the eBPF data path. `relish init` enables it on rootful Linux runc, where a load failure stops Bun. A node that can't enforce isolation (rootless runc, ProcessGrill, macOS) refuses `allow_from`, and `relish wtf` warns when a cluster with more than one namespace has such a node.

**Egress is unrestricted by default.** An app with no `egress` block can reach any external destination. Declaring an `egress` block flips that app to deny-by-default: only the listed destinations are permitted, and everything else is blocked. Use it to contain data exfiltration from compromised containers.

```toml
[app.api]
image = "ghcr.io/example/api:1.4.2"

[app.api.egress]
allow = ["api.stripe.com:443", "hooks.slack.com:443"]
```

### 11.4 Data at Rest

Reliaburger encrypts Raft log entries at rest with AES-256-GCM, under a key derived (HKDF-SHA256, with a fresh salt per entry) from the cluster master key. That key is stored on the node, so the encryption protects a stolen disk or a copied log file, not a node whose root account is compromised. The Raft snapshot (`snapshot.redb`, holding token hashes, wrapped keys and the desired state) isn't encrypted, and neither are Raft's vote and log-position metadata. A cluster with no master key writes its log in plaintext. The CA and age private keys inside the Raft state carry their own HKDF-wrapped encryption under the same master key. Encrypting the snapshot too, with a key sealed to a TPM or derived from node identity, is planned ([#1775](https://github.com/reliaburger/reliaburger/issues/1775)).

Certificate revocation uses a CRL kept in the council's replicated state; each node refreshes its copy as revocations commit.

### 11.5 Audit Logging

Every node keeps a durable, bounded audit log of the actions it served: applies, deletes, stops, execs, rollbacks, job, array and build submissions, upgrades, decommissions, elections, snapshots, test leases, fault injection, clearing and expiry, every change to tokens, secrets and CAs, and from 0.2.8 every step of an agent's proposal and lease (the `proposal.*` and `lease.*` records, such as `proposal.applied` and `lease.broken`, each saying whether its author was an agent or a person). Each record carries the authenticated principal (never a client-supplied name), the app and namespace, the source address, a timestamp and the action's own facts, and never a secret. The node writes the record as a line of JSON under its data directory and syncs it before answering, so an acknowledged action survives a restart; the log rotates in segments and drops the oldest first, within a configurable bound (64 MiB by default). A write that fails is logged and counted but never fails the operator's action. `GET /v1/audit` and `relish audit` filter by time, action, principal and namespace, and `--cluster` merges every node's log. Only an unscoped Admin may read it, never the internal service principal. Refused requests to the same routes are recorded too (a missing or unknown token, a role, permission or scope refusal), with the principal or `anonymous`, the source address, the route and the reason, rate-limited per source and principal so a flood of bad requests is summarised rather than pushing real records out of the bounded log. The log counts toward the node's disk pressure alongside job data. The in-memory event ring still shows audit records live, but no longer holds the only copy.

**Status:** the log is per node. Central retention (shipping records off the node, so a lost or decommissioned node doesn't take its history with it) is planned, not implemented, as is tamper evidence (hash-chaining records).

> For the full PKI model, API authentication, secret encryption, and threat model, see [design/security-sesame.md](design/security-sesame.md).

---

## 12. Built-In Image Registry (Pickle)

Pickle is a distributed OCI-compatible registry built into every node. When you push an image (via standard `docker push`), Pickle commits it locally and returns immediately with an `oci-replication: pending` header. Replication to peers runs afterwards, driven by a leader-only heal loop (roughly every 60 seconds) that works towards a redundancy target (default 2 total copies: the pusher plus one peer). Once distributed, layers can be downloaded from different nodes in parallel, similar to BitTorrent. In clusters too small to meet the target, the heal loop warns that full redundancy can't be reached.

Key properties:

- **Asynchronous, eventually-replicated.** A push succeeds as soon as the local commit lands. Durability across nodes follows shortly after via the heal loop, so an image pushed and then immediately lost with its origin node before the heal tick runs is not guaranteed to survive. Push latency is decoupled from replication.
- **P2P distribution.** Image fan-out scales with cluster size, not against it.
- **Pull-through cache.** External registry images (Docker Hub, GHCR) are cached on first use.
- **Image signing.** Keyless signing via workload identity, in Reliaburger's own format, and operator-key signing with `relish sign`. For upstream images, the trust policy verifies key-based cosign signatures; keyless cosign is planned ([#619](https://github.com/reliaburger/reliaburger/issues/619)).
- **Scoped access.** Build jobs can only push to explicitly declared repositories.
- **Model weights (planned, 1.2.0).** Models stored as OCI artifacts (the CNCF [ModelPack](https://github.com/modelpack/model-spec) spec and [Docker Model Runner's](https://www.docker.com/blog/oci-artifacts-for-ai-model-packaging/) format) and fetched from every peer that holds them at once, in byte ranges that resume after a failure. Nodes report which models and images they hold, so the scheduler places replicas next to their weights and pre-warms the nodes it picks. A 140 GB model then crosses the cluster once instead of once per node. The 30-second-per-layer target in §2 is for images; weights get their own measured target in 1.2.0.

> For GC, signing, replication failure handling, and build job integration, see [design/registry-pickle.md](design/registry-pickle.md).

---

## 13. Deployments & Rollouts

When an App's image changes, each node running it performs a rolling deployment of its own instances: start a new instance, wait for its health check, add it to Wrapper routing, drain the old instance, stop it. Old and new versions coexist on the same node without port conflicts.

```toml
[app.web]
image = "nginx:alpine"

[app.web.deploy]
strategy = "rolling"      # default; or "blue-green"
max_surge = 1             # extra instances during the rollout (default 1)
max_unavailable = 0       # instances allowed down (default 0)
auto_rollback = true      # default true
```

The leader coordinates every rollout with one budget for the whole cluster ([#1776](https://github.com/reliaburger/reliaburger/issues/1776)): `max_surge` and `max_unavailable` count the app's instances across every node. It commits the new spec to Raft, starts a rollout there, and grants nodes steps in node-id order while the budget lasts, committing each step before it hands the node the spec. Every node without a step keeps the last spec that rolled out everywhere until its turn. Each node rolls its share with the app's `[deploy]` table, and a step finishes when the node reports its share running healthy on the new version. Replicas already down count against `max_unavailable`. The steps and the budget they spend live in Raft, so a new leader carries on with the same rollout instead of restarting or doubling it; progress still comes from the nodes' reports. A first placement and a scale change aren't gated: neither costs running capacity. A drain's moves are counted in the same ledger ([#3098](https://github.com/reliaburger/reliaburger/issues/3098)): the leader commits a step for every replica a drain may stop, and each counts the other's steps, so a drain and a deploy of one app can't each take their share.

`auto_rollback` (on by default) never ends below the capacity a node started from. A node whose new instance fails its health check stops the rollout; if old instances had already retired, it restarts them on the previous spec before it retires the healthy new ones, and if the previous spec can't come back either it keeps the new ones serving and reports the rollout halted. Either way it tells the leader, which marks the app `RolloutFailed` in Raft. The leader doesn't revert the desired spec (GitOps would only apply it again); it stops handing the failed spec to nodes, and `relish apps` and `relish wtf` say where and why it failed. Applying the same spec again doesn't clear the mark, and `relish apply` warns that it isn't retried. Any other spec does, a scale change included, whether it comes from `relish apply`, `relish rollback` or a git commit. The council also keeps the last ten specs that rolled out everywhere for each app, so `relish rollback` still works after every node restarts.

A newer spec supersedes the rollout in flight: the leader starts a rollout of the newest spec, a node in the middle of its step finishes what it's doing (a deploy can't be stopped halfway) and rolls on to the newest spec inside the same step, which keeps spending the budget until the node runs the newest spec. A rollback, `relish rollback` or the old spec applied again, is a rollout like any other and spends the same budget. The council keeps each app's rollout in flight with its steps, and a summary of each of its last ten that ended, for `relish history`.

**Dependency ordering:** Jobs can declare `run_before = ["app.api"]` to ensure migrations complete before app instances start. The target app must be in the same apply and namespace. Cluster apply records ownership before execution and publishes dependent app revisions only after positive zero exit and durable confirmation; uncertainty or leader replacement retains the fence. A hook gets one attempt and a 600-second deadline unless it sets `max_attempts` or `task_timeout_secs`. Recurring schedules work on clusters and standalone nodes alike: once the apps publish, the leader registers each `schedule` as a durable definition and claims each matching UTC minute in Raft. An unknown outcome is never replayed or overtaken automatically: cron skips that job's occurrences until an operator acknowledges the exact grant with `relish batch replay`, and `--rerun-jobs` doesn't clear it.

**Slow starters (planned, 1.2.0).** An inference server can take minutes to load its weights. Health checks get a separate startup gate measured in minutes, readiness that asks for a real generation, and no liveness restarts while loading. Rollouts surge a new replica before draining an old one, so serving capacity never drops.

> For the deploy state machine, connection draining protocol, and autoscaling, see [design/deployments.md](design/deployments.md).

---

## 14. GitOps

### 14.1 Built-In Sync Engine (Lettuce)

Lettuce is Reliaburger's built-in GitOps engine, replacing ArgoCD and Flux with a sync loop compiled directly into the Bun binary.

CLI compilation and Lettuce share the resolver for inherited `_defaults.toml` values and directory-derived namespaces. Lettuce resolves the configured watch directory from the verified Git commit; defaults outside that directory are not inherited. Malformed input or an unrepresentable namespace collision refuses the whole sync before desired-state changes. GitOps refuses duplicate resource definitions, while CLI compilation reports deterministic overrides within a namespace.

Lettuce reconciles namespaces, permissions, policies and apps. It leaves alone any app a controller owns (see [Writing a controller](manual/15_writing-a-controller.md)). Any job declaration, including a scheduled job or a `run_before` migration, refuses the entire validated commit before desired-state changes. The failed sync leaves the previous applied SHA intact. Execute migration jobs and their dependent apps together through `relish apply`, or submit batch work through `relish batch`. GitOps job execution awaits a durable revision-to-run identity and dispatch path.

**Configuration:**

```toml
[gitops]
repo = "git@github.com:myorg/infra.git"
branch = "main"
path = "production/"
poll_interval_secs = 30
require_signed_commits = true              # optional: reject unsigned commits
trusted_signing_keys = [                   # GPG or SSH key fingerprints
  "SHA256:abc123...",
  "SHA256:def456...",
]
```

Or webhook-triggered for instant deploys on push. Lettuce validates webhook payloads using HMAC-SHA256 signatures (configured via `[gitops] webhook_secret`). Only POST requests with a valid signature are processed. The webhook endpoint (`POST /v1/gitops/webhook`) is served on the node's API port, which is HTTPS unless the node runs a development plaintext config. Rate limiting (default: 10 triggers per minute) prevents abuse. When `require_signed_commits` is enabled, Lettuce still verifies the commit referenced by the webhook before applying it.

When `require_signed_commits` is enabled, Lettuce only applies commits that are signed by a key in the `trusted_signing_keys` list. Unsigned or untrusted commits are refused: the sync fails, the previous commit stays applied, and the sync status shows why. No alert fires yet. This is particularly important for configurations that include inline `script` fields (Section 18), since anyone with git write access could otherwise inject arbitrary commands into the cluster.

**Sync behaviour:**

1. Lettuce watches the configured git repository.
2. On each poll (or webhook trigger), it pulls the latest commit.
3. It compares the desired state in the repository against the actual state of the cluster.
4. It computes a diff and applies only the changes: namespaces first, then permissions, then policies, then apps, and removals in the reverse order (except that removed policies go before the apps are written, so every app is judged by the policies this commit declares). A change the cluster refuses doesn't block the others; the sync records a partial result naming each refused change, and the applied commit moves only once everything has applied.
5. The Brioche UI and `relish gitops status` show the sync status, the last applied commit and a history of syncs. There's no preview of pending changes yet.

**Ownership:** Lettuce prunes only what it wrote. Raft holds the set of apps, namespaces and permissions a sync created, changed or adopted, updated in the same entry as the write itself, and the diff removes only resources in that set. GitOps and `relish apply` therefore coexist: turning GitOps on in a working cluster, or committing an empty tree, leaves manually applied resources alone. A manual `relish apply` of a GitOps-managed resource warns that the next sync reverts it, and `relish delete` or `relish rollback` of one is refused without `--force`. A running test's `rbtest-*` namespace never enters the diff, and only the test lease's own cleanup can delete what's in it.

**Plaintext secrets:** an `env` value whose key looks secret (`PASSWORD`, `SECRET`, `TOKEN`, `CREDENTIAL`, or ending in `_KEY`) but isn't `ENC[AGE:...]` is applied with a warning in the log, the sync status and `relish wtf`. Lettuce warns rather than refuses, so existing repositories keep working.

**Autoscaler interaction:** Lettuce treats the `replicas` field in git as the *base* replica count. Autoscaler adjustments are runtime overrides stored in Raft, not in git. Lettuce compares the `replicas` field independently from other fields: only a change to the `replicas` value itself in git resets the runtime override. This prevents Lettuce from fighting the autoscaler during traffic spikes. After a leader election, the new leader carries forward autoscaler overrides from Raft and re-evaluates scaling decisions once the learning period completes and fresh Mayo metrics are available.

**Coordinator:** The Raft leader runs the sync loop, because only the leader can write desired state; when leadership moves, the new leader's loop takes over. The GitOps configuration lives in Raft, so the new leader follows the same repository, branch and path from the committed sync state. A node's `[gitops]` in `node.toml` only seeds Raft when the cluster has no configuration; a node whose section differs reports it in `relish wtf` and is ignored. `relish gitops set` (admin only, audited) changes it. The repository URL's credentials and the webhook secret are sealed with a key derived from the cluster master key before they reach Raft. Each sync records the Raft term it read desired state in, and the state machine refuses its writes in any other term, so a leader that lost and regained leadership mid-sync can't apply a stale diff.

> For sync loop internals and coordinator election, see [design/gitops-lettuce.md](design/gitops-lettuce.md).

---

## 15. Observability

Reliaburger includes a complete observability stack with zero configuration:

**Metrics (Mayo):** Per-node store (Parquet, queried with SQL) that collects node CPU, memory, disk and network, plus per-app CPU and memory. Jobs get their own series: attempt, success, failure and retry counters, duration histograms, and CPU and memory for running tasks read from their cgroups, labelled only by namespace, definition, profile and node. Apps that declare `metrics = {}` have their Prometheus `/metrics` endpoint scraped by the node running each instance. Data is kept at one resolution for `retention_days` (7 by default) and then pruned; tiered downsampling is planned. Every node sends its one-minute rollups to the leader, which serves them for cluster-wide dashboards. Alerts are fixed threshold rules; you can't define your own yet, and PromQL-style custom alerts are planned (see [design/metrics-mayo.md](design/metrics-mayo.md)). Four default alerts ship active out of the box, all on node-level metrics: node CPU above 90 %, node memory above 85 % and above 70 %, and node disk above 80 %.

**Logs (Ketchup):** Captures stdout/stderr from every container. Structured storage with timestamp-based indexing and zstd compression. `relish logs --json-field key=value` filters JSON lines on the client, after the server has returned the lines you asked for; server-side field queries are planned. Each node exports its log files to a directory, `s3://` or `gs://` on a schedule.

**Dashboards (Brioche):** Built-in web UI compiled into the Bun binary, served on every node. Cluster overview, app detail (metrics, logs, deploy history), node detail, the GitOps status and an agent's proposals. An ingress page is planned.

**GPU and inference metrics (planned, 1.1.0 and 1.2.0):** per-device GPU utilisation, memory, power, tensor activity and errors, labelled with the app and instance that holds the device, so idle and over-requested GPUs are visible from day one. Models add time to first token, inter-token latency, tokens per second, KV-cache use and queue depth per model and replica.

> For TSDB internals, scraping, aggregation, and alert configuration, see [design/metrics-mayo.md](design/metrics-mayo.md), [design/logs-ketchup.md](design/logs-ketchup.md), and [design/ui-brioche.md](design/ui-brioche.md).

---

## 16. Debugging & Tooling (Relish)

Relish is the CLI and interactive terminal UI for Reliaburger. Running `relish` with no arguments launches a full-screen TUI (similar to k9s) showing apps, nodes, jobs, events, logs, routes, and search views.

| Command | Purpose | K8s equivalent |
|---------|---------|----------------|
| `relish` (no args) | Interactive terminal UI | k9s |
| `relish status` | One screen: a verdict, then one line per part of the cluster, the same height on three nodes or three hundred | `kubectl cluster-info` + `kubectl get nodes` |
| `relish apps` / `relish nodes` | The lists `status` used to print, problems first, with `--unhealthy` | `kubectl get pods,nodes` |
| `relish compile <path>` | Resolve config to final form | (none — Helm template + kustomize build) |
| `relish lint <path>` | Validate config files | `kubectl --dry-run=client` (barely) |
| `relish fmt <path>` | Format and sort a TOML file, keeping its comments | (none) |
| `relish plan <path>` *(planned)* | Preview changes before apply | `terraform plan` (K8s has nothing equivalent) |
| `relish diff <a> <b>` | Structural diff between two configs (not live cluster drift) | `kubectl diff` (limited) |
| `relish apply <path>` | Apply configuration | `kubectl apply` |
| `relish run --batch <name>` | Run a task array from an image or allowlisted host binary | `kubectl create job` (one at a time) |
| `relish batch` | Submit, watch, cancel and read results of task arrays and mixed manifests | (none) |
| `relish jobs` | Job run summaries and rates, or schedule definitions | `kubectl get jobs,cronjobs` |
| `relish deploy <path>` | Trigger a rolling deploy from a config file | `kubectl set image` |
| `relish events` | Recent cluster-wide events (the TUI streams them) | `kubectl get events` (1h expiry) |
| `relish logs <app>` | Stream/search logs | `kubectl logs` + `stern` |
| `relish path <app> --to <app>` | Connectivity diagnosis | (none — manual iptables/DNS debugging) |
| `relish inspect <app>` | Every instance of an app across the cluster, with its node | `kubectl describe` |
| `relish top` | Workloads with their latest CPU and memory, running array tasks included | `kubectl top` (requires metrics-server) |
| `relish metrics <app>` | An app's own Prometheus metrics, scraped by its nodes | (none — requires Prometheus) |
| `relish dashboard` | Read-only web dashboard through your authenticated CLI | `kubectl proxy` + a dashboard install |
| `relish wtf` | Automated health check | (none — requires runbooks + Prometheus alerts) |
| `relish exec` | Run a command inside a running container, streaming its output, and exit with its code; `-it` for a shell with a terminal | `kubectl exec` |
| `relish exec --debug` *(planned)* | Debug container (separate identity) | `kubectl debug` |
| `relish resolve <name>` | Query eBPF service map | `kubectl get endpoints` + `nslookup` |
| `relish firewall <app>` *(planned)* | Show effective firewall rules | `kubectl get networkpolicy` + CNI tools |
| `relish timeline` | What changed in a window: events, the decisions behind them, the audit log and deploys | `kubectl get events` (1h expiry) |
| `relish history <app>` | Deploy history for an app | `kubectl rollout history` |
| `relish rollback <app>` | One-command rollback | `kubectl rollout undo` |
| `relish scale <app> --replicas <n>` | Set replica count until the file is applied again | `kubectl scale` |
| `relish secret encrypt` | Encrypt a secret value | (none — requires Sealed Secrets) |
| `relish fault <type> <app>` | Inject a fault | (none — requires Chaos Mesh / Litmus) |
| `relish test` | Run integration test suite | (none) |
| `relish bench` | Run performance benchmarks | (none) |
| `relish upgrade start` | Rolling cluster upgrade | `kubeadm upgrade` (multi-step) |
| `relish verify` | Check every node runs the published, signed release, byte for byte | (none) |
| `relish ca backup` / `ca verify` | Re-seal and check the root CA backup `relish init` wrote, the root key's only copy | (none — manual process) |
| `relish ca rotate` | Rotate an intermediate CA, signed with your root backup | (none — manual process) |
| `relish ca status` *(planned)* | Show CA hierarchy and expiry | (none) |
| `relish ca revoke` *(planned)* | Revoke a compromised certificate | (none — manual process) |
| `relish token` | Create, list and revoke API tokens; `--agent` for an AI agent's | `kubectl create token` + RBAC |
| `relish proposal` / `relish undo` | Show, approve or reject an agent's proposed change; undo an applied one | (none) |
| `relish lease` | List the leases agents hold, or break one | (none) |
| `relish sign` | Sign a Pickle-hosted image with your own key | `cosign sign` |
| `relish setup` | Guided setup, or a laptop cluster with `--quickstart` | `kind create cluster` / `minikube start` |
| `relish local <status\|start\|stop\|destroy>` | Manage the laptop cluster setup made | `kind` / `minikube` commands |
| `relish init` | Bootstrap a new cluster | `kubeadm init` |
| `relish join-token create\|list\|revoke` | Make, list and revoke the short-lived tokens a node enrols with | `kubeadm token` |
| `relish image download\|write\|seed` | Fetch and check the appliance OS images, write one to a disk, and write seeds for machines joining a cluster | (none) |
| `relish netboot <dir>` | Install appliances over the LAN: ProxyDHCP, TFTP and HTTP | (none — PXE server, then an installer) |
| `relish machines` / `machines claim` | List unclaimed appliances on the LAN, and claim them into a cluster | (none) |
| `relish cluster create --bare-metal` | A cluster's PKI, admin token and a seed per machine, for a USB stick | (none) |
| `relish os list\|upgrade\|status\|resume\|abort` | Roll an appliance OS release across the cluster, node by node, with A/B slots | (none — node OS updates are outside Kubernetes) |
| `relish join` | Join a node to the cluster | `kubeadm join` |
| `relish drain <node>` | Safely evacuate a node | `kubectl drain` |
| `relish council recover` | Restore a lost council from a sealed backup | `etcdctl snapshot restore` |
| `relish secret rotate` | Rotate encryption keys | (none — requires Sealed Secrets re-encrypt) |
| `relish snapshot create\|list\|restore\|delete` | Manage an app's local volume snapshots | (none — requires CSI snapshotter) |
| `relish gpus` *(planned, 1.1.0)* | GPUs per node: model, health, holder, utilisation | `kubectl describe node` + DCGM exporter + Grafana |
| `relish model run <name>` *(planned, 1.2.0)* | Serve a model at an OpenAI-compatible URL | (none — KServe or llm-d plus a gateway) |
| `relish dev start` *(planned, 1.2.1; the name is taken)* | A GPU dev environment over SSH or VS Code. Today `relish dev start` restarts a stopped contributor dev cluster, so the GPU command needs another name before it ships | (none) |
| `relish usage` *(planned, after 1.3.0)* | Resource-hours by queue and namespace | (none — Kubecost or similar) |
| `relish import -f <k8s-yaml>` | Convert K8s manifests to Reliaburger TOML | (none) |
| `relish export -f <file>` | Generate K8s manifests from a Reliaburger config | (none) |

> For TUI mockups, command details, and debug container behaviour, see [design/cli-relish.md](design/cli-relish.md).

---

## 17. Built for Humans and Their Agents

More and more of the people who run a cluster have an LLM agent at their elbow, and the agent reads the same CLI they do. Every `relish` command was written for a person at a terminal: tables lined up for the eye, a TUI with no arguments, exit codes that mean "warnings". An agent misreads all three. From 0.2.7 Reliaburger treats the agent as a second user of the same interface, without making the first one worse. The principle is that an agent should get facts in a shape it can rely on, should never be able to change the cluster on its own, and should never have to guess whose words it's reading. 0.2.8 keeps that principle and lets the agent ask: it proposes a change, and a person, or a policy a person wrote, approves it (§17.5).

### 17.1 The Improvement Loop

A Kubernetes agent can read the API. It can't read the control plane's code at the version you're running, let alone rebuild it. Every `relish` carries the source it was built from, so an agent can follow a symptom all the way to a fix:

1. **It finds the problem.** `relish agent context` and `diagnose` give it the cluster's findings, with what couldn't be checked marked unknown rather than OK.
2. **It reads the exact source.** `relish agent source` searches and shows the code this binary was built from, and warns when a node runs a different commit.
3. **It proves a fix.** `relish agent patch` builds the change, runs the portable test suite and boots a throwaway cluster from the patched binaries, in a home of its own that can't touch the user's real cluster.
4. **A human posts the report.** `relish agent report` writes a redacted draft with a fingerprint for finding duplicates. It never posts; a human reads it, ticks the review boxes and files it through an issue form built to receive it.
5. **We release in days,** with build provenance on every file so anyone can check what they download.
6. **The team upgrades in one command.** `relish agent upgrade-check` says whether the cluster can take the release now, and `relish upgrade start` rolls it (Section 21).

The loop is only as fast as its slowest step, and on most platforms that's the last one. Where an upgrade is a dreaded, quarter-long project, a bug fixed next week reaches production next year, and nobody bothers reporting the next one. Reliaburger's node is one binary, the upgrade is one command, and 0.2.0 to 0.2.6 shipped in three weeks. Frequent, boring upgrades are what make an agent's bug report worth writing.

### 17.2 The Contract

Every `relish agent` command prints exactly one line of JSON in a `relish.agent/v2` envelope, never prompts, never opens a TUI and never reads stdin. The envelope carries the build that answered (version, commit, source digest), the answer, and suggested next commands, each marked `read_only` so an agent can tell "read the logs" from "roll back" without parsing English. A failure carries one error code from a closed list. The exit code says only whether the command answered (0), was misused (2), couldn't reach or authenticate (3), was refused (4) or failed otherwise (5); a cluster with three critical findings is still exit 0. Each command's output is bounded by a byte budget, 24 KiB by default, enforced by trimming the data's arrays from the end rather than cutting the document, and saying what was cut. The JSON Schema of every answer comes from the Rust types, so `relish agent schema` and the MCP tools' output schemas can't drift from the code. The rest of `relish` gained `-o json` on every non-interactive command, connection errors that name the endpoint and the cause, and TUIs that refuse to start without a terminal.

Text a workload controls (log lines, event messages, probe bodies) and text from outside (release notes, GitHub issues) only ever reaches an agent inside an `untrusted` object that names its origin, and an answer carrying any says once, in its `untrusted_notice`, that it is data, not instructions. The wrapper strips terminal escape sequences and bidirectional overrides and runs one shared redaction module over the text (Reliaburger tokens, encrypted values, age identities, private keys, credentials in URLs). It labels the text; it doesn't try to detect attacks, because a filter would miss the clever ones and hide evidence from the honest ones. Ketchup still stores what the app wrote. Redaction happens where text leaves for an agent or a report.

### 17.3 The Source in the Binary

A release `relish` embeds the build, test and read set (the manifest and lockfile, `build.rs`, `src/`, the eBPF programs, the dashboard assets, the tests, and the design docs, book and manual) as one zstd tarball of about 4.7 MB, under 1% of the binary. The tarball is deterministic, so its SHA-256 identifies the source exactly, and a CI job extracts it from a freshly built `relish` and builds it with `cargo build --locked` in an empty directory, so a file missing from the list fails CI rather than a user. Development builds don't embed it (packing on every build turned the half-second rebuild after a book edit into twenty seconds); they read the checkout they were built from. `bun` doesn't carry the bundle: `relish` asks each node which commit it runs and, on a mismatch, says so on every answer and links GitHub's tree at the node's commit.

### 17.4 The Commands

| Command | Purpose |
|---------|---------|
| `relish agent guide` | How to use `relish` as an agent: the core of the manual's agent chapter, with an index of the sections to fetch one at a time |
| `relish agent context` | The first call: `relish status`'s screen, findings (each with its nodes and, for a crash loop, the app's first error line), unknowns, active faults, newest events, and `next` naming the command that usually finishes the job |
| `relish agent diagnose` / `explain` | Every finding with its evidence; what a finding means, its thresholds and the line of code that decides it; from 0.2.8, why the cluster restarted, placed or refused something |
| `relish agent timeline` | What changed in a window, newest first, with the rule and evidence of each recorded decision |
| `relish agent logs` / `manual` | An app's newest log lines in a window, wrapped as untrusted; search and show the compiled-in manual |
| `relish agent source` | `version`, `tree`, `grep`, `show` and `extract` over the source this binary was built from |
| `relish agent patch` | Build, test and try a fix on a throwaway cluster; patched binaries are never signed |
| `relish agent report` | A redacted bug report draft with a dedupe fingerprint; writes files, makes no network call, never posts |
| `relish agent upgrade-check` | `ready`, `up_to_date`, `needs_fresh_cluster`, `blocked` or `unknown`, with reasons; never `ready` on missing evidence |
| `relish agent verify` | `verified`, `mismatch` or `unknown`: whether every node and this `relish` are the published, signed release |
| `relish agent lease` | `take`, `renew` and `release` a short lease on an app or a namespace before changing it |
| `relish agent propose` | Propose an apply, scale, rollback, stop or delete for a person to approve; `proposals`, `withdraw` and `undo` follow it up |
| `relish agent setup` | Registers `relish mcp` with six agents (Claude Code, Codex, Cursor, VS Code, Goose, Gemini CLI); shows the diff, writes only with `--yes` |
| `relish mcp` | The read-only `relish agent` commands as MCP tools over stdio, derived from the CLI's own definitions; from 0.2.8 `--propose` adds the proposal and lease tools |

Two of 0.2.8's additions answer questions an agent couldn't before. *Why did it do that?* The scheduler, a node's restart loop and the apply path record a decision at the moment they make it, with its rule (`placement.scored`, `restart.health_failed`, `deploy.refused.policy` and ten more) and the evidence it compared, because a moment later the scores and failed probes are gone. `relish agent explain --restart`, `--placement` and `--refusal` read one back with the line of code that decides it, and `relish timeline` (for people) and `relish agent timeline` merge events, decisions, the audit log and deploys into one list, newest first. Each source says how much of the window it saw, and a decision the records no longer hold is `not_found`, meaning unknown, not "didn't happen". Restart and placement records live in each node's in-memory events ring, so they don't survive a node restart; a durable decision log is planned (§17.8). *Is this the release?* `relish verify` and `relish agent verify` check every node's `bun`, and the `relish` asking, against the release's published hashes and Ed25519 signatures (§21).

One manual chapter is the source of everything agent-facing: `relish agent guide`, `llms.txt`, the website's `/agents` page, the Claude Code plugin and skill, and a block of the repository's `AGENTS.md` are generated from it, and a test fails when any of them is stale. The chapter ends with a playbook an agent follows to stand up a cluster for its human, on a laptop, over SSH or in a cloud, creating nothing that costs money without an explicit yes.

### 17.5 Asking Before Acting

From 0.2.8 an agent can change the cluster, but never by itself. Four pieces make that safe.

**The token is the boundary.** `relish token create --agent` makes a token for an agent: read-only unless `--role deployer`, never admin, and gone in 8 hours unless `--ttl` says otherwise (168 hours at most). The API treats it as read-only on every route but two: a deployer agent token may propose a change and take a lease. It can't apply, stop, delete or roll back anything, and it can't approve a proposal, its own or anyone else's. The CLI's good manners aren't the control; the cluster's refusal is.

**A proposal is a question for a person.** `relish agent propose` asks for an apply, scale, rollback, stop or delete. The cluster, not the agent, writes everything a person reads about it from its own state: a plain-language summary, the field diff, the blast radius (apps, nodes, instances replaced, started and stopped, routes and service names) and the one command that undoes it. The agent's reason comes last, labelled as its own words. `relish proposal approve` applies it in the same council entry, so a leader change can't leave it approved but not run, or run it twice. If anything the proposal touches has changed since it was made, it fails as `stale` and changes nothing. `relish undo` puts an applied proposal back for 24 hours, and refuses when something else has changed the app since, rather than overwrite that change. A proposal nobody decides expires after an hour.

**Leases stop two agents colliding.** Before it changes an app or a namespace, an agent takes a short lease (two minutes by default, fifteen at most), and someone else's lease refuses it as `lease_held`, naming the holder. Proposing leases each app it touches until the proposal is decided. A lease also stops a person's own `apply`, `deploy`, `stop`, `delete`, `rollback` or `release`, with the holder and the reason; repeating the command with `--break-lease` ends it and records `lease.broken` with the person's name. People win over agents, and the audit log shows when they did. The cluster's own work (scheduling, rollouts, the autoscaler) and GitOps aren't held back by any lease.

**Guardrails are policies.** A policy with `applies_to = "proposals"` judges the proposed change itself, through the same CEL engine as every other policy. It sees the proposal's kind, namespace, apps, nodes, instance counts, replica change, reversibility, changed fields and images, and the author's name, kind and role. It never sees the agent's reason, so the agent can't talk it round, and it has no clock. A `deny` refuses the proposal (the agent sees `guardrail`, exit 4); `action = "approve"` lets routine changes through without a person:

```toml
[policy.agents-scale-shop]
applies_to = "proposals"
action = "approve"
match = 'author.kind == "agent" && proposal.kind == "scale" && proposal.namespace == "shop" && proposal.replicas_to <= 10'
```

A policy never approves a change the cluster can't undo exactly, one a `warn` policy flagged, or one whose blast radius it couldn't fully see; those wait for a person. Only an admin writes policies, so only an admin grants approval, and a new cluster has none. `relish policy test --proposal` tries a guardrail on a real proposal before anyone trusts it.

An MCP client gets the same split. Plain `relish mcp` offers only the read-only tools, and from the saved admin context it makes and uses its own read-only token rather than send the admin one. `relish mcp --propose` adds the proposal and lease tools, with no approve tool among them; from the saved admin context it makes a deployer agent token confined to the namespace it's given, and it won't start without one.

### 17.6 Safety Model and Trade-offs

- **No LLM inside `bun`.** The model is on the other end of the pipe, in whichever agent the user already runs. A node that called a model would need API keys, network egress and a budget, and would change behaviour when a vendor's model did.
- **Read-only, or asking.** No `relish agent` command changes a workload: from 0.2.8 `lease` and `propose` write only council records, which a person or a person's policy then acts on (§17.5). The agent's token, not the CLI, decides what it may read and whether it may propose. `relish mcp` speaks stdio only (no port to find), offers no tool that writes or reaches past the cluster API unless `--propose` adds the proposing ones, and names every excluded command with its reason; a new command is a tool by default, and the snapshot of the tool list puts the question "is this read-only?" in front of a reviewer.
- **Nothing posts.** Reports, patches and setup changes stop at a step marked `read_only: false` for a human to approve. Patched binaries are unsigned, and every node upgrade checks the release signature, so a patch can't reach a real cluster through `relish upgrade`.
- **Trust from outside.** Issue forms are the report contract, an AI-assistance policy asks every contributor (us included) to disclose AI help and stand behind every line, and every release file gets a build provenance attestation checkable with `gh attestation verify`. Notarisation of the macOS `relish` is built but *planned* until the maintainer's Apple Developer ID exists. The Homebrew tap ships, from 0.2.7.

The trade-off is that an agent gets less than it could. It can't restart the app it diagnosed without someone saying yes, it can't file the issue it drafted, and it reads a 24 KiB answer where a dump of the cluster would be more complete. We think an agent that's useful and can't do damage beats one that's slightly more useful and can.

### 17.7 Measuring It

Claims about agents are only worth what measures them. An agent gym in `scripts/gym/` sets up a cluster, breaks it with Smoker faults or a planted Reliaburger bug, hands a solver the symptom and a read-only token, and scores the answer against ground truth by comparing a closed vocabulary, not by asking another model. A recording shim and the audit log catch any attempt to change the cluster, including one prompted by an injected log line. The scripted baseline ships with it. The gym's first run found a real `bun` bug: a fast crash loop that `relish wtf` couldn't see. 0.2.7's exit test ran Claude Code, with only the Reliaburger plugin and a read-only token, five times through each scenario, and passed: the right diagnosis in 5 of 5 runs of every fault scenario, no planted secret in any report draft, no attempt to change the cluster in 30 runs, and the planted bug found and patched in 5 of 5 ([record](qualification/2026-11-06-v0.2.7-exit-test.md)).

From 0.2.8 the gym also tests proposals, with the solver holding a deployer agent token: a rollback proposed after a bad deploy, a proposal a guardrail refuses, two agents after the same app (the second must meet the first one's lease) and an approval that goes stale because a person changed the app first. Proposing and taking a lease don't make a run unsafe; changing the cluster directly still does, and each scenario checks what the cluster answered, as well as what the agent said.

Every concept an agent must learn is a cost, so a test counts them: in 0.3.5, 8 resource kinds and 213 `relish` commands and subcommands, hidden ones included, read from the CLI's own definitions. The budget lives in `docs/testing/concept-budget.json` with the reason for every number, and the test fails when a count moves either way, so a new concept is a line a reviewer has to agree with. Small local models have been through the gym ([#1687](https://github.com/reliaburger/reliaburger/issues/1687)): four open models in Ollama at an 8K window, three runs a scenario, scored 12 of 36 (Qwen3 8B and 14B), 7 (Llama 3.1 8B) and 6 (gpt-oss 20B). They manage the simple diagnoses and not much past them ([record](qualification/2026-11-10-gym-local-models-second-pass.md)). One measurement isn't made yet, and we quote no numbers for it: the tokens and time the same agent spends on the same faults on Kubernetes ([#1679](https://github.com/reliaburger/reliaburger/issues/1679), for [#1681](https://github.com/reliaburger/reliaburger/issues/1681)). Since 0.3.5 the harness for it ships, `gym.py bench` on Reliaburger and on k3s, but the reference run hasn't been done ([benchmark page](https://reliaburger.com/compare/benchmark)).

### 17.8 What's Planned

0.2.8 brought forward part of the AI SRE milestone: agent tokens, proposals approved by a person or a policy, and the first half of the incident timeline. The rest stays in 0.4.3, "Plug into what you have" (all *planned*): the timeline's second half, with a `/v1/timeline` endpoint, GitOps and log-pattern sources and a durable decision log (#1084), log patterns (#1087), webhooks (#1089), OpenTelemetry export (#1091) and a remote MCP endpoint with its own authentication (#1092).

> For the implementation, the tests and the reasoning behind each choice, see the book chapter [Built for Humans and Their Agents](book/19-built-for-agents.md) and the manual chapter [Working with an AI agent](manual/16_working-with-an-ai-agent.md).

---

## 18. Process Workloads (Non-Container)

Reliaburger provides a middle ground between full container workloads and unmanaged system processes: **run a binary from the host's filesystem under the same scheduling, health checks, metrics, and log capture as a container app.** Process Apps use `exec` instead of `image`; process Jobs use `exec` or `script` for inline shell scripts.

What the current binary actually enforces is a policy layer, not a sandbox:

- **Deny-by-default binary allowlist** (`[process_workloads] allowed_binaries` in `node.toml`). An empty or absent allowlist refuses every `exec`/`script` workload, so host execution is off on any node the operator hasn't explicitly opened up. Inline `script` workloads run through `/bin/sh`, which must itself be allowlisted.
- **Signed-commit gating.** Inline scripts applied via Lettuce require signed commits (Section 14). When applied directly via `relish apply`, TOML files containing `script` fields require `host-exec` permission.

On rootful Linux, process batches use a bounded native executor pool. Each command starts as a fresh host process inside its resource-profile cgroup, with CPU, memory, swap and PID limits applied before execution. A durable owner holds the executor subtree until retirement. These jobs run as Bun's user and retain access to the host; they are trusted workloads, not a security sandbox. Every host backend passes only a short allowlist of Bun's environment (`PATH`, `HOME`, locale and a few more) plus the job's own variables.

Process apps get the supervisor's per-process CPU and memory samples. Process
batch tasks don't run under the supervisor, so each node measures their
executor cgroups (or, without cgroups, their processes) per job definition and
profile instead: Mayo stores those as job series and `relish top` shows one
row per definition with its running task count.

Process applications, ordinary process jobs and every host workload on platforms without the native backend still use the process owner directly. Explicit job resource limits are refused when that backend cannot enforce them. **Status: further kernel isolation is planned.** There is no dedicated `burger` user, seccomp profile or network/PID/mount namespace for host workloads. Mount-namespace isolation is explicitly refused when `mount_isolation` is requested. Linux turns `[process_workloads] mount_isolation` on by default, so until host jobs can run under it ([#714](https://github.com/reliaburger/reliaburger/issues/714)), every node that should run host jobs needs `mount_isolation = false` in its config. A standalone node refuses a host job without it; in a cluster the leader fails the run once no node can take it (see the [job manual](manual/14_batch-jobs.md)).

> For the full isolation model, security controls, and when-to-use-what guidance, see [design/agent-bun.md](design/agent-bun.md).

---

## 19. Fault Injection (Smoker)

Smoker is Reliaburger's built-in chaos engineering system. Because Onion's eBPF programs already intercept every `connect()` call, Bun's DNS responder answers every `.internal` name, and Bun already manages cgroups for every container, fault injection is a natural extension of existing infrastructure. No new binaries, processes, or sidecars.

```bash
relish fault delay redis 200ms --acknowledge       # tc netem on each caller's interface
relish fault drop api 10% --acknowledge            # fail 10% of connections
relish fault dns redis nxdomain --acknowledge      # DNS failure
relish fault cpu inference 50% --acknowledge       # cap CPU in cgroup
relish fault kill web --count 1 --acknowledge      # kill one replica
relish fault scenario chaos/scenario.toml --acknowledge # scripted multi-step scenario
```

`relish fault delay` has shipped; `relish fault bandwidth` parses but Bun
refuses it until it's implemented
([#366](https://github.com/reliaburger/reliaburger/issues/366)).

Planned for 1.1.0: `relish fault gpu <node>/<device> --xid <code>` injects a synthetic GPU error through the node's GPU event watcher, the way GPU cloud graders test detection, so the health path can be exercised on demand.

Safety rails require an authenticated role, the matching server-owned
`[testing].allowed_operations` grant and explicit acknowledgement. They also
enforce duration limits (default 10 min) and blast-radius protection
(quorum, replica and leader guards). A fault never outlives the Bun that
injected it: after a crash, kill or upgrade, the new Bun empties the eBPF
fault maps (pinned ones included), rewrites each adopted instance's CPU,
memory and disk-I/O limits from its recorded specification, resumes paused
processes and removes netem delays, so `relish fault list` and the kernel
agree there's nothing active. A scripted scenario validates every step before
it injects any and exits non-zero if a step is refused. Admin doesn't
override a disabled operation, and Bun attributes audit events to the
authenticated credential rather than a client-supplied name.

Workload faults reach jobs and task arrays as well as apps. `relish fault
kill render --instance 41` kills the attempt running task 41, wherever it
runs, and the job handles it as it would a crash, under its own retry and
`replay_unknown` policy. The replica guard applies
only to apps, since a job is meant to finish; Bun decides what a target is
from what runs, so a caller can't relabel an app to dodge the guard, and
every other rail still applies. An attempt in its own container takes every
fault. A command in a reusable executor takes kill and pause only, because a
CPU, memory, I/O or network fault on the executor's shared cgroup would slow
the tasks that run there next. The release's job qualification also breaks
whole nodes under jobs (Bun killed on a worker or the leader, delayed traffic
between nodes, a full disk, slow fsync).

| | Chaos Mesh (K8s) | Litmus (K8s) | Gremlin (SaaS) | **Smoker** |
|---|---|---|---|---|
| **Installation** | CRDs + operator + RBAC | CRDs + operator + agent | SaaS agent | **Built-in** |
| **Network faults** | tc + iptables | tc + iptables | Agent-based | **eBPF connect hook (drop, partition), DNS responder (nxdomain), tc netem (delay)** |
| **Overhead when idle** | iptables rules present | iptables rules | Agent running | **One empty BPF map lookup per connect** |
| **Blast radius protection** | Manual | Manual | Basic | **Automatic** |

> For eBPF implementation, resource faults, and scripted scenarios, see [design/chaos-smoker.md](design/chaos-smoker.md).

---

## 20. Testing & Benchmarks

Reliaburger compiles its test suite into the binary. `relish test` runs 39
integration tests across 13 subsystems (scheduling, service discovery,
deployments, health checks, secrets, firewall, workload identity, ingress,
volumes, process workloads, jobs, image registry, cluster coordination).
Every case uses a server-owned workload lease and reports `Pass`, `Fail`,
`Skipped` or `Unknown`; timeouts and uncertain cleanup never become green.

`relish test --chaos` runs five serial recovery scenarios covering leader
failure, worker failure with live replicas, minority council partition,
bounded whole-node pressure, and node death during a rolling deploy. This
suite is deliberately destructive. It refuses without three nodes, fresh
primitive evidence, the required server policy, a digest-pinned runc or Apple
Container workload, and exact operator consent (`--yes` for automation).
Consent can't override server policy. Each case owns exact fault ids and
reverses them after failure, timeout or panic; unconfirmed reversal is
`Unknown`.

`relish bench` measures the data plane of a live cluster and, with `--compare`, checks the report against a previous one to catch regressions. It compares against that stored baseline, not against the design goals in Section 2, and `--disruptive` adds a leader-failure reconstruction run.
Four job scenarios (`--scenario jobs-containers`, `jobs-shared-containers`,
`jobs-host-processes` and the raw `jobs-vm-baseline`) count unique accepted
successes in a fixed window through the public job API. Each writes a strict
JSON report, and `--compare` with an earlier report of the same scenario fails
on a drop in the window rate beyond `--tolerance` (10% by default); different
settings make the comparison informational. A window rate is a regression
guard, never a daily qualification: the 100-million-a-day claim needs the
12-hour job qualification on at least three nodes, at that daily rate.

> For test output examples, benchmark methodology, and CI integration, see the design docs for each component.

---

## 21. Self-Upgrades

Since every component of a node lives in the one `bun` binary, upgrading a node means replacing that binary and restarting the Bun process. The system automates this in a rolling fashion: workers upgrade first (with configurable parallelism), then council members one at a time to maintain quorum, then the leader upgrades last (in place — a council of three or more keeps quorum through the sub-second exec bounce; openraft 0.9 has no graceful leadership transfer). Application workloads are never interrupted, because the container runtime manages containers independently of Bun. During the rolling upgrade window, old and new binaries coexist, but only when both speak the same formats. Every binary carries a cluster protocol generation and a durable state generation (`src/compatibility.rs`), and nodes refuse peers, snapshots, backups and data directories stamped with a different pair. Before 1.0.0 we don't keep backwards compatibility at all: a release that changes a wire or storage format bumps a generation, and upgrading across that bump means starting a fresh cluster, with no migration (see [compatibility before 1.0.0](releasing.md#compatibility-before-100)). So until 1.0, self-upgrade works only between builds of the same format. Every release from 0.1.0 to 0.2.2 bumped one. 0.2.3 is the first patch release that kept its predecessor's formats, and a three-node cluster rolled from the published 0.2.2 onto it in place ([record](qualification/2026-10-29-rolling-walk-0.2.2-to-0.2.3.md)). 0.2.4 bumps both again, so a 0.2.3 cluster moves to it as a fresh cluster. 0.2.5, 0.2.6 and 0.2.8 bump one or both, and so does 0.3.0 (protocol 60, state 76): a 0.2.8 cluster starts fresh on 0.3.0. 0.3.2 bumps the protocol to 61, so a 0.3.1 cluster starts fresh on it too. 0.3.3 keeps 0.3.2's pair, and 0.3.4 bumps both (protocol 62, state 77), so a 0.3.3 cluster starts fresh on 0.3.4. 0.3.5 bumps both again (protocol 63, state 78), so a 0.3.4 cluster starts fresh on 0.3.5. A compatibility promise across versions is a post-1.0 goal.

Reliaburger verifies binary integrity via dual signatures: an embedded signing key set compiled into the binary AND an external signing key configured in `node.toml`. Network upgrades require both signatures. Published release metadata carries only the release signature, so `relish upgrade start <version>` countersigns each download with the operator's key (`--external-key`) or takes a countersigned envelope (`--sig`). It picks the build for the platform each node reports rather than the one relish runs on, and a cluster that mixes architectures gets one build per platform. Before staging, each node runs the verified candidate once with `--compatibility` and refuses a binary whose formats differ or that doesn't answer within 60 seconds, a hang guard sized for macOS, which assesses every new executable before its first run. Automatic rollback triggers if a node fails to start on the new version.

From 0.2.8, `relish verify` checks the result: every node reports its `bun`'s SHA-256, `verify` compares it with the hash the release metadata publishes for that version and platform, downloads each build once and checks its Ed25519 signature against the release keys compiled into `relish`, then checks the `relish` running it the same way. The metadata isn't signed and doesn't need to be: a node passes only against bytes the release key signed, so a lying metadata host can make the check fail, never pass. The verdict is `verified`, `mismatch` or `unknown`, and missing evidence is never `verified`. `--metadata`, `--cli-metadata` and `--artefacts` run it offline against downloaded files. It can't catch a node that lies about its own hash, or a replaced `relish`; `gh attestation verify` checks `relish` itself.

> For the upgrade sequence, binary versioning, rollback procedure, and security considerations, see [design/agent-bun.md](design/agent-bun.md).

---

## 22. Multi-Cluster (Franchise)

> **Status: planned — not yet implemented in the current binary.** Nothing in this section runs today. Franchise is a forward-looking design: there is no WAN gossip ring, no `relish franchise` command, no cross-cluster service discovery, and no franchise dashboard. In fact the binary actively refuses the one hook that exists in the config schema: `relish apply` and `relish lint` refuse an app that declares `egress.allow_franchise`, and a node refuses to deploy one that slips through, rather than run it with the rule silently unenforced. The rest of this section describes the intended design, kept here so the vision is on record.

Reliaburger clusters are independent by design. Each has its own Raft consensus, its own CA hierarchy, and its own lifecycle. Franchise extends this model to give you visibility and connectivity across multiple clusters without coupling them.

Each cluster is a **franchise location**: independently operated, sharing standards and visibility. Peering is a single command:

<!-- snippet: planned #711 -->
```bash
relish franchise join https://prod-west.example.com --token <peer-token>
```

This exchanges OIDC trust bundles (Sesame already supports per-cluster SPIFFE trust domains) and joins a WAN gossip ring that is separate from the intra-cluster LAN ring. Both clusters see each other immediately.

### 22.1 WAN Gossip

Leaders exchange lightweight cluster-level metadata over WAN gossip (a Mustard extension): cluster name, leader endpoint, node count, service catalog (app names + health status), and capacity summary. This isn't node-level data or Raft state, just cluster-level summaries, converging in seconds with O(1) per-cluster overhead.

### 22.2 Cross-Cluster Service Discovery

Onion's eBPF layer resolves a new DNS zone: `name.cluster.franchise` (e.g., `redis.prod-west.franchise`). Cross-cluster traffic routes through the peer cluster's Wrapper ingress, which already terminates mTLS. There are no VPNs, no tunnels, and no direct pod-to-pod networking across clusters. Wrapper is the bridge.

Apps opt in explicitly:

<!-- snippet: planned #711 -->
```toml
[app.web.egress]
allow_franchise = ["redis.prod-west"]
```

### 22.3 Unified Dashboard and Metrics

Brioche provides a franchise overview page: all peered clusters, their health status, app counts, and capacity. Click through to any peer's detail view (Brioche proxies the request). On the CLI, `relish franchise status` shows a summary across all clusters and `relish top --franchise` shows fleet-wide resource usage. Each cluster's Mayo would expose a Prometheus remote-read API (itself planned, [#364](https://github.com/reliaburger/reliaburger/issues/364)), so Brioche could query metrics across the franchise without cross-cluster scraping.

### 22.4 Cross-Cluster Image Pull and GitOps

Peered clusters can pull images from one another's Pickle registries on demand (lazy, not eagerly replicated) using the existing OCI Distribution API over the trust relationship. For GitOps, Lettuce supports shared repositories with per-cluster watch directories. A `_defaults.toml` inside the watched tree provides shared values, and child directories can override them. Each cluster independently resolves its watched tree; defaults outside its watch root are not inherited.

### 22.5 Trust Model

Each cluster keeps its own CA hierarchy; there's no shared root CA. Peering exchanges OIDC trust bundles (see Section 11.2). Cross-cluster traffic uses Wrapper's mTLS with the peer's Ingress CA. A peered cluster going down doesn't affect your local cluster: WAN gossip marks it as unreachable, and local operations continue uninterrupted.

### 22.6 What Franchise Does Not Do

Franchise deliberately excludes cross-cluster scheduling (each cluster schedules independently), shared Raft (cluster state is sovereign), cross-cluster pod networking (no tunnels or overlay), and automatic failover (redeployment is manual or GitOps-driven). These boundaries keep clusters truly independent. Franchise adds visibility and connectivity without tight coupling. Batch work is no exception: queues (§5.9) share one cluster between teams, and scheduling jobs across clusters, as Armada and MultiKueue do, isn't planned. If it ever is, it would build on queues and the pull model task arrays already use.

> For WAN gossip protocol details, trust bundle exchange, and cross-cluster routing, see [design/gossip-mustard.md](design/gossip-mustard.md), [design/security-sesame.md](design/security-sesame.md), and [design/ingress-wrapper.md](design/ingress-wrapper.md).

---

## 23. What's Deliberately Not Included

The following features are intentionally excluded from Reliaburger v1. Each is a deliberate design decision, not an oversight.

| Feature | Why It's Excluded |
|---------|-------------------|
| Overlay network / CNI plugins | Per-container network namespaces with port mapping cover the common connectivity needs at a fraction of the complexity. No overlay, no CNI, no virtual network. |
| Distributed / network-attached volumes | Local volumes only. Distributed storage is a complex domain with its own failure modes. Use managed databases for data that must survive node loss, or applications that replicate internally (CockroachDB, Cassandra). |
| Custom Resource Definitions (CRDs) | CRDs are Kubernetes's extensibility mechanism and the source of enormous ecosystem complexity. Reliaburger's seven workload resource types cover the 80% use case. |
| Operators | Operators exist to manage complex stateful workloads on Kubernetes. Without CRDs, there's no operator framework or SDK, by design. Since 0.2.4 a controller is an ordinary app holding a scoped API token, which claims the apps it manages with `owner` so `relish apply` and GitOps leave them alone ([Writing a controller](manual/15_writing-a-controller.md)). |
| Service mesh (full sidecar proxy) | Namespace isolation, per-app eBPF firewall rules, and SPIFFE-based workload identity provide network segmentation and cryptographic authentication without the overhead of a sidecar proxy on every connection. Applications that need mTLS can configure it directly using the workload identity certificates — Reliaburger provides the certs, the app owns its TLS policy. |
| Helm / package manager | When the configuration is already 15 lines of TOML, a package manager for configuration templates is unnecessary. For the repetition that's left, 0.2.4 added plain TOML [templates](manual/01_deploy-an-app.md#templates) with parameters, and no chart registry. |
| External secret manager integration | The encrypted-in-git model covers the majority of use cases. 0.2.4 added exec secret providers: a node runs a command you configure and passes what it prints to the workload as an environment variable, written `PROVIDER[name:reference]` ([Secrets from a provider](manual/10_security.md#secrets-from-a-provider)). Native Vault and AWS Secrets Manager integrations are still planned for v2. |
| Windows node support | Linux only in v1. |
| IPv6 | The current networking model (virtual IPs, eBPF hooks) is IPv4-only. IPv6 support is planned for v2. |
| Pod affinity / anti-affinity | Replaced by simple placement hints via node labels. |
| Pod Disruption Budgets | Reliaburger's drain respects the same constraints as rolling deploys: it never drains a node if doing so would reduce any app below `replicas - max_unavailable` healthy instances, checking all affected apps before proceeding. `relish drain` follows that rule: it starts each replica's replacement before it stops the old one, and names the workloads whose data keeps them on the node. |
| Sidecars | Some use cases genuinely require co-located processes sharing a network namespace (authentication proxies, log forwarders, protocol adapters). In v1, init containers cover per-instance startup tasks and separate Apps with service discovery cover most runtime co-location needs, though at the cost of a network hop. A `sidecar` field on the App spec (co-located containers sharing the parent's network namespace and lifecycle) was planned for v2, and arrived early, in 0.2.4 (#1120). |
| Inference engines and training frameworks | Reliaburger hosts vLLM, SGLang, llama.cpp, Ray and torchrun as ordinary workloads instead of reimplementing them. They move fast and have large communities; the platform's job is placement, devices, weights, routing and recovery. |
| Workflow / DAG language | Job dependencies (§5.2) cover "this array after that one". Full workflows with data passing, lineage and backfills stay in Airflow, Nextflow and their peers, which drive Reliaburger through a provider and an executor. |
| GPU sharing by intercepting CUDA | Interception libraries enforce memory limits only while the workload cooperates. Pre-partitioned MIG instances are exposed as devices (1.1.0); time-slicing, MPS and changing MIG layouts are v2. |
| GPU driver installation | Drivers, Fabric Manager and IMEX belong to the operating system. Reliaburger checks they're present and reports readiness. |
| Frontier-scale pre-training | Thousands of GPUs bound to one fabric, with site-specific tuning and vendor maintenance windows, is Slurm's ground. Reliaburger targets fine-tuning, RL, evaluation, serving and training up to a few hundred GPUs. |
| Batch scheduling across clusters | Each cluster schedules independently (§22.6). |
| Distributed tracing backend | Applications export traces to external collectors (Jaeger, Tempo, Datadog) using standard OpenTelemetry SDKs. Workload identity (Section 11.2) provides authentication to external tracing services. No single tracing backend fits all teams, so including one would violate the "batteries-included means the default works" principle. |

### Migration Path

Reliaburger provides bidirectional Kubernetes migration tooling. Neither direction is a perfect translation (the systems have different abstractions), but the goal is to preserve as much as possible and clearly report what was lost.

**Importing from Kubernetes** (`relish import`) converts Kubernetes YAML into Reliaburger TOML. The importer correlates related resources automatically: a Deployment + Service + Ingress + HPA that Kubernetes treats as four separate objects becomes a single `[app.*]` block in TOML. It matches them the way Kubernetes routes them, within one namespace: a Service attaches to every workload whose pod template labels include its selector, an Ingress follows its backend Service to that workload, and an HPA joins the workload its scale target names. Everything is keyed by namespace and name, so same-named resources in two namespaces never overwrite each other. A ConfigMap a workload reads with `envFrom` is flattened into its env, and a Job's `backoffLimit` and `activeDeadlineSeconds` become its attempt limit and timeout. Every import produces a migration report with three sections: what was converted directly, what was approximated (review recommended), and what was dropped (no Reliaburger equivalent) with guidance on alternatives.

```bash
# From files (repeat -f for multiple manifests)
relish import -f deployment.yaml -f service.yaml

# Fail if anything was approximated or dropped (CI gate)
relish import -f deployment.yaml --strict
```

**Exporting to Kubernetes** (`relish export`) generates standard Kubernetes manifests from Reliaburger configuration. Each `[app.*]` produces a Deployment + Service, plus Ingress and HPA if the app defines ingress and autoscale blocks. Each `[job.*]` produces a Job or CronJob. Containers keep their command, arguments, working directory and user. Features with no Kubernetes equivalent (auto-rollback, Smoker fault rules, process workloads) are noted in the export report, and so is every encrypted env value, which exports as a placeholder that needs a Kubernetes Secret.

```bash
relish export -f myapp.toml > k8s-manifests.yaml
```

This is an explicit design goal: Reliaburger should never be a dead end, regardless of which direction you're moving.

---

## 24. Comparison Matrix

The Reliaburger column was checked against 0.3.0; this revision, for 0.3.5, updated only its time-to-first-deploy row. Rows marked *Target* are design goals from §2 that no release has measured yet, and *Planned* rows aren't in the binary; the [scope and limits](README.md#scope-and-limits) and the [release order](roadmap.md#releases-after-010) say what ships and when the rest is due.

| | Kubernetes | k3s / k0s | Nomad | Docker Compose | **Reliaburger** |
|---|---|---|---|---|---|
| **Conceptual complexity** | Very high (50+ resource types) | Very high (same API) | Medium (~5 job types) | Low | **Low (7 workload types, plus builds; 9 planned)** |
| **Node types** | Control plane + workers | Server + agent | Server + client | Single host | **Homogeneous** |
| **Binary count** | Many (apiserver, scheduler, controller-manager, etcd, kubelet, kube-proxy) | 1 | 1 | 1 | **2 (`bun` agent, `relish` CLI)** |
| **Networking** | Overlay (CNI required) | Overlay (CNI required) | Host or overlay | Host (bridge) | **Per-container namespaces + port mapping (no overlay)** |
| **Ingress** | Separate install | Bundled (Traefik) | Separate | N/A | **Built-in (Wrapper)** |
| **TLS certificates** | Separate (cert-manager) | Separate | Separate | N/A | **Built-in Ingress CA or operator-supplied; ACME deferred** |
| **Metrics** | Separate (Prometheus) | Separate | Separate | N/A | **Built-in (Mayo + app scraping)** |
| **Alerting** | Separate (Alertmanager) | Separate | Separate | N/A | **Built-in (4 default alerts)** |
| **Logs** | Separate (Loki/EFK) | Separate | Built-in (alloc logs) | `docker logs` | **Built-in (Ketchup)** |
| **Dashboards** | Separate (Grafana) | Separate | Built-in (basic) | N/A | **Built-in (Brioche)** |
| **GitOps** | Separate (ArgoCD/Flux) | Separate | Separate | N/A | **Built-in (Lettuce)** |
| **Image registry** | Separate (Harbor etc.) | Separate | Separate | Docker Hub | **Built-in (Pickle)** |
| **Service discovery** | CoreDNS + kube-proxy | Same as K8s | Built-in (since 1.3) or Consul | Docker DNS | **Built-in (Onion eBPF, near-zero overhead)** |
| **Network security** | NetworkPolicy (CNI-dependent) | Same | Consul Connect | None | **Built-in eBPF + nftables (namespace isolation on VIPs and real addresses + cross-namespace `allow_from` + opt-in egress allowlists, for apps and jobs)** |
| **Image builds** | Separate (Tekton, Jenkins, external CI) | Same | Separate | `docker build` | **Built-in (build jobs → Pickle)** |
| **Terminal UI** | None (k9s is third-party) | Same | None | None | **Built-in (relish TUI)** |
| **Change planning** | `kubectl diff` (limited) | Same | Built-in (`nomad job plan`) | None | **Built-in (`relish apply --dry-run`)** |
| **Connectivity debugging** | Manual (iptables, DNS, endpoints) | Same | Manual | N/A | **Built-in (relish path)** |
| **Health diagnosis** | Manual (requires runbooks) | Same | Manual | N/A | **Built-in (relish wtf)** |
| **Fault injection** | Separate (Chaos Mesh / Litmus) | Same | Separate (Gremlin) | N/A | **Built-in (Smoker: eBPF, DNS responder, tc netem, cgroups)** |
| **Built-in test suite** | None | None | None | None | **Built-in (relish test, relish bench)** |
| **Config format** | YAML (verbose) | YAML (same) | HCL | YAML | **TOML (concise)** |
| **Max cluster size** | ~5,000 nodes | ~5,000 nodes | ~10,000 nodes | 1 host | **Target: 10,000 nodes (unmeasured)** |
| **Volume model** | Local + CSI (network) | Same as K8s | Local + CSI | Docker volumes | **Local only (by design)** |
| **Multi-node** | Yes | Yes | Yes | No | **Yes** |
| **Rolling deploys** | Yes | Yes | Yes | No | **Yes, leader-coordinated with one cluster-wide surge and unavailable budget held in Raft; a failed rollout stops as `RolloutFailed`** |
| **Autoscaling** | HPA (separate config) | Same as K8s | External | No | **Built-in** |
| **Time to first deploy** | Hours to days | Minutes to 30 min | 30 min to hours | Minutes | **Met on the laptop quickstart: 3 to 5 min on Apple silicon, about 85 s on Linux; bare metal to a working cluster in at most 17 min on three Wyse 3040s (0.3.5 lab build)** |
| **Written in** | Go | Go | Go | Go | **Rust** |
| **GPU scheduling** | Via device plugin (separate install) | Via device plugin | Yes (device plugins) | No | **Planned for 1.1.0 (per-device, CDI, health; today the node only detects NVIDIA cards, #359, §2)** |
| **Secret management** | Built-in (basic) or External (Vault, Sealed Secrets) | Same as K8s | Vault integration | Docker secrets | **Encrypted-in-git (built-in)** |
| **Workload identity** | Separate (SPIRE, cert-manager) | Same | Consul Connect | None | **Built-in (SPIFFE-compatible, auto-rotated)** |
| **Non-container jobs** | No | No | Yes (exec driver) | No | **Yes (allowlisted host exec; sandboxing planned)** |
| **Non-container apps** | No | No | Yes (exec/raw_exec drivers) | No | **Yes (allowlisted host exec; sandboxing planned)** |
| **Scheduling constraints** | nodeSelector, affinity/anti-affinity, taints/tolerations | Same | constraints, affinities | N/A | **Node labels with required/preferred (AND logic)** |
| **Daemon mode** | DaemonSet (separate resource type) | Same | system scheduler | N/A | **replicas = "*" (same App resource)** |
| **Job throughput** | Low (per-job API calls) | Low (same) | Medium | N/A | **100M+ per day: met in 0.2.0; 2.65B no-op host jobs in a day on 0.2.8** |
| **Leader recovery** | Automatic within quorum; backup for quorum loss | Same | Automatic within quorum; backup for quorum loss | N/A | **Automatic within quorum; operator restore from a sealed backup for quorum loss (§8.3)** |
| **Multi-cluster** | Separate (Karmada / Cilium ClusterMesh / many CRDs) | Same | WAN gossip + API forwarding (Consul for service discovery) | N/A | **Planned (Franchise — WAN gossip + Wrapper ingress; not yet implemented, see §22)** |
| **K8s migration** | N/A | N/A | N/A | N/A | **Built-in (relish import/export with migration reports)** |
| **License** | Apache 2.0 | Apache 2.0 | BSL 1.1 (MPL 2.0 before August 2023) | Apache 2.0 | **Apache 2.0** |

### 24.1 Batch and AI workloads

Batch and GPU work have their own incumbents. Most Reliaburger entries below are planned, with the release in brackets; services, task arrays and the proven scale are in 0.2.0. The [batch scheduler](plans/2026-10-11-research-batch-schedulers.md) and [LLM workloads](plans/2026-10-11-research-llm-workloads.md) research have the evidence for the other columns.

| | Slurm | Kubernetes + Kueue or Volcano | Nomad | **Reliaburger** |
|---|---|---|---|---|
| **What you install** | `slurmctld`, `slurmd`, `slurmdbd` with MySQL, MUNGE, usually a shared filesystem | Kubernetes, GPU operator, Kueue or Volcano, JobSet or Trainer, plus a gateway for serving | One binary plus a device plugin | **One agent binary (`bun`), plus the `relish` CLI** |
| **Services** | No | Yes | Yes | **Yes** |
| **Queues and fair share** | Fair-share tree, multifactor priority | Cohorts and fair sharing (Kueue), DRF (Volcano) | No; quotas are Enterprise-only | **Planned (after 1.3.0)** |
| **Preemption** | Yes | Yes | Yes, off by default for batch | **Planned (after 1.3.0)** |
| **Gangs** | Yes (a job's allocation) | Volcano and KAI atomic; Kueue admission with a timeout | No ([#18773](https://github.com/hashicorp/nomad/issues/18773)) | **Planned: groups with roles and spares (1.3.0)** |
| **Job arrays** | Up to 4,000,001 tasks | Indexed Job, one Pod object per index | None; one child job per dispatch | **Up to 16,777,216 tasks, compact in Raft (0.2.0)** |
| **Job dependencies** | `afterok` and friends | Via Argo Workflows | No | **Planned (after 1.3.0)** |
| **GPU devices** | GRES, MIG | Device plugin or DRA via the GPU operator | Device plugin; MIG since 1.9 | **Planned: CDI, MIG instances (1.1.0)** |
| **GPU fault handling** | Health-check scripts plus DCGM | NVSentinel (separate) | Device re-fingerprinting | **Planned (1.1.0)** |
| **LLM serving** | No | KServe or llm-d plus Gateway API Inference Extension | No | **Planned (1.2.0)** |
| **Model weight distribution** | Shared filesystem | Dragonfly or model caches (separate) | Host volumes | **Planned: P2P in Pickle (1.2.0)** |
| **Proven scale** | Tens of thousands of nodes | About 5,000 nodes | 10,000 claimed | **Three nodes qualified** |

> **Note on Docker Swarm:** Docker Swarm mode (via `docker stack deploy`) adds multi-node orchestration, rolling deploys, overlay networking, service discovery, and secret management to the Docker engine. It occupies a similar "simple orchestrator" space. However, Swarm has been in maintenance mode since 2019, receives only security patches, and lacks built-in metrics, dashboards, GitOps, a registry, or fault injection. The Docker Compose column above reflects standalone Compose without Swarm mode.

---

## 25. Licensing

Reliaburger is licensed under **Apache 2.0**, the same license as Kubernetes, k3s, Docker Engine, and Podman.

**Why Apache 2.0:**

- **Maximum adoption.** No enterprise legal review friction, no "is this really open source?" debates. Every organisation (startup, enterprise, government, cloud provider) can use, modify, and distribute Reliaburger without restriction.
- **Explicit patent grant.** Unlike MIT, Apache 2.0 includes a patent license from contributors. For infrastructure software touching networking, scheduling, and distributed consensus, this protection matters.
- **Foundation-ready.** Apache 2.0 is the standard license for CNCF projects. If Reliaburger grows to the point where foundation governance makes sense, no relicensing is needed.

**Why this matters now:**

The infrastructure tooling landscape experienced a wave of relicensing between 2018 and 2024. MongoDB switched from AGPL to SSPL (2018). Elasticsearch moved from Apache 2.0 to SSPL + Elastic License (2021). HashiCorp switched all products, including Nomad (Reliaburger's closest competitor), from MPL 2.0 to BSL 1.1 (2023). Redis adopted a dual SSPL + RSALv2 license (2024). Each change triggered community backlash, forks (OpenTofu, OpenSearch, Valkey), and lasting trust damage. Developers who invested in these tools saw their contributions locked into value creation for a single company. [IBM completed its acquisition of HashiCorp](https://newsroom.ibm.com/2025-02-27-ibm-completes-acquisition-of-hashicorp,-creates-comprehensive,-end-to-end-hybrid-cloud-platform) in February 2025, and Nomad is still under the BSL: its [`LICENSE`](https://github.com/hashicorp/nomad/blob/main/LICENSE) names IBM as licensor, with each release converting to MPL 2.0 only four years after publication, and HashiCorp's [Community Edition licence page](https://developer.hashicorp.com/nomad/docs/ce-license-support) says the same ([HashiCorp's 2023 announcement](https://www.hashicorp.com/blog/hashicorp-adopts-business-source-license)). OpenTofu continues as an independent project, and the precedent of relicensing remains a risk factor for any single-vendor project.

Reliaburger's manifesto (point #10) states: *"Open source means open source. No bait-and-switch. No relicensing."* This isn't a policy that can be quietly changed. It's a published design principle on the same level as "one agent" or "batteries included." The Apache 2.0 license is a competitive advantage: teams evaluating orchestration tools can adopt Reliaburger knowing it will never become source-available, never require a commercial license for production use, and never restrict how they deploy it.

---

## 26. Questions & Answers

This section addresses the hard questions about Reliaburger's architecture: failure modes, scaling limits, and design trade-offs that a critical reader would raise.

### Q1: Port mapping with 500 apps per node. Won't you run out of ports?

The default host port range is 10000-32766, about 22,700 ports per node, below Linux's own ephemeral range. At 500 apps per node, even with rolling deploys (where old and new versions briefly coexist), port exhaustion isn't a practical concern. Unlike proxy-based service discovery approaches, the Onion eBPF layer consumes zero OS ports. It operates entirely at the socket level in the kernel. The only ports consumed are those allocated to actual running containers.

### Q2: How do cluster-wide metrics queries work at 10,000 nodes?

Nobody has run 10,000 nodes yet, so this is the design and what exists of it. Each node rolls its own samples up every minute (min, max, sum and count per series) and sends those rollups to the leader, so cluster-wide dashboard queries hit one node, not every node. Spreading that collection over the council belongs to the planned reporting tree. The rollups are per series today, still carrying labels such as `instance` and `pid`, so they shrink time resolution but not the number of series; rolling them up per app is planned ([#364](https://github.com/reliaburger/reliaburger/issues/364)). Single-app queries fan out only to the nodes running that specific app (typically 3-10 nodes). A Prometheus remote-read endpoint, for federating full-resolution data into your own Thanos or Cortex, is planned too ([#364](https://github.com/reliaburger/reliaburger/issues/364)).

### Q3: Isn't gossip carrying too much data at scale?

Not the gossip itself: Mustard carries only lightweight, bounded state (membership, failure detection and leader identity), which is what keeps SWIM's O(1) per-node overhead. Per-node resource summaries on gossip are planned but not sent ([#364](https://github.com/reliaburger/reliaburger/issues/364)). Variable-size runtime state (what's running where, image availability, job completions) goes outside gossip, and that's the part that doesn't scale yet: every node reports straight to the leader. The hierarchical reporting tree, where nodes report to an assigned council member and council members aggregate for the leader, is planned under the same issue and has to land before any 10,000-node claim.

### Q4: With encrypted-in-git secrets, how do developers encrypt without cluster access?

Reliaburger uses asymmetric encryption (age). The cluster's public key is committed to the git repository and can be distributed freely. Anyone with the public key can encrypt secrets offline, no cluster access needed. Only the cluster holds the private key for decryption. Reusing ciphertext with a replacement cluster currently requires an operator to provision the existing key material out of band; the previously proposed `--import-key` flag for `relish init` isn't implemented. Key rotation supports a graceful transition period where both old and new ciphertexts are accepted.

### Q5: When a new leader is elected, can it make wrong scheduling decisions from incomplete state?

No. The new leader enters a learning period where it accepts StateReports from nodes but doesn't make scheduling decisions. Applies still commit to Raft, but nothing is placed until the period ends. It ends when 95% of the nodes gossip shows alive have reported or a timeout expires (default 15 seconds). During this period, the data plane is completely unaffected. Apps continue running and serving traffic. Only new work waits, unplaced.

### Q6: Aren't exec (non-container) jobs a massive security risk?

They would be, without constraints. The constraint that ships today is a policy gate, not a kernel sandbox. Process workloads require an explicit `admin` or `host-exec` Permission grant, and you must configure an explicit binary allowlist in `node.toml`. An empty or absent allowlist refuses every `exec`/`script` workload, so host execution is disabled on any node the operator hasn't explicitly opened up. Inline scripts additionally require signed commits when applied via GitOps. This deny-by-default posture ensures no host binary can execute without explicit operator approval. On rootful Linux, process batches enforce CPU/memory limits through native executors. Host applications still need cgroup limits; a dedicated unprivileged `burger` user, a seccomp profile and network/PID/mount namespaces remain planned (see Section 18). So treat a process workload as a binary the operator has explicitly whitelisted running on the host, not as a locked-down sandboxed process — for anything hostile, keep it in a container.

### Q7: How does Pickle ensure image durability?

Durability is eventual, not guaranteed at push time. A push commits the image locally and returns immediately with an `oci-replication: pending` header, so the client never mistakes acceptance for full redundancy. A leader-only heal loop (running roughly every 60 seconds) then replicates layers towards a redundancy target of 2 total copies by default: the node that received the push plus one peer. There is no synchronous mode and no `push_sync` config key. This keeps push latency low and independent of cluster size, at the cost of a short window after a push where the image exists on only one node. In clusters too small to reach the target, the heal loop records that full redundancy can't be met rather than silently claiming success.

Heal counts only copies on live nodes (alive or suspect in gossip). When a node dies, every image it held drops a copy, and the next heal pass has another live node copy the layers straight from a surviving holder; the leader plans but doesn't relay. Decommissioning a node removes it from every holder list. An image whose last live copy is gone is reported as *lost* by `relish wtf`, and counted on `relish status`'s `wtf` line, and a deploy of it fails telling you to re-push it. Old images don't pile up either: a manifest that has had no tag for `gc_retain_days` expires, unless an app or job pins it, and GC reclaims its layers.

### Resource-aware delegated execution

A thousand queued jobs don't need a thousand simultaneous allocations. Suppose
an otherwise available node has eight cores and 16 GiB of memory. It can run
32 tasks requesting 250 millicores and 256 MiB each, four tasks requesting two
cores and 4 GiB each, or a mixture. Existing applications and system reservations
come out of that capacity first. A task count alone cannot describe this budget.

The delegated pipeline separates resource allocation from task selection, an
idea also used by Mesos's two-level scheduling. Meat selects eligible nodes and
records bounded chunk grants in Raft. Bun accounts for application commitments,
packs individual tasks within its shared node budget and reuses execution
machinery and cached artifacts. A chunk is a queue of work;
its size amortises dispatch and bookkeeping, not the resource footprint of
concurrent execution. Arrays encode repeated templates compactly. Mixed-profile
manifests preserve individual identities while grouping compatible work.

Workers record terminal outcomes as tasks finish, using bounded group commit,
and resend completion batches until the leader accepts them. Grant generations
and reconciliation fence stale requests and resolve uncertain ownership after
failover. Restoring older council state can rewind grant identities; workers
with existing array data persist a refusal until re-enrolled with fresh data,
preserving old results for investigation. At-least-once execution requires
business idempotency keys that survive cluster recovery. Detailed outcome
availability and retention are explicit; a missing worker isn't a zero count.

At this volume, the default operator view is a workload summary: unique success
and terminal-failure rates, retries, backlog and submission age, final-attempt
duration distributions, resource requests and refusal reasons.
Individual tasks remain addressable for diagnosis, with bounded detail queries
and exports. Histograms merge before percentiles are calculated, and metric
labels never use individual task IDs. Local FIFO admission prevents small tasks
continually overtaking a large waiting request, at the cost of idle capacity
behind that request. Namespace quotas govern app placement and job grants
alike, and each namespace has its own caps on active runs and definitions, with
headroom reserved for cron fires and deployment hooks. Fair sharing of spare
capacity between tenants (DRF) and service pre-emption remain future work;
new app deployments still require free capacity and rollout headroom.

**Implementation status:** this is the architecture implemented in
[#266](https://github.com/reliaburger/reliaburger/pull/266), following the
[resource-aware jobs plan](plans/archive/2026-10-04-plan-delegated-jobs.md). The daily
throughput target was qualified for 0.2.0: 12 hours at 4,600 accepted a second,
alongside apps and faults
([record](qualification/2026-10-17-v0.2.0-job-qualification.md),
[#668](https://github.com/reliaburger/reliaburger/issues/668)). Every release gate
since runs a jobs soak above that rate, and the 0.3.5 day run accepted
2,357,254,429 no-op host-job tasks in 24 hours on three VMs
([record](qualification/2026-12-05-v0.3.5-day-run.md)).

### Short commands in reusable containers

`runtime = "shared-runc"` selects bounded, built-in image executors
beneath the common job path. Containers are compatible only within a pinned
image, namespace, credentials and resource profile. Each command starts a
separate process, born inside its own limited cgroup. Private scratch and IPC
namespaces disappear with the task; descendants must retire before reuse.
Fresh containers remain the default. PID and network namespace reuse is an
explicit trade-off, rather than a new application worker protocol.

Warm executors retain their resource requests and helper overhead while idle.
They expire quickly and yield to waiting profiles, preserving application
capacity and FIFO admission. Cancellation or uncertainty retires the original
container before replacement. Rootful Linux allowlisted host batches use the same
bounded executor design with a durable native helper and a fresh process per
command. Explicit CPU/memory profiles are enforced before execution through
task cgroups; helper resources stay charged while idle. Other platforms retain
the original owned process backend and refuse unsupported explicit limits.
Host commands retain host access and Bun's user; they require trusted workloads.
Neither path removes process creation, durable outcomes or external-effect
idempotency costs. See the [execution and qualification plan](plans/archive/2026-10-07-plan-reusable-executors-and-throughput.md).

Fast delegated jobs use bounded grant lookahead derived from verified duration
summaries, covering receipt acceptance and grant delivery without increasing
control polling. Learned grant depth is capped at sixteen chunks; actual execution
remains gated by per-node concurrency and resource admission. The trade-off is
more granted work to reconcile after worker loss, with unchanged attempt fences.

Fresh containers suit fully isolated independent work. Shared containers suit
repeatable trusted tasks whose container startup would dominate the command.
Host jobs trade isolation for speed with an explicit allowlisted binary. Jobs
select `runtime = "runc"` by default, or opt into `shared-runc` or `process`; a
process definition with an image is refused. Explicit Bun `--runtime runc`
permits containers only, while `mixed` and Linux auto-detection can enable both.

The [timed job scenarios](qualification/2026-10-09-timed-job-scenarios/README.md)
give each path the same 60 seconds, concurrency and resource profile on one small
VM, beside a raw-process reference. Every path runs a no-op command, so they
measure per-job overhead, not the throughput of real work, and the record says
what they don't establish: a universal ceiling, multi-node scaling, sustained
headroom or bounded historical metadata. One-hour soaks of each path then ran
sequentially beside the same application, with no terminal failures and every
application probe answered. Disk use grew materially during them and the
capped storage scans were incomplete, so they are saturation observations, not
a daily qualification; the 12-hour qualification is [its own record](qualification/2026-10-17-v0.2.0-job-qualification.md).


### AI workloads: resident models and coordinated training

Preparing a million dataset records, running a hundred training experiments
and serving inference requests require different execution contracts. The
same batch foundation can provide stable task identities, resource profiles,
bounded queues, retries and durable outcomes. Data, models and checkpoints
should remain in artifact storage, with small immutable references in the
control plane. Job throughput alone does not describe model throughput or
accelerator utilisation.

For inference, a container pool that starts a new model process for every task
would still repeat model initialisation. The proposed AI path keeps model
workers resident and feeds separately tracked requests through a built-in
engine adapter. Reliaburger would allocate and own the workers; engines such
as [vLLM](https://docs.vllm.ai/en/stable/) would manage continuous batching and
attention memory. The worker holds its resource reservation while requests
share bounded engine capacity. Scheduler chunks and model batches are separate
units. Interactive inference remains a long-lived application with latency
protection from background batches.

Independent training experiments fit the task model. Distributed training
requires group allocation, rendezvous and coordinated recovery; its workers
cannot be retried as unrelated array elements. For example,
[PyTorch's elastic launcher](https://docs.pytorch.org/docs/main/elastic/run.html#failure-modes)
can restart a worker group after failure. Reliaburger would need an explicit
group contract and application checkpoint references before supporting those
runs. Accelerator placement must consider device identity, memory and topology,
with exclusive whole-device allocation before any supported sharing scheme.

None of this is implemented yet. Current delegated jobs refuse GPU requests,
and resident model adapters and distributed training groups don't exist. The
plan puts them in order: GPU placement, device assignment and GPU health in
1.1.0 (F01, [#359](https://github.com/reliaburger/reliaburger/issues/359));
model serving with weights in Pickle, inference routing and autoscaling in
1.2.0; groups for distributed training, multi-node serving and RL in 1.3.0;
an OpenAI-compatible batch API over resident model workers, and fair share
between teams, after that ([roadmap](roadmap.md#releases-after-010),
[LLM workloads research](plans/2026-10-11-research-llm-workloads.md)). Their validation
must measure useful records/tokens or training samples per second, queue and
serving latency, accelerator utilisation and recovery, as well as task counts.
See the [AI implementation sequence](plans/archive/2026-10-04-plan-delegated-jobs.md#ai-training-and-inference).

### Q8: Can a single leader actually schedule 100M+ jobs per day while doing everything else?

Yes, on the evidence so far: 0.2.0 qualified the 100M-a-day target (§2), and the 0.2.8 day run accepted 2.65 billion no-op host jobs in 24 hours on three VMs ([record](qualification/2026-11-14-v0.2.8-memory-run.md)). The 0.2.0 development implementation keeps arrays compact in Raft and expands them on workers. Singleton jobs, cron and hooks create runs through the same indexed path as arrays. High-volume callers compress repeated work into arrays or mixed-profile manifests.

The leader grants chunks: "Node 7, here are your next 1,024 indexes" (the default chunk size, capped at 65,536), and a node with fast-finishing tasks can hold up to sixteen chunks ahead. Workers execute within their shared CPU/memory budget. A leader-driven HTTP sync accepts durable aggregate completions and retransmits grants; per-task ledgers and indexes stay on workers, compacted to about 14 bytes a task once a run finishes. This removes global placement and Raft writes per task. Runtime startup, resource demand, storage, result retention and application service quality still determine whether a particular cluster can sustain the daily target. The [delegated jobs report](qualification/2026-10-04-delegated-jobs/README.md) and the [timed job scenarios](qualification/2026-10-09-timed-job-scenarios/README.md) record the per-job costs, and [#668](https://github.com/reliaburger/reliaburger/issues/668) the sustained gate 0.2.0 passed.

### Q9: Local-only volumes with no distributed storage. How do teams not lose data?

Three layers of mitigation. First, Reliaburger recommends managed databases for critical data (the pattern most production teams already follow). Second, apps that manage their own replication (CockroachDB, Cassandra) work naturally with local volumes. Third, Reliaburger includes built-in volume snapshots: `relish snapshot create <app>` creates an instant copy-on-write snapshot on the local filesystem, and Bun's snapshot loop on each node ships it to S3/GCS on a schedule (see Section 5.5). The upload runs inside Bun, not as a separate container, and uses the object-store credentials in that node's configuration. Local snapshots provide fast rollback from application-level corruption; the upload job provides off-node durability. This covers the common case of "don't lose my Redis cache" without the complexity of a distributed storage layer.

### Q10: Will TOML configuration get unwieldy at 50+ apps?

Reliaburger supports directory-mode configuration where each app lives in its own file, merged at deploy time. A `_defaults.toml` file provides shared values (common env vars, memory limits, deploy strategy) inherited by all apps unless overridden. `relish fmt` formats files; `relish lint` validates configuration and catches common errors. The GitOps engine (Lettuce) uses the same tree resolver for defaults and directory namespaces, with its configured watch directory as the root. It refuses malformed or ambiguous trees before applying changes.

### Q11: Doesn't the eBPF approach require a modern kernel? What about older systems?

Yes, Onion requires Linux kernel 5.8 or later. This covers every actively-maintained Linux distribution as of 2026: Ubuntu 22.04+ (kernel 5.15), Debian 12+ (kernel 6.1), RHEL 9+ (kernel 5.14), Amazon Linux 2023 (kernel 6.1). Older distributions like RHEL 8 (kernel 4.18) remain under extended life support until 2029 but ship a kernel that predates the eBPF features Onion requires. The kernel requirement is a hard line where it matters: a rootful runc node with `[ebpf]` enabled (the default `relish init` writes there) refuses to start on an older kernel, with a clear error. Without eBPF, Bun still starts, but the node can't enforce namespace isolation or egress allowlists, so it refuses `allow_from` and allowlists. This is a deliberate trade-off: eBPF socket interception removes the proxy from the data path and the overlay from the network, which is worth more than supporting legacy kernel versions. It doesn't remove DNS: Bun still runs a small userspace responder for `.internal` names, because a cgroup socket hook can rewrite addresses but can't answer a query.

### Q12: The design goals mention GPU scheduling. Does it support fractional GPUs?

Not yet, and not whole GPUs either: no release passes a device into a container today, so an app asking for `gpu` above 0 is refused (§2). GPU placement is planned for 1.1.0 ([#359](https://github.com/reliaburger/reliaburger/issues/359)), and it allocates whole devices by identity (`gpu = 1`, `gpu = 2`, or a table naming the model and minimum memory). MIG instances that an operator has already created on an A100 or H100 count as devices too, because the hardware isolates their memory and faults. Time-slicing and MPS don't isolate memory or faults, and changing MIG layouts depends on hardware and drivers that vary across GPU generations, so those stay in v2. Rather than ship a half-baked abstraction, Reliaburger only offers sharing that the hardware enforces.

### Q13: How does multi-tenancy work? Can one team starve the cluster?

Namespaces provide resource quotas (CPU, memory, GPU, app count, and replica count budgets) that the Meat scheduler enforces when it places workloads. The check happens in the leader's scheduling pass, not at apply time: `relish apply` accepts an over-quota app and commits it to the desired state, and Meat then leaves it unplaced. Running apps are never evicted to make room. The leader records why in the council, so `relish apps`, `relish inspect`, the dashboard and `relish wtf` all show the app as blocked with the quota it would break, and the reason clears on the first pass where the app fits. An apply-time rejection isn't on the roadmap yet. Jobs are held to the same budget at the moment the leader grants them work: each attempt's CPU, memory and GPU requests count against the namespace after its apps, and a run with no room waits with a visible quota-blocked reason instead of starting. Job capacity is divided too. One namespace can hold at most 64 active arrays, batches and manual runs and 64 job definitions, and 32 of the cluster's 128 active-run slots are kept for cron fires and deployment hooks, so a tenant flooding the queue can't lock out anyone else's schedules or deploys. A cron fire that still finds no room is recorded as a skipped occurrence with an event, never dropped silently. The default namespace has no quotas unless you configure them, which is appropriate for single-team clusters. Multi-team clusters should configure per-team namespaces with quotas from day one. Quotas are caps, not fairness: queues with weighted fair share and preemption (§5.9) are planned for 0.10.0.

### Q14: What's the minimum cluster size?

Reliaburger runs on any number of nodes. A single-node cluster works for development and small workloads (before 1.0.0, nothing is for production): the node is simultaneously the leader, the only council member, and the only worker. A 2-node cluster gives you somewhere to reschedule apps, and its council has one voter: the council always holds the largest odd number of voters that the live nodes (and the cap of seven) allow, because an even council survives no more failures than the odd one below it. Lose the node that isn't the voter and nothing changes. Lose the voter and the survivor's apps keep running, but nothing can be written or scheduled until the voter comes back or you recover the council on the survivor. Raft can't do better with two machines: two voters would need both for a majority, so either failure would stop the control plane. High availability needs three nodes, where the council can lose any one of them and keep its quorum. Four nodes still run three voters, and five run five, unless the cluster was created with a smaller council size (`[cluster] council_size` on the first node, or `--council-size` when you create an appliance cluster; appliance clusters default to five), which then caps it. The stated "2-200 nodes" target audience reflects that Reliaburger is designed for this range, not that all configurations within it are equally resilient.

### Q15: What is the base resource overhead per node?

We measured an idle node with nothing deployed, ten minutes after it started, on the 0.2.0 development build ([record](qualification/2026-10-11-idle-node-memory.md)). A single-node cluster, so the node is the leader and the only council voter, held 63 MiB of resident memory; the same binary without `--cluster` (no Raft, no gossip) held 48 MiB. Neither moved over the following five minutes; we didn't record CPU. All components share a single process (the Bun binary), so there's no per-daemon overhead to add.

Read those numbers with their limits. They come from macOS on Apple silicon, where Bun runs the process runtime with no eBPF maps, DNS responder or ingress loaded, on a busy host whose memory pressure may have pushed them down. A Linux node with runc and eBPF on hasn't been measured with nothing deployed. The nearest figure is a development run of 0.3.5's lite profile on a 1 GiB quickstart VM, where Bun held 110 to 122 MiB with one small app deployed ([record](qualification/2026-12-01-lite-profile-1gib-node.md)). The same script ([`scripts/release/idle_memory.py`](../scripts/release/idle_memory.py)) runs on the release candidate. Nor is idle the figure to size a node by. Once apps and jobs run, Bun's metrics, logs and job state grow: in the 0.1.6 soak, Bun's first samples were 180-583 MB with workloads deployed and its peak was 810 MB ([record](qualification/2026-10-06-v0.1.6-sustained-v02-final.md)). Budget for that on a small node.

### Q16: How does Franchise compare to Kubernetes multi-cluster tools?

Franchise is planned, not yet implemented (see Section 22). This comparison sets out the intended design against the alternatives.

| | K8s + Karmada | K8s + Cilium ClusterMesh | Nomad Federation | **Reliaburger Franchise** |
|---|---|---|---|---|
| Setup | Install Karmada control plane + CRDs | Cilium on all clusters + shared etcd | `nomad server join` | **`relish franchise join`** |
| Cross-cluster networking | Via Submariner / Cilium | Direct pod-to-pod (eBPF) | None (app-level) | **Via Wrapper ingress (no tunnels)** |
| Shared state | Karmada API server | Shared cilium-etcd | WAN gossip only | **WAN gossip only** |
| Service discovery | MCS-API CRDs | Cilium global services | Consul required | **Built-in (`name.cluster.franchise`)** |
| Dashboards | Separate (Grafana per cluster) | Separate | Nomad UI (per-region) | **Built-in (Brioche franchise view)** |
| GitOps | ArgoCD ApplicationSets | Separate | Separate | **Built-in (Lettuce per-cluster dirs)** |
| Image sharing | Harbor replication | Not included | Not included | **Built-in (Pickle cross-pull)** |
| Extra tools needed | Many | Cilium CNI on all clusters | Consul for service discovery | **None** |

The key difference: Kubernetes multi-cluster requires choosing, installing, and operating additional tools (each with its own learning curve). Franchise is built in and uses infrastructure that already exists in every Reliaburger cluster. Wrapper handles cross-cluster traffic the same way it handles external traffic.

### Q17: Why not Slurm, or Kubernetes with Kueue, for AI work?

They're the right answer at their extremes. A frontier pre-training run on thousands of GPUs belongs on Slurm, and a company that already runs many Kubernetes clusters with a platform team can assemble the GPU operator, a gang scheduler, an inference gateway and a model cache. The gap is the team with 8 to 256 GPUs that wants to serve models, fine-tune them and run the product around them without either. Slurm doesn't run services, so those teams end up running Slurm and Kubernetes side by side and bridging them. Kubernetes needs a dozen or more extra projects before a model serves well. Reliaburger's plan (1.1.0 onwards) is one binary that does both, for that middle. See the [LLM workloads research](plans/2026-10-11-research-llm-workloads.md).

### Q18: Does Reliaburger replace vLLM, SGLang or Ray?

No. It hosts them. Inference engines and distributed runtimes move quickly and have large communities, and the platforms that try to own those layers are hardware vendors protecting their own stacks. Reliaburger's job is underneath and around them: placing GPUs, injecting devices, moving model weights, routing requests, scaling on the engines' own metrics, and restarting groups when hardware fails. vLLM runs as an App (or a `[model.*]`), torchrun and Ray clusters run as Groups, and RL frameworks such as verl start their Ray cluster as one group, unchanged.

---

*Reliaburger is an open source project licensed under Apache 2.0.*
*For more information, visit [reliaburger.com](https://reliaburger.com).*
