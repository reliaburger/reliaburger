//! The node-side executor for task arrays.
//!
//! A task array checkpoints bounded grant progress and indexed outcomes. Its
//! production runner retains durable runtime ownership; bulk output is bounded
//! rather than persisted as ordinary per-job log files. A [`TaskPool`] runs the tasks of the
//! chunks this node holds through a shared set of slots (a semaphore),
//! retries failures inside the pool, and hands back per-task
//! [`TaskRecord`]s plus a per-chunk [`ChunkResult`] for the leader.
//!
//! Running a task is behind the [`TaskRunner`] trait, with two
//! fixtures: [`ProcessRunner`] spawns a real host process, and
//! [`FakeRunner`] computes an outcome from the index, for tests and
//! in-process benchmarks.
//!
//! The agent uses the owned runtime runner for both singleton and array jobs.

use std::future::Future;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::meat::index_set::IndexRangeSet;
use crate::meat::task_array::{ChunkId, TaskArraySpec, expand_argv, task_env};
use crate::meat::task_array_state::{ChunkResult, RetryCauses};

/// Bytes of output kept from the start of a task's stdout and stderr
/// together, and again from the end.
pub const OUTPUT_KEEP_BYTES: usize = 2048;

/// How long a cancelled task gets between SIGTERM and SIGKILL.
pub const CANCEL_GRACE: Duration = Duration::from_secs(10);

/// One attempt of one task, fully resolved: what to run and as whom.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskInvocation {
    /// Container template, when execution uses an owned runtime.
    pub template: Option<Arc<crate::config::job::JobSpec>>,
    /// The task's index.
    pub index: u32,
    /// Attempt number, starting at 1.
    pub attempt: u8,
    /// Host binary to run.
    pub program: PathBuf,
    /// Arguments with `{index}` already expanded.
    pub args: Vec<String>,
    /// Environment: the template's plain variables plus the task identity.
    pub env: Vec<(String, String)>,
    /// The run this attempt belongs to, for runners that log or track per
    /// run. The command sees the same facts as `RELIABURGER_*` variables.
    pub run: Option<RunIdentity>,
}

/// Typed copy of the run facts a runner needs, parsed once where the
/// invocation is built rather than searched for in `env` by every runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunIdentity {
    /// The task array (batch) id.
    pub batch_id: u64,
    /// Tasks in the whole array; 1 means a singleton job run.
    pub task_count: u32,
    /// The job's name, when the leader supplied one.
    pub job_name: Option<String>,
}

/// The job an assignment's tasks run for: the leader appends
/// `RELIABURGER_JOB_NAME` after the template's own variables, so the last
/// one wins.
pub fn job_name(env: &[(String, String)]) -> Option<&str> {
    env.iter()
        .rev()
        .find(|(key, _)| key == "RELIABURGER_JOB_NAME")
        .map(|(_, value)| value.as_str())
}

impl RunIdentity {
    /// A single-task run, whose output and logs are kept as the job's own.
    pub fn is_singleton(&self) -> bool {
        self.task_count == 1
    }
}

/// How one attempt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// The process exited with this code; 0 is success.
    Exited { code: i32 },
    /// The process was killed by a signal it didn't choose.
    Signalled { signal: i32 },
    /// The attempt ran past the task timeout and was killed.
    TimedOut,
    /// The attempt was refused before its command ran, because the job's
    /// spec is invalid or unsupported here: a missing binary, an image
    /// reference that doesn't parse, a runtime this node lacks. Retrying
    /// can't fix that, so the task fails at once.
    Refused { reason: String },
    /// The runtime, the host or a registry failed before the command ran:
    /// an image pull, a runc call, network or capture setup. The command
    /// never started, so another attempt can't run it twice, and it may
    /// get past the fault. Retried like any failed attempt (#889).
    LaunchFailed { reason: String },
    /// Execution may have occurred, but its exit status could not be established.
    Unknown { reason: String },
    /// The array was cancelled while the attempt ran.
    Cancelled,
}

impl AttemptOutcome {
    /// Whether the attempt succeeded.
    pub fn succeeded(&self) -> bool {
        matches!(self, Self::Exited { code: 0 })
    }

    /// Whether another attempt could turn out differently.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Exited { .. }
                | Self::Signalled { .. }
                | Self::TimedOut
                | Self::Unknown { .. }
                | Self::LaunchFailed { .. }
        ) && !self.succeeded()
    }
}

/// The first and last bytes a task wrote, interleaved from stdout and
/// stderr as they arrived.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapturedOutput {
    /// Up to [`OUTPUT_KEEP_BYTES`] from the start.
    pub head: Vec<u8>,
    /// Up to [`OUTPUT_KEEP_BYTES`] from the end, when there was more than
    /// fit in `head`.
    pub tail: Vec<u8>,
    /// Total bytes written.
    pub total_bytes: u64,
}

impl CapturedOutput {
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        self.total_bytes += bytes.len() as u64;
        let room = OUTPUT_KEEP_BYTES.saturating_sub(self.head.len());
        let (into_head, rest) = bytes.split_at(room.min(bytes.len()));
        self.head.extend_from_slice(into_head);
        self.tail.extend_from_slice(rest);
        if self.tail.len() > OUTPUT_KEEP_BYTES {
            let excess = self.tail.len() - OUTPUT_KEEP_BYTES;
            self.tail.drain(..excess);
        }
    }
}

/// The result of one attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    /// How it ended.
    pub outcome: AttemptOutcome,
    /// What it wrote.
    pub output: CapturedOutput,
    /// How long the command itself ran, when the runner can tell that apart
    /// from waiting for a slot, admission and setup. `None` means the caller's
    /// own measurement around [`TaskRunner::run`] is the best available.
    pub ran: Option<Duration>,
}

impl Attempt {
    /// An attempt refused before its command ran. The reason is its only
    /// output, so a failed task always says why (#786).
    pub fn refused(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self {
            output: Self::reason_output(&reason),
            outcome: AttemptOutcome::Refused { reason },
            ran: None,
        }
    }

    /// An attempt whose launch failed transiently before its command ran,
    /// with the reason as its output.
    pub fn launch_failed(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self {
            output: Self::reason_output(&reason),
            outcome: AttemptOutcome::LaunchFailed { reason },
            ran: None,
        }
    }

    fn reason_output(reason: &str) -> CapturedOutput {
        let mut output = CapturedOutput::default();
        output.push(reason.as_bytes());
        output.push(b"\n");
        output
    }
}

/// One sample of a run's verified commands and its executor callers on a
/// node, read at the same instant so that `active` never exceeds `callers`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandActivity {
    /// Commands whose start was verified and whose cleanup is not yet proved.
    pub active: u64,
    /// The run's executor callers, including preparation and resource wait.
    pub callers: u64,
}

/// Runs one attempt of one task.
///
/// A trait because there are two real implementations: the process
/// runner the node uses, and the fake the tests and benchmarks use.
pub trait TaskRunner: Send + Sync + 'static {
    /// Reusable slots retain a profile reservation, including idle time.
    fn owns_admission(&self, _task: &TaskInvocation) -> bool {
        false
    }

    /// Commands whose start was verified and whose cleanup is not yet proved.
    /// Unknown on backends without a command-level receipt; callers include
    /// resource wait and preparation, so their count cannot substitute for this.
    fn active_commands(
        &self,
        _batch_id: u64,
        _template: Option<&crate::config::job::JobSpec>,
    ) -> impl Future<Output = Option<u64>> + Send {
        async { None }
    }

    /// [`Self::active_commands`] together with the run's `callers` counter,
    /// both read at one instant. A command's caller is counted from before
    /// its start until after its cleanup, so a node that read the two apart
    /// could report a command without its caller (V02 candidate 5).
    fn command_activity(
        &self,
        _batch_id: u64,
        _template: Option<&crate::config::job::JobSpec>,
        _callers: &std::sync::atomic::AtomicU64,
    ) -> impl Future<Output = Option<CommandActivity>> + Send {
        async { None }
    }

    /// Reusable-pool slots this run's callers hold, from checkout to release.
    /// `None` when the runner doesn't run this template through a pool.
    fn busy_slots(
        &self,
        _batch_id: u64,
        _template: Option<&crate::config::job::JobSpec>,
    ) -> impl Future<Output = Option<u64>> + Send {
        async { None }
    }

    /// Run `task`, killing it after a nonzero `timeout` or when `cancel` fires.
    fn run(
        &self,
        task: &TaskInvocation,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Attempt> + Send;
}

/// A zero duration preserves jobs with no implicit wall-clock deadline.
pub(crate) async fn wait_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending::<()>().await,
    }
}

/// Spawns each attempt as a host process, directly: no shell, no owner
/// helper, stdin closed, output captured to a bounded head and tail.
#[derive(Debug, Clone)]
pub struct ProcessRunner {
    /// Time between SIGTERM and SIGKILL on cancel.
    pub cancel_grace: Duration,
}

impl Default for ProcessRunner {
    fn default() -> Self {
        Self {
            cancel_grace: CANCEL_GRACE,
        }
    }
}

impl TaskRunner for ProcessRunner {
    async fn run(
        &self,
        task: &TaskInvocation,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Attempt {
        let mut command = tokio::process::Command::new(&task.program);
        command
            .args(&task.args)
            .envs(task.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => return Attempt::refused(error.to_string()),
        };
        let output = Arc::new(tokio::sync::Mutex::new(CapturedOutput::default()));
        let mut readers = JoinSet::new();
        if let Some(stdout) = child.stdout.take() {
            readers.spawn(capture(stdout, Arc::clone(&output)));
        }
        if let Some(stderr) = child.stderr.take() {
            readers.spawn(capture(stderr, Arc::clone(&output)));
        }

        let outcome = tokio::select! {
            status = child.wait() => match status {
                Ok(status) => outcome_of(status),
                // The process started, so whether it finished is unknown.
                Err(error) => AttemptOutcome::Unknown { reason: error.to_string() },
            },
            () = wait_deadline((!timeout.is_zero()).then(|| tokio::time::Instant::now() + timeout)) => {
                kill_now(&mut child).await;
                AttemptOutcome::TimedOut
            }
            () = cancel.cancelled() => {
                terminate(&mut child, self.cancel_grace).await;
                AttemptOutcome::Cancelled
            }
        };
        // The pipes close when the process exits; a grandchild holding
        // them open mustn't hold the slot, so the drain is bounded too.
        let _ = tokio::time::timeout(Duration::from_secs(1), async {
            while readers.join_next().await.is_some() {}
        })
        .await;
        readers.abort_all();
        let output = output.lock().await.clone();
        Attempt {
            outcome,
            output,
            ran: None,
        }
    }
}

async fn capture(
    mut stream: impl AsyncRead + Unpin,
    output: Arc<tokio::sync::Mutex<CapturedOutput>>,
) {
    let mut buffer = [0u8; 4096];
    while let Ok(read) = stream.read(&mut buffer).await {
        if read == 0 {
            break;
        }
        output.lock().await.push(&buffer[..read]);
    }
}

#[cfg(unix)]
fn outcome_of(status: std::process::ExitStatus) -> AttemptOutcome {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => AttemptOutcome::Exited { code },
        (None, Some(signal)) => AttemptOutcome::Signalled { signal },
        (None, None) => AttemptOutcome::Exited { code: -1 },
    }
}

#[cfg(not(unix))]
fn outcome_of(status: std::process::ExitStatus) -> AttemptOutcome {
    AttemptOutcome::Exited {
        code: status.code().unwrap_or(-1),
    }
}

async fn kill_now(child: &mut tokio::process::Child) {
    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
}

/// SIGTERM, then SIGKILL after `grace` if the process is still there.
async fn terminate(child: &mut tokio::process::Child, grace: Duration) {
    #[cfg(unix)]
    if let Some(pid) = child.id().and_then(|id| i32::try_from(id).ok()) {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGTERM,
        );
        if tokio::time::timeout(grace, child.wait()).await.is_ok() {
            return;
        }
    }
    kill_now(child).await;
}

/// A runner that doesn't start processes: each attempt's outcome comes
/// from a function of the invocation, after an optional fixed delay. It
/// also records how many attempts ran at once, which is how the pool's
/// concurrency limit is tested. For tests and benchmarks.
pub struct FakeRunner {
    outcome: Box<dyn Fn(&TaskInvocation) -> AttemptOutcome + Send + Sync>,
    delay: Duration,
    running: AtomicU32,
    peak: AtomicU32,
    attempts: AtomicU64,
    gate: Option<Arc<Semaphore>>,
}

impl FakeRunner {
    /// A fake whose attempts end as `outcome` says, each taking `delay`.
    pub fn new(
        delay: Duration,
        outcome: impl Fn(&TaskInvocation) -> AttemptOutcome + Send + Sync + 'static,
    ) -> Self {
        Self {
            outcome: Box::new(outcome),
            delay,
            running: AtomicU32::new(0),
            peak: AtomicU32::new(0),
            attempts: AtomicU64::new(0),
            gate: None,
        }
    }

    /// Hold every attempt until `gate` gives it a permit, which it keeps,
    /// so a test decides how many attempts may finish however fast or slow
    /// the host is. Cancellation still ends an attempt waiting at the gate.
    pub fn with_gate(mut self, gate: Arc<Semaphore>) -> Self {
        self.gate = Some(gate);
        self
    }

    /// A fake where every attempt succeeds at once.
    pub fn always_succeeds() -> Self {
        Self::new(Duration::ZERO, |_| AttemptOutcome::Exited { code: 0 })
    }

    /// Most attempts that were running at the same moment.
    pub fn peak_concurrency(&self) -> u32 {
        self.peak.load(Ordering::SeqCst)
    }

    /// Attempts run so far.
    pub fn attempts(&self) -> u64 {
        self.attempts.load(Ordering::SeqCst)
    }
}

impl TaskRunner for FakeRunner {
    async fn run(
        &self,
        task: &TaskInvocation,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Attempt {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        let admitted = match &self.gate {
            None => true,
            Some(gate) => tokio::select! {
                permit = gate.acquire() => {
                    // A closed gate lets everything through.
                    if let Ok(permit) = permit {
                        permit.forget();
                    }
                    true
                }
                () = cancel.cancelled() => false,
            },
        };
        let outcome = if !admitted {
            AttemptOutcome::Cancelled
        } else if self.delay.is_zero() {
            // Yield once so concurrent attempts really overlap.
            tokio::task::yield_now().await;
            (self.outcome)(task)
        } else {
            tokio::select! {
                () = tokio::time::sleep(if timeout.is_zero() { self.delay } else { self.delay.min(timeout) }) => {
                    if !timeout.is_zero() && self.delay > timeout {
                        AttemptOutcome::TimedOut
                    } else {
                        (self.outcome)(task)
                    }
                }
                () = cancel.cancelled() => AttemptOutcome::Cancelled,
            }
        };
        self.running.fetch_sub(1, Ordering::SeqCst);
        Attempt {
            outcome,
            output: CapturedOutput::default(),
            ran: None,
        }
    }
}

/// What the pool needs to run one chunk.
#[derive(Debug, Clone)]
pub struct ChunkWork {
    /// Container template carried with the committed assignment.
    pub template: Option<Arc<crate::config::job::JobSpec>>,
    /// The array's batch id (goes into each task's environment).
    pub batch_id: u64,
    /// Count and policy.
    pub spec: TaskArraySpec,
    /// Which chunk.
    pub chunk: ChunkId,
    /// The leader's grant attempt, echoed back in the result.
    pub grant_attempt: u64,
    /// Explicit permission to repeat an attempt whose outcome is ambiguous.
    pub replay_unknown: bool,
    /// Host binary to run.
    pub program: PathBuf,
    /// Argument template, with `{index}` placeholders.
    pub args: Vec<String>,
    /// The template's plain environment variables.
    pub env: Vec<(String, String)>,
}

/// How a task ended after all its attempts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskFinal {
    /// An attempt exited 0.
    Succeeded,
    /// Every allowed attempt failed, or an attempt was refused.
    Failed,
    /// The array was cancelled before the task finished.
    NotRun,
}

/// The durable outcome of one task, as the ledger stores it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRecord {
    /// Durable leader grant generation; distinct from per-task retry count.
    pub grant_attempt: u64,
    /// The task's index.
    pub index: u32,
    /// Attempts made (0 if the task never started).
    pub attempts: u8,
    /// How it ended.
    pub outcome: TaskFinal,
    /// The last attempt's exit code, or the negated signal; `None` when
    /// there was no exit status (not run, timed out, never launched).
    pub exit_code: Option<i32>,
    /// Wall time of the last attempt, in milliseconds.
    pub run_ms: u32,
    /// The last failed attempt's output; kept only for failures.
    pub output: Option<CapturedOutput>,
    /// Why each earlier attempt failed, for the chunk report. The ledger
    /// doesn't store it: a record read back after a restart has none, and
    /// its retries are reported as unrecorded.
    pub retry_causes: RetryCauses,
}

/// What running one chunk produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkOutcome {
    /// The report for the leader.
    pub result: ChunkResult,
    /// One record per task, in index order, for the ledger.
    pub records: Vec<TaskRecord>,
}

/// Pool settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolConfig {
    /// Most attempts running at once on this node.
    pub concurrency: u32,
    /// First retry delay; doubles per attempt.
    pub backoff_base: Duration,
    /// Longest retry delay.
    pub backoff_cap: Duration,
}

impl PoolConfig {
    /// The node defaults: 100 ms doubling up to 5 s.
    pub fn with_concurrency(concurrency: u32) -> Self {
        Self {
            concurrency: concurrency.max(1),
            backoff_base: Duration::from_millis(100),
            backoff_cap: Duration::from_secs(5),
        }
    }

    /// Delay before attempt `next_attempt` (2 or later) of task `index`.
    /// Doubling from the base, capped, plus up to about 44% extra spread
    /// by index, so tasks that failed together don't retry together.
    /// Deterministic, so tests can predict it.
    pub fn retry_delay(&self, index: u32, next_attempt: u8) -> Duration {
        let doublings = u32::from(next_attempt.saturating_sub(2)).min(16);
        let delay = self
            .backoff_base
            .saturating_mul(1 << doublings)
            .min(self.backoff_cap);
        delay + delay * (index % 8) / 16
    }
}

/// Live counters for a pool, readable while it runs.
#[derive(Debug, Default)]
pub struct PoolCounters {
    /// Attempts started.
    pub attempts_started: AtomicU64,
    /// Attempts running now.
    pub running: AtomicU64,
    /// Tasks that succeeded.
    pub succeeded: AtomicU64,
    /// Tasks that failed for good.
    pub failed: AtomicU64,
    /// Retries (attempts after the first).
    pub retried: AtomicU64,
    /// Start lag of pooled commands: from the pool taking the attempt to the
    /// command starting, in the same power-of-two millisecond buckets as the
    /// final-attempt durations. Only runners that time their command (the
    /// reusable executors) contribute.
    pub start_lag_counts: [AtomicU64; 16],
    /// An ambiguous attempt is waiting for an operator decision.
    pub unknown: std::sync::atomic::AtomicBool,
    /// Why the attempt behind [`Self::unknown`] has an unknown outcome, the
    /// first one's reason, so the node's refusal can say it (#3025).
    unknown_reason: tokio::sync::Mutex<Option<String>>,
}

/// Most bytes of an unknown outcome's reason a node repeats in every sync.
const MAX_UNKNOWN_REASON_BYTES: usize = 512;

impl PoolCounters {
    /// Why the pool holds an unknown outcome, if it does: the first held
    /// attempt's reason, cut to [`MAX_UNKNOWN_REASON_BYTES`].
    pub async fn unknown_reason(&self) -> Option<String> {
        self.unknown_reason.lock().await.clone()
    }

    /// Hold an attempt's unknown `outcome` for an operator, keeping the
    /// first reason.
    async fn hold_unknown(&self, outcome: &AttemptOutcome) {
        let reason = match outcome {
            AttemptOutcome::Unknown { reason } => reason.as_str(),
            _ => "the attempt timed out",
        };
        let mut end = reason.len().min(MAX_UNKNOWN_REASON_BYTES);
        while !reason.is_char_boundary(end) {
            end -= 1;
        }
        self.unknown_reason
            .lock()
            .await
            .get_or_insert_with(|| reason[..end].to_string());
        self.unknown.store(true, Ordering::Relaxed);
    }

    /// Forget a held unknown outcome: the leader granted the chunks again.
    pub async fn clear_unknown(&self) {
        self.unknown.store(false, Ordering::Relaxed);
        *self.unknown_reason.lock().await = None;
    }
}

/// Launch failures one pool logs per window before it only counts them.
const LAUNCH_LOGS_PER_WINDOW: u32 = 20;

/// How long one window of launch-failure logging lasts.
const LAUNCH_LOG_WINDOW: Duration = Duration::from_secs(60);

/// Rate limit for logging launch failures. An array of a million tasks
/// whose image can't be pulled would otherwise write millions of lines.
#[derive(Debug, Default)]
struct LaunchLog {
    window: std::sync::Mutex<LaunchLogWindow>,
}

#[derive(Debug, Default)]
struct LaunchLogWindow {
    opened: Option<Instant>,
    logged: u32,
    suppressed: u64,
}

/// Whether to log one launch failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchLogAdmission {
    /// Log it, after saying how many the previous window left out.
    Log { suppressed: u64 },
    /// This window has logged its share; only count it.
    Suppress,
}

impl LaunchLog {
    fn admit(&self, now: Instant) -> LaunchLogAdmission {
        // A std mutex is fine here: the critical section is a few integer
        // updates in a synchronous call, and it is never held across an await.
        let mut window = self
            .window
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut suppressed = 0;
        if window
            .opened
            .is_none_or(|opened| now.saturating_duration_since(opened) >= LAUNCH_LOG_WINDOW)
        {
            suppressed = window.suppressed;
            *window = LaunchLogWindow {
                opened: Some(now),
                logged: 0,
                suppressed: 0,
            };
        }
        if window.logged < LAUNCH_LOGS_PER_WINDOW {
            window.logged += 1;
            LaunchLogAdmission::Log { suppressed }
        } else {
            window.suppressed += 1;
            LaunchLogAdmission::Suppress
        }
    }
}

/// A chunk's place in its pool's dispatch order, from
/// [`TaskPool::take_turn`].
///
/// A chunk starts taking slots only once every chunk ahead of it has
/// taken a slot for each of its tasks. So chunks finish one after
/// another, and each one's receipt can reach the leader while the
/// rest still run (#1030), instead of all of them advancing in
/// lockstep and finishing together.
pub struct DispatchTurn {
    /// Closes when the chunk ahead has dispatched all its tasks.
    previous: Option<tokio::sync::oneshot::Receiver<()>>,
    /// Dropped when this chunk has dispatched all its tasks, which lets
    /// the next chunk go. Nothing is ever sent on it.
    next: tokio::sync::oneshot::Sender<()>,
}

impl DispatchTurn {
    /// Wait until the chunks ahead have dispatched, or until `cancel`.
    /// Hold the returned sender while dispatching; dropping it lets the
    /// next chunk start. `None` means cancelled: the next chunk is then
    /// let go as soon as the ones ahead of this one have dispatched.
    async fn wait(self, cancel: &CancellationToken) -> Option<tokio::sync::oneshot::Sender<()>> {
        let Some(mut previous) = self.previous else {
            return Some(self.next);
        };
        let cancelled = tokio::select! {
            biased;
            _ = &mut previous => false,
            () = cancel.cancelled() => true,
        };
        if !cancelled {
            return Some(self.next);
        }
        // A cancelled chunk dispatches nothing, but the chunk behind it
        // still waits for the ones ahead of it.
        let next = self.next;
        tokio::spawn(async move {
            let _ = previous.await;
            drop(next);
        });
        None
    }
}

/// Runs the tasks of any number of chunks through one shared set of
/// slots. Several chunks can run at once; the slots, not the chunks,
/// bound the work, so the tail of one chunk overlaps the head of the next.
/// Chunks take slots in the order they took their [`DispatchTurn`].
pub struct TaskPool<R: TaskRunner> {
    runner: Arc<R>,
    config: PoolConfig,
    slots: Arc<Semaphore>,
    node_slots: Arc<Semaphore>,
    counters: Arc<PoolCounters>,
    budget: Option<Arc<super::execution_budget::ExecutionBudget>>,
    resources: crate::meat::Resources,
    launch_log: Arc<LaunchLog>,
    /// Fires when the node starts stopping: no new attempt starts after
    /// it, but running attempts carry on (#1965).
    draining: CancellationToken,
    /// The turn of the chunk that took one last. A std mutex: it is only
    /// held for a synchronous swap in [`Self::take_turn`], never across
    /// an await.
    last_turn: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

impl<R: TaskRunner> TaskPool<R> {
    /// A pool running attempts through `runner`.
    pub fn new(runner: Arc<R>, config: PoolConfig) -> Self {
        Self::with_node_slots(
            runner,
            config,
            Arc::new(Semaphore::new(config.concurrency.max(1) as usize)),
        )
    }

    /// An array pool sharing the node's admission limit with other arrays.
    pub fn with_node_slots(runner: Arc<R>, config: PoolConfig, node_slots: Arc<Semaphore>) -> Self {
        let permits = config.concurrency.max(1) as usize;
        Self {
            runner,
            config,
            slots: Arc::new(Semaphore::new(permits)),
            node_slots,
            counters: Arc::new(PoolCounters::default()),
            budget: None,
            resources: crate::meat::Resources::default(),
            launch_log: Arc::default(),
            draining: CancellationToken::new(),
            last_turn: std::sync::Mutex::new(None),
        }
    }

    /// Stop starting attempts once `draining` fires. Unlike a chunk's
    /// cancel token, it doesn't stop the attempts already running: they
    /// finish, or the node's restart finds them through the ledger. Every
    /// task that hasn't started, and every retry still to come, ends as
    /// not run, so a stopping node never uses up a task's attempts.
    pub fn with_draining(mut self, draining: CancellationToken) -> Self {
        self.draining = draining;
        self
    }

    /// Whether the node has started stopping.
    pub fn draining(&self) -> bool {
        self.draining.is_cancelled()
    }

    /// Take the next place in the dispatch order. Take it when the chunk
    /// is granted, not when its task first runs, so the order is the
    /// grant order whatever order the runtime polls the chunks in.
    pub fn take_turn(&self) -> DispatchTurn {
        let (next, closed) = tokio::sync::oneshot::channel();
        // A poisoned lock only means another chunk panicked mid-swap; the
        // value is a plain receiver, so keep going with it.
        let previous = match self.last_turn.lock() {
            Ok(mut last) => last.replace(closed),
            Err(poisoned) => poisoned.into_inner().replace(closed),
        };
        DispatchTurn { previous, next }
    }

    /// Account each running attempt against the shared application/task budget.
    pub fn with_budget(
        mut self,
        budget: Arc<super::execution_budget::ExecutionBudget>,
        resources: crate::meat::Resources,
    ) -> Self {
        self.budget = Some(budget);
        self.resources = resources;
        self
    }

    /// The live counters.
    pub fn counters(&self) -> &Arc<PoolCounters> {
        &self.counters
    }

    /// Run every task in the chunk and account for each one exactly once.
    /// On cancel, tasks not yet started count as not run and running ones
    /// are stopped.
    pub async fn run_chunk(&self, work: &ChunkWork, cancel: &CancellationToken) -> ChunkOutcome {
        self.resume_chunk(work, Vec::new(), cancel).await
    }

    /// Finish a chunk some of whose tasks already ended in an earlier run
    /// (read back from the ledger after a restart). Only the other tasks
    /// run. The result counts every task in the chunk; `records` holds
    /// only the new ones, since the earlier ones are already durable.
    /// `finished` holds at most one record per task: a terminal one
    /// (succeeded or failed) skips the task, and a not-run one, left by
    /// a drained node (#1965), runs it on from the attempts it had used.
    pub async fn resume_chunk(
        &self,
        work: &ChunkWork,
        finished: Vec<TaskRecord>,
        cancel: &CancellationToken,
    ) -> ChunkOutcome {
        self.resume_chunk_streaming(work, finished, cancel, None, self.take_turn())
            .await
    }

    /// Send each outcome as it finishes, allowing group commit during execution.
    /// The bounded channel applies backpressure if the disk cannot keep up.
    /// The chunk takes slots only once the chunks ahead of `turn` have.
    pub async fn resume_chunk_streaming(
        &self,
        work: &ChunkWork,
        finished: Vec<TaskRecord>,
        cancel: &CancellationToken,
        outcomes: Option<tokio::sync::mpsc::Sender<TaskRecord>>,
        turn: DispatchTurn,
    ) -> ChunkOutcome {
        let turn = turn.wait(cancel).await;
        let pending = Arc::new(Semaphore::new(1024));
        let (finished, drained): (Vec<_>, Vec<_>) = finished
            .into_iter()
            .partition(|record| record.outcome != TaskFinal::NotRun);
        let used: std::collections::HashMap<u32, u8> = drained
            .iter()
            .map(|record| (record.index, record.attempts))
            .collect();
        let mut done = IndexRangeSet::new();
        for record in &finished {
            done.insert(record.index);
        }
        // A chunk outside the array has no tasks, and so an empty result.
        let indices: Vec<u32> = work
            .spec
            .chunk_range(work.chunk)
            .into_iter()
            .flatten()
            .filter(|index| !done.contains(*index))
            .collect();
        let work = Arc::new(work.clone());
        let mut running = JoinSet::new();
        // Each spawned task's index, so one that panics still gets a record.
        let mut started: std::collections::HashMap<tokio::task::Id, u32> =
            std::collections::HashMap::new();
        let mut records = Vec::with_capacity(indices.len());
        for index in indices {
            let permit = tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                () = self.draining.cancelled() => None,
                permit = Arc::clone(&self.slots).acquire_owned() => permit.ok(),
            };
            let Some(permit) = permit else {
                records.push(TaskRecord {
                    grant_attempt: work.grant_attempt,
                    ..not_run(index)
                });
                continue;
            };
            // `pending` is this function's own semaphore and nothing closes
            // it, so acquiring can't fail.
            let pending_permit = Arc::clone(&pending)
                .acquire_owned()
                .await
                .expect("pending semaphore stays open");
            let task = TaskAttempts {
                runner: Arc::clone(&self.runner),
                config: self.config,
                slots: Arc::clone(&self.slots),
                node_slots: Arc::clone(&self.node_slots),
                counters: Arc::clone(&self.counters),
                budget: self.budget.clone(),
                resources: self.resources,
                work: Arc::clone(&work),
                cancel: cancel.clone(),
                draining: self.draining.clone(),
                launch_log: Arc::clone(&self.launch_log),
            };
            let outcomes = outcomes.clone();
            let task_grant = work.grant_attempt;
            let used = used.get(&index).copied().unwrap_or(0);
            let handle = running.spawn(async move {
                let mut record = task.run(index, permit, used).await;
                record.grant_attempt = task_grant;
                if let Some(sender) = outcomes {
                    // The writer owns capture from here. Keeping a second copy
                    // until a large chunk ends would multiply failure memory.
                    let output = record.output.take();
                    let _ = sender
                        .send(TaskRecord {
                            output,
                            ..record.clone()
                        })
                        .await;
                }
                drop(pending_permit);
                record
            });
            started.insert(handle.id(), index);
            while let Some(done) = running.try_join_next_with_id() {
                records.push(joined(&work, &mut started, done));
            }
        }
        // Every task holds a slot or has ended: the next chunk may start.
        drop(turn);
        while let Some(done) = running.join_next_with_id().await {
            records.push(joined(&work, &mut started, done));
        }
        records.sort_by_key(|record| record.index);
        let in_chunk = |record: &&TaskRecord| work.spec.chunk_of(record.index) == Some(work.chunk);
        ChunkOutcome {
            result: summarise(&work, finished.iter().filter(in_chunk).chain(&records)),
            records,
        }
    }
}

/// The record of one joined task. A task only fails to join if it
/// panicked (nothing aborts them); its outcome is then unknown, so it
/// counts as failed. Without a record the chunk's counts wouldn't add up
/// and the leader would refuse it on every sync (#2372).
fn joined(
    work: &ChunkWork,
    started: &mut std::collections::HashMap<tokio::task::Id, u32>,
    done: Result<(tokio::task::Id, TaskRecord), tokio::task::JoinError>,
) -> TaskRecord {
    match done {
        Ok((id, record)) => {
            started.remove(&id);
            record
        }
        Err(error) => {
            let index = started.remove(&error.id()).unwrap_or_default();
            crate::diag!(
                "bun: task array {}: chunk {} task {index} failed to finish: {error}",
                work.batch_id,
                work.chunk.0
            );
            TaskRecord {
                grant_attempt: work.grant_attempt,
                index,
                attempts: 1,
                outcome: TaskFinal::Failed,
                exit_code: None,
                run_ms: 0,
                output: None,
                retry_causes: RetryCauses::default(),
            }
        }
    }
}

fn not_run(index: u32) -> TaskRecord {
    TaskRecord {
        grant_attempt: 1,
        index,
        attempts: 0,
        outcome: TaskFinal::NotRun,
        exit_code: None,
        run_ms: 0,
        output: None,
        retry_causes: RetryCauses::default(),
    }
}

fn summarise<'a>(work: &ChunkWork, records: impl Iterator<Item = &'a TaskRecord>) -> ChunkResult {
    let mut result = ChunkResult {
        duration_counts: [0; 16],
        chunk: work.chunk,
        attempt: work.grant_attempt,
        succeeded: 0,
        failed_count: 0,
        failed_indices: IndexRangeSet::new(),
        not_run: 0,
        retried: 0,
        retry_causes: Default::default(),
    };
    for record in records {
        match record.outcome {
            TaskFinal::Succeeded => result.succeeded += 1,
            TaskFinal::Failed => {
                result.failed_count += 1;
                if result.failed_indices.range_count()
                    < crate::meat::task_array_state::MAX_CHUNK_FAILED_RANGES
                {
                    result.failed_indices.insert(record.index);
                }
            }
            TaskFinal::NotRun => result.not_run += 1,
        }
        if record.outcome != TaskFinal::NotRun {
            result.duration_counts[millisecond_bucket(record.run_ms)] += 1;
        }
        let retried = record.attempts.saturating_sub(1);
        result.retried += u32::from(retried);
        result.retry_causes.add(&record.retry_causes);
        let known = record.retry_causes.total().unwrap_or(u64::MAX);
        result.retry_causes.unrecorded += u64::from(retried).saturating_sub(known);
    }
    result
}

/// The power-of-two bucket (1, 2, 4, ... 16384 ms, then +Inf) holding `ms`.
pub fn millisecond_bucket(ms: u32) -> usize {
    (32 - ms.max(1).saturating_sub(1).leading_zeros()).min(15) as usize
}

/// The reason and verdict Bun logs for an attempt that never launched or
/// whose outcome is unknown, or `None` for one whose command ran and whose
/// output says what happened. An unknown outcome is kept nowhere else when
/// the job doesn't replay it: the run reports "unknown" and its task record
/// keeps no output, so this line is the only place its reason shows (#3025).
fn attempt_log_line(
    outcome: &AttemptOutcome,
    attempt: u8,
    max_attempts: u8,
    replay_unknown: bool,
) -> Option<(&str, &'static str)> {
    let retries_left = attempt < max_attempts;
    match outcome {
        AttemptOutcome::LaunchFailed { reason } if retries_left => {
            Some((reason, "launch failed, will retry"))
        }
        AttemptOutcome::LaunchFailed { reason } => {
            Some((reason, "launch failed, no attempts left"))
        }
        AttemptOutcome::Refused { reason } => Some((reason, "refused, not retrying")),
        AttemptOutcome::Unknown { reason } if !replay_unknown => Some((
            reason,
            "outcome unknown, held for an operator (replay_unknown is off)",
        )),
        AttemptOutcome::Unknown { reason } if retries_left => {
            Some((reason, "outcome unknown, will retry"))
        }
        AttemptOutcome::Unknown { reason } => Some((reason, "outcome unknown, no attempts left")),
        AttemptOutcome::Exited { .. }
        | AttemptOutcome::Signalled { .. }
        | AttemptOutcome::TimedOut
        | AttemptOutcome::Cancelled => None,
    }
}

/// Count why a failed attempt is about to be retried.
fn count_retry_cause(causes: &mut RetryCauses, failed: &AttemptOutcome) {
    match failed {
        AttemptOutcome::Exited { .. } => causes.exit_code += 1,
        AttemptOutcome::Signalled { .. } => causes.signal += 1,
        AttemptOutcome::TimedOut => causes.timeout += 1,
        AttemptOutcome::Unknown { .. } => causes.unknown += 1,
        AttemptOutcome::LaunchFailed { .. } => causes.launch += 1,
        // Neither is retried, so neither ever reaches a later attempt.
        AttemptOutcome::Refused { .. } | AttemptOutcome::Cancelled => {}
    }
}

/// One task's attempts, owned so it can run as its own tokio task.
struct TaskAttempts<R: TaskRunner> {
    runner: Arc<R>,
    config: PoolConfig,
    slots: Arc<Semaphore>,
    node_slots: Arc<Semaphore>,
    counters: Arc<PoolCounters>,
    budget: Option<Arc<super::execution_budget::ExecutionBudget>>,
    resources: crate::meat::Resources,
    work: Arc<ChunkWork>,
    cancel: CancellationToken,
    /// The pool's draining token: checked before every launch, never
    /// passed to the runner, so it stops no running attempt.
    draining: CancellationToken,
    launch_log: Arc<LaunchLog>,
}

impl<R: TaskRunner> TaskAttempts<R> {
    /// Run the task's attempts. `used` counts the attempts an earlier
    /// run of this grant already spent, so `max_attempts` bounds them all.
    async fn run(
        self,
        index: u32,
        first_permit: tokio::sync::OwnedSemaphorePermit,
        used: u8,
    ) -> TaskRecord {
        let spec = &self.work.spec;
        let timeout = Duration::from_secs(u64::from(spec.task_timeout_secs));
        let mut permit = Some(first_permit);
        let mut attempt = used;
        // Counted only once a later attempt really starts, so the causes
        // always sum to the record's `attempts - 1`.
        let mut causes = RetryCauses::default();
        let mut previous: Option<AttemptOutcome> = None;
        loop {
            attempt += 1;
            if permit.is_none() {
                let delay = self.config.retry_delay(index, attempt);
                permit = tokio::select! {
                    biased;
                    () = self.cancel.cancelled() => None,
                    () = self.draining.cancelled() => None,
                    permit = async {
                        tokio::time::sleep(delay).await;
                        Arc::clone(&self.slots).acquire_owned().await.ok()
                    } => permit,
                };
                if permit.is_none() {
                    return TaskRecord {
                        attempts: attempt - 1,
                        retry_causes: causes,
                        ..not_run(index)
                    };
                }
                self.counters.retried.fetch_add(1, Ordering::Relaxed);
            }
            let node_permit = tokio::select! {
                biased;
                () = self.cancel.cancelled() => None,
                () = self.draining.cancelled() => None,
                permit = Arc::clone(&self.node_slots).acquire_owned() => permit.ok(),
            };
            let Some(node_permit) = node_permit else {
                return TaskRecord {
                    attempts: attempt - 1,
                    retry_causes: causes,
                    ..not_run(index)
                };
            };
            let invocation = self.invocation(index, attempt);
            let lease = match &self.budget {
                _ if self.runner.owns_admission(&invocation) => None,
                Some(budget) => {
                    let lease = tokio::select! {
                        biased;
                        () = self.draining.cancelled() => None,
                        lease = budget.acquire(self.resources, &self.cancel) => lease,
                    };
                    match lease {
                        Some(lease) => Some(lease),
                        None => {
                            return TaskRecord {
                                attempts: attempt - 1,
                                retry_causes: causes,
                                ..not_run(index)
                            };
                        }
                    }
                }
                None => None,
            };
            // The last look before the launch (#1965). A stopping node
            // starts nothing: this attempt isn't counted, and the task
            // ends as not run for the restarted node to run. Checked
            // before the lease is quarantined, so dropping it here gives
            // its capacity straight back.
            if self.draining.is_cancelled() {
                return TaskRecord {
                    attempts: attempt - 1,
                    retry_causes: causes,
                    ..not_run(index)
                };
            }
            let mut resource_lease = lease.map(|lease| lease.quarantine_on_drop());
            if let Some(failed) = previous.take() {
                count_retry_cause(&mut causes, &failed);
            }
            self.counters
                .attempts_started
                .fetch_add(1, Ordering::Relaxed);
            self.counters.running.fetch_add(1, Ordering::Relaxed);
            let started = Instant::now();
            let result = self.runner.run(&invocation, timeout, &self.cancel).await;
            if let Some(ran) = result.ran {
                let lag = started.elapsed().saturating_sub(ran);
                let lag_ms = u32::try_from(lag.as_millis()).unwrap_or(u32::MAX);
                self.counters.start_lag_counts[millisecond_bucket(lag_ms)]
                    .fetch_add(1, Ordering::Relaxed);
            }
            // A pool-run task waits for its slot and admission inside `run`, so
            // prefer the runner's own measurement of the command.
            let ran = result.ran.unwrap_or_else(|| started.elapsed());
            let run_ms = u32::try_from(ran.as_millis()).unwrap_or(u32::MAX);
            self.counters.running.fetch_sub(1, Ordering::Relaxed);
            if let Some(lease) = resource_lease.as_mut() {
                lease.confirm_retired();
            }
            drop(permit.take());
            drop(node_permit);
            drop(resource_lease);
            self.log_launch_failure(index, attempt, &result.outcome);

            if !self.work.replay_unknown
                && matches!(
                    result.outcome,
                    AttemptOutcome::TimedOut | AttemptOutcome::Unknown { .. }
                )
            {
                self.counters.hold_unknown(&result.outcome).await;
                self.cancel.cancelled().await;
                return TaskRecord {
                    attempts: attempt,
                    retry_causes: causes,
                    ..not_run(index)
                };
            }
            let exit_code = match result.outcome {
                AttemptOutcome::Exited { code } => Some(code),
                AttemptOutcome::Signalled { signal } => Some(-signal),
                _ => None,
            };
            let record = TaskRecord {
                grant_attempt: 1,
                index,
                attempts: attempt,
                outcome: TaskFinal::Failed,
                exit_code,
                run_ms,
                output: None,
                retry_causes: causes,
            };
            if result.outcome.succeeded() {
                self.counters.succeeded.fetch_add(1, Ordering::Relaxed);
                return TaskRecord {
                    outcome: TaskFinal::Succeeded,
                    output: (self.work.spec.count == 1).then_some(result.output),
                    ..record
                };
            }
            if result.outcome == AttemptOutcome::Cancelled {
                return TaskRecord {
                    outcome: TaskFinal::NotRun,
                    ..record
                };
            }
            if !result.outcome.is_retryable() || attempt >= spec.max_attempts {
                self.counters.failed.fetch_add(1, Ordering::Relaxed);
                return TaskRecord {
                    output: Some(result.output),
                    ..record
                };
            }
            previous = Some(result.outcome);
        }
    }

    /// Say on stderr why an attempt never launched, or why its outcome is
    /// unknown, so the cause outlives the run's retained details (#889,
    /// #3025). Other failures ran the command, and their output already
    /// says what happened.
    fn log_launch_failure(&self, index: u32, attempt: u8, outcome: &AttemptOutcome) {
        let Some((reason, verdict)) = attempt_log_line(
            outcome,
            attempt,
            self.work.spec.max_attempts,
            self.work.replay_unknown,
        ) else {
            return;
        };
        let batch = self.work.batch_id;
        match self.launch_log.admit(Instant::now()) {
            LaunchLogAdmission::Suppress => {}
            LaunchLogAdmission::Log { suppressed } => {
                if suppressed > 0 {
                    crate::diag!(
                        "batch {batch}: {suppressed} earlier launch failures were not logged \
                         (at most {LAUNCH_LOGS_PER_WINDOW} every {}s)",
                        LAUNCH_LOG_WINDOW.as_secs()
                    );
                }
                crate::diag!(
                    "batch {batch} task {index} attempt {attempt}/{}: {verdict}: {reason}",
                    self.work.spec.max_attempts
                );
            }
        }
    }

    fn invocation(&self, index: u32, attempt: u8) -> TaskInvocation {
        let work = &self.work;
        let mut env = work.env.clone();
        env.extend(
            task_env(work.batch_id, work.spec.count, index, attempt)
                .into_iter()
                .map(|(key, value)| (key.to_string(), value)),
        );
        let job_name = job_name(&work.env).map(str::to_string);
        TaskInvocation {
            template: work.template.clone(),
            index,
            attempt,
            program: work.program.clone(),
            args: expand_argv(&work.args, index),
            env,
            run: Some(RunIdentity {
                batch_id: work.batch_id,
                task_count: work.spec.count,
                job_name,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work(count: u32, chunk_size: u32, chunk: u32) -> ChunkWork {
        ChunkWork {
            template: None,
            batch_id: 7,
            spec: TaskArraySpec {
                chunk_size,
                ..TaskArraySpec::with_count(count)
            },
            chunk: ChunkId(chunk),
            grant_attempt: 1,
            replay_unknown: true,
            program: PathBuf::from("/bin/sh"),
            args: vec!["-c".to_string(), "exit 0".to_string()],
            env: Vec::new(),
        }
    }

    fn fast(concurrency: u32) -> PoolConfig {
        PoolConfig {
            concurrency,
            backoff_base: Duration::from_millis(1),
            backoff_cap: Duration::from_millis(4),
        }
    }

    fn invocation(program: &str, args: &[&str]) -> TaskInvocation {
        TaskInvocation {
            template: None,
            index: 3,
            attempt: 1,
            program: PathBuf::from(program),
            args: args.iter().map(|a| a.to_string()).collect(),
            env: vec![("GREETING".to_string(), "hello".to_string())],
            run: None,
        }
    }

    // -- M3.1: runners ---------------------------------------------------

    #[tokio::test]
    async fn an_ambiguous_singleton_attempt_waits_for_operator_replay() {
        let runner = FakeRunner::new(Duration::ZERO, |_| AttemptOutcome::TimedOut);
        let pool = Arc::new(TaskPool::new(Arc::new(runner), fast(1)));
        let mut work = work(1, 1, 0);
        work.replay_unknown = false;
        let cancel = CancellationToken::new();
        let running = {
            let pool = pool.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move { pool.run_chunk(&work, &cancel).await })
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            while !pool.counters().unknown.load(Ordering::Relaxed) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(pool.counters().attempts_started.load(Ordering::Relaxed), 1);
        assert!(!running.is_finished());
        cancel.cancel();
        running.await.unwrap();
    }

    #[tokio::test]
    async fn a_held_unknown_outcome_keeps_its_reason_for_the_node_to_report() {
        // #3025: the run ended "unknown" and the node told the leader only
        // that, so `relish batch status` had no reason to show.
        for (outcome, expected) in [
            (
                AttemptOutcome::Unknown {
                    reason: "runc state unavailable: permission denied".into(),
                },
                "runc state unavailable: permission denied",
            ),
            (AttemptOutcome::TimedOut, "the attempt timed out"),
        ] {
            let runner = FakeRunner::new(Duration::ZERO, move |_| outcome.clone());
            let pool = Arc::new(TaskPool::new(Arc::new(runner), fast(1)));
            let mut work = work(1, 1, 0);
            work.replay_unknown = false;
            let cancel = CancellationToken::new();
            let running = {
                let pool = pool.clone();
                let cancel = cancel.clone();
                tokio::spawn(async move { pool.run_chunk(&work, &cancel).await })
            };
            tokio::time::timeout(Duration::from_secs(2), async {
                while !pool.counters().unknown.load(Ordering::Relaxed) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                pool.counters().unknown_reason().await.as_deref(),
                Some(expected)
            );
            cancel.cancel();
            running.await.unwrap();
        }
    }

    #[tokio::test]
    async fn process_runner_reports_the_exit_code() {
        let runner = ProcessRunner::default();
        let cancel = CancellationToken::new();
        let ok = runner
            .run(
                &invocation("/bin/sh", &["-c", "exit 0"]),
                Duration::from_secs(10),
                &cancel,
            )
            .await;
        assert_eq!(ok.outcome, AttemptOutcome::Exited { code: 0 });
        let failed = runner
            .run(
                &invocation("/bin/sh", &["-c", "exit 3"]),
                Duration::from_secs(10),
                &cancel,
            )
            .await;
        assert_eq!(failed.outcome, AttemptOutcome::Exited { code: 3 });
    }

    #[tokio::test]
    async fn process_runner_passes_arguments_and_environment_and_captures_output() {
        let runner = ProcessRunner::default();
        let attempt = runner
            .run(
                &invocation(
                    "/bin/sh",
                    &["-c", "echo \"$GREETING $0\"; echo oops >&2", "task-3"],
                ),
                Duration::from_secs(10),
                &CancellationToken::new(),
            )
            .await;
        assert_eq!(attempt.outcome, AttemptOutcome::Exited { code: 0 });
        let text = String::from_utf8_lossy(&attempt.output.head).to_string();
        assert!(text.contains("hello task-3"), "{text:?}");
        assert!(text.contains("oops"), "{text:?}");
    }

    #[tokio::test]
    async fn zero_timeout_preserves_unbounded_job_execution_and_cancellation() {
        let runner = ProcessRunner::default();
        let outcome = runner
            .run(
                &invocation("/bin/sh", &["-c", "sleep 0.05; exit 0"]),
                Duration::ZERO,
                &CancellationToken::new(),
            )
            .await;
        assert_eq!(outcome.outcome, AttemptOutcome::Exited { code: 0 });
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            trigger.cancel();
        });
        // Ignoring the cancel, the attempt would last the child's 30 s
        // (#2955).
        let outcome = tokio::time::timeout(
            Duration::from_secs(20),
            runner.run(
                &invocation("/bin/sh", &["-c", "exec sleep 30"]),
                Duration::ZERO,
                &cancel,
            ),
        )
        .await
        .unwrap();
        assert_eq!(outcome.outcome, AttemptOutcome::Cancelled);
    }

    #[tokio::test]
    async fn process_runner_kills_an_attempt_past_its_timeout() {
        let runner = ProcessRunner::default();
        let started = Instant::now();
        let attempt = runner
            .run(
                &invocation("/bin/sh", &["-c", "exec sleep 30"]),
                Duration::from_millis(200),
                &CancellationToken::new(),
            )
            .await;
        assert_eq!(attempt.outcome, AttemptOutcome::TimedOut);
        // Unkilled, the attempt would last the child's 30 s (#2955).
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[tokio::test]
    async fn process_runner_terminates_on_cancel() {
        // A grace far longer than the bound below: a runner that waited it
        // out instead of sending SIGTERM can't pass on a busy host (#2955).
        let runner = ProcessRunner {
            cancel_grace: Duration::from_secs(60),
        };
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            trigger.cancel();
        });
        let started = Instant::now();
        let attempt = runner
            .run(
                &invocation("/bin/sh", &["-c", "exec sleep 30"]),
                Duration::from_secs(60),
                &cancel,
            )
            .await;
        assert_eq!(attempt.outcome, AttemptOutcome::Cancelled);
        // SIGTERM ends `sleep` at once; no need to wait for the grace, or
        // for the child's 30 s.
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[tokio::test]
    async fn process_runner_refuses_a_missing_binary_and_keeps_the_reason() {
        let runner = ProcessRunner::default();
        let attempt = runner
            .run(
                &invocation("/nonexistent/rb-task", &[]),
                Duration::from_secs(10),
                &CancellationToken::new(),
            )
            .await;
        let AttemptOutcome::Refused { reason } = &attempt.outcome else {
            panic!("a missing binary was not refused: {attempt:?}");
        };
        assert!(!attempt.outcome.is_retryable());
        // The command never ran, so the reason is all its output says.
        assert_eq!(
            String::from_utf8_lossy(&attempt.output.head),
            format!("{reason}\n")
        );
    }

    /// #1030: every attempt of a chunk shares the chunk's template. Each
    /// used to carry its own deep copy of the job spec.
    #[tokio::test]
    async fn every_attempt_of_a_chunk_shares_one_template() {
        #[derive(Default)]
        struct Recording(std::sync::Mutex<Vec<Arc<crate::config::job::JobSpec>>>);
        impl TaskRunner for Recording {
            async fn run(
                &self,
                task: &TaskInvocation,
                _: Duration,
                _: &CancellationToken,
            ) -> Attempt {
                if let Some(template) = &task.template {
                    self.0.lock().unwrap().push(Arc::clone(template));
                }
                Attempt {
                    // One retry each, so later attempts are covered too.
                    outcome: AttemptOutcome::Exited {
                        code: i32::from(task.attempt == 1),
                    },
                    output: CapturedOutput::default(),
                    ran: None,
                }
            }
        }
        let runner = Arc::new(Recording::default());
        let pool = TaskPool::new(Arc::clone(&runner), fast(4));
        let mut work = work(8, 8, 0);
        work.spec.max_attempts = 2;
        work.template = Some(Arc::new(
            toml::from_str("runtime='process'\nexec='/bin/true'").unwrap(),
        ));
        let outcome = pool.run_chunk(&work, &CancellationToken::new()).await;
        assert_eq!(outcome.result.succeeded, 8);
        let seen = runner.0.lock().unwrap();
        assert_eq!(seen.len(), 16);
        let chunk = work.template.as_ref().unwrap();
        assert!(seen.iter().all(|template| Arc::ptr_eq(template, chunk)));
    }

    #[tokio::test]
    async fn streaming_failures_transfer_output_without_retaining_it_for_the_whole_chunk() {
        struct LoudRunner;
        impl TaskRunner for LoudRunner {
            async fn run(&self, _: &TaskInvocation, _: Duration, _: &CancellationToken) -> Attempt {
                Attempt {
                    outcome: AttemptOutcome::Exited { code: 1 },
                    output: CapturedOutput {
                        head: vec![b'x'; OUTPUT_KEEP_BYTES],
                        tail: vec![b'y'; OUTPUT_KEEP_BYTES],
                        total_bytes: (OUTPUT_KEEP_BYTES * 2) as u64,
                    },
                    ran: None,
                }
            }
        }
        let pool = TaskPool::new(Arc::new(LoudRunner), fast(4));
        let mut work = work(64, 64, 0);
        work.spec.max_attempts = 1;
        let cancel = CancellationToken::new();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let consume = async {
            let mut count = 0;
            while let Some(record) = rx.recv().await {
                let record: TaskRecord = record;
                assert_eq!(record.output.unwrap().head.len(), OUTPUT_KEEP_BYTES);
                count += 1;
            }
            count
        };
        let (outcome, count) = tokio::join!(
            pool.resume_chunk_streaming(&work, vec![], &cancel, Some(tx), pool.take_turn()),
            consume
        );
        assert_eq!(count, 64);
        assert_eq!(outcome.result.failed_count, 64);
        assert!(outcome.records.iter().all(|record| record.output.is_none()));
    }

    #[tokio::test]
    async fn pool_run_tasks_record_the_command_time_not_their_slot_wait() {
        // A reusable pool waits for a slot and admission inside `run`.
        struct Queued;
        impl TaskRunner for Queued {
            fn owns_admission(&self, _: &TaskInvocation) -> bool {
                true
            }
            async fn run(&self, _: &TaskInvocation, _: Duration, _: &CancellationToken) -> Attempt {
                tokio::time::sleep(Duration::from_millis(200)).await;
                Attempt {
                    outcome: AttemptOutcome::Exited { code: 0 },
                    output: CapturedOutput::default(),
                    ran: Some(Duration::from_millis(5)),
                }
            }
        }
        let pool = TaskPool::new(Arc::new(Queued), fast(1));
        let result = pool
            .run_chunk(&work(1, 1, 0), &CancellationToken::new())
            .await;
        assert_eq!(result.records[0].run_ms, 5);
    }

    #[tokio::test]
    async fn start_lag_counts_the_wait_before_a_pooled_command_starts() {
        struct Queued;
        impl TaskRunner for Queued {
            fn owns_admission(&self, _: &TaskInvocation) -> bool {
                true
            }
            async fn run(&self, _: &TaskInvocation, _: Duration, _: &CancellationToken) -> Attempt {
                // The runner waits 195 ms before its command starts, then
                // the command runs for whatever is left. A busy host can wake
                // the sleep late; that lateness counts as running time, not
                // waiting, so the wait the pool sees doesn't depend on how
                // late the timer fired (#2801).
                let began = Instant::now();
                tokio::time::sleep(Duration::from_millis(200)).await;
                Attempt {
                    outcome: AttemptOutcome::Exited { code: 0 },
                    output: CapturedOutput::default(),
                    ran: Some(began.elapsed().saturating_sub(Duration::from_millis(195))),
                }
            }
        }
        let pool = TaskPool::new(Arc::new(Queued), fast(1));
        pool.run_chunk(&work(1, 1, 0), &CancellationToken::new())
            .await;
        let counts: Vec<u64> = pool
            .counters()
            .start_lag_counts
            .iter()
            .map(|count| count.load(Ordering::Relaxed))
            .collect();
        // About 195 ms of waiting lands in the 129-256 ms bucket.
        assert_eq!(counts[8], 1, "{counts:?}");
        assert_eq!(counts.iter().sum::<u64>(), 1);

        // A runner that doesn't time its command contributes nothing.
        let unmeasured = TaskPool::new(Arc::new(FakeRunner::always_succeeds()), fast(1));
        unmeasured
            .run_chunk(&work(4, 4, 0), &CancellationToken::new())
            .await;
        assert!(
            unmeasured
                .counters()
                .start_lag_counts
                .iter()
                .all(|count| count.load(Ordering::Relaxed) == 0)
        );
    }

    #[test]
    fn millisecond_buckets_match_the_published_bounds() {
        assert_eq!(millisecond_bucket(0), 0);
        assert_eq!(millisecond_bucket(1), 0);
        assert_eq!(millisecond_bucket(2), 1);
        assert_eq!(millisecond_bucket(3), 2);
        assert_eq!(millisecond_bucket(256), 8);
        assert_eq!(millisecond_bucket(257), 9);
        assert_eq!(millisecond_bucket(16_384), 14);
        assert_eq!(millisecond_bucket(16_385), 15);
        assert_eq!(millisecond_bucket(u32::MAX), 15);
    }

    #[tokio::test]
    async fn singleton_success_preserves_selected_output() {
        struct Writes;
        impl TaskRunner for Writes {
            async fn run(&self, _: &TaskInvocation, _: Duration, _: &CancellationToken) -> Attempt {
                Attempt {
                    outcome: AttemptOutcome::Exited { code: 0 },
                    output: CapturedOutput {
                        head: b"result".to_vec(),
                        tail: vec![],
                        total_bytes: 6,
                    },
                    ran: None,
                }
            }
        }
        let pool = TaskPool::new(Arc::new(Writes), fast(1));
        let result = pool
            .run_chunk(&work(1, 1, 0), &CancellationToken::new())
            .await;
        assert_eq!(result.records[0].output.as_ref().unwrap().head, b"result");
    }

    #[test]
    fn sparse_failures_keep_exact_counts_with_a_bounded_control_preview() {
        let work = ChunkWork {
            batch_id: 1,
            template: None,
            spec: TaskArraySpec {
                chunk_size: 65_536,
                ..TaskArraySpec::with_count(65_536)
            },
            chunk: ChunkId(0),
            grant_attempt: 1,
            replay_unknown: true,
            program: "/unused".into(),
            args: vec![],
            env: vec![],
        };
        let records: Vec<_> = (0..65_536)
            .map(|index| TaskRecord {
                grant_attempt: 1,
                index,
                attempts: 1,
                outcome: if index % 2 == 0 {
                    TaskFinal::Failed
                } else {
                    TaskFinal::Succeeded
                },
                exit_code: Some((index % 2 == 0) as i32),
                run_ms: 1,
                output: None,
                retry_causes: RetryCauses::default(),
            })
            .collect();
        let result = summarise(&work, records.iter());
        assert_eq!(result.failed_count, 32_768);
        assert_eq!(result.failed_indices.range_count(), 256);
        assert!(serde_json::to_vec(&result).unwrap().len() < 4096);
        let mut state = crate::meat::task_array_state::TaskArrayState::new(work.spec, 0).unwrap();
        let node = crate::meat::NodeId("worker".into());
        state
            .grant(&node, &IndexRangeSet::from_range(0..=0))
            .unwrap();
        state.complete(&node, &result).unwrap();
        assert_eq!(state.summary().failed, 32_768);
        assert_eq!(state.failed_overflow, 32_512);
    }

    #[test]
    fn captured_output_keeps_a_bounded_head_and_tail() {
        let mut output = CapturedOutput::default();
        let chunk = vec![b'a'; 1000];
        for _ in 0..10 {
            output.push(&chunk);
        }
        output.push(b"THE END");
        assert_eq!(output.total_bytes, 10_007);
        assert_eq!(output.head.len(), OUTPUT_KEEP_BYTES);
        assert_eq!(output.tail.len(), OUTPUT_KEEP_BYTES);
        assert!(output.tail.ends_with(b"THE END"));

        let mut short = CapturedOutput::default();
        short.push(b"hi");
        assert_eq!(short.head, b"hi");
        assert!(short.tail.is_empty());
    }

    #[tokio::test]
    async fn fake_runner_outcome_comes_from_the_invocation() {
        let runner = FakeRunner::new(Duration::ZERO, |task| AttemptOutcome::Exited {
            code: i32::from(task.index % 2 == 1),
        });
        let cancel = CancellationToken::new();
        let mut task = invocation("/unused", &[]);
        task.index = 4;
        assert!(
            runner
                .run(&task, Duration::from_secs(1), &cancel)
                .await
                .outcome
                .succeeded()
        );
        task.index = 5;
        assert!(
            !runner
                .run(&task, Duration::from_secs(1), &cancel)
                .await
                .outcome
                .succeeded()
        );
        assert_eq!(runner.attempts(), 2);
    }

    #[tokio::test]
    async fn a_gated_fake_runner_finishes_one_attempt_per_permit() {
        let gate = Arc::new(Semaphore::new(1));
        let runner = FakeRunner::new(Duration::ZERO, |_| AttemptOutcome::Exited { code: 0 })
            .with_gate(gate.clone());
        let task = invocation("/unused", &[]);
        let cancel = CancellationToken::new();
        let first = runner.run(&task, Duration::from_secs(1), &cancel).await;
        assert!(first.outcome.succeeded());
        // No permit left: the next attempt waits until it's cancelled.
        let held = runner.run(&task, Duration::from_secs(1), &cancel);
        tokio::pin!(held);
        assert!(futures_util::poll!(held.as_mut()).is_pending());
        cancel.cancel();
        assert!(matches!(held.await.outcome, AttemptOutcome::Cancelled));
        assert_eq!(gate.available_permits(), 0);
    }

    // -- M3.2: the pool --------------------------------------------------

    #[test]
    fn retry_delay_doubles_up_to_the_cap_with_spread_by_index() {
        let config = PoolConfig::with_concurrency(4);
        assert_eq!(config.retry_delay(0, 2), Duration::from_millis(100));
        assert_eq!(config.retry_delay(0, 3), Duration::from_millis(200));
        assert_eq!(config.retry_delay(0, 10), Duration::from_secs(5));
        assert_eq!(config.retry_delay(4, 2), Duration::from_millis(125));
        assert!(config.retry_delay(7, 10) <= Duration::from_millis(7200));
    }

    #[tokio::test]
    async fn every_task_in_the_chunk_runs_once_and_is_accounted_for() {
        let runner = Arc::new(FakeRunner::always_succeeds());
        let pool = TaskPool::new(Arc::clone(&runner), fast(8));
        let outcome = pool
            .run_chunk(&work(2500, 1000, 2), &CancellationToken::new())
            .await;
        assert_eq!(outcome.result.chunk, ChunkId(2));
        assert_eq!(outcome.result.succeeded, 500);
        assert!(outcome.result.failed_indices.is_empty());
        assert_eq!(outcome.records.len(), 500);
        let indices: Vec<u32> = outcome.records.iter().map(|r| r.index).collect();
        assert_eq!(indices, (2000..2500).collect::<Vec<_>>());
        assert_eq!(runner.attempts(), 500);
    }

    /// #2372: a task whose future panics still gets a record, so the
    /// chunk's counts add up and the leader can retire it.
    #[tokio::test]
    async fn a_task_that_panics_is_still_accounted_for_in_its_chunk() {
        struct PanicsOnTwo;
        impl TaskRunner for PanicsOnTwo {
            async fn run(
                &self,
                task: &TaskInvocation,
                _: Duration,
                _: &CancellationToken,
            ) -> Attempt {
                assert_ne!(task.index, 2, "a runner bug");
                Attempt {
                    outcome: AttemptOutcome::Exited { code: 0 },
                    output: CapturedOutput::default(),
                    ran: None,
                }
            }
        }
        let pool = TaskPool::new(Arc::new(PanicsOnTwo), fast(4));
        let outcome = pool
            .run_chunk(&work(5, 5, 0), &CancellationToken::new())
            .await;
        let result = &outcome.result;
        assert_eq!(result.succeeded + result.failed_count + result.not_run, 5);
        assert_eq!(result.failed_count, 1);
        assert!(result.failed_indices.contains(2));
        let panicked = outcome
            .records
            .iter()
            .find(|record| record.index == 2)
            .expect("a record for the panicked task");
        assert_eq!(panicked.outcome, TaskFinal::Failed);
        assert_eq!(panicked.grant_attempt, 1);
        assert_eq!(outcome.records.len(), 5);
    }

    #[tokio::test]
    async fn resuming_a_chunk_runs_only_the_unfinished_tasks() {
        let runner = Arc::new(FakeRunner::always_succeeds());
        let pool = TaskPool::new(Arc::clone(&runner), fast(4));
        let earlier = |index, outcome| TaskRecord {
            grant_attempt: 1,
            index,
            attempts: 1,
            outcome,
            exit_code: Some(i32::from(outcome == TaskFinal::Failed)),
            run_ms: 1,
            output: None,
            retry_causes: RetryCauses::default(),
        };
        let finished = vec![
            earlier(100, TaskFinal::Succeeded),
            earlier(101, TaskFinal::Failed),
            earlier(150, TaskFinal::Succeeded),
            // Outside the chunk: ignored rather than miscounted.
            earlier(5, TaskFinal::Succeeded),
        ];
        let outcome = pool
            .resume_chunk(&work(200, 100, 1), finished, &CancellationToken::new())
            .await;
        assert_eq!(runner.attempts(), 97);
        assert_eq!(
            outcome.records.len(),
            97,
            "only new records go to the ledger"
        );
        assert!(
            outcome
                .records
                .iter()
                .all(|r| ![100, 101, 150].contains(&r.index))
        );
        assert_eq!(outcome.result.succeeded, 99);
        assert_eq!(
            outcome.result.failed_indices,
            IndexRangeSet::from_range(101..=101)
        );
    }

    #[tokio::test]
    async fn no_more_than_concurrency_attempts_run_at_once() {
        let runner = Arc::new(FakeRunner::new(Duration::from_millis(2), |_| {
            AttemptOutcome::Exited { code: 0 }
        }));
        let pool = TaskPool::new(Arc::clone(&runner), fast(4));
        let cancel = CancellationToken::new();
        let (first, second) = (work(200, 100, 0), work(200, 100, 1));
        // Two chunks at once share the same four slots.
        let (a, b) = tokio::join!(
            pool.run_chunk(&first, &cancel),
            pool.run_chunk(&second, &cancel),
        );
        assert_eq!(a.result.succeeded + b.result.succeeded, 200);
        assert!(
            runner.peak_concurrency() <= 4,
            "peak {}",
            runner.peak_concurrency()
        );
        assert!(runner.peak_concurrency() >= 2, "slots were never shared");
    }

    #[tokio::test]
    async fn chunks_sharing_slots_finish_in_the_order_they_arrived() {
        let runner = Arc::new(FakeRunner::new(Duration::from_millis(2), |_| {
            AttemptOutcome::Exited { code: 0 }
        }));
        let pool = Arc::new(TaskPool::new(Arc::clone(&runner), fast(2)));
        let cancel = CancellationToken::new();
        let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel();
        for chunk in 0..4 {
            let (pool, cancel, runner, done) = (
                Arc::clone(&pool),
                cancel.clone(),
                Arc::clone(&runner),
                done_tx.clone(),
            );
            tokio::spawn(async move {
                let outcome = pool.run_chunk(&work(32, 8, chunk), &cancel).await;
                let _ = done.send((chunk, outcome.result.succeeded, runner.attempts()));
            });
        }
        drop(done_tx);
        let mut finished = Vec::new();
        while let Some(done) = done_rx.recv().await {
            finished.push(done);
        }
        let order: Vec<u32> = finished.iter().map(|&(chunk, ..)| chunk).collect();
        assert_eq!(order, vec![0, 1, 2, 3], "{finished:?}");
        assert!(finished.iter().all(|&(_, succeeded, _)| succeeded == 8));
        // In lockstep the first chunk ends only when nearly all 32 tasks
        // have started. In order, it ends after its own eight and the
        // next chunk's first few.
        let (_, _, started_by_first) = finished[0];
        assert!(
            started_by_first <= 12,
            "the first chunk finished only after {started_by_first} of 32 attempts started"
        );
    }

    #[tokio::test]
    async fn a_chunk_cancelled_while_queued_ends_at_once_and_keeps_the_order_behind_it() {
        let runner = Arc::new(FakeRunner::new(Duration::from_millis(2), |_| {
            AttemptOutcome::Exited { code: 0 }
        }));
        let pool = Arc::new(TaskPool::new(Arc::clone(&runner), fast(1)));
        let queued = CancellationToken::new();
        let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel();
        for chunk in 0..3 {
            let cancel = if chunk == 1 {
                queued.clone()
            } else {
                CancellationToken::new()
            };
            let (pool, runner, done) = (Arc::clone(&pool), Arc::clone(&runner), done_tx.clone());
            tokio::spawn(async move {
                let outcome = pool.run_chunk(&work(30, 10, chunk), &cancel).await;
                let _ = done.send((chunk, outcome.result.not_run, runner.attempts()));
            });
        }
        drop(done_tx);
        tokio::task::yield_now().await;
        queued.cancel();
        let mut finished = Vec::new();
        while let Some(done) = done_rx.recv().await {
            finished.push(done);
        }
        let order: Vec<(u32, u32)> = finished.iter().map(|&(c, n, _)| (c, n)).collect();
        assert_eq!(order, vec![(1, 10), (0, 0), (2, 0)], "{finished:?}");
        // Chunk 2 still waited for chunk 0 rather than sharing its slot.
        assert!(finished[1].2 <= 11, "{finished:?}");
    }

    // -- #1965: a stopping node starts no new attempts --------------------

    #[tokio::test]
    async fn a_draining_pool_retries_nothing_and_leaves_the_task_not_run() {
        // The first attempt fails, and the node starts stopping while it
        // runs. Without draining, the task would use all its attempts and
        // fail for good.
        let draining = CancellationToken::new();
        let stop = draining.clone();
        let runner = Arc::new(FakeRunner::new(Duration::ZERO, move |_| {
            stop.cancel();
            AttemptOutcome::Exited { code: 1 }
        }));
        let pool = TaskPool::new(Arc::clone(&runner), fast(1)).with_draining(draining);
        let mut chunk = work(1, 1, 0);
        chunk.spec.max_attempts = 3;
        let outcome = pool.run_chunk(&chunk, &CancellationToken::new()).await;
        assert_eq!(runner.attempts(), 1, "no attempt starts after the stop");
        let record = &outcome.records[0];
        assert_eq!(record.outcome, TaskFinal::NotRun);
        assert_eq!(record.attempts, 1);
        assert_eq!(record.exit_code, None);
        assert_eq!(record.output, None);
        assert_eq!(outcome.result.not_run, 1);
        assert_eq!(outcome.result.failed_count, 0);
        assert_eq!(pool.counters().failed.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_draining_pool_launches_no_task_that_had_not_started() {
        let draining = CancellationToken::new();
        draining.cancel();
        let runner = Arc::new(FakeRunner::always_succeeds());
        let pool = TaskPool::new(Arc::clone(&runner), fast(4)).with_draining(draining);
        let outcome = pool
            .run_chunk(&work(10, 10, 0), &CancellationToken::new())
            .await;
        assert_eq!(runner.attempts(), 0);
        assert_eq!(outcome.result.not_run, 10);
        assert!(
            outcome
                .records
                .iter()
                .all(|r| r.outcome == TaskFinal::NotRun && r.attempts == 0)
        );
    }

    #[tokio::test]
    async fn a_resumed_not_run_record_continues_the_tasks_attempt_count() {
        // A drained task's ledger record says how many attempts it had
        // used. The restart carries on from there rather than starting
        // the count again, so `max_attempts` stays the limit.
        let runner = Arc::new(FakeRunner::new(Duration::ZERO, |_| {
            AttemptOutcome::Exited { code: 1 }
        }));
        let pool = TaskPool::new(Arc::clone(&runner), fast(1));
        let mut chunk = work(1, 1, 0);
        chunk.spec.max_attempts = 3;
        let drained = TaskRecord {
            attempts: 1,
            ..not_run(0)
        };
        let outcome = pool
            .resume_chunk(&chunk, vec![drained], &CancellationToken::new())
            .await;
        assert_eq!(runner.attempts(), 2);
        let record = &outcome.records[0];
        assert_eq!(record.outcome, TaskFinal::Failed);
        assert_eq!(record.attempts, 3);
        assert_eq!(outcome.result.failed_count, 1);
        assert_eq!(outcome.result.not_run, 0);
        assert_eq!(outcome.result.retried, 2);
        // The attempt before the restart left no cause behind.
        assert_eq!(outcome.result.retry_causes.unrecorded, 1);
        assert_eq!(outcome.result.retry_causes.exit_code, 1);
    }

    #[tokio::test]
    async fn draining_lets_a_running_attempt_finish() {
        // Draining isn't cancelling: the attempt already running keeps
        // its process and its result.
        let draining = CancellationToken::new();
        let runner = Arc::new(FakeRunner::new(Duration::from_millis(200), |_| {
            AttemptOutcome::Exited { code: 0 }
        }));
        let pool =
            Arc::new(TaskPool::new(Arc::clone(&runner), fast(1)).with_draining(draining.clone()));
        let running = {
            let pool = Arc::clone(&pool);
            tokio::spawn(async move {
                pool.run_chunk(&work(1, 1, 0), &CancellationToken::new())
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            while runner.attempts() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        draining.cancel();
        let outcome = running.await.unwrap();
        assert_eq!(outcome.records[0].outcome, TaskFinal::Succeeded);
        assert_eq!(runner.attempts(), 1);
    }

    #[tokio::test]
    async fn failures_are_retried_up_to_max_attempts() {
        // Index % 10 == 1 fails once then succeeds; index % 10 == 2 always fails.
        let runner = Arc::new(FakeRunner::new(Duration::ZERO, |task| {
            let fails = match task.index % 10 {
                1 => task.attempt == 1,
                2 => true,
                _ => false,
            };
            AttemptOutcome::Exited {
                code: i32::from(fails),
            }
        }));
        let pool = TaskPool::new(Arc::clone(&runner), fast(4));
        let outcome = pool
            .run_chunk(&work(100, 100, 0), &CancellationToken::new())
            .await;
        let result = &outcome.result;
        assert_eq!(result.succeeded, 90);
        assert_eq!(result.failed_indices.len(), 10);
        assert!(result.failed_indices.contains(42));
        // 10 tasks retried once, 10 tasks retried twice (3 attempts).
        assert_eq!(result.retried, 10 + 20);
        assert_eq!(
            result.retry_causes,
            RetryCauses {
                exit_code: 30,
                ..RetryCauses::default()
            }
        );
        assert_eq!(runner.attempts(), 80 + 10 * 2 + 10 * 3);
        let failed = outcome.records.iter().find(|r| r.index == 42).unwrap();
        assert_eq!(failed.attempts, 3);
        assert_eq!(failed.exit_code, Some(1));
        assert!(failed.output.is_some());
        let counters = pool.counters();
        assert_eq!(counters.succeeded.load(Ordering::Relaxed), 90);
        assert_eq!(counters.failed.load(Ordering::Relaxed), 10);
        assert_eq!(counters.retried.load(Ordering::Relaxed), 30);
    }

    #[tokio::test]
    async fn retry_causes_record_why_each_recovered_attempt_failed() {
        // Each index fails its first attempt a different way, then succeeds.
        let runner = Arc::new(FakeRunner::new(Duration::ZERO, |task| {
            if task.attempt > 1 {
                return AttemptOutcome::Exited { code: 0 };
            }
            match task.index % 5 {
                0 => AttemptOutcome::Exited { code: 3 },
                1 => AttemptOutcome::Signalled { signal: 9 },
                2 => AttemptOutcome::TimedOut,
                3 => AttemptOutcome::Unknown {
                    reason: "lost helper".into(),
                },
                _ => AttemptOutcome::LaunchFailed {
                    reason: "registry unavailable".into(),
                },
            }
        }));
        let pool = TaskPool::new(Arc::clone(&runner), fast(4));
        let outcome = pool
            .run_chunk(&work(10, 10, 0), &CancellationToken::new())
            .await;
        assert_eq!(outcome.result.succeeded, 10);
        assert_eq!(outcome.result.retried, 10);
        assert_eq!(
            outcome.result.retry_causes,
            RetryCauses {
                exit_code: 2,
                signal: 2,
                timeout: 2,
                unknown: 2,
                launch: 2,
                unrecorded: 0,
            }
        );
    }

    #[tokio::test]
    async fn retries_read_back_from_the_ledger_count_as_unrecorded() {
        let runner = Arc::new(FakeRunner::always_succeeds());
        let pool = TaskPool::new(Arc::clone(&runner), fast(4));
        // Decoded ledger records keep their attempt count but not the causes.
        let earlier = TaskRecord {
            grant_attempt: 1,
            index: 3,
            attempts: 3,
            outcome: TaskFinal::Succeeded,
            exit_code: Some(0),
            run_ms: 1,
            output: None,
            retry_causes: RetryCauses::default(),
        };
        let outcome = pool
            .resume_chunk(&work(10, 10, 0), vec![earlier], &CancellationToken::new())
            .await;
        assert_eq!(outcome.result.retried, 2);
        assert_eq!(outcome.result.retry_causes.unrecorded, 2);
        assert_eq!(outcome.result.retry_causes.total(), Some(2));
    }

    #[tokio::test]
    async fn refused_attempts_are_not_retried() {
        let runner = Arc::new(FakeRunner::new(Duration::ZERO, |_| {
            AttemptOutcome::Refused {
                reason: "no such file".to_string(),
            }
        }));
        let pool = TaskPool::new(Arc::clone(&runner), fast(4));
        let outcome = pool
            .run_chunk(&work(10, 10, 0), &CancellationToken::new())
            .await;
        assert_eq!(outcome.result.failed_indices.len(), 10);
        assert_eq!(outcome.result.retried, 0);
        assert_eq!(runner.attempts(), 10);
        assert_eq!(pool.counters().failed.load(Ordering::Relaxed), 10);
    }

    // -- #889: launch failures --------------------------------------------

    fn launch_failed() -> AttemptOutcome {
        AttemptOutcome::LaunchFailed {
            reason: "registry leader refused proposal: 503".to_string(),
        }
    }

    #[test]
    fn a_launch_failure_is_retryable_and_a_refusal_is_not() {
        assert!(launch_failed().is_retryable());
        assert!(!launch_failed().succeeded());
        let refused = AttemptOutcome::Refused {
            reason: "invalid image reference".to_string(),
        };
        assert!(!refused.is_retryable());
    }

    #[tokio::test]
    async fn a_launch_failure_retries_until_max_attempts() {
        let runner = Arc::new(FakeRunner::new(Duration::ZERO, |_| launch_failed()));
        let pool = TaskPool::new(Arc::clone(&runner), fast(2));
        let mut chunk = work(4, 4, 0);
        chunk.spec.max_attempts = 3;
        let outcome = pool.run_chunk(&chunk, &CancellationToken::new()).await;
        assert_eq!(outcome.result.failed_count, 4);
        assert_eq!(outcome.result.retried, 8);
        assert_eq!(outcome.result.retry_causes.launch, 8);
        assert_eq!(outcome.result.retry_causes.total(), Some(8));
        assert_eq!(runner.attempts(), 12);
        for record in &outcome.records {
            assert_eq!(record.attempts, 3);
            assert_eq!(record.outcome, TaskFinal::Failed);
            assert_eq!(record.exit_code, None);
        }
        let counters = pool.counters();
        assert_eq!(counters.retried.load(Ordering::Relaxed), 8);
        assert_eq!(counters.attempts_started.load(Ordering::Relaxed), 12);
        assert_eq!(counters.failed.load(Ordering::Relaxed), 4);
    }

    #[tokio::test]
    async fn a_task_whose_first_launch_failed_succeeds_on_its_retry() {
        let runner = Arc::new(FakeRunner::new(Duration::ZERO, |task| {
            if task.attempt == 1 {
                launch_failed()
            } else {
                AttemptOutcome::Exited { code: 0 }
            }
        }));
        let pool = TaskPool::new(Arc::clone(&runner), fast(2));
        let outcome = pool
            .run_chunk(&work(6, 6, 0), &CancellationToken::new())
            .await;
        assert_eq!(outcome.result.succeeded, 6);
        assert_eq!(outcome.result.retried, 6);
        assert_eq!(outcome.result.retry_causes.launch, 6);
    }

    #[tokio::test]
    async fn a_singleton_retries_a_launch_failure_without_waiting_for_replay() {
        // The command never ran, so retrying can't run it twice: unlike an
        // unknown outcome, this needs no operator decision.
        let runner = Arc::new(FakeRunner::new(Duration::ZERO, |task| {
            if task.attempt == 1 {
                launch_failed()
            } else {
                AttemptOutcome::Exited { code: 0 }
            }
        }));
        let pool = TaskPool::new(Arc::clone(&runner), fast(1));
        let mut chunk = work(1, 1, 0);
        chunk.replay_unknown = false;
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            pool.run_chunk(&chunk, &CancellationToken::new()),
        )
        .await
        .unwrap();
        assert_eq!(outcome.result.succeeded, 1);
        assert_eq!(outcome.records[0].attempts, 2);
        assert!(!pool.counters().unknown.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn cancelling_during_a_launch_retry_backoff_runs_no_further_attempt() {
        let runner = Arc::new(FakeRunner::new(Duration::ZERO, |_| launch_failed()));
        let config = PoolConfig {
            concurrency: 1,
            backoff_base: Duration::from_secs(60),
            backoff_cap: Duration::from_secs(60),
        };
        let pool = Arc::new(TaskPool::new(Arc::clone(&runner), config));
        let cancel = CancellationToken::new();
        let running = {
            let pool = Arc::clone(&pool);
            let cancel = cancel.clone();
            tokio::spawn(async move { pool.run_chunk(&work(1, 1, 0), &cancel).await })
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while runner.attempts() < 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        cancel.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(runner.attempts(), 1);
        assert_eq!(outcome.records[0].outcome, TaskFinal::NotRun);
        assert_eq!(outcome.records[0].attempts, 1);
        assert_eq!(outcome.result.retried, 0);
        assert_eq!(pool.counters().retried.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_task_that_never_launches_keeps_the_last_reason_as_its_output() {
        struct Unpullable;
        impl TaskRunner for Unpullable {
            async fn run(
                &self,
                task: &TaskInvocation,
                _: Duration,
                _: &CancellationToken,
            ) -> Attempt {
                Attempt::launch_failed(format!("pull failed on attempt {}", task.attempt))
            }
        }
        let pool = TaskPool::new(Arc::new(Unpullable), fast(1));
        let mut chunk = work(1, 1, 0);
        chunk.spec.max_attempts = 2;
        let outcome = pool.run_chunk(&chunk, &CancellationToken::new()).await;
        let record = &outcome.records[0];
        assert_eq!(record.outcome, TaskFinal::Failed);
        assert_eq!(record.attempts, 2);
        let output = record.output.as_ref().unwrap();
        assert_eq!(output.head, b"pull failed on attempt 2\n");
    }

    #[test]
    fn an_unknown_outcome_is_logged_with_its_reason() {
        // #3025: a cron run that ended unknown before its container started
        // left nothing on stderr, so the tester had no reason to go on.
        let unknown = AttemptOutcome::Unknown {
            reason: "runc start failed: exit status 1".to_string(),
        };
        assert_eq!(
            attempt_log_line(&unknown, 1, 3, false),
            Some((
                "runc start failed: exit status 1",
                "outcome unknown, held for an operator (replay_unknown is off)"
            ))
        );
        assert_eq!(
            attempt_log_line(&unknown, 1, 3, true),
            Some((
                "runc start failed: exit status 1",
                "outcome unknown, will retry"
            ))
        );
        assert_eq!(
            attempt_log_line(&unknown, 3, 3, true),
            Some((
                "runc start failed: exit status 1",
                "outcome unknown, no attempts left"
            ))
        );
    }

    #[test]
    fn launch_failures_and_refusals_keep_their_log_lines() {
        assert_eq!(
            attempt_log_line(&launch_failed(), 1, 2, false),
            Some((
                "registry leader refused proposal: 503",
                "launch failed, will retry"
            ))
        );
        assert_eq!(
            attempt_log_line(&launch_failed(), 2, 2, false),
            Some((
                "registry leader refused proposal: 503",
                "launch failed, no attempts left"
            ))
        );
        let refused = AttemptOutcome::Refused {
            reason: "invalid image reference".to_string(),
        };
        assert_eq!(
            attempt_log_line(&refused, 1, 2, false),
            Some(("invalid image reference", "refused, not retrying"))
        );
        // A command that ran says what happened in its own output.
        assert_eq!(
            attempt_log_line(&AttemptOutcome::Exited { code: 1 }, 1, 1, false),
            None
        );
    }

    #[test]
    fn launch_failure_logs_are_limited_per_window_and_count_the_rest() {
        let log = LaunchLog::default();
        let start = Instant::now();
        for _ in 0..LAUNCH_LOGS_PER_WINDOW {
            assert_eq!(log.admit(start), LaunchLogAdmission::Log { suppressed: 0 });
        }
        assert_eq!(log.admit(start), LaunchLogAdmission::Suppress);
        assert_eq!(
            log.admit(start + LAUNCH_LOG_WINDOW / 2),
            LaunchLogAdmission::Suppress
        );
        // The next window logs again and says how many the last one hid.
        assert_eq!(
            log.admit(start + LAUNCH_LOG_WINDOW),
            LaunchLogAdmission::Log { suppressed: 2 }
        );
        assert_eq!(
            log.admit(start + LAUNCH_LOG_WINDOW),
            LaunchLogAdmission::Log { suppressed: 0 }
        );
    }

    #[tokio::test]
    async fn cancelling_stops_admission_and_accounts_for_every_task() {
        let runner = Arc::new(FakeRunner::new(Duration::from_millis(20), |_| {
            AttemptOutcome::Exited { code: 0 }
        }));
        let pool = TaskPool::new(Arc::clone(&runner), fast(2));
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            trigger.cancel();
        });
        let outcome = pool.run_chunk(&work(1000, 1000, 0), &cancel).await;
        let result = &outcome.result;
        assert!(result.not_run > 900, "not run: {}", result.not_run);
        assert_eq!(
            u64::from(result.succeeded) + result.failed_indices.len() + u64::from(result.not_run),
            1000
        );
        assert_eq!(outcome.records.len(), 1000);
    }

    #[tokio::test]
    async fn tasks_see_their_expanded_arguments_and_identity() {
        let runner = Arc::new(FakeRunner::new(Duration::ZERO, |task| {
            let index = task.index.to_string();
            let env_ok = task
                .env
                .contains(&("RELIABURGER_TASK_INDEX".to_string(), index.clone()))
                && task
                    .env
                    .contains(&("RELIABURGER_BATCH_ID".to_string(), "7".to_string()))
                && task.env.contains(&("PLAIN".to_string(), "yes".to_string()));
            let args_ok = task.args == vec!["square".to_string(), index];
            AttemptOutcome::Exited {
                code: i32::from(!(env_ok && args_ok)),
            }
        }));
        let pool = TaskPool::new(Arc::clone(&runner), fast(4));
        let mut chunk = work(64, 64, 0);
        chunk.args = vec!["square".to_string(), "{index}".to_string()];
        chunk.env = vec![("PLAIN".to_string(), "yes".to_string())];
        let outcome = pool.run_chunk(&chunk, &CancellationToken::new()).await;
        assert_eq!(
            outcome.result.succeeded, 64,
            "{:?}",
            outcome.result.failed_indices
        );
    }

    #[tokio::test]
    async fn a_real_process_chunk_runs_end_to_end() {
        let pool = TaskPool::new(Arc::new(ProcessRunner::default()), fast(4));
        let mut chunk = work(20, 20, 0);
        // Odd indices fail on their first attempt only.
        chunk.args = vec![
            "-c".to_string(),
            "[ $(( {index} % 2 )) -eq 0 ] || [ \"$RELIABURGER_TASK_ATTEMPT\" -gt 1 ]".to_string(),
        ];
        let outcome = pool.run_chunk(&chunk, &CancellationToken::new()).await;
        assert_eq!(
            outcome.result.succeeded, 20,
            "{:?}",
            outcome.result.failed_indices
        );
        assert_eq!(outcome.result.retried, 10);
    }
}
