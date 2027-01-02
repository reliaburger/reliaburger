# Relish: CLI & TUI Design Document

**Status:** Partly shipped. Every `relish` command here exists unless it's marked *(planned)*, and a test checks that.
**Reconciled against:** not reconciled (§4 and §10 checked against 0.3.4, #2513)
**Sketches:** the §4 listings marked as sketches, the planned plan and diff types in §5, the commands marked *(planned)*, §13

## 1. Overview

Relish is the CLI and interactive terminal UI for Reliaburger. It's a single Rust binary that replaces five separate tools from the Kubernetes ecosystem: `kubectl` (cluster management), `k9s` (interactive TUI), `stern` (multi-instance log streaming), `kubectl-debug` (debug containers), and `terraform plan` (change previewing). Every debugging, diagnostic, configuration, and operational capability is compiled into the binary. There's nothing to install, no plugins to manage, no separate monitoring stack to query, and no shell scripts to maintain.

Relish operates in two modes:

- **CLI mode:** When invoked with a subcommand (`relish status`, `relish apply production/ --dry-run`, `relish wtf`), it executes the command, prints output, and exits. Suitable for scripting, CI pipelines, and quick one-off operations.
- **TUI mode (Phase 13):** When invoked with no arguments (`relish`), it launches a full-screen interactive terminal UI similar to k9s or htop, intended as the primary operational interface for day-to-day cluster management. It provides real-time views of apps, nodes, jobs, events, logs, and routes with keyboard-driven navigation. This is the Phase 13 deliverable (`src/relish/tui/`); the earlier phases ship the CLI mode above, and bare `relish` returned a usage error until Phase 13 wired the TUI in.

Both modes use the same underlying API client and output formatting. Anything visible in the TUI can also be retrieved via CLI commands, and anything scriptable via the CLI is navigable in the TUI.

### Design Principles

1. **Zero-install debugging.** Every diagnostic tool is built in. An on-call engineer with the Relish binary and a valid token can diagnose any cluster issue without installing additional software.
2. **Plan before apply.** Borrowing from Terraform, `relish apply <path> --dry-run` shows exactly what will change before anything is applied. No more "apply and hope."
3. **Correlation over enumeration.** Commands like `relish wtf` don't just list problems -- they correlate events, link crashloops to recent deploys, and suggest specific remediation.
4. **Scriptable by default.** Commands that report state support `-o json` (`--output json`) for machine consumption, and a command with nothing to report refuses it rather than printing text a script can't parse. Exit codes are meaningful (0 success, 1 error, 2 usage error, 3 warnings), and commands accept filter flags for CI integration.
5. **Single binary, single version.** Relish is compiled into the same binary as Bun (the node agent). There's no version skew between client and server. The binary self-identifies its version and the cluster API rejects incompatible clients with a clear upgrade message.

---

## 2. Dependencies

Relish is a pure client-side binary. It doesn't run any server processes, doesn't maintain local state beyond a configuration file, and doesn't require network access except to reach the cluster API. All data comes from the cluster.

### Cluster API (all remote operations)

Every Relish command that interacts with the cluster communicates through the Reliaburger cluster API, exposed on port 9117 (mTLS) on every node. The API follows the request routing described in the whitepaper:

- **Read-only requests** (status, apps, nodes, inspect, logs, top, resolve, routes, history, wtf) have no nearest-council-member routing. Some answer from the receiving node's own replica of council state, which can lag the leader; others are forwarded to the confirmed leader.
- **Write requests** (apply, deploy, rollback, secret encrypt, snapshot create, fault inject) are forwarded to the leader, which commits via Raft before responding.

Relish can target any node in the cluster. It doesn't need to know which node is the leader.

### Bun Agent (exec)

The `relish exec` command requires the Bun agent running on the target node. Bun handles:

- Container namespace entry for `exec` (entering the container's PID, mount, and network namespaces) and running the command there.
- Streaming the exec session's stdin/stdout/stderr over the API connection: a WebSocket on `GET /v1/ws/exec/{app}/{namespace}` (#710; protocol under "Interactive Commands" below).

The `exec --debug`, `exec --privileged` and `exec --node` variants (debug containers, firewall bypass, host-level execution) are **not yet implemented**.

### Onion (resolve, path)

The `relish resolve` and `relish path` commands inspect Onion's userspace and,
where attached, kernel state:

- `resolve` queries the userspace service map to show virtual IPs, real backends, health status, and node placement for a given service name.
- `path` walks the network path from a source workload to a destination, hop by hop. It runs a real DNS query and TCP connect inside the source workload, then reads the userspace service map and any attached eBPF backend and cgroup-firewall maps.

Relish first finds the node hosting the source instance. That Bun agent owns
the network locality and live map handles needed to make the observations.

### Mayo (metrics queries)

The TUI resource-usage displays query the Mayo time-series database for CPU, memory, GPU, disk, and network metrics. Mayo runs locally on each node. The CLI's `relish top` shows every workload on every node with its latest CPU and memory, gathered from the nodes running it. `relish inspect` lists an app's instances across the cluster with their node, state and restart counts, without metrics.

### Ketchup (log and history queries)

The `relish logs` and `relish history` commands query the Ketchup log store. Ketchup stores application logs on each node with configurable retention. `relish events` lists recent events; event *streaming* is available in the TUI and web dashboard.

### Wrapper (route queries)

The `relish routes` command queries the Wrapper ingress proxy for the current routing table. (The command is `routes`, with no hostname argument.)

### Sesame (security)

`relish init`, `relish join`, `relish join-token`, `relish token`, `relish secret` and `relish sign` drive the Sesame security subsystem (PKI, identities, tokens, secret encryption, image signing). `relish ca` re-seals the root CA backup `relish init` wrote (`relish ca backup`), checks a backup offline (`relish ca verify`) and rotates an intermediate (`relish ca rotate`). CA status and revocation are planned (#362). `relish identity rotate-signing-key` replaces the key that signs workload JWTs, keeping the old one verifying until its tokens expire (#709).

---

## 3. Architecture

### High-Level Component Diagram

```
+------------------------------------------------------------------+
|  Relish Binary                                                    |
|                                                                   |
|  +------------------+    +------------------+                     |
|  |   CLI Dispatch   |    |   TUI Framework  |                     |
|  |                  |    |                  |                     |
|  |  clap argument   |    |  ratatui render  |                     |
|  |  parsing, sub-   |    |  loop, crossterm |                     |
|  |  command routing  |    |  event handling  |                     |
|  +--------+---------+    +--------+---------+                     |
|           |                       |                               |
|           v                       v                               |
|  +--------------------------------------------+                  |
|  |          Command Executors                  |                  |
|  |                                             |                  |
|  |  StatusCmd, ApplyCmd, DeployCmd, LogsCmd,   |                  |
|  |  PathCmd, InspectCmd, WtfCmd, DiffCmd,      |                  |
|  |  ExecCmd, TopCmd, HistoryCmd, ...           |                  |
|  +---------------------+----------------------+                  |
|                         |                                         |
|           +-------------+-------------+                           |
|           v                           v                           |
|  +------------------+       +------------------+                  |
|  |   API Client     |       | Output Formatter |                  |
|  |                  |       |                  |                  |
|  |  reqwest HTTP/1.1|       |  human-readable  |                  |
|  |  mTLS, token     |       |  JSON, table,    |                  |
|  |  auth, WebSocket |       |  TOML             |                  |
|  |  streaming       |       |                  |                  |
|  +--------+---------+       +------------------+                  |
|           |                                                       |
+-----------|-------------------------------------------------------+
            |
            v
    +------------------+
    |  Cluster API     |
    |  (any node:9117) |
    +------------------+
```

### CLI Command Dispatch

Relish uses `clap` (derive API) for argument parsing. The top-level binary dispatches to one of three paths:

1. **No arguments:** Launch the TUI event loop.
2. **Subcommand provided:** Parse subcommand arguments, construct the appropriate command executor, run it, format output, and exit.
3. **`--help`, `--version`:** Print help text or version info and exit.

Each command executor is a standalone async function that:

- Validates arguments locally (e.g., `relish lint` validates TOML syntax without contacting the cluster).
- Calls the API client for remote data.
- Formats and prints output.
- Returns an exit code: 0 for success, 1 for errors, 2 for a usage error (clap's, or `--output` on a command without machine output), 3 for warnings-only in `wtf` and `path`. `exec` exits with the remote command's code.

### TUI Framework

The TUI is built on `ratatui` (terminal rendering) and `crossterm` (terminal event handling). It runs an async event loop with three input sources:

1. **Terminal events:** Keyboard input, terminal resize. Polled via `crossterm::event::EventStream`.
2. **API data:** Periodic polling of cluster state (apps, nodes, events, metrics). Each view has its own refresh interval.
3. **Streaming data:** WebSocket connections for live logs, events, and exec sessions. Managed by `tokio` tasks that push updates into a channel.

The TUI maintains a view stack. The top-level view shows the dashboard (apps, nodes, recent events, alerts). Pressing a navigation key pushes a new view onto the stack. Pressing `Esc` or `q` pops back to the previous view. Pressing `q` from the top-level view exits.

**Rendering pipeline:**
```
Input Event
    |
    v
State Update (TuiState mutation)
    |
    v
Layout Calculation (ratatui::Layout)
    |
    v
Widget Rendering (ratatui::Frame::render_widget)
    |
    v
Terminal Flush (crossterm::execute)
```

The render loop targets 10 FPS for smooth scrolling and navigation. Data refresh is decoupled from rendering -- API polls happen on independent timers (2s for `top`-style metrics, 5s for app/node lists, real-time for streaming logs/events).

### API Client

The API client is a thin wrapper around `reqwest` configured with:

- **HTTP or HTTPS** to the Bun agent. With `--ca-cert` (or `RELIABURGER_CA_CERT`) the client trusts the cluster root CA and uses HTTPS; otherwise it talks plaintext HTTP to the local agent. There is no client-certificate file on disk.
- **Token authentication** via a `Bearer <token>` header from `--token` or `RELIABURGER_TOKEN`.
- **Endpoint:** `--endpoint` / `RELIABURGER_ENDPOINT` first, then the laptop cluster's saved context, then `http://127.0.0.1:9117` (manual 13). There is no automatic multi-node endpoint discovery.
- **Plain HTTP for streams, a WebSocket for exec:** `relish logs -f` reads a streamed HTTP response. `relish exec` at a terminal opens a WebSocket (`GET /v1/ws/exec/{app}/{namespace}`), since a session sends as well as receives; `relish -o json exec` is a plain `POST /v1/exec/{app}/{namespace}`.
- **No automatic retries** on ordinary requests. A few calls retry a specific answer themselves (a fault clear retries a 504 within a budget, for example), and write calls that take an `Idempotency-Key` are safe for the caller to repeat.
- **Request timeout:** 300 s for a request that answers in one go, and for the wait until a streaming response starts. Once it streams (`relish logs -f`, the apply and rollback progress streams), a response ends after 60 s of silence, and the agent sends an SSE keep-alive comment every 15 s. A deploy's progress stream also stops after 30 minutes, with an error saying the deploy may still be running.

### Output Formatting

Every command supports three output modes via the `--output` flag:

| Mode | Flag | Description |
|------|------|-------------|
| Human | `--output human` (default) | Coloured, aligned terminal output with Unicode symbols |
| JSON | `--output json` | Machine-readable JSON, one object per line for streaming commands |
| YAML | `--output yaml` | YAML serialisation via `yaml_serde`, useful for config round-tripping |

Human-readable output uses ANSI colours (auto-detected, disabled when piped). Status indicators use Unicode: checkmarks, crosses, warning triangles, and bullets. Progress bars use `indicatif` for long-running operations (apply, upgrade, bench).

---

## 4. Data Structures

All data structures are Rust structs with `serde::Serialize` and `serde::Deserialize` for JSON serialisation. The TUI state structs also derive `Clone` for snapshot-based rendering.

### CLI Configuration

There is **no on-disk CLI config file** (no `~/.config/relish/config.toml`) and
**no OS keychain**. The CLI is configured entirely by global flags and
environment variables (see §6 Configuration). The only persisted state is what
`relish init` / `relish join` write — PKI, identity and config for the *agent*,
not for the CLI. The one real output-format type is:

```rust
/// Selected by the global `--output` flag (default `human`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum OutputFormat {
    Human,
    Json,
    Yaml,
}
```

Connection settings come from these flags, each with an environment fallback:

| Flag | Env fallback | Meaning |
|------|--------------|---------|
| `--endpoint <url>` | `RELIABURGER_ENDPOINT` | Bun API base URL (default `http[s]://127.0.0.1:9117`) |
| `--token <token>` | `RELIABURGER_TOKEN` | API bearer token |
| `--ca-cert <path>` | `RELIABURGER_CA_CERT` | Cluster root CA PEM; switches the local default to HTTPS |
| `-o`, `--output <fmt>` | — | `human`, `json` or `yaml` |

### TUI State

Original sketch; these types are not in the tree. The TUI's state is `TuiApp`, with the `View` enum and the fetched `ClusterData`, in `src/relish/tui/state.rs`.

<!-- sketch -->
```rust
/// Top-level TUI application state.
#[derive(Debug, Clone)]
pub struct TuiState {
    /// Current view stack. Last element is the active view.
    pub view_stack: Vec<ViewKind>,

    /// Cluster-wide summary data.
    pub cluster: ClusterSummary,

    /// Per-view state.
    pub apps_view: AppsViewState,
    pub nodes_view: NodesViewState,
    pub jobs_view: JobsViewState,
    pub events_view: EventsViewState,
    pub logs_view: LogsViewState,
    pub routes_view: RoutesViewState,
    pub search_view: SearchViewState,

    /// Active alerts.
    pub alerts: Vec<Alert>,

    /// Status bar message (errors, confirmations).
    pub status_message: Option<(String, StatusLevel)>,

    /// Whether data is currently being fetched.
    pub loading: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ViewKind {
    Dashboard,
    Apps,
    AppDetail(String),        // app name
    Nodes,
    NodeDetail(String),       // node name
    Jobs,
    JobDetail(String),        // job name
    Events,
    Logs(Option<String>),     // optional app name filter
    Routes,
    RouteDetail(String),      // hostname
    Search,
    Help,
}
```

### App View

Original sketch; these types are not in the tree. `relish apps` builds `AppRow` and `Instances` in `src/relish/apps_cmd.rs`, and the TUI reads apps from `ClusterData` in `src/relish/tui/state.rs`.

<!-- sketch -->
```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppView {
    pub name: String,
    pub namespace: String,
    pub image: String,
    pub replicas_ready: u32,
    pub replicas_desired: u32,
    pub status: AppStatus,
    pub cpu_percent: f64,
    pub memory_bytes: u64,
    pub memory_display: String,     // e.g., "412Mi"
    pub gpu_used: u32,
    pub gpu_total: u32,
    pub restarts_recent: u32,       // restarts in last 5 minutes
    pub uptime_seconds: u64,
    pub last_deploy: Option<DeployInfo>,
    pub instances: Vec<InstanceView>,
    pub placement: PlacementInfo,
    pub ingress: Vec<IngressEntry>,
    pub identity: IdentityInfo,
    pub env_vars: Vec<EnvVar>,
    pub alerts: Vec<Alert>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AppStatus {
    Healthy,
    Degraded,
    Crashloop,
    Deploying,
    Scaling,
    Stopped,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceView {
    pub name: String,           // e.g., "web-1"
    pub node: String,           // e.g., "node-01"
    pub port: u16,              // host port
    pub status: InstanceStatus,
    pub cpu_millicores: u32,
    pub memory_bytes: u64,
    pub uptime_seconds: u64,
}
```

### Node View

Original sketch; these types are not in the tree. `relish nodes` builds `NodeRow` in `src/relish/nodes_cmd.rs`.

<!-- sketch -->
```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeView {
    pub name: String,
    pub role: NodeRole,             // Council, Worker
    pub is_leader: bool,
    pub apps_count: u32,
    pub cpu_percent: f64,
    pub memory_percent: f64,
    pub disk_percent: f64,
    pub gpu_used: u32,
    pub gpu_total: u32,
    pub labels: HashMap<String, String>,
    pub running_apps: Vec<String>,
    pub disk_mounts: Vec<DiskMount>,
    pub ebpf_service_map_entries: u32,
    pub pickle_cache_bytes: u64,
    pub gossip_peers: Vec<String>,
    pub council_status: Option<CouncilMemberStatus>,
    pub uptime_seconds: u64,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskMount {
    pub path: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub filesystem: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum NodeRole {
    Council,
    Worker,
}
```

### Event Stream

Original sketch; these types are not in the tree. `relish events` filters with `EventsFilter` in `src/relish/events_cmd.rs`.

<!-- sketch -->
```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub timestamp: DateTime<Utc>,
    pub event_type: EventType,
    pub severity: Severity,
    pub app: Option<String>,
    pub node: Option<String>,
    pub instance: Option<String>,
    pub message: String,
    pub actor: Option<Actor>,       // who caused this event
    pub details: serde_json::Value, // event-type-specific payload
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum EventType {
    Deploy,
    Scale,
    Health,
    Alert,
    Restart,
    OomKill,
    NodeJoin,
    NodeLeave,
    LeaderElection,
    SecretDecrypt,
    DebugExec,
    ConfigChange,
    CertRotation,
    FaultInjection,
    Autoscale,
    Rollback,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Severity {
    Info,
    Warning,
    Critical,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Actor {
    pub identity: String,       // e.g., "alice@myorg", "ci@github"
    pub source: ActorSource,
    pub source_ip: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ActorSource {
    Cli,
    Api,
    GitOps { commit: String },
    Autoscaler,
    AutoRollback,
    System,
}
```

### Inspect Output

Original sketch; these types are not in the tree. `relish inspect` takes an app name and returns an `Inspection` of its instances, one `NodeReport` per node (`src/relish/inspect.rs`).

<!-- sketch -->
```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InspectOutput {
    pub resource_type: ResourceType,
    pub name: String,
    pub sections: Vec<InspectSection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ResourceType {
    App,
    Node,
    Job,
    Volume,
    Image,
    Route,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InspectSection {
    pub title: String,
    pub fields: Vec<(String, String)>,
    pub subsections: Vec<InspectSection>,
}
```

### Wtf Diagnosis

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WtfReport {
    pub cluster_name: String,
    pub node_count: u32,
    pub critical: Vec<WtfFinding>,
    pub warnings: Vec<WtfFinding>,
    pub ok: Vec<WtfOk>,
    pub summary: WtfSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WtfFinding {
    pub title: String,
    pub details: Vec<String>,
    pub suggestion: String,
    pub correlated_events: Vec<Event>,
    pub affected_resource: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WtfOk {
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WtfSummary {
    pub critical_count: u32,
    pub warning_count: u32,
    pub ok_count: u32,
}
```

### Trace Result

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceResult {
    pub source: String,
    pub destination: String,
    pub destination_port: u16,
    pub steps: Vec<TraceStep>,
    pub overall_result: TraceVerdict,
    pub latency_ms: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceStep {
    pub step_number: u32,
    pub name: String,               // e.g., "DNS resolution (eBPF)"
    pub details: Vec<String>,
    pub verdict: TraceVerdict,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TraceVerdict {
    Pass,
    Fail { reason: String },
}
```

### Cluster Summary

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterSummary {
    pub name: String,
    pub node_count: u32,
    pub app_count: u32,
    pub replica_count: u32,
    pub leader: String,
    pub cpu_percent: f64,
    pub memory_percent: f64,
    pub gpu_used: u32,
    pub gpu_total: u32,
    pub version: String,
    pub council_healthy: bool,
    pub council_members: u32,
}
```

---

## 5. Operations

### Full Command Tree

```
relish                              # Launch the TUI (no arguments)
relish tui                          # The same, explicitly
relish --version                    # Print version and exit
relish --help                       # Print help and exit

# Core operations
relish status                       # The whole cluster on one screen: a verdict, then one line per part
relish status --quick               # The same without wtf's checks (otherwise run with a 2 s budget)
relish status --check               # Exit 1 on DEGRADED, 2 on DOWN; no answer: 3, 4 or 5
relish apps                         # One row per app (state, ready, restarts, nodes, age), problems first
relish apps <app>                   # That app's instances (node, state, PID, restarts, age) and why any isn't running
relish apps --instances             # Every instance of every app
relish apps <app> --spec            # The spec the cluster runs, env values and secrets redacted (#2792)
relish apps --namespace <ns> --unhealthy --node <node>  # Narrow the list
relish apply <path>                 # Apply a TOML config file or directory
relish apply -f <path-or-https-url> # Same; also takes Kubernetes YAML (imported in memory)
relish apply <path> --dry-run       # Print the plan, contact no agent (always exits 0)
relish deploy <path>                # Health-gated rolling deploy from a config file
relish deploy <path> --dry-run      # Print the plan without deploying
relish rollback <app>               # Roll back an app one step, to its previous version
relish rollback <app> --namespace <ns>  # Roll back within a namespace
relish scale <app> --replicas <n>   # Set an app's replica count until its file is applied again
relish stop <app>                   # Stop all instances of an app
relish release <app> [--namespace <ns>]  # Hand an app a controller owns back to apply and GitOps (#1125)
relish inspect <app>                # Per-instance detail (bare app name, not app.X)

# Configuration tooling
relish compile <path>               # Merge + resolve configs into one TOML document
relish lint <path>                  # Validate a config file (warnings to stderr)
relish fmt <path>                   # Format a TOML file in place, keeping comments
relish fmt <path> --check           # Verify formatting without writing
relish diff <path-a> [<path-b>]     # Structural diff between two configs (b defaults to empty)

# Live debugging
relish logs <app>                   # Stream/print logs for an app
relish logs <app> --tail <n>        # Start with the last N lines
relish logs <app> --follow          # Follow new lines (-f)
relish logs <app> --since <time>    # 30s, 5m, 2h, 1d, or epoch seconds
relish logs <app> --grep <substr>   # Substring filter
relish logs <app> --json-field <k=v> # Structured JSON field match
relish logs <app> --namespace <ns>  # App namespace (default "default")
relish logs-export --dest <dest>    # Copy a node's Parquet logs here, or ship them to s3:// or gs://
relish logs-search <dir> <sql>      # SQL over an exported Parquet archive
relish path <src> --to <dst>       # DNS / service-map / firewall / TCP evidence probe
relish inspect <app>                # Per-instance detail for an app
relish resolve <name>               # Resolve a service to its VIP and backends
relish resolve <name> --namespace <ns>  # Pick one when the name exists in several
relish events [--app <app>] [--severity <level>] [--limit <n>]  # Recent events, cluster-wide
relish routes                       # Show the ingress routing table
relish top                          # Every workload on every node, with its latest CPU and memory
relish wtf                          # Correlated cluster health diagnosis
relish wtf --app <app>              # Scope to one app
relish wtf --watch                  # Re-run every 30s until Ctrl-C
relish wtf --watch --interval 5     # Re-run every 5s instead

# Forensics
relish history <app>                # Deploy history for an app
relish history <app> --namespace <ns>  # Scope to a namespace

# Interactive debugging
relish exec <app> <cmd...>          # Run a command once inside a running instance; exits with its code
relish exec <app> --namespace <ns> <cmd...>  # Scope to a namespace

# Cluster lifecycle
relish init [dir] --cluster-name <name> --node-id <id> --root-backup <file> [--passphrase-file <path> | --recipient <age1...>] # Generate config + PKI; the root key goes only into the backup
relish init [dir] --development-plaintext              # Local-only plaintext transports (explicit opt-in; no cluster registry)
relish nodes                        # Gossip state, council seat, version, usage and allocation, problems first
relish nodes --unhealthy            # Only nodes not alive, cordoned, under disk pressure or not answering
relish council [status]             # Every node's council view: role, epoch, term, log, quorum
relish council recover --data-dir <dir> [--from <url> [--backup <name>]] [--master-key <path>] [--api-port <port>] [--force]
relish council backups --from <url>                # List sealed backups, newest first by epoch, term and index
relish council re-enrol --data-dir <dir> [--force]  # Drop a fenced voter's Raft state to rejoin
relish join --token <token> --node-id <id> --ca-fingerprint sha256:... <api-addr>  # Enrol a node identity
relish join --token <t> --node-id <id> <addr> --ca-fingerprint sha256:... [--identity-dir <dir>]

# Secrets
relish secret pubkey [dir]          # Print the cluster age public key (API, or offline from dir)
relish secret encrypt --pubkey <key> <value> # Encrypt a value for ENC[AGE:...] fields
relish secret rotate                # Start secret-key rotation
relish secret rotate --finalize     # Finalise rotation (drop the old read-only keypair)
relish secret pubkey --namespace <ns>               # A namespace's own key (secret_key = true)
relish secret rotate [--finalize] --namespace <ns>  # Rotate one namespace's key (unscoped Admin)

# Root CA backup (offline) and intermediate rotation
relish ca backup --from <backup> --out <file> [--passphrase-file <path> | --identity <file>] [--recipient <age1...> | --new-passphrase-file <path>]
relish ca verify <file> --fingerprint sha256:... [--passphrase-file <path> | --identity <path>]
relish ca rotate --role <node|workload|ingress> --root-backup <file> [--passphrase-file <path> | --identity <path>]
relish ca rotate --role <node|workload|ingress> --finalize   # Retire the old CA once nothing depends on it

# Tokens
relish token create --name <name>   # Create an API token (default role: read-only)
relish token create --name <name> --role <admin|deployer|read-only>
relish token create --name <name> --ttl-days <days>  # Default: 90 days (admins: none)
relish token create --name <name> --no-expiry
relish token create --name <name> --inherit-permissions # Accept an existing [permission.<name>]
relish token create --name <name> --apps <list>       # Scope to specific apps
relish token create --name <name> --namespaces <list> # Scope to namespaces
relish token list                   # List all API tokens (warns about expiry within 14 days)
relish token rotate <name> [--grace-hours 24]          # New secret; old one works for the grace
relish token revoke <name>          # Revoke a token by name
relish join-token create --node-id <id> [--ttl 15m]   # One single-use node-enrolment token

# Managed volumes (#2121)
relish volumes [-n <ns>] [--orphaned]
relish volumes delete <app> <mount-path> [-n <ns>] [--node <node>] [--yes]  # Asks first; --yes with -o json or no terminal

# Volume snapshots (Btrfs-backed)
relish snapshot create <app> [--volume <path>] [--name <name>] [-n <ns>]
relish snapshot list <app> [-n <ns>]
relish snapshot restore <app> <name> [--volume <path>] [-n <ns>]
relish snapshot delete <app> <name> [--volume <path>] [-n <ns>]

# Image registry (Pickle)
relish images                       # List images in the local registry
relish build <path>                 # Build [build.*] images and push to Pickle
relish sign <image> --key <path>    # Sign an image's digest with your key
relish sign keygen --out <path>     # Generate a signing key, print its public key

# Jobs / batch
relish batch <path>                 # Submit [job.*] sections as a batch
relish batch <path> --idempotency-key <key> # Retry an uncertain submission
relish batch submit <manifest> [--dry-run] # Mixed-profile manifest; unknown keys refused
relish batch submit <manifest> --idempotency-key <key>
relish run --batch <name> --image <image> [--count N] -- <command>
relish run --batch <name> ... --idempotency-key <key>
relish batch-status <id> [--wait] [--timeout <secs>] # --timeout bounds only the wait
relish batch replay <id> --node <node> --grant-digest <digest> --acknowledge-side-effects
relish batch watch <id>             # Rates, profile summaries, duration buckets
relish batch results <id> [--index N] # Accepted task outcomes, one page at a time
relish batch logs <id> --index N    # A task's retained output (head and tail)
relish batch cancel <id>            # Cancel and retire active attempts
relish jobs [--definitions]
# Submitting commands print the key they send on stderr before sending, so a
# timed-out submission can be retried without admitting the work twice.

# Upgrades
relish upgrade check                # Check for available updates
relish upgrade start <version>      # Start rolling cluster upgrade
relish upgrade start --binary <path> # Upgrade from local binary (air-gapped)
relish upgrade start <version> --parallel <n> # Parallel worker upgrades
relish upgrade start --binary <path> --allow-downgrade # Allow an older target
relish upgrade start --binary <path> --registry <host:port> # Push/fetch registry override
relish upgrade plan <version>       # Preview upgrade order and duration
relish upgrade plan <version> --cluster-size <n> # Estimate for large clusters
relish upgrade status               # Show upgrade progress
relish upgrade rollback             # Roll back to previous version
relish upgrade rollback <version>   # Roll back to specific version
relish upgrade resume               # Resume a paused upgrade
relish upgrade abort                # End a paused upgrade that moved no node

# Fault injection (Smoker)
relish fault delay <app> <duration> --acknowledge       # Reserved; rejected until TC ships
relish fault drop <app> <percent> --acknowledge         # Fail percentage of connections
relish fault partition <app> --from <app> --acknowledge # Block traffic between apps
relish fault dns <app> nxdomain --acknowledge           # DNS resolution failure
relish fault bandwidth <app> <rate> --acknowledge       # Reserved; rejected until TC ships
relish fault cpu <app> <percent> --acknowledge          # Cap CPU allocation
relish fault memory <app> <percent> --acknowledge       # Push memory toward memory.high
relish fault disk-io <app> <rate> --acknowledge         # Throttle disk I/O
relish fault kill <instance> --acknowledge              # Kill specific instance
relish fault kill <app> --count <n> --acknowledge       # Kill N random instances
relish fault pause <app> --acknowledge                  # SIGSTOP all instances
relish fault pause <app> --instance <id> --acknowledge  # SIGSTOP one instance
relish fault resume <app> --acknowledge     # SIGCONT (unfreeze)
relish fault node-drain <node> --acknowledge # Withdraw from scheduling, keep transports
relish fault node-kill <node> --acknowledge  # Quiesce gossip, Raft and reporting
relish fault node-kill <node> --duration <d> --acknowledge # Auto-recover after duration
relish fault node-pressure <node> --cpu 80% --memory 90% --acknowledge
relish fault run <file> --acknowledge       # Run scripted chaos scenario
relish fault run <file> --dry-run           # Preview scenario timing
relish fault run <file> --speed <multiplier> --acknowledge # Run at adjusted speed
relish fault list                           # Show all active faults
relish fault clear                          # Remove all workload faults
relish fault clear <app>                    # Remove faults targeting app
relish fault clear <id> --node <node>       # Reverse a node fault

# Testing
relish test                                 # Run full integration test suite
relish test --filter <groups>               # Run specific test groups
relish test --parallel <n>                  # Set concurrency level
relish test --chaos                         # Run chaos suite (interactive confirmation)
relish test --chaos --yes                   # Non-interactive consent for CI
relish test --profile <profile>             # development/full-runc/full-apple/process-grill/move
relish test --timeout <duration>            # Set test timeout
relish test --output json                   # Machine-readable results
relish test --namespace <rbtest-name>        # Prefix each case's reserved namespace

# Benchmarks
relish bench                                # Run full performance benchmark
relish bench --quick                        # Abbreviated suite for CI (~2 min)
relish bench --compare <file>               # Compare against baseline
relish bench --quick --compare <file>       # Quick bench with regression check
relish bench --output json                  # Machine-readable results
relish bench --disruptive --yes              # Include real leader failure
relish bench --capacity --yes                # Saturate with leased minimal apps

# Kubernetes migration (requires the `kubernetes` build feature)
relish import -f <file>                     # Convert K8s YAML to Reliaburger TOML (stdout)
relish import -f <file> -f <file>           # Convert several files (repeatable)
relish import -f <file> --strict            # Exit non-zero if any warnings
relish export -f <file> [--strict]          # Convert Reliaburger TOML to Kubernetes YAML

# Dev cluster (Lima VMs)
relish dev create [--nodes N] [--cpus N] [--memory <size>] [--runtime runc|process] [name]
relish dev status | start | stop | destroy [name]
relish dev shell <node>
relish dev test [filter] [--recreate]       # Run Linux-gated tests in a VM
relish dev disk                             # Disk usage in the test VM
relish dev clean                            # Clean build artefacts in the test VM
relish dev keygen --out <dir>               # Generate a release signing keypair
relish dev sign-binary --key <key> <binary> # Sign a binary (.sig envelope)
relish dev countersign-binary --external-key <key> <binary>  # Add the operator signature

# Manual, source, setup
relish manual                               # Read the built-in manual (TUI)
relish manual --web [--port <p>]            # Serve the manual as one HTML page
relish manual examples [--dir <dir>]        # Write the embedded example configs
relish source [query]                       # Fuzzy-search the embedded source tree
relish setup [--yes] [--dir <dir>] [--binary-dir <dir>]  # Guided install + starter config

# Global flags (available on all commands)
  --endpoint <url>          # Override Bun API URL / RELIABURGER_ENDPOINT
  --output <format>         # Output format: human, json, yaml
  --token <token>           # API token / RELIABURGER_TOKEN
  --ca-cert <path>          # Cluster root CA / RELIABURGER_CA_CERT
```

### Planned commands (not yet implemented)

The following appear in earlier drafts of this document but are not in the
shipped CLI. **Status: planned — not yet implemented.**

- `relish plan <path>` — use `relish apply <path> --dry-run`.
- `relish events --follow` — event streaming exists only as a TUI/dashboard view.
- `relish route <hostname>` — only `relish routes` (no argument) exists.
- `relish firewall <app>` / `relish firewall test` — no firewall-inspection command; use `relish path`.
- `relish identity <app>` — no workload-identity command.
- `relish ca status | revoke` *(planned, #362)*: `relish ca` has `backup`, `verify` and `rotate` only.
- `relish pickle gc` — no registry garbage-collection command.
- `relish volume snapshot | snapshots | restore` — the real surface is `relish snapshot create | list | restore | delete`.
- `relish completions <shell>` — no shell-completion generator (no `clap_complete`).
- `relish login` — no login/keychain flow; authenticate with `--token` / `RELIABURGER_TOKEN`.
- `relish exec --debug | --privileged | --node` — `exec` runs a command in the app container only.
- `relish rollback --to <version>` — rollback goes one step; no version target.
- `relish deploy --continue` — no continue flag.
- `relish import -f -` / `--from-cluster` / `--kubeconfig` / `--output-dir`, and `relish export --format` — the importer reads named files only; export has no `--format`.
- `relish resolve --all` — no all-services flag.
- `relish inspect app.<name>` / `node.<name>` — inspect takes a bare app name, not dotted notation.

The delay and bandwidth subcommands deliberately remain parseable so the CLI
contract does not need another migration when the TC data path lands. Today the
server rejects both: the loaded cgroup connect hook can refuse a connection but
cannot sleep or pace packets. Service partition is different. Bun resolves the
named source app to its live cgroup ids, writes exact source/VIP/port keys into
the connect map, and refuses the request when eBPF is unavailable. Clients can't
name a cgroup id at all. There's no `memory oom` form because a kill can't be
reversed; use a Kill fault when the experiment needs to exercise restart after
abrupt termination.

### Detailed Command Behaviour

#### Core Commands

**`relish status`**

Answers "is the cluster all right?" on one screen, the same size on any
cluster. It reads `GET /v1/cluster/summary` from the node it's connected to,
which already holds the counts (gossip, the council, the scheduler's
allocation, each node's published usage, apps, jobs, logs, faults, alerts,
certificates). Alongside, it runs `relish wtf`'s checks with a 2 s budget;
past that the `wtf` line reads `not checked in time (2 s budget)`, and
`--quick` skips them.

```
$ relish status

nodes      2 alive, 1 suspect, 0 dead                                relish nodes --unhealthy
council    leader node-1 (term 41), 3/3 voters, quorum ok, 0 lagging
gossip     3 members, last change 4 m ago, 18,442 updates received
versions   bun 0.2.8 on 3 nodes
capacity   cpu 61% allocated (14 of 24 cores), memory 54%
usage      cpu 34% (busiest node-2 81%), memory 47%, disk 38%; newest sample 6 s old
apps       4: 2 running, 1 degraded, 1 down (1 unschedulable)        relish apps --unhealthy
instances  9 of 9 running
jobs       12 running (40 tasks), 340 tasks queued,                  relish jobs
           3 failed and 9 succeeded in the last hour
logs       newest line 2 s old, slowest node 9 s (node-3)
faults     1 active: latency on api (default), 6 m left              relish fault list
alerts     1 firing: disk_high on node-3                             relish wtf
certs      soonest expiry 61 days (node-2)
wtf        1 critical, 1 warning: app web is down                    relish wtf
```

The verdict is `HEALTHY`, `DEGRADED`, or `DOWN` when the council has lost its
quorum or its leader. A line that needs attention ends in the command that
shows the detail, and it's coloured only on a terminal. The commands start
in one column, at most 56 characters in; longer text wraps between clauses
onto the next row, so the screen fits 100 columns. The apps line's counts
add up to its total, with unschedulable apps (already down or degraded) as
an aside in parentheses. A `gitops` line
appears only when GitOps is configured. A section a node didn't answer for
ends in `; partial (2 of 3 nodes)`, one that couldn't be read says
`unknown: <reason>`, and a scoped token's hidden sections say
`not visible to a scoped token`.

It exits 0 whenever it got an answer. `--check` exits 1 on `DEGRADED` and 2
on `DOWN`. With no answer, with `--check` or without it and in every output
format, it exits with the agent envelope's code: 3 when it couldn't reach or
authenticate to the cluster (refused connection, DNS, TLS, timeout, 401), 4
when it was refused (403), 5 for anything else (a 500, an answer it couldn't
parse). Human output says why on stderr; `-o json` and `-o yaml` print a
failed envelope (#2013). `-o json` prints the agent envelope (`relish.agent/v2`, command
`status`): `data.verdict`, `data.problems`, `data.lines`, `data.wtf` and
`data.summary` (the summary endpoint's answer), with `next` steps.

Status used to print one row per instance, which grew with the cluster and
buried the one line that mattered. Instance rows moved to `relish apps NAME`
and `relish apps --instances`; the registry's lost-image and needs-mTLS
warnings moved to `relish wtf`, which status's `wtf` line counts.

**`relish apps [<app>]`**

One row per app, problems first: `NAMESPACE APP STATE READY RESTARTS NODES
AGE`. The state is `down`, `degraded`, `unknown` (a node didn't answer),
`running` or `stopped`; `apps` runs no `wtf` checks, so it never says
`troubled`, which `relish agent context` uses. Under the table, one line per listed app that
isn't fully running says why: blocked by its namespace quota, `RolloutFailed`
on a node, waiting for the node that holds its volume and why, unschedulable, or an
instance the runtime refused to launch.

What an app waits for comes from the leader as `volume_home_problem` (#3485,
[the scheduler design](scheduler-meat.md)), and every reader says it with
`HomeProblem::describe`, so `relish apps`, `relish inspect`, `relish apply
--wait`, `relish agent explain` and the dashboard use the same words, also for
a reason a later release adds. Its `unknown` gets a line of its own only for an
app short of replicas, and nothing takes it for "nothing is wrong": `relish
apply --wait` counts an autoscaled app's placed replicas as all it wants only
when the leader says `none`. `relish apps NAME` warns on stderr when it can't
read the leader's answer, rather than list an app with no reason.

```
$ relish apps
NAMESPACE      APP                  STATE      READY   RESTARTS NODES                    AGE
prod           db                   down       0/1     0        -                        -
prod           api                  degraded   1/2     1        node-1,node-2            2h
prod           web                  running    3/3     3        node-1,node-2,node-3     3h
prod           batch                stopped    0/0     0        -                        -
```

`--namespace`, `--unhealthy` (not running and ready) and `--node` narrow the
list. `relish apps NAME` lists that app's instances instead (`NODE INSTANCE
APP NAMESPACE STATE PID RESTARTS AGE`, then the same reasons in full), and
`--instances` lists every instance of every app that way. A node that didn't
answer is a warning on stderr. `-o json` prints the rows, or with `NAME` or
`--instances` the instance records.

`relish apps NAME --spec` prints the app's spec instead (#2792), from `GET
/v1/apps/{app}/{namespace}/spec` (#1322), which any token may read: the spec
the cluster runs, as the TOML `relish apply` reads, and the declared one when
it differs, under a comment that counts the values left out. Every env value
except a provider reference, every inline config file and every secret the
redaction rules find in a command line reads `[redacted]`; the leader redacts
before it answers. `-o json` prints the API's answer, whose `redacted` lists
each path. `relish agent spec NAME` is the same read in the agent envelope.
It exists because a read-only agent asked about an app's configuration had no
command for it, and reached for `relish exec APP -- env`, which a read-only
token can't run.

**`relish nodes`**

One row per node: `NODE ADDRESS STATE COUNCIL LEADER VERSION CPU MEM DISK
ALLOCATED`, problems first. `STATE` is the gossip state, with `cordoned` or
`disk` (disk pressure, 85% or more) added, as in `alive,cordoned`.
`ALLOCATED` is what the scheduler has placed there (`cpu 75% mem 25%`). Under
the table, a line names each cordoned node, every reason it's cordoned for
(an operator, the bun upgrade, the OS rollout or a node-drain fault), who set
each and when, and the commands that say more, and a
line names each node that didn't answer and why. `--unhealthy` keeps nodes
that aren't alive, are cordoned, are under disk pressure or didn't answer.
`-o json` adds `version`, `cpu_percent`, `memory_percent`, `disk_percent`,
`allocated`, `cordoned`, `cordoned_by` (a list of `reason`, `set_by` and `set_at_unix_ms`,
empty when it isn't cordoned), `disk_pressure` and `unanswered` to each
node's record. `relish status` counts cordons on its `nodes` line by reason
(`1 cordoned by the OS rollout`), a node held for two reasons counted under
both, and its JSON carries `cordoned_by_operator`, `cordoned_by_upgrade`,
`cordoned_by_os_rollout` and `cordoned_by_fault` beside the `cordoned`
total. All of it reads the council's one cordon record (#2106).

**`relish cordon <node>`, `relish drain <node>`, `relish drain status <node>`, `relish uncordon <node>`**

The maintenance verbs (#656), all through the leader and all needing an
unscoped admin. Each takes the node's name as `relish nodes` lists it; a
name no live node has is refused with the live nodes' names (the `node-N`
that `relish local` accepts is its own shorthand for its VMs, not a cluster
name). `cordon` writes the operator's cordon. `drain` cordons the
node and moves what can move, surging each replica's replacement before it
stops the old one; `--timeout` (default `30m`) sets when its status turns
`timed_out`, `--force` stops what can't move and leaves its data, and also
stops a replica listed as waiting because no other node can take it, whose
app then runs short until `uncordon` (#3227); `--no-wait` returns at once. Otherwise it prints a progress line whenever the
status changes and stops when the node is drained (exit 0), times out, or has
only blocked work left, or on a forced drain only waiting replicas (all exit
1, the node still cordoned). `--force` stops the replicas that wait when it
runs, and the scheduler lists one as waiting a pass or two after the drain
starts, so a first forced drain leaves it and the next step says to run
`--force` again. `drain status`
lists the replicas moving, waiting for a node, blocked (with why), stopped
by `--force`, the apps those stops leave short, the
daemon copies that stay, the job runs still holding chunks there, and each
run whose requeued chunks the node is still stopping, by run id and job
name. The progress line names those runs too.
`uncordon` ends the drain and clears the operator's cordon, and says which
other reason still holds the node, if one does.

**`relish apply <path>`**

Reads a TOML config file or directory, resolves it (the same merge logic as
`compile`), and sends it to the local Bun agent. There is no interactive
confirmation prompt and no `--yes` flag. Exits 0 on success, 1 on failure.

With `--dry-run`, it prints the apply plan and contacts no agent — always
exiting 0, even when no agent is running. The plan uses `ApplyPlan`'s display
(see `relish deploy` below for the format).

The manifest can be given positionally or with `-f`/`--file` (the kubectl
spelling), as a local path or an `https://` URL. Plain `http://` is refused.
Downloads are limited to 1 MiB and 30 seconds, and redirects must stay on
HTTPS. A document with top-level `apiVersion:` and `kind:` lines is Kubernetes
YAML: `relish apply` runs the `relish import` conversion in memory, prints the
migration report to stderr, validates the result and applies it. Anything else
is parsed as Reliaburger TOML.

**`relish deploy <path>`**

Reads a TOML config file, validates it, and triggers a health-gated rolling
deploy through the local Bun agent. It takes a **config path**, not an
`<app> <image>` pair. With `--dry-run` it prints the plan and deploys nothing.
When the agent is unreachable it prints the plan to stdout, warns on stderr,
and exits 1.

The plan is `ApplyPlan`'s display (unchanged resources are hidden):

```
Relish apply plan:

  + app.web
      image     myapp:v1
      replicas  1
      port      8080
      health    /healthz
Plan: 1 to create, 0 to update, 0 to destroy.
```

**`relish scale <app> --replicas <n>`**

Sets the count in the app's spec in the council, through the same path as
`relish apply` (#2176). It isn't an override: the next apply of the app's file
puts back the file's count, and `relish apply --dry-run` shows the difference
until then. `--current-replicas <n>` refuses the scale when the spec's count
has moved since you looked; `--force` scales an app GitOps manages;
`--break-lease` breaks an agent's lease on it. Zero (`relish stop`), an
autoscaled app and a daemon set are refused. The terminal UI's Instances tab
does the same with `+` and `-`, after a `[y/N]` question. The design, and the
alternatives we didn't take, are in [deployments](deployments.md) section 5.13.

**`relish rollback <app>`**

Reverts an app to its previous successful deploy through the agent. It rolls
back exactly one step; there is no `--to <version>` target. `--namespace`
scopes the app lookup.

#### Configuration Commands

**`relish compile <path>`**

Resolves a TOML configuration directory into its final, fully-merged form. Applies `_defaults.toml`, merges multi-file configurations, expands all inherited values, and outputs a single merged TOML document representing exactly what would be sent to the cluster. A one-line summary (files merged, app and job counts) is printed to stderr.

This is a purely local operation; it doesn't contact the cluster. It parses and merges files using the same resolution logic that the cluster API uses when receiving a configuration.

**`relish lint <path>`**

Validates configuration files for common errors:

- Duplicate app names across files
- Invalid TOML syntax
- Unknown fields (with "did you mean" suggestions)
- Secret references missing `ENC[...]` wrappers
- Port conflicts
- Missing required fields
- Resource values that parse incorrectly (e.g., CPU range where upper bound exceeds node capacity)
- Glob patterns in `allowed_binaries` without `allow_globs = true`
- `default_egress = "allow"` warnings

Returns exit code 0 when the config parses and validates — any warnings (such as a `run_before` target that doesn't exist) go to stderr — and 1 when parsing or validation fails. There is no separate exit code 2. Suitable for CI pipelines and pre-commit hooks.

**`relish fmt <path>`**

Formats one TOML file in place with `toml_edit`, so every comment survives
(D35): a full-line comment moves with the key or section below it, and a
trailing comment stays on its line. Sections go in canonical order
(namespace, permission, app, job, build, then the rest alphabetically), keys
are sorted within each section, `=` gets one space either side, indentation
goes and each section header gets one blank line above it. Values keep their
own spelling. Idempotent -- running it twice produces identical output. The
output must re-parse to the same values or the file is left alone. Use
`--check` to verify formatting without modifying (exits 1 if the file would
change).

#### Change Planning Commands

`relish plan <path>` *(planned)* — **Status: planned — not yet implemented.**

There is no `plan` subcommand. Use `relish apply <path> --dry-run` (or
`relish deploy <path> --dry-run`), which prints an `ApplyPlan`: `+` for creates,
`~` for updates, `-` for destroys; unchanged resources are hidden. The
scheduling-preview and capacity-validation described in earlier drafts are not
built — the plan diffs desired config against known state by resource and image
only.

**The original plan and diff types.** Original sketch; these types are not in the tree. `relish apply --dry-run` prints an `ApplyPlan` of `PlanEntry` rows (`src/relish/plan.rs`), and `relish diff` builds a `ConfigDiff` (`src/relish/diff.rs`).

<!-- sketch -->
```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanResult {
    pub changes: Vec<PlanChange>,
    pub summary: PlanSummary,
    pub validation_errors: Vec<ValidationError>,
    pub scheduling_preview: Vec<SchedulingDecision>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanChange {
    pub resource: String,           // e.g., "app.web", "job.cleanup"
    pub action: PlanAction,
    pub fields: Vec<FieldChange>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PlanAction {
    Create,
    Update,
    Destroy,
    NoChange,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldChange {
    pub path: String,               // e.g., "image", "replicas", "env.FEATURE_FLAG"
    pub old_value: Option<String>,
    pub new_value: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanSummary {
    pub to_create: u32,
    pub to_update: u32,
    /// Running on the cluster but absent from this config. Informational:
    /// apply is additive and never removes; `relish stop` does.
    pub not_in_config: u32,
    pub unchanged: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchedulingDecision {
    pub instance: String,           // e.g., "web-4"
    pub target_node: String,        // e.g., "node-02"
    pub constraints_satisfied: Vec<ConstraintCheck>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConstraintCheck {
    pub constraint: String,         // e.g., "storage=ssd"
    pub satisfied: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffResult {
    pub drifted: Vec<DriftEntry>,
    pub in_sync: Vec<String>,
    pub summary: DiffSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriftEntry {
    pub resource: String,
    pub fields: Vec<DriftField>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriftField {
    pub path: String,
    pub config_value: String,
    pub cluster_value: String,
    pub cause: Option<String>,      // e.g., "autoscaler adjusted", "manual override"
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffSummary {
    pub drifted_count: u32,
    pub in_sync_count: u32,
}
```

**`relish diff <path-a> [<path-b>]`**

Structural diff between two config files. It does **not** detect cluster drift:
both sides are local TOML. `path-a` is the old config and `path-b` the new one;
omit `path-b` to diff against an empty config (showing everything `path-a`
would add). Purely local — it never contacts the cluster.

#### Debugging Commands

**`relish logs <app>`**

Prints (or streams, with `--follow`) the captured stdout/stderr for an app from
Ketchup on the local node. Flags:

- `--tail <n>`: start with the last N lines.
- `--follow` / `-f`: stream new lines as they appear (off by default).
- `--since <time>`: relative (`30s`, `5m`, `2h`, `1d`) or epoch seconds.
- `--grep <substr>`: substring filter (applied server-side where supported, and client-side).
- `--json-field <key=value>`: keep only JSON log lines where the field equals the value (client-side).
- `--namespace <ns>`: the app's namespace (default `default`).

There is no `--instance` flag and no `--no-follow` (following is opt-in).

**`relish events [--app APP] [--severity LEVEL] [--limit N]`**

Lists the newest events across the cluster, oldest first (D36): the node relish
talks to merges its own in-memory events with every live member's, through
`GET /v1/events`, and names any member that didn't answer on stderr. Each
event names the node it's about (`node`) and the node that recorded it
(`recorder`); events in one second sort by recorder, then sequence, so one
node's keep their order (#3170). `--app`
and `--severity` (at least `info`, `warning` or `critical`) filter on each
node, and `--limit` (default 100) counts matching events. `-o json` prints the
API's answer. It needs an unscoped token. There's no `--follow`; the TUI's
events view streams. The `--node` / `--type` / `--since` / `--until` filters
are **planned — not yet implemented**; `relish audit` is the durable,
time-filtered record.

**`relish path <app> --to <app|host> [--count N]`**

End-to-end connectivity diagnosis. Relish finds a node with a running source
instance, by the rule `relish exec` and `relish port-forward` share (the node
it's connected to when that node runs one, and otherwise the lowest-named node
that does; `relish::node_choice`, #2682), and calls `POST /v1/path` on that
node. Bun runs only fixed probe scripts; request
values become positional arguments and never shell syntax. The source image
must provide a POSIX `sh`, `nslookup` and `nc` for every observation to run.
The response (schema version 2) contains five steps:

1. **DNS query:** Runs `nslookup` inside the source workload. For an internal service it queries `<app>.<namespace>.internal` and checks that the answer contains the live VIP. The details keep only the answer and resolver (or the lines explaining a failure).
2. **Service and eBPF state:** Reads the userspace service map, lists the backends and names the one the VIP sends connects to (or says it round-robins over several). On Linux with Onion attached, it also reads the live `backend_map`, lists the kernel's backends and requires a healthy one. Otherwise the userspace result is explicitly `inferred`.
3. **Firewall state:** On Linux with the firewall hooks attached, resolves the source PID to its cgroup and evaluates the live namespace and firewall maps using the same rule as the connect hook. Without those maps the result is `Unknown`, never an invented pass.
4. **Active faults:** The `relish fault` experiments on this node that act on this source's calls to this destination (destination-wide, or `--from` this source), with id, parameters and time left, plus live evidence where readable: the `fault_connect_map` entries for (VIP, port, source cgroup) and (VIP, port, 0), and the netem delay on the source's `eth0`. Partition, NXDOMAIN and 100% drop fail; delay and partial drop are `Degraded`.
5. **TCP probe:** Runs `nc -z` inside the source workload against the service VIP and port, `--count` times (1-10), and times each connect inside the container (`date +%s%N`, falling back to `/proc/uptime` at 10 ms when `date` lacks nanoseconds). All succeeding passes, some is `Degraded`, none fails. `latency_ms` is the median successful connect.

Every step labels its evidence `observed`, `inferred` or `unavailable` and its
verdict `Pass`, `Fail`, `Degraded` or `Unknown`. `Fail` wins the overall
result, then `Degraded`, then `Unknown`; incomplete evidence cannot become
green. Exit statuses are 0 for Pass, 1 for Fail and 2 for Degraded or Unknown.
Workload probes run on a spawned, bounded task so an eight-second probe timeout
(longer for a counted TCP probe, and the API waits up to 45 seconds) can't
stall Bun's command loop. Bun permits at most eight concurrent path probes
per node and returns HTTP 429 for the ninth instead of accumulating an unbounded
queue of workload processes. Agent shutdown cancels in-flight probes and
releases their permits immediately.

External destinations require `--port`, an Admin credential, the server-owned
`probe_external_destination` permission and an exact `host:port` entry in
`[testing].external_probe_allowlist`. Unknown and production clusters also
need `allow_protected_mutation = true`. The external TCP result is observed,
but when egress enforcement is active the current kernel maps contain resolved
addresses rather than hostname attribution, so that firewall step remains
`Unknown`.

**`relish inspect <app>`**

Takes a **bare app name** (not dotted `app.X` / `node.X` notation). It lists
each running instance of that app on the local node with: instance id, app,
namespace, state, restart count, and — when present — PID and host port. Node,
job, volume and image inspection are not implemented as `inspect` targets, and
it does not show metrics, ingress, identity or deploy history.

**`relish resolve <name>`**

Queries the service map for one service name. Shows the namespace, the
virtual IP, real backends (host:port), health status, and which node each
instance runs on. `--namespace` picks the service when the name exists in more
than one namespace; without it, an ambiguous name is refused with the
namespaces it exists in, rather than answered from whichever came first. `-o
json` prints the API's answer. There is no `--all` flag.

```
$ relish resolve redis
Service:   redis
Namespace: default
VIP:       127.128.0.3
Port:      6379
Backends:  1/1 healthy

  INSTANCE             NODE               PORT     HEALTH
  default__redis-0     10.0.1.5           30891    healthy
```

`relish firewall <app>` *(planned)* / `relish firewall test` *(planned)* — **Status: planned — not yet implemented.**

There is no firewall-inspection command. To observe firewall evidence for a
specific source→destination path, use `relish path <src> --to <dst>`, whose
firewall step reads the live cgroup namespace and firewall maps on Linux.

**`relish top`**

Prints a one-shot table of the local node's workloads — app, namespace, state,
PID, restarts. Despite the name, it does **not** show live CPU or memory, has no
bar charts, no auto-refresh, and no `--node` / `--sort` / `--gpu` flags. It
contacts the local agent, prints once, and exits.

**`relish wtf`**

Automated diagnosis. Checks the entire cluster and produces a categorised report:

- **CRITICAL:** Crashlooping apps, unresponsive nodes, quorum loss, broken Raft.
- **WARNING:** High disk usage, expiring TLS certificates, CPU throttling, active faults.
- **UNKNOWN:** A required source was unavailable, stale, or cannot expose the
  necessary fact in the current API.
- **OK:** Healthy nodes, healthy quorum, normal eBPF maps, image redundancy met, certificates valid, gossip convergence.

An OK row always rests on an available, timestamped observation. The command
doesn't turn a missing source into success. For example, it diagnoses a
crashloop from restart events inside a 15-minute window rather than a lifetime
restart counter, and reports CPU throttling only from a cgroup throttled-time
delta rather than ordinary CPU usage. JSON and YAML use a versioned report
contract with separate `critical`, `warnings`, `unknown`, and `ok` lists.

The key differentiator: `wtf` doesn't just enumerate problems. It correlates them with recent events, identifies likely root causes, and suggests specific remediation. For example, it links a crashlooping app to a recent deploy and shows the relevant log line, saving the operator from running `logs`, `events`, and `history` separately.

Findings that share a cause say so rather than stand side by side (#2809).
When a node is dead or suspect, every app finding that follows from it
(`replicas-unknown`, `unschedulable`, `under-replicated`, `volume-home-away`,
`no-backends` for an app with a placement on that node) keeps its id and
gains a `cause`: the
`node-dead` finding's id and resource, and a `relation` (`pinned` when the
scheduler's reason is that no live node has the app's required labels,
`no_other_placement` for any other reason, `volume_home`, or
`awaiting_replacement` when the scheduler hasn't given up yet). Its details
end with a sentence naming the node, and its suggestion starts with the
node, except `replicas-unknown`'s (#2826), which name it already. The `node-dead` finding lists the apps in `strands`. Within each
severity, a finding with a cause sorts after every finding without one, so
the node outranks its symptoms. The pass (`src/relish/wtf/causes.rs`) runs
after every check, over their findings, and reads the scheduler's
`Unschedulable` value rather than its sentence. It sits outside
`diagnose.rs` so each finding id stays in exactly one function there, which
is how `relish agent explain` finds where an id is decided. `relish agent diagnose` carries `cause` and `strands` on each
finding, gives a caused finding `relish nodes --unhealthy` as its first next
step, and starts the answer's `next` with the node that causes the most.

Cordons and drains get a check of their own, `cordons` (#656). `wtf` reads
the cordon record's marks from the leader's capacity view, as `relish nodes`
does, and each draining node's `DrainStatus` from `GET
/v1/nodes/{node}/drain`. A cordon, a drain moving work and a drained node are
OK rows that say so (the check is one of `NOTE_CHECKS`). Four states that
need a person's decision are warnings on the node: `drain-blocked` (workloads
that can't move, each with its blocker as the API names it), `drain-waiting`
(replicas whose replacement no other node can take, each with the
scheduler's reason, #3218; its next step offers `--force`, which stops them
and leaves their apps short, #3227), `drain-timed-out` and `drain-forced-stops`. A drain an OS rollout owns
(#661) raises neither `drain-blocked`, `drain-waiting` nor operator advice: its row says what
the rollout does next and points at `relish os status`, and
`drain-timed-out` is raised only when the rollout has paused on it. The same pass in `causes.rs`
names `drain-forced-stops` as the `cause` (relation `forced_drain`) of the
`no-backends` and `under-replicated` findings of an app a forced drain
stopped, and replaces their suggestion with `relish uncordon`; their
severity doesn't change. `relish agent diagnose` gives all of them `relish
drain status NODE` as their first next step.

The agent answers that carry text an app wrote (`relish agent logs`,
`timeline`, `context` and `diagnose`) replace its IP addresses after its
secrets (#2810). One `Redactor` per answer maps each address to the name of
the cluster node it belongs to (from `/v1/cluster/nodes`, gossip and API
addresses; an address two nodes share isn't mapped) or to a per-answer alias,
`ipv4-N` or `ipv6-N`. Loopback and unspecified addresses stay. Each answer
reports a `redactions` map of rule to count: the secret rules, and
`ipv4_address`, `ipv6_address` and `node_address`, as the report's manifest
names them. The detector is the one `relish agent report` uses, so the
two agree on what an address is. The human `relish logs` and `relish
timeline` show addresses unchanged.

The envelope is `relish.agent/v2` (#2829). An `untrusted` wrapper is
`{"origin", "lines"}`, plus `truncated: true` and `line_bytes_max` only
when something was left out or cut; the item around it names the app,
namespace and instance. The reminder that the text is data, not
instructions, is the envelope's `untrusted_notice`, set once by rendering
when `data` holds any wrapper. In `data` and `error`, an `Option` that's
`None` is left out rather than `null`, and so is an empty list or map that
annotates an item (a finding's `details`, `strands`, `events` and `next`, a
timeline entry's `details`, a decision's `evidence` and `related`); a list
that is the answer (`findings`, `entries`, `items`) is printed even when
empty. v1 printed every wrapper whole: in the benchmark the wrappers were a
third of the agent JSON, and 83% of each was repeated boilerplate.

`--app <app>` scopes the check to a single app for deeper, faster diagnosis. `--watch` runs continuously with 30-second refresh -- useful during deploys or incidents.

Exit codes: 0 (all observed checks OK), 1 (criticals found), 3 (warnings or
unknown evidence only). It was 2 before 0.2.2, which clashed with clap's usage
error.

Collection starts with the configured Bun endpoint. If that node isn't
healthy, the command fails because it has no trustworthy cluster view. It then
uses `/v1/cluster/nodes` and the entry node's API port, transport and
credentials to query every expected node concurrently. Each node request has a
ten-second bound. One failed peer degrades the relevant source and produces an
Unknown row; it doesn't discard facts returned by the other peers.

Desired replicas come from the authenticated `/v1/diagnostics/apps` view, not
from whichever instances happened to answer. The collector compares that
intent with scheduled replicas and the entry node's live resolver state. This
means a service with zero backends stays visible instead of disappearing from
the input. Restart and terminal deploy histories currently come from bounded,
process-local rings, so the collector labels them degraded even when the
current window is empty. Alert status doesn't yet carry application and
namespace labels; an app-scoped alert verdict is therefore Unknown rather than
a cluster result presented as an app result.

Recent logs are not a cluster-wide fishing expedition. The collector fetches
them only for applications with enough timestamped restarts to be crashloop
candidates, caps the number of candidates and lines, and accepts structured
`level=error` or stderr evidence rather than matching the word "error"
anywhere in ordinary output. `--watch` supports human output only; JSON and
YAML are exact single-report contracts.

The authenticated `GET /v1/diagnostics` endpoint supplies local evidence that
doesn't belong in the general metrics summary. It samples cgroup v2
`throttled_usec` twice over a bounded 1–10 second window, attributes configured
data, image, log, metric and volume paths to their containing filesystems, and
returns public X.509 identity, issuer, serial and expiry metadata, and the
node's council backup loop state (`backup`: `not_configured`, `disabled` with a
reason, or `running` with the interval, start, last success and last failure;
#2016). Host paths,
certificate bodies and key material never cross the API. A partial inventory
uses `degraded`, carrying both the safe facts and the reason they can't support
an OK verdict. Node leaves currently require a Bun restart to reload, so
certificate rotation remains Unknown even when the leaf itself has plenty of
validity left.

#### Forensics Commands

**`relish history <app>`**

Full audit trail for an app. Every deploy, scale event, config change, restart, health check state transition, alert, and manual action, with timestamps and the actor (user identity, CI pipeline, GitOps commit hash, autoscaler, auto-rollback system).

```
$ relish history payment-service --since 24h

payment-service history (last 24h):

  Feb 12 14:29  alert.critical  oom.kill on node-07 (payment-3)
  Feb 12 14:29  restart         payment-3 restarted (OOM, attempt 4/5)
  Feb 12 13:00  deploy          v2.1.0 → v2.1.1 by ci@github (commit a1b2c3d)
  Feb 11 22:00  autoscale       2 → 3 (cpu > 70% for 5m)
  Feb 11 09:15  deploy          v2.0.9 → v2.1.0 by alice@myorg (relish deploy)
```

**What ships:** deploy records only, from every node. Each agent records its
own rollout of the replicas placed on it, so the node the CLI talks to asks
every live member (`GET /v1/deploys/history/{app}?namespace=…`, peers get
`local=true`) and prints one row per node per deploy: `ID NODE IMAGE RESULT
DONE TOTAL`. A member that didn't answer is a `warning: history incomplete: …`
line on stderr, so `-o json` stays parseable. Scale events, restarts, alerts
and actors, and `--since`, are **planned — not yet implemented**.

**`relish agent report`**

Drafts a redacted bug report for a human to post; it never posts. The
`relish agent` commands are specified in the manual's agent chapter, which
`relish agent guide` prints; what follows is the report's shape.

- **Out:** `issue.md` (one `###` section per field of the agent-drafted issue
  form), `bundle.json` (the redacted evidence) and `MANIFEST.json` (every
  item, its size, and each redaction rule's count), written into `--out`,
  which must be new or empty. `--out -` writes nothing and returns the three
  in the envelope as `data.draft` (#2794).
- **Evidence:** `--evidence FILE` (`-` is standard input, refused when it's a
  terminal), and `--collect logs=APP | diagnose[=APP] | timeline=APP`, which
  runs that read-only `relish agent` command in the same process, against the
  cluster, and redacts its envelope like a file (#2793). `logs=APP` keeps the
  app's log lines; every other workload log line stays out without
  `--include-logs`. `--namespace` names the apps' namespace.
- **Network:** only `--collect`'s read-only cluster requests. Nothing goes to
  GitHub: the `gh` search and post commands are `next` steps, and the post is
  `read_only: false`.
- **Over MCP:** a tool with `out` pinned to `-`, and no `evidence`, `patch`
  or `@file` text (`tools::NARROWED`), so it reads and writes no local file.

#### Interactive Commands

**`relish exec [-i] [-t] [--instance NAME] <app> [--] <cmd...>`**

Runs a command inside a running instance of an app, on the node that runs
it, which enters the container's namespaces (or, for a host app, the app's
own environment) and executes it. Takes a **bare app name** and the command
as trailing arguments, and at least one is required (a usage error
otherwise). No `--` separator is required, but until the command's first
word a flag is still relish's (`relish exec web -i cat`); after `--`, or
after that first word, everything belongs to the command. `--namespace`
scopes the lookup.

**Which instance.** `--instance NAME` names one: its id, the id without its
namespace (`web-0`) or the ordinal (`0`), matched by port-forward's
`names_instance`. Without it, relish uses the
node it's connected to when that node runs a running instance of the app,
and otherwise the lowest-named node that does, and takes the lowest running
instance id there (#2682). The request carries the name either way, so the
node runs it in exactly that instance or answers `404`. A session prints
`exec: INSTANCE on NODE` to stderr before it opens, so the line never lands in
the command's stdout or in the raw-mode terminal; `-o json` carries `instance`
and `node` in `data`. The node's name comes from the entry node's
`GET /v1/version` (`node`), or from the node list for another node. When no
reachable node runs a match, relish answers `404` itself, saying so and
pointing at `relish apps APP --namespace NS`.

**One-shot (`-o json`, and agents).** `POST /v1/exec/{app}/{namespace}` with
`{"command": [...], "instance": "...", "timeout_seconds": N}` answers `200`
with `{"output", "exit_code"}` whatever the code, and relish exits with that
code (D34). A command the runtime couldn't start at all (a missing binary on
an owned runtime, #2830) still answers `200`, with
`"start_failure": {"errno": E, "reason": R}` beside the runtime's exit code;
relish reports it as `ok: false` and exits `127` (ENOENT) or `126`. The field
is absent for a command that ran. Otherwise only failing to run the command is an
HTTP error: `404` when this
node runs no running instance (the message names the node, then the nodes the
app is placed on or that it's stopped, from its copy of the desired state,
#2764), `504` when it outlives its limit, `500` otherwise. The
limit is `timeout_seconds`, held between 1 s and five minutes; without one it's
five minutes. `relish test` asks for at most 55 s (#2128). The MCP server and
`relish agent` use this path, and `relish -o json exec` refuses `-i` and `-t`.
Both paths need a Deployer token with the `exec` permission on the app, which
`relish exec --help` says, pointing a read-only caller at `relish apps NAME
--spec` for the app's configuration.

**A session (a person at a terminal, #710).** `relish exec` without `-o`
opens a WebSocket:

```text
GET /v1/ws/exec/web/default?command=sh&command=-c&command=ls&stdin=true&tty=true&rows=24&cols=80&instance=default__web-0
```

`command` repeats once per argument, in order (32 KiB in all). `stdin` and
`tty` default to false; `rows` and `cols` (default 24 by 80, each held to
1–1000) only matter with `tty`; `instance` is as above. An unknown parameter is
a `400`. The node checks exactly what a one-shot exec checks (Deployer role,
the token's scope, the `exec` permission) and starts the command **before**
it upgrades, so a refusal is a `403`, an unknown app a `404`, a node already
running 16 sessions a `429`, all as ordinary HTTP answers.

Once upgraded, the socket carries two kinds of message:

| Direction | Message | Meaning |
|---|---|---|
| client → node | binary, first byte `0` | stdin bytes |
| client → node | text `{"type":"resize","rows":R,"cols":C}` | the terminal's new size |
| client → node | text `{"type":"stdin_eof"}` | no more stdin; closes the command's stdin (ignored with a terminal, where Ctrl-D is a byte) |
| node → client | text `{"type":"started","instance":I,"node":N}` | first message: where the command runs |
| node → client | binary, first byte `1` | stdout bytes (the terminal's output with `tty`) |
| node → client | binary, first byte `2` | stderr bytes (never with `tty`) |
| node → client | text `{"type":"exit","code":C}` | the command exited, after all its output; `code` is `null` when a signal killed it |
| node → client | text `{"type":"not_started","errno":E,"reason":R}` | the runtime couldn't start the command, so none of it ran (#2830): `errno` is the failed `exec`'s (`2` for ENOENT, `null` for a failure before `exec`) and `reason` its text; sent instead of `exit` |
| node → client | text `{"type":"error","message":M}` | the session failed or the node ended it; the command has been killed |

Control messages are a tagged serde enum (`bun::exec_wire::ClientControl`
and `ServerControl`) that refuses unknown types and fields. The node sends
`started`, then output as the command writes it, then exactly one `exit`,
`not_started` or `error`, then closes. A client closing the socket, or going away, ends the
session and the node kills the command. So do 30 minutes with no input and
no output, and the token that opened the session being revoked or expiring
(`error` says which). Every queue between the command and the socket is
bounded: a client that doesn't read stops the command at its next write, and
a command that doesn't read stops the client's input at the socket. A
client's message holds at most 64 KiB (`exec_wire::MAX_CLIENT_MESSAGE`;
relish sends stdin in 16 KiB chunks), and a bigger one ends the session.
The node writes to the socket from a task of its own, so a client that stops
reading can't keep the session from noticing its idle timeout or a revoked
token; relish likewise sends stdin from its own future and never stops
reading output while its input waits.

Relish copies stdout and stderr to its own, exits with the command's code (`1`
when a signal killed it, with a line saying so), and with `-t` and `-i` puts
the local terminal in raw mode for the session, restoring it on every way
out. Without `-t`, Ctrl-C closes the session and relish exits `130`. `-t`
needs stdin to be a terminal. Window-size changes (SIGWINCH) become `resize`
messages.

Through the node relay, a session is `GET
/v1/nodes/{node}/relay/v1/ws/exec/{app}/{namespace}?...`, carried by the
relay's streaming half that `relish port-forward` uses too
(`bun/api/stream_relay.rs`): it repeats the handshake to the target under
the caller's own credential (extensions dropped) and copies bytes both ways
until either side closes. The target does every check and audits the
session.

Each session writes two audit records on the node that runs it,
`app.exec_session_started` and `app.exec_session_ended`, with the principal,
app, namespace, instance, command and, at the end, how it ended and its exit
code; never what crossed the socket.

The `--debug`, `--privileged` and `--node` variants are **Status: planned — not
yet implemented.** `exec` runs a command in the app's own container only; there
are no debug containers, no privileged firewall bypass, and no host-level
execution.

#### TUI Views

**Dashboard (default)**

The top-level view displayed on launch. Shows:

- Header bar: cluster name, node count, leader identity.
- Apps table: all apps with replicas, status, CPU, memory, GPU. Degraded or crashlooping apps are visually highlighted. Expandable rows show individual failing instances.
- Nodes table (compact): node name, app count, CPU%, MEM%, DISK%, GPU.
- Recent events (last 5-10): timestamp, type, message.
- Active alerts: severity indicator and description.
- Navigation bar: `[a]pps [n]odes [j]obs [e]vents [l]ogs [r]outes [s]earch [?]help [q]uit`.

**Apps view (`a`)**

Full-screen list of all apps with columns: name, replicas (ready/desired), status, CPU, memory, GPU, restarts, uptime. Arrow keys to navigate, Enter to drill into app detail.

**App detail (Enter on an app)**

Detailed view for a single app. Tabbed sections:

- **Overview:** image, replicas, placement, ports, health check config.
- **Instances:** table of all instances with node, port, health, CPU, memory.
- **Logs:** streaming log tail for this app, from every node that runs it (the WebSocket follow merges every placed node, lines prefixed `[node instance]`, and a node that leaves shows as an in-line warning).
- **Metrics:** terminal sparkline charts for CPU, memory, request rate.
- **Deploys:** deploy history from every node, one row per node per deploy (id, node, image, result, steps), with an `incomplete:` line for each member that didn't answer. Actor and duration are planned.
- **Config:** resolved environment variables, resource limits.

**Nodes view (`n`)**

List of all nodes with columns: name, role (Council/Worker, leader star), apps count, CPU%, MEM%, DISK%, GPU. Enter to drill into node detail showing running apps, disk mounts, eBPF service map size, Pickle cache, gossip peers, council status.

**Jobs view (`j`)**

Running and recent jobs with columns: name, status (running/succeeded/failed), duration, schedule, success rate, queue depth. Enter to see job execution history.

**What ships:** every node's jobs (`GET /v1/jobs?cluster=true`) with name, node, namespace, state, restarts, age and image, trimmed to the token's scope, and an `incomplete:` line per member that didn't answer. Duration, schedule, success rate and queue depth are planned.

**Events view (`e`)**

Scrollable, filterable event stream. Filter bar at top for app, node, type, severity. Events persist for the full Ketchup retention period. New events appear at the top (or bottom in chronological mode). Press `/` to search within events.

**What ships:** each node keeps a bounded in-memory event ring (1,024 events). Every refresh reads `GET /v1/events`, which merges the newest events from every live member, names each event's node, and lists members that didn't answer as `incomplete:` lines; the WebSocket adds the connected node's new events between refreshes. A merged live event stream, filters and retention beyond the ring are planned (#365).

**Logs view (`l`)**

Multiplexed log streaming across all instances of a selected app (or all apps). Instance names are colour-coded. Filter bar for log level, text search, app selection. Toggle follow mode with `f`. This replicates `stern` functionality in the TUI.

**Routes view (`r`)**

Wrapper routing table: external hostnames, TLS certificate status (valid/expiring/expired), backend app, backend count and health. Enter to drill into route detail showing individual backend instances and their health.

**Search (`s`)**

Fuzzy search across apps, nodes, jobs, events, and configuration. Type to filter, arrow keys to navigate results, Enter to jump to the matching resource's detail view.

**Help (`?`)**

Full keyboard shortcut reference. Scrollable.

**TUI Navigation Map**

```
Dashboard ──┬── [a] Apps ──── [Enter] App Detail ──┬── [Tab] Instances
             │                                      ├── [Tab] Logs
             │                                      ├── [Tab] Metrics
             │                                      ├── [Tab] Deploys
             │                                      └── [Tab] Config
             │
             ├── [n] Nodes ── [Enter] Node Detail
             │
             ├── [j] Jobs ─── [Enter] Job Detail
             │
             ├── [e] Events (filterable stream)
             │
             ├── [l] Logs (multiplexed stream)
             │
             ├── [r] Routes ─ [Enter] Route Detail
             │
             ├── [s] Search ─ [Enter] Jump to resource
             │
             └── [?] Help

Navigation:
  [Esc]     Back to previous view
  [q]       Quit (from Dashboard) or back (from sub-view)
  [/]       Search within current view
  [Tab]     Switch tabs (in detail views)
  [Up/Down] Navigate list items
  [Enter]   Drill into selected item
  [PgUp/Dn] Scroll page
  [Home/End] Jump to top/bottom
  [r]       Refresh data immediately
  [:]       Command palette (type CLI commands directly)
```

#### Cluster Lifecycle Commands

**`relish init [dir] --cluster-name <name> --node-id <id> --root-backup <file>`**

Writes the root CA backup to `--root-backup` first, sealed to a passphrase
(asked twice at a terminal, or `--passphrase-file`) or to `--recipient`, and
checks it; that's the root key's only copy (#709). Without a terminal it
refuses unless both are given, and it never picks a default file. Then it
creates the output directory and writes `reliaburger.toml`, a sample
`app.toml`, the master key, initial security state and the first node's
identity. It prints the root CA fingerprint. It does **not** start Bun. The operator starts the first node
explicitly with `bun --cluster --config <dir>/reliaburger.toml`; the generated
config requires mTLS unless `--development-plaintext` was explicitly used.
`require_mtls` also defaults to `true` when a config omits it, so a hand-written
config without an identity makes `bun --cluster` refuse and name `relish init`.
`--development-plaintext` is the only generator of a plaintext config; such a
cluster has no cluster registry and can't pull Docker Hub short names.

**`relish join --token <token> --node-id <id> --ca-fingerprint sha256:... <api-address>`**

Contacts the current leader's agent API (normally HTTPS on port 9117), sends a
CSR, validates and consumes the join token, and writes the returned certificate
bundle, and the council's voters as `council.json`, to `--identity-dir`
(default `identity`). `--ca-fingerprint sha256:...` pins the first exchange,
and is required (#2410): without it the command would trust whatever root CA
the member offered and send the token over a connection that CA vouches for.
`--insecure-trust-first-ca` opts out by name, and prints the offered
fingerprint as a warning before the token is sent. The command doesn't add `[cluster].join`, copy the
cluster master key, start Bun or claim that gossip membership has converged;
those are explicit provisioning and startup steps. Port 9443 is a gossip seed,
not a valid API address for this command.

**`relish join-token create --node-id <id> [--ttl <duration>]`**

Calls `POST /v1/join-token/create` with `ttl_seconds` and `node_id`. `--node-id`
is mandatory: the token is bound to the one node id it may enrol, so it cannot be
replayed to obtain a certificate for another node (a token minted for `node-05`
is refused if used to enrol `node-01`). The command accepts a whole number
followed by `s`, `m` or `h`, defaults to `15m`, and rejects values outside
`1s..=1h` before dispatch. The API requires a user Admin principal (the internal
service principal is not enough), creates the token server-side, commits only
`JoinToken { token_hash, expires_at, consumed: false, attestation_mode, node_id }`
to Raft, then returns the plaintext once:

```json
{
  "token": "rbrg_join_1_...",
  "ttl_seconds": 900,
  "expires_at": 1784310900
}
```

The endpoint is leader-only. A follower or election window returns `503`
without the plaintext, so the operator can retry safely against the current
leader. This is intentionally not a subcommand of `relish token`: those
commands manage long-lived API bearer credentials, not node enrolment.

#### Testing & Benchmarking Commands

**`relish test`**

Runs the selected acceptance profile. Each case owns resources through a
server-side lease and the panic-safe outer runner independently verifies its
release. Namespace isolation alone isn't enough: faults, tokens, images,
mounts and node state aren't namespace-scoped. Unknown and production clusters
are protected by default. The client can't make them writable with an
override flag.

The app-and-namespace-lease foundation is implemented.
`BunClient::create_test_lease` calls
`POST /v1/test/leases`; leased applies send the returned id in
`X-Reliaburger-Test-Lease`; renew and release use
`POST /v1/test/leases/{id}/renew` and `DELETE /v1/test/leases/{id}`. Bun owns
the TTL and cleanup reaper. Standalone ownership is flushed before deploy;
cluster ownership and desired state share one Raft entry. The runner asks for
the case timeout plus its cleanup budget and refuses to start when the server's
maximum is shorter. Pass, failure, panic and timeout release through the same
path. Namespace quota declarations use the same lease. This does not yet make
every resource hermetic: app and namespace ownership is complete, but jobs,
faults, tokens, images, mounts and node state need resource variants.

Container-profile cases use the official BusyBox 1.37.0 OCI index pinned by
digest, not `latest`. The index resolves to `linux/amd64` under runc and
`linux/arm64` under Apple Container. Both runtime gates create, start and
execute the pinned workload; a pull, platform-selection or exec failure fails
the gate. ProcessGrill remains a separate profile and launches `bun testapp`
from each node as an `exec` app of `/usr/local/bin/bun`, which the node's
`[process_workloads] allowed_binaries` must name: the process runtime runs no
images (#914).

Every case reports exactly one of `Pass`, `Fail`, `Skipped` or `Unknown`.
`Pass` needs directly observed evidence. `Skipped` means a known missing
capability which the selected profile marks optional. A timeout, stale source,
collector error, ambiguous result or uncertain cleanup is `Unknown`, never a
green skip. Full profiles fail on a skipped required case, any `Fail`, any
`Unknown`, or unconfirmed cleanup.

A node's `POST /v1/exec` runs only in that node's own instances, and answers
`404` ("no running instance of app … in namespace … on node …", then the nodes
the app is placed on) for an app that runs on another node (#2764).
So a case that execs into a workload never sends it to the entry node blindly:
it finds the node running the instance from each node's `/v1/status`
(`TestContext::node_running`, or `exec_in_workload`, which does both) and execs
there, directly or through the entry node's relay. A case that places its
caller on a chosen node, like the firewall's cross-node case, execs on that
node with `exec_on_node`. A catalogue unit test fails if a case calls
`.client.exec(` on its entry client (#2755).

Subsystems tested: scheduling, service discovery, deployments, health checks, secrets & config, firewall, workload identity, ingress, volumes, process workloads, jobs, image registry (Pickle), cluster coordination.

`--parallel <n>` controls concurrency. `--filter <groups>` selects specific
subsystems. `--profile` selects `development`, `full-runc`, `full-apple` or
`process-grill`; full profiles reject a missing required capability, timeout,
unknown evidence or unconfirmed cleanup. `move` (#661) is a conformance
profile: it runs the `moves` group and judges the run against a versioned
manifest of required cases (`testkit::conformance::MOVE`, `move/1`), which
the report's `conformance` section records as `conformant`, `partial` (a
filtered run) or `not-conformant` with the cases missing or not passed;
only `conformant` exits zero. `--output json` emits the
schema-versioned report for CI. `--timeout <duration>` sets one inherited
deadline per case.

Before a case runs, Relish fetches Bun's authenticated capability snapshot.
Fresh `available` evidence permits the case, fresh `unavailable` evidence may
produce a typed skip when the selected profile makes it optional, and
`unknown` or expired evidence produces `Unknown` rather than a green skip.
`GET /v1/capabilities/cluster` retains one result per expected node, including
peers which failed authentication, timed out or returned stale evidence.

**`relish test --chaos`**

Runs five serial recovery scenarios: council leader failure, a dead worker
with live replicas, a minority council partition, bounded whole-node pressure,
and a node death during an active rolling deploy. Each scenario uses the
digest-pinned BusyBox workload on runc or Apple Container. ProcessGrill remains
a separate acceptance profile because its host-port model can't restore the
same replica count on two surviving nodes.

This suite refuses before creating a lease unless fresh evidence proves at
least three nodes, the container runtime, node kill and node pressure. Server
policy must grant `provision_isolated_workloads`, `alter_node_state` and
`saturate_capacity`; protected clusters must explicitly enable protected
mutation. An interactive invocation requires the operator to type exactly
`yes`; automation passes `--yes`. Consent grants no role or server operation,
and there is deliberately no client override. Missing destructive
prerequisites fail the invocation rather than becoming green skips.

Chaos cases always run one at a time. The runner refreshes the 15-second
capability evidence after each case enters that serial queue, creates its
server-owned workload lease, and records every injected fault by exact
target-local id, owning node and direct client. Teardown clears those exact
faults newest first, then releases the workload lease. It takes the same path
after failure, timeout or panic; any unconfirmed reversal makes cleanup
`Unknown`. Blanket `fault clear` isn't used as an ownership
substitute.

Node drain and kill use an Admin with the server's `alter_node_state` grant
and explicit acknowledgement to withdraw scheduler readiness or
reference-count a shared gossip/Raft/reporting transport gate. Both require a
TTL and reverse automatically. The target node repeats authorisation after
forwarding, and general fault clearing cannot reverse node state. Node fault
IDs remain target-local; a manual clear names the owning node and, after
failure detection removes it from live routing, the operator addresses that
node's management endpoint directly. Real node-scoped resource exhaustion is
available only when a rootful Linux node advertises `NodePressure` and the
server policy grants `saturate_capacity` with non-zero CPU/memory ceilings.
The helper runs in an owned cgroup outside Bun and only one may run per node.
Rootless, Apple and missing-controller cases remain unavailable rather than
green skips.

Ordinary workload faults use a separate gate. The caller needs at least the
Deployer role, `[testing].allowed_operations` must contain
`"inject_workload_faults"`, and every injection command or non-dry-run scenario
needs `--acknowledge`. Admin doesn't override a disabled server operation.
Clearing a workload fault still needs that role and grant, but no destructive
acknowledgement or protected-cluster mutation switch. Bun derives audit
identity from the bearer token, ignores the client body's compatibility value,
and emits stable `fault.injected`/clear actions with credential principal,
target, type and duration.

**`relish bench`**

Deploys leased benchmark workloads, measures the public data plane, confirms
teardown, and produces a schema-versioned report. Measures: scheduler throughput,
service discovery latency, network throughput, deploy speed, state
reconstruction time, image distribution speed and, only when explicitly
requested, cluster capacity.

Each report records topology, hosted-CI evidence and every node's build target,
profile, runtime version, rootless mode, kernel and architecture. Metrics also
record their workload size and method. `--quick` runs an abbreviated suite.
`--compare <file>` flags a direction-aware regression only when it is strictly
greater than 10%. It lists missing metrics rather than inventing a comparison.

Comparison deliberately permits different binary versions and Git SHAs: that
is usually what we are measuring. It refuses unlike topology, target/profile,
runtime, rootless mode, kernel, architecture, quick/capacity mode, units,
direction or workload parameters. Schema 2 rejects unknown fields instead of
silently misreading them. If either report identifies a hosted environment,
the changes remain visible but the verdict is informational; noisy shared
workers must not turn a release red.

Preflight omissions such as a missing optional capability remain typed skips.
Once a suite starts, a timeout, panic, API error or unconfirmed cleanup is a
failure and makes the command exit 1. DNS latency comes from `nslookup` inside
a source workload. Network throughput runs `wget` there against the
destination's fully-qualified `.internal` name, crossing the service VIP
rather than a backend host port.

The reconstruction suite kills the observed council leader, so it runs only
with `--disruptive --yes` and available server-owned node-failure authority.
The capacity suite needs `--capacity --yes`. Those flags record intent; they
don't expand server policy or API roles. Relish marks each saturating apply
with a dedicated acknowledgement header; Bun requires a durable lease, Admin,
`saturate_capacity` and the protected-cluster mutation gate before accepting
it. A plain leased apply cannot accidentally enter the capacity path.

Capacity admission asks the current leader's scheduler through a bounded
request channel. It requires one new app with one replica, complete fresh
ready-node evidence and applicable namespace quota. A typed
`no_eligible_nodes` refusal (HTTP 422) names the rejected app. Missing scheduler
evidence, leadership loss and lease expiry cannot produce this result.
The benchmark waits for each accepted workload to run and rechecks every
counted workload before returning a measurement. API text is never a success
criterion. Standalone nodes have no council admission loop and cannot provide
this measurement.

#### Kubernetes Migration

**`relish import -f <path>`**

Converts Kubernetes YAML manifests into Reliaburger TOML configuration. Requires one or more `-f <file>` arguments (repeatable) and is available only in builds with the `kubernetes` feature. It does **not** read directories, stdin (`-f -`), a live cluster (`--from-cluster` / `--kubeconfig`), or write per-app files (`--output-dir`) — those are not implemented. Handles multi-document YAML (separated by `---`). Outputs TOML to stdout.

The importer's core logic is **resource correlation**: grouping related Kubernetes objects into unified Reliaburger resources using the same matching rules Kubernetes itself uses. Every collected resource is keyed by **(namespace, name)**, with an unset namespace meaning `default`, and correlation never crosses a namespace:

1. **Service → Deployment/DaemonSet/StatefulSet**: a Service attaches to every workload whose `.spec.template.metadata.labels` include all of its `.spec.selector` (D33). Names play no part. A Service that selects nothing, or more than one workload, is **warned** (each selected workload still takes its port, but one Service name can't front several apps). A Service whose name differs from the one workload it selects is **warned**, because clients must call the app by its own name. A workload selected by a second Service keeps the first one's port; the second is **warned**. A selector-less Service, which Kubernetes routes nowhere, falls back to the workload of the same name, with a warning.
2. **Ingress → Service → workload**: an Ingress backend `.service.name` names a Service in the Ingress's namespace, and the Ingress follows it to the workload that Service selected.
3. **HPA → workload**: match HPA `.spec.scaleTargetRef.name` (and `kind`, when set) against workload `.metadata.name`.
4. **ConfigMap → workload**: `envFrom.configMapRef` names a ConfigMap in the workload's namespace; its `data` is flattened into env.

Each correlated group becomes one `[app.*]` block. Two apps or jobs with the same name in different namespaces can't share a TOML key: the later one is imported as `[app.NAMESPACE-NAME]` (or `[job.NAMESPACE-NAME]`), with a warning. Report lines for resources outside `default` read `Kind/namespace/name`.

**Resource mapping:**

| Kubernetes Resource | Reliaburger Equivalent | Notes |
|---|---|---|
| Deployment | `[app.*]` | `replicas`, pod template (below), rolling-update strategy |
| DaemonSet | `[app.*]` with `replicas = "*"` | Direct equivalent |
| StatefulSet | `[app.*]` | **Warning**: ordering guarantees and stable network IDs lost; `volumeClaimTemplates` and each `volumeMounts[].mountPath` **warned** with the `[[app.*.volumes]]` to declare |
| Service | Merged into the selected `[app.*]` `port` | Onion handles discovery; see the correlation rules above |
| Ingress | `[app.*.ingress]` | First rule's host + first path only (Reliaburger is one host/path per app); extra rules/paths, non-Prefix `pathType`, `defaultBackend`, `ingressClassName` and TLS Secrets are **warned** |
| HorizontalPodAutoscaler | `[app.*.autoscale]` | `min`, `max`, `metric`, `target`; correlated by `scaleTargetRef`. A first metric that isn't a resource metric (or none) becomes `cpu` at `70%` and is **warned**; later metrics and `behavior` are **warned** |
| ConfigMap (envFrom) | `[app.*.env]` / `[job.*.env]` | Flattened, `prefix` applied, explicit `env` wins; **warned** as approximate (later ConfigMap changes don't reach it). A ConfigMap no workload reads is **warned** |
| Secret | **Warning** | `envFrom.secretRef` and every Secret are named; re-encrypt values with `relish secret encrypt` |
| Job | `[job.*]` | `command`+`args`, `image`, `env`, resources, namespace; `backoffLimit` → `max_attempts` (+1, capped at 10 with a warning); the pod's `activeDeadlineSeconds` → `task_timeout_secs`; the Job's own `activeDeadlineSeconds` → `task_timeout_secs` with a warning (it becomes per attempt); `completions`, `parallelism`, `completionMode`, `podFailurePolicy` **warned** |
| CronJob | `[job.*]` with `schedule` | As Job, plus `suspend`, `concurrencyPolicy`, `timeZone` (schedules run in UTC) and `startingDeadlineSeconds` **warned** |
| Namespace | `[namespace.*]` | Name only |
| Anything else (PersistentVolumeClaim, NetworkPolicy, ServiceAccount, RBAC, ResourceQuota, PodDisruptionBudget, CRDs) | **Dropped** | Listed in the report's Dropped section |
| initContainers | `[[app.*.init]]` | `command` + `args` as one argv; `env` read like the app's, with values the app holds left out and drops warned under the init's name; **warned** on a job |
| Multiple containers/pod | **Warning** | First container imported |

**Field-level mapping (pod template → App):**

| Kubernetes field | Reliaburger field |
|---|---|
| `spec.replicas` | `replicas` |
| `spec.template.spec.containers[0].image` | `image` |
| `containers[0].command` / `containers[0].args` | `command` / `args` (kept separate; Kubernetes rules at run time) |
| `containers[0].workingDir` | `working_dir` (**warned** on a job) |
| `securityContext.runAsUser` / `runAsGroup` (container, else pod) | `run_as_user` / `run_as_group` (**warned** on a job) |
| Service `targetPort` (named or numeric), else `containers[0].ports[0].containerPort` | `port`; a differing Service `port`, extra Service ports and unrouted container ports are **warned** |
| `resources.requests.cpu` / `resources.limits.cpu` | `cpu = "request-limit"` |
| `resources.requests.memory` / `resources.limits.memory` | `memory = "request-limit"` |
| `readinessProbe.httpGet` | `[app.*.health] path` (and `port` when it isn't the app's); `exec`/`tcpSocket`/`grpc` probes and `livenessProbe` are **warned** |
| `env[].value` | `[app.*.env]`; `valueFrom` is **warned** |
| `envFrom[]` | see ConfigMap and Secret above |
| `nodeSelector` | `[app.*.placement] required` (**warned** on a job) |
| `tolerations`, `affinity`, `topologySpreadConstraints` | **Warning** (no equivalent) |
| `volumes`, `fsGroup` | **Warning**; a `hostPath` volume gets its own |
| `strategy.rollingUpdate.maxSurge` | `[app.*.deploy] max_surge` (a percentage is **warned**) |
| `strategy.rollingUpdate.maxUnavailable` | `[app.*.deploy] max_unavailable` (a percentage is **warned**) |
| `strategy.type: Recreate` | **Warning**: Reliaburger always rolls |
| `startupProbe` | **Warning**, giving the `[health] initial_delay` that allows the same start-up time |
| `terminationGracePeriodSeconds` | `[app.*] stop_grace`, clamped to 1 s to 1 h (**warned** when clamped) |
| `lifecycle.stopSignal` | `[app.*] stop_signal` (**warned** when it isn't one Reliaburger accepts) |
| `lifecycle.preStop.exec.command` | `[app.*] pre_stop` (**warned**: it gets its own bound, `pre_stop_timeout`, instead of sharing the grace); any other preStop handler and `postStart` are **warned** |

**Every other field is reported (#2461).** The rows above are what the conversion reads. After converting a Deployment, DaemonSet, StatefulSet, Job or CronJob, and each Service, Ingress and HPA that attached to one, the importer serialises the object back to JSON and walks every field against a per-kind table of rules (`deployment_rules`, `service_rules` and so on in `src/relish/k8s_import.rs`). A rule names a field path, with `[*]`, `[0]` or `[+]` for array elements, and says the field is *read* (mapped, or reported in its own words), *ignored* (metadata, `status`, selectors, history limits: nothing to lose), or *dropped*: reported, unless its value is the Kubernetes default, with a sentence on what to do instead. The longest matching rule wins, and a field no rule covers is reported as `PATH = VALUE is not imported`, so a field Kubernetes adds later warns by default instead of vanishing. Dropped with advice: `imagePullSecrets`, `hostNetwork`/`hostPID`/`hostIPC`, a port's `hostPort`, the hardening fields of `securityContext` (`readOnlyRootFilesystem`, `allowPrivilegeEscalation`, `runAsNonRoot`, `seccompProfile`), `imagePullPolicy` other than `IfNotPresent`, `serviceAccountName`, a Service's `type`, `nodePort`, `sessionAffinity` and headless `clusterIP: None`, and `progressDeadlineSeconds`. A container is named in a path by its name (`containers[proxy].readinessProbe`), so a sidecar's dropped probe or `securityContext` is easy to find. `every_field_of_a_full_pod_spec_is_consumed_or_reported` sets every `PodSpec` and `Container` field and checks each is read or reported.

**Migration report** (printed to stderr):

```
Converted:
  + Deployment/web → [app.web]
  + Deployment/api → [app.api]
  + Deployment/staging/api → [app.staging-api]
  + DaemonSet/monitoring → [app.monitoring] (replicas = "*")
  + Job/db-migrate → [job.db-migrate]
  + CronJob/cleanup → [job.cleanup]
  + Namespace/staging

Approximated (review recommended):
  ~ Deployment/staging/api — name "api" is already taken by an earlier imported resource; imported as [app.staging-api]
  ~ Service/web-http — attached to Deployment/web by its selector; the name web-http is not kept, so clients must connect to web:8080
  ~ Deployment/api — envFrom ConfigMap/api-settings flattened into 4 env value(s); later changes to the ConfigMap won't reach it
  ~ Job/db-migrate — activeDeadlineSeconds 600 bounds the whole Job; imported as task_timeout_secs, which applies per attempt
  ~ Secret/api-tls — re-encrypt values with `relish secret encrypt`

Dropped (no Reliaburger equivalent):
  - NetworkPolicy/deny-all — no Reliaburger equivalent
  - PersistentVolumeClaim/redis-data — no Reliaburger equivalent
```

Exits 0 on success, 1 on error. With `--strict`, exits 1 if the report has any warning or any dropped resource, and the error counts both.

**`relish export -f <path> [--strict]`**

Converts Reliaburger TOML to Kubernetes YAML (also `kubernetes`-feature only). It takes `-f <file>`; there is no `--format` flag. Produces multi-document YAML (separated by `---`).

**Output mapping:**

| Reliaburger resource | Kubernetes output |
|---|---|
| `[app.*]` | Deployment (+ Service when it has a `port`); `command`, `args`, `working_dir`, `run_as_user`/`run_as_group`, env and resources carry over |
| `[app.*]` with `replicas = "*"` | DaemonSet (+ Service) |
| `[app.*.ingress]` | + Ingress |
| `[app.*.autoscale]` | + HorizontalPodAutoscaler (not for a DaemonSet) |
| `[app.*.env]` with `ENC[AGE:...]` | the placeholder `ENCRYPTED_VALUE`; each one is listed as needing a Secret |
| `[job.*]` | Job; `max_attempts` → `backoffLimit` (−1), `task_timeout_secs` → the pod's `activeDeadlineSeconds` |
| `[job.*]` with `schedule` | CronJob; `overlap` → `concurrencyPolicy` (omitted → `Forbid`, Reliaburger's default) |
| `[namespace.*]` | Namespace + ResourceQuota |

The export report lists features with no Kubernetes equivalent (firewall and egress rules on apps and jobs, process workloads, `run_before`, a job's `pids` and `replay_unknown`, `max_apps`/`max_replicas`) separately from fields that have one but aren't exported yet (health checks, metrics, volumes, config files, placement, encrypted env values).

Exits 0 on success, 1 on error. With `--strict`, exits 1 if the report lists anything unsupported or not exported yet, and the error counts both.

---

## 6. Configuration

### No config file

Relish reads **no config file**. There is no `~/.config/relish/config.toml`, no
`.relish.toml`, no `/etc/relish/config.toml`, and no `$RELISH_CONFIG`.
Everything is set per-invocation by global flags, each with an environment
fallback resolved by `src/relish/client.rs`.

### Global flags and environment variables

| Flag | Env fallback | Meaning |
|------|--------------|---------|
| `--endpoint <url>` | `RELIABURGER_ENDPOINT` | Bun API base URL (default `http[s]://127.0.0.1:9117`; the local API port is **9117**) |
| `--token <token>` | `RELIABURGER_TOKEN` | API bearer token |
| `--ca-cert <path>` | `RELIABURGER_CA_CERT` | Cluster root CA PEM; when set the CLI uses HTTPS |
| `-o`, `--output <fmt>` | — | `human` (default), `json`, `yaml`; refused by commands without machine output |

The endpoint validator requires an explicit host (not `localhost`) and forces
`https` for non-loopback hosts. There is no `RELISH_CLUSTER`,
`RELISH_NAMESPACE`, `RELISH_OUTPUT`, `RELISH_NO_COLOR`, per-command default
namespace from config, or TUI-tuning file — those were never implemented.

### Shell Completions

**Status: planned — not yet implemented.** There is no `relish completions` *(planned)*
command and `clap_complete` is not wired in.

---

## 7. Failure Modes

### API Unreachable

When the agent API is unreachable, Relish prints a clear error:

```
Error: unable to reach the agent at https://10.0.1.5:9117
  Check: is the cluster running? Is this machine on the cluster network?
  Last error: connection refused (10.0.1.5:9117)
```

Exit code 1. Commands that operate purely locally (`compile`, `lint`, `fmt`, `diff`) continue to work without cluster access.

### Partial Results from Fan-Out Queries

Commands like `logs`, `top`, and `wtf` fan out to multiple nodes. When some nodes are unreachable:

- Relish returns partial results with a warning header indicating which nodes failed.
- The output includes a `[partial]` indicator and lists the unreachable nodes.
- Exit code 0 (partial data is still useful), but stderr includes the warning.

```
Warning: 2 of 12 nodes unreachable (node-07, node-11)
         Results below may be incomplete.
```

For `relish wtf`, unreachable nodes are reported as a CRITICAL finding.

### TUI Rendering Issues

- **Terminal too small:** If the terminal is below the minimum usable size (80x24), the TUI displays a message asking the user to resize. It doesn't crash or render garbage.
- **Terminal resize during rendering:** The TUI handles `SIGWINCH` (terminal resize signal) gracefully, re-calculating layouts on the next frame.
- **Lost API connection during TUI session:** The TUI shows a "Disconnected" indicator in the status bar and attempts to reconnect every 5 seconds. Stale data remains visible with a timestamp showing when it was last updated. Manual refresh (`r`) triggers an immediate reconnect attempt.
- **Unicode rendering:** The TUI detects terminal Unicode support and falls back to ASCII indicators (`[OK]`, `[!!]`, `[??]`) when Unicode isn't available.

### WebSocket Disconnection (Streaming)

For streaming commands (`logs --follow`, `exec`), WebSocket disconnections are handled with automatic reconnection:

- `logs`: Reconnect and resume from the last received timestamp. Brief gaps are possible but no data is lost (Ketchup persists everything).
- `exec`: Reconnect isn't possible for interactive sessions. The session terminates with a clear error.

### Authentication Failures

- **Expired token:** Clear error message. Rotate it with `relish token rotate <name> [--grace-hours N]`: the new secret works at once, and the old one keeps working for the grace period.
- **Insufficient permissions:** The API returns the required role, and Relish displays it: `Permission denied: requires admin role (you have: deployer)`.
- **Certificate mismatch:** Clear mTLS error with the expected CA fingerprint.

---

## 8. Security Considerations

### Token Storage

API tokens are sensitive credentials. Relish does **not** persist them: there is
no OS keychain integration (no `keyring` crate, no `relish login` *(planned)*) and no CLI
config file. A token reaches the CLI one of two ways:

1. **`--token <token>`** on any command.
2. **`RELIABURGER_TOKEN`** in the environment (the flag overrides it). This is
   the usual path for CI pipelines, where the CI system injects the token.

Tokens are never logged and never sent to any host other than the configured
agent endpoint.

### Exec Permission Model

The shipped `exec` runs a command inside a running instance of an app
(`relish exec <app> <cmd...>`) and requires a `deployer` or `admin` credential.

The escalated variants below are **Status: planned — not yet implemented** — the
design intent is recorded here, but neither the flags nor the debug-container
identity isolation exist in the current CLI:

| Command | Required Role (planned) | Rationale |
|---------|--------------|-----------|
| `relish exec --debug <app>` *(planned)* | `deployer` or `admin` | Debug containers would be isolated (own identity, own firewall rules). |
| `relish exec --debug --privileged <app>` *(planned)* | `admin` only | Privileged debug containers would bypass firewall rules. |
| `relish exec --node <node> -- <cmd>` *(planned)* | `admin` only | Host-level access is the highest privilege level. |

### Audit Logging

Every CLI action that modifies cluster state generates an audit event that includes:

- The operator's identity (from the API token or client certificate).
- The source IP address.
- The exact command and arguments.
- A timestamp.
- The result (success/failure).

These events are visible in `relish history` and in the TUI/web events view. Secret decryption events are logged without exposing secret values.

---

## 9. Performance

### CLI Startup Time

Target: under 50ms from invocation to first API request.

Relish is a single Rust binary. Linux release builds link glibc (`*-linux-gnu`); static musl builds are planned ([#1774](https://github.com/reliaburger/reliaburger/issues/1774)). Startup consists of: argument parsing (clap, <1ms), config file loading (TOML parse, <2ms), API client construction (TLS context, <10ms), and the first HTTP request.

For commands that don't contact the cluster (`compile`, `lint`, `fmt`, `diff`, `--version`), total execution time is typically under 20ms.

### TUI Refresh Rate

- **Render loop:** 10 FPS (100ms per frame). This provides smooth scrolling and responsive keyboard input without excessive CPU usage.
- **Metrics data refresh:** Every 2 seconds (configurable). Fetches CPU, memory, GPU utilisation from Mayo via the cluster API.
- **App/node list refresh:** Every 5 seconds (configurable). Fetches the full app and node list from the Raft state.
- **Event/log streaming:** Real-time via WebSocket. Events appear within 100ms of occurrence.
- **CPU usage (idle TUI):** Under 2% of a single core. The render loop sleeps when no input events or data updates are pending.

### Log Streaming Latency

Log lines from application stdout/stderr to the operator's terminal:

- **Same-node:** <10ms. Ketchup captures the log line, the Bun API streams it to the WebSocket.
- **Cross-node:** <50ms. The log line is captured by Ketchup on the source node, the API fan-out retrieves it and forwards it to the client.
- **Multi-instance multiplexing:** Relish maintains parallel WebSocket connections to each node hosting an instance. Lines are interleaved in timestamp order with a 100ms buffering window to maintain ordering across nodes.

### Plan/Diff Computation

`relish apply --dry-run` performs a single API round-trip: the agent supplies current state and the CLI computes the plan against it. (`relish diff` compares two local configs and needs no cluster.) The original design had the cluster compute the diff server-side (comparing the submitted configuration against Raft state) and returns the result. Typical response time: 50-200ms depending on the number of resources. The local TOML parsing and merging adds <10ms.

### API Request Overhead

All API requests use HTTP/2 with connection reuse. The mTLS handshake occurs once per session. Subsequent requests on the same connection have ~1ms overhead above the server processing time. For commands that make multiple requests (e.g., `wtf` queries status, events, metrics, and logs), requests are parallelized with `tokio::join!`.

---

## 10. Testing Strategy

### CLI Integration Tests

There is no `tests/cli/` directory. The CLI's tests live in three places (see `docs/testing.md`):

- **Unit tests** beside each command in `src/relish/` (for example `src/relish/apps_cmd.rs`, `src/relish/plan.rs`, `src/relish/inspect.rs`), in a `#[cfg(test)] mod tests` at the bottom of the file.
- **Snapshot tests** with `insta` for rendered output, such as tables and TUI frames; the snapshots sit in `src/relish/snapshots/` and `src/relish/tui/snapshots/`.
- **Integration tests** in the portable `tests/suite/` binary: `tests/suite/relish_cli.rs` runs the real `relish`, and `tests/suite/doc_snippets.rs` checks that every `relish` command in the manual and this document parses.

**Local-only command tests** (`compile`, `lint`, `fmt`) run without a cluster. They use fixture TOML files in `tests/fixtures/` and verify output against expected snapshots.

**API-dependent command tests** start with a known cluster state (deployed via `relish apply` in a test setup step), run the command, and verify the output format, content, and exit code.

**Output format tests** verify that every command produces valid JSON when `--output json` is used. The JSON is deserialised into the corresponding Rust struct to catch serialisation regressions.

### TUI Snapshot Tests

TUI rendering is tested using terminal snapshot testing (similar to `insta` snapshot testing for Rust). Each test:

1. Constructs a `TuiState` with known data (no API calls).
2. Renders the state to a virtual terminal buffer (ratatui's `TestBackend`).
3. Compares the rendered buffer against a stored snapshot.
4. Fails if the rendering changes unexpectedly.

```rust
#[test]
fn test_dashboard_render() {
    let state = TuiState::with_test_data(TestScenario::HealthyCluster);
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    terminal.draw(|f| render_dashboard(f, &state)).unwrap();
    insta::assert_snapshot!(terminal_to_string(&terminal));
}

#[test]
fn test_dashboard_degraded_app() {
    let state = TuiState::with_test_data(TestScenario::DegradedApp);
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    terminal.draw(|f| render_dashboard(f, &state)).unwrap();
    insta::assert_snapshot!(terminal_to_string(&terminal));
}

#[test]
fn test_apps_view_sorting() {
    let state = TuiState::with_test_data(TestScenario::ManyApps);
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    terminal.draw(|f| render_apps_view(f, &state)).unwrap();
    insta::assert_snapshot!(terminal_to_string(&terminal));
}

#[test]
fn test_small_terminal_warning() {
    let state = TuiState::with_test_data(TestScenario::HealthyCluster);
    let mut terminal = Terminal::new(TestBackend::new(60, 15)).unwrap();
    terminal.draw(|f| render_dashboard(f, &state)).unwrap();
    // Should render "terminal too small" message, not crash
    insta::assert_snapshot!(terminal_to_string(&terminal));
}
```

Snapshot tests cover: dashboard (healthy, degraded, empty cluster), apps view (sorting, selection, empty), nodes view, jobs view, events view (with filters), logs view (multi-instance), routes view, search view, help view, and the "terminal too small" fallback.

### Navigation Tests

TUI navigation is tested by simulating key sequences and verifying the resulting view stack:

```rust
#[test]
fn test_navigation_apps_and_back() {
    let mut state = TuiState::with_test_data(TestScenario::HealthyCluster);
    handle_key(&mut state, KeyCode::Char('a'));
    assert_eq!(state.current_view(), ViewKind::Apps);
    handle_key(&mut state, KeyCode::Esc);
    assert_eq!(state.current_view(), ViewKind::Dashboard);
}

#[test]
fn test_navigation_app_detail_tabs() {
    let mut state = TuiState::with_test_data(TestScenario::HealthyCluster);
    handle_key(&mut state, KeyCode::Char('a'));
    handle_key(&mut state, KeyCode::Enter); // select first app
    assert!(matches!(state.current_view(), ViewKind::AppDetail(_)));
    handle_key(&mut state, KeyCode::Tab);   // next tab
    // verify tab index changed
}
```

---

## 11. Prior Art

### kubectl (Kubernetes CLI)

kubectl is the primary CLI for Kubernetes. It provides imperative and declarative resource management (`apply`, `get`, `describe`, `delete`, `exec`, `logs`). Strengths: comprehensive API coverage, well-documented, extensible via plugins. Weaknesses: no built-in TUI, no `plan` equivalent (limited `diff`), events expire after 1 hour, debugging requires multiple commands and external tools, `describe` output is verbose but poorly correlated.

Reference: [kubectl design](https://kubernetes.io/docs/reference/kubectl/)

**What we borrow:** The `apply` and `exec` interaction model. Operators familiar with `kubectl apply` and `kubectl exec` will find `relish apply` and `relish exec` immediately familiar.

**What we do differently:** Everything else. `relish apply --dry-run` replaces the blind `apply` workflow. `relish wtf` replaces the manual runbook-based diagnosis. `relish path` replaces the multi-tool connectivity debugging ritual. Events don't expire after 1 hour. There are no plugins to install.

### k9s (Kubernetes TUI)

k9s is a third-party terminal UI for Kubernetes. It provides a navigable view of cluster resources with keyboard shortcuts, log streaming, and shell access. Strengths: excellent TUI design, real-time updates, keyboard-driven workflow. Weaknesses: separate installation, version skew with kubectl, limited debugging (no trace, no wtf, no plan), relies on the Kubernetes API which lacks some data (no eBPF service maps, no integrated metrics).

Reference: [k9s architecture](https://github.com/derailed/k9s)

**What we borrow:** The navigation model (single-key view switching, drill-down with Enter, back with Esc), the app-centric default view, and the concept of making the TUI the primary operational interface.

**What we do differently:** The TUI is built into the same binary as the CLI and agent. There's no version skew. The TUI has access to data that k9s cannot show: eBPF service maps, Mayo metrics, Ketchup logs, Smoker fault status.

### stern (Multi-Pod Log Streaming)

stern is a third-party tool for multiplexing logs from multiple Kubernetes pods. Strengths: simple, effective multi-pod log streaming with colour-coded instance prefixes. Weaknesses: separate installation, no structured query support, no integration with events or metrics.

Reference: [stern GitHub](https://github.com/stern/stern)

**What we borrow:** The multiplexed log streaming model with per-instance colour coding.

**What we do differently:** `relish logs` is built in, supports structured field queries (`--json-field`), integrates with Ketchup for historical logs with configurable retention, and is available in both CLI and TUI modes.

### Terraform CLI (Plan/Apply)

Terraform pioneered the plan-before-apply workflow for infrastructure. `terraform plan` shows exactly what will change; `terraform apply` executes the plan. Strengths: the plan/apply model is one of the best ideas in infrastructure tooling. Weaknesses: Terraform is a separate tool for infrastructure provisioning, not container orchestration.

Reference: [Terraform CLI docs](https://developer.hashicorp.com/terraform/cli)

**What we borrow:** The entire plan/apply model. `relish apply --dry-run` is directly inspired by `terraform plan`. The output format (create/update/destroy with `+`/`~`/`-` prefixes) is intentionally similar. `relish plan` *(planned)* would also include scheduling decisions, which Terraform doesn't need but container orchestrators benefit from.

**What we do differently:** `relish plan` *(planned)* would also validate scheduling feasibility (sufficient resources, matching labels, node capacity). Kubernetes has nothing equivalent to `terraform plan`.

### Nomad CLI (HashiCorp)

Nomad's CLI provides `nomad plan` (change preview), `nomad alloc status` (allocation inspection), and `nomad alloc exec` (container exec). Strengths: the plan command and the single-binary deployment model. Weaknesses: no built-in TUI, no integrated log streaming, no connectivity debugging.

**What we borrow:** The single-binary philosophy and the plan command.

**What we do differently:** Built-in TUI, integrated log/event streaming, `path`, `wtf`, debug containers.

### lazydocker

lazydocker is a TUI for Docker that provides container, image, and volume management. Strengths: clean TUI design, useful for single-host Docker. Weaknesses: single-host only, no cluster awareness.

**What we borrow:** The idea that a TUI should be the default interface, not an afterthought.

---

## 12. Libraries & Dependencies

Relish is implemented in Rust. The following crates are used:

| Crate | Version | Purpose |
|-------|---------|---------|
| `clap` (derive) | 4.x | CLI argument parsing, subcommand dispatch, help generation |
| `ratatui` | 0.29.x | Terminal UI rendering framework (widgets, layouts, styles) |
| `crossterm` | 0.29.x | Cross-platform terminal manipulation (raw mode, events, colours, cursor) |
| `nucleo-matcher` | 0.3.x | Fuzzy matching for the TUI search view |
| `reqwest` | 0.13.x | HTTP/1.1 client with mTLS, connection pooling, streaming; built through `http_client::builder()` |
| `tokio` | 1.x | Async runtime for concurrent API calls, WebSocket streams, and TUI event loop |
| `tokio-tungstenite` | 0.28.x | WebSocket client for streaming logs, events, and exec sessions |
| `yaml_serde` | 0.10.x | YAML serialisation for `--output yaml` mode and Kubernetes import (the maintained successor to `serde_yaml`) |
| `serde` | 1.x | Serialisation/deserialisation for config, API responses, output |
| `serde_json` | 1.x | JSON formatting for `--output json` |
| `toml` | 1.x | TOML parsing for configuration files and `compile`/`lint`/`fmt` |
| `toml_edit` | 0.25.x | Comment-preserving edits for `fmt` |
| `pulldown-cmark` | 0.13.x | Markdown rendering for `relish manual` |
| `rust-embed` | 8.x | Embedding the manual and bundled source into the binary |
| `anyhow` | 1.x | Error handling with context |
| `thiserror` | 2.x | Typed error definitions for API client errors |
| `rustls` | 0.23.x | TLS implementation (used by reqwest) for mTLS client certs |
| `insta` | 1.x | Snapshot testing for TUI rendering (dev dependency) |

Release builds pin every dependency in `Cargo.lock`. Linux builds link glibc dynamically; a static musl build is planned ([#1774](https://github.com/reliaburger/reliaburger/issues/1774)).

---

## 13. Open Questions

### Plugin System for Custom Commands

Should Relish support user-defined commands via a plugin mechanism? Two approaches under consideration:

1. **External binary plugins** (kubectl model): Relish discovers executables named `relish-<name>` on `$PATH` and delegates `relish <name> ...` to them. Simple to implement, but breaks the single-binary philosophy and introduces version/compatibility concerns.

2. **Embedded scripting** (Wasm model): Relish loads `.wasm` plugins from a known directory and executes them in a sandboxed Wasm runtime with access to the API client. Maintains the hermetic binary property but adds complexity and a Wasm runtime dependency.

3. **No plugins:** The built-in command set is comprehensive enough. Custom automation is done via shell scripts that call `relish` with `--output json`. This is the current default position.

Decision deferred until user demand is clearer.

### Shell Completions

Shell completions are not yet implemented (there is no `relish completions` *(planned)* command). If added via `clap_complete`, the open questions would be:

- Should completions include dynamic values (app names, node names) fetched from the cluster API? This adds latency to tab completion but significantly improves usability.
- If yes, should completions be cached locally with a TTL (e.g., 60 seconds) to avoid per-keystroke API calls?
- How should completions behave when the cluster is unreachable (fall back to static completions only)?

Current leaning: implement dynamic completions with a 60-second cache and graceful fallback to static completions when offline.

### Remote TUI (SSH-Based)

Should Relish support running the TUI on a remote machine and forwarding the terminal over SSH? This is already possible (SSH naturally forwards terminal I/O), but there are optimisation questions:

- Should Relish detect SSH sessions and reduce rendering frequency to accommodate latency?
- Should there be a `relish serve-tui` *(planned)* mode that hosts a shared TUI session accessible by multiple operators (useful for incident response where multiple people want to see the same dashboard)?
- Should the TUI support a web-based rendering mode (e.g., via xterm.js) as an alternative to SSH? (Note: this overlaps with Brioche, the web UI.)

Current leaning: SSH works naturally. No special mode needed. Shared dashboards are Brioche's domain.

### Command Palette in TUI

The TUI includes a command palette (`:` key) that allows typing CLI commands directly within the TUI. Open questions:

- Should the command palette support the full CLI command set, or only a subset relevant to the current view?
- Should command palette results replace the current view, or open in a split pane?
- Should the command palette have its own history and autocomplete?

Current leaning: full command set with view replacement and history. Autocomplete deferred.

### Offline Mode

Should `relish compile`, `relish lint`, and `relish fmt` work entirely offline without any cluster context? Currently they do (they only parse local TOML files). But should `relish plan` *(planned)* support an offline mode with a cached cluster state snapshot? This would allow operators to preview changes while disconnected.

Current leaning: not for v1. `plan` requires live cluster state to be meaningful. A stale snapshot could produce misleading results.

### Multi-Cluster Support

Should Relish support managing multiple clusters from a single config file (similar to kubectl contexts)? If so:

- Config syntax: `[clusters.prod]`, `[clusters.staging]` sections?
- Switching: `relish context use prod` *(planned)* or `--cluster prod` flag?
- TUI: cluster selector in the dashboard header?

Current leaning: multiple `[clusters.*]` sections with `--cluster <name>` flag and a `relish context` *(planned)* subcommand. TUI cluster switching via `:context <name>` command palette.
