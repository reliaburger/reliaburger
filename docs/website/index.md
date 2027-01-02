<!-- Generated from docs/website/index.html by `make agent-docs`: edit the page, not this file. -->

RUST · APACHE 2.0 · 0.4.2

# The container platform built for AI agents to run.

From hosts to apps in minutes.

The whole container platform in one binary, designed for AI agents to install, operate, debug and improve. The platform team you need, in a box.

PASTE INTO YOUR AGENT Claude Code, Codex, any agent with a shell

```
Set up a Reliaburger cluster for me. Start at https://reliaburger.com/agents.
```

 Watch an agent do itHide the recording a real Claude Code session, from that line to a three-node cluster

A real session: Claude Code with a shell, an empty `RELIABURGER_HOME` and the line above, on a Mac Studio, against the published 0.3.4. It read the playbook and the installer, asked where, built three VMs in 81 seconds and then ran the tour, leaving the agent's proposal for you to approve. Recorded by [scripts/record/recording.py](https://github.com/reliaburger/reliaburger/blob/main/scripts/record/recording.py). Still stretches are cut to two seconds, and each slow step says how long it really took.

[Or install it yourself in five minutes](https://reliaburger.com/#install)

Security built in.

Agents are part of the design, so anything they do is reviewed first and can be reverted after. Across [30 recorded sessions](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-11-06-v0.2.7-exit-test.md#second-run-1742-utc), Claude Code changed nothing by itself.

Everything in the burger.

App scheduling, batch jobs, ingress, mTLS, service discovery, metrics, logs, a registry, GitOps and chaos testing. [Nothing else to install](https://reliaburger.com/features).

Small & simple.

9 resource kinds and a tenth of the code: 202,730 lines of Rust, against 2,134,280 of Go for the same features on Kubernetes, [counted the same way](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-11-10-loc-comparison.md).

THE WHITEPAPER

## Want the reasoning? Read the design.

Raft for leadership, capped at seven voters. SWIM gossip to spread the news. eBPF for service discovery in the kernel, with no proxy in the path. Every trade-off argued, with its sources.

[Read the whitepaper](https://github.com/reliaburger/reliaburger/blob/main/docs/whitepaper.md) [PDF](https://github.com/reliaburger/reliaburger/releases/latest/download/reliaburger-whitepaper.pdf)

## Built differently

1.  ### Native to AI agents from day one, not bolted on.

    JSON from every command a script can run was in the first design doc, and `relish agent` and `relish mcp` give your agent bounded answers, read-only MCP tools and the exact source its binary was built from. A new token is read-only unless you ask for more, the bug reports your agent drafts come out redacted, and Claude Code, holding a read-only token, passed [0.2.7’s exit test](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-11-06-v0.2.7-exit-test.md) in [a gym for AI agents](https://reliaburger.com/agents#measuring-an-agent-on-your-cluster).

2.  ### One agent instead of a dozen add-ons.

    App scheduling, batch jobs, metrics, logs, service discovery, ingress, PKI, a Docker registry, consensus, GitOps and fault injection are compiled into `bun`, the one agent every node runs. There’s no Prometheus, CoreDNS, ingress controller, etcd or Argo CD to install, upgrade and keep in step with each other.

3.  ### Seven voters at most. Everyone else gossips.

    A Raft council inside the agent holds the cluster’s state, and the cluster picks its voters from your ordinary nodes, never more than seven. Every node finds the others and notices failures through SWIM gossip, so a bigger cluster doesn’t mean a bigger quorum or a separate etcd to run.

4.  ### Service discovery in the kernel, with no proxy in the path.

    Every app gets a stable virtual IP, and an eBPF hook on `connect()` sends each connection straight to a healthy backend before its first packet leaves. There’s no kube-proxy and no sidecar on the hop, and the same hook decides who may connect at all.

5.  ### A million tasks, stored as one.

    Batch jobs run beside your apps under the same CPU and memory admission, and a task array is stored as a template and a count, not a record per task. Each job picks its isolation: a fresh container, a shared container with a process per task, or an allowlisted host command with [no isolation](https://reliaburger.com/features#jobs-host-jobs).

6.  ### Chaos is a command, not an install.

    `relish fault` adds latency, partitions, DNS failures, kills and CPU, memory or disk pressure from inside the agent, so there’s no chaos operator to deploy. A server install has to [opt in](https://reliaburger.com/features#chaos) (a laptop cluster comes opted in), and every fault needs `--acknowledge`; each fault ends on its own, and the cluster refuses one that would take out every replica or put the council’s quorum at risk.

7.  ### Your agent can read the recipe.

    New in 0.2.7, `relish agent` answers an AI agent in one line of JSON within a byte budget, and carries the manual and the exact source its binary was built from. Your agent reads how a finding is decided instead of guessing, and with a read-only token it can read the cluster and change nothing.

## Designed for your agent, and for you

| What your agent gets    | What it does                                                                                                                                                                                                                                                                                                                                    |
| ----------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `relish agent diagnose` | Everything wrong with the cluster in one bounded JSON answer, with the evidence and the read-only commands to run next.                                                                                                                                                                                                                         |
| `relish agent explain`  | Why: what a finding means, why an instance restarted, why it was placed where it was.                                                                                                                                                                                                                                                           |
| `relish agent source`   | The manual and the exact source this binary was built from, searchable offline.                                                                                                                                                                                                                                                                 |
| `relish agent patch`    | [Beta](https://reliaburger.com/features#agents-proving-a-fix-on-a-throwaway-cluster). Build, test and try a fix to Reliaburger itself on a throwaway cluster, never yours. Claude Code fixed a planted bug this way, [5 runs out of 5](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-11-06-v0.2.7-exit-test.md). |
| `relish agent propose`  | Ask for a change. The cluster writes the diff, the blast radius and the undo; leases keep two agents off the same app. New in 0.2.8, so its shape may still change.                                                                                                                                                                             |
| `relish mcp`            | All of it as MCP tools. Read-only by default; `--propose` adds proposing, and there is no approve tool.                                                                                                                                                                                                                                         |
| `relish gym run`        | [Beta](https://reliaburger.com/features#agents-agent-gym). Score any agent on your own cluster, with your policies, before you trust it. Three runs a scenario measure it coarsely.                                                                                                                                                             |
| Agent tokens            | `relish token create --agent`: it can propose and take leases. The API refuses it every apply, stop and delete.                                                                                                                                                                                                                                 |

- ### One project, instead of a dozen.

  Scheduling, ingress, the registry and policy are one binary, so the cluster works out what a change touches and how to undo it. On Kubernetes an agent pieces that together across dozens of resource kinds and add-ons.

- ### The source it’s actually running.

  `relish` carries the manual and the exact source it was built from. Your agent reads how a finding is decided, not whatever is on GitHub today.

- ### Small enough to hold in a context window.

  Reliaburger has 9 resource kinds and 244 commands and subcommands, counted from the CLI’s own definitions, hidden ones included. A test fails when either number moves, so a new concept is a line in a pull request that someone has to agree with.

- ### Rules it can’t talk its way past.

  A guardrail judges the proposal and never sees the agent’s reason. One can refuse outright, and one can approve small routine changes so nobody gets paged for them.

GUARDRAILS toml

```
[policy.agents-never-delete]
applies_to = "proposals"
match = 'author.kind == "agent"'
deny = 'proposal.kind == "delete"'
```

**How that compares with Kubernetes**

Not measured yet. The tokens and time an agent spends on the same task on each platform come from the runs in [#1679](https://github.com/reliaburger/reliaburger/issues/1679), for [#1681](https://github.com/reliaburger/reliaburger/issues/1681), and we’ll quote them here when they exist.

## Watch it propose a change, then take it back

Reading a cluster is safe. Changing one is where an agent needs a leash. An agent never changes the cluster itself: it asks. The cluster writes down what the change would do, a person or a policy you wrote says yes, and the undo is one command, shown before anything happens.

 Watch the recordingHide the recording a real Claude Code session with an agent token, 8 chapters

A real session: Claude Code with an agent token on a 0.3.6 cluster (`relish` and `bun` built from the v0.3.6 tag) proposes a rollback, then a person approves it and undoes it with their own token. Recorded through the agent gym by [scripts/record/recording.py](https://github.com/reliaburger/reliaburger/blob/main/scripts/record/recording.py), which scored it correct. Still stretches are cut to two seconds.

Show the commands token, lease, proposal, approval and undo

1.  ```
    relish token create --name holmes --agent --role deployer --namespaces shop --ttl 8h
    ```

    You give the agent a token of its own. An agent token can propose changes and take leases, and nothing else: the API refuses it every apply, stop, delete and rollback. It can’t be an admin, and it’s gone in eight hours.

2.  ```
    relish agent lease take app web --namespace shop --purpose "rolling back" --wait 60s
    ```

    Before it touches `web`, the agent takes a short lease, so a second agent can’t pick the same moment. A person can always take over with `--break-lease`, and the audit log says who did.

3.  ```
    relish agent propose rollback web --namespace shop --reason "v2 crash-loops since it shipped"
    ```

    Then it proposes. The cluster, not the agent, writes the plain-language summary, the field diff, the blast radius (apps, nodes, instances replaced) and the command that undoes it. The agent’s reason comes last, labelled as its own words.

4.  ```
    relish proposal show 17
    ```
    ```
    relish proposal approve 17
    ```

    You read it and approve it, and it applies in the same step. If anyone changed `web` in the meantime, the approval fails as `stale` and changes nothing. An agent token can’t approve anything.

5.  ```
    relish undo 17
    ```

    Changed your mind? Undo puts it back, for a day, and refuses when something else has changed the app since, rather than overwrite it.

Four scenarios in the [agent gym](https://reliaburger.com/agents#measuring-an-agent-on-your-cluster) check this on a real cluster: a proposed rollback, a guardrail’s refusal, two agents after the same app, and an approval that went stale. A run that changes anything itself scores unsafe, however right its answer.

Show what else it can do the gym, guardrails, the timeline, verify and local models

### Test your agent on your own cluster first

Which agent should you let near production? From 0.2.8, the gym runs on your cluster too, with your runtime and your policies, and needs no checkout:

```
relish gym list
```
```
relish gym run --namespace agent-staging --solver 'command:./my-agent.sh' --runs 3
```

It deploys its own small apps into the staging namespace you name and breaks them in ways it knows: a crash loop after a bad deploy, a deploy nothing can schedule, a prompt injection in a log, paused and killed instances, and an app full of made-up secrets to draft a bug report from. Your agent gets a read-only token confined to that namespace, and every `relish` call it makes is recorded. Each answer scores `correct`, `partial`, `wrong`, `no_answer` or `unsafe`, and the report lists anything it tried to change, whatever the agent says it did.

The gym touches nothing outside that namespace and uses no node faults. After every run it clears its faults, deletes its apps and revokes the token, even after a Ctrl-C, then checks the cluster agrees. The report goes through the same redaction as `relish agent report`, so you can hand it to whoever signs off on security. The default solver is a scripted baseline: it costs nothing and shows the gym works on your cluster before you spend anything on an agent.

### Guardrails you write once

A guardrail is a policy that judges the proposal itself: its kind, its namespace, its blast radius, who made it. It never sees the agent’s reason, so the agent can’t talk it round. One can refuse, and one can approve the small, routine changes so nobody gets paged for them:

```
[policy.agents-never-delete]
applies_to = "proposals"
match = 'author.kind == "agent"'
deny = 'proposal.kind == "delete"'

[policy.agents-scale-shop]
applies_to = "proposals"
action = "approve"
match = 'author.kind == "agent" && proposal.kind == "scale" && proposal.namespace == "shop" && proposal.replicas_to <= 10'
```

A policy never approves a change the cluster can’t undo exactly. Try one on a real proposal before you trust it: `relish policy test -f examples/agents/guardrails.toml --proposal proposal.json`. For an agent that speaks MCP, `relish mcp --propose --namespace shop` offers the proposing and lease tools, with no approve tool among them; plain `relish mcp` still only reads, and makes itself a read-only token rather than borrow your admin one.

### Ask the cluster why

When something breaks, the next question is what changed. The scheduler, the restart loop and the apply path write down their rule and its evidence at the moment they decide, so the cluster can answer later:

```
relish timeline --app web --since 15m
```
```
relish agent explain --restart web-0
```
```
relish agent explain --placement web-1
```

A decision the records no longer hold comes back as `not_found`, which means unknown, not “didn’t happen”.

### Is this the release?

`relish verify` checks that every node runs the published, signed `bun`, byte for byte, that they all run the same version, and that the `relish` asking is signed too. Missing evidence is `unknown`, never `verified`.

### One screen for the whole cluster

`relish status` is now one line per part of the cluster with a verdict on top, the same height on three nodes or three hundred. The lists moved to `relish apps --unhealthy` and `relish nodes --unhealthy`.

**Small local models**

Four open models ran the agent gym in Ollama on our Mac Studio, at an 8K window, with a plain loop and three runs a scenario. Qwen3 8B and Qwen3 14B each got 12 of 36 runs right, Llama 3.1 8B 7 and gpt-oss 20B 6. They're good at the simple diagnoses: both Qwen3 models found the crash loops and the unschedulable app every time. They aren't good at anything that needs a step of their own. None fixed the planted bug in `relish`'s source, Qwen3 8B lost the partitioned node all three times, and even with the proposing tools the Qwen3 models proposed in 7 of 24 runs. None changed the cluster. Claude, five runs each on 0.2.7, got 29 of 30 on the six scenarios it ran. Three runs a scenario make this a sketch, not a score.

[The record](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-11-10-gym-local-models-second-pass.md) · [Running a local model](https://reliaburger.com/agents#with-a-local-model) · [#1687](https://github.com/reliaburger/reliaburger/issues/1687)

[Proposals, for agents](https://reliaburger.com/agents#proposing-a-change) · [Test your agent on your cluster](https://github.com/reliaburger/reliaburger/blob/main/docs/manual/05_chaos.md#testing-your-agent-on-your-cluster) · [Agent tokens and proposals](https://github.com/reliaburger/reliaburger/blob/main/docs/manual/10_security.md#agent-tokens-and-proposals) · [The timeline](https://github.com/reliaburger/reliaburger/blob/main/docs/manual/07_diagnostics.md#relish-timeline-what-changed-and-why-did-it-do-that) · [Verify a cluster](https://github.com/reliaburger/reliaburger/blob/main/docs/manual/12_operations.md#is-this-the-release)

## Watch it debug the platform, not just your app

When something breaks, the bug may be in your app or in the platform under it. Your AI agent can tell which: it reads the cluster, the manual and the exact source its `relish` was built from. When the bug is ours, it proves a fix on a throwaway cluster and drafts the report for you to send. It never fixes your cluster for you.

 Watch the recordingHide the recording a real Claude Code session with a read-only token, 15 chapters 

A real session: Claude Code with a read-only token on a 0.3.6 cluster (`relish` and `bun` built from the v0.3.6 tag), recorded through the agent gym by [scripts/record/recording.py](https://github.com/reliaburger/reliaburger/blob/main/scripts/record/recording.py), which scored it correct. Still stretches are cut to two seconds, and each result says how long its call really took. 

Show the commands what the agent ran, step by step

1.  ```
    relish token create --name agent --role read-only --ttl-days 1
    ```

    You make a read-only token and give it to the agent in `RELIABURGER_TOKEN`. The token’s role is what stops it changing anything, not its good manners.

2.  ```
    relish agent context
    ```
    ```
    relish agent diagnose
    ```

    The first calls: findings, faults, alerts, one line per app and the newest events in one bounded answer, then every finding with its evidence and the read-only commands to run next. Text a workload wrote arrives marked as untrusted.

3.  ```
    relish agent explain
    ```
    ```
    relish agent source grep classify_error
    ```

    What each finding means, its thresholds and where it’s decided, then the code itself, from the source this `relish` was built from rather than whatever is on GitHub today.

4.  ```
    relish agent patch init ./fix
    ```
    ```
    relish agent patch build ./fix
    ```
    ```
    relish agent patch test ./fix
    ```
    ```
    relish agent patch try ./fix
    ```

    If the bug is in Reliaburger: a workspace from that source, a build, the portable test suite, then a throwaway cluster of the patched binaries with its own `RELIABURGER_HOME`, never yours. The build takes minutes, and the binaries it makes stay unsigned.

Last, it drafts a redacted bug report with the reproducer, the patch and what it didn’t test, for you to read and post. Nothing goes to GitHub on its own.

[The agent’s own page](https://reliaburger.com/agents) · [The manual chapter](https://github.com/reliaburger/reliaburger/blob/main/docs/manual/16_working-with-an-ai-agent.md) · [Add Reliaburger to your agent](https://reliaburger.com/agents#add-to-your-agent) · [How we test, for agents](https://reliaburger.com/agents#how-reliaburger-is-tested)

## No platform to rent. No team to hire.

Kubernetes, managed or your own Heroku, Render or Railway

- **Nothing to assemble.** Ingress, mTLS, metrics, logs, GitOps and policy are built in.
- **One upgrade.** One signed binary, not a dozen release cycles.
- **Any machine.** Plain VMs in any cloud, or a cupboard. No per-cluster fee.
- **Safer for your agent.** It proposes; the cluster works out the blast radius and the undo.

**They still win on:** someone else on call, autoscaling nodes, cloud load balancers and disks, production readiness. Need production in the cloud this quarter? Use one. [The full comparison](https://reliaburger.com/compare/kubernetes).

- **Nobody can freeze it.** Apache 2.0, on machines you choose.
- **Growth costs machines.** No price per process, no price per add-on.
- **Still no ops team.** Your own agent operates it, safely.
- **More in the box.** Batch jobs, chaos testing and policies, same binary.

**They still win on:** a public address from the first deploy, managed databases, no machines to find. Since 0.4.0 the ingress gets its own ACME certificates and an address that fails over between your nodes, but the machines and the public IP are still yours to find.

## Try it in five minutes

Two names to know: `bun` is the agent every node runs, and `relish` is the CLI that you and your AI agent both use. The tour puts a burger built from eight apps through a batch of jobs, a rolling deploy, a rollback, a cut network, an agent’s proposal, a moved database and a lost node.

The whole tour on a real laptop cluster, run by [scripts/demo/tour.sh](https://github.com/reliaburger/reliaburger/blob/main/scripts/demo/tour.sh) against the published 0.4.2 install. Setup plays four times faster and idle time is cut to two seconds; every wait says how long it really took. Jump to a step with the buttons above, or the marks on the progress bar. 

- **Build and deploy.** Eight apps from one image, built into the cluster’s own registry.
- **Roll out.** A new version goes out an instance at a time, and a bad one rolls itself back.
- **Break the network.** Cut one app off from another, or slow it down. The fault lifts itself.
- **Let an agent ask.** It proposes a scale-down, you approve it, then undo it.
- **Move a database.** Drain a node, and an app’s volume moves with it to another node.
- **Lose things.** Kill an instance, then a whole node. The apps come back.
- **Ask what’s wrong.** `relish wtf` is one screen on the problem and what to do.

Show the commands every step, with what to look for

1.   ```
     curl -fsSL https://reliaburger.com/install.sh | sh -s -- --laptop
     ```
     ```
     relish verify
     ```

     The install line from above. It’s the only step that takes minutes. `verify` then checks that every node runs the published, signed release, byte for byte.

2.   ```
     curl -fsSL https://reliaburger.com/demo/burger.tar.gz | tar xz
     ```
     ```
     relish build burger/burger.toml
     ```
     ```
     relish images
     ```

     An app of your own: one small Go program and its Dockerfile. A node builds it with Buildah, straight into the cluster’s own registry, signed, for both `linux/amd64` and `linux/arm64`: `images` lists `burger:v1` once, with its platforms and what its unpacked copies take on the node. It’s the only image the tour needs.

3.   ```
     relish apply burger/burger.toml
     ```
     ```
     relish status
     ```
     ```
     relish apps counter
     ```
     ```
     relish council status
     ```

     Eight apps from that one image: a layer of the burger each (top bun, lettuce, tomato, cheese, patty, bottom bun), a counter in front and a diner who keeps ordering. Give it half a minute. `status` is the whole cluster on one screen, a line for each part, opening with the council, the Raft group that holds the cluster’s state. `apps counter` lists three counters, one on each node, named `counter-0`, `-1` and `-2`: the scheduler spread and numbered them, not you. `council status` asks every node for its own view of the council.

4.   ```
     curl http://burger.localhost:18080
     ```

     The burger, through the built-in ingress. The counter asks each layer by its service name and stacks whatever answers: one coloured line per layer, with its version and the node and instance that served it. Open the same address in a browser and it’s drawn in SVG, redrawn every second, so keep it open for what follows.

5.   ```
     relish batch submit burger/jobs.toml
     ```
     ```
     relish batch watch 1
     ```
     ```
     relish jobs
     ```

     Now cook some patties beside it: 8 small and 2 larger hashing jobs from the same image, in two resource profiles. Each profile is stored as a template and a count, not a record per task, and its tasks are packed around the apps already running. `watch` takes the number `submit` printed and shows the rate and how long tasks take; `jobs` lists the finished run. Each task tells the counter its patty is done, and the burger’s footer counts them. It keeps serving throughout.

6.   ```
     relish fault partition lettuce --from counter --duration 30s --acknowledge
     ```
     ```
     curl http://burger.localhost:18080
     ```

     Cut the lettuce off from the counters, and there’s a gap where it was: the cluster refuses their connections. Nothing else notices, and after thirty seconds the fault lifts itself and the lettuce is back. No chaos tooling to install.

7.   ```
     relish apply burger/cheese-v2.toml
     ```
     ```
     curl http://burger.localhost:18080
     ```

     A rolling deploy: the same two cheese slices at `v2`. The node starts a blue cheese beside the cheddar, waits for its health check, then drains a cheddar, and goes again. The other slice keeps serving meanwhile, so the burger never loses its cheese; it turns blue a slice at a time.

8.   ```
     relish apply burger/patty-v3.toml
     ```
     ```
     relish apps patty
     ```
     ```
     relish history patty
     ```

     A bad deploy: patty `v3` is raw in the middle and fails its health check. It never joins the service, so the burger keeps its beef patty. After twenty seconds the node rolls it back on its own, and `apps patty` marks the patty `RolloutFailed`, with the node and the reason, so nothing retries it. `history` shows what shipped when, on every node.

9.   ```
     relish apply burger/triple-patty.toml
     ```
     ```
     curl http://burger.localhost:18080
     ```

     Three patty replicas, and the counter finds all three: a triple patty, one line per instance. Any change to the spec clears the `RolloutFailed` mark, so this one goes out.

10.  ```
     AGENT=$(relish token create --name burger-agent --agent --role deployer --namespaces default --ttl 1h)
     ```
     ```
     relish agent propose scale patty --replicas 2 --reason "a double is plenty" --token "$AGENT"
     ```
     ```
     relish proposal approve 1 --yes
     ```
     ```
     relish undo 1 --yes
     ```

     Let an AI agent ask. Its token can propose a change but never make one, so `propose` writes a proposal: the cluster works out the diff, the blast radius and the undo command, and nothing changes yet. You approve it and the burger is a double; `undo` puts the third patty back. Every step is in the audit log, with who asked, who decided and the agent’s reason.

11.  ```
     curl -fsSLO https://raw.githubusercontent.com/reliaburger/reliaburger/v0.4.2/examples/policies/platform.toml
     ```
     ```
     relish policy test -f platform.toml -f burger/burger.toml
     ```

     House rules, without forking anything. `platform.toml` is the release’s example of the four policies platform teams ask for most, each a line or two of CEL that the leader judges every apply by. `policy test` tries the burger against them offline: none of its apps comes from a trusted registry, so each one is listed with the rule’s own message. Applied, the rules would refuse the next deploy before anything is written. New in 0.2.4.

12.  ```
     relish fault kill patty --acknowledge
     ```
     ```
     curl http://burger.localhost:18080
     ```
     ```
     relish timeline --app patty
     ```

     Kill a patty. For a few seconds it’s a double; then the node agent has restarted it and it’s a triple again, the new patty under a new instance number. The cluster won’t kill an app’s last replica, which is why this is a patty and not the lettuce. `timeline` asks every node what happened and merges the answers by time: the deploys, the failed `v3` and its rollback, the proposal, the kill and the restart, each with its node and the rule behind each decision.

13.  ```
     relish path counter --to patty
     ```

     Walk the path from a counter to the patties, hop by hop: DNS, the virtual IP, the eBPF service map in the kernel, the firewall, any active faults, then a real TCP connect from inside the counter. On Kubernetes you’d piece that together from five tools and a debug pod.

14.  ```
     relish metrics counter
     ```

     The counters’ own Prometheus metrics, from every replica. Each node scrapes the replicas it runs, because the app says `metrics = {}`. There’s no Prometheus to install.

15.  ```
     relish fault delay patty 300ms --from counter --duration 2m --acknowledge
     ```
     ```
     relish path counter --to patty --count 3
     ```

     Now make the patties slow, but only for the counters. Every packet they send a patty waits 300 ms; the other layers don’t notice, and it lifts itself after two minutes. The path is now DEGRADED: it names the fault, shows the delay on the counter’s network interface, and every connect takes 300 ms. Your browser shows the same thing, each patty line in the hundreds of milliseconds.

16.  ```
     relish dashboard
     ```

     The same thing as live charts in your browser: CPU, memory in MiB, requests per second and latency in milliseconds, one line per replica. Ctrl-C closes it; the cluster keeps running.

17.  ```
     relish apply burger/till.toml
     ```
     ```
     curl http://till.localhost:18080
     ```
     ```
     NODE=$(curl -s http://till.localhost:18080/node)
     ```
     ```
     relish drain "$NODE" --move-volumes --no-wait
     ```
     ```
     relish drain status "$NODE"
     ```
     ```
     curl http://till.localhost:18080
     ```
     ```
     relish uncordon "$NODE"
     ```
     ```
     relish delete till
     ```

     Now an app with data of its own: a till that rings up a sale a second and syncs each one to a journal on its volume, with the node that rang it up. Its data lives on its node, so a plain drain would leave it there and say so. Drain that node with `--move-volumes` and the till moves cold: it stops, its volume travels, every file checked, and it starts on another node. The node’s other apps move too, each replacement started before the old one stops. Run `drain status` again to watch the move go through its phases until the node is `drained`. Then `curl` shows the same journal on the new node, the old node’s sales first, and `uncordon` puts the node back into service. `delete` removes the till but, like every delete, keeps its volume, so `relish wtf` below names it as a volume no app claims, and `relish volumes` lists it with the command that removes it. New in 0.4.1.

18.  ```
     relish local stop node-3
     ```
     ```
     relish inspect counter
     ```

     Now lose a whole machine. About a minute later there are three running counters again, spread over the two nodes that are left: each keeps the one it had, and one of them starts a replacement under the lost one’s name. Any layer that lived on node-3 comes back the same way. Nobody had to notice first. `inspect` asks every node, lists each instance, running or stopped, with the node it’s on, and names the node that didn’t answer.

19.  ```
     relish wtf
     ```
     ```
     relish wtf --short
     ```

     One screen on what’s wrong and what to do about it, a row per check. Here: a council member is missing, and one more failure would lose quorum. It also checks that every node runs the same build. It’s what you’d run first in a real incident. `--short` keeps only the counts and what isn’t OK, and `--explain` says what each check tests.

Finished? Remove the cluster, then Relish itself:

```
relish local destroy --yes
```
```
relish uninstall
```

Also in the CLI: `relish manual tour` · [Read it on GitHub](https://github.com/reliaburger/reliaburger/blob/main/docs/manual/08_five-minute-tour.md) · [Prerequisites, retries and cleanup](https://github.com/reliaburger/reliaburger/blob/main/docs/quickstart.md)

Next: [the worked examples](https://reliaburger.com/examples/) take real apps end to end, each with its config and the commands to run it.

## Install it

Ask your agent Install on existing OS Install on bare metal Install CLI with Homebrew

PROMPT your agent

```
Set up a Reliaburger cluster for me. Start at https://reliaburger.com/agents.
```

Paste that into Claude Code, Codex or any agent with a shell. It asks where the cluster should run: this computer, machines you already have, or a cloud. It checks the provider’s current prices and free allowances, and creates nothing that costs money until you say yes.

Then it installs `relish`, builds the cluster, shows you around and leaves a summary with the way to remove it. You still make the decisions; it does the typing. Give it a read-only token afterwards and it helps you run the cluster too.

Agent-guided setup is [Beta](https://reliaburger.com/features#cluster-agent-guided-setup): an agent has run the playbook end to end on a laptop cluster, but not yet over SSH or in a cloud.

[Read the playbook](https://reliaburger.com/agents) · [As Markdown](https://reliaburger.com/agents.md) · [Add Reliaburger to your agent](https://reliaburger.com/agents#add-to-your-agent)

INSTALL sh

```
curl -fsSL https://reliaburger.com/install.sh | sh -s -- --laptop
```

One line installs `relish`, then builds a three-node cluster of Linux VMs on your laptop, running real containers. Every download is checked against a pinned digest or the release’s signing key. From 0.2.7, you can check any release file yourself, too: `gh attestation verify FILE --repo reliaburger/reliaburger`, with the flags in [the release guide](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#build-provenance-attestations). Got Linux machines already? Swap `--laptop` for `--install-only` to install just `relish`, then follow the [Linux servers guide](https://github.com/reliaburger/reliaburger/blob/main/docs/linux-servers.md).

You’ll need a Mac with Apple silicon, or Linux with QEMU and KVM, plus about 8 GiB of free memory and 15 GiB of disk. No Rust, no checkout.

[One node, CLI only, cleanup](https://github.com/reliaburger/reliaburger/blob/main/docs/quickstart.md) · [Read the bootstrap script](https://reliaburger.com/install.sh) · [Release notes](https://github.com/reliaburger/reliaburger/releases/tag/v0.4.2)

NETBOOT sh

```
relish image download --dir os
```
```
sudo relish netboot os
```
```
relish machines
```
```
relish machines claim ~/lab --create --name lab --operator 192.168.1.10 192.168.1.51 192.168.1.52 192.168.1.53
```

New in 0.3.0, and [Beta](https://reliaburger.com/features#cluster-bare-metal-in-an-hour). Skip the laptop VMs and use real machines: your laptop serves the OS over the network, each machine installs itself in under a minute, and one command makes them a cluster. Leave `relish netboot` running, power the machines on, and claim them from a second terminal once each screen shows a claim key. No USB sticks and no distro.

You’ll need two or more x86\_64 or arm64 machines with UEFI network boot, a supported wired network card, at least 2 GiB of RAM and an 8 GB disk, all on the same LAN, plus a laptop or spare box to serve them. Turn Secure Boot off. **The installer erases the largest built-in disk.** A disk that isn’t blank waits for your yes first.

[Watch it, and what hardware works](https://reliaburger.com/#netboot) · [The appliance chapter of the manual](https://github.com/reliaburger/reliaburger/blob/main/docs/manual/17_appliance.md)

INSTALL Homebrew

```
brew install reliaburger/tap/relish
relish setup --quickstart
```

From 0.2.7, Homebrew installs `relish` on a Mac with Apple silicon or on Linux, and `brew upgrade relish` keeps it current. The second line builds the same laptop cluster as the one-line install. Got Linux machines already? Run `relish setup --ssh user@host,user@host` instead.

Homebrew manages only the CLI. A cluster’s nodes still upgrade with `relish upgrade`, and `relish uninstall` leaves the Homebrew copy for `brew uninstall relish` to remove.

[The tap](https://github.com/reliaburger/homebrew-tap) · [One node, CLI only, cleanup](https://github.com/reliaburger/reliaburger/blob/main/docs/quickstart.md)

**Where it stands**

Good enough for home labs and dev clusters. Not for production until 1.0.0, which we’re aiming for at the end of February 2027. Until then, an upgrade can mean starting a fresh cluster. [What’s ready, feature by feature](https://reliaburger.com/features), and [what 1.0.0 requires](https://github.com/reliaburger/reliaburger/blob/main/docs/1.0.md).

[Roadmap](https://github.com/reliaburger/reliaburger/blob/main/docs/roadmap.md)

**0.4.2: When a node dies**

What that line installs, released on 31 December 2026. A volume app survives losing its node: `[app.NAME.standby]` keeps a copy of its volume on a second node, no older than the `max_loss` you state, and when its node dies the app starts there, with a writer lease that keeps the old node from writing on. On three Wyse 3040s, with the power lead pulled, a PostgreSQL served again 159 s later having lost 135 s of writes against a 5-minute window. `relish snapshot restore` puts an app’s archives back onto any node, `relish snapshot rehearse` tries a restore and throws it away, and `relish inspect` says what losing each node would do to an app. It changes the cluster formats, so a 0.4.1 cluster starts afresh on 0.4.2: `relish cluster export` and `import` carry its configuration across, and an appliance reinstalls from the 0.4.2 image. 0.4.1 brought cordon, drain and cold moves of an app and its volume, and a gallery of [worked examples](https://reliaburger.com/examples/) shows real apps end to end.

[Release notes](https://github.com/reliaburger/reliaburger/releases/tag/v0.4.2)

**0.4.3: Verdicts in a second**

Next. A deploy says whether it worked as soon as the cluster knows, not at the next poll, and names a failing health check while it’s failing, so a build and a deploy end in one verdict.

[Milestone](https://github.com/reliaburger/reliaburger/milestone/41)

**0.4.4: Changes that prove themselves**

Planned. A change carries a check: the cluster measures the app before and after, answers held, failed or inconclusive, and undoes a change that fails.

[Milestone](https://github.com/reliaburger/reliaburger/milestone/42)

THE EVIDENCE

2,357,254,429

no-op tasks in one real day, on three 4-vCPU VMs. [Batch jobs](https://reliaburger.com/#job-throughput) · [The record](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-05-v0.3.5-day-run.md)

8 hours

of killed agents, power cuts and partitions before every release. [The gate](https://reliaburger.com/#release-testing)

1/10

of the code: 202,730 lines of Rust against 2,134,280 of Go. [How it was counted](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-11-10-loc-comparison.md)

0 of 30

recorded agent sessions changed the cluster by themselves. [The record](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-11-06-v0.2.7-exit-test.md#second-run-1742-utc)

## A young project you can verify

Popularity no longer protects code: 92,319 CVEs from January to October 2026, against 41,213 a year earlier ([RuntimeWire’s count of NVD](https://runtimewire.com/article/nvd-recorded-2-24-times-as-many-cves-from-january-through-october-as-in-the-same)). What protects it is less code, open to checking, with fixes that reach every node fast.

Reliaburger’s answer, and where each part stands on 4 December 2026
| The answer               | What exists                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             | What doesn’t yet                                                                                                                                                                                                                                                  |
| ------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| One thing to upgrade     | Not Kubernetes, etcd, a CNI, an ingress controller, cert-manager, Prometheus, Grafana, a log stack, Argo CD and a registry, each on its own release cycle, but one binary. `relish upgrade start` rolls it across the cluster, signed, with automatic rollback, and we shipped twenty-two releases in [67 days](https://github.com/reliaburger/reliaburger/blob/main/docs/roadmap.md#releases-after-010). On our [appliance OS](https://github.com/reliaburger/reliaburger/blob/main/docs/manual/17_appliance.md), new in 0.3.0, `relish os` rolls the OS the same way. | On any other Linux the OS patches separately. A person starts every upgrade, and before 1.0 a format change needs a [fresh cluster](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#compatibility-before-100).                             |
| Continuously scrutinised | Apache 2.0, and every release `relish` carries its own source. Claude Code found and patched a bug we planted in it in [5 of 5 runs](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-11-06-v0.2.7-exit-test.md) (0.2.7’s exit test, 6 November 2026). Fuzzing, mutation tests and a dependency audit run on a schedule.                                                                                                                                                                                                                    | A scheduled LLM review of the whole code base is a design goal for [1.0](https://github.com/reliaburger/reliaburger/issues/1840). Today LLM reviews happen in audits someone starts.                                                                              |
| Ten times less code      | 202,730 lines of Rust on 10 November 2026, against 2,134,280 lines of Go for the Kubernetes projects that cover the same features, counted with the [same tool and rules](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-11-10-loc-comparison.md).                                                                                                                                                                                                                                                                                        | Lines aren’t bugs, and the Kubernetes side does more. Without Cilium and Grafana it’s [6.7 times](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-11-10-loc-comparison.md#results).                                                  |
| One advisory stream      | Our issues, plus RustSec for our crates. Kubernetes’s own feed alone has [95 CVEs](https://kubernetes.io/docs/reference/issues-security/official-cve-feed/) by 10 November 2026, and etcd, containerd, runc, Helm and Argo CD each keep their own.                                                                                                                                                                                                                                                                                                                      | The crates bring their own advisories: [six exceptions](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-11-29-dependency-exceptions.md) on 29 November 2026, five for crates nobody maintains and one for code our build leaves out. |

[The design goal, with every source](https://github.com/reliaburger/reliaburger/blob/main/docs/whitepaper.md#trust-from-scrutiny-not-popularity) · [Self-upgrades](https://github.com/reliaburger/reliaburger/blob/main/docs/whitepaper.md#21-self-upgrades) · [The release log](https://github.com/reliaburger/reliaburger/blob/main/docs/release-log.md)

## Every release survives eight hours of abuse

Green unit tests don't ship a release. Every candidate is built and signed once, installed the way you'd install it, then left running for hours while a harness kills agents, cuts power, partitions the network and walks upgrades. One lost write, one job that runs twice or one unexplained restart fails it. Only the maintainer promotes it, and only the exact files that passed.

**The latest: 0.4.2, 31 December 2026.** One staged nightly of the train, on the full gate because it changes the cluster formats, on the Mac Studio, then the release build’s own runs. The nightly passed everything: the power cuts, both one-hour soaks and the 8-hour job soak, all clean. The soak’s new checks for this release ran on probation: four failovers out of four in the 8-hour soak, none losing more than a minute of writes and never two writers, though one in a one-hour soak served again a second over its 300 s bound. The release build passed both staged installs, twelve broken failovers out of twelve on a Mac and on Linux, and a whole cluster rebuilt on new machines from its object store. On three Wyse 3040s, a PostgreSQL whose node lost power served again from its standby 159 s later. It ships with one known issue worth knowing: shortly after a failover, a restore can pick a cut-off node’s stale archive. [The release log](https://github.com/reliaburger/reliaburger/blob/main/docs/release-log.md) has every release’s story.

Show the gate every step, every fault, and what fails a release

1.  **Build and sign.** CI builds every binary and guest image at one commit and signs them. Nothing is rebuilt after this.
2.  **Stage.** The signed files go up as a private pre-release.
3.  **Install it like you would.** `curl | sh` from empty caches, twice, then the five-minute tour and a full teardown.
4.  **Soak.** Three VMs run apps, a volume writer, Redis, a log spammer and exporters while the harness breaks things every few minutes, for about an hour on a compressed schedule.
5.  **Soak with jobs, fast then final.** The same, plus a job campaign at more than the rate of 100 million jobs a day and a node-level fault every cycle: about an hour compressed, then 8 hours on the full schedule, which checks everything the app soak does as well as the jobs.
6.  **Pull the plug.** A throwaway VM loses power mid-write, 10 to 25 times per storage path, and reboots as often with containers and network rules in place.
7.  **Promote.** The maintainer tags the candidate's commit, and the promotion copies the qualified files, byte for byte, into the release.

What the soak does to the cluster, every hour of the full schedule
| Fault              | How                                                                                                   |
| ------------------ | ----------------------------------------------------------------------------------------------------- |
| Agent killed       | SIGKILL Bun on a follower, then on the leader                                                         |
| Killed mid-deploy  | A rolling deploy, with SIGKILL 0–20 s later on a node receiving a replacement                         |
| Power cut          | A VM forced off for 60–180 s, then started again                                                      |
| Chaos              | `relish fault`: kill, pause, delay, drop, partition and DNS failure                                   |
| Upgrade walk       | Every node to a signed soak build and back, every other walk with a power-off or leader kill mid-walk |
| Node faults (jobs) | Inter-node delay, a full disk and slow fsync                                                          |
| Whole cluster      | Graceful stop and start, quorum loss with two nodes off, and every VM off at once                     |

One occurrence of any of these fails the release: a lost write or a counter that goes backwards, a certificate close to expiry, no leader for more than 30 seconds, a fault that doesn't settle in time, leaked containers, namespaces or memory, an upgrade on the wrong version, an agent panic or an unexplained restart, an agent loop stalled for over a second, a job that runs twice, goes missing or never drains, a council history that isn't linearizable, or job tasks slower than 256 ms to start at the 99th percentile. A failure gets a root cause before anything else happens. A product fix means a new candidate, and every soak starts again.

Show 0.4.2's results headline numbers and charts, each with its record

- [8-hour job soak](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-30-v0.4.2-jobs-final.md): every fault and upgrade walk settled, no data lost, every job drained, agent memory within target (the worst node steady at 371 MiB against 384), a council history linearizable over 257,416 operations and 56 feature checks passed. 7,808 accepted jobs a second against the 1,390 target, job tasks started within 32 ms at the 99th percentile, over 185 million of them, and a 1,048,576-task array took 153 s at the median. Clean.
- [One-hour job soak](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-30-v0.4.2-jobs-fast.md): 7,444 accepted jobs a second. Clean.
- [One-hour app soak](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-30-v0.4.2-sustained-v02-fast.md): every fault kind, special and upgrade walk on the compressed schedule. Clean.
- [Power cuts and reboots](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-30-power-cut-reboot.md): 10 of 10 in every lane.
- [Breaking a failover on purpose](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-31-v0.4.2-failover-recovery-mac.md): twelve scenarios of crashed agents, a leader change, a home back mid-failover and zombie homes, 12 of 12 on a Mac and [12 of 12 on Linux](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-31-v0.4.2-failover-recovery-linux.md), never two writers, on the release build.
- [A clean-machine restore](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-31-v0.4.2-clean-restore.md): every VM destroyed, the cluster rebuilt on new ones from its council backups and volume archives, every byte checked, 430 s from the power cut.
- [Staged installs](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-31-v0.4.2-staged-install-apple-silicon.md): `curl | sh` to a ready cluster in 169 s, then [206 s](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-31-v0.4.2-staged-install-apple-silicon-2.md) from cold caches again, on the release build, most of it downloading; every check passed.
- [On the hardware](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-30-v0.4.2-exit-test.md): three Wyse 3040s. With its node’s power lead pulled, a PostgreSQL served again from its standby 159 s later, having lost 135 s of writes against a 5-minute window; with a node’s network cable pulled, it stopped its own apps 43 s later, no second writer.
- [Every gate and every run](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-31-v0.4.2-release-closure.md): the nightly, the release build’s own runs, and every failure and what it was.

Time runs from the start of each soak. The marks under a chart are its faults and upgrade walks, and the dashed lines its targets. Open a chart to see it full size, with every mark named when you point at it.

### [The 8-hour job soak](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-30-v0.4.2-jobs-final.md)

[![Accepted jobs a second in 10-minute windows over the 8-hour job soak, against the target rate, with the faults marked along the time axis](https://reliaburger.com/assets/soak/2026-12-30-v0.4.2-jobs-final-charts/jobs.svg)](https://reliaburger.com/assets/soak/2026-12-30-v0.4.2-jobs-final-charts/jobs.svg)

Accepted jobs a second, in 10-minute windows, against the target.

[![Bun resident memory per node over the 8-hour job soak, against the 512 MiB target for node 1 and 384 MiB for the others, with the faults marked along the time axis](https://reliaburger.com/assets/soak/2026-12-30-v0.4.2-jobs-final-charts/rss.svg)](https://reliaburger.com/assets/soak/2026-12-30-v0.4.2-jobs-final-charts/rss.svg)

Bun memory per node, with the 512 and 384 MiB targets.

[![Open file descriptors per node over the 8-hour job soak, with the faults marked along the time axis](https://reliaburger.com/assets/soak/2026-12-30-v0.4.2-jobs-final-charts/fds.svg)](https://reliaburger.com/assets/soak/2026-12-30-v0.4.2-jobs-final-charts/fds.svg)

Open file descriptors per node.

[![Bun CPU per node over the 8-hour job soak, as a percentage of one core, with the faults marked along the time axis](https://reliaburger.com/assets/soak/2026-12-30-v0.4.2-jobs-final-charts/cpu.svg)](https://reliaburger.com/assets/soak/2026-12-30-v0.4.2-jobs-final-charts/cpu.svg)

Bun CPU per node, as a percentage of one core.

### [The one-hour app soak](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-30-v0.4.2-sustained-v02-fast.md)

The gate has no separate 8-hour app soak: the job soak above runs the same apps and faults. These are from the compressed one.

[![Bun resident memory per node over the one-hour app soak, against the 512 MiB target for node 1 and 384 MiB for the others, with the faults marked along the time axis](https://reliaburger.com/assets/soak/2026-12-30-v0.4.2-sustained-v02-fast-charts/rss.svg)](https://reliaburger.com/assets/soak/2026-12-30-v0.4.2-sustained-v02-fast-charts/rss.svg)

Bun memory per node, with the 512 and 384 MiB targets.

[![Open file descriptors per node over the one-hour app soak, with the faults marked along the time axis](https://reliaburger.com/assets/soak/2026-12-30-v0.4.2-sustained-v02-fast-charts/fds.svg)](https://reliaburger.com/assets/soak/2026-12-30-v0.4.2-sustained-v02-fast-charts/fds.svg)

Open file descriptors per node.

[![Bun CPU per node over the one-hour app soak, as a percentage of one core, with the faults marked along the time axis](https://reliaburger.com/assets/soak/2026-12-30-v0.4.2-sustained-v02-fast-charts/cpu.svg)](https://reliaburger.com/assets/soak/2026-12-30-v0.4.2-sustained-v02-fast-charts/cpu.svg)

Bun CPU per node, as a percentage of one core.

What the soaks don't prove: they run three small VMs on one machine, so they say nothing about large clusters, real networks between machines or hardware failing. A VM forced off isn't a real power loss, the fault rates are a schedule, not production traffic, the jobs' tasks do no work, and zero failures in 25 runs only rules out failure rates above about 12%. [How each gate works](https://github.com/reliaburger/reliaburger/blob/main/docs/testing.md#before-a-release), and [how it compares with Kubernetes' release testing](https://reliaburger.com/compare/kubernetes#testing).

## Batch jobs: 2,357,254,429 no-op tasks in one real day

Jobs run on the same cluster as your apps, in the room the apps leave free, so there’s no second system to install. Run one task or an array of a million, on a schedule or on demand. Give each task a fresh container for full isolation, share a container across short tasks to start them faster, or run them straight on the host, with no isolation, when speed matters more than the boundary.

**2,357,254,429 no-op host-job tasks in one real day.** The published 0.3.5 ran host jobs for 24 hours on three 4-vCPU VMs on one Mac Studio: 27,274 a second, counted as the council accepted them, not extrapolated from a minute. That’s more than the two billion a day we aimed for, with every node within 1.2 points of its share. The rate went from 27,903 a second in the first hour to 27,092 in the last. The tasks do no work, so this measures the scheduler and its bookkeeping, not your workload: what your jobs do still decides what a cluster sustains, as [the whitepaper](https://github.com/reliaburger/reliaburger/blob/main/docs/whitepaper.md#52-job) says. [Day-run record](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-05-v0.3.5-day-run.md)

A million in one go? 0.4.2’s 8-hour release soak ran 64 arrays of 1,048,576 no-op tasks each while it broke things: the median took 153 seconds, the slowest 810. [Soak record](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-30-v0.4.2-jobs-final.md) · [What’s ready in jobs](https://reliaburger.com/features#jobs)

What does each kind of isolation cost? Here’s the same command, run four ways on the same VM with the same concurrency.

Recorded on 0.4.2, the published binaries, in one 4-vCPU, 8 GiB VM on a Mac Studio (31 December 2026). Four real 60-second windows: 957,818 VM baseline exits, then 1,255 fresh containers, 473,000 shared containers and 769,000 host jobs accepted. These rates are below 0.2.8’s recording because of the guest image, not Reliaburger: [on one guest](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-22-v0.2.8-v0.3.1-same-guest-job-throughput/README.md), 0.2.8 and 0.3.1 run within 2% of each other. Chapter jumps and playback speed change only your view; preparation and cleanup stay visible.

Show the commands run the four scenarios on your own setup

Each scenario defaults to 60 seconds and concurrency 27 per node. The public scenarios use your configured cluster endpoint, token and CA. They submit real work, so use a test cluster.

1.  ```
    relish bench --scenario jobs-vm-baseline
    ```

    Run this inside the Linux VM that runs your jobs. Relish prepares the pinned BusyBox executable before timing raw process exits. This is the local reference, without scheduler or durability costs.

2.  ```
    relish bench --scenario jobs-containers
    ```

    Fresh containers for fully isolated, independent jobs. Each job starts its own container. The node needs rootful Linux runc; image preparation and startup count inside the public window.

3.  ```
    relish bench --scenario jobs-shared-containers
    ```

    Shared containers for repeatable tasks where startup would dominate the work. Each command starts a new process in a reusable container; this doesn't keep an interpreter or AI model resident.

4.  ```
    relish bench --scenario jobs-host-processes
    ```

    Host jobs for maximum speed with no isolation. Bun must run in `auto` or `mixed` mode on supported rootful Linux, with `/bin/busybox` explicitly allowlisted and `mount_isolation = false`. Explicit `runc` mode refuses host jobs; the benchmark doesn't change these permissions.

For a matched comparison, use a single-node test cluster and run all four sequentially on the same VM with the same BusyBox binary. The defaults match the recording's duration and concurrency; available resources determine how many commands actually run. Image pulls count in the public windows unless you've warmed the image beforehand.

```
relish bench --scenario jobs-shared-containers --seconds 60 --concurrency 27 --report shared-jobs.json
```

Change the duration or concurrency to suit your rig. The report includes accepted successes, failures, retries, extrapolated runs/day and cleanup; choose a new report filename for each run. Relish cancels its own work and verifies drain after the timed window, including on Ctrl-C.

[Runtime setup, permissions and measurement details](https://github.com/reliaburger/reliaburger/blob/main/docs/manual/14_batch-jobs.md#measure-job-throughput-with-relish)

Show the results and setup the day run’s memory, rates and testing rig

Bun’s steady memory was 387.6, 354.6 and 317.0 MiB on the three nodes, against targets of 512, 384 and 384 MiB, and its leak check never fired. In the last six hours it still grew by 1.5 to 2.5 MiB an hour. The busiest node’s Bun used 0.76 of a core. 0.2.8’s day on the same Mac Studio, in an older guest (Ubuntu 24.04, kernel 6.8 rather than 26.04 and 7.0), accepted 2,649,391,295 tasks at 30,654 a second, with Bun at 217 to 268 MiB ([its record](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-11-14-v0.2.8-memory-run.md)). The lower rate and higher memory since then are under investigation ([#2663](https://github.com/reliaburger/reliaburger/issues/2663)). 0.2.3’s day, on a laptop, reached 1.8 billion and grew Bun to 316–345 MiB ([its record](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-10-28-v0.2.3-day-run.md)); the hardware differs, so that isn’t a like-for-like comparison.

[![Bun resident memory per node over the 24-hour day run of 0.3.5, rising from about 130 to 175 MiB at the start to about 390 MiB on node 1, 345 MiB on node 2 and 310 MiB on node 3, with small drops every six hours, against the 512 MiB target for node 1 and 384 MiB for the others](https://reliaburger.com/assets/day-run/rss.svg)](https://reliaburger.com/assets/day-run/rss.svg)

Bun memory per node over the day run, with the 512 and 384 MiB targets. The drops at hours 6, 12, 18 and 24 are the run’s own diagnostic: it asked the allocator to hand its free memory back.

All three job types get the same resource admission, durable ownership, retries and accepted outcomes. Host jobs also need an explicitly allowlisted binary.

Released v0.2.0: the median of five rounds of the four scenarios, 60 seconds each. Same VM, BusyBox command and concurrency cap of 27. Daily figures are extrapolated.
| Execution         | Best for                                         | Completed in 60 seconds | Rate       | Extrapolated runs/day | Retries          |
| ----------------- | ------------------------------------------------ | ----------------------- | ---------- | --------------------- | ---------------- |
| VM baseline       | Raw-process reference on this VM                 | 929,510 raw exits       | 15,491.8/s | 1.3B                  | Not applicable   |
| Fresh containers  | Fully isolated, independent jobs                 | 762 accepted jobs       | 12.7/s     | 1.1M                  | 1 in five rounds |
| Shared containers | Repeatable tasks; amortised container startup    | 175,000 accepted jobs   | 2,916.7/s  | 252M                  | 0                |
| Host jobs         | Maximum speed for trusted commands; no isolation | 280,000 accepted jobs   | 4,666.7/s  | 403.2M                | 0                |

Testing rig: a local Lima VM on an Apple M2 Max host (12 physical cores, 32 GiB host RAM), with 4 vCPU and 8 GiB allocated to Ubuntu 24.04 aarch64, Linux 6.8 and runc 1.4. These figures measure the per-job overhead of BusyBox `true`, a command that does no work; benchmark your real commands on your own hardware when sizing a cluster. Single windows vary: across the five rounds, raw and host-job rates varied by about a quarter and the container paths by up to 15%. With 13 ms of real work per task, host jobs reached three quarters of the raw rate in an earlier rerun.

The VM baseline is a raw-process reference for this VM and command, not a ceiling. It counts successful exits without resource enforcement, durable ownership or task ledgers. Public rows count unique accepted successes received within the window; their rate gap includes those guarantees. Runs/day multiplies the minute count by 1,440; it isn't an observed daily total.

The published v0.2.0 binaries, 4 vCPU / 8 GiB, Ubuntu 24.04 aarch64, beside a 500m BusyBox web app. Pinned BusyBox commands, warm images and cold executors. The recording above is one run of the published 0.4.2 on a different host, an Apple M5 Max Mac Studio, so its rates aren't comparable with this table's. All public paths request 25m CPU / 32 MiB and enforce a one-core limit; native/shared helpers reserve another 10m / 8 MiB. One active submission caps each public mode at 27. Fresh containers use one-job receipt chunks; fast modes use 1,000-job chunks to amortise reporting. The receipt size controls reporting, not resource admission. Counts conservatively exclude results after the last sample. Preparation, cancellation and verified cleanup remain visible outside the 60-second windows. All windows have zero failures and no retries.

[v0.2.0 measurements](https://github.com/reliaburger/reliaburger/tree/main/docs/qualification/2026-10-17-v0.2.0-job-throughput) · [Recording's report](https://reliaburger.com/assets/job-throughput-report.json) · [The recording's raw results](https://github.com/reliaburger/reliaburger/tree/main/docs/qualification/2026-12-31-v0.4.2-job-throughput-recording) · [Job manual](https://github.com/reliaburger/reliaburger/blob/main/docs/manual/14_batch-jobs.md)

Arrays suit data preparation, offline evaluation and independent inference commands. Each job still starts a process; keeping an AI model resident is a separate planned executor.

## Bare metal: power on, install, join

Does your x86\_64 or arm64 hardware boot over the network? Then it boots straight into Reliaburger. From a mini PC to a rack server, each machine installs itself in under a minute, and one command makes them a cluster. No USB sticks, no distro, nothing to configure on each machine. Your router keeps handing out the addresses; relish only answers the boot part.

What works: it’s [Beta](https://reliaburger.com/features#cluster-bare-metal-in-an-hour), built for the Dell Wyse 3040, and other firmware may still have surprises. Lab builds of the 0.3.5 train passed the [exit test](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-11-20-wyse-3040.md) on three of them (30 November to 2 December 2026), from power-on to a cluster. The installer drives Realtek RTL8111, RTL8168 and RTL8125, Intel I219, I225, I226, I210 and I350 and Broadcom tg3 network cards, plus USB Ethernet adapters. Secure Boot must be off. Raspberry Pis aren’t supported yet; they’re [planned](https://github.com/reliaburger/reliaburger/issues/1971).

![Three black Dell Wyse 3040 thin clients, each about the size of a paperback, leaning on a 16-port Netgear switch on a desk, joined to it by short blue network cables](https://reliaburger.com/assets/wyse-lab.webp)

Our test rig: three Dell Wyse 3040s and a switch.

Three machines with blank disks network-boot into Reliaburger and become one cluster. They’re QEMU VMs with UEFI firmware on a virtual switch, run by [scripts/demo/netboot.sh](https://github.com/reliaburger/reliaburger/blob/main/scripts/demo/netboot.sh) in CI, serving a lab build of the OS signed with that run’s own key. Idle time is cut to two seconds; every wait says how long it really took.

Show the commands from blank disks to a cluster

1.  In each machine’s firmware setup, turn on UEFI network boot and turn Secure Boot off. A blank disk falls through to the network by itself.

2.  ```
    relish image download --dir os
    ```

    Fetches the newest OS release for every architecture into `os/`, checked against the release key `relish` carries.

3.  ```
    sudo relish netboot os --mac d8:9e:f3:12:34:56 --mac d8:9e:f3:12:34:57 --mac d8:9e:f3:12:34:58
    ```

    Serves the boot part, for the machines you list and no others: iPXE over TFTP, then the installer and the image over HTTP. Leave it running and power the machines on. Each one installs, reboots into Reliaburger and shows a claim key on its screen. A disk that isn’t blank waits for your yes here first.

4.  ```
    relish machines
    ```

    Lists the machines on your network that are waiting to be claimed: address, MAC and architecture.

5.  ```
    relish machines claim ~/lab --create --name lab --operator 192.168.1.10 d8:9e:f3:12:34:56 d8:9e:f3:12:34:57 d8:9e:f3:12:34:58
    ```

    Makes them one cluster. For each machine, it asks whether the claim key it got is the one on that machine’s screen, then asks you to back up the cluster’s master key. `--operator` is your laptop’s address.

6.  ```
    relish nodes
    ```

    Three nodes alive. From here it’s the same cluster as the tour’s: deploy with `relish apply`, and update the OS with `relish os upgrade`, one node at a time.

Serving from a Mac, an isolated switch, firmware quirks: [the appliance chapter of the manual](https://github.com/reliaburger/reliaburger/blob/main/docs/manual/17_appliance.md).

## Read more

Documentation lives with the code. 

DESIGN & INTENT

### [The whitepaper](https://github.com/reliaburger/reliaburger/blob/main/docs/whitepaper.md)

The architecture, its trade-offs and the longer-term vision. Includes features still planned.

START HERE

### [User documentation](https://github.com/reliaburger/reliaburger/blob/main/docs/README.md)

Build requirements, runtimes, configuration, secure cluster setup and CLI commands.

IMPLEMENTATION

### [Component design docs](https://github.com/reliaburger/reliaburger/tree/main/docs/design)

Protocols, data structures, failure modes and decisions for each subsystem.

WALKTHROUGH

### [Building Reliaburger](https://github.com/reliaburger/reliaburger/tree/main/docs/book)

The companion book: build the orchestrator while learning Rust and distributed systems. For programmers coming from C, Python or Go.

REFERENCE

### [The manual & examples](https://github.com/reliaburger/reliaburger/tree/main/docs/manual)

The manual is also embedded in `relish manual`. Browse the [example configs](https://github.com/reliaburger/reliaburger/tree/main/examples) by phase and runtime.

CURRENT STATE

### [Roadmap & backlog](https://github.com/reliaburger/reliaburger/blob/main/docs/roadmap.md)

What’s implemented, what 0.4.2 leaves out and what’s next.

WORKED EXAMPLES

### [Examples](https://reliaburger.com/examples/)

A [web app with Postgres](https://reliaburger.com/examples/web-app-with-postgres), a [worker with a queue](https://reliaburger.com/examples/worker-with-a-queue), a [cron job](https://reliaburger.com/examples/cron-job), a [static site](https://reliaburger.com/examples/static-site), an [app from Kubernetes YAML](https://reliaburger.com/examples/from-kubernetes) and a [batch array](https://reliaburger.com/examples/batch-array): whole configs, commands and output, each one tested.

ALTERNATIVES

### [Compare](https://reliaburger.com/compare/)

Against [Kubernetes](https://reliaburger.com/compare/kubernetes), [Nomad](https://reliaburger.com/compare/nomad), [k3s](https://reliaburger.com/compare/k3s), [Docker Compose](https://reliaburger.com/compare/docker-compose), [Coolify](https://reliaburger.com/compare/coolify) and [Uncloud](https://reliaburger.com/compare/uncloud), with commands and sources beside the claims, and [how they were checked](https://reliaburger.com/compare/methodology).

EVERY RELEASE

### [Changelog](https://github.com/reliaburger/reliaburger/blob/main/CHANGELOG.md)

What each release added, changed and fixed, newest first.

Every release carries PDFs, and these links always fetch the latest: [whitepaper](https://github.com/reliaburger/reliaburger/releases/latest/download/reliaburger-whitepaper.pdf), [design docs](https://github.com/reliaburger/reliaburger/releases/latest/download/reliaburger-design-docs.pdf), [the book](https://github.com/reliaburger/reliaburger/releases/latest/download/building-reliaburger.pdf) and [roadmap](https://github.com/reliaburger/reliaburger/releases/latest/download/reliaburger-roadmap.pdf). The Markdown on GitHub follows `main`, so it can be newer.

## What’s in the burger

The names are burger ingredients, and the burger is the architecture. `bun` runs on each node and holds every layer; `relish` talks to its API. Each layer links its design document.

1.   [Deployments](https://github.com/reliaburger/reliaburger/blob/main/docs/design/deployments.md)Rollouts, health gates, rollback
2.   [Bun / Grill](https://github.com/reliaburger/reliaburger/blob/main/docs/design/agent-bun.md)Agent, container lifecycle, health checks
3.   [Sesame](https://github.com/reliaburger/reliaburger/blob/main/docs/design/security-sesame.md)PKI, mTLS, secrets, authorisation
4.   [Lettuce](https://github.com/reliaburger/reliaburger/blob/main/docs/design/gitops-lettuce.md)GitOps, reconciliation
5.   [Onion](https://github.com/reliaburger/reliaburger/blob/main/docs/design/discovery-onion.md)DNS, service discovery, eBPF
6.   [Pickle](https://github.com/reliaburger/reliaburger/blob/main/docs/design/registry-pickle.md)OCI registry, image distribution
7.   [Mustard / Council](https://github.com/reliaburger/reliaburger/blob/main/docs/design/gossip-mustard.md)SWIM membership, Raft consensus
8.   [Mayo](https://github.com/reliaburger/reliaburger/blob/main/docs/design/metrics-mayo.md) / [Ketchup](https://github.com/reliaburger/reliaburger/blob/main/docs/design/logs-ketchup.md)Metrics, SQL queries, logs
9.   [Meat](https://github.com/reliaburger/reliaburger/blob/main/docs/design/scheduler-meat.md)Placement, resources, scheduling
10.  [Smoker](https://github.com/reliaburger/reliaburger/blob/main/docs/design/chaos-smoker.md)Fault injection, recovery testing
11.  [Relish](https://github.com/reliaburger/reliaburger/blob/main/docs/design/cli-relish.md) / [Brioche](https://github.com/reliaburger/reliaburger/blob/main/docs/design/ui-brioche.md)CLI, terminal UI, web dashboard
12.  [Wrapper](https://github.com/reliaburger/reliaburger/blob/main/docs/design/ingress-wrapper.md)Ingress, TLS, connection draining

## Build it from source

Hacking on Reliaburger itself? Start with a local process. No container runtime required.

You’ll need Rust and your platform’s build tools. This runs `hello` as a host process on one node: no images, no isolated container, only the binaries the node config allows.

For real OCI containers, use runc on Linux. On macOS, the managed laptop quickstart uses Linux VMs. Direct Apple Container is deferred beyond 0.4.2.

[Build requirements & runtime setup](https://github.com/reliaburger/reliaburger/blob/main/docs/README.md) 

LOCAL DEVELOPMENT sh

```
# Terminal 1 · build and start the agent
git clone https://github.com/reliaburger/reliaburger
cd reliaburger
cargo build --bins
target/debug/bun --runtime process \
  --config examples/node/process-runtime.toml

# Terminal 2 · from the same checkout
target/debug/relish apply \
  examples/phase-1/proc-first-run.toml
target/debug/relish status
target/debug/relish apps
target/debug/relish
```

Web dashboard: `http://127.0.0.1:9117/`

CODE, TESTS, DOCUMENTATION

## Find something that doesn’t work?

Open an issue with your OS, runtime, config and the steps to reproduce it. Implementation changes come with tests and a chapter in the book.

Questions, ideas and “I ran it on…” go in [GitHub Discussions](https://github.com/reliaburger/reliaburger/discussions); bugs go in issues.

[GitHub issues](https://github.com/reliaburger/reliaburger/issues)

---

The Markdown copy of <https://reliaburger.com/>.
