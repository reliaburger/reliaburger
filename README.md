<p align="center">
  <img src="assets/images/reliaburger_logo_v1.jpg" alt="Reliaburger" width="400">
</p>

# Reliaburger

<!-- hero:start -->
**The container platform built for AI agents to run. From hosts to apps in minutes.**

The whole container platform in one binary, designed for AI agents to install,
operate, debug and improve. The platform team you need, in a box.
<!-- hero:end -->

**Status:** 0.4.2 was released on 31 December 2026: "When a node dies", with a standby copy of a volume app on a second node and failover onto it when its node dies, losing no more than the app's stated window, restore from the object store onto any node, and recovery rehearsals. 0.4.3, next, has a deploy say whether it worked sooner, and name a failing health check while it fails ([roadmap](docs/roadmap.md)). Until 1.0.0, Reliaburger is good enough for home labs and dev clusters, not for production ([what 1.0.0 requires](docs/1.0.md)).

## Five minutes, zero to cluster

You'll need a Mac with Apple silicon, or Linux with QEMU and KVM, plus about
8 GiB of free memory and 15 GiB of disk. The one-line installer fetches signed
binaries, which you can check with `gh attestation verify`
([how](docs/releasing.md#build-provenance-attestations)). `--laptop` asks for
a development cluster on this computer. Without a flag the installer only
explains the choices, including clusters on Linux machines you already have
(`--install-only`, then the [Linux servers guide](docs/linux-servers.md)).
With Homebrew, from 0.2.7: `brew install reliaburger/tap/relish`, then
`relish setup --quickstart` (or `relish setup --ssh user@host,...`). Short
of memory? From 0.3.5 `--profile lite` builds nodes that fit in 1 GiB
([getting started](docs/manual/00_getting-started.md#small-machines-the-lite-profile)).

```sh
# Install relish and build a three-node cluster in Linux VMs on this laptop
curl -fsSL https://reliaburger.com/install.sh | sh -s -- --laptop
relish verify                        # every node runs the published release, byte for byte

# Build a burger on the cluster (Buildah on a node, into the built-in
# registry, signed): one Go program that plays every layer
curl -fsSL https://reliaburger.com/demo/burger.tar.gz | tar xz
relish build burger/burger.toml
relish images                        # burger:v1, built for amd64 and arm64
relish apply burger/burger.toml      # six layers, a counter and a diner
relish status                        # the whole cluster on one screen
relish apps counter                  # counter-0, -1 and -2, one on each node
relish council status                # every node's view of the council
curl http://burger.localhost:18080   # the burger, layer by layer; open it in a browser too

# Ten jobs from the same image cook patties beside the running apps
relish batch submit burger/jobs.toml
relish batch watch 1                 # the number submit printed
relish jobs                          # the finished run and its rate

# Cut a layer off, roll one forward, roll a bad one back, scale one up
relish fault partition lettuce --from counter --duration 30s --acknowledge  # a gap
relish apply burger/cheese-v2.toml        # a rolling deploy to blue cheese
relish apply burger/patty-v3.toml         # fails its health check, rolled back
relish history patty
relish apply burger/triple-patty.toml     # a triple patty

# An AI agent proposes a change; you approve it, then undo it
AGENT=$(relish token create --name burger-agent --agent --role deployer --namespaces default --ttl 1h)
relish agent propose scale patty --replicas 2 --reason "a double is plenty" --token "$AGENT"
relish proposal approve 1 --yes           # a double patty
relish undo 1 --yes                       # a triple again

# Kill a patty, then ask what happened
relish fault kill patty --acknowledge     # a double, then a triple again
relish timeline --app patty               # what happened and why, from every node

# See every hop from counter to patty: DNS, VIP, eBPF map, firewall, TCP
relish path counter --to patty
relish metrics counter               # its own Prometheus metrics, scraped for you

# Make the patties slow, but only for the counters, for two minutes
relish fault delay patty 300ms --from counter --duration 2m --acknowledge
relish path counter --to patty --count 3
relish dashboard                     # live charts in the browser

# Lose a whole machine and watch the cluster recover
relish local stop node-3
relish inspect counter               # three counters again, over the survivors
relish wtf                           # what's wrong and what to do about it

# Clean up
relish local destroy --yes
relish uninstall
```

The [five-minute tour](docs/manual/08_five-minute-tour.md) explains each step,
and the [laptop quickstart](docs/quickstart.md) covers prerequisites, retries
and single-node setups.

Would you rather your agent did it? Tell it "Set up a Reliaburger cluster for
me. Start at https://reliaburger.com/agents." The playbook there
([working with an AI agent](docs/manual/16_working-with-an-ai-agent.md#setting-up-a-cluster-for-your-human))
asks where the cluster should run and creates nothing that costs money without
your yes. To give an agent you already use the read-only MCP server,
`relish mcp`, click
[Add to Cursor](https://cursor.com/en/install-mcp?name=reliaburger&config=eyJhcmdzIjpbIm1jcCJdLCJjb21tYW5kIjoicmVsaXNoIn0%3D) or
[Add to VS Code](https://insiders.vscode.dev/redirect?url=vscode%3Amcp%2Finstall%3F%257B%2522args%2522%253A%255B%2522mcp%2522%255D%252C%2522command%2522%253A%2522relish%2522%252C%2522name%2522%253A%2522reliaburger%2522%257D)
(Goose's button is on [the agents page](https://reliaburger.com/agents#add-to-your-agent)),
or run `claude mcp add reliaburger -- relish mcp` for Claude Code.
`relish agent setup` wires up every agent on this machine, and shows the diff
before it writes anything. From an admin context, `relish mcp` makes and sends
a read-only token of its own, so an agent never holds admin credentials.

## What's in it

- **Kubernetes YAML:** `relish apply` takes most manifests and tells you what it changed or dropped.
- **Docker Compose:** `relish import` turns a `compose.yaml` into TOML and names every key it couldn't carry over.
- **Clustering without etcd:** SWIM gossip finds nodes, and a Raft council inside the agent holds the state.
- **Service discovery in the kernel:** a virtual IP and `.internal` name per app, routed by an eBPF connect hook.
- **Ingress with TLS:** host-based routing, WebSockets, streaming and connection draining, and a LAN address that fails over between ingress nodes without a load balancer.
- **Security on by default:** mTLS between nodes, join tokens, encrypted secrets, scoped API tokens and signed images.
- **Tenants kept apart:** namespaces can't reach each other unless you let them, and egress has allowlists.
- **A way in for operators:** `relish exec` runs a command in an instance, and `relish port-forward` tunnels a local port to one instance's port over the API, with exec's authorisation and an audit record.
- **An audit log:** who applied, deleted, exec'd, upgraded or broke what, and from where.
- **A registry on every node:** Pickle stores, caches and builds OCI images inside the cluster.
- **Metrics, logs and alerts:** scraped, captured and exported by the agent, with nothing else to install. Alerts are four built-in node rules for now ([#1773](https://github.com/reliaburger/reliaburger/issues/1773)).
- **Batch jobs:** one-off jobs, cron, deploy hooks and task arrays of millions, beside your apps, in fresh or shared containers or as host commands with no isolation.
- **Deploys and GitOps:** health-gated rolling deploys with rollback, and one-line changes without a manifest (`relish set env web POOL_SIZE=12`, which an agent proposes with `relish agent propose set-env`, and `relish apply -f -` from a pipe); blue-green deploys and autoscaling, which the release gate now exercises, and Git sync, which is [Beta](https://reliaburger.com/features#gitops-sync-from-a-git-repository) and outside the gate.
- **Policies and templates:** CEL rules that refuse, warn or fill in defaults, and typed templates instead of CRDs.
- **Your own controllers:** an ordinary app with a scoped token, no operator SDK.
- **Chaos as a command:** `relish fault` injects latency, partitions, kills and pressure, and cleans up after itself. A server install opts in first (a laptop cluster from `relish setup --quickstart` comes opted in), and every fault needs `--acknowledge`.
- **Bare metal in an hour ([Beta](https://reliaburger.com/features#cluster-bare-metal-in-an-hour), built for the Dell Wyse 3040):** `relish netboot` installs our appliance OS on blank machines over the network, `relish machines claim` brings them into a cluster, and `relish os` rolls an OS update across it one node at a time, with automatic fallback. Each machine's monitor shows a read-only dashboard of the node and its cluster, with a hidden invaders game whose hits kill real instances through Smoker once a cluster admin turns kill mode on (`relish os settings --set`).
- **Maintenance without a dip:** `relish drain` empties a node by starting each replica's replacement elsewhere before it stops the old one, names what can't move, and leaves the node cordoned until `relish uncordon`. With `--move-volumes` it also carries an app's managed volume to another node, cold, checking every file before the target takes over; `relish move` does the same for one replica. `relish wtf` says what a drain waits for and which apps a forced one stopped.
- **Self-upgrade:** `relish upgrade` rolls a signed `bun` across the cluster without restarting workloads, and `relish verify` checks every node runs the published release, byte for byte. When a release changes the cluster formats, `relish cluster export` and `relish cluster import` carry your apps, jobs, namespaces, policies and sealed secrets to a fresh cluster.
- **Diagnostics for incidents:** `relish wtf` and `relish path` say what's wrong and where. `relish status` sums up the whole cluster on one screen, `relish apps` lists the apps, and `relish timeline` shows what changed before a failure, with the rule and evidence behind each decision. `relish exec -it web -- sh` opens a shell in an instance, and every session is in the audit log. `relish inspect` says what losing each node would do to an app, from the scheduler's own placement pass, and `relish wtf` checks the goals you declare (`survive_node_loss`, `spread_across = "zone"`).
- **Built for agents:** `relish agent` answers in bounded JSON, and `relish mcp` serves it over MCP. An agent proposes a change, a person or a policy approves it with `relish proposal approve` or the buttons on the dashboard's Proposals page, signed in on the leader, `relish undo` puts it back, `relish lease` keeps two of them off the same app, and `relish gym run` tests your own agent on your own cluster. Proposals are new in 0.2.8, so their shape may still change, and the gym is [Beta](https://reliaburger.com/features#agents-agent-gym).
- **A terminal UI and a web dashboard:** run `relish` with no arguments, or `relish dashboard`. Scale an app with `+` and `-` on its Instances tab, or `relish scale web --replicas 3`; the next apply of its file puts back the file's count.
- **The manual and the source in the binary:** `relish manual` and `relish source` work offline.

[Everything 0.4.2 does](docs/README.md#whats-in-the-binary), what you
don't have to install, and its [limits](docs/README.md#scope-and-limits) are
in the documentation. The
[feature status page](https://reliaburger.com/features) rates every
feature Ready, Beta, Alpha or Planned.

## Where to go next

- [reliaburger.com](https://reliaburger.com): the tour, recorded, plus job throughput and how a release is tested.
- [Worked examples](https://reliaburger.com/examples/): a web app with Postgres, a worker with a queue, a cron job, a static site, an app from Kubernetes YAML and a batch array, each config tested.
- [The user manual](docs/manual/00_getting-started.md), also built into `relish manual`. Its [reference](docs/manual/13_reference.md#every-relish-command) lists every `relish` command.
- [The documentation](docs/README.md): features, limits, and building and running from source.
- [*Building Reliaburger*](docs/book/00-preface.md), the book of how we built each subsystem, teaching Rust and distributed systems to programmers who know C, Python or Go.
- [The whitepaper](docs/whitepaper.md) for the architecture and its trade-offs, and the [design docs](docs/design/) for each subsystem.
- [The comparisons](https://reliaburger.com/compare/) with Kubernetes, Nomad, k3s, Docker Compose, Coolify and Uncloud.
- [The roadmap](docs/roadmap.md) for what's next and the known gaps.
- [The changelog](CHANGELOG.md) for what changed in each release, and whether your cluster can roll onto it.

## Contributing

Bug reports and pull requests are welcome. Read the
[contributing guide](CONTRIBUTING.md) first: it covers
[building from source](CONTRIBUTING.md#development-setup), and changes come
with tests and a matching update to the book. Report a bug through an
[issue form](https://github.com/reliaburger/reliaburger/issues/new/choose).
Questions, ideas and "I ran it on…" go in
[GitHub Discussions](https://github.com/reliaburger/reliaburger/discussions), and bugs in issues. You're
welcome to use AI tools if you say so and a human answers for every line;
agents start with [AGENTS.md](AGENTS.md). Vulnerabilities go privately, as
[SECURITY.md](SECURITY.md) describes, and there's no bounty.
[`.devcontainer/`](.devcontainer) gives you CI's toolchain in one step for
`make ci` (the portable suite only), and issues labelled `missed-mutant` are
self-checking first tasks.

## Licence

[Apache 2.0](LICENSE)
