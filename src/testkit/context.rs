//! What a test case is handed.
//!
//! The context is the only way a case touches the cluster: a `BunClient`
//! pointed at a node, and a namespace of its own. Production runners use
//! server-owned leases for apps and namespaces and exact receipts for chaos
//! faults. Cleanup is attempted after every case and reported separately as
//! confirmed, failed or unknown. Other resource kinds still need explicit
//! ownership support; a namespace prefix alone does not provide that support.

use std::time::Duration;

use crate::bun::agent::InstanceStatus;
use crate::bun::capabilities::ClusterCapabilities;
use crate::relish::client::BunClient;
use crate::testkit::deadline::Deadline;
use crate::testkit::report::{
    CapturedEvent, CapturedInstance, CaseStep, CleanupOutcome, FailureState, MAX_CAPTURED_APPS,
    MAX_CAPTURED_EVENTS, MAX_CAPTURED_STEPS,
};

/// Prefix for every namespace the test runner creates.
///
/// The safety net for running against a real cluster: teardown only ever
/// touches namespaces it made, and they are recognisable at a glance in
/// `relish status` if something does leak.
pub const TEST_NAMESPACE_PREFIX: &str = "rbtest";

/// Where `bun` is installed on a cluster node.
///
/// `relish dev` installs the binary here (`/usr/local/bin`), and `testapp` is
/// a `bun` subcommand, so this is how the harness launches the test workload
/// on a process-runtime cluster without shipping a separate binary or image.
pub const BUN_BINARY_PATH: &str = "/usr/local/bin/bun";

/// Immutable multi-architecture OCI workload for container-profile cases.
///
/// This is the official BusyBox 1.37.0 OCI index, resolved on 28 July 2026.
/// The index contains both `linux/amd64` and `linux/arm64`; pinning the index
/// rather than a tag makes runc and Apple Container execute identical content
/// on repeated acceptance runs.
pub const PINNED_TEST_WORKLOAD_IMAGE: &str = "public.ecr.aws/docker/library/busybox@sha256:9532d8c39891ca2ecde4d30d7710e01fb739c87a8b9299685c63704296b16028";

/// Shell prefix that makes a container fixture's PID 1 exit on SIGTERM.
///
/// The kernel drops any signal PID 1 has no handler for, and neither
/// `busybox sleep` nor `busybox httpd` installs one. Run bare, each fixture
/// sat out Bun's full stop grace (ten seconds) on every lease cleanup.
pub(crate) const SIGTERM_TRAP: &str = "trap 'kill $! 2>/dev/null; exit 0' TERM; ";

/// Wrap `script` for `/bin/sh -c` so a SIGTERM stops it at once.
///
/// The script's last command runs in the background under a waiting shell,
/// because a trapped signal interrupts `wait` but not a foreground child.
/// The result has no `"` or `\`, so it embeds in a TOML basic string as is.
fn exit_on_sigterm(script: &str) -> String {
    format!("{SIGTERM_TRAP}{script} & wait")
}

/// How the runner reaches a peer node's own API.
///
/// Some reads are node-local (`/v1/status` lists only that node's
/// instances), so cases fan out to every node. From inside the cluster each
/// node's advertised API address works. From a laptop behind a quickstart's
/// port forwards it doesn't: the host reaches node 1's forwarded port and
/// nothing else, so peers go through the entry node's relay instead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PeerRoute {
    /// Each node at its advertised API endpoint.
    #[default]
    Direct,
    /// Each peer through the entry node's `/v1/nodes/{node}/relay`.
    Relay,
}

impl PeerRoute {
    /// Pick the route once per run, by asking each peer's `/v1/health` both
    /// ways.
    ///
    /// Direct unless some peer fails directly but answers through the relay.
    /// A peer that answers neither way is down, which says nothing about the
    /// route. A cluster the caller can reach stays direct: one hop, and it
    /// still reaches a node that gossip has forgotten.
    pub async fn detect(client: &BunClient, entry_node: &str) -> Self {
        let Ok(nodes) = client.nodes().await else {
            return Self::Direct;
        };
        // The listing also shows members gossip has declared dead. Probing
        // one usually costs both timeouts and decides nothing.
        let peers = nodes
            .iter()
            .filter(|node| node.node_id != entry_node && !node.is_down());
        for node in peers {
            if answers_health(client.for_node(node)).await {
                continue;
            }
            if answers_health(client.via_node(&node.node_id)).await {
                return Self::Relay;
            }
        }
        Self::Direct
    }
}

async fn answers_health(client: Result<BunClient, crate::relish::RelishError>) -> bool {
    match client {
        Ok(client) => client.health().await.is_ok(),
        Err(_) => false,
    }
}

/// One test case's handle on the cluster.
#[derive(Clone)]
pub struct TestContext {
    pub client: BunClient,
    /// This case's own namespace, e.g. `rbtest-4f2a91-03`.
    pub namespace: String,
    /// Server-owned app/resource lease. Production runners always set this;
    /// `None` remains only for focused unit tests of the runner itself.
    pub(crate) lease_id: Option<String>,
    /// Exact chaos faults owned by this case. The runner retains a clone so a
    /// timed-out or panicking body cannot lose reversal ownership.
    pub(crate) chaos_guard: crate::testkit::chaos::ChaosGuard,
    pub capabilities: ClusterCapabilities,
    /// Per-case budget, from `--timeout`. Poll loops measure against it so a
    /// case fails with a useful message rather than being killed from
    /// outside with none.
    pub timeout: Duration,
    /// One absolute case deadline. Poll helpers must not start fresh budgets.
    pub deadline: Deadline,
    /// How [`Self::node_clients`] reaches peer nodes.
    pub peer_route: PeerRoute,
    /// What the case is waiting for and which named steps it has run, for a
    /// failure report.
    pub(crate) trace: CaseTrace,
    /// The case's second namespace and its lease, when the case asked for
    /// one ([`TestCase::peer_namespace`](super::registry::TestCase)).
    pub(crate) peer: Option<PeerNamespace>,
}

/// A case's second namespace, `<namespace>-peer`, owned by its own lease.
#[derive(Debug, Clone)]
pub(crate) struct PeerNamespace {
    pub(crate) namespace: String,
    /// `None` only in runner unit tests without a lease server.
    pub(crate) lease_id: Option<String>,
}

/// What a case has been doing, kept so a failure can say where it was.
///
/// Two things live here. The wait note: a poll helper gives up on the same
/// deadline the runner enforces, so the runner usually cancels the body
/// before the helper's own message comes back; the helper writes that
/// message here on every poll instead, and the runner adds it to the
/// timeout. And the named steps (#2131): each helper and
/// [`TestContext::step`] opens a step when it starts and closes it when it
/// ends, so a step the runner cancelled stays open and names where the case
/// was stuck. Clones share one trace.
#[derive(Clone)]
pub(crate) struct CaseTrace(std::sync::Arc<tokio::sync::Mutex<TraceState>>);

struct TraceState {
    origin: std::time::Instant,
    wait_note: Option<String>,
    /// Steps oldest first, each with the sequence number that closes it.
    steps: std::collections::VecDeque<(u64, CaseStep)>,
    next_step: u64,
    /// Applications the case applied, in first-applied order.
    apps: Vec<String>,
}

impl Default for CaseTrace {
    fn default() -> Self {
        Self(std::sync::Arc::new(tokio::sync::Mutex::new(TraceState {
            origin: std::time::Instant::now(),
            wait_note: None,
            steps: std::collections::VecDeque::new(),
            next_step: 0,
            apps: Vec::new(),
        })))
    }
}

/// What a [`CaseTrace`] holds when the runner reads it after a failure.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TraceSnapshot {
    /// The newest step still open, else the last one the case finished.
    pub step: Option<String>,
    /// Whether [`Self::step`] was still open, which is where a cancelled case was.
    pub step_open: bool,
    pub steps: Vec<CaseStep>,
    pub apps: Vec<String>,
}

impl CaseTrace {
    /// Replace the wait note with the current wait's state.
    pub(crate) async fn record_wait(&self, note: String) {
        self.0.lock().await.wait_note = Some(note);
    }

    /// Forget the wait note once its wait is over.
    pub(crate) async fn clear_wait(&self) {
        self.0.lock().await.wait_note = None;
    }

    /// The note left by a wait that never finished, if any.
    pub(crate) async fn take_wait(&self) -> Option<String> {
        self.0.lock().await.wait_note.take()
    }

    /// Open a named step; [`Self::end_step`] with the returned number closes it.
    pub(crate) async fn begin_step(&self, name: &str) -> u64 {
        let mut state = self.0.lock().await;
        let sequence = state.next_step;
        state.next_step += 1;
        let started_after_ms = millis(state.origin.elapsed());
        state.steps.push_back((
            sequence,
            CaseStep {
                name: name.to_string(),
                started_after_ms,
                duration_ms: None,
            },
        ));
        // Keep the newest steps, since the last ones are where a failure
        // happened, and drop finished ones first: a step still open encloses
        // the ones a polling loop keeps starting inside it.
        while state.steps.len() > MAX_CAPTURED_STEPS {
            let finished = state
                .steps
                .iter()
                .position(|(_, step)| step.duration_ms.is_some());
            match finished {
                Some(index) => state.steps.remove(index),
                None => state.steps.pop_front(),
            };
        }
        sequence
    }

    /// Close the step `sequence` opened, recording how long it took.
    pub(crate) async fn end_step(&self, sequence: u64) {
        let mut state = self.0.lock().await;
        let now = millis(state.origin.elapsed());
        if let Some((_, step)) = state.steps.iter_mut().find(|(id, _)| *id == sequence) {
            step.duration_ms = Some(now.saturating_sub(step.started_after_ms));
        }
    }

    /// Remember that the case applied `app`.
    pub(crate) async fn note_app(&self, app: &str) {
        let mut state = self.0.lock().await;
        if !state.apps.iter().any(|known| known == app) {
            state.apps.push(app.to_string());
        }
    }

    /// The steps and applications recorded so far.
    pub(crate) async fn snapshot(&self) -> TraceSnapshot {
        let state = self.0.lock().await;
        let open = state
            .steps
            .iter()
            .rev()
            .find(|(_, step)| step.duration_ms.is_none());
        let (step, step_open) = match open {
            Some((_, step)) => (Some(step.name.clone()), true),
            None => (state.steps.back().map(|(_, step)| step.name.clone()), false),
        };
        TraceSnapshot {
            step,
            step_open,
            steps: state.steps.iter().map(|(_, step)| step.clone()).collect(),
            apps: state.apps.clone(),
        }
    }
}

fn millis(duration: Duration) -> u64 {
    duration.as_millis().try_into().unwrap_or(u64::MAX)
}

/// The longest the test kit waits for one exec into a workload. Well under
/// a case's budget, so a wedged exec leaves time to report it (#2128).
const WORKLOAD_EXEC_BOUND: Duration = Duration::from_secs(60);

/// The longest one round of a wait's status reads may take. A read held
/// on a dead pooled connection otherwise waits out the client's 300 s
/// request timeout, which is a whole case (#2128). Dropping it closes that
/// connection, so the next round asks on a fresh one.
const POLL_ROUND_BOUND: Duration = Duration::from_secs(10);

/// How much sooner than the test kit's wait the agent is asked to give up,
/// so its named `504` crosses the network before the test kit stops waiting.
const EXEC_ANSWER_MARGIN: Duration = Duration::from_secs(5);

/// How much of the case's deadline an exec leaves unspent, so its own
/// timeout, not the runner's anonymous one, is what the case reports.
const EXEC_DEADLINE_RESERVE: Duration = Duration::from_secs(1);

/// Why one exec into a workload failed.
enum ExecFailure {
    /// A server on the way answered `504`: the agent's exec deadline, or a
    /// relay's, fired. Carries the answer's body.
    ServerTimedOut(String),
    /// Nothing answered within the test kit's own wait.
    NoAnswer(Duration),
    /// Any other failure, as the client reported it.
    Failed(String),
}

impl ExecFailure {
    /// The case's failure reason, naming the step, app and node.
    fn describe(&self, step: &str, namespace: &str, app: &str, node: &str) -> String {
        match self {
            ExecFailure::ServerTimedOut(body) => {
                format!("{step}: exec in {namespace}/{app} timed out on node {node}: {body}")
            }
            ExecFailure::NoAnswer(wait) => format!(
                "{step}: exec in {namespace}/{app} timed out on node {node}: \
                 no answer within {} s",
                wait.as_secs()
            ),
            ExecFailure::Failed(error) => {
                format!("{step}: exec in {namespace}/{app} failed on node {node}: {error}")
            }
        }
    }
}

impl TestContext {
    /// Inspect the actual owning node, since the entry node may not run this app.
    ///
    /// The exec gets its own bound, [`WORKLOAD_EXEC_BOUND`] or less when the
    /// case has less left, so a wedged exec fails naming the app and node
    /// instead of spending the whole case budget silently (#2128).
    pub async fn exec_in_workload(&self, app: &str, command: &[String]) -> Result<String, String> {
        let step = format!("exec in {app}");
        self.step(&step, async {
            let (node, client) = self.node_running(app).await?;
            self.bounded_exec(&client, app, command)
                .await
                .map_err(|failure| {
                    failure.describe("inspect workload contents", &self.namespace, app, &node)
                })
        })
        .await?
    }

    /// The first node, in [`Self::node_clients`] order, that runs a
    /// `running` instance of `app` in this namespace, with a client for its
    /// API.
    ///
    /// A node's `POST /v1/exec` only runs a command in its own instances,
    /// and answers `404` for an app that runs elsewhere. So an exec goes to
    /// the node this names, never straight to the entry node: that worked
    /// only while the scheduler put the app there (#2755). The search runs
    /// under the case deadline.
    pub async fn node_running(&self, app: &str) -> Result<(String, BunClient), String> {
        let search = async {
            for (node, client) in self.node_clients().await? {
                let instances = client
                    .status()
                    .await
                    .map_err(|error| format!("could not inspect node {node}: {error}"))?;
                if instances.iter().any(|instance| {
                    instance.app_name == app
                        && instance.namespace == self.namespace
                        && instance.is_ready()
                }) {
                    return Ok((node, client));
                }
            }
            Err(format!(
                "no running instance of {}/{app} found",
                self.namespace
            ))
        };
        self.deadline
            .run(&format!("find the node running {app}"), search)
            .await
            .map_err(|error| error.to_string())?
    }

    /// Run `command` in `app`'s instance on `node`, through `client`, under
    /// the same bound as [`Self::exec_in_workload`]. For a case that chose
    /// the node itself; `purpose` names what the exec was for in a failure.
    pub async fn exec_on_node(
        &self,
        purpose: &str,
        node: &str,
        client: &BunClient,
        app: &str,
        command: &[String],
    ) -> Result<String, String> {
        let step = format!("exec in {app} on {node}");
        self.step(&step, async {
            self.bounded_exec(client, app, command)
                .await
                .map_err(|failure| failure.describe(purpose, &self.namespace, app, node))
        })
        .await?
    }

    /// Run one named step of the case under the case deadline.
    ///
    /// The name stays in the case's trace while the step runs, so a case
    /// that fails, or that the runner cancels at its deadline, inside the
    /// step reports which one it was in (#2131). A step that runs out of
    /// deadline itself stays open for the same reason. Name steps for what
    /// they wait on: "stage pinned runnable image", "exec in web".
    pub async fn step<T, F>(&self, name: &str, future: F) -> Result<T, String>
    where
        F: std::future::Future<Output = T>,
    {
        let sequence = self.trace.begin_step(name).await;
        let output = self
            .deadline
            .run(name, future)
            .await
            .map_err(|error| error.to_string())?;
        self.trace.end_step(sequence).await;
        Ok(output)
    }

    /// Run one round of a wait's reads under [`POLL_ROUND_BOUND`], or a
    /// quarter of what the case has left when that's less, so a read that
    /// never answers leaves time to ask again. A round that runs out says
    /// so, for the wait's note.
    async fn poll_round<T, F>(&self, round: F) -> Result<T, String>
    where
        F: std::future::Future<Output = Result<T, String>>,
    {
        let bound = POLL_ROUND_BOUND.min(self.deadline.remaining() / 4);
        tokio::time::timeout(bound, round)
            .await
            .unwrap_or_else(|_| {
                Err(format!(
                    "a status read did not answer within {} ms",
                    bound.as_millis()
                ))
            })
    }

    /// Run one exec on `client` under the test kit's exec bound, asking the
    /// agent to give up [`EXEC_ANSWER_MARGIN`] sooner so its answer arrives
    /// while we're still listening.
    async fn bounded_exec(
        &self,
        client: &BunClient,
        app: &str,
        command: &[String],
    ) -> Result<String, ExecFailure> {
        let wait = WORKLOAD_EXEC_BOUND.min(
            self.deadline
                .remaining()
                .saturating_sub(EXEC_DEADLINE_RESERVE),
        );
        let asked = wait
            .saturating_sub(EXEC_ANSWER_MARGIN)
            .max(Duration::from_secs(1));
        let exec = client.exec_with_timeout(app, &self.namespace, command, Some(asked));
        match tokio::time::timeout(wait, exec).await {
            Ok(Ok(answer)) => Ok(answer.output),
            Ok(Err(crate::relish::RelishError::ApiError { status: 504, body })) => {
                Err(ExecFailure::ServerTimedOut(body))
            }
            Ok(Err(error)) => Err(ExecFailure::Failed(error.to_string())),
            Err(_) => Err(ExecFailure::NoAnswer(wait)),
        }
    }

    /// Build a bounded HTTP client for workloads, without cluster credentials.
    ///
    /// Workload requests must never use the authenticated Bun API client.
    /// Redirects and ambient proxies are disabled to keep probes on their target.
    pub fn workload_http_client(&self) -> Result<reqwest::Client, String> {
        self.client
            .workload_http_builder()?
            .build()
            .map_err(|error| format!("could not create workload HTTP client: {error}"))
    }

    /// Build a namespace name for case number `seq` of run `run_id`.
    pub fn namespace_for(run_id: &str, seq: usize) -> String {
        format!("{TEST_NAMESPACE_PREFIX}-{run_id}-{seq:02}")
    }

    /// The case's second namespace, for a case that asked for one: the same
    /// connection, deadline and fault ownership, applying under the peer's
    /// own lease. `None` for every other case, and for the peer itself.
    pub fn peer(&self) -> Option<TestContext> {
        let peer = self.peer.as_ref()?;
        Some(TestContext {
            namespace: peer.namespace.clone(),
            lease_id: peer.lease_id.clone(),
            peer: None,
            ..self.clone()
        })
    }

    /// Whether `namespace` was created by the test runner.
    ///
    /// Teardown consults this before stopping anything. A bug that pointed
    /// teardown at an operator's namespace would be the worst thing this
    /// tool could do, so the check is explicit rather than implied by how
    /// the name was built.
    pub fn is_test_namespace(namespace: &str) -> bool {
        namespace
            .strip_prefix(TEST_NAMESPACE_PREFIX)
            .is_some_and(|rest| rest.starts_with('-'))
    }

    /// Apply a TOML app config into this test's cluster.
    ///
    /// The case is responsible for putting its work in [`Self::namespace`] —
    /// [`Self::testapp_spec`] does this for you; a hand-written spec must set
    /// `namespace` itself, or teardown won't find it.
    pub async fn apply(&self, toml: &str) -> Result<(), String> {
        let config = crate::config::Config::parse(toml)
            .map_err(|error| format!("config does not parse: {error}"))?;
        let node_jobs = self
            .lease_id
            .as_deref()
            .is_some_and(crate::testkit::lease::is_node_job_lease);
        let lease_compatible = config.permission.is_empty()
            && config.build.is_empty()
            && if node_jobs {
                !config.job.is_empty() && config.app.is_empty() && config.namespace.is_empty()
            } else {
                config.job.is_empty() && (!config.app.is_empty() || !config.namespace.is_empty())
            };
        let names: Vec<&String> = config.app.keys().chain(config.job.keys()).collect();
        for name in &names {
            self.trace.note_app(name).await;
        }
        let step = self
            .trace
            .begin_step(&format!(
                "apply {}",
                names
                    .iter()
                    .map(|name| name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
            .await;
        let result = match &self.lease_id {
            Some(lease_id) if lease_compatible => {
                self.client.apply_with_lease(&config, lease_id).await
            }
            Some(_) => {
                return Err(
                    "test lease refuses unsupported or empty manifests for its resource scope"
                        .to_string(),
                );
            }
            None => self.client.apply(&config).await,
        };
        self.trace.end_step(step).await;
        result
            .map(|_| ())
            .map_err(|error| format!("apply failed: {error}"))
    }

    /// Fault owner shared with the runner's unconditional teardown path.
    pub fn chaos(&self) -> &crate::testkit::chaos::ChaosGuard {
        &self.chaos_guard
    }

    /// The client that injects and later reverses a node fault aimed at the
    /// node `node_client` reaches.
    ///
    /// Directly, that is the target's own API. Through the relay it is the
    /// entry node: the relay forwards no fault requests, but Bun routes a
    /// node fault, and its reversal, to the `target_node` it names.
    pub fn fault_owner(&self, node_client: BunClient) -> BunClient {
        match self.peer_route {
            PeerRoute::Direct => node_client,
            PeerRoute::Relay => self.client.clone(),
        }
    }

    /// Wait until `app` has at least `replicas` instances in the `running`
    /// state *on this node*, or fail at the context deadline.
    ///
    /// This is the node-local view. For an app whose replicas spread across a
    /// cluster, use [`Self::wait_running_cluster`] — `/v1/status` only ever
    /// reports the instances the queried node runs.
    pub async fn wait_running(&self, app: &str, replicas: u32) -> Result<(), String> {
        self.wait_for(
            app,
            &format!("{replicas} running replica(s)"),
            |instances| instances.iter().filter(|i| i.is_ready()).count() as u32 >= replicas,
        )
        .await
    }

    /// A TOML app spec that runs the `testapp` workload in this test's
    /// namespace.
    ///
    /// The workload is the `testapp` server embedded in `bun` itself, launched
    /// as an `exec` app — every node already has `bun` at [`BUN_BINARY_PATH`],
    /// so no container image is needed. Cases built on this must therefore
    /// require
    /// [`Capability::ProcessRuntime`](crate::bun::capabilities::Capability::ProcessRuntime),
    /// and the node's `[process_workloads] allowed_binaries` must name
    /// [`BUN_BINARY_PATH`].
    ///
    /// `mode` is a `testapp` mode string (`"healthy"`, `"unhealthy-after"`,
    /// `"hang"`, `"exit-after"`, `"slow"`, `"alloc"`). The port is derived
    /// from the app name so two apps in one case don't fight over a socket —
    /// but `testapp` binds a *fixed* port, so more than one replica only
    /// coexists on distinct nodes; multi-replica cases must also require
    /// `MultiNode`.
    pub fn testapp_spec(&self, app: &str, mode: &str, replicas: u32) -> String {
        self.testapp_spec_args(app, mode, replicas, &[])
    }

    /// [`Self::testapp_spec`] with extra `testapp` flags, e.g.
    /// `&["--count", "3"]` for `unhealthy-after` or `&["--delay", "500"]` for
    /// `slow`.
    pub fn testapp_spec_args(
        &self,
        app: &str,
        mode: &str,
        replicas: u32,
        extra: &[&str],
    ) -> String {
        let port = testapp_port(app);
        let mut argv: Vec<String> = vec![
            "testapp".to_string(),
            "--mode".to_string(),
            mode.to_string(),
            "--port".to_string(),
            port.to_string(),
        ];
        argv.extend(extra.iter().map(|arg| arg.to_string()));
        let command = argv
            .iter()
            .map(|arg| format!("\"{arg}\""))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "[app.{app}]\n\
             exec = \"{BUN_BINARY_PATH}\"\n\
             command = [{command}]\n\
             port = {port}\n\
             replicas = {replicas}\n\
             namespace = \"{ns}\"\n\
             \n\
             [app.{app}.health]\n\
             path = \"/\"\n\
             interval = 1\n\
             timeout = 1\n\
             threshold_unhealthy = 3\n\
             threshold_healthy = 1\n\
             restart_after = 3\n",
            ns = self.namespace,
        )
    }

    /// TOML for a run-to-completion job in this test's namespace, running
    /// `command` as a host process: its first element is the binary, the
    /// rest its arguments. Jobs take the common job lifecycle, whose task
    /// runners start host commands on any node but need runc for images.
    ///
    /// `JobSpec` has no `retries` field, so retry-count is not something a case
    /// can configure; the run's default attempts apply.
    pub fn process_job_spec(&self, job: &str, command: &[&str]) -> String {
        let (binary, arguments) = command.split_first().unwrap_or((&"/bin/true", &[]));
        let argv = arguments
            .iter()
            .map(|arg| format!("\"{arg}\""))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "[job.{job}]\n\
             runtime = \"process\"\n\
             exec = \"{binary}\"\n\
             command = [{argv}]\n\
             namespace = \"{ns}\"\n",
            ns = self.namespace,
        )
    }

    /// A TOML spec for an idle container workload in this test's namespace.
    ///
    /// Runs the digest-pinned multi-architecture test workload doing nothing
    /// but staying up, so a case can `exec` into it. This is the workload for
    /// volume and firewall-source cases. No health check, so it reaches
    /// Running as soon as the container starts. Needs
    /// [`Capability::ContainerRuntime`](crate::bun::capabilities::Capability::ContainerRuntime).
    pub fn container_idle_spec(&self, app: &str) -> String {
        format!(
            "[app.{app}]\n\
             image = \"{PINNED_TEST_WORKLOAD_IMAGE}\"\n\
             command = [\"/bin/sh\", \"-c\", \"{script}\"]\n\
             namespace = \"{ns}\"\n",
            script = exit_on_sigterm("/bin/busybox sleep infinity"),
            ns = self.namespace,
        )
    }

    /// A TOML spec for an HTTP container workload in this test's namespace.
    ///
    /// Creates a known response file and serves it with the pinned workload's
    /// HTTP server. Neither the executable nor its content depends on image
    /// defaults. This is the ingress/firewall fixture; its port derives from
    /// the app name.
    pub fn container_http_spec(&self, app: &str, replicas: u32) -> String {
        let port = testapp_port(app);
        format!(
            "[app.{app}]\n\
             image = \"{PINNED_TEST_WORKLOAD_IMAGE}\"\n\
             command = [\"/bin/sh\", \"-c\", \"{script}\"]\n\
             port = {port}\n\
             replicas = {replicas}\n\
             namespace = \"{ns}\"\n\
             \n\
             [app.{app}.health]\n\
             path = \"/hostname\"\n\
             interval = 2\n\
             timeout = 2\n\
             threshold_unhealthy = 3\n\
             threshold_healthy = 1\n",
            script = container_http_script(port, 0),
            ns = self.namespace,
        )
    }

    /// The port [`container_http_spec`](Self::container_http_spec) derives for
    /// `app` — so a case can build a URL to it.
    pub fn container_port(&self, app: &str) -> u16 {
        testapp_port(app)
    }

    /// A `BunClient` for every node in the cluster, paired with its node id.
    ///
    /// `/v1/status` is node-local, so a case that reasons about cluster-wide
    /// placement fans out with this. The entry node is the connection the run
    /// already has. Peers go by [`Self::peer_route`]: directly, where each must
    /// supply its own resolved API endpoint, or through the entry node's relay.
    /// Missing evidence fails collection; it never guesses a port or silently
    /// omits a node. The entry client's credentials and CA are reused.
    pub async fn node_clients(&self) -> Result<Vec<(String, BunClient)>, String> {
        if self
            .lease_id
            .as_deref()
            .is_some_and(crate::testkit::lease::is_node_job_lease)
        {
            return Ok(vec![("local".to_string(), self.client.clone())]);
        }
        let nodes = self
            .client
            .nodes()
            .await
            .map_err(|error| format!("could not list nodes: {error}"))?;
        if nodes.is_empty() {
            return Ok(vec![("local".to_string(), self.client.clone())]);
        }
        // The listing shows members gossip has declared dead, which run
        // nothing the cluster counts and may not answer at all.
        nodes
            .into_iter()
            .filter(|node| !node.is_down())
            .map(|node| {
                let client = if node.node_id == self.capabilities.node_id {
                    Ok(self.client.clone())
                } else {
                    match self.peer_route {
                        PeerRoute::Direct => self.client.for_node(&node),
                        PeerRoute::Relay => self.client.via_node(&node.node_id),
                    }
                }
                .map_err(|error| error.to_string())?;
                Ok((node.node_id, client))
            })
            .collect()
    }

    /// Every instance of `app` in this namespace, gathered across all nodes.
    pub async fn cluster_instances(&self, app: &str) -> Result<Vec<InstanceStatus>, String> {
        self.deadline
            .run("cluster instance collection", async {
                let mut all = Vec::new();
                for (node, client) in self.node_clients().await? {
                    let statuses = client
                        .status()
                        .await
                        .map_err(|error| format!("could not inspect node {node}: {error}"))?;
                    all.extend(statuses.into_iter().filter(|instance| {
                        instance.app_name == app && instance.namespace == self.namespace
                    }));
                }
                Ok(all)
            })
            .await
            .map_err(|error| error.to_string())?
    }

    async fn namespace_instances(&self) -> Result<Vec<InstanceStatus>, String> {
        let mut all = Vec::new();
        for (node, client) in self.node_clients().await? {
            let statuses = client
                .status()
                .await
                .map_err(|error| format!("could not inspect cleanup on node {node}: {error}"))?;
            all.extend(statuses.into_iter().filter(|instance| {
                instance.namespace == self.namespace && !Self::is_finished_run(instance)
            }));
        }
        Ok(all)
    }

    /// A job run that has finished is retained history, not a live
    /// workload: the cluster keeps its record for `relish batch` until
    /// pruning, after its lease's cleanup has stopped it.
    fn is_finished_run(instance: &InstanceStatus) -> bool {
        instance.id.starts_with("run-")
            && matches!(instance.state.as_str(), "stopped" | "failed" | "cancelled")
    }

    /// Wait until `app` has at least `replicas` running instances *anywhere in
    /// the cluster*, or fail at the deadline.
    pub async fn wait_running_cluster(&self, app: &str, replicas: u32) -> Result<(), String> {
        self.wait_for_cluster(
            app,
            &format!("{replicas} running replica(s)"),
            |instances| instances.iter().filter(|i| i.is_ready()).count() as u32 >= replicas,
        )
        .await
    }

    /// Like [`Self::wait_for`] but over the whole cluster's instances of
    /// `app`, for cases whose one replica may land on any node.
    pub async fn wait_for_cluster<F>(
        &self,
        app: &str,
        what: &str,
        predicate: F,
    ) -> Result<(), String>
    where
        F: Fn(&[InstanceStatus]) -> bool,
    {
        let step = self
            .trace
            .begin_step(&format!("wait for {app} to reach {what} cluster-wide"))
            .await;
        let mut last: Vec<InstanceStatus> = Vec::new();
        loop {
            let last_error = match self.poll_round(self.cluster_instances(app)).await {
                Ok(instances) => {
                    last = instances;
                    if predicate(&last) {
                        self.trace.clear_wait().await;
                        self.trace.end_step(step).await;
                        return Ok(());
                    }
                    None
                }
                Err(error) => Some(error),
            };
            let seen: Vec<&str> = last.iter().map(|i| i.state.as_str()).collect();
            let waiting = format!(
                "waiting for {app} to reach {what} cluster-wide; \
                 last saw {} instance(s): {seen:?}; last query error: {last_error:?}",
                last.len()
            );
            if self.deadline.remaining().is_zero() {
                return Err(format!("timed out after {:?} {waiting}", self.timeout));
            }
            self.trace.record_wait(waiting.clone()).await;
            tokio::time::sleep(Duration::from_millis(500).min(self.deadline.remaining())).await;
            // A round started with nothing left only reports the deadline,
            // which would replace the note saying what the last round saw.
            if self.deadline.remaining().is_zero() {
                return Err(format!("timed out after {:?} {waiting}", self.timeout));
            }
        }
    }

    /// Poll the cluster's job runs (`/v1/jobs?cluster=true`) until
    /// `predicate` holds for `job`'s rows in this test's namespace.
    ///
    /// Jobs run through the common job lifecycle, so their runs are cluster
    /// records the leader keeps, not instances in any one node's status.
    pub async fn wait_for_job_runs<F>(
        &self,
        job: &str,
        what: &str,
        predicate: F,
    ) -> Result<(), String>
    where
        F: Fn(&[crate::bun::agent::JobStatus]) -> bool,
    {
        let step = self
            .trace
            .begin_step(&format!("wait for job {job} to reach {what}"))
            .await;
        let mut last: Vec<crate::bun::agent::JobStatus> = Vec::new();
        loop {
            let last_error = match self.client.jobs().await {
                Ok(view) => {
                    last = view
                        .jobs
                        .into_iter()
                        .map(|tagged| tagged.row)
                        .filter(|row| row.name == job && row.namespace == self.namespace)
                        .collect();
                    if predicate(&last) {
                        self.trace.clear_wait().await;
                        self.trace.end_step(step).await;
                        return Ok(());
                    }
                    None
                }
                Err(error) => Some(error.to_string()),
            };
            let seen: Vec<&str> = last.iter().map(|row| row.state.as_str()).collect();
            let waiting = format!(
                "waiting for job {job} to reach {what}; last saw {} row(s): {seen:?}; \
                 last query error: {last_error:?}",
                last.len()
            );
            if self.deadline.remaining().is_zero() {
                return Err(format!("timed out after {:?} {waiting}", self.timeout));
            }
            // The listing shows a cron definition as a `scheduled` row, so no
            // row at all means the definition is gone or has no `cron`: say
            // which, and what its deployment and lease say (#1527).
            let waiting = if last.is_empty() {
                format!("{waiting}; {}", self.missing_job_note(job).await)
            } else {
                waiting
            };
            self.trace.record_wait(waiting).await;
            tokio::time::sleep(Duration::from_millis(500).min(self.deadline.remaining())).await;
        }
    }

    /// Why `job` may have no row in the jobs listing: what the server says
    /// of its definition, of the deployment that applied it, and of this
    /// case's lease. Each read gets two seconds, and one that fails says so.
    async fn missing_job_note(&self, job: &str) -> String {
        let budget = Duration::from_secs(2).min(self.deadline.remaining());
        let definition = match tokio::time::timeout(budget, self.client.job_summaries(true)).await {
            Ok(Ok(view)) => job_definition_note(&view, job, &self.namespace),
            Ok(Err(error)) => format!("definitions unreadable: {error}"),
            Err(_) => "definitions unreadable: timed out".to_string(),
        };
        let deployment = match tokio::time::timeout(budget, self.client.deploy_operations()).await {
            Ok(Ok(snapshot)) => deployment_note(&snapshot, job, &self.namespace),
            Ok(Err(error)) => format!("deployments unreadable: {error}"),
            Err(_) => "deployments unreadable: timed out".to_string(),
        };
        let Some(lease_id) = &self.lease_id else {
            return format!("{definition}; {deployment}; no lease");
        };
        let lease = match tokio::time::timeout(budget, self.client.test_lease(lease_id)).await {
            Ok(result) => lease_note(lease_id, result, crate::testkit::lease::now_unix_millis()),
            Err(_) => format!("lease {lease_id} unreadable: timed out"),
        };
        format!("{definition}; {deployment}; {lease}")
    }

    /// The declared Pickle origin, including its actual scheme and bound port.
    pub fn registry_base(&self) -> Result<String, String> {
        self.service_endpoint(
            self.capabilities.service_endpoints.registry.as_deref(),
            "registry",
        )
        .map(|url| url.as_str().trim_end_matches('/').to_string())
    }

    /// Select an explicitly declared ingress listener, preferring HTTP when
    /// both protocols are available. No native port is inferred from the API.
    pub fn ingress_endpoint(&self) -> Result<url::Url, String> {
        let endpoints = &self.capabilities.service_endpoints;
        self.service_endpoint(
            endpoints
                .ingress_http
                .as_deref()
                .or(endpoints.ingress_https.as_deref()),
            "ingress",
        )
    }

    fn service_endpoint(&self, declared: Option<&str>, service: &str) -> Result<url::Url, String> {
        let declared = declared.ok_or_else(|| {
            format!(
                "{service} endpoint is not declared; managed clusters need an explicit host forward"
            )
        })?;
        let mut endpoint = url::Url::parse(declared)
            .map_err(|error| format!("invalid {service} endpoint: {error}"))?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || endpoint.path() != "/"
            || endpoint.port_or_known_default() == Some(0)
        {
            return Err(format!("invalid {service} origin"));
        }
        let api = url::Url::parse(self.client.base_url()).map_err(|error| error.to_string())?;
        let address = match endpoint.host() {
            Some(url::Host::Ipv4(address)) => Some(std::net::IpAddr::V4(address)),
            Some(url::Host::Ipv6(address)) => Some(std::net::IpAddr::V6(address)),
            _ => None,
        };
        if address.is_some_and(|address| address.is_unspecified()) {
            endpoint
                .set_host(api.host_str())
                .map_err(|error| error.to_string())?;
        } else if address.is_some_and(|address| address.is_loopback()) {
            let api_loopback = match api.host() {
                Some(url::Host::Ipv4(address)) => address.is_loopback(),
                Some(url::Host::Ipv6(address)) => address.is_loopback(),
                _ => false,
            };
            if !api_loopback {
                return Err(format!(
                    "{service} listener is node-local; configure an explicit reachable forward"
                ));
            }
        }
        Ok(endpoint)
    }

    /// Keep the application's Host and TLS SNI while connecting to the declared
    /// listener or host forward. Resolution and HTTP have independent bounds.
    pub async fn ingress_probe(
        &self,
        hostname: &str,
    ) -> Result<(url::Url, reqwest::Client), String> {
        let mut endpoint = self.ingress_endpoint()?;
        let port = endpoint
            .port_or_known_default()
            .ok_or("ingress port is missing")?;
        let host = match endpoint.host().ok_or("ingress host is missing")? {
            url::Host::Domain(host) => host.to_string(),
            url::Host::Ipv4(host) => host.to_string(),
            url::Host::Ipv6(host) => host.to_string(),
        };
        let addresses: Vec<_> = tokio::time::timeout(
            Duration::from_secs(3),
            tokio::net::lookup_host((host.as_str(), port)),
        )
        .await
        .map_err(|_| "ingress endpoint resolution timed out")?
        .map_err(|error| error.to_string())?
        .collect();
        if addresses.is_empty() {
            return Err("ingress endpoint resolved to no addresses".into());
        }
        endpoint
            .set_host(Some(hostname))
            .map_err(|error| error.to_string())?;
        let client = self
            .client
            .workload_http_builder()?
            .resolve_to_addrs(hostname, &addresses)
            .build()
            .map_err(|error| error.to_string())?;
        Ok((endpoint, client))
    }

    /// Poll this app's instances until `predicate` holds, or fail at the
    /// context deadline with a diagnostic naming what we were waiting for and
    /// what we last saw.
    ///
    /// `what` is a human phrase completing "waiting for {app} to reach …". A
    /// transient status error or a slow node is not a verdict — the loop keeps
    /// polling until the deadline decides, so a blip doesn't fail a case.
    pub async fn wait_for<F>(&self, app: &str, what: &str, predicate: F) -> Result<(), String>
    where
        F: Fn(&[InstanceStatus]) -> bool,
    {
        let poll = Duration::from_millis(500);
        let step = self
            .trace
            .begin_step(&format!("wait for {app} to reach {what}"))
            .await;
        let mut last: Vec<InstanceStatus> = Vec::new();
        loop {
            let read = self.poll_round(async {
                self.client
                    .status()
                    .await
                    .map_err(|error| error.to_string())
            });
            if let Ok(all) = read.await {
                last = all
                    .into_iter()
                    .filter(|instance| {
                        instance.app_name == app && instance.namespace == self.namespace
                    })
                    .collect();
                if predicate(&last) {
                    self.trace.clear_wait().await;
                    self.trace.end_step(step).await;
                    return Ok(());
                }
            }
            let seen: Vec<(&str, &str)> = last
                .iter()
                .map(|instance| (instance.app_name.as_str(), instance.state.as_str()))
                .collect();
            let waiting = format!(
                "waiting for {app} to reach {what}; last saw {} instance(s): {seen:?}",
                last.len()
            );
            if self.deadline.remaining().is_zero() {
                return Err(format!("timed out after {:?} {waiting}", self.timeout));
            }
            self.trace.record_wait(waiting).await;
            tokio::time::sleep(poll.min(self.deadline.remaining())).await;
        }
    }

    /// Record what the cluster shows of this case's resources, for the
    /// report of a case that failed or timed out (#2131).
    ///
    /// The runner calls this before teardown, while the instances are still
    /// there: the case's named steps, its applications' instances on every
    /// reachable node, the newest deployment of each, recent events about
    /// them and what the server says of the lease. Each read gets at most
    /// [`CAPTURE_READ_BUDGET`] of `deadline`; one that fails is listed in
    /// `errors`, never dropped silently. The result is bounded.
    pub(crate) async fn capture_failure_state(&self, deadline: Deadline) -> FailureState {
        let trace = self.trace.snapshot().await;
        let mut state = FailureState {
            captured_at: crate::testkit::runner::now_rfc3339(),
            step: trace.step,
            step_open: trace.step_open,
            steps: trace.steps,
            ..FailureState::default()
        };
        let mut apps = trace.apps;

        // The lease first: it's one quick read, and whether it had expired
        // decides how to read everything after it.
        if let Some(lease_id) = &self.lease_id {
            state.lease = Some(
                match bounded_read(deadline, async {
                    Ok(self.client.test_lease(lease_id).await)
                })
                .await
                {
                    Ok(result) => {
                        lease_note(lease_id, result, crate::testkit::lease::now_unix_millis())
                    }
                    Err(error) => format!("lease {lease_id} unreadable: {error}"),
                },
            );
        }

        let (instances, node_errors) = self.namespace_instances_by_node(deadline).await;
        state.errors.extend(node_errors);
        for (node, instance) in instances {
            if !apps.contains(&instance.app_name) {
                apps.push(instance.app_name.clone());
            }
            state.instances.push(CapturedInstance {
                node,
                id: instance.id,
                app: instance.app_name,
                state: instance.state,
                restart_count: instance.restart_count,
                exit_code: instance.exit_code,
                reason: instance.reason,
                age_seconds: instance.age_seconds,
            });
        }
        let asked: Vec<String> = apps.iter().take(MAX_CAPTURED_APPS).cloned().collect();
        state.truncated |= apps.len() > asked.len();
        state.apps = apps;

        match bounded_read(deadline, async {
            self.client
                .deploy_operations()
                .await
                .map_err(|error| error.to_string())
        })
        .await
        {
            Ok(snapshot) => {
                state.deployments = asked
                    .iter()
                    .map(|app| deployment_note(&snapshot, app, &self.namespace))
                    .collect();
            }
            Err(error) => state
                .errors
                .push(format!("deployments unreadable: {error}")),
        }

        let mut events = Vec::new();
        for app in &asked {
            let filter = crate::relish::events_cmd::EventsFilter {
                limit: MAX_CAPTURED_EVENTS,
                app: Some(app.clone()),
                severity: None,
            };
            let read = bounded_read(deadline, async {
                self.client
                    .events_matching(&filter)
                    .await
                    .map_err(|error| error.to_string())
            })
            .await;
            match read {
                Ok(view) => {
                    // The server's limit counts every namespace's events
                    // about this app name, so another namespace's can push
                    // this case's out of the page. Say so.
                    let returned = view.events.len();
                    let before = events.len();
                    events.extend(view.events.into_iter().filter(|event| {
                        event
                            .namespace
                            .as_deref()
                            .is_none_or(|namespace| namespace == self.namespace)
                    }));
                    let left_out = returned - (events.len() - before);
                    if left_out > 0 {
                        state.errors.push(format!(
                            "events for {app}: left out {left_out} of {returned} from other \
                             namespaces, so older events of this case's may be missing"
                        ));
                    }
                }
                Err(error) => state
                    .errors
                    .push(format!("events for {app} unreadable: {error}")),
            }
        }
        events.sort_by_key(|event| (event.timestamp, event.sequence));
        state.events = events
            .into_iter()
            .map(|event| {
                CapturedEvent::new(
                    event.timestamp,
                    event.severity,
                    event.node.as_deref(),
                    event.app.as_deref(),
                    event.namespace.as_deref(),
                    &event.message,
                )
            })
            .collect();
        state.bound();
        state
    }

    /// Every unfinished instance in this namespace, with the node that runs
    /// it, and one error per node that didn't answer.
    ///
    /// Each node gets its own bounded read and they all run at once, so a
    /// partitioned node costs its own instances, not everyone's.
    async fn namespace_instances_by_node(
        &self,
        deadline: Deadline,
    ) -> (Vec<(String, InstanceStatus)>, Vec<String>) {
        let nodes = match bounded_read(deadline, self.node_clients()).await {
            Ok(nodes) => nodes,
            Err(error) => return (Vec::new(), vec![format!("instances unreadable: {error}")]),
        };
        let reads = nodes.into_iter().map(|(node, client)| async move {
            let read = bounded_read(deadline, async {
                client.status().await.map_err(|error| error.to_string())
            })
            .await;
            (node, read)
        });
        let mut all = Vec::new();
        let mut errors = Vec::new();
        for (node, read) in futures_util::future::join_all(reads).await {
            match read {
                Ok(statuses) => all.extend(
                    statuses
                        .into_iter()
                        .filter(|instance| {
                            instance.namespace == self.namespace && !Self::is_finished_run(instance)
                        })
                        .map(|instance| (node.clone(), instance)),
                ),
                Err(error) => errors.push(format!("instances on node {node} unreadable: {error}")),
            }
        }
        (all, errors)
    }

    /// Attempt reversal of owned faults and leased resources, then report evidence.
    ///
    /// The runner calls this after pass, fail, panic or timeout. Production
    /// cleanup uses the server's lease ownership record and checks runtime
    /// absence independently. An unreachable owner or expired cleanup deadline
    /// returns unknown, not a guarantee that resources are gone. The
    /// lease-free unit-test path also checks [`is_test_namespace`](Self::is_test_namespace).
    pub async fn teardown(&self, deadline: Deadline) -> CleanupOutcome {
        let faults = self.chaos_guard.cleanup(deadline).await;
        let mut resources = self.teardown_resources(deadline).await;
        if let Some(peer) = self.peer() {
            resources = merge_cleanup(resources, peer.teardown_resources(deadline).await);
        }
        merge_cleanup(faults, resources)
    }

    async fn teardown_resources(&self, deadline: Deadline) -> CleanupOutcome {
        if let Some(lease_id) = &self.lease_id {
            match deadline
                .run("lease release", self.client.release_test_lease(lease_id))
                .await
            {
                Ok(Ok(())) => {}
                Ok(Err(crate::relish::RelishError::ApiError { status: 404, .. })) => {
                    // The expiry reaper may have completed first. Absence is
                    // durable ownership evidence, but runtime absence still
                    // needs the independent check below.
                }
                Ok(Err(crate::relish::RelishError::AgentUnreachable { .. })) => {
                    return CleanupOutcome::Unknown {
                        reason: "could not reach the lease owner to confirm cleanup".to_string(),
                    };
                }
                // Reached it, but the lease was still held when the release's
                // own budget ran out: not the same as unreachable.
                Ok(Err(crate::relish::RelishError::RequestTimeout)) => {
                    return CleanupOutcome::Unknown {
                        reason: unconfirmed_release_reason(),
                    };
                }
                Ok(Err(error)) => {
                    return CleanupOutcome::Failed {
                        reason: format!("server-owned lease cleanup failed: {error}"),
                    };
                }
                Err(error) => {
                    return CleanupOutcome::Unknown {
                        reason: error.to_string(),
                    };
                }
            }
            let mut last_error = None;
            loop {
                match deadline
                    .run("cleanup confirmation", self.namespace_instances())
                    .await
                {
                    Ok(Ok(instances)) if instances.is_empty() => {
                        return CleanupOutcome::Confirmed;
                    }
                    Ok(Ok(_)) => last_error = None,
                    Ok(Err(error)) => last_error = Some(error),
                    Err(error) => {
                        return CleanupOutcome::Unknown {
                            reason: match last_error {
                                Some(last) => format!("{error}; last observation: {last}"),
                                None => error.to_string(),
                            },
                        };
                    }
                }
                tokio::time::sleep(Duration::from_millis(100).min(deadline.remaining())).await;
            }
        }
        if !Self::is_test_namespace(&self.namespace) {
            return CleanupOutcome::Failed {
                reason: format!("refused to clean unsafe namespace {}", self.namespace),
            };
        }
        let instances = match deadline.run("cleanup status", self.client.status()).await {
            Ok(Ok(instances)) => instances,
            Ok(Err(error)) => {
                return CleanupOutcome::Unknown {
                    reason: format!("could not inspect owned resources: {error}"),
                };
            }
            Err(error) => {
                return CleanupOutcome::Unknown {
                    reason: error.to_string(),
                };
            }
        };
        let mut apps: Vec<String> = instances
            .iter()
            .filter(|instance| instance.namespace == self.namespace)
            .map(|instance| instance.app_name.clone())
            .collect();
        apps.sort_unstable();
        apps.dedup();
        if apps.is_empty() {
            return CleanupOutcome::NotRequired;
        }
        for app in &apps {
            match deadline
                .run("cleanup stop", self.client.stop(app, &self.namespace))
                .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    return CleanupOutcome::Failed {
                        reason: format!("failed to stop {app}: {error}"),
                    };
                }
                Err(error) => {
                    return CleanupOutcome::Unknown {
                        reason: error.to_string(),
                    };
                }
            }
        }

        loop {
            match deadline
                .run("cleanup confirmation", self.client.status())
                .await
            {
                Ok(Ok(instances))
                    if !instances.iter().any(|instance| {
                        instance.namespace == self.namespace && apps.contains(&instance.app_name)
                    }) =>
                {
                    return CleanupOutcome::Confirmed;
                }
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    return CleanupOutcome::Unknown {
                        reason: format!("could not confirm cleanup: {error}"),
                    };
                }
                Err(error) => {
                    return CleanupOutcome::Unknown {
                        reason: error.to_string(),
                    };
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// Longest one read of a failure capture may take, so a hung node can't
/// spend the whole capture budget.
pub(crate) const CAPTURE_READ_BUDGET: Duration = Duration::from_secs(3);

/// Run one capture read within [`CAPTURE_READ_BUDGET`] and what is left of
/// `deadline`.
async fn bounded_read<T, F>(deadline: Deadline, read: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    let budget = deadline
        .child(CAPTURE_READ_BUDGET)
        .map_err(|_| "the capture budget was spent".to_string())?;
    budget
        .run("capture read", read)
        .await
        .map_err(|error| error.to_string())?
}

/// Why cleanup is unknown when the lease owner was reached but the release
/// ran out of its budget, naming the budget it actually had.
fn unconfirmed_release_reason() -> String {
    format!(
        "the lease owner did not confirm cleanup within {} s",
        crate::relish::client::lease_release_budget().as_secs()
    )
}

fn merge_cleanup(left: CleanupOutcome, right: CleanupOutcome) -> CleanupOutcome {
    use CleanupOutcome::{Confirmed, Failed, NotRequired, Unknown};

    match (left, right) {
        (Failed { reason: left }, Failed { reason: right }) => Failed {
            reason: format!("{left}; {right}"),
        },
        (Failed { reason }, _) | (_, Failed { reason }) => Failed { reason },
        (Unknown { reason: left }, Unknown { reason: right }) => Unknown {
            reason: format!("{left}; {right}"),
        },
        (Unknown { reason }, _) | (_, Unknown { reason }) => Unknown { reason },
        (NotRequired, NotRequired) => NotRequired,
        (Confirmed | NotRequired, Confirmed | NotRequired) => Confirmed,
    }
}

/// A stable, per-app port in the ephemeral range, so two apps in one case
/// don't collide. Deterministic (an FNV-1a hash of the name) so a case's
/// spec is reproducible between runs.
/// The shell script behind every HTTP container fixture, for `/bin/sh -c`.
///
/// It writes the `/hostname` file its health check asks for and serves only
/// that directory, naming BusyBox by absolute path. The pinned image has no
/// `PATH` and no `/etc/hostname`, so a fixture that leans on either never turns
/// healthy on a real container runtime. `startup_delay_secs` holds the server
/// back, for cases that need a deploy to stay in flight for a while.
pub(crate) fn container_http_script(port: u16, startup_delay_secs: u32) -> String {
    let delay = if startup_delay_secs == 0 {
        String::new()
    } else {
        format!("/bin/busybox sleep {startup_delay_secs}; ")
    };
    // No `exec`: httpd runs under the trapping shell, so PID 1 exits on
    // SIGTERM instead of sitting out the stop grace.
    exit_on_sigterm(&format!(
        "{delay}/bin/busybox mkdir -p {HTTP_ROOT}; \
         printf '{HTTP_PAGE}' > {HTTP_ROOT}/hostname; \
         /bin/busybox httpd -f -p {port} -h {HTTP_ROOT}"
    ))
}

/// The page [`container_http_script`] serves at `/hostname`. It has no
/// trailing newline, so whatever a client prints after it lands on the same
/// line (#2910).
pub(crate) const HTTP_PAGE: &str = "reliaburger-test";

/// The directory [`container_http_script`] creates and serves.
const HTTP_ROOT: &str = "/tmp/reliaburger-test-http";

/// Where a `testapp` workload listens: a process app binds its port on the
/// node's host, so it must be a port nothing else on that host may hold
/// (#3165). That rules out both ephemeral ranges, Linux's 32768–60999 and
/// macOS's 49152–65535, where any outbound connection can take the port
/// first and the app exits as it starts. It rules out a node's default
/// `[network] port_range`, 10000–32766, from which Bun publishes
/// containers' ports, and the test harness's ports inside it (the leases,
/// 27000–29999, test nodes' workload ports and the in-process suites'
/// fixed ones). What's left is below 10000. This stretch holds none of
/// Bun's own ports (5050, 6666, 9117, 9119, 9443–9445) or macOS's AirPlay
/// receiver (5000, 7000).
///
/// A hash, not a port the node picks: `testapp` takes its port on the
/// command line, the health check names it, and the spec is written before
/// anything is placed, so no node is there to ask. Cases run concurrently,
/// and a unit test pins every case's app name to a port of its own.
const TESTAPP_PORTS: std::ops::Range<u16> = 2_000..5_000;

/// `app`'s port in [`TESTAPP_PORTS`], from an FNV-1a hash of its name.
fn testapp_port(app: &str) -> u16 {
    let mut hash: u32 = 2_166_136_261;
    for byte in app.bytes() {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(16_777_619);
    }
    let width = u32::from(TESTAPP_PORTS.end - TESTAPP_PORTS.start);
    TESTAPP_PORTS.start + (hash % width) as u16
}

/// A context that talks to no cluster, for unit tests of spec generators.
#[cfg(test)]
impl TestContext {
    pub(crate) fn offline(namespace: &str) -> Self {
        TestContext {
            client: BunClient::new_with_token("http://127.0.0.1:9117", None),
            namespace: namespace.to_string(),
            lease_id: None,
            chaos_guard: crate::testkit::chaos::ChaosGuard::default(),
            capabilities: ClusterCapabilities::default(),
            timeout: Duration::from_millis(200),
            deadline: Deadline::after(Duration::from_millis(200)).unwrap(),
            peer_route: PeerRoute::Direct,
            trace: Default::default(),
            peer: None,
        }
    }
}

/// What `GET /v1/jobs/definitions` says about `namespace/job`: absent, or
/// its revision and `cron`.
fn job_definition_note(view: &serde_json::Value, job: &str, namespace: &str) -> String {
    let found = view["definitions"].as_array().and_then(|rows| {
        rows.iter()
            .find(|row| row["name"] == job && row["namespace"] == namespace)
    });
    match found {
        Some(row) => format!(
            "definition {namespace}/{job} exists at revision {} with cron {}",
            row["revision"], row["cron"]
        ),
        None => format!("definition {namespace}/{job} is absent"),
    }
}

/// What `GET /v1/deploys/operations` says of the newest deployment that
/// named `namespace/job` (an app or a job), live or finished.
fn deployment_note(
    snapshot: &crate::bun::deploy_operations::DeployOperationSnapshot,
    job: &str,
    namespace: &str,
) -> String {
    let found = snapshot
        .active_deploys
        .iter()
        .chain(&snapshot.history)
        .filter(|operation| {
            operation
                .targets
                .iter()
                .any(|target| target.name == job && target.namespace == namespace)
        })
        .max_by_key(|operation| operation.started_at);
    match found {
        Some(operation) => format!(
            "deployment {} is {:?} with outcome {:?}",
            operation.id, operation.phase, operation.outcome
        ),
        None => format!("no deployment of {namespace}/{job} is retained"),
    }
}

/// What the server says of this case's lease, judged at `now_unix_ms`. A
/// lease is the only thing that forgets a test job on its own: its
/// expiry is wall-clock time on the server, so a host that sleeps through
/// it loses the job while the case's own deadline, which doesn't count
/// sleep, still has time to run (#1527).
fn lease_note(
    lease_id: &str,
    lease: Result<crate::testkit::lease::TestLease, crate::relish::RelishError>,
    now_unix_ms: u64,
) -> String {
    use crate::testkit::lease::TestLeaseState;
    let lease = match lease {
        Ok(lease) => lease,
        Err(crate::relish::RelishError::ApiError { status: 404, .. }) => {
            return format!("lease {lease_id} is gone: its cleanup has finished");
        }
        Err(error) => return format!("lease {lease_id} unreadable: {error}"),
    };
    let expiry = if now_unix_ms < lease.expires_at_unix_ms {
        format!(
            "expires in {} s",
            (lease.expires_at_unix_ms - now_unix_ms) / 1000
        )
    } else {
        format!(
            "expired {} s ago",
            (now_unix_ms - lease.expires_at_unix_ms) / 1000
        )
    };
    match lease.state {
        TestLeaseState::Active => format!("lease {lease_id} is active and {expiry}"),
        TestLeaseState::Cleaning { attempts, .. } => {
            format!("lease {lease_id} is being cleaned up (attempt {attempts}) and {expiry}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_definition_note_tells_a_missing_definition_from_a_disabled_one() {
        let view = serde_json::json!({"definitions": [
            {"name": "cron", "namespace": "rbtest-node-a", "revision": 3, "cron": null},
            {"name": "cron", "namespace": "rbtest-node-b", "revision": 1, "cron": "* * * * *"},
        ]});
        assert_eq!(
            job_definition_note(&view, "cron", "rbtest-node-a"),
            "definition rbtest-node-a/cron exists at revision 3 with cron null"
        );
        assert_eq!(
            job_definition_note(&view, "cron", "rbtest-node-b"),
            "definition rbtest-node-b/cron exists at revision 1 with cron \"* * * * *\""
        );
        assert_eq!(
            job_definition_note(&view, "cron", "rbtest-node-c"),
            "definition rbtest-node-c/cron is absent"
        );
    }

    fn node_job_lease(
        state: crate::testkit::lease::TestLeaseState,
    ) -> crate::testkit::lease::TestLease {
        let mut lease = crate::testkit::lease::TestLease::new_scoped(
            format!("node-jobs-{}", "a".repeat(32)),
            "owner".into(),
            "admin".into(),
            format!("rbtest-node-{}", "a".repeat(32)),
            1_000,
            200_000,
            crate::testkit::lease::LeaseScope::NodeJobs,
        )
        .unwrap();
        lease.state = state;
        lease
    }

    #[test]
    fn a_lease_note_says_whether_the_lease_outlived_the_wait() {
        use crate::testkit::lease::TestLeaseState;
        let active = node_job_lease(TestLeaseState::Active);
        assert_eq!(
            lease_note("l", Ok(active.clone()), 150_000),
            "lease l is active and expires in 50 s"
        );
        assert_eq!(
            lease_note("l", Ok(active), 260_000),
            "lease l is active and expired 60 s ago"
        );
        let cleaning = node_job_lease(TestLeaseState::Cleaning {
            attempts: 2,
            last_error: None,
        });
        assert_eq!(
            lease_note("l", Ok(cleaning), 230_000),
            "lease l is being cleaned up (attempt 2) and expired 30 s ago"
        );
        let gone = Err(crate::relish::RelishError::ApiError {
            status: 404,
            body: "lease not found".into(),
        });
        assert_eq!(
            lease_note("l", gone, 0),
            "lease l is gone: its cleanup has finished"
        );
    }

    /// #1527: the case waited for a cron firing, but the host slept past
    /// its lease's wall-clock expiry, and the lease's cleanup forgot the
    /// definition. The listing then has no row for the job at all. The
    /// wait's note must say the definition is absent, the deployment
    /// finished, and the lease is gone, rather than leave the next reader
    /// to guess.
    #[tokio::test]
    async fn a_job_wait_with_no_row_names_the_definition_deployment_and_lease() {
        let lease = node_job_lease(crate::testkit::lease::TestLeaseState::Active);
        let namespace = lease.namespace.clone();
        let lease_path = format!("/v1/test/leases/{}", lease.lease_id);
        let operations = serde_json::json!({
            "active_deploys": [],
            "history": [{
                "id": "op-7", "phase": "finished", "outcome": "completed",
                "started_at": 1, "phase_changed_at": 2, "finished_at": 2,
                "targets": [{"kind": "job", "name": "cron", "namespace": namespace}],
                "current_target": null, "message": "done",
            }],
        });
        let router = axum::Router::new()
            .route(
                "/v1/jobs",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"jobs": [], "warnings": []}))
                }),
            )
            .route(
                "/v1/jobs/definitions",
                axum::routing::get(|| async { axum::Json(serde_json::json!({"definitions": []})) }),
            )
            .route(
                "/v1/deploys/operations",
                axum::routing::get(move || async move { axum::Json(operations) }),
            )
            .route(
                &lease_path,
                axum::routing::get(|| async {
                    (axum::http::StatusCode::NOT_FOUND, "lease not found")
                }),
            );
        let (base, server) = serve(router).await;
        let mut ctx = context(&namespace);
        ctx.client = BunClient::new(&base);
        ctx.lease_id = Some(lease.lease_id.clone());
        ctx.deadline = Deadline::after(Duration::from_secs(2)).unwrap();
        let waited = ctx
            .wait_for_job_runs("cron", "at least one scheduled run", |rows| {
                !rows.is_empty()
            })
            .await;
        let note = ctx.trace.take_wait().await.unwrap_or_default();
        server.abort();
        assert!(waited.is_err());
        assert!(note.contains("last saw 0 row(s)"), "{note}");
        assert!(
            note.contains(&format!("definition {namespace}/cron is absent")),
            "{note}"
        );
        assert!(
            note.contains("deployment op-7 is Finished with outcome Some(Completed)"),
            "{note}"
        );
        assert!(
            note.contains(&format!(
                "lease {} is gone: its cleanup has finished",
                lease.lease_id
            )),
            "{note}"
        );
    }
    use crate::config::Config;

    /// V02: the report said "within 30 s" long after the release budget
    /// became the product's retirement bound (72 s by default).
    #[test]
    fn an_unconfirmed_release_reports_the_budget_it_actually_had() {
        let budget = crate::relish::client::lease_release_budget().as_secs();
        assert_ne!(budget, 30);
        assert_eq!(
            unconfirmed_release_reason(),
            format!("the lease owner did not confirm cleanup within {budget} s")
        );
    }

    fn context(namespace: &str) -> TestContext {
        TestContext::offline(namespace)
    }

    /// A polling loop starts a step on every try. Those must not push out
    /// the step that encloses them, which is where the case really was.
    #[tokio::test]
    async fn a_flood_of_finished_steps_keeps_the_open_step_that_encloses_them() {
        let trace = CaseTrace::default();
        let outer = trace.begin_step("wait for workload certificate").await;
        for _ in 0..100 {
            let inner = trace.begin_step("exec in identity-app").await;
            trace.end_step(inner).await;
        }

        let snapshot = trace.snapshot().await;

        assert_eq!(snapshot.steps.len(), MAX_CAPTURED_STEPS);
        assert_eq!(snapshot.steps[0].name, "wait for workload certificate");
        assert_eq!(
            snapshot.step.as_deref(),
            Some("wait for workload certificate")
        );
        assert!(snapshot.step_open);
        trace.end_step(outer).await;
        let snapshot = trace.snapshot().await;
        assert!(!snapshot.step_open);
        assert_eq!(snapshot.step.as_deref(), Some("exec in identity-app"));
    }

    #[tokio::test]
    async fn a_step_that_runs_out_of_deadline_stays_open() {
        let ctx = context("rbtest-steps-00");
        ctx.step("quick", async {}).await.unwrap();
        let error = ctx
            .step("exec in web", std::future::pending::<()>())
            .await
            .unwrap_err();

        assert!(error.contains("exec in web exceeded"), "{error}");
        let snapshot = ctx.trace.snapshot().await;
        assert_eq!(snapshot.step.as_deref(), Some("exec in web"));
        assert!(snapshot.step_open);
        assert!(snapshot.steps[0].duration_ms.is_some());
    }

    #[tokio::test]
    async fn a_wait_names_its_step_and_apply_names_its_apps() {
        let mut ctx = context("rbtest-steps-01");
        // Nothing listens on port 1, so neither call reaches a cluster.
        ctx.client = BunClient::new_with_token("http://127.0.0.1:1", None);
        let _ = ctx.apply(&ctx.container_idle_spec("idle")).await;
        let _ = ctx.wait_running_cluster("idle", 1).await;

        let snapshot = ctx.trace.snapshot().await;
        assert_eq!(snapshot.apps, ["idle"]);
        let names: Vec<_> = snapshot.steps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "apply idle",
                "wait for idle to reach 1 running replica(s) cluster-wide"
            ]
        );
        assert!(snapshot.step_open);
    }

    /// One partitioned node must not cost the capture every other node's
    /// instances: each node gets its own bounded read, and the one that
    /// didn't answer is named.
    #[tokio::test]
    async fn a_capture_keeps_the_nodes_that_answer_and_names_the_one_that_did_not() {
        use axum::routing::get;
        let slow_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let slow_address = slow_listener.local_addr().unwrap();
        let slow = tokio::spawn(async move {
            let router = axum::Router::new().route(
                "/v1/status",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    axum::Json(Vec::<InstanceStatus>::new())
                }),
            );
            axum::serve(slow_listener, router).await.unwrap()
        });
        let fast_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fast_address = fast_listener.local_addr().unwrap();
        let nodes = serde_json::json!([
            {"node_id":"one", "address":"127.0.0.1:7946", "api_address": fast_address.to_string(),
             "state":"alive", "incarnation":1, "is_council":true, "is_leader":true, "labels":{}},
            {"node_id":"two", "address":"127.0.0.1:7947", "api_address": slow_address.to_string(),
             "state":"alive", "incarnation":1, "is_council":true, "is_leader":false, "labels":{}}
        ]);
        let fast = tokio::spawn(async move {
            let router = axum::Router::new()
                .route(
                    "/v1/cluster/nodes",
                    get(move || {
                        let nodes = nodes.clone();
                        async move { axum::Json(nodes) }
                    }),
                )
                .route(
                    "/v1/status",
                    get(|| async {
                        axum::Json(serde_json::json!([
                            {"id":"web-0", "app_name":"web", "namespace":"rbtest-nodes-00",
                             "state":"ready", "restart_count":0, "host_port":null, "pid":null}
                        ]))
                    }),
                );
            axum::serve(fast_listener, router).await.unwrap()
        });
        let mut ctx = context("rbtest-nodes-00");
        ctx.client = BunClient::new(&format!("http://{fast_address}"));

        let started = std::time::Instant::now();
        let state = ctx
            .capture_failure_state(Deadline::after(Duration::from_secs(15)).unwrap())
            .await;
        fast.abort();
        slow.abort();

        assert_eq!(state.instances.len(), 1, "{state:?}");
        assert_eq!(state.instances[0].node, "one");
        let errors = state.errors.join("\n");
        assert!(errors.contains("node two"), "{errors}");
        assert!(!errors.contains("node one"), "{errors}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    /// The server's event limit counts every namespace's events about an app
    /// name, so other namespaces' events can push this case's out. Say so
    /// rather than drop them silently.
    #[tokio::test]
    async fn a_capture_says_when_other_namespaces_crowded_out_events() {
        use axum::routing::get;
        let router = axum::Router::new().route(
            "/v1/events",
            get(|| async {
                axum::Json(serde_json::json!({
                    "events": [
                        {"sequence": 1, "timestamp": 10, "kind": "deploy", "severity": "info",
                         "app": "web", "namespace": "rbtest-crowd-00", "node": "one",
                         "message": "ours"},
                        {"sequence": 2, "timestamp": 11, "kind": "deploy", "severity": "info",
                         "app": "web", "namespace": "operator", "node": "one",
                         "message": "theirs"}
                    ],
                    "warnings": []
                }))
            }),
        );
        let (base, server) = serve(router).await;
        let mut ctx = context("rbtest-crowd-00");
        ctx.client = BunClient::new(&base);
        ctx.trace.note_app("web").await;

        let state = ctx
            .capture_failure_state(Deadline::after(Duration::from_secs(10)).unwrap())
            .await;
        server.abort();

        assert_eq!(state.events.len(), 1);
        let errors = state.errors.join("\n");
        assert!(
            errors.contains("events for web: left out 1 of 2 from other namespaces"),
            "{errors}"
        );
    }

    /// Against nothing at all, a capture still returns: each unreadable
    /// source is named, within the capture's budget.
    #[tokio::test]
    async fn a_capture_of_an_unreachable_cluster_names_what_it_could_not_read() {
        let mut ctx = context("rbtest-steps-02");
        ctx.client = BunClient::new_with_token("http://127.0.0.1:1", None);
        ctx.lease_id = Some("lease-1".to_string());
        ctx.trace.note_app("web").await;

        let state = ctx
            .capture_failure_state(Deadline::after(Duration::from_secs(10)).unwrap())
            .await;

        assert_eq!(state.apps, ["web"]);
        assert!(state.instances.is_empty());
        let errors = state.errors.join("\n");
        assert!(errors.contains("instances unreadable"), "{errors}");
        assert!(errors.contains("deployments unreadable"), "{errors}");
        assert!(errors.contains("events for web unreadable"), "{errors}");
        assert!(state.lease.unwrap_or_default().contains("lease-1"));
    }

    #[tokio::test]
    async fn node_clients_use_each_advertised_api_endpoint() {
        let router = axum::Router::new().route("/v1/cluster/nodes", axum::routing::get(|| async {
            axum::Json(serde_json::json!([
                {"node_id":"one", "address":"127.0.0.1:7946", "api_address":"127.0.0.1:19117",
                 "state":"alive", "incarnation":1, "is_council":true, "is_leader":true, "labels":{}},
                {"node_id":"two", "address":"[::1]:7947", "api_address":"[::1]:29117",
                 "state":"alive", "incarnation":1, "is_council":true, "is_leader":false, "labels":{}}
            ]))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut context = context("rbtest-endpoints");
        context.client = BunClient::new(&format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let clients = context.node_clients().await.unwrap();
        server.abort();
        assert_eq!(clients.len(), 2);
        assert_eq!(clients[0].1.base_url(), "http://127.0.0.1:19117");
        assert_eq!(clients[1].1.base_url(), "http://[::1]:29117");
    }

    #[tokio::test]
    async fn node_clients_leave_out_members_gossip_declared_dead() {
        let router = axum::Router::new().route("/v1/cluster/nodes", axum::routing::get(|| async {
            axum::Json(serde_json::json!([
                {"node_id":"one", "address":"127.0.0.1:7946", "api_address":"127.0.0.1:19117",
                 "state":"alive", "incarnation":1, "is_council":true, "is_leader":true, "labels":{}},
                {"node_id":"two", "address":"127.0.0.1:7947",
                 "state":"dead", "incarnation":1, "is_council":true, "is_leader":false, "labels":{}}
            ]))
        }));
        let (base, server) = serve(router).await;
        let mut context = context("rbtest-dead-peer");
        context.client = BunClient::new(&base);
        // A dead peer with no endpoint would refuse the whole inventory.
        let clients = context.node_clients().await.unwrap();
        let route = PeerRoute::detect(&BunClient::new(&base), "one").await;
        server.abort();
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].0, "one");
        assert_eq!(route, PeerRoute::Direct);
    }

    /// Two nodes as the entry node lists them. `one` is the entry node; both
    /// advertise API addresses the caller may or may not reach.
    fn two_nodes(entry_api: &str, peer_api: &str) -> serde_json::Value {
        serde_json::json!([
            {"node_id":"one", "address":"10.0.0.1:7946", "api_address":entry_api,
             "state":"alive", "incarnation":1, "is_council":true, "is_leader":true, "labels":{}},
            {"node_id":"two", "address":"10.0.0.2:7946", "api_address":peer_api,
             "state":"alive", "incarnation":1, "is_council":true, "is_leader":false, "labels":{}}
        ])
    }

    /// A loopback address that refuses connections (#1844).
    fn closed_port() -> std::net::SocketAddr {
        crate::refused_address::refused_address()
    }

    /// Serve `router` on a fresh loopback port.
    async fn serve(router: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (base, server)
    }

    /// One node, `local`, running `web` in `namespace`, whose exec route is
    /// `exec`.
    fn exec_router(namespace: &str, exec: axum::routing::MethodRouter) -> axum::Router {
        let instances = serde_json::json!([{
            "id": "web-0", "app_name": "web", "namespace": namespace,
            "state": "ready", "restart_count": 0, "host_port": null, "pid": null
        }]);
        axum::Router::new()
            .route(
                "/v1/cluster/nodes",
                axum::routing::get(|| async {
                    axum::Json(Vec::<crate::bun::agent::NodeStatus>::new())
                }),
            )
            .route(
                "/v1/status",
                axum::routing::get(move || {
                    let instances = instances.clone();
                    async move { axum::Json(instances) }
                }),
            )
            .route(&format!("/v1/exec/web/{namespace}"), exec)
    }

    /// #2128: an exec that never answers fails before the case deadline,
    /// naming the step, the app, the node and the timeout, instead of
    /// spending the whole case budget silently.
    #[tokio::test]
    async fn a_wedged_exec_fails_naming_the_app_node_and_timeout() {
        let (base, server) = serve(exec_router(
            "rbtest-exec",
            axum::routing::post(std::future::pending::<axum::Json<serde_json::Value>>),
        ))
        .await;
        let mut context = context("rbtest-exec");
        context.client = BunClient::new_with_token(&base, None);
        context.deadline = Deadline::after(Duration::from_secs(3)).unwrap();
        let started = std::time::Instant::now();
        let error = context
            .exec_in_workload("web", &["true".to_string()])
            .await
            .unwrap_err();
        server.abort();
        assert!(started.elapsed() < Duration::from_secs(3), "{error}");
        assert!(
            error.contains(
                "inspect workload contents: exec in rbtest-exec/web timed out on node local"
            ),
            "{error}"
        );
    }

    /// #2128: one status read that never answers, as a request held on a
    /// pooled connection did in the 0.3.0 final, costs one bounded round,
    /// not the case. The wait notes it and asks again, and the next read
    /// finds the replica running.
    #[tokio::test]
    async fn a_status_read_that_never_answers_is_retried_within_the_case() {
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = reads.clone();
        let instances = serde_json::json!([{
            "id": "web-0", "app_name": "web", "namespace": "rbtest-wait",
            "state": "ready", "restart_count": 0, "host_port": null, "pid": null
        }]);
        let router = axum::Router::new()
            .route(
                "/v1/cluster/nodes",
                axum::routing::get(|| async {
                    axum::Json(Vec::<crate::bun::agent::NodeStatus>::new())
                }),
            )
            .route(
                "/v1/status",
                axum::routing::get(move || {
                    let instances = instances.clone();
                    let first = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
                    async move {
                        if first {
                            std::future::pending::<()>().await;
                        }
                        axum::Json(instances)
                    }
                }),
            );
        let (base, server) = serve(router).await;
        let mut context = context("rbtest-wait");
        context.client = BunClient::new_with_token(&base, None);
        context.deadline = Deadline::after(Duration::from_secs(8)).unwrap();
        let started = std::time::Instant::now();
        let result = context.wait_running_cluster("web", 1).await;
        server.abort();
        assert_eq!(result, Ok(()));
        assert!(started.elapsed() < Duration::from_secs(8));
        assert!(reads.load(std::sync::atomic::Ordering::SeqCst) >= 2);
    }

    /// #2128: a wait whose every read hangs still ends in its own message,
    /// naming the read that didn't answer, before the runner's deadline.
    #[tokio::test]
    async fn a_wait_whose_reads_never_answer_says_so() {
        let router = axum::Router::new().route(
            "/v1/cluster/nodes",
            axum::routing::get(std::future::pending::<axum::Json<serde_json::Value>>),
        );
        let (base, server) = serve(router).await;
        let mut context = context("rbtest-wait");
        context.client = BunClient::new_with_token(&base, None);
        context.deadline = Deadline::after(Duration::from_secs(3)).unwrap();
        let error = context.wait_running_cluster("web", 1).await.unwrap_err();
        server.abort();
        assert!(error.contains("waiting for web to reach"), "{error}");
        assert!(error.contains("did not answer within"), "{error}");
    }

    /// #2128: the agent's own timeout answer reads the same way, and the
    /// testkit asked for a timeout well inside its bound.
    #[tokio::test]
    async fn an_exec_the_agent_timed_out_names_the_app_and_node() {
        let asked = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let recorded = asked.clone();
        let (base, server) = serve(exec_router(
            "rbtest-exec",
            axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let recorded = recorded.clone();
                async move {
                    *recorded.lock().await = body["timeout_seconds"].as_u64();
                    (
                        axum::http::StatusCode::GATEWAY_TIMEOUT,
                        axum::Json(serde_json::json!({
                            "error": "exec in rbtest-exec/web timed out after 55s"
                        })),
                    )
                }
            }),
        ))
        .await;
        let mut context = context("rbtest-exec");
        context.client = BunClient::new_with_token(&base, None);
        context.deadline = Deadline::after(Duration::from_secs(300)).unwrap();
        let error = context
            .exec_in_workload("web", &["true".to_string()])
            .await
            .unwrap_err();
        server.abort();
        assert!(
            error.contains(
                "inspect workload contents: exec in rbtest-exec/web timed out on node local"
            ),
            "{error}"
        );
        let asked = asked.lock().await.expect("the testkit sends a timeout");
        assert!((1..60).contains(&asked), "asked for {asked} s");
    }

    /// An entry node that lists `nodes` and relays `health` and `status` for
    /// node `two` only, as the real relay would for a reachable peer.
    fn entry_router(nodes: serde_json::Value, relay_answers: bool) -> axum::Router {
        use axum::{extract::Path, http::StatusCode, response::IntoResponse, routing::get};
        axum::Router::new()
            .route(
                "/v1/cluster/nodes",
                get(move || {
                    let nodes = nodes.clone();
                    async move { axum::Json(nodes) }
                }),
            )
            .route(
                "/v1/nodes/{node}/relay/{*path}",
                get(
                    move |Path((node, path)): Path<(String, String)>| async move {
                        if !relay_answers || node != "two" {
                            return StatusCode::BAD_GATEWAY.into_response();
                        }
                        match path.as_str() {
                            "v1/health" => {
                                axum::Json(serde_json::json!({"status": "ok"})).into_response()
                            }
                            "v1/status" => axum::Json(serde_json::json!([])).into_response(),
                            _ => StatusCode::NOT_FOUND.into_response(),
                        }
                    },
                ),
            )
    }

    #[tokio::test]
    async fn relayed_peers_go_through_the_entry_node_and_the_entry_node_uses_its_own_connection() {
        // Neither advertised address is reachable, as from a laptop: the
        // guests' own API ports mean nothing on the host.
        let unreachable = closed_port().to_string();
        let (base, server) = serve(entry_router(two_nodes(&unreachable, &unreachable), true)).await;
        let mut context = context("rbtest-relay");
        context.client = BunClient::new(&base);
        context.capabilities.node_id = "one".to_string();
        context.peer_route = PeerRoute::Relay;

        let clients = context.node_clients().await.unwrap();
        assert_eq!(clients[0].0, "one");
        assert_eq!(clients[0].1.base_url(), base);
        assert_eq!(clients[1].0, "two");
        assert_eq!(
            clients[1].1.base_url(),
            format!("{base}/v1/nodes/two/relay")
        );
        // The per-node read the cleanup check makes arrives through the relay.
        assert!(clients[1].1.status().await.unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn direct_route_still_uses_the_entry_connection_for_the_entry_node() {
        let unreachable = closed_port().to_string();
        let (base, server) = serve(entry_router(
            two_nodes(&unreachable, "127.0.0.1:29117"),
            true,
        ))
        .await;
        let mut context = context("rbtest-direct");
        context.client = BunClient::new(&base);
        context.capabilities.node_id = "one".to_string();

        let clients = context.node_clients().await.unwrap();
        server.abort();
        assert_eq!(clients[0].1.base_url(), base);
        assert_eq!(clients[1].1.base_url(), "http://127.0.0.1:29117");
    }

    #[tokio::test]
    async fn peer_route_is_relay_when_a_peer_answers_only_through_the_entry_node() {
        let unreachable = closed_port().to_string();
        let (base, server) = serve(entry_router(two_nodes(&unreachable, &unreachable), true)).await;
        let route = PeerRoute::detect(&BunClient::new(&base), "one").await;
        server.abort();
        assert_eq!(route, PeerRoute::Relay);
    }

    #[tokio::test]
    async fn peer_route_stays_direct_when_every_peer_answers_directly() {
        let (peer, peer_server) = serve(axum::Router::new().route(
            "/v1/health",
            axum::routing::get(|| async { axum::Json(serde_json::json!({"status": "ok"})) }),
        ))
        .await;
        let peer = peer.trim_start_matches("http://").to_string();
        let unreachable = closed_port().to_string();
        let (base, server) = serve(entry_router(two_nodes(&unreachable, &peer), true)).await;
        let route = PeerRoute::detect(&BunClient::new(&base), "one").await;
        server.abort();
        peer_server.abort();
        assert_eq!(route, PeerRoute::Direct);
    }

    #[tokio::test]
    async fn a_peer_down_both_ways_says_nothing_about_the_route() {
        let unreachable = closed_port().to_string();
        let (base, server) =
            serve(entry_router(two_nodes(&unreachable, &unreachable), false)).await;
        let route = PeerRoute::detect(&BunClient::new(&base), "one").await;
        server.abort();
        assert_eq!(route, PeerRoute::Direct);
    }

    #[tokio::test]
    async fn node_clients_refuse_missing_or_unusable_peer_endpoints() {
        for endpoint in [
            serde_json::Value::Null,
            serde_json::json!("0.0.0.0:9117"),
            serde_json::json!("127.0.0.1:0"),
            serde_json::json!("not-an-address"),
        ] {
            let router = axum::Router::new().route("/v1/cluster/nodes", axum::routing::get(move || {
                let endpoint = endpoint.clone();
                async move { axum::Json(serde_json::json!([
                    {"node_id":"broken", "address":"127.0.0.1:7946", "api_address":endpoint,
                     "state":"alive", "incarnation":1, "is_council":true, "is_leader":true, "labels":{}}
                ])) }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut context = context("rbtest-endpoints");
            context.client = BunClient::new(&format!("http://{}", listener.local_addr().unwrap()));
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let result = context.node_clients().await;
            server.abort();
            assert!(
                result.is_err(),
                "missing peer evidence must not yield a guessed or empty inventory"
            );
        }
    }

    #[tokio::test]
    async fn accepted_lease_cleanup_waits_for_durable_absence() {
        use axum::{
            http::StatusCode,
            routing::{delete, get},
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        for disappears in [false, true] {
            let polls = Arc::new(AtomicUsize::new(0));
            let observed = polls.clone();
            let router = axum::Router::new()
                .route(
                    "/v1/test/leases/owned",
                    delete(|| async { StatusCode::ACCEPTED }).get(move || {
                        let count = observed.fetch_add(1, Ordering::SeqCst);
                        async move {
                            if disappears && count > 0 {
                                StatusCode::NOT_FOUND
                            } else {
                                StatusCode::OK
                            }
                        }
                    }),
                )
                .route(
                    "/v1/cluster/nodes",
                    get(|| async { axum::Json(Vec::<crate::bun::agent::NodeStatus>::new()) }),
                )
                .route(
                    "/v1/status",
                    get(|| async { axum::Json(Vec::<crate::bun::agent::InstanceStatus>::new()) }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut ctx = context("rbtest-cleanup");
            ctx.client = BunClient::new_with_token(
                &format!("http://{}", listener.local_addr().unwrap()),
                None,
            );
            ctx.lease_id = Some("owned".into());
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let outcome = ctx
                .teardown(Deadline::after(Duration::from_millis(450)).unwrap())
                .await;
            server.abort();
            if disappears {
                assert_eq!(outcome, CleanupOutcome::Confirmed);
                assert!(polls.load(Ordering::SeqCst) >= 2);
            } else {
                assert!(
                    matches!(outcome, CleanupOutcome::Unknown { .. }),
                    "{outcome:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn lease_cleanup_keeps_unreachable_runtime_evidence_unknown_at_the_deadline() {
        let (client, server) = status_server(false).await;
        let mut ctx = context("rbtest-unreachable");
        ctx.client = client;
        ctx.lease_id = Some("already-released".into());
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            ctx.teardown(Deadline::after(Duration::from_millis(200)).unwrap()),
        )
        .await
        .unwrap();
        server.abort();
        assert!(
            matches!(result, CleanupOutcome::Unknown { .. }),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn lease_cleanup_retries_busy_status_until_absence_is_observed() {
        use axum::{
            response::IntoResponse,
            routing::{delete, get},
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let polls = Arc::new(AtomicUsize::new(0));
        let observed = polls.clone();
        let router = axum::Router::new()
            .route(
                "/v1/test/leases/owned",
                delete(|| async { axum::http::StatusCode::NO_CONTENT }),
            )
            .route(
                "/v1/cluster/nodes",
                get(|| async { axum::Json(Vec::<crate::bun::agent::NodeStatus>::new()) }),
            )
            .route(
                "/v1/status",
                get(move || {
                    let number = observed.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if number == 0 {
                            axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
                        } else {
                            axum::Json(Vec::<crate::bun::agent::InstanceStatus>::new())
                                .into_response()
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut ctx = context("rbtest-cleanup");
        ctx.client = BunClient::new_with_token(&format!("http://{address}"), None);
        ctx.lease_id = Some("owned".into());
        let result = ctx
            .teardown(Deadline::after(Duration::from_secs(2)).unwrap())
            .await;
        server.abort();
        assert!(matches!(result, CleanupOutcome::Confirmed), "{result:?}");
        assert!(polls.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn leased_apply_never_falls_back_to_unowned_mutations() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let router = axum::Router::new().route(
            "/v1/apply",
            axum::routing::post(move || {
                observed.fetch_add(1, Ordering::SeqCst);
                async { axum::http::StatusCode::SERVICE_UNAVAILABLE }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut ctx = context("rbtest-admission");
        ctx.client = BunClient::new_with_token(&format!("http://{address}"), None);
        ctx.lease_id = Some("lease".into());
        for manifest in [
            "[job.batch]\nimage = \"busybox:latest\"\nnamespace = \"rbtest-admission\"\n",
            "[permission.operator]\nactions = [\"deploy\"]\n",
            "[build.image]\ncontext = \".\"\ndestination = \"pickle://image:v1\"\n",
        ] {
            assert!(ctx.apply(manifest).await.is_err());
        }
        server.abort();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "unsupported resources escaped their lease before refusal"
        );
    }

    async fn status_server(stalled: bool) -> (BunClient, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = axum::Router::new()
            .route(
                "/v1/cluster/nodes",
                axum::routing::get(|| async {
                    axum::Json(Vec::<crate::bun::agent::NodeStatus>::new())
                }),
            )
            .route(
                "/v1/status",
                axum::routing::get(move || async move {
                    if stalled {
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    }
                    axum::http::StatusCode::SERVICE_UNAVAILABLE
                }),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        (
            BunClient::new_with_token(&format!("http://{address}"), None),
            server,
        )
    }

    #[tokio::test]
    async fn cluster_collection_reports_a_failed_node_instead_of_empty_success() {
        let (client, server) = status_server(false).await;
        let mut ctx = context("rbtest-errors");
        ctx.client = client;
        let result = ctx.cluster_instances("web").await;
        server.abort();
        assert!(result.unwrap_err().contains("local"));
    }

    #[tokio::test]
    async fn cluster_wait_cannot_outlive_its_shared_deadline() {
        let (client, server) = status_server(true).await;
        let mut ctx = context("rbtest-deadline");
        ctx.client = client;
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            ctx.wait_for_cluster("web", "no instances", |instances| instances.is_empty()),
        )
        .await;
        server.abort();
        assert!(
            result
                .expect("cluster collection exceeded the case deadline")
                .is_err()
        );
    }

    #[test]
    fn a_testapp_spec_parses_and_lands_in_the_test_namespace() {
        let ctx = context("rbtest-abc-00");
        let toml = ctx.testapp_spec("web", "healthy", 1);
        let config = Config::parse(&toml).expect("testapp_spec must be valid TOML");
        let app = config.app.get("web").expect("app named web");
        assert_eq!(app.namespace.as_deref(), Some("rbtest-abc-00"));
        assert_eq!(app.replicas, crate::config::types::Replicas::Fixed(1));
        // The workload is launched from the node's installed bun, as a host
        // `exec` app: the process runtime runs no images (#914).
        assert_eq!(
            app.exec.as_deref(),
            Some(std::path::Path::new(BUN_BINARY_PATH))
        );
        assert!(app.image.is_none());
        assert_eq!(app.command.first().map(String::as_str), Some("testapp"));
        assert!(
            app.command.iter().any(|arg| arg == "healthy"),
            "mode should appear in argv: {:?}",
            app.command
        );
        assert!(app.health.is_some(), "testapp_spec carries a health check");
    }

    #[tokio::test]
    async fn workload_requests_do_not_receive_the_cluster_bearer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(|headers: axum::http::HeaderMap| async move {
                axum::Json(headers.contains_key(axum::http::header::AUTHORIZATION))
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut ctx = context("rbtest-http-00");
        ctx.client =
            BunClient::new_with_token(&format!("http://{address}"), Some("private-cluster-token"));
        let leaked = ctx
            .workload_http_client()
            .unwrap()
            .get(format!("http://{address}/"))
            .send()
            .await
            .unwrap()
            .json::<bool>()
            .await
            .unwrap();
        server.abort();
        assert!(!leaked, "workload requests must never carry the API bearer");
    }

    #[test]
    fn registry_uses_declared_ipv6_scheme_and_port() {
        let mut ctx = context("rbtest-endpoints");
        ctx.client = BunClient::new_with_token("http://[::1]:19117", None);
        let mut report = serde_json::to_value(&ctx.capabilities).unwrap();
        report["service_endpoints"] = serde_json::json!({
            "registry": "https://[::1]:15051"
        });
        ctx.capabilities = serde_json::from_value(report).unwrap();
        assert_eq!(ctx.registry_base().unwrap(), "https://[::1]:15051");
    }

    #[tokio::test]
    async fn registry_reaches_a_declared_ipv6_listener_with_explicit_authentication() {
        let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = axum::Router::new().route(
            "/v2/",
            axum::routing::get(|headers: axum::http::HeaderMap| async move {
                assert_eq!(
                    headers.get("authorization").unwrap(),
                    "Bearer registry-token"
                );
                "registry"
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut ctx = context("rbtest-ipv6");
        ctx.client = BunClient::new_with_token("http://[::1]:19117", Some("registry-token"));
        ctx.capabilities.service_endpoints.registry = Some(format!("http://{address}"));
        let origin = ctx.registry_base().unwrap();
        let client = ctx.client.registry_http_client(&origin).unwrap();
        assert_eq!(
            client
                .get(format!("{origin}/v2/"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "registry"
        );
        server.abort();
    }

    #[test]
    fn endpoints_refuse_guesses_and_use_the_api_host_only_for_wildcard_binds() {
        let mut ctx = context("rbtest-endpoints");
        assert!(ctx.registry_base().unwrap_err().contains("not declared"));
        assert!(ctx.ingress_endpoint().unwrap_err().contains("not declared"));
        ctx.client = BunClient::new_with_token("https://[2001:db8::1]:19117", None);
        ctx.capabilities.service_endpoints.registry = Some("https://[::]:15051".into());
        assert_eq!(ctx.registry_base().unwrap(), "https://[2001:db8::1]:15051");
        for invalid in [
            "http://127.0.0.1:5050",
            "https://user:secret@example.com",
            "ftp://example.com",
            "https://example.com/path",
            "https://example.com?token=secret",
        ] {
            ctx.capabilities.service_endpoints.registry = Some(invalid.into());
            assert!(ctx.registry_base().is_err(), "accepted {invalid}");
        }
    }

    #[tokio::test]
    async fn https_ingress_uses_a_forward_with_workload_sni_and_no_api_credentials() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let certificate =
            rcgen::generate_simple_self_signed(vec!["workload.example".into()]).unwrap();
        let config = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(
            crate::tls_provider::ring(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![certificate.cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(certificate.signing_key.serialize_der())
                .into(),
        )
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(config));
        let guest = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let guest_address = guest.local_addr().unwrap();
        let (observed_tx, observed_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (socket, _) = guest.accept().await.unwrap();
            let mut tls = acceptor.accept(socket).await.unwrap();
            let sni = tls.get_ref().1.server_name().map(str::to_string);
            let mut bytes = Vec::new();
            loop {
                let mut chunk = [0; 1024];
                let count = tls.read(&mut chunk).await.unwrap();
                assert!(count > 0 && bytes.len() < 8192);
                bytes.extend_from_slice(&chunk[..count]);
                if bytes.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            observed_tx
                .send((sni, String::from_utf8(bytes).unwrap()))
                .unwrap();
            tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
            tls.shutdown().await.unwrap();
        });
        let forward = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = forward.local_addr().unwrap();
        let forwarding = tokio::spawn(async move {
            let (mut host, _) = forward.accept().await.unwrap();
            let mut guest = tokio::net::TcpStream::connect(guest_address).await.unwrap();
            tokio::io::copy_bidirectional(&mut host, &mut guest)
                .await
                .ok();
        });
        let mut ctx = context("rbtest-tls");
        ctx.client = BunClient::new_with_ca(
            "https://127.0.0.1:19117",
            Some("private-api-token"),
            certificate.cert.pem().as_bytes(),
        )
        .unwrap();
        ctx.capabilities.service_endpoints.ingress_https = Some(format!("https://{address}"));
        let (url, client) = ctx.ingress_probe("workload.example").await.unwrap();
        assert_eq!(url.port(), Some(address.port()));
        assert_eq!(
            client.get(url).send().await.unwrap().text().await.unwrap(),
            "ok"
        );
        let (sni, headers) = observed_rx.await.unwrap();
        assert_eq!(sni.as_deref(), Some("workload.example"));
        assert!(headers.to_lowercase().contains("host: workload.example:"));
        assert!(!headers.to_lowercase().contains("authorization:"));
        assert!(!headers.contains("private-api-token"));
        server.await.unwrap();
        forwarding.await.unwrap();
    }

    /// The API refuses a spec `validate_intrinsic` refuses, so a generated
    /// spec has to pass it too: a health timeout longer than its interval
    /// failed every `relish test` case built on `testapp_spec` at apply
    /// (#1068).
    #[test]
    fn every_generated_spec_passes_the_validation_the_api_applies() {
        let ctx = context("rbtest-abc-00");
        let specs = [
            ctx.testapp_spec("web", "healthy", 1),
            ctx.testapp_spec_args("slow", "slow", 1, &["--delay", "500"]),
            ctx.process_job_spec("once", &["/bin/sh", "-c", "exit 0"]),
            ctx.process_job_spec("empty", &[]),
            ctx.container_idle_spec("box"),
            ctx.container_http_spec("web", 2),
        ];
        for spec in specs {
            let config = Config::parse(&spec).unwrap();
            if let Err(error) = config.validate_intrinsic() {
                panic!("the API would refuse this generated spec: {error}\n{spec}");
            }
        }
    }

    #[test]
    fn container_specs_parse_and_land_in_the_test_namespace() {
        let ctx = context("rbtest-abc-00");

        let http = Config::parse(&ctx.container_http_spec("web", 1)).unwrap();
        let web = http.app.get("web").expect("app web");
        assert_eq!(web.namespace.as_deref(), Some("rbtest-abc-00"));
        assert_eq!(web.image.as_deref(), Some(PINNED_TEST_WORKLOAD_IMAGE));
        let (_, digest) = PINNED_TEST_WORKLOAD_IMAGE
            .split_once("@sha256:")
            .expect("test workload must use a digest-pinned reference");
        assert_eq!(digest.len(), 64);
        assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(web.health.is_some());
        assert_eq!(web.port, Some(ctx.container_port("web")));
        assert!(
            std::path::Path::new(&web.command[0]).is_absolute(),
            "container fixtures must not depend on an image-provided PATH"
        );

        let idle = Config::parse(&ctx.container_idle_spec("box")).unwrap();
        let box_app = idle.app.get("box").expect("app box");
        assert_eq!(box_app.namespace.as_deref(), Some("rbtest-abc-00"));
        assert!(box_app.command[2].contains("/bin/busybox sleep infinity"));
        assert!(box_app.health.is_none());
        assert!(std::path::Path::new(&box_app.command[0]).is_absolute());
    }

    /// A container's PID 1 ignores any signal it has no handler for, so a bare
    /// `busybox sleep` or `httpd` sat out Bun's whole stop grace on every
    /// lease cleanup, holding the node's agent loop for ten seconds each.
    #[test]
    fn container_fixtures_trap_sigterm_as_pid_one() {
        let ctx = context("rbtest-abc-00");
        let specs = [
            ("web", ctx.container_http_spec("web", 1)),
            ("box", ctx.container_idle_spec("box")),
        ];
        for (app, spec) in specs {
            let config = Config::parse(&spec).unwrap();
            let command = &config.app[app].command;
            assert_eq!(command[..2], ["/bin/sh", "-c"], "{app}: {command:?}");
            assert!(command[2].starts_with(SIGTERM_TRAP), "{app}: {command:?}");
            assert!(command[2].ends_with("& wait"), "{app}: {command:?}");
        }
    }

    /// The trap wrapper, run by the host's `sh`: TERM ends it at once with
    /// status 0 while its long-running child is still going, and the trap
    /// stops that child too.
    ///
    /// The shell gets none of the test's stdio. Its child dies on its own
    /// schedule after the wrapper exits, and one holding the test's stdout
    /// or stderr kept nextest's capture pipes open past the test's exit,
    /// which a loaded host reported as a leak (#1516).
    #[tokio::test]
    async fn sigterm_wrapper_exits_promptly_while_its_child_runs() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        // The child writes its own pid, so TERM can't arrive before it runs.
        let script = exit_on_sigterm(&format!(
            "sh -c 'echo $$ > {}; exec sleep 30'",
            pid_file.display()
        ));
        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", &script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let started = std::time::Instant::now();
        let sleeper = loop {
            let written = std::fs::read_to_string(&pid_file).unwrap_or_default();
            if let Ok(pid) = written.trim().parse::<u32>() {
                break pid.to_string();
            }
            assert!(started.elapsed() < Duration::from_secs(20), "never ready");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let pid = child.id().unwrap().to_string();
        let killed = tokio::process::Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .await
            .unwrap();
        assert!(killed.success());

        let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("the wrapper ignored SIGTERM")
            .unwrap();
        assert_eq!(status.code(), Some(0));

        let started = std::time::Instant::now();
        loop {
            let alive = tokio::process::Command::new("kill")
                .args(["-0", &sleeper])
                .stderr(std::process::Stdio::null())
                .status()
                .await
                .unwrap();
            if !alive.success() {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "the trap left its child {sleeper} running"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[test]
    fn testapp_spec_args_appends_extra_flags() {
        let ctx = context("rbtest-abc-00");
        let toml = ctx.testapp_spec_args("web", "unhealthy-after", 1, &["--count", "3"]);
        let config = Config::parse(&toml).expect("valid TOML");
        let command = &config.app.get("web").unwrap().command;
        assert!(
            command.windows(2).any(|w| w == ["--count", "3"]),
            "{command:?}"
        );
    }

    #[test]
    fn two_apps_get_distinct_testapp_ports() {
        assert_ne!(testapp_port("web"), testapp_port("api"));
        // Deterministic between calls.
        assert_eq!(testapp_port("web"), testapp_port("web"));
        for name in ["web", "api", "redis", "worker"] {
            let port = testapp_port(name);
            assert!(TESTAPP_PORTS.contains(&port), "{name} -> {port}");
        }
    }

    /// Whether two half-open port ranges share a port.
    fn overlaps(a: &std::ops::Range<u16>, b: &std::ops::Range<u32>) -> bool {
        u32::from(a.start) < b.end && b.start < u32::from(a.end)
    }

    /// #3165: a test app binds its port on the node's host, so the port
    /// must be one nothing else on that host can be holding. The old range,
    /// 40000–59999, lay inside Linux's ephemeral range, so any outbound
    /// connection could take it first and the app exited as it started.
    #[test]
    fn testapp_ports_avoid_ephemeral_node_and_test_harness_ports() {
        let range = TESTAPP_PORTS;
        let forbidden: [(&str, std::ops::Range<u32>); 8] = [
            ("privileged ports", 0..1024),
            // `net.ipv4.ip_local_port_range`'s default.
            ("Linux's ephemeral range", 32_768..61_000),
            // `net.inet.ip.portrange.first` to `.last`.
            ("macOS's ephemeral range", 49_152..65_536),
            ("a node's default [network] port_range", {
                let ports = crate::config::node::PortRange::default();
                u32::from(ports.start)..u32::from(ports.end)
            }),
            (
                "the test lease range",
                u32::from(crate::testkit::ports::TEST_PORTS.start)
                    ..u32::from(crate::testkit::ports::TEST_PORTS.end),
            ),
            (
                "test nodes' workload ports",
                u32::from(crate::testkit::ports::TEST_WORKLOAD_PORTS.start)
                    ..u32::from(crate::testkit::ports::TEST_WORKLOAD_PORTS.end),
            ),
            ("the in-process suites' fixed ports", 15_000..27_000),
            ("the in-process suites' fixed ports", 30_000..31_000),
        ];
        for (name, forbidden) in &forbidden {
            assert!(
                !overlaps(&range, forbidden),
                "{range:?} overlaps {name} {forbidden:?}"
            );
        }

        let defaults = crate::config::node::NodeConfig::default();
        let own_ports = [
            ("the API", crate::appliance::console::remote::API_PORT),
            ("the claim listener", crate::appliance::claim::CLAIM_PORT),
            ("gossip", defaults.cluster.gossip_port),
            ("Raft", defaults.cluster.raft_port),
            ("reporting", defaults.cluster.reporting_port),
            ("the registry", defaults.images.registry_port),
            ("netlog", crate::os::netlog::DEFAULT_PORT),
            // macOS's AirPlay receiver listens on 5000 and 7000.
            ("AirPlay", 5000),
            ("AirPlay", 7000),
        ];
        for (name, port) in own_ports {
            assert!(!range.contains(&port), "{range:?} holds {name}'s {port}");
        }
    }

    /// Every app name a case hands to a `testapp_port` spec. Cases run
    /// concurrently, so no two of these may share a port. Add a case's new
    /// app name here.
    const CASE_APP_NAMES: &[&str] = &[
        "roll",
        "rollback",
        "history",
        "fw-target",
        "fw-allowed",
        "fw-target2",
        "fw-ok",
        "fw-blocked",
        "fw-target3",
        "fw-first",
        "fw-second",
        "fw-target4",
        "fw-listed",
        "fw-neighbour",
        "fw-target5",
        "fw-far",
        "fw-stranger",
        "fw-caller",
        "unhealthy",
        "notready",
        "execready",
        "hang",
        "slow",
        "registry-web",
        "ing-web",
        "ing-gone",
        "ing-listed",
        "proc-app",
        "sched-spread",
        "sched-pinned",
        "quota-a",
        "quota-b",
        "svc-two",
        "svc-scale",
        "svc-stop",
    ];

    #[test]
    fn concurrent_cases_never_share_a_testapp_port() {
        let mut taken = std::collections::BTreeMap::new();
        for name in CASE_APP_NAMES {
            let port = testapp_port(name);
            if let Some(other) = taken.insert(port, name) {
                panic!("{name} and {other} both get port {port}");
            }
        }
    }

    #[test]
    fn namespaces_are_unique_per_case_and_run() {
        let a = TestContext::namespace_for("4f2a91", 3);
        let b = TestContext::namespace_for("4f2a91", 4);
        let c = TestContext::namespace_for("99bb00", 3);
        assert_eq!(a, "rbtest-4f2a91-03");
        assert_ne!(a, b, "two cases in one run must not share a namespace");
        assert_ne!(a, c, "two runs must not share a namespace");
    }

    /// Teardown keys off this. A false positive here would let the runner
    /// stop an operator's apps, which is the worst thing this tool could do.
    #[test]
    fn only_runner_created_namespaces_are_recognised() {
        assert!(TestContext::is_test_namespace("rbtest-4f2a91-03"));
        assert!(TestContext::is_test_namespace("rbtest-anything"));

        assert!(!TestContext::is_test_namespace("default"));
        assert!(!TestContext::is_test_namespace("production"));
        // A namespace that merely starts with the letters must not match —
        // `rbtestingground` is somebody's real namespace.
        assert!(!TestContext::is_test_namespace("rbtestingground"));
        assert!(!TestContext::is_test_namespace("rbtest"));
        assert!(!TestContext::is_test_namespace("my-rbtest-01"));
    }
}
