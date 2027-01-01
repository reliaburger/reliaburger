//! Container attempts use the same durable runtime owner as applications.
//! Image layers are cached by the runtime. A slot remains occupied during
//! cancellation and uncertain retirement; accepting SIGKILL is not proof of exit.
use super::task_executor::{
    Attempt, AttemptOutcome, CapturedOutput, OUTPUT_KEEP_BYTES, TaskInvocation, TaskRunner,
};
use crate::grill::state::ContainerState;
use crate::grill::{AnyGrill, Grill};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

pub(crate) struct SingletonRuntime {
    pub(crate) instance: crate::grill::InstanceId,
    pub(crate) accepting: std::sync::atomic::AtomicBool,
    pub(crate) followers: std::sync::atomic::AtomicUsize,
    pub(crate) changed: Notify,
    pub(crate) retired: CancellationToken,
    pub(crate) command_logs: Option<std::sync::Arc<super::reusable_executor::CommandLogStream>>,
}

/// A follower is bound to one run, never to a subsequent occupant of its slot.
/// Cleanup allows readers to drain, then cancels stalled readers before reuse.
pub(crate) struct SingletonLogBinding(std::sync::Arc<SingletonRuntime>);
impl SingletonLogBinding {
    pub(crate) fn retired(&self) -> CancellationToken {
        self.0.retired.clone()
    }
    pub(crate) async fn follow<G: Grill>(
        self,
        runtime: &G,
        instance: &crate::grill::InstanceId,
        lines: tokio::sync::mpsc::Sender<crate::ketchup::types::CapturedLine>,
        offsets: &crate::ketchup::types::CaptureOffsets,
    ) {
        if let Some(stream) = &self.0.command_logs {
            stream.follow(lines, &self.0.retired).await;
        } else {
            tokio::select! {
                biased;
                () = self.0.retired.cancelled() => {},
                () = runtime.follow_logs(instance, lines, offsets) => {},
            }
        }
    }
}
impl Drop for SingletonLogBinding {
    fn drop(&mut self) {
        self.0
            .followers
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        self.0.changed.notify_waiters();
    }
}

/// Fresh-runtime attempts running now: run id, then instance id to cgroup.
type RunningAttempts =
    BTreeMap<u64, std::collections::HashMap<crate::grill::InstanceId, std::path::PathBuf>>;

/// Lists one fresh-runtime attempt in [`OwnedRunner`]'s running attempts
/// for as long as it lives, however `run` returns.
struct AttemptListing<'a> {
    attempts: &'a Mutex<RunningAttempts>,
    run: u64,
    id: crate::grill::InstanceId,
}

impl<'a> AttemptListing<'a> {
    fn new(
        attempts: &'a Mutex<RunningAttempts>,
        run: u64,
        id: crate::grill::InstanceId,
        cgroup: std::path::PathBuf,
    ) -> Self {
        attempts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(run)
            .or_default()
            .insert(id.clone(), cgroup);
        Self { attempts, run, id }
    }
}

impl Drop for AttemptListing<'_> {
    fn drop(&mut self) {
        let mut attempts = self
            .attempts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(run) = attempts.get_mut(&self.run) {
            run.remove(&self.id);
            if run.is_empty() {
                attempts.remove(&self.run);
            }
        }
    }
}

/// How many executor slots a node has unless configured otherwise.
const DEFAULT_SLOTS: u32 = 256;

/// How long a running attempt's exit polls may go unanswered in a row
/// (`StateUnavailable`: a process owner past its 2 s request timeout, or
/// busy) before the attempt's outcome is Unknown (#2288). A disk stall has
/// held an owner for 27 s (#1902); this is twice that, with room to spare.
const EXIT_POLL_PATIENCE: Duration = Duration::from_secs(60);

/// How long a single-task run's log forwarder may run on once its attempt
/// has ended and its output has been read, before the attempt stops it and
/// reports (#2879). A follower ends by itself once it sees its source stop,
/// which takes one 200 ms poll; one that never sees it would otherwise hold
/// the run's outcome, and a `forbid` schedule behind it, indefinitely.
const SINGLETON_LOG_DRAIN: Duration = Duration::from_secs(5);

/// Owned execution backend; host execution retains its separate admission policy.
pub struct OwnedRunner<G: Grill + Clone> {
    runtime: G,
    #[cfg(target_os = "linux")]
    reusable: std::sync::OnceLock<std::sync::Arc<super::reusable_executor::ReusablePool<G>>>,
    #[cfg(target_os = "linux")]
    host: std::sync::OnceLock<std::sync::Arc<super::reusable_executor::ReusablePool<G>>>,
    #[cfg(target_os = "linux")]
    host_runtime: Option<crate::grill::ProcessGrill>,
    budget: Mutex<std::sync::Arc<super::execution_budget::ExecutionBudget>>,
    slots: Mutex<VecDeque<u32>>,
    /// How many executor slots this node has, free or not: what the shared
    /// pools are sized from.
    slot_total: u32,
    prefix: String,
    /// Where the kernel keeps workload cgroups: the startup sweep looks for
    /// executor slot groups a previous Bun left behind under it.
    cgroup_root: std::path::PathBuf,
    singletons: Mutex<BTreeMap<u64, std::sync::Arc<SingletonRuntime>>>,
    /// Fresh-runtime attempts running now, by run: their instance and cgroup,
    /// so the metrics loop can measure them.
    attempts: Mutex<RunningAttempts>,
    /// Every attempt running here, with its job and task index, for Smoker.
    live_attempts: std::sync::Arc<super::live_attempts::LiveAttempts>,
    available: Notify,
    secrets: Option<(std::sync::Arc<crate::council::CouncilNode>, [u8; 32])>,
    log_sink: Option<tokio::sync::mpsc::Sender<crate::ketchup::types::LogRecord>>,
    capture_offsets: std::sync::Arc<crate::ketchup::types::CaptureOffsets>,
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    namespace_policy: Option<std::sync::Arc<super::task_namespace::TaskNamespacePolicy>>,
    /// How long an attempt's exit polls may go unanswered in a row before
    /// its outcome is Unknown: [`EXIT_POLL_PATIENCE`], shorter in tests.
    exit_poll_patience: Duration,
    /// How long a single-task run's log forwarder may outlive its attempt:
    /// [`SINGLETON_LOG_DRAIN`], shorter in tests.
    log_drain: Duration,
}
impl<G: Grill + Clone> OwnedRunner<G> {
    /// Share the exact runtime, ownership inventory and image cache of the agent.
    pub fn new(runtime: G) -> Self {
        Self::with_prefix(runtime, format!("{:032x}", rand::random::<u128>()))
    }
    fn with_prefix(runtime: G, prefix: String) -> Self {
        // A kernel the host helper can't run on gets no host pool, so host
        // jobs take the fresh path instead of leaking executor slots.
        #[cfg(target_os = "linux")]
        let host_runtime = runtime
            .host_executor_runtime()
            .filter(|_| crate::grill::kernel::executor_support().host());
        Self {
            runtime,
            #[cfg(target_os = "linux")]
            reusable: std::sync::OnceLock::new(),
            #[cfg(target_os = "linux")]
            host: std::sync::OnceLock::new(),
            #[cfg(target_os = "linux")]
            host_runtime,
            budget: Mutex::new(super::execution_budget::ExecutionBudget::new(
                crate::meat::Resources::new(256_000, u64::MAX, 0),
            )),
            slots: Mutex::new((0..DEFAULT_SLOTS).collect()),
            slot_total: DEFAULT_SLOTS,
            prefix,
            cgroup_root: crate::grill::cgroup::CGROUP_ROOT.into(),
            singletons: Mutex::new(BTreeMap::new()),
            attempts: Mutex::new(BTreeMap::new()),
            live_attempts: super::live_attempts::LiveAttempts::new(),
            available: Notify::new(),
            secrets: None,
            log_sink: None,
            capture_offsets: Default::default(),
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            namespace_policy: None,
            exit_poll_patience: EXIT_POLL_PATIENCE,
            log_drain: SINGLETON_LOG_DRAIN,
        }
    }
    /// Sweep `root` instead of the kernel's cgroup tree, so a test can stand
    /// in for it with plain directories.
    #[cfg(test)]
    fn with_cgroup_root(mut self, root: &std::path::Path) -> Self {
        self.cgroup_root = root.to_path_buf();
        self
    }
    /// Whether this runner can hold `template`'s network policy. An egress
    /// allowlist or `allow_from` needs a container in its own cgroup and the
    /// eBPF namespace policy; a host command has neither, so it can't carry
    /// one. A template without a policy runs anywhere.
    pub fn enforces_network_policy(&self, template: &crate::config::job::JobSpec) -> bool {
        let wants_policy = !egress_allow(template).is_empty()
            || allow_from(template).is_some_and(|sources| !sources.is_empty());
        !wants_policy
            || (template.runtime != crate::config::job::JobRuntime::Process
                && self.enforces_container_network_policy())
    }
    /// Whether this runner enforces a container task's egress allowlist and
    /// `allow_from` before it starts: eBPF namespace policy, and a runtime
    /// that puts each container in its own cgroup.
    pub fn enforces_container_network_policy(&self) -> bool {
        #[cfg(all(feature = "ebpf", target_os = "linux"))]
        {
            self.namespace_policy.is_some() && self.runtime.honours_cgroup_path()
        }
        #[cfg(not(all(feature = "ebpf", target_os = "linux")))]
        false
    }
    /// [`Self::resolve_template`] for a task about to launch: it first
    /// waits, up to [`JOB_KEY_PATIENCE`], for a namespace key that hasn't
    /// reached this node, and says which thing is wrong when it can't go on
    /// (#3409). The reasons name the variable and the namespace, never a
    /// value.
    async fn resolve_for_launch(
        &self,
        template: &crate::config::job::JobSpec,
    ) -> Result<crate::config::job::JobSpec, Attempt> {
        if template.env.values().any(|value| value.is_encrypted()) {
            let namespace = template
                .namespace
                .as_deref()
                .unwrap_or(crate::sesame::types::DEFAULT_NAMESPACE);
            let Some((council, ikm)) = &self.secrets else {
                return Err(Attempt::refused(
                    "encrypted secrets require cluster security state (unavailable here)",
                ));
            };
            let keys = crate::bun::namespace_keys::wait_for_namespace_keys(
                council,
                ikm,
                namespace,
                JOB_KEY_PATIENCE,
            )
            .await;
            if let Some(attempt) = attempt_without_keys(&keys, namespace, JOB_KEY_PATIENCE) {
                return Err(attempt);
            }
        }
        self.resolve_template(template)
            .await
            .map_err(Attempt::refused)
    }
    async fn resolve_template(
        &self,
        template: &crate::config::job::JobSpec,
    ) -> Result<crate::config::job::JobSpec, String> {
        let resolved = template.clone();
        if !resolved.env.values().any(|value| value.is_encrypted()) {
            return Ok(resolved);
        }
        let identities = match &self.secrets {
            Some((council, ikm)) => crate::sesame::secret::namespace_identities(
                &*council.security_state().await,
                resolved.namespace.as_deref().unwrap_or("default"),
                ikm,
            ),
            None => Vec::new(),
        };
        tokio::task::spawn_blocking(move || decrypt_template(resolved, identities))
            .await
            .map_err(|_| "namespace secret resolution stopped".to_string())?
    }
    /// Whether host jobs can use owned executors with enforced Linux limits.
    pub fn supports_host_limits(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.host_runtime.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }
    /// Cumulative phase distributions, bounded independently of completed jobs.
    /// Callers compare snapshots from the same pool lifetime and binary.
    #[cfg(target_os = "linux")]
    pub fn executor_timings(
        &self,
        runtime: crate::config::job::JobRuntime,
    ) -> Option<super::reusable_executor::timings::TimingSnapshot>
    where
        G: 'static,
    {
        match runtime {
            crate::config::job::JobRuntime::Process => self.host.get(),
            crate::config::job::JobRuntime::SharedRunc => self.reusable.get(),
            _ => None,
        }
        .map(|pool| pool.timings())
    }
    /// The runtime shared-runc executors use here: none when the runtime
    /// can't own them or the kernel is too old for the executor helper.
    #[cfg(target_os = "linux")]
    fn reusable_runtime(&self) -> Option<crate::grill::runc::RuncGrill> {
        self.runtime
            .reusable_runtime()
            .filter(|_| crate::grill::kernel::executor_support().shared_runc())
    }
    /// The reusable pool that runs `template`: `Some(None)` before that pool
    /// exists, `None` when the template doesn't run through a pool here.
    #[cfg(target_os = "linux")]
    fn pool_for(
        &self,
        template: &crate::config::job::JobSpec,
    ) -> Option<Option<&std::sync::Arc<super::reusable_executor::ReusablePool<G>>>> {
        use crate::config::job::JobRuntime;
        if template.runtime == JobRuntime::SharedRunc && self.reusable_runtime().is_some() {
            Some(self.reusable.get())
        } else if template.runtime == JobRuntime::Process && self.supports_host_limits() {
            Some(self.host.get())
        } else {
            None
        }
    }

    /// Compatible idle contexts already own their complete resource request.
    #[cfg(target_os = "linux")]
    pub(crate) async fn reusable_capacity(
        &self,
        template: &crate::config::job::JobSpec,
        job: Option<&str>,
    ) -> u32
    where
        G: 'static,
    {
        use super::reusable_executor::{ExecutorKey, ExecutorProfile, MAX_EXECUTOR_SLOTS};
        let Ok(profile) = ExecutorProfile::new(template) else {
            return 0;
        };
        let pool = if template.runtime == crate::config::job::JobRuntime::Process {
            self.host.get()
        } else {
            self.reusable.get()
        };
        if let Some(pool) = pool {
            let key = self
                .resolve_template(template)
                .await
                .ok()
                .and_then(|resolved| ExecutorKey::new(&resolved).ok())
                .map(|key| key.for_job(job));
            return pool.available_slots(key, profile.reservation).await;
        }
        let budget = self
            .budget
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if budget.has_waiters() {
            return 0;
        }
        // Room a refused app claims isn't offered to job work (#1967).
        let available = budget.job_available();
        (available.cpu_millicores / profile.reservation.cpu_millicores)
            .min(available.memory_bytes / profile.reservation.memory_bytes)
            .min(MAX_EXECUTOR_SLOTS as u64) as u32
    }
    /// Share application and idle executor commitments on this node.
    pub fn with_budget(
        self,
        budget: std::sync::Arc<super::execution_budget::ExecutionBudget>,
    ) -> Self {
        self.set_budget(budget);
        self
    }
    pub(crate) fn set_budget(
        &self,
        budget: std::sync::Arc<super::execution_budget::ExecutionBudget>,
    ) {
        *self
            .budget
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = budget;
    }
    /// A smaller executor pool for constrained nodes and real-runtime tests.
    pub fn with_slot_count(runtime: G, slots: u32) -> Self {
        let mut runner = Self::new(runtime);
        runner.slot_total = slots.clamp(1, DEFAULT_SLOTS);
        *runner
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = (0..runner.slot_total).collect();
        runner
    }
    /// How many executors a shared-runc or host pool gets: one per slot,
    /// up to 32. It counts every slot, not just the free ones, so a pool
    /// first built while fresh attempts hold most slots isn't stuck small
    /// until Bun restarts (#2043).
    // Only Linux builds pools; the unit test checks the size everywhere.
    #[cfg(any(target_os = "linux", test))]
    fn executor_pool_size(&self) -> usize {
        (self.slot_total as usize).clamp(1, 32)
    }
    /// Persist a private executor identity so each namespace reuses its bounded
    /// slot identities across restarts. Historical namespace journals still need
    /// retention accounting; this is not a global metadata bound. The agent
    /// retires old launches before admission; create replaces retired generations.
    pub fn for_data_dir(runtime: G, data_dir: &std::path::Path) -> std::io::Result<Self> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let path = data_dir.join("batch-executor-id");
        let prefix = match std::fs::read_to_string(&path) {
            Ok(prefix) => prefix,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let prefix = format!("{:032x}", rand::random::<u128>());
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&path)?;
                file.write_all(prefix.as_bytes())?;
                file.sync_all()?;
                std::fs::File::open(data_dir)?.sync_all()?;
                prefix
            }
            Err(error) => return Err(error),
        };
        if prefix.len() != 32 || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(std::io::Error::other("invalid batch executor identity"));
        }
        Ok(Self::with_prefix(runtime, prefix))
    }
    /// Use the agent's kernel map to enforce the delegated source namespace.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    pub fn with_namespace_policy(
        mut self,
        policy: std::sync::Arc<super::task_namespace::TaskNamespacePolicy>,
    ) -> Self {
        self.namespace_policy = Some(policy);
        self
    }
    /// Resolve live namespace keys at execution, keeping plaintext outside replicated state.
    pub fn with_secrets(
        mut self,
        council: std::sync::Arc<crate::council::CouncilNode>,
        ikm: [u8; 32],
    ) -> Self {
        self.secrets = Some((council, ikm));
        self
    }
    /// List running attempts in `attempts`, which the agent shares, so
    /// Smoker can find them.
    pub fn with_live_attempts(
        mut self,
        attempts: std::sync::Arc<super::live_attempts::LiveAttempts>,
    ) -> Self {
        self.live_attempts = attempts;
        self
    }
    /// The attempts running here.
    pub fn live_attempts(&self) -> std::sync::Arc<super::live_attempts::LiveAttempts> {
        self.live_attempts.clone()
    }
    /// Singleton jobs retain the ordinary live log stream and ingest checkpoints.
    pub fn with_log_sink(
        mut self,
        sink: Option<tokio::sync::mpsc::Sender<crate::ketchup::types::LogRecord>>,
        offsets: std::sync::Arc<crate::ketchup::types::CaptureOffsets>,
    ) -> Self {
        self.log_sink = sink;
        self.capture_offsets = offsets;
        self
    }

    /// Where to measure the attempts of `run` running on this node: each
    /// reusable executor it holds, and each fresh runtime it started. A
    /// runtime that places attempts in cgroups is read there; one that
    /// doesn't (the macOS process runtime) is measured by process.
    pub(crate) async fn usage_targets(
        &self,
        run: u64,
        template: Option<&crate::config::job::JobSpec>,
    ) -> Vec<crate::mayo::job_metrics::UsageTarget>
    where
        G: 'static,
    {
        use crate::mayo::job_metrics::UsageTarget;
        let mut targets = Vec::new();
        #[cfg(target_os = "linux")]
        if let Some(Some(pool)) = template.and_then(|template| self.pool_for(template)) {
            targets.extend(
                pool.run_cgroups(run)
                    .await
                    .into_iter()
                    .map(UsageTarget::Cgroup),
            );
        }
        #[cfg(not(target_os = "linux"))]
        let _ = template;
        let fresh: Vec<_> = self
            .attempts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&run)
            .map(|attempts| {
                attempts
                    .iter()
                    .map(|(id, cgroup)| (id.clone(), cgroup.clone()))
                    .collect()
            })
            .unwrap_or_default();
        for (id, cgroup) in fresh {
            if cfg!(target_os = "linux") && self.runtime.honours_cgroup_path() {
                targets.push(UsageTarget::Cgroup(cgroup));
            } else if let Ok(Some(pid)) = self.runtime.pid(&id).await {
                targets.push(UsageTarget::Pid(pid));
            }
        }
        targets
    }

    /// Forget the metadata of this node's retired executor identities, and of
    /// runtime routes no launch owns, so a restart reclaims what an
    /// interrupted retirement kept (#678). Then remove the executor slot
    /// cgroups no launch owns any more (#952). Call it before the first task:
    /// anything unretired or live is skipped and kept. Returns how many
    /// identities were forgotten.
    pub async fn forget_retired_executors(&self) -> usize {
        let app = format!("executor-{}", self.prefix);
        let ours = |id: &crate::grill::InstanceId| {
            crate::grill::InstanceIdentity::parse(&id.0).is_some_and(|identity| {
                identity.app == app
                    || identity
                        .app
                        .strip_prefix(app.as_str())
                        .is_some_and(|rest| rest.starts_with('-'))
            })
        };
        let mut candidates: Vec<_> = match self.runtime.launch_inventory().await {
            Ok(launches) => launches
                .unwrap_or_default()
                .into_iter()
                .map(|launch| launch.instance_id)
                .filter(|id| ours(id))
                .collect(),
            Err(error) => {
                crate::diag!("bun: executor metadata sweep: inventory unavailable: {error}");
                Vec::new()
            }
        };
        match self.runtime.unlaunched_metadata().await {
            Ok(ids) => candidates.extend(ids),
            Err(error) => crate::diag!("bun: executor metadata sweep: routes unavailable: {error}"),
        }
        let mut forgotten = 0;
        for id in candidates {
            if self.runtime.forget_retired(&id).await.is_ok() {
                forgotten += 1;
            }
        }
        // A slot's parent group belongs to the pool that ran it, and a killed
        // Bun's pool died with it. Startup retirement removed the runtime's
        // own groups beneath it, so each one left is empty, and nothing else
        // would remove it until a task happened to need that slot again (#952).
        // Only a complete inventory proves which slots no launch still owns.
        match self.runtime.launch_inventory().await {
            Ok(Some(launches)) => {
                let live = launches
                    .into_iter()
                    .map(|launch| launch.instance_id.0)
                    .collect();
                let root = self.cgroup_root.clone();
                let prefix = self.prefix.clone();
                match tokio::task::spawn_blocking(move || {
                    remove_vacant_executor_cgroups(&root, &prefix, &live)
                })
                .await
                {
                    Ok(0) => {}
                    Ok(removed) => {
                        crate::diag!("bun: removed {removed} vacant executor slot cgroup(s)");
                    }
                    Err(error) => {
                        crate::diag!("bun: executor cgroup sweep stopped: {error}");
                    }
                }
            }
            Ok(None) => {}
            Err(error) => {
                crate::diag!("bun: executor cgroup sweep: inventory unavailable: {error}");
            }
        }
        forgotten
    }

    /// Resolve an active singleton without exposing a reusable slot as its public identity.
    pub fn singleton_instance(&self, run: u64) -> Option<crate::grill::InstanceId> {
        self.singletons
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&run)
            .map(|active| active.instance.clone())
    }
    /// Bind a reader before cleanup closes admission to this physical generation.
    pub(crate) fn singleton_runtime(
        &self,
        run: u64,
    ) -> Option<(G, crate::grill::InstanceId, SingletonLogBinding)> {
        let map = self
            .singletons
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active = map.get(&run)?;
        if !active.accepting.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        active
            .followers
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Some((
            self.runtime.clone(),
            active.instance.clone(),
            SingletonLogBinding(active.clone()),
        ))
    }
    async fn retire_singleton(&self, run: u64) {
        let active = {
            let map = self
                .singletons
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let active = map.get(&run).cloned();
            if let Some(active) = &active {
                active
                    .accepting
                    .store(false, std::sync::atomic::Ordering::Release);
            }
            active
        };
        if let Some(active) = active {
            let drain = async {
                loop {
                    let changed = active.changed.notified();
                    tokio::pin!(changed);
                    changed.as_mut().enable();
                    if active.followers.load(std::sync::atomic::Ordering::Acquire) == 0 {
                        break;
                    }
                    changed.await;
                }
            };
            let _ = tokio::time::timeout(Duration::from_secs(1), drain).await;
            active.retired.cancel();
        }
        self.singletons
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&run);
    }

    fn return_slot(&self, slot: u32) {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(slot);
        self.available.notify_one();
    }

    async fn slot(&self, cancel: &CancellationToken) -> Option<u32> {
        loop {
            let available = self.available.notified();
            tokio::pin!(available);
            available.as_mut().enable();
            if cancel.is_cancelled() {
                return None;
            }
            if let Some(id) = self
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front()
            {
                return Some(id);
            }
            tokio::select! { biased; () = cancel.cancelled() => return None, () = available => {} }
        }
    }
}
impl OwnedRunner<AnyGrill> {
    /// Container isolation and cgroup limits require rootful Linux execution.
    pub fn supports_host(&self) -> bool {
        self.runtime
            .supports_runtime(crate::grill::records::RuntimeKind::Process)
    }
    /// Whether this runner runs a single container task, with CPU or memory
    /// `limits` or without. A singleton preserves the configured runtime's
    /// existing workload contract, so rootless runc runs one only without
    /// limits it can't enforce.
    pub fn supports_singleton_images(&self, limits: bool) -> bool {
        #[cfg(not(target_os = "linux"))]
        let _ = limits;
        match &self.runtime {
            AnyGrill::Process(_) => false,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(runtime) => !runtime.is_rootless() || !limits,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(runtime) => !runtime.container().is_rootless() || !limits,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(_) => true,
        }
    }
    pub fn supports_containers(&self) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(runtime) = self.runtime.runc_runtime() {
            return !runtime.is_rootless();
        }
        false
    }
}
impl<G: Grill + Clone + 'static> TaskRunner for OwnedRunner<G> {
    async fn active_commands(
        &self,
        batch_id: u64,
        template: Option<&crate::config::job::JobSpec>,
    ) -> Option<u64> {
        #[cfg(target_os = "linux")]
        if let Some(pool) = self.pool_for(template?) {
            return Some(match pool {
                Some(pool) => pool.active_commands(batch_id).await,
                None => 0,
            });
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (batch_id, template);
        None
    }
    async fn command_activity(
        &self,
        batch_id: u64,
        template: Option<&crate::config::job::JobSpec>,
        callers: &std::sync::atomic::AtomicU64,
    ) -> Option<super::task_executor::CommandActivity> {
        #[cfg(target_os = "linux")]
        if let Some(pool) = self.pool_for(template?) {
            return Some(match pool {
                Some(pool) => pool.command_activity(batch_id, callers).await,
                None => super::task_executor::CommandActivity {
                    active: 0,
                    callers: callers.load(std::sync::atomic::Ordering::Relaxed),
                },
            });
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (batch_id, template, callers);
        None
    }
    async fn busy_slots(
        &self,
        batch_id: u64,
        template: Option<&crate::config::job::JobSpec>,
    ) -> Option<u64> {
        #[cfg(target_os = "linux")]
        if let Some(pool) = self.pool_for(template?) {
            return Some(match pool {
                Some(pool) => pool.busy_slots(batch_id).await,
                None => 0,
            });
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (batch_id, template);
        None
    }
    fn owns_admission(&self, task: &TaskInvocation) -> bool {
        task.template.as_ref().is_some_and(|job| {
            job.runtime == crate::config::job::JobRuntime::SharedRunc
                || (job.runtime == crate::config::job::JobRuntime::Process
                    && self.supports_host_limits())
        })
    }
    async fn run(
        &self,
        task: &TaskInvocation,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Attempt {
        let Some(template) = task.template.as_ref() else {
            return Attempt::refused("owned tasks require a runtime template");
        };
        let resolved = match self.resolve_for_launch(template).await {
            Ok(resolved) => resolved,
            Err(attempt) => return attempt,
        };
        let backend = match resolved.runtime {
            crate::config::job::JobRuntime::Process => crate::grill::records::RuntimeKind::Process,
            crate::config::job::JobRuntime::Runc | crate::config::job::JobRuntime::SharedRunc => {
                crate::grill::records::RuntimeKind::Runc
            }
        };
        if let Err(reason) = resolved.validate_runtime() {
            return Attempt::refused(reason);
        }
        if !self.runtime.supports_runtime(backend) {
            return Attempt::refused("selected job runtime is unavailable on this node");
        }
        if !self.enforces_network_policy(&resolved) {
            return Attempt::refused(NETWORK_POLICY_UNENFORCEABLE);
        }
        if resolved.runtime == crate::config::job::JobRuntime::SharedRunc
            || (resolved.runtime == crate::config::job::JobRuntime::Process
                && self.supports_host_limits())
        {
            #[cfg(target_os = "linux")]
            if let Some(pool) = {
                let count = self.executor_pool_size();
                let budget = self
                    .budget
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if resolved.runtime == crate::config::job::JobRuntime::Process {
                    self.host_runtime.as_ref().map(|runtime| {
                        self.host.get_or_init(|| {
                            super::reusable_executor::ReusablePool::new_host(
                                runtime.clone(),
                                self.runtime.clone(),
                                self.prefix.clone(),
                                count,
                                budget,
                                #[cfg(feature = "ebpf")]
                                self.namespace_policy.clone(),
                            )
                        })
                    })
                } else {
                    self.reusable_runtime().map(|runtime| {
                        self.reusable.get_or_init(|| {
                            super::reusable_executor::ReusablePool::new(
                                runtime,
                                self.runtime.clone(),
                                self.prefix.clone(),
                                count,
                                budget,
                                #[cfg(feature = "ebpf")]
                                self.namespace_policy.clone(),
                            )
                        })
                    })
                }
            } {
                let result = pool
                    .run(
                        task,
                        resolved,
                        timeout,
                        cancel,
                        template
                            .env
                            .values()
                            .any(|value| value.is_encrypted())
                            .then_some(|| self.resolve_template(template)),
                        super::reusable_executor::CommandReporting {
                            sink: self.log_sink.as_ref(),
                            singletons: &self.singletons,
                            attempts: Some(&self.live_attempts),
                        },
                    )
                    .await;
                if let Some(run) = task.run.as_ref().filter(|run| run.is_singleton()) {
                    self.retire_singleton(run.batch_id).await;
                }
                return result;
            }
            return Attempt::refused(
                "shared-runc requires the owned rootful Linux runtime on Linux 5.8 or later",
            );
        }
        let Some(slot) = self.slot(cancel).await else {
            return Attempt {
                outcome: AttemptOutcome::Cancelled,
                output: CapturedOutput::default(),
                ran: None,
            };
        };
        let namespace = template.namespace.as_deref().unwrap_or("default");
        let id = crate::grill::InstanceIdentity::new(
            namespace,
            format!("executor-{}", self.prefix),
            slot,
        )
        .instance_id();
        // Every task gets a fresh runtime generation inside a reusable slot.
        // Only retired slots return to the pool. Abandoned futures quarantine
        // their slot until startup retirement proves the previous owner absent.
        let mut spec = resolved;
        spec.command = Some(task.args.clone());
        for (key, value) in &task.env {
            spec.env.insert(
                key.clone(),
                crate::config::types::EnvValue::Plain(value.clone()),
            );
        }
        if let Some(script) = &mut spec.script {
            *script = script.replace("{index}", &task.index.to_string());
        }
        let run_id = task
            .run
            .as_ref()
            .filter(|run| run.is_singleton())
            .map(|run| run.batch_id);
        let singleton = run_id.is_some();
        // Omitted requests have concrete conservative defaults, including limits.
        if template.image.is_some() && (!singleton || self.runtime.honours_cgroup_path()) {
            spec.cpu.get_or_insert(crate::config::types::ResourceRange {
                request: 1000,
                limit: 1000,
            });
            spec.memory
                .get_or_insert(crate::config::types::ResourceRange {
                    request: 64 << 20,
                    limit: 64 << 20,
                });
        }
        // The identity is built from a validated namespace and a hex prefix,
        // so this only fails if those checks are ever loosened.
        let cgroup = crate::grill::cgroup::instance_cgroup_path(
            namespace,
            &format!("executor-{}", self.prefix),
            &id,
        )
        .ok()
        .filter(|cgroup| cgroup.to_str().is_some());
        let Some(cgroup) = cgroup else {
            self.return_slot(slot);
            return Attempt::refused(format!("executor {id} has no valid UTF-8 cgroup path"));
        };
        let _listing = task.run.as_ref().map(|run| {
            AttemptListing::new(&self.attempts, run.batch_id, id.clone(), cgroup.clone())
        });
        // Each attempt here is a fresh runtime generation of its own, so
        // every fault can be scoped to it (#704).
        let own_cgroup = (cfg!(target_os = "linux") && self.runtime.honours_cgroup_path())
            .then(|| cgroup.clone());
        let _live = super::live_attempts::LiveAttempt::of_task(
            task,
            namespace,
            super::live_attempts::AttemptHandle::Instance(id.clone()),
            own_cgroup,
            None,
        )
        .map(|attempt| self.live_attempts.register(attempt));
        let mut oci = crate::grill::oci::generate_job_oci_spec(
            "task",
            namespace,
            &spec,
            &cgroup.to_string_lossy(),
            None,
        );
        // Before anything makes the attempt's cgroup; released once it has
        // retired, so the namespace's last user removes the empty parents
        // (#2324).
        let cgroup_hold = self.runtime.honours_cgroup_path_for(&oci).then(|| {
            crate::grill::workload_groups::WorkloadGroups::shared()
                .hold(namespace, &format!("executor-{}", self.prefix))
        });
        if template.image.is_some() && !singleton {
            oci.process.rlimits.push(crate::grill::oci::OciRlimit {
                kind: "RLIMIT_FSIZE".into(),
                hard: 1 << 20,
                soft: 1 << 20,
            });
        }
        if template.image.is_some() && !singleton {
            // Reusing a runtime slot must not carry writable files between tasks.
            oci.root.readonly = true;
            oci.mounts.push(crate::grill::oci::OciMount {
                destination: "/tmp".into(),
                source: None,
                mount_type: Some("tmpfs".into()),
                options: vec![
                    "nosuid".into(),
                    "nodev".into(),
                    "mode=1777".into(),
                    "size=16m".into(),
                ],
            });
        }
        let deadline = (!timeout.is_zero()).then(|| tokio::time::Instant::now() + timeout);
        let interrupted = cancel.child_token();
        #[cfg(all(feature = "ebpf", target_os = "linux"))]
        let mut namespace_lease = None;
        let captures_ready = std::sync::atomic::AtomicBool::new(false);
        let execution_authorised = std::sync::atomic::AtomicBool::new(false);
        #[cfg(all(feature = "ebpf", target_os = "linux"))]
        let namespace_enforced = self.runtime.honours_cgroup_path_for(&oci);
        let launch_outcome = {
            let launch = async {
                #[cfg(all(feature = "ebpf", target_os = "linux"))]
                if namespace_enforced && let Some(policy) = &self.namespace_policy {
                    namespace_lease =
                        Some(policy.acquire(namespace, &cgroup).await.map_err(|error| {
                            crate::grill::GrillError::StartFailed {
                                instance: id.clone(),
                                reason: error.to_string(),
                            }
                        })?);
                }
                self.runtime.create(&id, &oci).await?;
                // The task's allowlist, run identity and address ownership
                // go in before its process exists.
                #[cfg(all(feature = "ebpf", target_os = "linux"))]
                if let Some(lease) = namespace_lease.as_mut() {
                    let failed = |error: std::io::Error| crate::grill::GrillError::StartFailed {
                        instance: id.clone(),
                        reason: error.to_string(),
                    };
                    // Owned runc only stages the bundle at create: its cgroup
                    // appears when `start` runs the container, too late to
                    // bind. So make the leaf now. runc joins an existing
                    // `cgroupsPath` directory untouched, so its inode, the id
                    // the hooks see, is the one bound below (#1021).
                    tokio::fs::create_dir_all(&cgroup).await.map_err(failed)?;
                    lease
                        .enforce_egress(&cgroup, egress_allow(template))
                        .await
                        .map_err(failed)?;
                    // Another namespace's `allow_from` names the task by
                    // its job, so bind the cgroup to that before it runs.
                    if let Some(job) = task.run.as_ref().and_then(|run| run.job_name.as_deref()) {
                        lease.bind_source(&cgroup, job).await.map_err(failed)?;
                    }
                    if let Some(address) = self.runtime.container_ip(&id).await {
                        lease
                            .publish_address(address, &id.0, allow_from(template))
                            .await
                            .map_err(failed)?;
                    }
                }
                if let Some(stem) = self.runtime.log_stem(&id).await {
                    tokio::task::spawn_blocking(move || reset_captures(&stem))
                        .await
                        .map_err(std::io::Error::other)
                        .and_then(|result| result)
                        .map_err(|error| crate::grill::GrillError::StartFailed {
                            instance: id.clone(),
                            reason: format!("cannot prepare private job capture: {error}"),
                        })?;
                }
                captures_ready.store(true, std::sync::atomic::Ordering::Release);

                if interrupted.is_cancelled()
                    || deadline.is_some_and(|at| tokio::time::Instant::now() >= at)
                {
                    return Ok::<_, LaunchError>(false);
                }
                #[cfg(all(feature = "ebpf", target_os = "linux"))]
                if namespace_enforced && let Some(policy) = &self.namespace_policy {
                    policy.check(namespace).await.map_err(|error| {
                        crate::grill::GrillError::StartFailed {
                            instance: id.clone(),
                            reason: error.to_string(),
                        }
                    })?;
                }
                if template.env.values().any(|value| value.is_encrypted()) {
                    self.resolve_template(template).await.map_err(|_| {
                        LaunchError::Refused(
                            "namespace credentials no longer authorise this command",
                        )
                    })?;
                }
                execution_authorised.store(true, std::sync::atomic::Ordering::Relaxed);
                self.runtime.start(&id).await?;
                if let Some(run) = run_id {
                    self.singletons
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(
                            run,
                            std::sync::Arc::new(SingletonRuntime {
                                command_logs: None,
                                instance: id.clone(),
                                accepting: std::sync::atomic::AtomicBool::new(true),
                                followers: std::sync::atomic::AtomicUsize::new(0),
                                changed: Notify::new(),
                                retired: CancellationToken::new(),
                            }),
                        );
                }

                Ok(true)
            };
            tokio::pin!(launch);
            tokio::select! {
                biased;
                () = cancel.cancelled() => { interrupted.cancel(); let _ = launch.await; Some(AttemptOutcome::Cancelled) },
                () = super::task_executor::wait_deadline(deadline) => { interrupted.cancel(); let _ = launch.await; Some(AttemptOutcome::TimedOut) },
                result = &mut launch => match result {
                    Ok(true) => None,
                    Ok(false) => Some(AttemptOutcome::Cancelled),
                    Err(error) => Some(error.outcome(
                        execution_authorised.load(std::sync::atomic::Ordering::Relaxed),
                    )),
                },
            }
        };
        let log_forwarder = if singleton && launch_outcome.is_none() {
            self.log_sink.clone().map(|sink| {
                let runtime = self.runtime.clone();
                let id = id.clone();
                let app = task
                    .run
                    .as_ref()
                    .and_then(|run| run.job_name.clone())
                    .unwrap_or_else(|| "job".into());
                let log_instance = task
                    .run
                    .as_ref()
                    .map_or_else(|| id.0.clone(), |run| format!("run-{}", run.batch_id));
                let namespace = namespace.to_string();
                let offsets = self.capture_offsets.clone();
                tokio::spawn(async move {
                    let (sender, mut receiver) =
                        tokio::sync::mpsc::channel::<crate::ketchup::types::CapturedLine>(256);
                    let producer = runtime.follow_logs(&id, sender, &offsets);
                    let consumer = async {
                        while let Some(line) = receiver.recv().await {
                            if sink
                                .send(crate::ketchup::types::LogRecord {
                                    app: app.clone(),
                                    namespace: namespace.clone(),
                                    instance: log_instance.clone(),
                                    stream: line.stream,
                                    line: line.line,
                                    position: line.position,
                                })
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    };
                    tokio::join!(producer, consumer);
                })
            })
        } else {
            None
        };
        let outcome = if let Some(outcome) = launch_outcome {
            outcome
        } else {
            // A poll the runtime didn't answer (`StateUnavailable`: a process
            // owner past its request timeout, or busy) is "not known yet",
            // and the next poll asks again. Only polls unanswered for the
            // runner's patience make the outcome Unknown (#2288).
            let observe = async {
                let mut unanswered =
                    super::unanswered::UnansweredReads::new("exit poll", self.exit_poll_patience);
                loop {
                    #[cfg(all(feature = "ebpf", target_os = "linux"))]
                    if namespace_enforced && let Some(policy) = &self.namespace_policy {
                        policy.check(namespace).await.map_err(|error| {
                            crate::grill::GrillError::StateUnavailable {
                                instance: id.clone(),
                                reason: error.to_string(),
                            }
                            .to_string()
                        })?;
                    }
                    let read = match self.runtime.has_exited(&id).await {
                        Ok(true) => self.runtime.exit_code(&id).await.map(Some),
                        Ok(false) => Ok(None),
                        Err(error) => Err(error),
                    };
                    let pause = match read {
                        Ok(Some(status)) => return Ok(status),
                        Ok(None) => {
                            unanswered.answered();
                            Duration::from_millis(10)
                        }
                        Err(error @ crate::grill::GrillError::StateUnavailable { .. }) => {
                            unanswered.missed(&error)?;
                            Duration::from_millis(100)
                        }
                        Err(error) => return Err(error.to_string()),
                    };
                    tokio::time::sleep(pause).await;
                }
            };
            tokio::select! {
                biased;
                () = cancel.cancelled() => AttemptOutcome::Cancelled,
                () = super::task_executor::wait_deadline(deadline) => AttemptOutcome::TimedOut,
                result = observe => match result {
                    Ok(Some(code)) => AttemptOutcome::Exited { code },
                    Ok(None) => AttemptOutcome::Unknown { reason: "runtime confirmed exit but has no exit status".into() },
                    Err(reason) => AttemptOutcome::Unknown { reason },
                },
            }
        };
        // Cleanup can outlast timeout when ownership is uncertain. Holding the
        // attempt here prevents a replacement from consuming the same resources.
        let mut cleanup_round = 0u64;
        loop {
            match self.runtime.state(&id).await {
                Ok(ContainerState::Stopped) | Err(crate::grill::GrillError::NotFound { .. }) => {
                    break;
                }
                _ => {
                    if let Err(error) = self.runtime.kill(&id).await
                        && cleanup_round.is_multiple_of(600)
                    {
                        crate::diag!(
                            "batch retirement failed for {id}: {error}; capacity remains held"
                        );
                    }
                }
            }
            cleanup_round = cleanup_round.saturating_add(1);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let mut output = CapturedOutput::default();
        if let AttemptOutcome::Refused { reason }
        | AttemptOutcome::LaunchFailed { reason }
        | AttemptOutcome::Unknown { reason } = &outcome
        {
            output.push(reason.as_bytes());
            output.push(b"\n");
        }
        if captures_ready.load(std::sync::atomic::Ordering::Acquire)
            && (singleton || !outcome.succeeded())
            && let Some(stem) = self.runtime.log_stem(&id).await
        {
            for suffix in ["stdout", "stderr"] {
                if let Ok(mut file) =
                    crate::off_runtime_drop::open(stem.with_extension(suffix)).await
                {
                    let mut head = vec![0; OUTPUT_KEEP_BYTES];
                    if let Ok(n) = file.read(&mut head).await {
                        output.push(&head[..n]);
                    }
                    if let Ok(metadata) = file.metadata().await {
                        let length = metadata.len();
                        if length > OUTPUT_KEEP_BYTES as u64 {
                            let start = (OUTPUT_KEEP_BYTES as u64)
                                .max(length.saturating_sub(OUTPUT_KEEP_BYTES as u64));
                            if file.seek(std::io::SeekFrom::Start(start)).await.is_ok() {
                                let mut tail = vec![0; OUTPUT_KEEP_BYTES];
                                if let Ok(n) = file.read(&mut tail).await {
                                    output.push(&tail[..n]);
                                }
                            }
                            output.total_bytes = output
                                .total_bytes
                                .saturating_add(start.saturating_sub(OUTPUT_KEEP_BYTES as u64));
                        }
                    }
                }
            }
        }
        // Process adapters used without a capture directory retain output in
        // memory. Read it only after positive exit; logs() drains both readers.
        if captures_ready.load(std::sync::atomic::Ordering::Acquire)
            && (singleton || !outcome.succeeded())
            && self.runtime.log_stem(&id).await.is_none()
            && let Ok(text) = self.runtime.logs(&id).await
        {
            output.push(text.as_bytes());
        }
        // The forwarder has had the whole attempt to keep up, so what is
        // left is at most the last poll's worth of lines. A follower that
        // never sees its source stop, or a log sink that never accepts,
        // mustn't hold the run's outcome (#2879): the attempt has its exit
        // status and output already.
        if let Some(mut forwarder) = log_forwarder
            && tokio::time::timeout(self.log_drain, &mut forwarder)
                .await
                .is_err()
        {
            forwarder.abort();
            crate::diag!(
                "batch executor {id}: log forwarder still running {:?} after the attempt ended; stopped it",
                self.log_drain
            );
        }
        #[cfg(all(feature = "ebpf", target_os = "linux"))]
        if let Some(lease) = namespace_lease {
            lease.retired().await;
            remove_unused_task_cgroup(&cgroup).await;
        }
        // BLOCKING-OK: a few rmdirs on cgroupfs, an in-memory kernel interface
        if let Some(hold) = cgroup_hold {
            hold.release();
        }
        if let Some(run) = run_id {
            self.retire_singleton(run).await;
        }
        // The generation has retired and its output and followers are done,
        // so its journal and routing files own nothing. Keeping them would
        // leave a slot's worth per namespace that ever ran a job (#678).
        if let Err(error) = self.runtime.forget_retired(&id).await {
            crate::diag!("batch executor {id}: metadata kept: {error}");
        }
        self.return_slot(slot);
        Attempt {
            outcome,
            output,
            ran: None,
        }
    }
}

/// Remove a retired attempt's task cgroup if it is still there. runc removes
/// the cgroup of a container it ran; one made for an attempt that stopped
/// before `start` would otherwise stay behind, empty, until the next sweep.
#[cfg(all(feature = "ebpf", target_os = "linux"))]
async fn remove_unused_task_cgroup(cgroup: &std::path::Path) {
    match tokio::fs::remove_dir(cgroup).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        // The startup sweep removes any empty slot group left behind.
        Err(error) => crate::diag!("batch task cgroup {} kept: {error}", cgroup.display()),
    }
}

/// Why a fresh launch stopped early.
#[derive(Debug, thiserror::Error)]
enum LaunchError {
    /// The runtime failed: creating, preparing or starting the container.
    #[error(transparent)]
    Runtime(#[from] crate::grill::GrillError),
    /// The job can't run as specified, whatever the runtime does.
    #[error("{0}")]
    Refused(&'static str),
}

impl LaunchError {
    /// How this error ends the attempt. Once the command was authorised to
    /// start it may have run, so the outcome is unknown. Before that it
    /// never ran: a spec the runtime can't accept refuses the task, and
    /// anything else (an image pull, runc, disk, network or capture setup)
    /// is a launch failure the task pool retries within `max_attempts`
    /// (#889).
    fn outcome(self, authorised: bool) -> AttemptOutcome {
        let reason = self.to_string();
        match self {
            _ if authorised => AttemptOutcome::Unknown { reason },
            Self::Refused(_) => AttemptOutcome::Refused { reason },
            Self::Runtime(error) if error.refuses_spec() => AttemptOutcome::Refused { reason },
            Self::Runtime(_) => AttemptOutcome::LaunchFailed { reason },
        }
    }
}

// Reusable process identities otherwise append to their predecessor's capture.
// Replacing nonempty files also gives checkpoint readers a new inode. Fresh OCI
// generations have no prior bytes, so they incur no extra publication writes.
fn reset_captures(stem: &std::path::Path) -> std::io::Result<()> {
    for suffix in ["stdout", "stderr"] {
        let path = stem.with_extension(suffix);
        match std::fs::metadata(&path) {
            Ok(meta) if meta.len() > 0 => {
                crate::sesame::identity::atomic_write_mode(&path, b"", Some(0o600))?
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Why a template's network policy can't run on this node.
pub(crate) const NETWORK_POLICY_UNENFORCEABLE: &str = "egress and allow_from need a container task on rootful Linux runc with [ebpf] enabled; host commands can't carry them";

/// A template's egress allowlist; empty when it declares none.
pub(crate) fn egress_allow(template: &crate::config::job::JobSpec) -> &[String] {
    template
        .egress
        .as_ref()
        .map_or(&[][..], |policy| policy.allow.as_slice())
}

/// The sources a template's `allow_from` admits from other namespaces.
pub(crate) fn allow_from(template: &crate::config::job::JobSpec) -> Option<Vec<String>> {
    template
        .firewall
        .as_ref()
        .map(|firewall| firewall.allow_from.clone())
}

/// How long a task waits for its namespace's secret key to reach this node
/// before its attempt fails.
const JOB_KEY_PATIENCE: Duration = Duration::from_secs(15);

/// The attempt a task ends with when there's nothing to open its sealed
/// values with, or `None` when there are identities to try.
///
/// A key that hasn't arrived is a launch failure, which is retried within
/// the job's `max_attempts`, and the message promises no more than that. A
/// key that doesn't unwrap is refused: no retry fixes a wrong master key.
fn attempt_without_keys(
    keys: &crate::sesame::secret::NamespaceKeys,
    namespace: &str,
    waited: Duration,
) -> Option<Attempt> {
    use crate::sesame::secret::NamespaceKeys;
    match keys {
        NamespaceKeys::Identities(_) => None,
        NamespaceKeys::Missing => Some(Attempt::launch_failed(format!(
            "{} after {} s",
            crate::sesame::secret::key_not_here(namespace),
            waited.as_secs()
        ))),
        NamespaceKeys::Unwrappable => Some(Attempt::refused(
            crate::sesame::secret::key_does_not_unwrap(namespace),
        )),
    }
}

fn decrypt_template(
    mut spec: crate::config::job::JobSpec,
    identities: Vec<age::x25519::Identity>,
) -> Result<crate::config::job::JobSpec, String> {
    let namespace = spec
        .namespace
        .clone()
        .unwrap_or_else(|| crate::sesame::types::DEFAULT_NAMESPACE.to_string());
    for (key, value) in &mut spec.env {
        if let crate::config::types::EnvValue::Encrypted(sealed) = value {
            let plain = identities
                .iter()
                .find_map(|identity| crate::sesame::secret::decrypt_secret(sealed, identity).ok())
                .ok_or_else(|| {
                    format!(
                        "failed to decrypt secret {key:?}: {}",
                        crate::sesame::secret::not_sealed_for(&namespace)
                    )
                })?;
            *value = crate::config::types::EnvValue::Plain(plain);
        }
    }
    Ok(spec)
}

/// Remove the slot cgroups of this node's executors (`prefix`) under `root`
/// that no launch in `live` owns, with their `helper` and `task` leaves.
/// Returns how many slots it removed.
///
/// Only empty groups go: the kernel refuses to remove a cgroup that still
/// has processes or child groups, so a slot something still uses stays, as
/// does every group of another Bun's executors or of an app.
fn remove_vacant_executor_cgroups(
    root: &std::path::Path,
    prefix: &str,
    live: &std::collections::HashSet<String>,
) -> usize {
    let apps = [
        format!("executor-{prefix}"),
        format!("executor-{prefix}-reuse"),
        format!("executor-{prefix}-host"),
    ];
    // `remove_dir` on a missing path is fine: the slot may have no leaves.
    let removed = |path: &std::path::Path| match std::fs::remove_dir(path) {
        Ok(()) => true,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    };
    let directories = |path: &std::path::Path| {
        std::fs::read_dir(path)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
    };
    let mut count = 0;
    for namespace in directories(root) {
        let Ok(namespace_name) = namespace.file_name().into_string() else {
            continue;
        };
        for app in &apps {
            for slot in directories(&namespace.path().join(app)) {
                // Slot names are canonical decimal ordinals; skip anything else.
                let Some(ordinal) = slot
                    .file_name()
                    .to_str()
                    .and_then(|name| name.parse::<u32>().ok().filter(|n| n.to_string() == name))
                else {
                    continue;
                };
                let id = crate::grill::InstanceIdentity::new(
                    namespace_name.as_str(),
                    app.as_str(),
                    ordinal,
                )
                .instance_id();
                if live.contains(&id.0) {
                    continue;
                }
                let path = slot.path();
                if removed(&path.join("task")) && removed(&path.join("helper")) && removed(&path) {
                    count += 1;
                }
            }
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    fn invocation() -> TaskInvocation {
        TaskInvocation {
            template: Some(std::sync::Arc::new(
                toml::from_str("runtime='process'\nexec='/unused'\nnamespace='tenant-a'").unwrap(),
            )),
            index: 0,
            attempt: 1,
            program: "/unused".into(),
            args: vec!["worker".into()],
            env: vec![],
            run: None,
        }
    }
    #[tokio::test]
    async fn a_singleton_maps_its_run_to_the_active_runtime_and_retires_the_mapping() {
        let runtime = crate::grill::ProcessGrill::new();
        let runner = std::sync::Arc::new(OwnedRunner::new(runtime));
        let mut task = invocation();
        task.template = Some(std::sync::Arc::new(
            toml::from_str("runtime='process'\nexec='/bin/sh'\nnamespace='tenant-a'").unwrap(),
        ));
        task.args = vec!["-c".into(), "printf live; exec sleep 30".into()];
        task.env = vec![
            ("RELIABURGER_TASK_COUNT".into(), "1".into()),
            ("RELIABURGER_BATCH_ID".into(), "42".into()),
        ];
        task.run = Some(crate::bun::task_executor::RunIdentity {
            batch_id: 42,
            task_count: 1,
            job_name: None,
        });
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        let worker = runner.clone();
        let work =
            tokio::spawn(async move { worker.run(&task, Duration::ZERO, &worker_cancel).await });
        let id = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(id) = runner.singleton_instance(42)
                    && runner.runtime.pid(&id).await.unwrap().is_some()
                {
                    break id;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(runner.runtime.pid(&id).await.unwrap().is_some());
        assert!(runner.singleton_instance(41).is_none());
        cancel.cancel();
        let result = work.await.unwrap();
        assert_eq!(result.outcome, AttemptOutcome::Cancelled);
        assert!(runner.singleton_instance(42).is_none());
        // Retired and then forgotten: the slot identity keeps no metadata.
        assert!(matches!(
            runner.runtime.state(&id).await,
            Err(crate::grill::GrillError::NotFound { .. })
        ));
    }

    #[tokio::test]
    async fn a_live_log_binding_fences_slot_reuse_until_the_reader_retires() {
        let runner = std::sync::Arc::new(OwnedRunner::with_slot_count(
            crate::grill::ProcessGrill::new(),
            1,
        ));
        let mut task = invocation();
        task.template = Some(std::sync::Arc::new(
            toml::from_str("runtime='process'\nexec='/bin/sh'\nnamespace='tenant-a'").unwrap(),
        ));
        task.args = vec!["-c".into(), "echo original; exec sleep 30".into()];
        task.env = vec![
            ("RELIABURGER_TASK_COUNT".into(), "1".into()),
            ("RELIABURGER_BATCH_ID".into(), "42".into()),
        ];
        task.run = Some(crate::bun::task_executor::RunIdentity {
            batch_id: 42,
            task_count: 1,
            job_name: None,
        });
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        let worker = runner.clone();
        let mut work =
            tokio::spawn(async move { worker.run(&task, Duration::ZERO, &worker_cancel).await });
        let binding = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(binding) = runner.singleton_runtime(42)
                    && binding.0.pid(&binding.1).await.ok().flatten().is_some()
                {
                    break binding;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), async {
            while runner.runtime.state(&binding.1).await.unwrap() != ContainerState::Stopped {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut work)
                .await
                .is_err(),
            "a reusable physical slot was released while its original log binding was live"
        );
        assert!(runner.singleton_instance(42).is_some());
        drop(binding);
        assert_eq!(
            // Hang guards: retirement comes or never does (#2955).
            tokio::time::timeout(Duration::from_secs(10), work)
                .await
                .unwrap()
                .unwrap()
                .outcome,
            AttemptOutcome::Cancelled
        );
        assert!(runner.singleton_instance(42).is_none());
    }

    #[tokio::test]
    async fn a_reused_process_slot_cannot_retain_another_runs_capture() {
        let logs = tempfile::tempdir().unwrap();
        let runner = OwnedRunner::with_slot_count(
            crate::grill::ProcessGrill::with_log_dir(logs.path().into()),
            1,
        );
        for id in [1, 2] {
            let mut task = invocation();
            task.template = Some(std::sync::Arc::new(
                toml::from_str("runtime='process'\nexec='/bin/sh'\nnamespace='tenant-a'").unwrap(),
            ));
            task.args = vec!["-c".into(), format!("echo output-{id}")];
            task.env = vec![
                ("RELIABURGER_TASK_COUNT".into(), "1".into()),
                ("RELIABURGER_BATCH_ID".into(), id.to_string()),
            ];
            task.run = Some(crate::bun::task_executor::RunIdentity {
                batch_id: id,
                task_count: 1,
                job_name: None,
            });
            let attempt = runner
                .run(&task, Duration::ZERO, &CancellationToken::new())
                .await;
            assert_eq!(attempt.outcome, AttemptOutcome::Exited { code: 0 });
            assert_eq!(
                String::from_utf8(attempt.output.head).unwrap(),
                format!("output-{id}\n")
            );
        }
    }

    #[tokio::test]
    async fn active_singleton_logs_follow_its_owned_runtime() {
        use crate::grill::Grill;
        let runner = std::sync::Arc::new(OwnedRunner::new(crate::grill::ProcessGrill::new()));
        let mut task = invocation();
        task.template = Some(std::sync::Arc::new(
            toml::from_str("runtime='process'\nexec='/bin/sh'\nnamespace='tenant-a'").unwrap(),
        ));
        task.args = vec!["-c".into(), "printf 'live-output\n'; sleep 30".into()];
        task.env = vec![
            ("RELIABURGER_TASK_COUNT".into(), "1".into()),
            ("RELIABURGER_BATCH_ID".into(), "42".into()),
        ];
        task.run = Some(crate::bun::task_executor::RunIdentity {
            batch_id: 42,
            task_count: 1,
            job_name: None,
        });
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        let worker = runner.clone();
        let work =
            tokio::spawn(async move { worker.run(&task, Duration::ZERO, &worker_cancel).await });
        let (runtime, id, binding) = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(pair) = runner.singleton_runtime(42)
                    && pair.0.pid(&pair.1).await.unwrap().is_some()
                {
                    break pair;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let follow =
            tokio::spawn(
                async move { binding.follow(&runtime, &id, tx, &Default::default()).await },
            );
        let line = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(line.line, "live-output");
        cancel.cancel();
        let _ = work.await.unwrap();
        follow.await.unwrap();
    }

    #[tokio::test]
    async fn singleton_logs_identify_the_run_instead_of_a_reusable_executor_slot() {
        let (sink, mut logs) = tokio::sync::mpsc::channel(16);
        let runtime = crate::grill::ProcessGrill::new();
        let runner = OwnedRunner::new(runtime).with_log_sink(Some(sink), Default::default());
        let mut task = invocation();
        task.template = Some(std::sync::Arc::new(toml::from_str("runtime='process'\nexec='/bin/sh'\nnamespace='tenant-a'\ncommand=['-c','echo output']").unwrap()));
        task.args = vec!["-c".into(), "echo output".into()];
        task.env = vec![
            ("RELIABURGER_TASK_COUNT".into(), "1".into()),
            ("RELIABURGER_BATCH_ID".into(), "42".into()),
            ("RELIABURGER_JOB_NAME".into(), "migrate".into()),
        ];
        task.run = Some(crate::bun::task_executor::RunIdentity {
            batch_id: 42,
            task_count: 1,
            job_name: Some("migrate".into()),
        });
        let result = runner
            .run(&task, Duration::from_secs(5), &CancellationToken::new())
            .await;
        assert!(result.outcome.succeeded(), "{:?}", result.outcome);
        let record = logs.recv().await.unwrap();
        assert_eq!(record.instance, "run-42");
        assert_eq!(record.app, "migrate");
        assert_eq!(record.namespace, "tenant-a");
    }

    /// A job's task on a node that hasn't seen its namespace's key: the
    /// attempt fails as a launch failure (retried within `max_attempts`),
    /// never as "not sealed for this namespace", and a key that doesn't
    /// unwrap is refused outright.
    #[test]
    fn a_task_without_its_namespaces_key_says_which_thing_is_wrong() {
        use crate::sesame::secret::NamespaceKeys;
        let waited = Duration::from_secs(15);

        let late = attempt_without_keys(&NamespaceKeys::Missing, "team-a", waited).unwrap();
        let AttemptOutcome::LaunchFailed { reason } = &late.outcome else {
            panic!("{:?}", late.outcome);
        };
        assert_eq!(
            reason,
            "namespace team-a's secret key hasn't reached this node after 15 s"
        );
        assert!(late.outcome.is_retryable());

        let wrong = attempt_without_keys(&NamespaceKeys::Unwrappable, "team-a", waited).unwrap();
        let AttemptOutcome::Refused { reason } = &wrong.outcome else {
            panic!("{:?}", wrong.outcome);
        };
        assert!(
            reason.contains("doesn't open with this node's master key"),
            "{reason}"
        );
        assert!(!wrong.outcome.is_retryable());

        assert!(
            attempt_without_keys(&NamespaceKeys::Identities(Vec::new()), "team-a", waited)
                .is_none()
        );
    }

    #[test]
    fn encrypted_templates_decrypt_only_with_the_execution_namespaces_keys() {
        let identity = crate::sesame::age_classic::generate_identity();
        let other = crate::sesame::age_classic::generate_identity();
        let sealed = crate::sesame::secret::encrypt_secret(
            "private-token",
            &identity.to_public().to_string(),
        )
        .unwrap();
        let mut spec: crate::config::job::JobSpec =
            toml::from_str("runtime='process'\nexec='/bin/true'\nnamespace='team-a'").unwrap();
        spec.env.insert(
            "TOKEN".into(),
            crate::config::types::EnvValue::Encrypted(sealed),
        );
        let refusal = decrypt_template(spec.clone(), vec![other]).unwrap_err();
        assert!(refusal.contains("\"TOKEN\""), "{refusal}");
        assert!(
            refusal.contains("relish secret pubkey --namespace team-a"),
            "{refusal}"
        );
        assert!(decrypt_template(spec.clone(), vec![]).is_err());
        let resolved = decrypt_template(spec.clone(), vec![identity]).unwrap();
        assert_eq!(
            resolved.env["TOKEN"],
            crate::config::types::EnvValue::Plain("private-token".into())
        );
        assert!(
            !serde_json::to_string(&spec)
                .unwrap()
                .contains("private-token")
        );
    }

    #[tokio::test]
    async fn task_runtime_launch_errors_are_preserved_in_failed_output() {
        let runtime = crate::grill::mock::MockGrill::new();
        runtime.set_fail_create(true);
        let runner = OwnedRunner::new(runtime);
        let result = runner
            .run(
                &invocation(),
                Duration::from_secs(1),
                &CancellationToken::new(),
            )
            .await;
        // A runtime failure before the command ran is transient (#889).
        let AttemptOutcome::LaunchFailed { reason } = result.outcome else {
            panic!("expected a launch failure: {result:?}");
        };
        assert!(String::from_utf8_lossy(&result.output.head).contains(&reason));
        assert_eq!(runner.slots.lock().unwrap().len(), 256);
    }

    /// Start `runner` on an attempt the mock runtime keeps running, and
    /// return the attempt's task and its instance once it polls its exit.
    async fn start_mock_attempt(
        runner: &std::sync::Arc<OwnedRunner<crate::grill::mock::MockGrill>>,
    ) -> (tokio::task::JoinHandle<Attempt>, crate::grill::InstanceId) {
        start_mock_task(runner, invocation(), Duration::ZERO).await
    }

    /// [`start_mock_attempt`] for `task`, with `timeout`.
    async fn start_mock_task(
        runner: &std::sync::Arc<OwnedRunner<crate::grill::mock::MockGrill>>,
        task: TaskInvocation,
        timeout: Duration,
    ) -> (tokio::task::JoinHandle<Attempt>, crate::grill::InstanceId) {
        let worker = runner.clone();
        let work =
            tokio::spawn(
                async move { worker.run(&task, timeout, &CancellationToken::new()).await },
            );
        let id = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let polled = runner
                    .runtime
                    .calls()
                    .into_iter()
                    .find_map(|(call, id)| (call == "state").then_some(id));
                if let Some(id) = polled {
                    break id;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the attempt never polled its exit");
        (work, id)
    }

    /// A single-task run of job "probe", as run 42.
    fn singleton_invocation() -> TaskInvocation {
        let mut task = invocation();
        task.run = Some(crate::bun::task_executor::RunIdentity {
            batch_id: 42,
            task_count: 1,
            job_name: Some("probe".into()),
        });
        task
    }

    /// Run a single-task attempt whose log follower never ends, into `sink`,
    /// and let its task be OOM-killed. Returns how the attempt ended, or
    /// `None` when it didn't return in time.
    async fn singleton_with_endless_logs(
        sink: tokio::sync::mpsc::Sender<crate::ketchup::types::LogRecord>,
    ) -> Option<Attempt> {
        let runtime = crate::grill::mock::MockGrill::new();
        runtime.set_endless_follow(true);
        let mut runner =
            OwnedRunner::new(runtime.clone()).with_log_sink(Some(sink), Default::default());
        runner.log_drain = Duration::from_millis(200);
        let runner = std::sync::Arc::new(runner);
        // The 15 s task timeout of the soak's memory-limit fixture.
        let (work, id) =
            start_mock_task(&runner, singleton_invocation(), Duration::from_secs(15)).await;
        assert!(runner.singleton_instance(42).is_some());
        runtime.set_exit_code(&id, Some(137));
        runtime.set_state(&id, ContainerState::Stopped);
        // Well inside the task timeout: the bound is the drain, not the timeout.
        let result = tokio::time::timeout(Duration::from_secs(5), work)
            .await
            .ok()?
            .unwrap();
        assert!(runner.singleton_instance(42).is_none());
        Some(result)
    }

    /// #2879: a single-task run's log follower that never sees its source
    /// stop (a runc follower whose generation was retired under it) held
    /// the attempt, so an OOM-killed run stayed pending until Bun restarted.
    /// The attempt now reports within a bounded drain.
    #[tokio::test]
    async fn a_singleton_reports_within_its_drain_when_its_log_follower_never_ends() {
        let (sink, mut logs) = tokio::sync::mpsc::channel(16);
        let reader = tokio::spawn(async move { while logs.recv().await.is_some() {} });
        let result = singleton_with_endless_logs(sink)
            .await
            .expect("the attempt waited on its log follower");
        assert_eq!(result.outcome, AttemptOutcome::Exited { code: 137 });
        reader.abort();
    }

    /// #2879: a log sink that never accepts a line holds the forwarder the
    /// same way, and the attempt reports all the same.
    #[tokio::test]
    async fn a_singleton_reports_within_its_drain_when_its_log_sink_never_accepts() {
        let (sink, logs) = tokio::sync::mpsc::channel(1);
        let result = singleton_with_endless_logs(sink)
            .await
            .expect("the attempt waited on its log sink");
        assert_eq!(result.outcome, AttemptOutcome::Exited { code: 137 });
        drop(logs);
    }

    /// #2288: an exit poll the runtime doesn't answer (a process owner past
    /// its 2 s request timeout under load) isn't an unknown outcome. The
    /// next poll asks again, and the attempt ends with its exit code.
    #[tokio::test]
    async fn an_exit_poll_the_runtime_did_not_answer_is_asked_again() {
        let runtime = crate::grill::mock::MockGrill::new();
        let runner = std::sync::Arc::new(OwnedRunner::new(runtime.clone()));
        let (work, id) = start_mock_attempt(&runner).await;
        runtime.set_state_unavailable_times(&id, 4);
        runtime.set_exit_code(&id, Some(3));
        runtime.set_state(&id, ContainerState::Stopped);
        let result = tokio::time::timeout(Duration::from_secs(10), work)
            .await
            .expect("the attempt never finished")
            .unwrap();
        assert_eq!(result.outcome, AttemptOutcome::Exited { code: 3 });
    }

    /// #2288: an exit code read the runtime doesn't answer is asked again
    /// too, once the runtime has said the workload exited.
    #[tokio::test]
    async fn an_exit_code_read_the_runtime_did_not_answer_is_asked_again() {
        let runtime = crate::grill::mock::MockGrill::new();
        let runner = std::sync::Arc::new(OwnedRunner::new(runtime.clone()));
        let (work, id) = start_mock_attempt(&runner).await;
        runtime.set_instance_exit_code_failure(&id, true);
        runtime.set_exit_code(&id, Some(0));
        runtime.set_state(&id, ContainerState::Stopped);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!work.is_finished(), "an unanswered read ended the attempt");
        runtime.set_instance_exit_code_failure(&id, false);
        let result = tokio::time::timeout(Duration::from_secs(10), work)
            .await
            .expect("the attempt never finished")
            .unwrap();
        assert_eq!(result.outcome, AttemptOutcome::Exited { code: 0 });
    }

    /// #2288: exit polls that go unanswered past the runner's patience end
    /// the attempt Unknown, saying for how long and why.
    #[tokio::test]
    async fn exit_polls_unanswered_past_the_patience_end_the_attempt_unknown() {
        let runtime = crate::grill::mock::MockGrill::new();
        let mut runner = OwnedRunner::new(runtime.clone());
        runner.exit_poll_patience = Duration::from_millis(200);
        let runner = std::sync::Arc::new(runner);
        let (work, id) = start_mock_attempt(&runner).await;
        // Polls after a miss are at least 100 ms apart, so ten misses
        // outlast the patience. The cleanup reads any left over, and the
        // Stopped behind them lets it retire the attempt.
        runtime.set_state_unavailable_times(&id, 10);
        runtime.set_state(&id, ContainerState::Stopped);
        let result = tokio::time::timeout(Duration::from_secs(10), work)
            .await
            .expect("the attempt never finished")
            .unwrap();
        let AttemptOutcome::Unknown { reason } = &result.outcome else {
            panic!("sustained unanswered polls didn't end Unknown: {result:?}");
        };
        assert!(reason.contains("no exit poll answered for"), "{reason}");
        assert!(reason.contains("process owner is busy"), "{reason}");
    }

    /// The shared pools are sized from every slot the node has, not the
    /// ones free when the first shared task arrives (#2043).
    #[tokio::test]
    async fn the_executor_pool_is_sized_from_every_slot_not_the_free_ones() {
        let runner = OwnedRunner::with_slot_count(crate::grill::mock::MockGrill::new(), 8);
        let cancel = CancellationToken::new();
        for _ in 0..7 {
            runner.slot(&cancel).await.unwrap();
        }
        assert_eq!(runner.slots.lock().unwrap().len(), 1);
        assert_eq!(runner.executor_pool_size(), 8);
        let full = OwnedRunner::new(crate::grill::mock::MockGrill::new());
        assert_eq!(full.executor_pool_size(), 32);
    }

    async fn launch_with_image_error(error: fn() -> crate::grill::image::ImageError) -> Attempt {
        let runtime = crate::grill::mock::MockGrill::new();
        runtime.set_create_image_error(Some(error));
        let runner = OwnedRunner::new(runtime);
        let result = runner
            .run(
                &invocation(),
                Duration::from_secs(1),
                &CancellationToken::new(),
            )
            .await;
        // Either way the slot came back, so a retry can take it.
        assert_eq!(runner.slots.lock().unwrap().len(), 256);
        result
    }

    #[tokio::test]
    async fn a_registry_failure_during_launch_is_a_retryable_launch_failure() {
        let result = launch_with_image_error(|| crate::grill::image::ImageError::ManifestPull {
            image: "public.ecr.aws/docker/library/busybox".into(),
            reason: "registry leader refused proposal: 503 Service Unavailable".into(),
        })
        .await;
        let AttemptOutcome::LaunchFailed { reason } = &result.outcome else {
            panic!("a registry failure was not transient: {result:?}");
        };
        assert!(reason.contains("503 Service Unavailable"), "{reason}");
        assert!(result.outcome.is_retryable());
        assert_eq!(
            String::from_utf8_lossy(&result.output.head),
            format!("{reason}\n")
        );
    }

    #[tokio::test]
    async fn an_unparseable_image_reference_refuses_the_task() {
        let result = launch_with_image_error(|| {
            crate::grill::image::ImageError::InvalidReference("empty image reference".into())
        })
        .await;
        let AttemptOutcome::Refused { reason } = &result.outcome else {
            panic!("an invalid image was retried: {result:?}");
        };
        assert!(reason.contains("empty image reference"), "{reason}");
        assert!(!result.outcome.is_retryable());
        assert_eq!(
            String::from_utf8_lossy(&result.output.head),
            format!("{reason}\n")
        );
    }

    #[tokio::test]
    async fn a_launch_the_runtime_refuses_refuses_the_task_without_a_retry() {
        // An image task on a `--runtime process` node (#914), or a missing
        // binary (#881), fails the same way on every attempt (#889).
        for problem in [
            crate::grill::LaunchProblem::NeedsContainerRuntime("busybox:1.36".into()),
            crate::grill::LaunchProblem::BinaryNotFound("/missing".into()),
            crate::grill::LaunchProblem::NoCommand,
        ] {
            let runtime = crate::grill::mock::MockGrill::new();
            runtime.set_refused_launch(Some(problem.clone()));
            let runner = OwnedRunner::new(runtime);
            let result = runner
                .run(
                    &invocation(),
                    Duration::from_secs(1),
                    &CancellationToken::new(),
                )
                .await;
            let AttemptOutcome::Refused { reason } = &result.outcome else {
                panic!("{problem} was retried: {result:?}");
            };
            assert!(reason.contains(&problem.to_string()), "{reason}");
            assert!(!result.outcome.is_retryable());
            assert_eq!(runner.slots.lock().unwrap().len(), 256);
        }
    }

    #[tokio::test]
    async fn a_task_without_a_template_is_refused_with_the_reason_as_output() {
        let runtime = crate::grill::mock::MockGrill::new();
        let runner = OwnedRunner::new(runtime);
        let mut task = invocation();
        task.template = None;
        let result = runner
            .run(&task, Duration::from_secs(1), &CancellationToken::new())
            .await;
        let AttemptOutcome::Refused { reason } = &result.outcome else {
            panic!("a task without a template was not refused: {result:?}");
        };
        assert_eq!(
            String::from_utf8_lossy(&result.output.head),
            format!("{reason}\n")
        );
    }

    #[tokio::test]
    async fn task_runtime_cancellation_waits_for_mutating_create_before_retirement() {
        let runtime = crate::grill::mock::MockGrill::new();
        runtime.block_creates();
        let runner = std::sync::Arc::new(OwnedRunner::new(runtime.clone()));
        let cancel = CancellationToken::new();
        let running = {
            let runner = runner.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                runner
                    .run(&invocation(), Duration::from_secs(30), &cancel)
                    .await
            })
        };
        runtime.wait_for_creates(1).await;
        cancel.cancel();
        tokio::task::yield_now().await;
        assert!(
            !running.is_finished(),
            "lost track of an in-flight runtime mutation"
        );
        assert_eq!(runner.slots.lock().unwrap().len(), 255);
        runtime.release_creates(1);
        // A hang guard: the attempt retires or never does (#2955).
        let result = tokio::time::timeout(Duration::from_secs(10), running)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.outcome, AttemptOutcome::Cancelled);
        assert!(
            !runtime
                .calls()
                .iter()
                .any(|(operation, _)| operation == "start")
        );
        assert!(
            runtime
                .calls()
                .iter()
                .any(|(_, id)| id.0.starts_with("tenant-a__"))
        );
        assert_eq!(runner.slots.lock().unwrap().len(), 256);
    }
    #[tokio::test]
    async fn task_runtime_uncertain_exit_holds_the_slot_until_positive_retirement() {
        let runtime = crate::grill::mock::MockGrill::new();
        runtime.set_ignore_kill(true);
        runtime.block_creates();
        let runner = std::sync::Arc::new(OwnedRunner::new(runtime.clone()));
        let cancel = CancellationToken::new();
        let running = {
            let runner = runner.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                runner
                    .run(&invocation(), Duration::from_secs(30), &cancel)
                    .await
            })
        };
        runtime.wait_for_creates(1).await;
        let id = runtime
            .calls()
            .into_iter()
            .find(|(operation, _)| operation == "create")
            .unwrap()
            .1;
        runtime.set_state(&id, ContainerState::Running);
        runtime.release_creates(1);
        cancel.cancel();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!running.is_finished());
        assert_eq!(runner.slots.lock().unwrap().len(), 255);
        runtime.set_state(&id, ContainerState::Stopped);
        // A hang guard: the attempt retires or never does (#2955).
        tokio::time::timeout(Duration::from_secs(10), running)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(runner.slots.lock().unwrap().len(), 256);
    }

    /// A runtime launch of `id`, as the startup inventory lists a live executor.
    fn executor_launch(id: &str) -> crate::grill::RuntimeLaunch {
        crate::grill::RuntimeLaunch {
            generation: crate::grill::RuntimeGeneration::process("live"),
            instance_id: crate::grill::InstanceId(id.into()),
            spec: serde_json::from_value(serde_json::json!({
                "root": {"path": "/fixture", "readonly": true},
                "process": {"args": ["/helper"], "env": [], "cwd": "/", "user": {"uid": 0, "gid": 0}},
                "mounts": [], "linux": {"namespaces": []}
            }))
            .unwrap(),
            network_reference: None,
        }
    }

    #[tokio::test]
    async fn startup_sweep_removes_executor_slot_cgroups_a_killed_bun_left_behind() {
        // A killed Bun's startup retirement stops its executors and removes
        // their runtime cgroups, but each slot's parent group belonged to
        // the dead process's pool. Nothing else removed it until a task
        // happened to need that slot again, minutes later under a light
        // load, so the node looked unsettled for that long.
        let prefix = "ed580d8edc2f1746f4cf3b8ae09e40e1";
        let root = tempfile::tempdir().unwrap();
        let slot = |namespace: &str, app: &str, index: &str| {
            root.path().join(namespace).join(app).join(index)
        };
        let reuse = format!("executor-{prefix}-reuse");
        let host = format!("executor-{prefix}-host");
        let fresh = format!("executor-{prefix}");
        // Vacant leftovers: an empty slot, and one with empty leaves.
        let vacant = [
            slot("default", &reuse, "3"),
            slot("default", &host, "2"),
            slot("tenant-a", &fresh, "17"),
        ];
        std::fs::create_dir_all(&vacant[0]).unwrap();
        std::fs::create_dir_all(vacant[1].join("helper")).unwrap();
        std::fs::create_dir_all(vacant[1].join("task")).unwrap();
        std::fs::create_dir_all(&vacant[2]).unwrap();
        // Kept: a live executor, a group something still holds, another
        // Bun's executor and an app replica.
        let live = slot("default", &reuse, "0");
        std::fs::create_dir_all(&live).unwrap();
        let busy = slot("default", &reuse, "1");
        std::fs::create_dir_all(busy.join("helper")).unwrap();
        std::fs::write(busy.join("helper/cgroup.procs"), "42\n").unwrap();
        let foreign = slot(
            "default",
            "executor-00000000000000000000000000000000-reuse",
            "2",
        );
        std::fs::create_dir_all(&foreign).unwrap();
        let app = slot("default", "web", "0");
        std::fs::create_dir_all(&app).unwrap();

        let runtime = crate::grill::mock::MockGrill::new();
        runtime
            .set_launch_inventory(vec![executor_launch(&format!(
                "default__executor-{prefix}-reuse-0"
            ))])
            .await;
        let runner = OwnedRunner::with_prefix(runtime, prefix.into()).with_cgroup_root(root.path());
        runner.forget_retired_executors().await;

        for path in &vacant {
            assert!(!path.exists(), "{} was left behind", path.display());
        }
        for path in [&live, &busy, &foreign, &app] {
            assert!(path.exists(), "{} was removed", path.display());
        }
    }

    #[tokio::test]
    async fn startup_sweep_keeps_executor_cgroups_without_a_runtime_inventory() {
        // Without the inventory nothing proves a slot vacant.
        let prefix = "ed580d8edc2f1746f4cf3b8ae09e40e1";
        let root = tempfile::tempdir().unwrap();
        let leftover = root
            .path()
            .join(format!("default/executor-{prefix}-reuse/3"));
        std::fs::create_dir_all(&leftover).unwrap();
        let runner = OwnedRunner::with_prefix(crate::grill::mock::MockGrill::new(), prefix.into())
            .with_cgroup_root(root.path());
        runner.forget_retired_executors().await;
        assert!(leftover.exists());
    }
}
